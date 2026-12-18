//! End-to-end playback test. Writes a real (tiny) WAV file, plays it, and
//! checks that the transport reports position advancing and an end-of-track.
//! Works on machines with a sound card and on headless ones (where the app
//! falls back to a wall-clock transport).
//!
//! Note: the four tests above adapt to whatever is available, and two of them
//! (`seeking_through_the_worker_...` and `decoding_a_non_audio_file_...`) return
//! early when there is no device. On a headless box the real
//! `Sink` -> `decode::FileSource` seam is therefore asserted nowhere. That gap is
//! tracked by the `#[ignore]`d test at the bottom of this file, which asserts the
//! opposite: that the transport is NOT simulated. Run it explicitly where a sound
//! card exists:
//! ```text
//! cargo test --release --test audio_end_to_end -- --ignored
//! ```

use std::time::{Duration, Instant};

use music_player::audio::{Audio, Event};
use music_player::track::{ImageSpan, TrackRef};

mod helpers;
use helpers::{fixture, write_wav};

#[test]
fn playback_of_a_real_file_reports_progress_and_finish() {
    let _serial = helpers::audio_lock();
    let dir = fixture("audio-play");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 1.0);

    let audio = Audio::open();
    audio.set_volume(0.05);
    audio.play(TrackRef {
        path: wav.clone(),
        entry: None,
        span: None,
    });
    if audio.simulated {
        // No sound card here: teach the simulated transport how long the track
        // is so it can end like a real one.
        audio.set_sim_duration(Some(Duration::from_secs_f32(1.0)));
    }

    let start = Instant::now();
    let mut max_pos = Duration::ZERO;
    let mut finished = false;
    while start.elapsed() < Duration::from_secs(10) {
        let pos = audio.position();
        if pos > max_pos {
            max_pos = pos;
        }
        for ev in audio.poll_events() {
            match ev {
                Event::Finished { path } => {
                    assert_eq!(path, wav);
                    finished = true;
                }
                Event::DecodeFailed { path } => {
                    panic!("this valid WAV should decode, failed on {}", path.display());
                }
                Event::SeekFailed { path } => {
                    panic!("this valid WAV should seek, failed on {}", path.display());
                }
            }
        }
        if finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    assert!(
        max_pos > Duration::ZERO,
        "playback position should move (heard {})",
        max_pos.as_millis()
    );
    assert!(
        finished,
        "a 1s track should finish on its own (position reached {})",
        max_pos.as_millis()
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn decoding_a_non_audio_file_reports_failure_instead_of_hanging() {
    let _serial = helpers::audio_lock();
    let dir = fixture("audio-play");
    let bogus = dir.join("fake.mp3");
    std::fs::write(&bogus, b"this is not audio at all").unwrap();

    let audio = Audio::open();
    if audio.simulated {
        // The simulated transport does not decode anything, so there is nothing
        // to assert beyond "it does not block".
        audio.play(TrackRef {
            path: bogus,
            entry: None,
            span: None,
        });
        std::thread::sleep(Duration::from_millis(100));
        return;
    }
    audio.play(TrackRef {
        path: bogus.clone(),
        entry: None,
        span: None,
    });
    let start = Instant::now();
    let mut failed = false;
    while start.elapsed() < Duration::from_secs(5) {
        for ev in audio.poll_events() {
            if matches!(ev, Event::DecodeFailed { .. }) {
                failed = true;
            }
        }
        if failed {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        failed,
        "an undecodable file must produce a DecodeFailed event"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn seeking_through_the_worker_moves_the_real_playback_head() {
    let _serial = helpers::audio_lock();
    let dir = fixture("audio-seek");
    let wav = dir.join("long.wav");
    write_wav(&wav, 4.0);

    let audio = Audio::open();
    if audio.simulated {
        // The simulated transport just rewrites its own clock, which the app
        // tests already cover. This test targets the Sink -> FileSource seam,
        // which only exists on a real device.
        return;
    }
    audio.set_volume(0.05);
    audio.play(TrackRef {
        path: wav.clone(),
        entry: None,
        span: None,
    });
    let started = helpers::wait_for(
        || audio.position() >= Duration::from_millis(300),
        Duration::from_secs(5),
    );
    assert!(
        started,
        "position should advance before seeking, got {:?}",
        audio.position()
    );

    audio.seek(Duration::from_secs(2));
    let jumped = helpers::wait_for(
        || {
            let p = audio.position();
            p >= Duration::from_millis(1700) && p <= Duration::from_millis(2700)
        },
        Duration::from_secs(3),
    );
    assert!(
        jumped,
        "a 2s seek on a 4s track should land near 2s, got {:?}",
        audio.position()
    );

    // Playback must continue from the new position all the way to the end.
    let finished = helpers::wait_for(
        || {
            audio
                .poll_events()
                .iter()
                .any(|e| matches!(e, Event::Finished { .. }))
        },
        Duration::from_secs(5),
    );
    assert!(
        finished,
        "the track should finish on its own after a mid-track seek"
    );
    audio.stop();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn pause_and_resume_keep_the_position() {
    let _serial = helpers::audio_lock();
    let dir = fixture("audio-play");
    let wav = dir.join("tone2.wav");
    write_wav(&wav, 3.0);

    let audio = Audio::open();
    audio.set_volume(0.05);
    audio.play(TrackRef {
        path: wav.clone(),
        entry: None,
        span: None,
    });
    if audio.simulated {
        audio.set_sim_duration(Some(Duration::from_secs(3)));
    }
    let running = helpers::wait_for(
        || audio.position() >= Duration::from_millis(300),
        Duration::from_secs(5),
    );
    assert!(
        running,
        "position should advance while playing, got {:?}",
        audio.position()
    );
    audio.pause();
    let frozen = audio.position();
    std::thread::sleep(Duration::from_millis(500));
    let after_pause = audio.position();
    assert!(
        after_pause < frozen + Duration::from_millis(250),
        "position should hold while paused: {frozen:?} -> {after_pause:?}"
    );
    audio.resume();
    let resumed = helpers::wait_for(
        || audio.position() > frozen + Duration::from_millis(100),
        Duration::from_secs(5),
    );
    assert!(
        resumed,
        "position should advance again after resume, got {:?}",
        audio.position()
    );
    audio.stop();
    std::fs::remove_dir_all(&dir).ok();
}

/// The one thing the tests above cannot prove on a headless machine: that a
/// real device was ever reached. `Audio::open()` falls back to a wall-clock
/// transport when `OutputStream::try_default()` fails, so every assertion made
/// there could in principle be satisfied by the fallback alone. This test
/// demands the real path — and is `#[ignore]`d so CI without a sound card stays
/// green.
#[test]
#[ignore = "needs a real audio device: asserts the transport is not the simulated fallback"]
fn a_real_device_reaches_the_end_on_its_own() {
    assert_ne!(
        std::env::var("KKMP_NO_AUDIO").ok().as_deref(),
        Some("1"),
        "KKMP_NO_AUDIO=1 forces the silent transport on purpose; unset it to run this test"
    );

    let _serial = helpers::audio_lock();
    let dir = fixture("audio-real-device");
    let wav = dir.join("real.wav");
    write_wav(&wav, 2.0);

    let audio = Audio::open();
    assert!(
        !audio.simulated,
        "expected a real output device, got the simulated fallback: {:?}",
        audio.audio_error()
    );

    // Deliberately no `set_sim_duration`: on a real device the end-of-track
    // event has to come from the decoder running dry, which is exactly what the
    // simulated transport only pretends to do.
    audio.set_volume(0.05);
    audio.play(TrackRef {
        path: wav,
        entry: None,
        span: None,
    });

    let heard = helpers::wait_for(
        || audio.position() >= Duration::from_millis(500),
        Duration::from_secs(5),
    );
    assert!(
        heard,
        "position should advance on a real device, got {:?}",
        audio.position()
    );

    let finished = helpers::wait_for(
        || {
            audio
                .poll_events()
                .iter()
                .any(|e| matches!(e, Event::Finished { .. }))
        },
        Duration::from_secs(8),
    );
    assert!(
        finished,
        "a 2s track should end from the decoder, not from a timer (position {:?})",
        audio.position()
    );
    audio.stop();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn stop_then_immediate_play_keeps_the_playing_index() {
    // Regression: the app used to adopt a newly browsed playlist with
    // stop() + play() inside one keystroke, and the worker thread's lagging
    // "clear the playing index" store for the stop landed *after* the UI had
    // already set the new index - so audio played on while the UI reported
    // nothing as playing. The index is now owned by the UI thread alone.
    let _serial = helpers::audio_lock();
    let dir = fixture("audio-race");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 2.0);

    let audio = Audio::open();
    if audio.simulated {
        // No worker thread, hence no race to lose; the app-level tests cover
        // the simulated transport.
        return;
    }
    audio.set_volume(0.05);

    // Start something so the stop has real work to do. The app's adopt path
    // does stop() -> (some milliseconds of UI work) -> play(), so let the
    // worker see the stop on its own before the new play arrives - that is
    // the window where a worker-side index clear used to land late.
    audio.play(TrackRef {
        path: wav.clone(),
        entry: None,
        span: None,
    });
    std::thread::sleep(Duration::from_millis(150));
    audio.set_playing_index(0);
    audio.stop();
    audio.set_playing_index(0);
    std::thread::sleep(Duration::from_millis(150));
    audio.play(TrackRef {
        path: wav.clone(),
        entry: None,
        span: None,
    });

    // The worker needs a few ticks to see the Stop, run its flush, and start
    // the new track. Whatever it does in between, the index must survive.
    let settled = helpers::wait_for(
        || audio.playing_index() == Some(0) && audio.position() > Duration::ZERO,
        Duration::from_secs(5),
    );
    assert!(
        settled,
        "playing_index() went to None during the stop->play handover: {:?}",
        audio.playing_index()
    );
    audio.stop();
}

/// The user-visible bug this pins: a cue pseudo-track must play only its own
/// slice of the shared image. Without the span the image's next songs keep
/// playing after this one is over, and a later track can be heard from the
/// image's zero mark. Real sink only: the simulated transport ignores spans.
#[test]
fn a_cue_pseudo_track_stops_at_its_span_end_not_the_image_end() {
    let _serial = helpers::audio_lock();
    let dir = fixture("cue-span");
    let wav = dir.join("image.wav");
    write_wav(&wav, 8.0);
    std::fs::write(
        dir.join("image.cue"),
        "TITLE \"Al\"\nFILE \"image.wav\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  INDEX 01 00:02:00\n TRACK 03 AUDIO\n  INDEX 01 00:04:00\n",
    )
    .unwrap();
    let tracks = music_player::scanner::scan_dir(&dir, 1);
    assert_eq!(tracks.len(), 3, "the sheet splits the image");
    let mid = &tracks[1];
    assert_eq!(mid.start_offset_ms, Some(2_000));

    let audio = Audio::open();
    if audio.simulated {
        return; // wall-clock transport: nothing decodes, nothing to prove
    }
    audio.set_volume(0.05);
    audio.play(TrackRef {
        path: wav.clone(),
        entry: None,
        span: Some(ImageSpan {
            start_ms: 2_000,
            end_ms: Some(4_000),
        }),
    });

    let start = Instant::now();
    let mut max_pos = Duration::ZERO;
    let mut finished = false;
    while start.elapsed() < Duration::from_secs(12) {
        let pos = audio.position();
        if pos > max_pos {
            max_pos = pos;
        }
        for ev in audio.poll_events() {
            if matches!(ev, Event::Finished { .. }) {
                finished = true;
            }
        }
        if finished {
            break;
        }
    }
    assert!(finished, "the track ends on its own");
    assert!(
        max_pos < Duration::from_secs(3),
        "the track ended at its two-second sheet end, not at 4 s into the image: {max_pos:?}"
    );
}

/// A radio station must not disturb the transport when no device is present:
/// the simulated clock ticks as usual, no connection is attempted anywhere
/// (there is no worker to do it), and a live stream never "finishes".
#[test]
fn a_stream_track_ticks_without_connecting_when_simulated() {
    let _serial = helpers::audio_lock();
    let audio = Audio::open();
    if !audio.simulated {
        // With a real device the worker would try to connect; the actual
        // stream reading is covered by the mock-server tests in stream.rs.
        return;
    }
    audio.play(TrackRef {
        path: "http://127.0.0.1:1/radio".into(),
        entry: None,
        span: None,
    });
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        audio.position() > Duration::ZERO,
        "the simulated transport still ticks for a stream"
    );
    assert!(
        audio.poll_events().is_empty(),
        "a live stream has no end to report"
    );
    audio.stop();
}
