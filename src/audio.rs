use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::track::{ImageSpan, TrackRef};
use rodio::{OutputStream, Sink};

/// Sentinel for "no track selected".
/// Lock a mutex, ignoring poisoning: a panicked worker must not take the
/// whole player down with it, and the guarded fields are plain state rather
/// than invariants.
fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub const NONE: usize = usize::MAX;

/// Spectrum bands behind the header equalizer, low to high.
pub const VIZ_BANDS: usize = 16;

/// Centre frequency of each band in Hz: log-spaced over the audible range so
/// lows, mids and highs each get a fair share of the wave.
const VIZ_FREQS: [f32; VIZ_BANDS] = [
    40.0, 59.0, 87.0, 129.0, 191.0, 282.0, 416.0, 615.0, 909.0, 1343.0, 1985.0, 2934.0, 4335.0,
    6406.0, 9467.0, 13989.0,
];

/// Peak envelope below which a band counts as silent and its glyph falls
/// flat, so room noise between tracks does not keep the wave dancing.
const VIZ_GATE: f32 = 0.03;

/// Resonator damping: closer to 1 means a narrower, more selective band.
const DAMPING: f32 = 0.985;

/// Commands from the UI thread to the audio worker.
#[derive(Debug, Clone)]
pub enum Cmd {
    /// Play a file, or - with `entry` - the named file *inside* a zip/rar
    /// archive at `path`. `paused` loads the track *without* starting audio,
    /// so resuming a paused session never leaks a blip of sound: the flag is
    /// part of the command, so the worker applies it before the first sample
    /// instead of racing a later Pause.
    Play {
        track: TrackRef,
        paused: bool,
    },
    Pause,
    Resume,
    Stop,
    Seek(Duration),
    SetVolume(f32),
    Quit,
}

/// Events from the audio worker back to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The current track played to its end.
    Finished { path: PathBuf },
    /// The file could not be opened or decoded.
    DecodeFailed { path: PathBuf },
    /// A seek was attempted but did not land: the format has no usable
    /// seek table, or the reader refused the position.
    SeekFailed { path: PathBuf },
}

/// Cross-thread state: atomics plus one tiny mutex, so the UI thread can never
/// block on the audio thread.
#[derive(Debug, Default)]
struct Shared {
    playing: AtomicUsize,
    position_ms: AtomicU64,
    paused: AtomicBool,
    /// True while the worker is opening a track (decoding, or decompressing a
    /// solid 7z entry): the UI paints a loading screen over the silence.
    loading: AtomicBool,
    audio_dead: AtomicBool,
    /// True when the worker thread died of a panic rather than a clean exit:
    /// the no-device banner would be a lie here, so the UI says so instead.
    worker_lost: AtomicBool,
    volume_permille: AtomicU64,
    audio_error: Mutex<Option<String>>,
    /// What a live stream most recently said it is playing. Cleared whenever
    /// a new track loads, so a file never inherits the last station's title.
    radio_meta: Arc<Mutex<Option<crate::stream::RadioMeta>>>,
    /// What the current station says it broadcasts - rate, bitrate, channels.
    /// Stated once when the stream opens and cleared with [`Self::radio_meta`],
    /// because it belongs to one connection rather than to the playlist.
    broadcast: Arc<Mutex<Option<crate::stream::Broadcast>>>,
    /// Latest spectrum for the header equalizer, published by the playback
    /// thread and read once per UI frame. An Arc so the sample tap on the
    /// playback thread can hold a handle.
    viz: Arc<Mutex<VizShared>>,
}

/// The published spectrum plus when it was last refreshed, so the UI can
/// tell "quiet" from "stale".
#[derive(Debug)]
struct VizShared {
    bands: [f32; VIZ_BANDS],
    at: Instant,
}

impl Default for VizShared {
    fn default() -> Self {
        Self {
            bands: [0.0; VIZ_BANDS],
            at: Instant::now(),
        }
    }
}

/// One band: a damped two-pole resonator peaked at a centre frequency, with
/// an envelope that follows how loud that band is right now.
#[derive(Debug, Clone, Copy)]
struct Band {
    freq: f32,
    coef: f32,
    r2: f32,
    q1: f32,
    q2: f32,
    env: f32,
    /// Slow maximum of the envelope: what each band has been sounding at
    /// recently. Levels are measured against it, not in absolute terms, so
    /// a bass-heavy mix cannot pin the left half of the wave for ever.
    peak: f32,
    /// Per-sample decay of the peak memory, set from the device rate.
    peak_decay: f32,
}

impl Band {
    fn new(freq: f32) -> Self {
        Self {
            freq,
            coef: 0.0,
            r2: DAMPING * DAMPING,
            q1: 0.0,
            q2: 0.0,
            env: 0.0,
            peak: 0.0,
            peak_decay: 1.0,
        }
    }

    fn tune(&mut self, rate: u32) {
        let theta = 2.0 * std::f32::consts::PI * self.freq / rate as f32;
        self.coef = 2.0 * DAMPING * theta.cos();
        // The peak memory forgets itself over a few seconds: long enough to
        // read as "how loud has this band been", short enough to follow a
        // song's moods.
        self.peak_decay = (-0.25 / rate as f32).exp();
    }

    fn reset(&mut self) {
        self.q1 = 0.0;
        self.q2 = 0.0;
        self.env = 0.0;
        self.peak = 0.0;
    }
}

/// Samples between two publishes to the UI (~6 ms at 44.1 kHz).
const VIZ_PUBLISH: usize = 256;

/// Taps the samples that actually reach the device and turns them into band
/// levels. Lives on the playback thread; publishes into the shared state the
/// UI reads once per frame.
#[derive(Debug)]
struct VizTap {
    bands: [Band; VIZ_BANDS],
    /// 0 until the first sample reveals the real rate, so tuning happens.
    rate: u32,
    since: usize,
    out: Arc<Mutex<VizShared>>,
}

impl VizTap {
    fn new(out: Arc<Mutex<VizShared>>) -> Self {
        Self {
            bands: std::array::from_fn(|i| Band::new(VIZ_FREQS[i])),
            rate: 0,
            since: VIZ_PUBLISH,
            out,
        }
    }

    fn push(&mut self, x: f32, rate: u32) {
        if rate != self.rate {
            self.rate = rate;
            for b in self.bands.iter_mut() {
                b.tune(rate);
            }
        }
        for b in self.bands.iter_mut() {
            let y = x + b.coef * b.q1 - b.r2 * b.q2;
            b.q2 = b.q1;
            b.q1 = y;
            // Envelope follower: instant attack, ~125 ms release.
            b.env = (b.env * (-8.0 / rate as f32).exp()).max(y.abs());
            // The peak memory is what each glyph is measured against, so no
            // band can pin the wave in absolute terms.
            b.peak = b.env.max(b.peak * b.peak_decay);
        }
        self.since += 1;
        if self.since >= VIZ_PUBLISH {
            self.since = 0;
            // A band's glyph shows how loud it is right now relative to its
            // own recent self, gated by silence: absolute levels would pin
            // the bass bands for the whole track.
            let bands = self.bands.map(|b| {
                let rel = (b.env / b.peak.max(1e-5)).sqrt();
                let gate = (b.peak / VIZ_GATE).clamp(0.0, 1.0);
                (rel * gate).clamp(0.0, 1.0)
            });
            if let Ok(mut g) = self.out.lock() {
                g.bands = bands;
                g.at = Instant::now();
            }
        }
    }

    /// A seek or a new track starts the envelopes from silence.
    fn reset(&mut self) {
        for b in self.bands.iter_mut() {
            b.reset();
        }
        self.since = VIZ_PUBLISH;
    }
}

/// Forwards everything to the inner source while feeding every sample to the
/// equalizer tap, so the header animation reacts to what actually plays.
struct VizSource<S: rodio::source::Source<Item = f32>> {
    inner: S,
    tap: VizTap,
}

impl<S: rodio::source::Source<Item = f32>> Iterator for VizSource<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let x = self.inner.next()?;
        self.tap.push(x, self.inner.sample_rate());
        Some(x)
    }
}

impl<S: rodio::source::Source<Item = f32>> rodio::source::Source for VizSource<S> {
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }
    fn channels(&self) -> u16 {
        self.inner.channels()
    }
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.tap.reset();
        self.inner.try_seek(pos)
    }
}

/// Owns one slice of a shared album image for a cue-sheet pseudo-track:
/// drops the audio before `start_ms`, stops at `end_ms`, and keeps every
/// position and seek relative to the track. Without the stop the image's
/// remaining tracks would keep playing after this one is over.
struct SkipSource<S: rodio::source::Source<Item = f32>> {
    inner: S,
    /// Interleaved samples to discard before the first one the device hears.
    skip: usize,
    /// Interleaved samples after which the pseudo-track is over.
    end: Option<usize>,
    /// Absolute position in the image, in interleaved samples.
    pos: usize,
    skip_dur: Duration,
    skip_ms: u64,
    /// The track's own length, when the span says where it ends.
    span_dur: Option<Duration>,
}

impl<S: rodio::source::Source<Item = f32>> SkipSource<S> {
    fn new(inner: S, span: ImageSpan) -> Self {
        let rate = inner.sample_rate() as u64;
        let ch = inner.channels() as usize;
        let frames = |ms: u64| (ms.saturating_mul(rate) / 1000) as usize * ch;
        let start = frames(span.start_ms);
        let end = span.end_ms.map(frames);
        let span_dur = span
            .end_ms
            .map(|e| Duration::from_millis(e.saturating_sub(span.start_ms)));
        Self {
            inner,
            skip: start,
            end,
            // Nothing consumed yet: the skip loop walks pos up to `start`.
            pos: 0,
            skip_dur: Duration::from_millis(span.start_ms),
            skip_ms: span.start_ms,
            span_dur,
        }
    }
}

impl<S: rodio::source::Source<Item = f32>> Iterator for SkipSource<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        while self.skip > 0 {
            self.skip -= 1;
            self.inner.next()?;
            self.pos += 1;
        }
        if self.end.is_some_and(|end| self.pos >= end) {
            return None;
        }
        let x = self.inner.next()?;
        self.pos += 1;
        Some(x)
    }
}

impl<S: rodio::source::Source<Item = f32>> rodio::source::Source for SkipSource<S> {
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }
    fn channels(&self) -> u16 {
        self.inner.channels()
    }
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        match self.span_dur {
            Some(d) => Some(d),
            None => self
                .inner
                .total_duration()
                .map(|d| d.saturating_sub(self.skip_dur)),
        }
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        let ms = pos.as_millis() as u64 + self.skip_ms;
        self.inner.try_seek(pos + self.skip_dur)?;
        // The seek lands inside the track already: the pre-roll discard is
        // spent, and replaying it would skip twice.
        self.skip = 0;
        self.pos = (ms.saturating_mul(self.inner.sample_rate() as u64) / 1000) as usize
            * self.inner.channels() as usize;
        Ok(())
    }
}

/// What the worker owes the current track.
enum Phase {
    Idle,
    /// A stop or track-change was requested. `Sink::clear()` blocks until the
    /// queue drains, so it runs as its own step on the worker thread and never
    /// on the UI thread.
    Flush {
        then: Option<TrackRef>,
    },
    Load(TrackRef),
}

/// Handle to the audio worker. The worker owns the `OutputStream` (which is
/// `!Send`) and the `Sink`; the UI only touches atomics and channels.
pub struct Audio {
    tx: Sender<Cmd>,
    events: Receiver<Event>,
    shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
    /// True when there is no usable audio device: playback position is then
    /// driven by a wall-clock timer so the interface remains fully usable.
    pub simulated: bool,
    /// Position bookkeeping when there is no audio device (see `simulated`).
    sim: Mutex<Sim>,
    /// Keeps the output device alive. `OutputStream` is `!Send`, so it cannot
    /// move into the worker thread, but it must not be dropped either: dropping
    /// it disconnects the sink and nothing ever plays.
    _stream: Option<OutputStream>,
}

/// Wall-clock transport used when no audio device exists, so the interface is
/// still fully explorable (seeking, progress bar, auto-advance).
#[derive(Debug, Clone)]
struct Sim {
    path: Option<PathBuf>,
    duration: Option<Duration>,
    start: Instant,
    offset: Duration,
    paused: bool,
}

impl Default for Sim {
    fn default() -> Self {
        Self {
            path: None,
            duration: None,
            start: Instant::now(),
            offset: Duration::ZERO,
            paused: false,
        }
    }
}

/// Recoverable ALSA library warnings seen so far (e.g. "PCM underrun
/// occurred"). The library's default error handler prints them to stderr,
/// which in a TUI lands straight on the alternate screen and wrecks the
/// layout, so `Audio::open` installs a handler that swallows the message and
/// keeps only this counter; the status line mentions it.
static ALSA_UNDERRUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many recoverable ALSA warnings have been swallowed since start.
pub fn alsa_underruns() -> usize {
    ALSA_UNDERRUNS.load(Ordering::Relaxed)
}

/// The part of the silent handler that is plain Rust: count the warnings we
/// care about. Split out so tests can drive it without a sound card. `fmt`
/// is the printf format the library was about to print; the underrun warning
/// carries no arguments, so matching on the format bytes is enough. Returns
/// whether the message was counted.
pub fn note_alsa_message(fmt: &[u8]) -> bool {
    let underrun = fmt.windows(b"underrun".len()).any(|w| w == b"underrun");
    if underrun {
        ALSA_UNDERRUNS.fetch_add(1, Ordering::Relaxed);
    }
    underrun
}

#[cfg(target_os = "linux")]
mod silent_alsa {
    use std::os::raw::{c_char, c_int};

    /// Swallows every ALSA library error message. The C type is variadic; a
    /// non-variadic `extern "C"` fn is ABI-compatible on the SysV platforms
    /// alsa-sys targets (leftover integer arguments arrive in registers this
    /// fn simply does not read), hence the transmute at install time.
    unsafe extern "C" fn handler(
        _file: *const c_char,
        _line: c_int,
        _function: *const c_char,
        _err: c_int,
        fmt: *const c_char,
    ) {
        if !fmt.is_null() {
            let bytes = unsafe { std::ffi::CStr::from_ptr(fmt) }.to_bytes();
            super::note_alsa_message(bytes);
        }
    }

    /// Replace the library's print-to-stderr handler with the silent one.
    pub fn install() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            type Shim =
                unsafe extern "C" fn(*const c_char, c_int, *const c_char, c_int, *const c_char);
            let shim: Shim = handler;
            let variadic: alsa_sys::snd_lib_error_handler_t = unsafe { std::mem::transmute(shim) };
            unsafe {
                alsa_sys::snd_lib_error_set_handler(variadic);
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
mod silent_alsa {
    pub fn install() {}
}

impl Audio {
    /// Open the default output device. With no device available (headless box,
    /// SSH, missing ALSA/Pulse) fall back to a simulated transport and tell the
    /// user why there is no sound, instead of crashing at startup.
    pub fn open() -> Audio {
        // Before anything touches the device: the library's default error
        // handler writes to stderr, which would corrupt the TUI's screen.
        silent_alsa::install();
        let shared = Arc::new(Shared {
            playing: AtomicUsize::new(NONE),
            volume_permille: AtomicU64::new(1000),
            ..Default::default()
        });
        let (tx, rx) = mpsc::channel::<Cmd>();
        let (etx, erx) = mpsc::channel::<Event>();

        let mut handle = None;
        let mut stream_keep = None;
        let mut simulated = false;
        // `KKMP_NO_AUDIO=1` skips the device entirely: handy on a headless box,
        // and it keeps the tests able to exercise the fallback path.
        let force_silent = std::env::var("KKMP_NO_AUDIO")
            .map(|v| v == "1" || v == "true")
            .unwrap_or(false);
        let opened = if force_silent {
            Err(rodio::StreamError::NoDevice)
        } else {
            OutputStream::try_default()
        };
        match opened {
            Ok((stream, out)) => match Sink::try_new(&out) {
                Ok(sink) => {
                    let shared_w = Arc::clone(&shared);
                    let shared_banner = Arc::clone(&shared);
                    handle = Some(thread::spawn(move || {
                        worker_guarded(&shared_banner, || worker(rx, etx, shared_w, sink))
                    }));
                    stream_keep = Some(stream);
                }
                Err(e) => {
                    *lock(&shared.audio_error) = Some(format!("{e}"));
                    shared.audio_dead.store(true, Ordering::SeqCst);
                    simulated = true;
                }
            },
            Err(e) => {
                *lock(&shared.audio_error) = Some(e.to_string());
                shared.audio_dead.store(true, Ordering::SeqCst);
                simulated = true;
            }
        };

        Audio {
            tx,
            events: erx,
            shared,
            handle,
            simulated,
            sim: Mutex::new(Sim::default()),
            _stream: stream_keep,
        }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn play(&self, track: TrackRef) {
        self.play_inner(track, false);
    }

    /// Queue a track but keep it paused - used when restoring a session that
    /// was paused, so nothing is heard until the user presses play.
    pub fn play_paused(&self, track: TrackRef) {
        self.play_inner(track, true);
    }

    fn play_inner(&self, track: TrackRef, paused: bool) {
        if self.simulated {
            let mut sim = lock(&self.sim);
            sim.path = Some(track.path.clone());
            sim.duration = None;
            sim.start = Instant::now();
            sim.offset = Duration::ZERO;
            sim.paused = paused;
            drop(sim);
            self.shared.paused.store(paused, Ordering::SeqCst);
            return;
        }
        self.shared.paused.store(paused, Ordering::SeqCst);
        self.send(Cmd::Play { track, paused });
    }

    pub fn pause(&self) {
        if self.simulated {
            let mut sim = lock(&self.sim);
            if !sim.paused {
                let elapsed = sim.start.elapsed();
                sim.offset += elapsed;
                sim.paused = true;
            }
        } else {
            self.send(Cmd::Pause);
        }
        self.shared.paused.store(true, Ordering::SeqCst);
    }

    pub fn resume(&self) {
        if self.simulated {
            let mut sim = lock(&self.sim);
            if sim.paused {
                sim.start = Instant::now();
                sim.paused = false;
            }
        } else {
            self.send(Cmd::Resume);
        }
        self.shared.paused.store(false, Ordering::SeqCst);
    }

    pub fn stop(&self) {
        if self.simulated {
            let mut sim = lock(&self.sim);
            sim.offset = Duration::ZERO;
            sim.start = Instant::now();
            sim.paused = false;
            sim.path = None;
            sim.duration = None;
        } else {
            self.send(Cmd::Stop);
        }
        self.clear_playing_index();
        self.shared.paused.store(false, Ordering::SeqCst);
    }

    pub fn seek(&self, pos: Duration) {
        if self.simulated {
            let mut sim = lock(&self.sim);
            sim.offset = pos;
            sim.start = Instant::now();
        } else {
            self.send(Cmd::Seek(pos));
        }
    }

    pub fn set_volume(&self, vol: f32) {
        let vol = vol.clamp(0.0, 1.0);
        self.shared
            .volume_permille
            .store((vol * 1000.0).round() as u64, Ordering::SeqCst);
        self.send(Cmd::SetVolume(vol));
    }

    pub fn volume(&self) -> f32 {
        self.shared.volume_permille.load(Ordering::SeqCst) as f32 / 1000.0
    }

    pub fn toggle_pause(&self) {
        if self.is_paused() {
            self.resume();
        } else {
            self.pause();
        }
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::SeqCst)
    }

    /// True while the playback worker is opening a track: the UI shows the
    /// loading screen instead of pretending the audio is already there.
    pub fn is_loading(&self) -> bool {
        self.shared.loading.load(Ordering::SeqCst)
    }

    pub fn position(&self) -> Duration {
        if self.simulated {
            let sim = lock(&self.sim);
            let raw = if sim.paused {
                sim.offset
            } else {
                sim.offset + sim.start.elapsed()
            };
            // Never report past the end of the track: the progress bar would
            // read over 100% and a seek would look like it went somewhere.
            match sim.duration {
                Some(d) if raw > d => d,
                _ => raw,
            }
        } else {
            Duration::from_millis(self.shared.position_ms.load(Ordering::SeqCst))
        }
    }

    pub fn set_playing_index(&self, idx: usize) {
        self.shared.playing.store(idx, Ordering::SeqCst);
    }

    pub fn playing_index(&self) -> Option<usize> {
        match self.shared.playing.load(Ordering::SeqCst) {
            NONE => None,
            v => Some(v),
        }
    }

    pub fn clear_playing_index(&self) {
        self.shared.playing.store(NONE, Ordering::SeqCst);
    }

    /// Latest spectrum bands from the playback thread, or None when the
    /// device has been quiet for a while: nothing to animate from.
    pub fn levels(&self) -> Option<[f32; VIZ_BANDS]> {
        let v = self.shared.viz.lock().ok()?;
        (v.at.elapsed() < Duration::from_millis(400)).then_some(v.bands)
    }

    pub fn audio_error(&self) -> Option<String> {
        lock(&self.shared.audio_error).clone()
    }

    /// What the live stream currently says is playing, if it has said
    /// anything yet. None for files and for stations still connecting.
    pub fn radio_meta(&self) -> Option<crate::stream::RadioMeta> {
        lock(&self.shared.radio_meta).clone()
    }

    /// What the live station stated about its own broadcast when it opened:
    /// rate, bitrate and channels. None for files, and none for a station
    /// that states nothing.
    pub fn broadcast(&self) -> Option<crate::stream::Broadcast> {
        lock(&self.shared.broadcast).clone()
    }

    /// Record what a station says it broadcasts. The playback worker calls
    /// this the moment a stream opens; it is public because it is the only
    /// way in, and a test that wants to see what the UI does with a station's
    /// stated numbers has no socket to open.
    pub fn note_broadcast(&self, broadcast: crate::stream::Broadcast) {
        *lock(&self.shared.broadcast) = Some(broadcast);
    }

    pub fn audio_dead(&self) -> bool {
        self.shared.audio_dead.load(Ordering::SeqCst)
    }

    /// True when the worker thread died of a panic: playback is over, and no
    /// command sent to it will ever run again.
    pub fn worker_lost(&self) -> bool {
        self.shared.worker_lost.load(Ordering::SeqCst)
    }

    /// Non-blocking drain of worker events.
    pub fn poll_events(&self) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events.try_recv() {
            out.push(ev);
        }
        // With no audio device there is no worker to report the end of a track,
        // so derive it from the simulated clock and the known duration.
        if self.simulated {
            let mut sim = lock(&self.sim);
            let pos = if sim.paused {
                sim.offset
            } else {
                sim.offset + sim.start.elapsed()
            };
            if let (Some(path), Some(d)) = (sim.path.clone(), sim.duration) {
                if d > Duration::ZERO && pos >= d {
                    sim.path = None;
                    sim.offset = d;
                    sim.start = Instant::now();
                    out.push(Event::Finished { path });
                }
            }
        }
        out
    }

    /// Tell the simulated transport how long the current track is so it can
    /// report an end-of-track the way a real device would.
    pub fn set_sim_duration(&self, d: Option<Duration>) {
        if self.simulated {
            lock(&self.sim).duration = d;
        }
    }

    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.shutdown();
    }
}

const TICK: Duration = Duration::from_millis(60);

/// Runs the worker loop, containing a panic. Symphonia and the archive
/// readers are third-party code on this thread, and a corrupt file can take
/// the thread down mid-playback: without this, the sink drops, the sound
/// stops, and the UI keeps showing a frozen "playing" state forever. The
/// flags below are what the no-device path sets, so the banner the UI draws
/// already knows how to say playback has stopped.
fn worker_guarded(shared: &Arc<Shared>, work: impl FnOnce()) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    if let Err(payload) = outcome {
        let msg = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_else(|| "no message".to_string());
        *lock(&shared.audio_error) = Some(msg);
        shared.worker_lost.store(true, Ordering::SeqCst);
        shared.audio_dead.store(true, Ordering::SeqCst);
        // Nothing will move again: a stale position must not sit there
        // pretending to be current, and a load caught mid-flight must not
        // leave the loading screen up forever.
        shared.playing.store(NONE, Ordering::SeqCst);
        shared.position_ms.store(0, Ordering::SeqCst);
        shared.loading.store(false, Ordering::SeqCst);
    }
}

/// The audio worker: owns the device stream + sink for its whole life, and is
/// the only thread that calls the blocking rodio APIs.
fn worker(rx: Receiver<Cmd>, events: Sender<Event>, shared: Arc<Shared>, sink: Sink) {
    let mut phase = Phase::Idle;
    let mut current: Option<TrackRef> = None;
    let mut pending_seek: Option<Duration> = None;
    let mut quitting = false;

    while !quitting {
        // 1. Collect commands. Block only when idle, so an in-flight load or
        //    flush is never delayed behind a blocking recv.
        if matches!(phase, Phase::Idle) {
            match rx.recv_timeout(TICK) {
                Ok(cmd) => {
                    quitting |=
                        handle_cmd(cmd, &mut phase, &mut current, &mut pending_seek, &shared)
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(cmd) = rx.try_recv() {
            quitting |= handle_cmd(cmd, &mut phase, &mut current, &mut pending_seek, &shared);
        }

        // 2. Run the current phase.
        match phase {
            Phase::Idle => {}
            Phase::Flush { then } => {
                // Blocks until the queue has drained (rodio skips the active
                // sources, so this returns promptly).
                sink.clear();
                shared.position_ms.store(0, Ordering::SeqCst);
                // The paused flag is *not* cleared here: a Play that follows
                // this flush carries its own paused state (set in
                // handle_cmd), and a Stop already cleared it on the UI side.
                // Clearing here would reopen the sound-leak race.
                // A preempted track did not finish on its own: the UI already
                // moved on, so no Finished event here.
                current = None;
                // The playing index is owned by the UI thread alone: it clears
                // it in stop(), and setting a new one right after play() must
                // not be clobbered by a lagging store from this thread.
                phase = match then {
                    Some(p) => Phase::Load(p),
                    None => Phase::Idle,
                };
            }
            Phase::Load(track) => {
                let TrackRef { path, entry, span } = track;
                // A new track replaces whatever the last stream said it was
                // playing; files simply leave the slot empty. The broadcast
                // goes with it: it describes one connection, not the queue.
                *lock(&shared.radio_meta) = None;
                *lock(&shared.broadcast) = None;
                // From here until the source is appended the track is loading:
                // a solid 7z entry can take seconds to decompress.
                shared.loading.store(true, Ordering::SeqCst);
                match open_decoder(&path, entry.as_deref(), &shared) {
                    Some(dec) => {
                        current = Some(TrackRef { path, entry, span });
                        // Pause *before* appending, not after: a fresh rodio
                        // sink starts in the playing state, and between the
                        // append and the step-4 sync below the device could
                        // pull a few samples of a track that is meant to load
                        // paused - the short blip heard when reopening a
                        // stopped or paused session.
                        if shared.paused.load(Ordering::SeqCst) {
                            sink.pause();
                        }
                        // A cue-sheet pseudo-track starts mid-image: drop the
                        // audio before its offset so the first sample heard is
                        // the track's, not the album's.
                        let source: Box<dyn rodio::source::Source<Item = f32> + Send> = match span {
                            // A span with start 0 still carries an end: the
                            // first pseudo-track must stop at the sheet's end
                            // too, so every span gets a SkipSource.
                            Some(sp) => Box::new(SkipSource::new(dec, sp)),
                            None => Box::new(dec),
                        };
                        sink.append(VizSource {
                            inner: source,
                            tap: VizTap::new(shared.viz.clone()),
                        });
                        // A paused load (restored session) never unpauses: the
                        // step-4 sync below keeps the sink paused, so not one
                        // sample reaches the device before the first resume.
                        if !shared.paused.load(Ordering::SeqCst) {
                            sink.play();
                        }
                        if let Some(pos) = pending_seek.take() {
                            // A seek that does not land must not pass in
                            // silence: the bar snapping back alone reads as
                            // a broken keyboard.
                            if sink.try_seek(pos).is_err() {
                                if let Some(t) = current.as_ref() {
                                    let _ = events.send(Event::SeekFailed {
                                        path: t.path.clone(),
                                    });
                                }
                            }
                        }
                    }
                    None => {
                        current = None;
                        shared.position_ms.store(0, Ordering::SeqCst);
                        // Same ownership rule: the UI clears the index when it
                        // handles this event (and only if the failed track is
                        // still the current one).
                        let _ = events.send(Event::DecodeFailed { path });
                    }
                }
                shared.loading.store(false, Ordering::SeqCst);
                phase = Phase::Idle;
            }
        }

        // 3. A bare seek that did not come with a new track.
        if let Some(pos) = pending_seek.take() {
            if matches!(phase, Phase::Idle) {
                // Only when a track is actually loaded. rodio 0.20's
                // `Sink::try_seek` *parks* the seek on an empty sink and
                // applies it to the next source appended, so a seek that
                // slipped past a Stop would teleport the following track.
                if let Some(t) = current.as_ref() {
                    if sink.try_seek(pos).is_err() {
                        let _ = events.send(Event::SeekFailed {
                            path: t.path.clone(),
                        });
                    }
                }
            } else {
                pending_seek = Some(pos);
            }
        }

        // 4. Publish state for the UI thread.
        let vol = shared.volume_permille.load(Ordering::SeqCst) as f32 / 1000.0;
        sink.set_volume(vol);
        if shared.paused.load(Ordering::SeqCst) {
            sink.pause();
        } else {
            sink.play();
        }
        shared
            .position_ms
            .store(sink.get_pos().as_millis() as u64, Ordering::SeqCst);

        // 5. Notice a natural end of track (no commands involved).
        if matches!(phase, Phase::Idle) {
            if let Some(TrackRef { path, .. }) = current.clone() {
                if sink.empty() {
                    current = None;
                    shared.playing.store(NONE, Ordering::SeqCst);
                    shared.position_ms.store(0, Ordering::SeqCst);
                    let _ = events.send(Event::Finished { path });
                }
            }
        }

        if quitting {
            break;
        }
        thread::sleep(TICK);
    }

    sink.stop();
}

fn handle_cmd(
    cmd: Cmd,
    phase: &mut Phase,
    current: &mut Option<TrackRef>,
    pending_seek: &mut Option<Duration>,
    shared: &Arc<Shared>,
) -> bool {
    match cmd {
        Cmd::Play { track, paused } => {
            // The flag travels with the command and is applied *here*, before
            // any decoding: a pause that arrives as a separate command could
            // land after the worker already started sound.
            shared.paused.store(paused, Ordering::SeqCst);
            *pending_seek = None;
            // The slice is part of the identity: every pseudo-track of one
            // image shares path and entry, so without it changing pseudo-track
            // would look like re-selecting the current one ("restart from 0").
            let same = current.as_ref().is_some_and(|c| *c == track);
            if same {
                // Re-selecting what is already playing means "restart from 0".
                *pending_seek = Some(Duration::ZERO);
                return false;
            }
            if current.is_some() {
                // Stop the old track first, then load the new one.
                *phase = Phase::Flush {
                    then: Some(track.clone()),
                };
            } else {
                *phase = Phase::Load(track);
            }
            false
        }
        Cmd::Pause | Cmd::Resume => false,
        Cmd::Stop => {
            // A seek collected in the same tick must not survive the stop
            // (see step 3 in `worker`); dropping it here is the primary fix,
            // the `current.is_some()` guard there is the belt-and-braces.
            *pending_seek = None;
            shared.loading.store(false, Ordering::SeqCst);
            *phase = Phase::Flush { then: None };
            false
        }
        Cmd::Seek(d) => {
            *pending_seek = Some(d);
            false
        }
        Cmd::SetVolume(_) => false,
        Cmd::Quit => true,
    }
}

/// Open a file for playback.
///
/// `decode::FileSource` drives symphonia directly. rodio's own `Decoder` wraps
/// every reader in a source that reports `byte_len() -> None`, which breaks
/// symphonia's MP4 demuxer for m4a files whose `moov` atom sits at the end of
/// the file - and rodio maps some of those failures to `unreachable!()`,
/// panicking the audio thread. Opening through our own source removes both the
/// panic and the misdetection; anything that cannot be opened comes back as
/// `None`, which `Phase::Load` turns into `Event::DecodeFailed` so the user
/// sees a message and the rest of the playlist still plays.
fn open_decoder(
    path: &Path,
    entry: Option<&str>,
    shared: &Arc<Shared>,
) -> Option<crate::decode::FileSource> {
    match entry {
        // A stream URL: connect, strip the metadata blocks out of the byte
        // flow, and hand the audio bytes to the same demuxer files use.
        None if crate::stream::is_stream(path) => {
            // The station's description of itself rides in the response
            // headers, which are gone once the body starts: read them here and
            // keep them beside the metadata sink.
            let (source, broadcast) =
                crate::stream::file_source(&path.to_string_lossy(), shared.radio_meta.clone())
                    .ok()?;
            // A station that states nothing leaves the slot empty rather than
            // filling it with three `None`s that would read as a broadcast.
            if !broadcast.is_empty() {
                *lock(&shared.broadcast) = Some(broadcast);
            }
            Some(source)
        }
        None => crate::decode::FileSource::open(path).ok(),
        Some(entry) => {
            // Streamed straight out of the archive - nothing touches the disk
            // beyond reading the archive itself.
            let source = crate::archive::open_entry(path, entry).ok()?;
            let ext = crate::archive::entry_hint_ext(entry);
            crate::decode::FileSource::open_reader(source, ext.as_deref()).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cue-sheet pseudo-track owns a slice of the image: it starts mid-image
    /// and, crucially, stops where the sheet says - the image's remaining
    /// tracks must not keep playing after it.
    /// A real WAV, because the demuxer probes the bytes it is handed: a
    /// station that states numbers still has to serve something playable.
    fn wav_bytes() -> Vec<u8> {
        let rate = 8_000u32;
        let samples: Vec<i16> = (0..1_600u32)
            .map(|i| ((i as f32 * 0.05).sin() * 8_000.0) as i16)
            .collect();
        let data_len = (samples.len() * 2) as u32;
        let mut out: Vec<u8> = Vec::with_capacity(44 + samples.len() * 2);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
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
        out.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    /// What a station states in its response headers has to reach the slot the
    /// UI reads once per frame - and a station that states nothing has to
    /// leave that slot empty rather than inventing numbers.
    ///
    /// Served over a real socket because the headers are read from one; the
    /// worker itself is not started, so no device and no network are needed.
    #[test]
    fn a_stations_stated_numbers_reach_the_slot_the_ui_reads() {
        // (what the server states, what the slot should hold)
        let cases: Vec<(&str, Option<crate::stream::Broadcast>)> = vec![
            (
                "ice-audio-info: channels=2;samplerate=44100;bitrate=192\r\n",
                Some(crate::stream::Broadcast {
                    bitrate_kbps: Some(192),
                    sample_rate: Some(44100),
                    channels: Some(2),
                }),
            ),
            (
                "icy-br: 96\r\n",
                Some(crate::stream::Broadcast {
                    bitrate_kbps: Some(96),
                    sample_rate: None,
                    channels: None,
                }),
            ),
            ("", None),
        ];

        for (stated, expected) in cases {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let wav = wav_bytes();
            let handle = thread::spawn(move || {
                let mut stream = listener.incoming().next().expect("a connection").unwrap();
                // Drain the request, or the close below lands on unread bytes
                // and resets the connection on Windows.
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                use std::io::{Read as _, Write as _};
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: audio/wav\r\n{stated}\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&wav);
                let _ = stream.flush();
            });

            let shared = Arc::new(Shared::default());
            let path = PathBuf::from(format!("http://127.0.0.1:{port}/live"));
            let source = open_decoder(&path, None, &shared);
            assert!(source.is_some(), "the station served audio: {stated:?}");
            assert_eq!(
                lock(&shared.broadcast).clone(),
                expected,
                "the slot holds the wrong numbers for {stated:?}"
            );
            handle.join().unwrap();
        }
    }

    #[test]
    fn skip_source_drops_the_offset_and_stops_at_the_span_end() {
        use rodio::source::Source as _;
        struct Mock {
            data: Vec<f32>,
            pos: usize,
        }
        impl Iterator for Mock {
            type Item = f32;
            fn next(&mut self) -> Option<f32> {
                let x = self.data.get(self.pos).copied();
                if x.is_some() {
                    self.pos += 1;
                }
                x
            }
        }
        impl rodio::source::Source for Mock {
            fn current_frame_len(&self) -> Option<usize> {
                None
            }
            fn channels(&self) -> u16 {
                1
            }
            fn sample_rate(&self) -> u32 {
                44_100
            }
            fn total_duration(&self) -> Option<Duration> {
                Some(Duration::from_secs(4))
            }
            fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
                self.pos = (pos.as_secs_f64() * 44_100.0) as usize;
                Ok(())
            }
        }
        let mock = || Mock {
            data: (0..4 * 44_100).map(|i| i as f32).collect(),
            pos: 0,
        };

        // Track two of four seconds: starts at 1 s, ends at 3 s.
        let mut s = SkipSource::new(
            mock(),
            ImageSpan {
                start_ms: 1_000,
                end_ms: Some(3_000),
            },
        );
        assert_eq!(
            s.next(),
            Some(44_100.0),
            "one second of image is gone first"
        );
        assert_eq!(
            s.total_duration(),
            Some(Duration::from_secs(2)),
            "the track is its own length, not the image's"
        );
        for _ in 0..88_199 {
            assert!(s.next().is_some(), "the track plays its two seconds");
        }
        assert!(
            s.next().is_none(),
            "the image's remaining tracks must not keep playing"
        );

        // Seeks stay relative to the track, including past its end.
        let mut s = SkipSource::new(
            mock(),
            ImageSpan {
                start_ms: 1_000,
                end_ms: Some(3_000),
            },
        );
        s.try_seek(Duration::from_millis(500)).unwrap();
        assert_eq!(
            s.next(),
            Some(66_150.0),
            "0.5 s in means 1.5 s into the image"
        );
        s.try_seek(Duration::from_millis(2_500)).unwrap();
        assert!(s.next().is_none(), "past the span's end there is nothing");
    }

    /// Pseudo-tracks of one image share path and entry; changing from one to
    /// another must load the new slice, not "restart" the current one.
    #[test]
    fn a_different_pseudo_track_of_the_same_image_is_a_new_track() {
        let mut phase = Phase::Idle;
        let path = PathBuf::from("/music/image.flac");
        let mut current = Some(TrackRef {
            path: path.clone(),
            entry: None,
            span: Some(ImageSpan {
                start_ms: 0,
                end_ms: Some(240_000),
            }),
        });
        let mut pending_seek = None;
        let shared = Arc::new(Shared::default());

        handle_cmd(
            Cmd::Play {
                track: TrackRef {
                    path,
                    entry: None,
                    span: Some(ImageSpan {
                        start_ms: 240_000,
                        end_ms: Some(480_000),
                    }),
                },
                paused: false,
            },
            &mut phase,
            &mut current,
            &mut pending_seek,
            &shared,
        );
        // current.is_some(), so the new slice loads after a flush - the point
        // is that it is NOT the restart branch (a queued seek to zero).
        assert!(
            matches!(&phase, Phase::Flush { then: Some(t) } if t.span == Some(ImageSpan { start_ms: 240_000, end_ms: Some(480_000) })),
            "the new slice must queue after a flush, not restart"
        );
        assert!(
            pending_seek.is_none(),
            "no restart seek for a different slice"
        );
    }

    /// A `Seek` and a `Stop` can land in the same worker tick (the `try_recv`
    /// drain collects commands back-to-back). The stop must drop the seek,
    /// otherwise the worker later applies it to an empty sink - and rodio
    /// 0.20 parks an empty-sink seek and applies it to the *next* track.
    #[test]
    fn stop_in_the_same_tick_as_a_seek_drops_the_seek() {
        let mut phase = Phase::Idle;
        let mut current = Some(TrackRef {
            path: PathBuf::from("/music/a.mp3"),
            entry: None,
            span: None,
        });
        let mut pending_seek = None;
        let shared = Arc::new(Shared::default());

        handle_cmd(
            Cmd::Seek(Duration::from_secs(7)),
            &mut phase,
            &mut current,
            &mut pending_seek,
            &shared,
        );
        assert!(pending_seek.is_some());

        handle_cmd(
            Cmd::Stop,
            &mut phase,
            &mut current,
            &mut pending_seek,
            &shared,
        );
        assert!(pending_seek.is_none(), "Stop must clear a queued seek");
        assert!(matches!(phase, Phase::Flush { then: None }));
    }

    /// The same-tick ordering the bug came from, replayed: seek first, then
    /// stop. The stop's `pending_seek = None` makes the drain order irrelevant.
    #[test]
    fn seek_then_stop_in_one_batch_leaves_no_pending_seek() {
        let mut phase = Phase::Idle;
        let mut current = None;
        let mut pending_seek = None;

        let shared = Arc::new(Shared::default());
        let mut quitting = false;
        for cmd in [Cmd::Seek(Duration::from_secs(3)), Cmd::Stop, Cmd::Quit] {
            quitting |= handle_cmd(cmd, &mut phase, &mut current, &mut pending_seek, &shared);
        }
        assert!(quitting);
        assert!(pending_seek.is_none());
    }

    /// Re-selecting the playing track still queues a restart-from-zero seek,
    /// i.e. the fix does not break the legitimate same-track restart path.
    #[test]
    fn reselecting_the_playing_track_queues_a_restart() {
        let mut phase = Phase::Idle;
        let path = PathBuf::from("/music/a.mp3");
        let mut current = Some(TrackRef {
            path: path.clone(),
            entry: None,
            span: None,
        });
        let mut pending_seek = None;
        let shared = Arc::new(Shared::default());

        handle_cmd(
            Cmd::Play {
                track: TrackRef {
                    path,
                    entry: None,
                    span: None,
                },
                paused: false,
            },
            &mut phase,
            &mut current,
            &mut pending_seek,
            &shared,
        );
        assert!(matches!(phase, Phase::Idle));
        assert_eq!(pending_seek, Some(Duration::ZERO));
    }

    /// The paused flag rides with the command and is applied when the command
    /// is collected - before any decoding, so the worker can never start
    /// sound for a track that is meant to load paused.
    #[test]
    fn a_paused_play_command_parks_the_flag_before_loading() {
        let mut phase = Phase::Idle;
        let mut current = None;
        let mut pending_seek = None;
        let shared = Arc::new(Shared::default());

        handle_cmd(
            Cmd::Play {
                track: TrackRef {
                    path: PathBuf::from("/music/a.mp3"),
                    entry: None,
                    span: None,
                },
                paused: true,
            },
            &mut phase,
            &mut current,
            &mut pending_seek,
            &shared,
        );
        assert!(
            shared.paused.load(Ordering::SeqCst),
            "the flag must be set when the command is collected"
        );
        assert!(matches!(phase, Phase::Load(_)));
    }
}

#[cfg(test)]
mod viz_tests {
    use super::*;

    #[test]
    fn a_sine_light_its_own_band() {
        let rate = 16_000u32;
        let mut tap = VizTap::new(Arc::new(Mutex::new(VizShared::default())));
        // 615 Hz is band 7's centre frequency.
        for n in 0..8_000 {
            let x = (2.0 * std::f32::consts::PI * 640.0 * n as f32 / rate as f32).sin();
            tap.push(x, rate);
        }
        let bands = tap.bands.map(|b| b.env);
        assert!(
            bands[7] > bands[0] && bands[7] > bands[15] && bands[7] > 0.5,
            "640 Hz should light band 7, got {bands:?}"
        );
    }

    #[test]
    fn the_bass_does_not_stay_up_when_the_highs_take_over() {
        // The complaint the whole scaling exists for: with absolute levels a
        // bass-heavy track pins the left half of the wave for minutes. Here a
        // loud bass sine is followed by highs only; once the bass goes quiet
        // its band must fall back while the high band rises.
        let shared = Arc::new(Mutex::new(VizShared::default()));
        let mut tap = VizTap::new(shared.clone());
        let rate = 44_100u32;
        let mut t = 0.0f32;
        for _ in 0..22_050 {
            let x = (2.0 * std::f32::consts::PI * 60.0 * t).sin() * 0.9;
            tap.push(x, rate);
            t += 1.0 / rate as f32;
        }
        let bass = shared.lock().unwrap().bands;
        assert!(bass[1] > 0.8, "loud bass should light its band: {bass:?}");

        for _ in 0..17_640 {
            let x = (2.0 * std::f32::consts::PI * 9467.0 * t).sin() * 0.3;
            tap.push(x, rate);
            t += 1.0 / rate as f32;
        }
        let bands = shared.lock().unwrap().bands;
        assert!(
            bands[15] > bands[1],
            "the high band must take over once the bass stops: {bands:?}"
        );
    }

    #[test]
    fn silence_leaves_every_band_flat() {
        let mut tap = VizTap::new(Arc::new(Mutex::new(VizShared::default())));
        for _ in 0..4_000 {
            tap.push(0.0, 16_000);
        }
        assert!(tap.bands.iter().all(|b| b.env < 0.001));
    }

    #[test]
    fn a_poisoned_lock_still_lends_its_data() {
        let m = std::sync::Arc::new(std::sync::Mutex::new(7u8));
        let m2 = m.clone();
        std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("boom");
        })
        .join()
        .ok();
        assert_eq!(*lock(&m), 7);
    }

    /// A decoder panic on a corrupt file must not leave the UI frozen on a
    /// "playing" state: the guard sets the same flags the no-device path
    /// uses, so the banner says playback stopped instead of lying.
    #[test]
    fn a_panicking_worker_is_contained_rather_than_freezing_the_ui() {
        // Keep the expected panic off the test output.
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let shared = std::sync::Arc::new(Shared::default());
        shared.playing.store(2, Ordering::SeqCst);
        shared.loading.store(true, Ordering::SeqCst);
        worker_guarded(&shared, || panic!("decoder blew up on a corrupt file"));
        std::panic::set_hook(prev);

        assert!(shared.worker_lost.load(Ordering::SeqCst));
        assert!(shared.audio_dead.load(Ordering::SeqCst));
        // No phantom playing state, no position pretending to be current,
        // no loading screen hanging over the silence.
        assert_eq!(shared.playing.load(Ordering::SeqCst), NONE);
        assert_eq!(shared.position_ms.load(Ordering::SeqCst), 0);
        assert!(!shared.loading.load(Ordering::SeqCst));
        let err = lock(&shared.audio_error).clone().unwrap();
        assert!(err.contains("decoder blew up"), "{err}");
    }
}
