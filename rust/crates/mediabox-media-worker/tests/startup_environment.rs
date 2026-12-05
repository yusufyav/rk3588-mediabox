//! The worker's start consumes its provider credentials as the reference's
//! `Credentials.from_environment(consume=True)` consumed `os.environ`: read,
//! then gone from the process environment, `OPENSUBTITLES_*` and the
//! `CREDENTIALS_DIRECTORY` pointer alike.
//!
//! A test that is its own `main` (`harness = false`): the check runs in a
//! fresh copy of this binary, started with fake credentials in its
//! environment, which calls the very function `main` calls first,
//! `consume_startup_environment`, while it has one thread. What the process
//! environment then holds is read twice: by `std::env`, and by a child
//! started with no filter at all (`/usr/bin/env`), which inherits whatever
//! the environment still holds.
//!
//! Nothing here says the copy the kernel keeps in `/proc/<pid>/environ` is
//! erased; it is not.

use mediabox_media_worker::subtitles::opensubtitles::consume_startup_environment;
use std::path::PathBuf;
use std::process::Command;

const PROBE: &str = "MEDIABOX_STARTUP_PROBE";
const CONSUMED: [&str; 5] = [
    "OPENSUBTITLES_API_KEY",
    "OPENSUBTITLES_USERNAME",
    "OPENSUBTITLES_PASSWORD",
    "OPENSUBTITLES_SOMETHING_NEW",
    "CREDENTIALS_DIRECTORY",
];

/// In the copy: consume, then say what is left.
fn probe() {
    let threads = std::fs::read_dir("/proc/self/task").unwrap().count();
    let credentials = consume_startup_environment();
    println!("threads={threads}");
    println!(
        "configured={} account={}",
        credentials.configured(),
        credentials.account()
    );
    for name in CONSUMED {
        println!("std:{name}={}", std::env::var_os(name).is_some());
    }
    let inherited = Command::new("/usr/bin/env").output().unwrap();
    let inherited = String::from_utf8_lossy(&inherited.stdout);
    for name in CONSUMED {
        println!(
            "child:{name}={}",
            inherited
                .lines()
                .any(|l| l.starts_with(&format!("{name}=")))
        );
    }
    println!(
        "child:PATH={}",
        inherited.lines().any(|l| l.starts_with("PATH="))
    );
}

fn run(environment: &[(&str, String)]) -> String {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env(PROBE, "1");
    for (name, value) in environment {
        command.env(name, value);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn says(output: &str, line: &str) {
    assert!(
        output.lines().any(|l| l == line),
        "`{line}` missing from:\n{output}"
    );
}

fn nothing_is_left(output: &str) {
    says(output, "threads=1");
    for name in CONSUMED {
        says(output, &format!("std:{name}=false"));
        says(output, &format!("child:{name}=false"));
    }
    says(output, "child:PATH=true");
}

fn main() {
    if std::env::var_os(PROBE).is_some() {
        probe();
        return;
    }
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("wp04-fix-startup");
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();

    // The variables: read, then gone. The values are fake.
    let output = run(&[
        ("OPENSUBTITLES_API_KEY", "fake-key".into()),
        ("OPENSUBTITLES_USERNAME", "fake-user".into()),
        ("OPENSUBTITLES_PASSWORD", "fake-password".into()),
        ("OPENSUBTITLES_SOMETHING_NEW", "fake".into()),
        (
            "CREDENTIALS_DIRECTORY",
            directory.to_string_lossy().into_owned(),
        ),
    ]);
    says(&output, "configured=true account=true");
    nothing_is_left(&output);

    // systemd's credential files: read, and the pointer to them gone.
    std::fs::write(directory.join("opensubtitles_api_key"), "fake-file-key\n").unwrap();
    let output = run(&[(
        "CREDENTIALS_DIRECTORY",
        directory.to_string_lossy().into_owned(),
    )]);
    says(&output, "configured=true account=false");
    nothing_is_left(&output);

    // A clean install: nothing to read, nothing changed.
    let output = run(&[]);
    says(&output, "configured=false account=false");
    nothing_is_left(&output);

    let _ = std::fs::remove_dir_all(&directory);
    println!("test startup_environment ... ok");
}
