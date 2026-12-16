//! Artwork, without a browser to do it for us.
//!
//! Posters and backdrops are absolute URLs on third-party hosts — the media
//! core passes through whatever the addon said and there is no image proxy
//! anywhere in the stack. So this process fetches, caches, decodes and sizes
//! them itself, and the one rule it keeps above all others is that none of that
//! happens on the thread that draws.
//!
//! Three budgets, all in bytes rather than in pictures. A poster at 480x720 is
//! 1.4 MB decoded and a backdrop at 1920x1080 is 8.3 MB, so a limit counted in
//! images would mean something different depending on which screen the remote
//! was on:
//!
//!   * on disk, the bytes as downloaded, evicted by age
//!   * in memory, decoded pixels, evicted least-recently-used
//!   * on the GPU, only what a screen is showing or is about to
//!
//! The third is not enforced here. It is enforced by the caller only ever
//! handing a decoded image to the shelf items inside the visible window, which
//! is what keeps the whole catalogue out of texture memory.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};

use sha2::{Digest, Sha256};
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Decoded pixels held in this process. Chosen against the appliance's 8 GB and
/// the interface's own resident size; the metrics line reports what is actually
/// used so it can be moved with evidence rather than by feel.
/// Raised from 160 MB when the artwork window was widened to a screenful
/// either side of the focus: five rails of seventeen posters at 480x720 is
/// about 117 MB, and a budget that close to the working set evicts a poster
/// the viewer is looking at in order to decode one they are about to look at.
const CPU_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// Downloaded bytes kept between runs, so a restart after a Kodi handover is
/// not a fresh download of every shelf.
const DISK_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

/// How many hosts we are willing to be waiting on at once. Higher does not fill
/// shelves faster — the panel only has so many posters on it — and it does cost
/// sockets on a box that is also streaming.
const IN_FLIGHT: usize = 6;

/// How long a picture that could not be fetched is left alone before it is
/// asked for again.
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

/// What a picture is wanted for. The width is part of the identity: the same
/// URL fetched for a shelf and for a backdrop is decoded twice, at two sizes,
/// and neither is the full-resolution original.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Key {
    pub url: String,
    pub width: u32,
}

impl Key {
    pub fn new(url: impl Into<String>, width: u32) -> Self {
        Self {
            url: url.into(),
            width,
        }
    }
}

enum Done {
    Ready(Key, SharedPixelBuffer<Rgba8Pixel>),
    /// Kept so a poster that 404s is asked for once rather than on every frame
    /// the shelf is redrawn. Addon artwork does 404, regularly.
    Failed(Key),
}

pub struct ImageManager {
    wanted: Sender<Key>,
    done: Receiver<Done>,

    cache: HashMap<Key, Entry>,
    /// Requested and not yet answered, so the same picture is not queued twice.
    pending: HashMap<Key, ()>,
    /// Pictures that could not be fetched, and when to try again.
    ///
    /// This was a set with no way out of it. One refused request -- a host
    /// that was briefly unreachable while the viewer scrolled -- and that
    /// poster was blank for the life of the process, however many times the
    /// screen came back to it. A catalogue is fetched from a dozen strangers
    /// over somebody's home connection; a failure there is a moment, not a
    /// fact about the picture.
    failed: HashMap<Key, std::time::Instant>,

    bytes: usize,
    tick: u64,
    /// Where the downloaded bytes are kept, to tell a picture this process
    /// can have in a moment from one it has to go out for (`settled`).
    dir: PathBuf,
}

struct Entry {
    buffer: SharedPixelBuffer<Rgba8Pixel>,
    bytes: usize,
    used: u64,
}

impl ImageManager {
    /// `poke` is called once per finished picture, from the fetching thread.
    /// It exists so nothing has to poll for arrivals: an interface that woke up
    /// ten times a second to ask would show up in the idle CPU figure it is
    /// there to keep honest.
    pub fn new(cache_dir: impl AsRef<Path>, poke: impl Fn() + Send + Sync + 'static) -> Self {
        let dir = cache_dir.as_ref().to_path_buf();
        let _ = std::fs::create_dir_all(&dir);

        let kept = dir.clone();
        let (wanted_tx, wanted_rx) = std::sync::mpsc::channel::<Key>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Done>();

        std::thread::Builder::new()
            .name("mediabox-tv-art".into())
            .spawn(move || worker(dir, wanted_rx, done_tx, std::sync::Arc::new(poke)))
            .expect("the artwork thread could not be started");

        Self {
            wanted: wanted_tx,
            done: done_rx,
            cache: HashMap::new(),
            pending: HashMap::new(),
            failed: HashMap::new(),
            bytes: 0,
            tick: 0,
            dir: kept,
        }
    }

    /// Ask for a picture. Cheap to call for every item in a window on every
    /// move: anything already held, already asked for or already known to be
    /// missing costs a hash lookup.
    pub fn want(&mut self, key: &Key) {
        if key.url.is_empty() || self.cache.contains_key(key) || self.pending.contains_key(key) {
            return;
        }
        // A picture that failed is asked for again, but not immediately: a
        // host that is down stays down for longer than one scroll.
        if let Some(when) = self.failed.get(key) {
            if when.elapsed() < RETRY_AFTER {
                return;
            }
            self.failed.remove(key);
        }
        self.pending.insert(key.clone(), ());
        let _ = self.wanted.send(key.clone());
    }

    /// The picture, if it is here. Marks it as used, which is what keeps the
    /// shelf the remote is on out of the eviction queue.
    pub fn get(&mut self, key: &Key) -> Option<slint::Image> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.cache.get_mut(key)?;
        entry.used = tick;
        Some(slint::Image::from_rgba8(entry.buffer.clone()))
    }

    /// Moves whatever the worker finished into the cache. Returns true if
    /// anything arrived -- a picture, or one given up on, which settles it
    /// as much as its arrival would (`settled`) -- which is the caller's
    /// signal to repaint the window.
    pub fn collect(&mut self) -> bool {
        let mut changed = false;
        let mut arrived = false;

        while let Ok(done) = self.done.try_recv() {
            match done {
                Done::Ready(key, buffer) => {
                    self.pending.remove(&key);
                    let bytes = buffer.width() as usize * buffer.height() as usize * 4;
                    self.tick += 1;
                    self.bytes += bytes;
                    self.cache.insert(
                        key,
                        Entry {
                            buffer,
                            bytes,
                            used: self.tick,
                        },
                    );
                    changed = true;
                }
                Done::Failed(key) => {
                    self.pending.remove(&key);
                    self.failed.insert(key, std::time::Instant::now());
                    arrived = true;
                }
            }
        }

        if changed {
            self.evict();
        }
        changed || arrived
    }

    /// Least-recently-used, by bytes. Linear in the number of held pictures,
    /// which is a few hundred; a heap here would be more code than it saves.
    fn evict(&mut self) {
        while self.bytes > CPU_BUDGET_BYTES {
            let Some(victim) = self
                .cache
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = self.cache.remove(&victim) {
                self.bytes -= entry.bytes;
            }
        }
    }

    /// Whether the picture is as it will be for now without the network:
    /// here, given up on, or not on disk. One on disk is only a decode away,
    /// and a screen going up waits for it (`App::board_first_screen`); one
    /// that has to be downloaded is not waited for.
    pub fn settled(&self, key: &Key) -> bool {
        key.url.is_empty()
            || self.cache.contains_key(key)
            || self.failed.contains_key(key)
            || !on_disk(&self.dir, &key.url)
    }

    /// Where a picture is, for the timeline: held (decoded, in memory),
    /// pending (asked for), failed, disk (on disk, not asked for) or absent.
    pub fn state(&self, key: &Key) -> &'static str {
        if self.cache.contains_key(key) {
            "held"
        } else if self.pending.contains_key(key) {
            "pending"
        } else if self.failed.contains_key(key) {
            "failed"
        } else if on_disk(&self.dir, &key.url) {
            "disk"
        } else {
            "absent"
        }
    }

    /// For the metrics line.
    pub fn held_mb(&self) -> u64 {
        (self.bytes / (1024 * 1024)) as u64
    }
}

type Poke = std::sync::Arc<dyn Fn() + Send + Sync>;

fn worker(dir: PathBuf, wanted: Receiver<Key>, done: Sender<Done>, poke: Poke) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("mediabox-tv.art no runtime: {e}");
            return;
        }
    };

    runtime.block_on(async move {
        prune_disk(&dir).await;

        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
            .user_agent("MediaBox/1.0")
            .build()
        {
            Ok(client) => client,
            Err(e) => {
                eprintln!("mediabox-tv.art no http client: {e}");
                return;
            }
        };

        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(IN_FLIGHT));
        // A picture on disk is a read and a decode: it does not wait behind
        // downloads holding every one of `gate`'s places for as long as a
        // slow host takes (a screen going up waits for it, `settled`).
        let disk_gate = std::sync::Arc::new(tokio::sync::Semaphore::new(IN_FLIGHT));
        let tally = std::sync::Arc::new(std::sync::Mutex::new(Tally::default()));

        // The channel is synchronous and this is an async context, so the
        // blocking receive is moved off the runtime's own threads.
        let (queue_tx, mut queue_rx) = tokio::sync::mpsc::unbounded_channel::<Key>();
        std::thread::Builder::new()
            .name("mediabox-tv-art-q".into())
            .spawn(move || {
                while let Ok(key) = wanted.recv() {
                    if queue_tx.send(key).is_err() {
                        break;
                    }
                }
            })
            .expect("the artwork queue could not be started");

        while let Some(key) = queue_rx.recv().await {
            let client = client.clone();
            let dir = dir.clone();
            let done = done.clone();
            let gate = gate.clone();
            let disk_gate = disk_gate.clone();
            let poke = poke.clone();
            let tally = tally.clone();
            let queued = std::time::Instant::now();

            tokio::spawn(async move {
                // On disk: read and decoded under a disk place, which no
                // download holds. Not readable there after all: the place
                // is given back before the network is asked, under one of
                // the network's own.
                let mut kept = None;
                if on_disk(&dir, &key.url) {
                    let Ok(_permit) = disk_gate.acquire().await else {
                        return;
                    };
                    let waited = queued.elapsed();
                    match fetch_and_decode(&client, &dir, &key, false).await {
                        Err(why) if why == NOT_ON_DISK => {}
                        answer => kept = Some((waited, answer)),
                    }
                }
                let (waited, answer) = match kept {
                    Some(kept) => kept,
                    None => {
                        let Ok(_permit) = gate.acquire().await else {
                            return;
                        };
                        let waited = queued.elapsed();
                        (waited, fetch_and_decode(&client, &dir, &key, true).await)
                    }
                };
                tally
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .note(&key, waited, &answer);
                let answer = match answer {
                    Ok(fetched) => Done::Ready(key, fetched.buffer),
                    Err(_) => Done::Failed(key),
                };
                if done.send(answer).is_ok() {
                    poke();
                }
            });
        }
    });
}

/// A picture fetched and decoded, and what each part took.
struct Fetched {
    buffer: SharedPixelBuffer<Rgba8Pixel>,
    from_disk: bool,
    fetch: std::time::Duration,
    decode: std::time::Duration,
}

/// What the artwork pipeline has done since it last said so: enough to tell
/// a slow host from a long queue from a slow decode, and a failure from a
/// picture that never came. Said every `TALLY_EVERY` pictures; a backdrop or a
/// failure is said on its own line as it happens.
#[derive(Default)]
struct Tally {
    waited: Vec<u128>,
    fetched: Vec<u128>,
    decoded: Vec<u128>,
    from_disk: usize,
    failed: usize,
}

const TALLY_EVERY: usize = 50;

impl Tally {
    fn note(&mut self, key: &Key, waited: std::time::Duration, answer: &Result<Fetched, String>) {
        let host = host_of(&key.url);
        match answer {
            Ok(fetched) => {
                self.waited.push(waited.as_millis());
                self.fetched.push(fetched.fetch.as_millis());
                self.decoded.push(fetched.decode.as_millis());
                self.from_disk += usize::from(fetched.from_disk);
                if key.width == crate::state::BACKDROP_WIDTH {
                    eprintln!(
                        "mediabox-tv.art backdrop host={host} queued_ms={} {}_ms={} decode_ms={}",
                        waited.as_millis(),
                        if fetched.from_disk { "disk" } else { "net" },
                        fetched.fetch.as_millis(),
                        fetched.decode.as_millis()
                    );
                }
            }
            Err(why) => {
                self.failed += 1;
                eprintln!(
                    "mediabox-tv.art failed width={} host={host} queued_ms={}: {why}; asked again after {} s",
                    key.width,
                    waited.as_millis(),
                    RETRY_AFTER.as_secs()
                );
            }
        }
        if self.waited.len() + self.failed >= TALLY_EVERY {
            let tell = |values: &mut Vec<u128>| {
                values.sort_unstable();
                let at = |q: f64| {
                    values
                        .get(((values.len() as f64 - 1.0) * q).round() as usize)
                        .copied()
                        .unwrap_or(0)
                };
                format!(
                    "p50={} p95={} max={}",
                    at(0.5),
                    at(0.95),
                    values.last().copied().unwrap_or(0)
                )
            };
            eprintln!(
                "mediabox-tv.art n={} from_disk={} failed={} queued_ms {} fetch_ms {} decode_ms {}",
                self.waited.len() + self.failed,
                self.from_disk,
                self.failed,
                tell(&mut self.waited),
                tell(&mut self.fetched),
                tell(&mut self.decoded)
            );
            *self = Tally::default();
        }
    }
}

/// The host of a picture's URL, for a log line: the path can carry a key.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

/// What `fetch_and_decode` says when the network is not to be asked and
/// the picture is not readable on disk.
const NOT_ON_DISK: &str = "not on disk";

async fn fetch_and_decode(
    client: &reqwest::Client,
    dir: &Path,
    key: &Key,
    network: bool,
) -> Result<Fetched, String> {
    let path = dir.join(digest(&key.url));
    let began = std::time::Instant::now();
    let mut from_disk = true;

    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ if !network => return Err(NOT_ON_DISK.into()),
        _ => {
            from_disk = false;
            let response = client.get(&key.url).send().await.map_err(|e| {
                format!(
                    "not fetched after {} ms ({})",
                    began.elapsed().as_millis(),
                    reqwest_why(&e)
                )
            })?;
            if !response.status().is_success() {
                return Err(format!("HTTP {}", response.status().as_u16()));
            }
            let bytes = response
                .bytes()
                .await
                .map_err(|e| {
                    format!(
                        "body cut after {} ms ({})",
                        began.elapsed().as_millis(),
                        reqwest_why(&e)
                    )
                })?
                .to_vec();
            if bytes.is_empty() {
                return Err("empty body".into());
            }
            // Written through a temporary and renamed: two shelves can want the
            // same backdrop, and a half-written file read by the other is a
            // picture that decodes to nothing.
            let temporary = path.with_extension("part");
            if let Ok(mut file) = std::fs::File::create(&temporary) {
                if file.write_all(&bytes).is_ok() {
                    let _ = std::fs::rename(&temporary, &path);
                } else {
                    let _ = std::fs::remove_file(&temporary);
                }
            }
            bytes
        }
    };

    let fetch = began.elapsed();
    let width = key.width;
    let decoding = std::time::Instant::now();
    let buffer = tokio::task::spawn_blocking(move || decode(&bytes, width))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| "does not decode".to_string())?;
    Ok(Fetched {
        buffer,
        from_disk,
        fetch,
        decode: decoding.elapsed(),
    })
}

/// Why a request failed, without its URL.
fn reqwest_why(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "could not connect"
    } else {
        "transport error"
    }
}

fn decode(bytes: &[u8], target_width: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let decoded = image::load_from_memory(bytes).ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 {
        return None;
    }

    // Never upscale. A 300-wide poster stretched to 480 is the same picture
    // with more pixels to push, and the panel is doing that anyway.
    let width = target_width.min(w).max(1);
    let height = ((h as u64 * width as u64) / w as u64).max(1) as u32;

    let rgba = if width == w {
        decoded.into_rgba8()
    } else {
        image::imageops::resize(
            &decoded.into_rgba8(),
            width,
            height,
            image::imageops::FilterType::Triangle,
        )
    };

    Some(SharedPixelBuffer::clone_from_slice(
        rgba.as_raw(),
        width,
        height,
    ))
}

/// Whether a picture's bytes are kept on disk: a file with something in it.
/// An empty one is a download that never finished, and is fetched again.
fn on_disk(dir: &Path, url: &str) -> bool {
    std::fs::metadata(dir.join(digest(url))).is_ok_and(|meta| meta.len() > 0)
}

fn digest(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Keeps the download cache under its budget, oldest first. Run once, at
/// startup: the cache grows by a few megabytes a session and a sweep per
/// request would cost more than it reclaims.
async fn prune_disk(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();

    let total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if total <= DISK_BUDGET_BYTES {
        return;
    }

    files.sort_by_key(|(modified, _, _)| *modified);
    let mut over = total - DISK_BUDGET_BYTES;
    for (_, len, path) in files {
        if over == 0 {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            over = over.saturating_sub(len);
        }
    }
}

/// A logo cut to its ink, as stremio-web's `Logo` draws one: the rows and
/// columns whose alpha is over 16 bound it, and the transparent margin a
/// catalogue's logo carries is dropped, so its box is the shape of what is
/// drawn. `None` when nothing in it is drawn; the picture itself when it has
/// no margin to drop.
pub fn ink(buffer: &SharedPixelBuffer<Rgba8Pixel>) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let (w, h) = (buffer.width() as usize, buffer.height() as usize);
    let pixels = buffer.as_slice();
    let (mut left, mut right, mut top, mut bottom) = (w, 0usize, h, 0usize);
    let mut any = false;
    for y in 0..h {
        for x in 0..w {
            if pixels[y * w + x].a > 16 {
                any = true;
                left = left.min(x);
                right = right.max(x);
                top = top.min(y);
                bottom = bottom.max(y);
            }
        }
    }
    if !any {
        return None;
    }
    let (iw, ih) = (right - left + 1, bottom - top + 1);
    if iw == w && ih == h {
        return Some(buffer.clone());
    }
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(iw as u32, ih as u32);
    let dest = out.make_mut_slice();
    for y in 0..ih {
        let from = (top + y) * w + left;
        dest[y * iw..(y + 1) * iw].copy_from_slice(&pixels[from..from + iw]);
    }
    Some(out)
}

/// The picture through CSS's `filter: blur(radius)` where it is drawn
/// `shown_width` px across: a Gaussian of that standard deviation, worked at
/// a quarter of the picture's size and drawn back up.
pub fn blurred(
    buffer: &SharedPixelBuffer<Rgba8Pixel>,
    radius: f32,
    shown_width: f32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (buffer.width(), buffer.height());
    let source = image::RgbaImage::from_raw(w, h, buffer.as_bytes().to_vec()).expect("a whole picture");
    let small_w = (w / 4).max(1);
    let small_h = ((h as u64 * small_w as u64) / w as u64).max(1) as u32;
    let small = image::imageops::resize(&source, small_w, small_h, image::imageops::FilterType::Triangle);
    let sigma = radius * small_w as f32 / shown_width.max(1.0);
    let blurred = image::imageops::blur(&small, sigma);
    SharedPixelBuffer::clone_from_slice(blurred.as_raw(), small_w, small_h)
}

/// A logo's `filter: drop-shadow(0 2px 14px rgba(0, 0, 0, 0.4))`: its ink
/// in black at 0.4, blurred by `sigma` px of the logo's own (a CSS blur
/// radius is twice the deviation), on a canvas `pad` px larger on every
/// side -- returned with it, for drawing it where the logo is.
pub fn logo_shadow(buffer: &SharedPixelBuffer<Rgba8Pixel>, sigma: f32) -> (SharedPixelBuffer<Rgba8Pixel>, u32) {
    let (w, h) = (buffer.width(), buffer.height());
    // Made smaller, down to a quarter of the logo's size, for as long as its
    // blur is a few px wide there: a shadow has no detail. At the logo's own
    // size it took a tenth of a second of the interface's thread (RK3588).
    let k = (4.0 / sigma.max(1.0)).clamp(0.25, 1.0);
    let (sw, sh) = (((w as f32 * k).round() as u32).max(1), ((h as f32 * k).round() as u32).max(1));
    let small_sigma = sigma * k;
    let pad_small = (small_sigma * 3.0).ceil() as u32;
    let source = image::RgbaImage::from_raw(w, h, buffer.as_bytes().to_vec()).expect("a whole picture");
    let small = image::imageops::resize(&source, sw, sh, image::imageops::FilterType::Triangle);
    let mut canvas = image::RgbaImage::new(sw + pad_small * 2, sh + pad_small * 2);
    for (x, y, p) in small.enumerate_pixels() {
        let a = (f32::from(p[3]) * 0.4).round() as u8;
        canvas.put_pixel(x + pad_small, y + pad_small, image::Rgba([0, 0, 0, a]));
    }
    let blurred = image::imageops::blur(&canvas, small_sigma.max(0.5));
    let pad = (pad_small as f32 / k).round() as u32;
    (SharedPixelBuffer::clone_from_slice(blurred.as_raw(), blurred.width(), blurred.height()), pad)
}

#[cfg(test)]
mod shadow_tests {
    use super::*;

    /// The shadow is made small, and is the one its own size would give: as
    /// dark in the middle of the ink, and gone at the edge of the canvas.
    #[test]
    fn a_logos_shadow_is_small_and_in_its_place() {
        let (w, h) = (640, 160);
        let solid = vec![image::Rgba([255u8, 255, 255, 255]).0; (w * h) as usize].concat();
        let logo = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&solid, w, h);
        let (shadow, pad) = logo_shadow(&logo, 16.0);
        assert!(shadow.width() * shadow.height() <= w * h / 4, "{}x{}", shadow.width(), shadow.height());
        // Drawn over the logo and `pad` around it.
        let scale = shadow.width() as f32 / (w + 2 * pad) as f32;
        assert!((shadow.height() as f32 / (h + 2 * pad) as f32 - scale).abs() < 0.01);
        let at = |x: f32, y: f32| {
            let (x, y) = ((x * scale) as u32, (y * scale) as u32);
            shadow.as_slice()[(y * shadow.width() + x) as usize].a
        };
        let p = pad as f32;
        assert!(at(p + 320.0, p + 80.0).abs_diff(102) <= 1, "0.4 of 255");
        assert!(at(p, p + 80.0).abs_diff(51) <= 8, "half of it at the ink's edge");
        assert!(at(1.0, 1.0) <= 1);
    }
}

/// The spotlight's backdrop as its `.art` shows it (Board/Spotlight.less),
/// `width` by `height` px: the picture covering it at `object-position:
/// 72% 22%`, under `.scrim` -- the scrim colour (rgb(12, 11, 17)) from the
/// left at 88 %, 70 % at 22 %, 38 % at 42 %, 10 % at 60 % and none from 74 % --
/// and through the mask down it: nothing at the top, 0.8 at `nav` - 1.1rem,
/// all of it from `nav` + 2.5rem to 68 %, 0.55 at 84 % and nothing at the
/// foot. `nav` and `rem` in the same px. Slint has neither mask nor
/// object-position, so both are in the picture.
pub fn spotlight_art(
    buffer: &SharedPixelBuffer<Rgba8Pixel>,
    width: u32,
    height: u32,
    nav: f32,
    rem: f32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (buffer.width() as f32, buffer.height() as f32);
    let (width, height) = (width.max(1), height.max(1));
    // `object-fit: cover`, then where the overflow is kept.
    let scale = (width as f32 / w).max(height as f32 / h);
    let (sw, sh) = (w * scale, h * scale);
    let (ox, oy) = ((sw - width as f32) * 0.72, (sh - height as f32) * 0.22);
    let source = image::RgbaImage::from_raw(buffer.width(), buffer.height(), buffer.as_bytes().to_vec())
        .expect("a whole picture");
    let scaled = image::imageops::resize(
        &source,
        sw.round().max(1.0) as u32,
        sh.round().max(1.0) as u32,
        image::imageops::FilterType::Triangle,
    );
    let ramp = |stops: &[(f32, f32)], at: f32| -> f32 {
        if at <= stops[0].0 {
            return stops[0].1;
        }
        for pair in stops.windows(2) {
            let ((a, va), (b, vb)) = (pair[0], pair[1]);
            if at <= b {
                return if b > a { va + (vb - va) * (at - a) / (b - a) } else { vb };
            }
        }
        stops[stops.len() - 1].1
    };
    let scrim = [(0.0, 0.88), (0.22, 0.70), (0.42, 0.38), (0.60, 0.10), (0.74, 0.0)];
    let hf = height as f32;
    let mask = [
        (0.0, 0.0),
        ((nav - 1.1 * rem) / hf, 0.8),
        ((nav + 2.5 * rem) / hf, 1.0),
        (0.68, 1.0),
        (0.84, 0.55),
        (1.0, 0.0),
    ];
    let ink = [12.0f32, 11.0, 17.0];
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let pixels = out.make_mut_slice();
    for y in 0..height {
        let alpha = ramp(&mask, y as f32 / hf);
        let sy = ((y as f32 + oy) as u32).min(scaled.height() - 1);
        for x in 0..width {
            let a = ramp(&scrim, x as f32 / width as f32);
            let sx = ((x as f32 + ox) as u32).min(scaled.width() - 1);
            let p = scaled.get_pixel(sx, sy).0;
            let mix = |c: u8, k: usize| (c as f32 * (1.0 - a) + ink[k] * a).round() as u8;
            pixels[(y * width + x) as usize] = Rgba8Pixel {
                r: mix(p[0], 0),
                g: mix(p[1], 1),
                b: mix(p[2], 2),
                a: (alpha * 255.0).round() as u8,
            };
        }
    }
    out
}

/// What stremio-web's stream panel shows of the backdrop through
/// `backdrop-filter: blur(8px) saturate(1.2)`: the picture blurred with a
/// Gaussian of 8 CSS px -- drawn at a quarter of the 1920 px it is shown at,
/// so 2 px here, and drawn back up -- and saturated by CSS's own matrix
/// (Filter Effects, `saturate`).
pub fn frosted(
    buffer: &SharedPixelBuffer<Rgba8Pixel>,
    shown_width: f32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (buffer.width(), buffer.height());
    let source =
        image::RgbaImage::from_raw(w, h, buffer.as_bytes().to_vec()).expect("a whole picture");
    let small_w = (w / 4).max(1);
    let small_h = ((h as u64 * small_w as u64) / w as u64).max(1) as u32;
    let small = image::imageops::resize(
        &source,
        small_w,
        small_h,
        image::imageops::FilterType::Triangle,
    );
    let sigma = 8.0 * small_w as f32 / shown_width.max(1.0);
    let mut blurred = image::imageops::blur(&small, sigma);
    let s = 1.2f32;
    let m = [
        [0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s],
    ];
    for pixel in blurred.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let (r, g, b) = (r as f32, g as f32, b as f32);
        let out = |row: [f32; 3]| {
            (row[0] * r + row[1] * g + row[2] * b)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        pixel.0 = [out(m[0]), out(m[1]), out(m[2]), a];
    }
    SharedPixelBuffer::clone_from_slice(blurred.as_raw(), small_w, small_h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mediabox-tv-images-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Collects until `done` or five seconds: what came, as `collect` said.
    fn collect_until(images: &mut ImageManager, done: impl Fn(&ImageManager) -> bool) -> bool {
        let began = std::time::Instant::now();
        let mut said = false;
        while !done(images) && began.elapsed() < std::time::Duration::from_secs(5) {
            said |= images.collect();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        said
    }

    /// A picture on disk that does not decode settles it as much as one
    /// that does: `collect` says so, and a screen waiting on it is woken.
    #[test]
    fn a_picture_given_up_on_is_said_to_have_arrived() {
        let dir = scratch("failed");
        let key = Key::new("http://127.0.0.1:9/broken.jpg", 100);
        std::fs::write(dir.join(digest(&key.url)), b"not a picture").unwrap();
        let mut images = ImageManager::new(&dir, || {});
        images.want(&key);
        assert!(collect_until(&mut images, |images| images.failed.contains_key(&key)));
        assert!(images.settled(&key));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Empty files in the cache for pictures whose host never answers: their
    /// downloads go under the network's places, and a picture that is on
    /// disk is not held up behind them.
    #[test]
    fn an_empty_file_on_disk_is_downloaded_under_a_network_place() {
        let dir = scratch("empty");
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let mut images = ImageManager::new(&dir, || {});
        for n in 0..IN_FLIGHT * 2 {
            let key = Key::new(&format!("http://127.0.0.1:{port}/{n}.jpg"), 100);
            std::fs::write(dir.join(digest(&key.url)), b"").unwrap();
            images.want(&key);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let key = Key::new("http://127.0.0.1:9/on-disk.png", 4);
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(dir.join(digest(&key.url)), png).unwrap();
        images.want(&key);
        collect_until(&mut images, |images| images.cache.contains_key(&key));
        assert!(images.cache.contains_key(&key), "the picture on disk waited behind downloads holding disk places");
        drop(silent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty file in the cache is no picture on disk: a screen going up
    /// does not wait for it, and it is not said to be on disk.
    #[test]
    fn an_empty_file_in_the_cache_is_not_a_picture_on_disk() {
        let dir = scratch("settled");
        let images = ImageManager::new(&dir, || {});
        let key = Key::new("http://127.0.0.1:9/empty.jpg", 100);
        std::fs::write(dir.join(digest(&key.url)), b"").unwrap();
        assert!(images.settled(&key));
        assert_eq!(images.state(&key), "absent");
        std::fs::write(dir.join(digest(&key.url)), b"x").unwrap();
        assert!(!images.settled(&key));
        assert_eq!(images.state(&key), "disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Downloads held up on a host that never answers do not hold up a
    /// picture that is on disk.
    #[test]
    fn a_picture_on_disk_does_not_wait_behind_downloads() {
        let dir = scratch("disk");
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let mut images = ImageManager::new(&dir, || {});
        for n in 0..IN_FLIGHT * 2 {
            images.want(&Key::new(&format!("http://127.0.0.1:{port}/{n}.jpg"), 100));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let key = Key::new("http://127.0.0.1:9/on-disk.png", 4);
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(dir.join(digest(&key.url)), png).unwrap();
        images.want(&key);
        collect_until(&mut images, |images| images.cache.contains_key(&key));
        assert!(images.cache.contains_key(&key), "the picture on disk waited behind the downloads");
        drop(silent);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
