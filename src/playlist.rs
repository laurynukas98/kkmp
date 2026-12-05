use std::path::Path;
use std::time::Duration;

use crate::error::{Error, Result};
use crate::track::Track;

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Playlist {
    pub name: String,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

impl Playlist {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tracks: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn total_duration(&self) -> Duration {
        self.tracks.iter().map(|t| t.duration_or_zero()).sum()
    }

    pub fn contains(&self, path: &Path) -> bool {
        let key = path.to_string_lossy().to_lowercase();
        self.tracks.iter().any(|t| t.key() == key)
    }

    pub fn index_of(&self, path: &Path) -> Option<usize> {
        let key = path.to_string_lossy().to_lowercase();
        self.tracks.iter().position(|t| t.key() == key)
    }

    /// Add a track unless it is already present. Returns true when inserted.
    pub fn add(&mut self, track: Track) -> bool {
        // Cue-sheet pseudo-tracks share one image path, so the path alone is
        // not the identity: an entry inside an archive, and a start offset
        // into that entry, make two pseudo-tracks of one image distinct.
        let dup = self.tracks.iter().any(|t| {
            t.path == track.path
                && t.entry == track.entry
                && t.start_offset_ms == track.start_offset_ms
        });
        if dup {
            return false;
        }
        self.tracks.push(track);
        true
    }

    /// Append every track that is not already present. Returns how many were added.
    pub fn add_all(&mut self, tracks: impl IntoIterator<Item = Track>) -> usize {
        let mut n = 0;
        for t in tracks {
            if self.add(t) {
                n += 1;
            }
        }
        n
    }

    pub fn remove(&mut self, index: usize) -> Result<Track> {
        if index >= self.tracks.len() {
            return Err(Error::OutOfRange);
        }
        Ok(self.tracks.remove(index))
    }

    pub fn swap(&mut self, a: usize, b: usize) -> Result<()> {
        if a >= self.tracks.len() || b >= self.tracks.len() {
            return Err(Error::OutOfRange);
        }
        self.tracks.swap(a, b);
        Ok(())
    }

    pub fn move_up(&mut self, index: usize) -> Result<()> {
        if index == 0 {
            return Ok(());
        }
        self.swap(index, index - 1)
    }

    pub fn move_down(&mut self, index: usize) -> Result<()> {
        if index + 1 >= self.tracks.len() {
            return Ok(());
        }
        self.swap(index, index + 1)
    }

    /// Sort by artist, then title (case-insensitive).
    pub fn sort_tracks(&mut self) {
        self.tracks.sort_by(|a, b| {
            (
                a.display_artist().to_lowercase(),
                a.display_title().to_lowercase(),
            )
                .cmp(&(
                    b.display_artist().to_lowercase(),
                    b.display_title().to_lowercase(),
                ))
        });
    }

    pub fn clear(&mut self) {
        self.tracks.clear();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn label(self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }

    pub fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }
}
