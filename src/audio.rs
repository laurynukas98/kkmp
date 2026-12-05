use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rodio::{OutputStream, Sink};

/// Sentinel for "no track selected".
pub const NONE: usize = usize::MAX;

/// Commands from the UI thread to the audio worker.
#[derive(Debug, Clone)]
pub enum Cmd {
    /// Play a file, or - with `entry` - the named file *inside* a zip/rar
    /// archive at `path`. `paused` loads the track *without* starting audio,
    /// so resuming a paused session never leaks a blip of sound: the flag is
    /// part of the command, so the worker applies it before the first sample
    /// instead of racing a later Pause.
    Play {
        path: PathBuf,
        entry: Option<String>,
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
}

/// Cross-thread state: atomics plus one tiny mutex, so the UI thread can never
/// block on the audio thread.
#[derive(Debug, Default)]
struct Shared {
    playing: AtomicUsize,
    position_ms: AtomicU64,
    paused: AtomicBool,
    audio_dead: AtomicBool,
    volume_permille: AtomicU64,
    audio_error: Mutex<Option<String>>,
}

/// What the worker owes the current track.
enum Phase {
    Idle,
    /// A stop or track-change was requested. `Sink::clear()` blocks until the
    /// queue drains, so it runs as its own step on the worker thread and never
    /// on the UI thread.
    Flush {
        then: Option<LoadedTrack>,
    },
    Load(LoadedTrack),
}

/// A file on disk, or a named entry inside a zip/rar archive.
type LoadedTrack = (PathBuf, Option<String>);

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
                    handle = Some(thread::spawn(move || worker(rx, etx, shared_w, sink)));
                    stream_keep = Some(stream);
                }
                Err(e) => {
                    *shared.audio_error.lock().unwrap() = Some(format!("{e}"));
                    shared.audio_dead.store(true, Ordering::SeqCst);
                    simulated = true;
                }
            },
            Err(e) => {
                *shared.audio_error.lock().unwrap() = Some(e.to_string());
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

    pub fn play(&self, path: PathBuf, entry: Option<String>) {
        self.play_inner(path, entry, false);
    }

    /// Queue a track but keep it paused - used when restoring a session that
    /// was paused, so nothing is heard until the user presses play.
    pub fn play_paused(&self, path: PathBuf, entry: Option<String>) {
        self.play_inner(path, entry, true);
    }

    fn play_inner(&self, path: PathBuf, entry: Option<String>, paused: bool) {
        if self.simulated {
            let mut sim = self.sim.lock().unwrap();
            sim.path = Some(path);
            sim.duration = None;
            sim.start = Instant::now();
            sim.offset = Duration::ZERO;
            sim.paused = paused;
            drop(sim);
            self.shared.paused.store(paused, Ordering::SeqCst);
            return;
        }
        self.shared.paused.store(paused, Ordering::SeqCst);
        self.send(Cmd::Play {
            path,
            entry,
            paused,
        });
    }

    pub fn pause(&self) {
        if self.simulated {
            let mut sim = self.sim.lock().unwrap();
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
            let mut sim = self.sim.lock().unwrap();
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
            let mut sim = self.sim.lock().unwrap();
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
            let mut sim = self.sim.lock().unwrap();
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

    pub fn position(&self) -> Duration {
        if self.simulated {
            let sim = self.sim.lock().unwrap();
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

    pub fn audio_error(&self) -> Option<String> {
        self.shared.audio_error.lock().unwrap().clone()
    }

    pub fn audio_dead(&self) -> bool {
        self.shared.audio_dead.load(Ordering::SeqCst)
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
            let mut sim = self.sim.lock().unwrap();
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
            self.sim.lock().unwrap().duration = d;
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

/// The audio worker: owns the device stream + sink for its whole life, and is
/// the only thread that calls the blocking rodio APIs.
fn worker(rx: Receiver<Cmd>, events: Sender<Event>, shared: Arc<Shared>, sink: Sink) {
    let mut phase = Phase::Idle;
    let mut current: Option<LoadedTrack> = None;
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
            Phase::Load((path, entry)) => {
                match open_decoder(&path, entry.as_deref()) {
                    Some(dec) => {
                        current = Some((path, entry));
                        sink.append(dec);
                        // A paused load (restored session) never unpauses: the
                        // step-4 sync below keeps the sink paused, so not one
                        // sample reaches the device before the first resume.
                        if !shared.paused.load(Ordering::SeqCst) {
                            sink.play();
                        }
                        if let Some(pos) = pending_seek.take() {
                            let _ = sink.try_seek(pos);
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
                if current.is_some() {
                    let _ = sink.try_seek(pos);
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
            if let Some((path, _entry)) = current.clone() {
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
    current: &mut Option<LoadedTrack>,
    pending_seek: &mut Option<Duration>,
    shared: &Arc<Shared>,
) -> bool {
    match cmd {
        Cmd::Play {
            path,
            entry,
            paused,
        } => {
            // The flag travels with the command and is applied *here*, before
            // any decoding: a pause that arrives as a separate command could
            // land after the worker already started sound.
            shared.paused.store(paused, Ordering::SeqCst);
            *pending_seek = None;
            let same = current
                .as_ref()
                .is_some_and(|c| c.0 == path && c.1 == entry);
            if same {
                // Re-selecting what is already playing means "restart from 0".
                *pending_seek = Some(Duration::ZERO);
                return false;
            }
            if current.is_some() {
                // Stop the old track first, then load the new one.
                *phase = Phase::Flush {
                    then: Some((path.clone(), entry.clone())),
                };
            } else {
                *phase = Phase::Load((path, entry));
            }
            false
        }
        Cmd::Pause | Cmd::Resume => false,
        Cmd::Stop => {
            // A seek collected in the same tick must not survive the stop
            // (see step 3 in `worker`); dropping it here is the primary fix,
            // the `current.is_some()` guard there is the belt-and-braces.
            *pending_seek = None;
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
fn open_decoder(path: &Path, entry: Option<&str>) -> Option<crate::decode::FileSource> {
    match entry {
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

    /// A `Seek` and a `Stop` can land in the same worker tick (the `try_recv`
    /// drain collects commands back-to-back). The stop must drop the seek,
    /// otherwise the worker later applies it to an empty sink - and rodio
    /// 0.20 parks an empty-sink seek and applies it to the *next* track.
    #[test]
    fn stop_in_the_same_tick_as_a_seek_drops_the_seek() {
        let mut phase = Phase::Idle;
        let mut current = Some((PathBuf::from("/music/a.mp3"), None));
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
        let mut current = Some((path.clone(), None));
        let mut pending_seek = None;
        let shared = Arc::new(Shared::default());

        handle_cmd(
            Cmd::Play {
                path,
                entry: None,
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
                path: PathBuf::from("/music/a.mp3"),
                entry: None,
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
