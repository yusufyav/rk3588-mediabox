//! A response body produced while it is sent (`Response.stream` in
//! `media/api.py`), and the clocks the worker measures with.
//!
//! A stream is pulled one chunk at a time by whoever sends it, so nothing
//! reads ahead of the client: the sender waits on the client, the stream on
//! the sender. Dropping it is closing it, whether the body ended, the client
//! went away, or the response was never sent; every stream releases what it
//! holds in `Drop`.

/// One response body, chunk by chunk. `None` is the end.
pub trait Chunks: Send {
    fn next_chunk(&mut self) -> Option<Vec<u8>>;
}

/// Any iterator of byte blocks as a stream.
pub struct IterChunks<I>(pub I);

impl<I: Iterator<Item = Vec<u8>> + Send> Chunks for IterChunks<I> {
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        self.0.next()
    }
}

/// Reads a stream to its end.
pub fn collect(mut chunks: Box<dyn Chunks>) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(chunk) = chunks.next_chunk() {
        body.extend_from_slice(&chunk);
    }
    body
}

/// `time.monotonic()`: `CLOCK_MONOTONIC`, in seconds.
pub fn monotonic() -> f64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid, writable timespec for the whole call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as f64 + now.tv_nsec as f64 / 1e9
}

/// `time.time()`.
pub fn wall() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}
