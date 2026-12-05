//! Bounded subprocess execution shared by FFprobe and subtitle engines.
//! Streaming playback owns its long-lived child separately.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Variables a probe must never inherit: the worker's provider credentials.
const WITHHELD_ENVIRONMENT_PREFIX: &str = "OPENSUBTITLES_";

/// Where systemd put the worker's credential files.
const CREDENTIALS_DIRECTORY: &str = "CREDENTIALS_DIRECTORY";

/// Whether a variable names one of the worker's credentials or where they
/// are kept: taken out of the worker's own environment at start
/// (`subtitles::opensubtitles::consume_startup_environment`) and never
/// handed to a child.
pub(crate) fn is_credential_variable(name: &str) -> bool {
    name.starts_with(WITHHELD_ENVIRONMENT_PREFIX) || name == CREDENTIALS_DIRECTORY
}

/// The proxy variables ffmpeg's HTTP protocol reads. A child sent through a
/// proxy would reach whatever the proxy resolves, past the source policy
/// the worker applied to the URL, so no child of the worker inherits them.
const PROXY_VARIABLES: [&str; 4] = ["http_proxy", "https_proxy", "all_proxy", "no_proxy"];

/// Whether a variable of the worker's environment is kept from its children
/// — ffprobe, the session's ffmpeg, the subtitle system's ffmpeg and its
/// engine, all of which filter with this one function: the provider's
/// credentials, where systemd keeps them, and any proxy setting.
fn withheld_from_children(name: &str) -> bool {
    is_credential_variable(name) || PROXY_VARIABLES.contains(&name.to_ascii_lowercase().as_str())
}

pub(crate) fn filter_environment(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if withheld_from_children(&name.to_string_lossy()) {
            command.env_remove(name);
        }
    }
}

/// How long a child has between TERM and KILL.
pub const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// How often the deadline and the cancel are looked at.
const POLL: Duration = Duration::from_millis(20);

pub struct Spec<'a> {
    pub argv: Vec<String>,
    /// Written to the child's stdin, which is then closed; `None` is
    /// `/dev/null`.
    pub stdin: Option<Vec<u8>>,
    pub stdout_limit: usize,
    pub stderr_limit: usize,
    /// Stop the child once `stdout_limit` bytes have come (a window's
    /// audio is complete); otherwise the rest is drained and dropped.
    pub stop_at_stdout_limit: bool,
    pub timeout: Duration,
    /// Set with `setpriority` after the start; `None` leaves it.
    pub niceness: Option<i32>,
    pub cancelled: &'a (dyn Fn() -> bool + Sync),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    TimedOut,
    Cancelled,
}

#[derive(Debug)]
pub struct Outcome {
    pub stdout: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr: Vec<u8>,
    /// `None` when waiting for the exit failed.
    pub status: Option<ExitStatus>,
    pub stopped: Option<Stopped>,
    pub pid: u32,
}

#[derive(Default)]
struct Drained {
    data: Vec<u8>,
    truncated: bool,
}

/// Keep a pipe nonblocking; only the parent end is changed.
pub(crate) fn nonblocking(pipe: &impl AsRawFd) -> std::io::Result<()> {
    // SAFETY: pipe owns a valid descriptor.
    let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: same descriptor, preserving its existing status flags.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn drain(pipe: &mut Option<impl Read>, kept: &mut Drained, limit: usize) -> std::io::Result<()> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(());
    };
    let mut block = [0; 65536];
    // Bounded work per turn, even when a child floods a pipe.
    match reader.read(&mut block) {
        Ok(0) => *pipe = None,
        Ok(read) => {
            let room = limit.saturating_sub(kept.data.len());
            kept.data.extend_from_slice(&block[..read.min(room)]);
            kept.truncated |= read > room;
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn signal_group(pid: u32, signal: libc::c_int) -> std::io::Result<()> {
    // SAFETY: the caller still owns the unreaped process-group leader.
    if unsafe { libc::killpg(pid as libc::pid_t, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Linux waitid with WNOWAIT leaves the child's PID reserved until wait().
pub(crate) fn exited_unreaped(pid: u32) -> std::io::Result<bool> {
    loop {
        // SAFETY: zeroed siginfo is valid storage for waitid. WNOHANG may
        // return no event, in which case the zero si_pid is checked below.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            // SAFETY: waitid initialized the child-status siginfo, or left
            // the zeroed si_pid to indicate no event.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// All owners use the same group termination rule. Never signal a reaped PID.
pub(crate) fn terminate_group(child: &mut Child, grace: Duration) -> std::io::Result<ExitStatus> {
    let pid = child.id();
    let mut failure = None;
    let observed = exited_unreaped(pid);
    if matches!(&observed, Err(error) if error.raw_os_error() == Some(libc::ECHILD)) {
        // Ownership was lost (or the caller already waited). Do not signal
        // a PID that could have been recycled.
        return child.wait();
    }
    match observed {
        Ok(false) => {
            if let Err(error) = signal_group(pid, libc::SIGTERM)
                && error.raw_os_error() != Some(libc::ESRCH)
            {
                failure = Some(error);
            }
            let began = Instant::now();
            while began.elapsed() < grace {
                match exited_unreaped(pid) {
                    Ok(true) => break,
                    Ok(false) => thread::sleep(POLL),
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                        return child.wait();
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
        }
        Ok(true) => {}
        Err(error) => failure = Some(error),
    }
    if let Err(error) = signal_group(pid, libc::SIGKILL) {
        // Still own the leader: even when group delivery fails, attempt
        // to terminate it and always wait. Preserve a real signal error.
        if error.raw_os_error() != Some(libc::ESRCH) {
            failure = Some(error);
        }
        let _ = child.kill();
    }
    let status = child.wait()?;
    match failure {
        Some(error) => Err(error),
        None => Ok(status),
    }
}

// A spawned child is always owned, including setup errors and unwinding.
struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take()
            && let Err(error) = terminate_group(&mut child, Duration::ZERO)
        {
            crate::log::error("media.process", &format!("child cleanup failed: {error}"));
        }
    }
}

fn renice(pid: u32, niceness: i32) {
    // SAFETY: a plain syscall on a child of this process.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, niceness);
    }
}

/// Runs `spec` to its end, its deadline or its cancel.
pub fn run(spec: Spec<'_>) -> std::io::Result<Outcome> {
    run_with_grace(spec, TERMINATE_GRACE)
}

pub(crate) fn run_with_grace(spec: Spec<'_>, grace: Duration) -> std::io::Result<Outcome> {
    let executable = spec.argv.first().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing executable")
    })?;
    let mut command = Command::new(executable);
    command
        .args(&spec.argv[1..])
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    filter_environment(&mut command);
    let child = command.spawn().map_err(|error| {
        std::io::Error::new(error.kind(), format!("could not be started: {error}"))
    })?;
    let mut guard = ChildGuard(Some(child));
    let child = guard.0.as_mut().expect("owned child");
    let pid = child.id();
    if let Some(niceness) = spec.niceness {
        renice(pid, niceness);
    }
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Some(pipe) = &stdin {
        nonblocking(pipe)?;
    }
    if let Some(pipe) = &stdout {
        nonblocking(pipe)?;
    }
    if let Some(pipe) = &stderr {
        nonblocking(pipe)?;
    }
    let input = spec.stdin.unwrap_or_default();
    let mut written = 0;
    let mut out = Drained::default();
    let mut err = Drained::default();
    let began = Instant::now();
    let mut stopped = None;
    let cancel = crate::cancel::Cancel::current();
    loop {
        drain(&mut stdout, &mut out, spec.stdout_limit)?;
        drain(&mut stderr, &mut err, spec.stderr_limit)?;
        if written == input.len() {
            stdin = None;
        }
        if let Some(pipe) = stdin.as_mut() {
            match pipe.write(&input[written..]) {
                Ok(n) => written += n,
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => stdin = None,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        // An observed exit wins over the deadline on this turn.
        if exited_unreaped(pid)? {
            break;
        }
        if (spec.cancelled)() || cancel.stopped() {
            stopped = Some(Stopped::Cancelled);
            break;
        }
        if began.elapsed() >= spec.timeout {
            stopped = Some(Stopped::TimedOut);
            break;
        }
        if spec.stop_at_stdout_limit && out.data.len() >= spec.stdout_limit {
            break;
        }
        // Wait for ready pipes instead of allocating reader/writer threads.
        let mut descriptors = [
            libc::pollfd {
                fd: stdout.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stderr.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        // SAFETY: descriptors are live parent-owned descriptors or -1.
        let ready = unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                20,
            )
        };
        if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(std::io::Error::last_os_error());
        }
    }
    drop(stdin);
    let mut child = guard.0.take().expect("owned child");
    let status = terminate_group(&mut child, grace)?;
    // Drain bytes buffered before exit. A process outside the owned group
    // must not keep this worker's descriptors or threads alive.
    let until = Instant::now() + grace;
    while stdout.is_some() || stderr.is_some() {
        drain(&mut stdout, &mut out, spec.stdout_limit)?;
        drain(&mut stderr, &mut err, spec.stderr_limit)?;
        if stdout.is_none() && stderr.is_none() {
            break;
        }
        if Instant::now() >= until {
            if stopped.is_none() && !spec.stop_at_stdout_limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "child pipes did not close",
                ));
            }
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    let stdout = out.data;
    let stdout_truncated = out.truncated;
    let stderr = err.data;
    let status = Some(status);
    Ok(Outcome {
        stdout,
        stdout_truncated,
        stderr,
        status,
        stopped,
        pid,
    })
}
