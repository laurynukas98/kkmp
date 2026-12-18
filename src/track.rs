use std::path::{Path, PathBuf};
use std::time::Duration;

/// Supported audio extensions. Anything else found while scanning is ignored.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "mp4", "aac", "wav", "wma", "aiff", "aif", "ape",
    "mka", "webm",
];

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = e.to_ascii_lowercase();
            AUDIO_EXTENSIONS.contains(&e.as_str())
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Track {
    pub path: PathBuf,
    /// Path of the file *inside* a zip/rar archive when `path` is the archive
    /// itself; `None` for ordinary files on disk. Old playlists without the
    /// field simply deserialize as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Album artist from the tags; shown only when `artist` is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub albumartist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// Tag year, kept as written in the file ("1994", "1994-05", ...).
    pub year: Option<String>,
    /// Stored as whole milliseconds so the JSON stays human-readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Decoder sample rate in Hz, read during scan or probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    /// Bytes of the played data on disk: the file's size, or for an archive
    /// entry its compressed (packed) size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
    /// Start offset into a shared album image: a cue-sheet pseudo-track plays
    /// from this point on, so playback discards the audio before it. Old
    /// playlists without the field deserialize as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_offset_ms: Option<u64>,
}

impl Track {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            ..Default::default()
        }
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration_ms.map(Duration::from_millis)
    }

    pub fn set_duration(&mut self, d: Option<Duration>) {
        self.duration_ms = d.map(|d| d.as_millis() as u64);
    }

    /// True when the track is an internet radio stream rather than a file.
    pub fn is_stream(&self) -> bool {
        crate::stream::is_stream(&self.path)
    }

    /// Best-effort title: tag title when present, otherwise the file stem -
    /// of the entry inside an archive when there is one.
    pub fn display_title(&self) -> String {
        self.title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let stem_path = match &self.entry {
                    Some(e) => Path::new(e),
                    None => self.path.as_path(),
                };
                stem_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| String::from("<unknown>"))
    }

    /// Where the track lives, for display: `archive › entry` for archive
    /// tracks, the plain path otherwise.
    pub fn display_location(&self) -> String {
        match &self.entry {
            Some(e) => format!("{} › {}", self.path.display(), e),
            None => self.path.to_string_lossy().into_owned(),
        }
    }

    /// The file kind for the column: the member's extension when the track
    /// lives inside an archive, else the file's own. Streams have no file at
    /// all, so they get their own word.
    pub fn display_format(&self) -> String {
        if crate::stream::is_stream(&self.path) {
            return "radio".to_string();
        }
        let src = match &self.entry {
            Some(e) => Path::new(e),
            None => &self.path,
        };
        src.extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| "?".to_string())
    }

    pub fn display_artist(&self) -> String {
        self.artist
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.albumartist.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| String::from("Unknown artist"))
    }

    pub fn duration_or_zero(&self) -> Duration {
        self.duration().unwrap_or(Duration::ZERO)
    }

    /// De-duplication key: two tracks collide only when they are the same
    /// file *and* the same entry inside it.
    pub fn key(&self) -> String {
        match &self.entry {
            Some(e) => format!("{}::{}", self.path.to_string_lossy(), e).to_lowercase(),
            None => self.path.to_string_lossy().to_lowercase(),
        }
    }
}

/// The slice of a shared album image a pseudo-track owns. The image keeps
/// going after `end_ms`; the pseudo-track stops there, and rodio's Finished
/// event then advances the queue on time instead of at the image's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSpan {
    pub start_ms: u64,
    pub end_ms: Option<u64>,
}

/// Identifies one playable unit: a file on disk, a named entry inside a
/// zip/rar archive, and the image slice when the track is a cue-sheet
/// pseudo-track of a shared image. Playback, dedupe and the desktop remote
/// all speak this one type, so identity cannot drift between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRef {
    pub path: PathBuf,
    pub entry: Option<String>,
    pub span: Option<ImageSpan>,
}

impl Track {
    /// The playback identity of this track.
    pub fn track_ref(&self) -> TrackRef {
        TrackRef {
            path: self.path.clone(),
            entry: self.entry.clone(),
            span: self.start_offset_ms.map(|off| ImageSpan {
                start_ms: off,
                end_ms: self.duration_ms.map(|d| off + d),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Track;

    #[test]
    fn albumartist_shows_when_artist_is_missing() {
        let mut t = Track::new("/m/a.flac");
        assert_eq!(t.display_artist(), "Unknown artist");
        t.albumartist = Some("Various".into());
        assert_eq!(t.display_artist(), "Various");
        t.artist = Some("Real".into());
        assert_eq!(t.display_artist(), "Real");
    }

    #[test]
    fn blank_artist_falls_through_to_albumartist() {
        let mut t = Track::new("/m/a.flac");
        t.artist = Some("   ".into());
        t.albumartist = Some("Various".into());
        assert_eq!(t.display_artist(), "Various");
    }
}
