//! Shared helpers for the integration tests. Not every helper is used by every
//! test binary, so unused code here is expected.
#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A per-test scratch directory under the temp folder.
/// Each test passes its own tag, so parallel tests never share a directory.
pub fn fixture(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kkmp-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write a real, decodable 16-bit mono PCM WAV of `secs` seconds so tests can
/// exercise the decoder and the audio device instead of trusting mocks.
pub fn write_wav(path: &Path, secs: f32) {
    let rate = 8_000u32;
    let n = (rate as f32 * secs) as usize;
    let data_len = n * 2;
    let mut out: Vec<u8> = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for i in 0..n {
        let t = i as f32 / rate as f32;
        let v = (8_000.0 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(&out).unwrap();
    f.flush().ok();
}

/// Poll until `pred` holds or `timeout` elapses. Audio work happens on another
/// thread on a ~60 ms tick, so fixed sleeps make these tests flaky; waiting on
/// a condition does not.
pub fn wait_for<F: FnMut() -> bool>(mut pred: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Tests that touch the sound card must not run at the same time: a second
/// `OutputStream` can fail or starve the first one, which looks like a bug in
/// the player but is just device contention.
///
/// Usage: `let _serial = helpers::audio_lock();` at the top of the test.
pub fn audio_lock() -> impl Drop {
    use std::sync::{Mutex, MutexGuard, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let mutex = LOCK.get_or_init(|| Mutex::new(()));
    // A panicking test poisons the lock; later tests should still run.
    let guard: MutexGuard<'_, ()> = mutex.lock().unwrap_or_else(|e| e.into_inner());
    guard
}
