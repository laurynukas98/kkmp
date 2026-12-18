use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app::{Cols, GroupBy};
use crate::playlist::RepeatMode;

/// A snapshot of the playback state, saved periodically while kkmp runs and
/// once more on exit, so the next start can pick up where the last one left
/// off: same playlist, same track, same position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    /// The live (playing) playlist, by name.
    pub playlist: Option<String>,
    /// Playlist index of the track that was under the cursor.
    pub track_index: Option<usize>,
    pub position_ms: u64,
    /// True when audio was actually playing at save time. A paused or stopped
    /// session restores paused, so reopening does not blast the room.
    pub was_playing: bool,
    pub volume: f32,
    pub muted: bool,
    pub shuffle: bool,
    /// Restoring the seed keeps the shuffle order identical to the last run.
    pub shuffle_seed: u64,
    pub repeat: RepeatMode,
    /// Table column visibility, so the header menu's choice survives a
    /// restart. Sessions written before this field existed fall back to
    /// the default four columns.
    #[serde(default)]
    pub cols: Cols,
    /// The track list's grouping choice. Sessions written before this field
    /// existed fall back to no grouping.
    #[serde(default)]
    pub group_by: GroupBy,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            playlist: None,
            track_index: None,
            position_ms: 0,
            was_playing: false,
            volume: 1.0,
            muted: false,
            shuffle: false,
            shuffle_seed: 0,
            repeat: RepeatMode::default(),
            cols: Cols::default(),
            group_by: GroupBy::Off,
        }
    }
}

/// Where the session lives: next to the playlists directory rather than
/// inside it, so the playlist listing never sees it.
/// `~/.config/kkmp/playlists` -> `~/.config/kkmp/session.json`.
pub fn path_for(store_dir: &Path) -> PathBuf {
    store_dir.parent().unwrap_or(store_dir).join("session.json")
}

/// Read the saved session. Any problem (missing, unreadable, corrupted by a
/// crash mid-write) simply means "nothing to resume".
pub fn load(path: &Path) -> Option<Session> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write the session. Best effort by design: a session that cannot be saved
/// must never take the player down with it.
pub fn save(path: &Path, session: &Session) {
    if let Ok(json) = serde_json::to_string(session) {
        let _ = fs::write(path, json);
    }
}
