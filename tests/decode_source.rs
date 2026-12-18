//! Tests for `decode::FileSource`, the symphonia-driven source that replaced
//! rodio's `Decoder` (which mis-detects some formats and panics on m4a files
//! whose `moov` atom sits at the end of the file). These exercise the source
//! directly: the properties the sink queries before anything is queued, the
//! sample stream itself, and seeking.

use std::time::Duration;

use music_player::decode::{DecodeError, FileSource};
use rodio::Source;

mod helpers;
use helpers::{fixture, write_wav};

const RATE: usize = 8_000; // write_wav's sample rate

#[test]
fn open_reports_format_properties_before_playback() {
    let dir = fixture("decode-open");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 2.0);

    let src = FileSource::open(&wav).expect("a real WAV should open");
    assert_eq!(src.channels(), 1, "write_wav writes mono");
    assert_eq!(src.sample_rate(), RATE as u32);
    let dur = src.total_duration().expect("WAV gives an exact n_frames");
    assert!(
        (dur.as_secs_f32() - 2.0).abs() < 0.05,
        "a 2s track was reported as {dur:?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn iteration_yields_every_sample_then_ends() {
    let dir = fixture("decode-drain");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 1.0);

    let src = FileSource::open(&wav).expect("a real WAV should open");
    let n = src.count();
    // 1s at 8kHz mono: symphonia may split the data across packets, but the
    // total must still come out right and the stream must end cleanly.
    assert!(
        (n as i64 - RATE as i64).abs() <= 400,
        "expected ~{RATE} samples, got {n}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn seeking_moves_the_read_head_near_the_requested_time() {
    let dir = fixture("decode-seek");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 4.0);

    let mut src = FileSource::open(&wav).expect("a real WAV should open");
    src.try_seek(Duration::from_secs(2))
        .expect("WAV seeking must be supported");
    let left = src.count() as f64 / RATE as f64;
    assert!(
        (left - 2.0).abs() < 0.5,
        "after a 2s seek on a 4s track, {left:.2}s remained"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn seeking_past_the_end_lands_on_the_tail_instead_of_failing() {
    let dir = fixture("decode-seek-end");
    let wav = dir.join("tone.wav");
    write_wav(&wav, 1.0);

    let mut src = FileSource::open(&wav).expect("a real WAV should open");
    src.try_seek(Duration::from_secs(90))
        .expect("clamping past the end must not error");
    let left = src.count();
    assert!(
        left < RATE,
        "a seek past the end should leave almost nothing, got {left} samples"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_non_audio_file_fails_with_an_error_not_a_panic() {
    let dir = fixture("decode-bogus");
    let bogus = dir.join("fake.mp3");
    std::fs::write(&bogus, b"this is not audio at all").unwrap();

    let err = FileSource::open(&bogus).expect_err("text is not mp3");
    // Whether the probe rejects the container or the file holds no decodable
    // packets, the audio layer turns any of these into a DecodeFailed event.
    assert!(matches!(
        err,
        DecodeError::Io(_) | DecodeError::Format(_) | DecodeError::NoAudio
    ));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_missing_file_is_an_io_error() {
    let err = FileSource::open(std::path::Path::new("/nonexistent/track.flac"))
        .expect_err("missing file must not open");
    // The errno text is platform-specific: ENOENT (2) on unix, and Windows
    // answers a rooted-but-unknown path with ERROR_PATH_NOT_FOUND (3).
    #[cfg(unix)]
    let want = "No such file or directory (os error 2)";
    #[cfg(windows)]
    let want = "The system cannot find the path specified. (os error 3)";
    assert_eq!(err, DecodeError::Io(want.to_string()));
}
