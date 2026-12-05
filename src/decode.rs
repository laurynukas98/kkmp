//! Decoding audio files for playback.
//!
//! rodio's own `Decoder` is deliberately *not* used here. It wraps every reader
//! in a `ReadSeekSource` that reports `is_seekable() == true` but hard-codes
//! `byte_len() -> None`. Symphonia's MP4/M4A demuxer needs the file length to
//! locate the `moov` atom at the *end* of the file; with no length available it
//! fails with a seek error, and rodio maps that error to `unreachable!()` - a
//! panic. So an m4a that symphonia opens and decodes perfectly instead kills the
//! audio thread. Driving symphonia directly (the same way `scanner::probe_file`
//! does) removes both the panic and the misdetection, and lets the file
//! extension act as a format hint.
//!
//! The output is an `Iterator<Item = f32>` that also implements `rodio::Source`,
//! so a rodio `Sink` can play it like any other decoder.

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use rodio::Source;
use symphonia::core::audio::{AudioBufferRef, Channels, SampleBuffer, SignalSpec};
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Why a file could not be decoded for playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    Io(String),
    Format(String),
    /// The container parsed, but it holds no audio we can play.
    NoAudio,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Io(m) => write!(f, "cannot read file: {m}"),
            DecodeError::Format(m) => write!(f, "cannot decode: {m}"),
            DecodeError::NoAudio => write!(f, "no playable audio stream"),
        }
    }
}

const UNKNOWN_RATE: u32 = 44_100;

/// Decode errors are not fatal: take the next packet and try again, but a run
/// of this many failures means the file is broken, not unlucky.
const MAX_DECODE_RETRIES: usize = 3;

/// A seekable stream of f32 samples that a rodio `Sink` can play.
pub struct FileSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::Decoder>,
    track_id: u32,
    /// Samples of the most recently decoded packet, interleaved by channel.
    buffer: SampleBuffer<f32>,
    /// Read cursor into `buffer`, in samples.
    cursor: usize,
    spec: SignalSpec,
    total: Duration,
    exhausted: bool,
}

impl FileSource {
    /// Open `path` and decode its first audio packet, so channel count, sample
    /// rate and duration are known before anything is queued for playback.
    pub fn open(path: &Path) -> Result<FileSource, DecodeError> {
        let file = File::open(path).map_err(|e| DecodeError::Io(e.to_string()))?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        Self::open_reader(file, ext.as_deref())
    }

    /// Decode the first audio packet from any seekable byte source - a file on
    /// disk or a stream through an archive entry. `ext` is a format hint
    /// (typically the file/entry extension).
    pub fn open_reader<R>(reader: R, ext: Option<&str>) -> Result<FileSource, DecodeError>
    where
        R: MediaSource + 'static,
    {
        // A plain seekable source gives symphonia a correct byte_len(), which
        // is exactly what rodio's wrapper gets wrong (see the module comment).
        let mss = MediaSourceStream::new(Box::new(reader), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = ext {
            hint.with_extension(ext);
        }
        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let meta_opts = MetadataOptions::default();

        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &format_opts, &meta_opts)
            .map_err(|e| DecodeError::Format(e.to_string()))?;

        // Prefer the container's default track, but never settle for a stream we
        // cannot decode (video, subtitles, unimplemented codec).
        let default_id = probed.format.default_track().map(|t| t.id);
        let chosen = probed
            .format
            .tracks()
            .iter()
            .find(|t| Some(t.id) == default_id && t.codec_params.codec != CODEC_TYPE_NULL)
            .or_else(|| {
                probed
                    .format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            })
            .ok_or(DecodeError::NoAudio)?;

        let track_id = chosen.id;
        let params = chosen.codec_params.clone();
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| DecodeError::Format(e.to_string()))?;

        // Duration from the container's frame count; bitrate-based estimates are
        // left out because they are wrong often enough to misplace the progress
        // bar, and 0 just means "length unknown" to the UI.
        let total = match (params.time_base, params.n_frames) {
            (Some(base), Some(frames)) => {
                let t = base.calc_time(frames);
                Duration::new(t.seconds, (t.frac * 1e9).round() as u32)
            }
            _ => Duration::ZERO,
        };

        // Placeholder spec until the first packet reports the real one. It must
        // carry at least one channel: Channels' Default is the *empty* set, and
        // SampleBuffer::new divides by the channel count.
        let spec = SignalSpec::new(UNKNOWN_RATE, Channels::FRONT_LEFT);
        let mut src = FileSource {
            format: probed.format,
            decoder,
            track_id,
            buffer: SampleBuffer::new(0, spec),
            cursor: 0,
            spec,
            total,
            exhausted: false,
        };
        // Decode one packet up front: the sink needs channels and sample rate
        // immediately, and a file with no decodable packets should be reported
        // now rather than silently playing nothing at all.
        if !src.fill() {
            return Err(DecodeError::Format("no decodable audio packets".into()));
        }
        Ok(src)
    }

    /// Pull the next packet of this track and decode it into `buffer`,
    /// resetting the read cursor. Returns false once the stream is exhausted
    /// or stops being decodable; the caller then ends the track.
    fn fill(&mut self) -> bool {
        if self.exhausted {
            return false;
        }
        let mut decode_errors = 0;
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                // A truncated tail or an IO error ends the track where it got
                // to, rather than failing playback outright.
                Err(_) => {
                    self.exhausted = true;
                    return false;
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    let (spec, buffer) = Self::to_interleaved(buf);
                    self.spec = spec;
                    self.buffer = buffer;
                    self.cursor = 0;
                    return true;
                }
                Err(_) => {
                    // One bad packet is noise; a run of them is a broken file.
                    decode_errors += 1;
                    if decode_errors > MAX_DECODE_RETRIES {
                        self.exhausted = true;
                        return false;
                    }
                }
            }
        }
    }

    /// `Other` is rodio's variant meant for custom `try_seek` implementations;
    /// carrying the symphonia error keeps whatever went wrong inspectable.
    fn seek_error(e: symphonia::core::errors::Error) -> rodio::source::SeekError {
        rodio::source::SeekError::Other(Box::new(e))
    }

    /// Convert a freshly decoded buffer into an owned, interleaved f32 buffer.
    /// It is a free function rather than a method because the decoded buffer
    /// borrows the decoder, and callers need `&mut self` right after. Shared by
    /// `fill` and `try_seek`.
    fn to_interleaved(buf: AudioBufferRef<'_>) -> (SignalSpec, SampleBuffer<f32>) {
        let spec = *buf.spec();
        let mut buffer = SampleBuffer::<f32>::new(
            symphonia::core::units::Duration::from(buf.capacity() as u64),
            spec,
        );
        // Converts from whatever sample type the codec emitted and interleaves
        // the channels, so `next` is a flat cursor walk.
        buffer.copy_interleaved_ref(buf);
        (spec, buffer)
    }
}

/// Hand-written because the format reader and codec decoder are trait objects
/// with no `Debug`. Shows what the sink will see, which is what matters when a
/// file misbehaves.
impl std::fmt::Debug for FileSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSource")
            .field("track_id", &self.track_id)
            .field("channels", &self.spec.channels.count())
            .field("sample_rate", &self.spec.rate)
            .field("total", &self.total)
            .field("exhausted", &self.exhausted)
            .finish()
    }
}

impl Iterator for FileSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        loop {
            if let Some(sample) = self.buffer.samples().get(self.cursor) {
                let s = *sample;
                self.cursor += 1;
                return Some(s);
            }
            // The current packet is consumed: decode the next one. Only when
            // that fails too is the track actually over, which is what tells
            // the sink playback ended.
            if !self.fill() {
                self.exhausted = true;
                return None;
            }
        }
    }
}

impl Source for FileSource {
    fn current_frame_len(&self) -> Option<usize> {
        // Mirrors rodio's own symphonia decoder: the engine re-reads
        // `channels`/`sample_rate` every time this many samples have been
        // consumed, and 0 signals "no more data".
        Some(self.buffer.samples().len())
    }

    fn channels(&self) -> u16 {
        self.spec.channels.count() as u16
    }

    fn sample_rate(&self) -> u32 {
        self.spec.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        (!self.total.is_zero()).then_some(self.total)
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        // Seeking at or past the end is meaningless: land just before EOF,
        // which is as far as the container will let us go.
        let time = if !self.total.is_zero() && pos >= self.total {
            (self.total.as_secs_f64() - 0.01).max(0.0)
        } else {
            pos.as_secs_f64()
        };

        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: time.into(),
                    track_id: None,
                },
            )
            .map_err(Self::seek_error)?;

        // The reader snaps to the nearest seek point *before* `time`; walk past
        // the packets in between so playback resumes at the requested instant.
        // A new buffer always starts at a packet boundary, so the first sample
        // handed out after a seek is always channel 0.
        let mut required = seeked.required_ts.saturating_sub(seeked.actual_ts);
        let packet = loop {
            let candidate = self.format.next_packet().map_err(Self::seek_error)?;
            if candidate.dur() > required {
                break candidate;
            }
            required -= candidate.dur();
        };

        let buf = self.decoder.decode(&packet).map_err(Self::seek_error)?;
        let (spec, buffer) = Self::to_interleaved(buf);
        self.spec = spec;
        self.buffer = buffer;
        self.cursor = 0;
        self.exhausted = false;
        Ok(())
    }
}
