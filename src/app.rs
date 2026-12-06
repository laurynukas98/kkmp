use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::widgets::ListState;
use serde::{Deserialize, Serialize};

use crate::archive;
use crate::audio::{Audio, Event, VIZ_BANDS};
use crate::cover::Cover;
use crate::playlist::{Playlist, RepeatMode};
use crate::queue::{Queue, Step};
use crate::scanner::{self, suggest_playlist_name};
use crate::session::{self, Session};
use crate::storage::Store;
use crate::track::Track;
use crate::ui::{Hit, HitMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Playlists,
    Tracks,
    NowPlaying,
}

impl Tab {
    pub const ALL: [Tab; 3] = [Tab::Playlists, Tab::Tracks, Tab::NowPlaying];
    pub fn title(self) -> &'static str {
        match self {
            Tab::Playlists => " Playlists ",
            Tab::Tracks => " Tracks ",
            Tab::NowPlaying => " Now Playing ",
        }
    }
}

/// One rendered cover cell per terminal cell: glyph plus fg/bg colours.
pub type CoverGrid = Vec<Vec<(char, ratatui::style::Color, ratatui::style::Color)>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    List,
    SeekBar,
}

/// Which level of the track context menu is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    /// "Remove from playlist" / "Add to playlist ›".
    Root,
    /// Pick one of the other playlists to copy the track into.
    AddTo,
    /// Show / hide a table column; opened by right-clicking the header.
    Cols,
}

/// One table column that can be hidden or shown from the header menu, in
/// display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Col {
    Num,
    Title,
    Artist,
    Length,
    Format,
    Year,
    Album,
}

impl Col {
    pub const ALL: [Col; 7] = [
        Col::Num,
        Col::Title,
        Col::Artist,
        Col::Length,
        Col::Format,
        Col::Year,
        Col::Album,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Col::Num => "#",
            Col::Title => "TITLE",
            Col::Artist => "ARTIST",
            Col::Length => "LENGTH",
            Col::Format => "FORMAT",
            Col::Year => "YEAR",
            Col::Album => "ALBUM",
        }
    }
}

/// Which table columns are visible. The default is what the player has
/// always shown: #, TITLE, ARTIST, LENGTH.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cols {
    pub num: bool,
    pub title: bool,
    pub artist: bool,
    pub length: bool,
    pub format: bool,
    pub year: bool,
    pub album: bool,
}

impl Default for Cols {
    fn default() -> Self {
        Self {
            num: true,
            title: true,
            artist: true,
            length: true,
            format: false,
            year: false,
            album: false,
        }
    }
}

impl Cols {
    pub fn visible(&self, c: Col) -> bool {
        match c {
            Col::Num => self.num,
            Col::Title => self.title,
            Col::Artist => self.artist,
            Col::Length => self.length,
            Col::Format => self.format,
            Col::Year => self.year,
            Col::Album => self.album,
        }
    }

    pub fn toggle(&mut self, c: Col) {
        let v = self.visible(c);
        match c {
            Col::Num => self.num = !v,
            Col::Title => self.title = !v,
            Col::Artist => self.artist = !v,
            Col::Length => self.length = !v,
            Col::Format => self.format = !v,
            Col::Year => self.year = !v,
            Col::Album => self.album = !v,
        }
    }
}

/// The open track context menu: right-click a track row or press `m`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub kind: MenuKind,
    /// Cursor within the entries of the current level.
    pub sel: usize,
    /// Playlist index of the track the menu belongs to.
    pub track: usize,
    /// False when the track belongs to a browsed (non-live) copy.
    pub live: bool,
    /// Screen position the popup anchors to (below and right of the row,
    /// clamped to the screen while drawing).
    pub at: (u16, u16),
}

/// Everything the player owns: the playlists on disk, the working playlist, the
/// play queue, and the audio worker.
pub struct App {
    pub store: Store,
    pub audio: Audio,

    pub playlist_names: Vec<String>,
    /// (name, track count, total duration) per saved playlist, cached so the UI
    /// does not re-read every file on every frame.
    pub playlist_meta: Vec<(String, usize, Duration)>,
    pub playlists_state: ListState,
    pub active: String,
    pub playlist: Playlist,
    pub queue: Queue,

    pub tab: Tab,
    pub focus: Focus,
    pub mode: Mode,
    pub input: String,

    pub track_state: ListState,
    /// Table column visibility, toggled from the header menu and kept in
    /// the session.
    pub cols: Cols,
    /// Scroll offsets of the three lists, kept between frames so a click or
    /// a wheel notch on an already-visible row never snaps the view.
    pub track_offset: usize,
    pub playlist_offset: usize,
    pub now_offset: usize,
    /// Click targets for the current frame, rebuilt by ui::draw.
    pub hits: HitMap,
    /// Last pointer position, so hover survives redraws.
    pub mouse_pos: Option<(u16, u16)>,
    /// What the pointer is over in the current layout; ui::draw re-derives it
    /// from `mouse_pos` every frame so scrolling cannot leave it stale.
    pub hover: Option<Hit>,
    /// Smoothed spectrum levels for the header equalizer, refreshed every
    /// frame in ui::draw.
    pub viz: [f32; VIZ_BANDS],
    /// Left button held down, for seek drags.
    mouse_held: bool,
    /// The previous click, so a second one nearby counts as a double-click.
    last_click: Option<(Hit, std::time::Instant)>,
    /// How close two clicks must be (in time) to read as a double-click.
    double_click_window: Duration,
    /// A playlist opened for browsing while another one is playing. The Tracks
    /// tab shows this instead of the live playlist; playing a track from it
    /// promotes it to the live playback context. `None` in the common case,
    /// where Tracks simply shows (and edits) the playlist that is playing.
    pub browse: Option<Playlist>,
    /// Selection of the Now Playing tab: a row into the *live* playlist
    /// (unfiltered), independent of what the Tracks tab has selected.
    pub now_state: ListState,
    pub filter: String,
    /// Visible playlist indices for the current filter (row -> playlist index).
    pub rows: Vec<usize>,

    pub repeat: RepeatMode,
    pub volume: f32,
    pub muted_from: Option<f32>,

    pub status: String,
    pub error: Option<String>,
    /// Error auto-clears so it cannot sit on screen forever.
    pub error_at: std::time::Instant,
    pub shown_error: Option<String>,
    pub confirm_remove: Option<usize>,

    pub dirty: bool,
    pub quit: bool,
    pub help: bool,
    pub show_path: bool,
    /// The open track context menu, if any.
    pub menu: Option<Menu>,

    /// Cover art for the current track, extracted once on load. The UI caches
    /// the rendered cells keyed by box size so a resize does not re-decode.
    pub cover: Option<Cover>,
    /// Dimmed full-area render of `cover`, keyed by box size - decoding the
    /// jacket every frame would be wasteful.
    pub cover_bg: Option<((u16, u16), CoverGrid)>,
    pub show_cover: bool,
    /// Underrun count last surfaced in the status line.
    alsa_underruns_seen: usize,
    /// MPRIS session-bus handle; None without a session bus or off-platform.
    pub mpris: Option<crate::mpris::Mpris>,
    /// Bumped on every seek so MPRIS watchers emit `Seeked`.
    mpris_seeks: u64,

    pub seed: u64,
    pub probe: bool,
    pub max_depth: usize,
    pub seek_step: u64,
    pub prev_time_ms: u64,
    /// Metadata pass left running after a scan, advanced a slice per frame so
    /// the UI never freezes on a large library.
    pub probe_queue: Option<ProbeQueue>,
    /// The worker pool behind the in-flight metadata pass.
    probe_pass: Option<ProbePass>,
    /// Message for the loading overlay while a blocking phase runs (the
    /// startup folder scan). `None` when nothing is loading.
    pub loading: Option<String>,
    /// Work main.rs hands to run_tui: the startup folder scan and the
    /// play/pause decision, both of which need the terminal first.
    pub startup: Option<Startup>,
    /// Size of the last drawn frame, used to map mouse clicks to rows/columns.
    pub screen: ratatui::layout::Rect,
}

impl App {
    pub fn new(store: Store, seed: u64, probe: bool, max_depth: usize, seek_step: u64) -> App {
        let audio = Audio::open();
        let mut app = App {
            store,
            audio,
            playlist_names: Vec::new(),
            playlist_meta: Vec::new(),
            playlists_state: ListState::default(),
            active: String::new(),
            playlist: Playlist::default(),
            queue: Queue::new(0, false, seed),
            tab: Tab::Tracks,
            focus: Focus::List,
            mode: Mode::Normal,
            input: String::new(),
            track_state: ListState::default(),
            cols: Cols::default(),
            track_offset: 0,
            playlist_offset: 0,
            now_offset: 0,
            hits: HitMap::default(),
            mouse_pos: None,
            hover: None,
            viz: [0.0; VIZ_BANDS],
            mouse_held: false,
            last_click: None,
            double_click_window: Duration::from_millis(400),
            browse: None,
            now_state: ListState::default(),
            filter: String::new(),
            rows: Vec::new(),
            repeat: RepeatMode::Off,
            volume: 1.0,
            muted_from: None,
            status: String::from("Ready"),
            error: None,
            error_at: std::time::Instant::now(),
            shown_error: None,
            confirm_remove: None,
            menu: None,
            dirty: false,
            cover: None,
            cover_bg: None,
            show_cover: true,
            alsa_underruns_seen: 0,
            mpris: None,
            mpris_seeks: 0,
            quit: false,
            help: false,
            show_path: false,
            seed,
            probe,
            max_depth,
            seek_step,
            prev_time_ms: 0,
            probe_queue: None,
            probe_pass: None,
            loading: None,
            startup: None,
            screen: ratatui::layout::Rect::new(0, 0, 80, 24),
        };
        app.audio.set_volume(app.volume);
        app.refresh_playlists();
        app.rebuild_rows();
        if let Some(e) = app.audio.audio_error() {
            app.error = Some(format!("audio unavailable: {e}"));
        }
        app
    }

    // ------------------------------------------------------------ playlist files

    pub fn refresh_playlists(&mut self) {
        match self.store.list() {
            Ok(names) => self.playlist_names = names,
            Err(e) => self.error = Some(e.to_string()),
        }
        let too_far = self
            .playlists_state
            .selected()
            .map(|i| i >= self.playlist_names.len());
        if too_far == Some(true) {
            self.playlists_state
                .select(Some(self.playlist_names.len().saturating_sub(1)));
        }
        if self.playlists_state.selected().is_none() && !self.playlist_names.is_empty() {
            self.playlists_state.select(Some(0));
        }
        self.playlist_meta = self
            .playlist_names
            .iter()
            .map(|n| match self.store.load(n) {
                Ok(pl) => (n.clone(), pl.len(), pl.total_duration()),
                Err(_) => (n.clone(), 0, Duration::ZERO),
            })
            .collect();
    }

    pub fn selected_playlist(&self) -> Option<&str> {
        self.playlists_state
            .selected()
            .and_then(|i| self.playlist_names.get(i))
            .map(|s| s.as_str())
    }

    /// Load a saved playlist into the working slot, replacing whatever the
    /// Tracks tab shows and stopping playback (`:open`, or opening from the
    /// Playlists tab while nothing is playing).
    pub fn open_playlist(&mut self, name: &str) {
        match self.store.load(name) {
            Ok(pl) => {
                let count = pl.len();
                // A metadata pass still running belongs to the previous list.
                self.cancel_probe();
                self.browse = None;
                self.playlist = pl;
                self.active = name.to_string();
                self.audio.stop();
                self.queue.set_len(count);
                self.track_state
                    .select(if count == 0 { None } else { Some(0) });
                self.now_state
                    .select(if count == 0 { None } else { Some(0) });
                self.track_offset = 0;
                self.playlist_offset = 0;
                self.now_offset = 0;
                self.dirty = false;
                self.rebuild_rows();
                self.status = format!("Loaded {name} ({count} tracks)");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Open a playlist *without* touching what is playing: the Tracks tab
    /// shows it, and playing one of its tracks promotes it to the live
    /// context. Used when something is already playing.
    pub fn browse_playlist(&mut self, name: &str) {
        match self.store.load(name) {
            Ok(pl) => {
                if pl.is_empty() {
                    self.error = Some(format!("playlist {name} is empty"));
                    return;
                }
                // A metadata pass belongs to the list it was started for.
                self.cancel_probe();
                let count = pl.len();
                self.browse = Some(pl);
                self.rebuild_rows();
                self.track_state.select(Some(0));
                self.tab = Tab::Tracks;
                self.status = format!(
                    "Browsing {name} ({count} tracks) - Enter on a track to play it, Esc to go back"
                );
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Make the browsed playlist the live playback context. Row indices keep
    /// their meaning because the browsed list *is* the one being shown.
    fn adopt_browse(&mut self) {
        let Some(pl) = self.browse.take() else {
            return;
        };
        self.cancel_probe();
        self.audio.stop();
        self.active = pl.name.clone();
        self.playlist = pl;
        self.queue.set_len(self.playlist.len());
        self.rebuild_rows();
        self.status = format!("Playing from {}", self.active_display());
    }

    pub fn create_playlist(&mut self, name: &str) {
        let name = Store::sanitize(name);
        if name.is_empty() {
            self.error = Some("playlist name is empty".into());
            return;
        }
        if self.store.exists(&name) {
            self.error = Some(format!("{name} already exists"));
            return;
        }
        let pl = Playlist::new(&name);
        match self.store.save(&pl) {
            Ok(_) => {
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| n == &name) {
                    self.playlists_state.select(Some(i));
                }
                self.open_playlist(&name);
                self.status = format!("Created {name}");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Persist the working playlist, honouring `save --as NAME` and refusing to
    /// write two files with the same name. While browsing another playlist,
    /// this saves the browsed copy (under its own name, or `NAME`).
    /// Write the working playlist (or the browsed copy) back to disk right
    /// after an edit, so a playlist that exists as a file never drifts from
    /// what the player shows and never asks to be saved again. A playlist
    /// with no file yet (a fresh scan, not named with :save / --new) keeps
    /// the unsaved marker until the user gives it one.
    fn persist_current(&mut self) {
        let (pl, name) = if self.browsing() {
            match self.browse.clone() {
                Some(b) => {
                    let name = b.name.clone();
                    (b, name)
                }
                None => return,
            }
        } else {
            (self.playlist.clone(), self.active.clone())
        };
        if name.is_empty() || !self.store.exists(&name) {
            // Nothing on disk to update yet.
            self.dirty = true;
            return;
        }
        if let Err(e) = self.store.save(&pl) {
            self.error = Some(e.to_string());
            return;
        }
        // Keep the Playlists tab's cached counts and durations in step with
        // the file we just wrote.
        self.refresh_meta(&name, &pl);
    }

    /// Update one playlist's cached (count, duration) in place, without
    /// re-reading every playlist from disk - edits can arrive key-repeat
    /// fast. A name that is not cached yet means the file is new to the
    /// store, so the whole list gets rebuilt.
    fn refresh_meta(&mut self, name: &str, pl: &Playlist) {
        match self.playlist_meta.iter_mut().find(|(n, _, _)| n == name) {
            Some(entry) => *entry = (name.to_string(), pl.len(), pl.total_duration()),
            None => self.refresh_playlists(),
        }
    }

    pub fn save_playlist(&mut self, as_name: Option<&str>) {
        if self.browse.is_some() {
            let mut pl = self.browse.clone().expect("checked above");
            match as_name {
                Some(n) => {
                    let n = Store::sanitize(n);
                    if n.is_empty() {
                        self.error = Some("playlist name is empty".into());
                        return;
                    }
                    pl.name = n;
                }
                None if pl.name.is_empty() => {
                    self.error = Some("using --as <name>".into());
                    return;
                }
                None => {}
            }
            match self.store.save(&pl) {
                Ok(path) => {
                    self.dirty = false;
                    self.refresh_playlists();
                    if let Some(i) = self.playlist_names.iter().position(|n| *n == pl.name) {
                        self.playlists_state.select(Some(i));
                    }
                    self.status = format!("Saved {} tracks to {}", pl.len(), path.display());
                }
                Err(e) => self.error = Some(e.to_string()),
            }
            return;
        }
        let name = match as_name {
            Some(n) => {
                let n = Store::sanitize(n);
                if n.is_empty() {
                    self.error = Some("playlist name is empty".into());
                    return;
                }
                self.active = n.clone();
                n
            }
            None if self.active.is_empty() => {
                let n = Store::sanitize(&self.playlist.name);
                if n.is_empty() {
                    self.error.get_or_insert_with(|| "using --as <name>".into());
                }
                self.active = n.clone();
                n
            }
            None => self.active.clone(),
        };
        self.playlist.name = name.clone();
        match self.store.save(&self.playlist) {
            Ok(path) => {
                self.dirty = false;
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| n == &name) {
                    self.playlists_state.select(Some(i));
                }
                self.status = format!("Saved {} tracks to {}", self.playlist.len(), path.display());
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    pub fn delete_playlist(&mut self, name: &str) {
        match self.store.delete(name) {
            Ok(()) => {
                self.refresh_playlists();
                if self.browse.as_ref().is_some_and(|b| b.name == name) {
                    self.browse = None;
                    self.rebuild_rows();
                }
                if self.active == name {
                    self.active = String::new();
                    self.cancel_probe();
                    self.playlist = Playlist::default();
                    self.audio.stop();
                    self.queue.note_cleared();
                    self.rebuild_rows();
                }
                self.status = format!("Deleted playlist {name}");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    pub fn rename_playlist(&mut self, new_name: &str) {
        if self.active.is_empty() {
            self.error = Some("no playlist selected to rename".into());
            return;
        }
        let old = self.active.clone();
        match self.store.rename(&old, new_name) {
            Ok(new) => {
                self.active = new.clone();
                self.playlist.name = new.clone();
                if let Some(b) = self.browse.as_mut() {
                    if b.name == old {
                        b.name = new.clone();
                    }
                }
                self.dirty = false;
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| *n == new) {
                    self.playlists_state.select(Some(i));
                }
                self.status = format!("Renamed {old} -> {new}");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    // ------------------------------------------------------------- track lookups

    /// Begin the incremental metadata pass. Tag and duration reads are
    /// independent per file, so they run on a small worker pool; the UI
    /// thread only collects results inside its tick budget.
    fn start_probe_pass(&mut self) {
        let total = self.visible().len();
        if total == 0 {
            return;
        }
        self.cancel_probe();
        self.probe_queue = Some(ProbeQueue {
            cursor: 0,
            total,
            updated: 0,
            start: std::time::Instant::now(),
            to_browse: self.browsing(),
        });
        // Workers read a snapshot of the tracks; indices address it - and, as
        // long as nothing is removed mid-pass, the live playlist.
        let tracks = Arc::new(self.visible().tracks.clone());
        // Cue-sheet pseudo-tracks of one image share an entry: probing the
        // image once serves them all, instead of decompressing it per track.
        let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
        let mut seen: std::collections::HashMap<(&Path, &Option<String>), usize> =
            std::collections::HashMap::new();
        for i in 0..total {
            let key: (&Path, &Option<String>) = (tracks[i].path.as_path(), &tracks[i].entry);
            match seen.get(&key) {
                Some(&g) => groups[g].1.push(i),
                None => {
                    seen.insert(key, groups.len());
                    groups.push((i, vec![i]));
                }
            }
        }
        let pending = Arc::new(Mutex::new(groups.into_iter().rev().collect::<Vec<_>>()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, 8)
            .min(total);
        for _ in 0..workers {
            let (tracks, pending, stop, tx) =
                (tracks.clone(), pending.clone(), stop.clone(), tx.clone());
            std::thread::spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let next = pending.lock().unwrap().pop();
                let Some((rep, members)) = next else { break };
                let info = scanner::probe_track(&tracks[rep]);
                for j in members {
                    let msg = match &info {
                        Some(info) => ProbeMsg::Hit(j, info.clone()),
                        None => ProbeMsg::Miss,
                    };
                    if tx.send(msg).is_err() {
                        return;
                    }
                }
            });
        }
        self.probe_pass = Some(ProbePass { stop, rx });
    }

    /// Collect worker results for up to ~25 ms per tick so a huge library
    /// never freezes the UI, and report progress in the status line.
    pub fn pump_probe(&mut self) {
        let Some(mut q) = self.probe_queue.take() else {
            return;
        };
        // A pass aimed at a browsed copy dies with it.
        if q.to_browse && self.browse.is_none() {
            return;
        }
        let budget = std::time::Duration::from_millis(25);
        let t0 = std::time::Instant::now();
        let mut pass = self.probe_pass.take();
        if let Some(p) = pass.as_mut() {
            loop {
                if t0.elapsed() >= budget {
                    break;
                }
                match p.rx.try_recv() {
                    Ok(ProbeMsg::Hit(i, info)) => {
                        q.cursor += 1;
                        if let Some(t) = self.visible_mut().tracks.get_mut(i) {
                            if apply_probe_info(t, &info) {
                                q.updated += 1;
                            }
                        }
                    }
                    Ok(ProbeMsg::Miss) => q.cursor += 1,
                    Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }
        self.probe_pass = pass;
        let len = self.visible().len();
        let done = q.cursor >= len;
        let total = q.total.max(len);
        let updated = q.updated;
        let cursor = q.cursor;
        if done {
            self.probe_queue = None;
            if let Some(p) = self.probe_pass.take() {
                p.stop.store(true, Ordering::Relaxed);
            }
            if updated > 0 {
                self.persist_current();
            }
            self.status = format!("{len} track(s), read metadata for {updated}");
        } else {
            self.status = format!("Reading metadata {cursor}/{total}...");
            self.probe_queue = Some(q);
        }
    }

    pub fn probe_running(&self) -> bool {
        self.probe_queue.is_some()
    }

    /// Abandon an in-flight metadata pass, e.g. because the working playlist was
    /// replaced while it was running. The workers see the stop flag and wind down.
    pub fn cancel_probe(&mut self) {
        self.probe_queue = None;
        if let Some(pass) = self.probe_pass.take() {
            pass.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Name to show in a header, falling back when the list was never saved.
    pub fn active_display(&self) -> &str {
        if self.active.is_empty() {
            "unnamed playlist"
        } else {
            &self.active
        }
    }

    /// The playlist the Tracks tab shows and edits: the browsed copy when one
    /// is open, else the live playback context.
    pub fn visible(&self) -> &Playlist {
        self.browse.as_ref().unwrap_or(&self.playlist)
    }

    fn visible_mut(&mut self) -> &mut Playlist {
        self.browse.as_mut().unwrap_or(&mut self.playlist)
    }

    pub fn browsing(&self) -> bool {
        self.browse.is_some()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.queue.current()
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.current_index()
            .and_then(|i| self.playlist.tracks.get(i))
    }

    /// Terminal window title: the loaded track as "Artist - Title", just the
    /// title when there is no artist tag, and the app name when nothing is
    /// loaded. Painted into the terminal by `run_tui` whenever it changes.
    pub fn window_title(&self) -> String {
        match self.current_track() {
            Some(t) => {
                let title = t.display_title();
                match t.artist.as_deref().map(str::trim) {
                    Some(a) if !a.is_empty() => format!("{a} - {title}"),
                    _ => title,
                }
            }
            None => "kkmp".into(),
        }
    }

    pub fn selected_track(&self) -> Option<usize> {
        self.track_state
            .selected()
            .and_then(|row| self.rows.get(row))
            .copied()
    }

    pub fn row_of(&self, track_index: usize) -> Option<usize> {
        self.rows.iter().position(|&i| i == track_index)
    }

    pub fn total_duration(&self) -> Duration {
        self.playlist.total_duration()
    }

    pub fn duration_of(&self, index: usize) -> Option<Duration> {
        self.playlist.tracks.get(index).and_then(|t| t.duration())
    }

    pub fn visible_count(&self) -> usize {
        self.rows.len()
    }

    /// Recompute which entries of the visible playlist are visible for the
    /// current filter.
    pub fn rebuild_rows(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        let tracks = &self.visible().tracks;
        self.rows = if needle.is_empty() {
            (0..tracks.len()).collect()
        } else {
            tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    t.display_title().to_lowercase().contains(&needle)
                        || t.display_artist().to_lowercase().contains(&needle)
                        || t.album
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&needle)
                        || t.path.to_string_lossy().to_lowercase().contains(&needle)
                })
                .map(|(i, _)| i)
                .collect()
        };
        let sel = self.track_state.selected().unwrap_or(0);
        if self.rows.is_empty() {
            self.track_state.select(None);
        } else {
            self.track_state.select(Some(sel.min(self.rows.len() - 1)));
        }
    }

    /// Jump the Now Playing selection (and, when the Tracks tab shows the
    /// live playlist, its selection too) to the track that is playing.
    pub fn sync_selection_to_now_playing(&mut self) {
        if let Some(cur) = self.current_index() {
            self.now_state.select(Some(cur));
            if self.browse.is_none() {
                if let Some(row) = self.row_of(cur) {
                    self.track_state.select(Some(row));
                }
            }
        }
    }

    // -------------------------------------------------------------------- editing

    /// Add tracks from a folder (recursive, de-duplicated, optionally probed).
    pub fn add_folder(&mut self, path: &Path) {
        let path = scanner::normalize_path(&path.to_string_lossy());
        if !path.exists() {
            self.error = Some(format!("no such folder: {}", path.display()));
            return;
        }
        let tracks = scanner::scan_dir(&path, self.max_depth);
        self.adopt_folder(&path, tracks);
    }

    /// The folder walk on its own: pure filesystem work, so run_tui can move
    /// it to a thread and keep painting the loading screen while it runs.
    pub fn walk_folder(&self, path: &Path) -> (std::path::PathBuf, Vec<Track>) {
        let path = scanner::normalize_path(&path.to_string_lossy());
        let tracks = scanner::scan_dir(&path, self.max_depth);
        (path, tracks)
    }

    /// Everything `add_folder` does after the walk: naming, de-duplication,
    /// queue bookkeeping, persistence and the incremental metadata pass.
    /// The tail of a startup scan: adopt the scanned tracks and - for
    /// `--new` - put the playlist on disk right away, so a `q` exit can never
    /// lose the scan. Without `--new` the scan stays memory-only (`dirty`)
    /// and `q` refuses to throw it away.
    pub fn adopt_startup(&mut self, path: &Path, tracks: Vec<Track>, new_playlist: Option<&str>) {
        self.adopt_folder(path, tracks);
        if let Some(name) = new_playlist {
            self.save_playlist(Some(name));
        } else if self.active.is_empty() {
            self.error = Some("use --new <name> (or :save <name>) to keep this playlist".into());
        }
    }

    pub fn adopt_folder(&mut self, path: &Path, tracks: Vec<Track>) {
        if tracks.is_empty() {
            self.error = Some(format!("no audio files under {}", path.display()));
            return;
        }
        if !self.browsing() && self.active.is_empty() {
            let name = suggest_playlist_name(path);
            self.active = name.clone();
            self.playlist.name = name;
        }
        let added = self.visible_mut().add_all(tracks);
        if !self.browsing() {
            for _ in 0..added {
                self.queue.note_added();
            }
        }
        self.persist_current();
        self.rebuild_rows();
        if self.probe {
            // Kick off the metadata pass on its worker pool; the event loop
            // collects results a slice at a time and reports progress.
            self.start_probe_pass();
            self.status = format!(
                "Added {added} track(s) from {} ({} total) - reading durations and tags...",
                path.display(),
                self.visible().len()
            );
        } else {
            self.status = format!(
                "Added {added} track(s) from {} ({} total) - press :probe to read durations, :save to keep",
                path.display(),
                self.visible().len()
            );
        }
    }

    pub fn add_file(&mut self, path: &Path) {
        let path = scanner::normalize_path(&path.to_string_lossy());
        if !path.is_file() {
            self.error = Some(format!("no such file: {}", path.display()));
            return;
        }
        if self.active.is_empty() {
            self.status
                .push_str(" | type :save <name> or :save-as <name> to name this playlist");
        }
        // An archive contributes its audio entries, one track each.
        let tracks: Vec<Track> = if archive::is_archive(&path) {
            match archive::list_audio_entries(&path) {
                Ok(entries) => entries
                    .into_iter()
                    .map(|e| Track {
                        path: path.clone(),
                        entry: Some(e.name),
                        ..Default::default()
                    })
                    .collect(),
                Err(e) => {
                    self.error = Some(format!("cannot read archive: {e}"));
                    return;
                }
            }
        } else {
            vec![Track::new(&path)]
        };
        if tracks.is_empty() {
            self.status = format!("No audio inside {}", path.display());
            return;
        }
        let mut added = 0;
        for t in tracks {
            if self.visible_mut().add(t) {
                added += 1;
            }
        }
        if added > 0 {
            if !self.browsing() {
                self.queue.note_added();
            }
            self.persist_current();
            self.rebuild_rows();
            self.status = format!("Added {added} track(s) from {}", path.display());
        } else {
            self.status = format!("Already in playlist: {}", path.display());
        }
    }

    pub fn add_track_to(&mut self, playlist: &str) {
        let Some(idx) = self.selected_track() else {
            self.error = Some("no track selected".into());
            return;
        };
        // The selection indexes whatever the Tracks tab shows: while browsing,
        // that is the browsed copy, not the live playlist.
        self.copy_track_to(idx, !self.browsing(), playlist);
    }

    /// Every saved playlist the context menu can offer as an "add to" target:
    /// all of them except the playlist the menu's track comes from. While a
    /// browsed copy is open, the *live* playlist stays a valid target (the
    /// common case: "copy this into what is playing"), so only the browsed
    /// source is filtered out - and vice versa.
    pub fn add_to_candidates(&self, live: bool) -> Vec<String> {
        let source = if live {
            Some(self.active.clone())
        } else {
            self.browse.as_ref().map(|b| b.name.clone())
        };
        self.playlist_names
            .iter()
            .filter(|n| source.as_deref() != Some(n.as_str()))
            .cloned()
            .collect()
    }

    /// `m`: open the context menu for the selected track of the current tab.
    pub fn open_menu_for_selection(&mut self) {
        let (track, live, hit) = match self.tab {
            Tab::Playlists => return,
            Tab::NowPlaying => match self.now_state.selected() {
                Some(i) => (i, true, Hit::NowRow(i)),
                None => {
                    self.error = Some("no track selected".into());
                    return;
                }
            },
            Tab::Tracks => match self.selected_track() {
                Some(i) => (i, !self.browsing(), Hit::TrackRow(i)),
                None => {
                    self.error = Some("no track selected".into());
                    return;
                }
            },
        };
        // Anchor just under the row the menu belongs to; the popup is clamped
        // to the screen while drawing. Without a known rect (no draw yet),
        // fall back to the upper-left third.
        let at = self
            .hits
            .entries()
            .iter()
            .rev()
            .find(|(_, h)| *h == hit)
            .map(|(r, _)| {
                (
                    r.x,
                    (r.y + r.height).min(self.screen.height.saturating_sub(1)),
                )
            })
            .unwrap_or((self.screen.width / 4, self.screen.height / 3));
        self.menu = Some(Menu {
            kind: MenuKind::Root,
            sel: 0,
            track,
            live,
            at,
        });
    }

    /// Right button press: open the menu on a track row, activate a menu
    /// entry, or close whatever is open.
    fn on_right_click(&mut self, x: u16, y: u16) -> bool {
        if self.menu.is_some() {
            match self.hits.at(x, y).map(|(_, h)| h) {
                Some(Hit::MenuEntry(i)) => self.menu_activate(i),
                _ => self.menu = None,
            }
            return true;
        }
        match self.hits.at(x, y).map(|(_, h)| h) {
            Some(Hit::TrackRow(p)) => {
                self.track_state.select(Some(p));
                self.menu = Some(Menu {
                    kind: MenuKind::Root,
                    sel: 0,
                    track: p,
                    live: !self.browsing(),
                    at: (x, y.saturating_add(1)),
                });
                true
            }
            Some(Hit::NowRow(p)) => {
                self.now_state.select(Some(p));
                self.menu = Some(Menu {
                    kind: MenuKind::Root,
                    sel: 0,
                    track: p,
                    live: true,
                    at: (x, y.saturating_add(1)),
                });
                true
            }
            Some(Hit::Header) => {
                self.menu = Some(Menu {
                    kind: MenuKind::Cols,
                    sel: 0,
                    track: 0,
                    live: false,
                    at: (x, y.saturating_add(1)),
                });
                true
            }
            _ => false,
        }
    }

    /// How many entries the current menu level shows.
    fn menu_len(&self) -> usize {
        match self.menu {
            Some(Menu {
                kind: MenuKind::Root,
                ..
            }) => 2,
            Some(Menu {
                kind: MenuKind::AddTo,
                live,
                ..
            }) => self.add_to_candidates(live).len().max(1),
            Some(Menu {
                kind: MenuKind::Cols,
                ..
            }) => Col::ALL.len(),
            None => 0,
        }
    }

    /// Execute the selected (or clicked) entry of the open menu.
    fn menu_activate(&mut self, sel: usize) {
        let Some(menu) = self.menu.clone() else {
            return;
        };
        match menu.kind {
            // Toggling keeps the menu open so several columns can be set
            // in one go; the check marks update in place.
            MenuKind::Cols => {
                if let Some(c) = Col::ALL.get(sel) {
                    self.cols.toggle(*c);
                }
            }
            MenuKind::Root => match sel {
                0 => {
                    self.menu = None;
                    self.remove_track(menu.track, menu.live);
                }
                _ => {
                    if self.add_to_candidates(menu.live).is_empty() {
                        self.status = "no other playlists yet - :new <name>".into();
                    } else {
                        let m = self.menu.as_mut().expect("menu open");
                        m.kind = MenuKind::AddTo;
                        m.sel = 0;
                    }
                }
            },
            MenuKind::AddTo => {
                let names = self.add_to_candidates(menu.live);
                if let Some(name) = names.get(sel).cloned() {
                    self.menu = None;
                    self.copy_track_to(menu.track, menu.live, &name);
                }
            }
        }
    }

    /// Copy a track (from the live or a browsed playlist) into another saved
    /// playlist, without touching the source.
    /// Copy a track (from the live or a browsed playlist) into another saved
    /// playlist, without touching the source. When the target is the playlist
    /// that is playing, the in-memory live copy grows with it (queue included),
    /// so the Now Playing section shows the new track right away.
    fn copy_track_to(&mut self, index: usize, live: bool, playlist: &str) {
        let track = if live {
            self.playlist.tracks.get(index).cloned()
        } else {
            self.browse
                .as_ref()
                .and_then(|b| b.tracks.get(index).cloned())
        };
        let Some(track) = track else { return };
        match self.store.load(playlist) {
            Ok(mut pl) => {
                if pl.add(track.clone()) {
                    match self.store.save(&pl) {
                        Ok(_) => {
                            self.status = format!("Added to {playlist} (now {} tracks)", pl.len());
                            if playlist == self.active && self.playlist.add(track) {
                                // The target is the live playlist: grow the
                                // in-memory copy and the queue to match, or
                                // Now Playing keeps showing the old list.
                                self.queue.note_added();
                                self.rebuild_rows();
                            }
                            self.refresh_playlists();
                        }
                        Err(e) => self.error = Some(e.to_string()),
                    }
                } else {
                    self.status = format!("{playlist} already contains that track");
                }
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    pub fn create_from_current(&mut self, name: &str) {
        let name = Store::sanitize(name);
        if name.is_empty() {
            self.error = Some("playlist name is empty".into());
            return;
        }
        if self.store.exists(&name) {
            self.error = Some(format!("{name} already exists"));
            return;
        }
        let mut pl = Playlist::new(&name);
        pl.tracks = self.visible().tracks.clone();
        let count = pl.len();
        match self.store.save(&pl) {
            Ok(path) => {
                // Saving the browsed copy under a new name must not steal the
                // working slot from whatever is playing.
                if !self.browsing() {
                    self.active = name.clone();
                    self.playlist = pl;
                }
                self.dirty = false;
                self.refresh_playlists();
                if let Some(i) = self.playlist_names.iter().position(|n| n == &name) {
                    self.playlists_state.select(Some(i));
                }
                self.status = format!("Saved {count} tracks to {}", path.display());
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Remove a track. `live` means the list being edited is the live
    /// playback context, so the queue has to follow along; editing a browsed
    /// copy only changes what is on screen.
    pub fn remove_track(&mut self, index: usize, live: bool) {
        let len = if live {
            self.playlist.len()
        } else {
            self.visible().len()
        };
        if index >= len {
            return;
        }
        let is_playing = live && self.current_index() == Some(index);
        let target = if live {
            &mut self.playlist
        } else {
            self.visible_mut()
        };
        let track = match target.remove(index) {
            Ok(t) => t,
            Err(e) => {
                self.error = Some(e.to_string());
                return;
            }
        };
        if live {
            self.queue.note_removed(index);
        }
        self.persist_current();
        self.rebuild_rows();
        if is_playing {
            // Editing away the track that is playing must not leave the audio
            // running: stop first, then start whatever the queue points at.
            self.start_current(|app| app.queue.current());
        }
        self.status = format!(
            "Removed {} ({} left)",
            track.display_title(),
            if live {
                self.playlist.len()
            } else {
                self.visible().len()
            }
        );
    }

    /// Move the selection up/down. `from_now` picks the selection source:
    /// the Now Playing tab's row into the live playlist, else the visible
    /// (possibly filtered) Tracks list. The queue follows whenever the edited
    /// list is the live playlist.
    pub fn move_selected(&mut self, delta: i32, from_now: bool) {
        let live = from_now || !self.browsing();
        let (idx, from_row, rows_len) = if from_now {
            match self.now_state.selected() {
                Some(i) if i < self.playlist.len() => (i, i, self.playlist.len()),
                _ => return,
            }
        } else {
            let Some(idx) = self.selected_track() else {
                return;
            };
            let from_row = match self.row_of(idx) {
                Some(r) => r,
                None => return,
            };
            (idx, from_row, self.rows.len())
        };
        let to_row = (from_row as i32 + delta).clamp(0, rows_len as i32 - 1) as usize;
        if to_row == from_row {
            return;
        }
        let to = if from_now { to_row } else { self.rows[to_row] };
        let target = if live {
            &mut self.playlist
        } else {
            self.visible_mut()
        };
        if let Err(e) = target.swap(idx, to) {
            self.error = Some(e.to_string());
            return;
        }
        if from_now {
            self.now_state.select(Some(to_row));
        } else {
            self.rebuild_rows();
            self.track_state.select(Some(to_row));
        }
        if live {
            self.queue.note_swapped(idx, to);
        }
        self.persist_current();
        self.status = if delta < 0 {
            "Moved up".to_string()
        } else {
            "Moved down".to_string()
        };
    }

    pub fn sort_current(&mut self) {
        let live = !self.browsing();
        let playing = if live { self.current_index() } else { None };
        self.visible_mut().sort_tracks();
        self.persist_current();
        if live {
            // The indices moved, so rebuild the order and jump back to the
            // track that was playing.
            self.queue.set_len(self.playlist.len());
            if let Some(p) = playing {
                self.queue.jump_to(p);
            }
        }
        self.rebuild_rows();
        self.sync_selection_to_now_playing();
        self.status = "Sorted by artist, then title".into();
    }

    pub fn clear_current(&mut self) {
        if self.browsing() {
            // The browsed list is a copy: clearing it must not touch what is
            // playing.
            self.browse = None;
            self.rebuild_rows();
            self.status = "Closed the browsed playlist".into();
            return;
        }
        self.audio.stop();
        self.cancel_probe();
        self.playlist.clear();
        self.queue.note_cleared();
        self.persist_current();
        self.rebuild_rows();
        self.status = "Cleared all tracks".into();
    }

    // -------------------------------------------------------------------- playback

    /// (Re)start whatever `queue` currently points at. `None` stops the audio.
    fn start_current<F: FnOnce(&mut App) -> Option<usize>>(&mut self, pick: F) {
        self.start_current_with(pick, false);
    }

    /// Same, but `paused` loads the track *without* starting audio - the flag
    /// travels inside the play command, so no sound leaks before the first
    /// resume (restoring a paused session used to blip the track opening).
    fn start_current_with<F: FnOnce(&mut App) -> Option<usize>>(&mut self, pick: F, paused: bool) {
        let idx = match pick(self) {
            Some(i) => i,
            None => {
                self.audio.stop();
                return;
            }
        };
        let (path, entry) = match self.playlist.tracks.get(idx) {
            Some(t) => (t.path.clone(), t.entry.clone()),
            None => {
                self.audio.stop();
                return;
            }
        };
        if !path.is_file() {
            self.error = Some(format!("file is gone: {}", path.display()));
            self.audio.stop();
            return;
        }
        // Playlists saved before the size field existed learn it here, in
        // memory only: nothing about the playlist content changed.
        if entry.is_none() && self.playlist.tracks[idx].file_size.is_none() {
            if let Ok(m) = std::fs::metadata(&path) {
                self.playlist.tracks[idx].file_size = Some(m.len());
            }
        }
        // Sample rate has no on-disk shortcut: it is a symphonia probe. Done
        // once per track, at the moment playback opens the file anyway.
        if self.playlist.tracks[idx].sample_rate.is_none() {
            if let Some(info) = scanner::probe_track(&self.playlist.tracks[idx]) {
                self.playlist.tracks[idx].sample_rate = info.sample_rate;
            }
        }
        self.audio.set_playing_index(idx);
        // Cover art is cheap to grab (bounded scan) and only refreshed per
        // track change, so do it inline rather than on a worker.
        self.cover = crate::cover::extract(&path, entry.as_deref());
        self.cover_bg = None;
        // play() resets the simulated clock, so the duration has to be set after.
        // A cue-sheet pseudo-track owns a slice of the image: starting there
        // and stopping at the sheet's end, not at the image's end.
        let span = self.playlist.tracks[idx]
            .start_offset_ms
            .map(|off| crate::audio::ImageSpan {
                start_ms: off,
                end_ms: self.playlist.tracks[idx].duration_ms.map(|d| off + d),
            });
        if paused {
            self.audio.play_paused(path, entry, span);
        } else {
            self.audio.play(path, entry, span);
        }
        self.audio.set_sim_duration(self.duration_of(idx));
        self.sync_selection_to_now_playing();
    }

    /// Mouse input: clicks select rows, open playlists and switch tabs; the
    /// transport glyph toggles play; the gauge seeks on click *and* on drag;
    /// the wheel scrolls the active list. A second click on the same row
    /// within the double-click window activates it (play / open).
    /// Returns true when the screen changed, so the loop repaints at once.
    pub fn on_mouse(&mut self, m: crossterm::event::MouseEvent) -> bool {
        use crossterm::event::{MouseButton, MouseEventKind};
        // Hover first, for every event kind: the pointer moved or the layout
        // may now mean something different under it.
        self.mouse_pos = Some((m.column, m.row));
        let hover = self.hits.at(m.column, m.row).map(|(_, h)| h);
        let hover_changed = hover != self.hover;
        self.hover = hover;
        match m.kind {
            MouseEventKind::Moved => return hover_changed,
            MouseEventKind::Down(MouseButton::Left) => self.mouse_held = true,
            MouseEventKind::Up(_) => self.mouse_held = false,
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.mouse_held {
                    if let Some((rect, Hit::Seek)) = self.hits.at(m.column, m.row) {
                        self.seek_from_gauge(rect, m.column);
                        return true;
                    }
                }
                return false;
            }
            MouseEventKind::Drag(_) => return false,
            MouseEventKind::ScrollUp => {
                self.scroll_list(-3);
                return true;
            }
            MouseEventKind::ScrollDown => {
                self.scroll_list(3);
                return true;
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => return false,
            MouseEventKind::Down(MouseButton::Right) => {
                return self.on_right_click(m.column, m.row) || hover_changed;
            }
            MouseEventKind::Down(_) => {}
        }
        if !matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            return hover_changed;
        }
        // With the context menu open, clicks are either entries (activate)
        // or "somewhere else" (close, and carry on as a normal click when
        // there is something to click). The popup body itself swallows the
        // click so it never reaches the rows underneath.
        if self.menu.is_some() {
            match self.hits.at(m.column, m.row).map(|(_, h)| h) {
                Some(Hit::MenuEntry(i)) => {
                    self.menu_activate(i);
                    return true;
                }
                Some(Hit::MenuBody) => return true,
                _ => self.menu = None,
            }
        }
        let Some((rect, hit)) = self.hits.at(m.column, m.row) else {
            return hover_changed;
        };
        let double = self
            .last_click
            .as_ref()
            .is_some_and(|(h, t)| *h == hit && t.elapsed() < self.double_click_window);
        self.last_click = Some((hit, std::time::Instant::now()));
        let acted = match hit {
            Hit::Tab(t) => {
                self.tab = t;
                self.focus = Focus::List;
                true
            }
            // Left-clicking the header does nothing; the column menu is
            // right-click only.
            Hit::Header => false,
            Hit::Transport => {
                self.toggle_play();
                true
            }
            Hit::Seek => {
                self.seek_from_gauge(rect, m.column);
                true
            }
            Hit::Shuffle => {
                self.toggle_shuffle();
                true
            }
            Hit::Repeat => {
                self.cycle_repeat();
                true
            }
            Hit::PlaylistRow(i) => {
                self.playlists_state.select(Some(i));
                if double {
                    self.open_selected_playlist();
                }
                true
            }
            Hit::TrackRow(p) => {
                self.track_state.select(Some(p));
                if double {
                    self.play_selected();
                }
                true
            }
            Hit::NowRow(p) => {
                self.now_state.select(Some(p));
                if double {
                    self.play_selected();
                }
                true
            }
            // Handled by the menu interplay above; unreachable here.
            Hit::MenuEntry(_) | Hit::MenuBody => false,
        };
        acted || hover_changed
    }

    /// A click (or drag) at `column` inside the gauge `rect` seeks to that
    /// fraction of the current track.
    fn seek_from_gauge(&mut self, rect: Rect, column: u16) {
        let width = rect.width.max(1) as f64;
        let frac = f64::from(column.saturating_sub(rect.x)) / width;
        self.seek_to_fraction(frac);
    }

    /// Play the selection of the list on screen: the Now Playing tab works on
    /// the live playlist, the Tracks tab on whatever it shows - and playing
    /// from a browsed playlist adopts it as the live context.
    pub fn play_selected(&mut self) {
        let from_now = self.tab == Tab::NowPlaying;
        let sel = if from_now {
            self.now_state.selected()
        } else {
            self.selected_track()
        };
        let sel = match sel {
            Some(i) => Some(i),
            None if from_now || !self.browsing() => None,
            None => {
                self.error = Some("no track selected".into());
                return;
            }
        };
        if !from_now && self.browse.is_some() {
            self.adopt_browse();
        }
        let idx = match sel.or_else(|| self.current_index()) {
            Some(i) => i,
            None => {
                if self.visible().is_empty() {
                    self.error = Some("no tracks to play".into());
                }
                return;
            }
        };
        self.queue.jump_to(idx);
        self.start_current(|app| app.queue.current());
    }

    pub fn toggle_play(&mut self) {
        if self.visible().is_empty() {
            self.error = Some("no tracks to play".into());
            return;
        }
        if self.audio.playing_index().is_some() {
            self.audio.toggle_pause();
            self.status = if self.audio.is_paused() {
                "Paused".into()
            } else {
                "Playing".into()
            };
        } else {
            self.play_selected();
        }
    }

    pub fn pause(&mut self) {
        self.audio.pause();
    }

    pub fn resume(&mut self) {
        self.audio.resume();
    }

    pub fn stop(&mut self) {
        self.audio.stop();
        self.status = "Stopped".into();
    }

    /// q / Esc: quit, but never silently throw away unsaved playlist edits.
    fn request_quit(&mut self) {
        // Same guard as :quit - losing an hour of editing by tapping one
        // key is the worst possible surprise.
        if self.dirty {
            self.error =
                Some("unsaved playlist changes - press :save first, or :quit --force".into());
        } else {
            self.quit = true;
        }
    }

    // ------------------------------------------------------------- session

    /// Snapshot of everything needed to resume this playback later.
    pub fn session(&self) -> Session {
        Session {
            playlist: if self.playlist.is_empty() {
                None
            } else {
                Some(self.active.clone())
            },
            track_index: self.current_index(),
            position_ms: self.audio.position().as_millis() as u64,
            was_playing: self.audio.playing_index().is_some() && !self.audio.is_paused(),
            volume: self.volume,
            muted: self.muted_from.is_some(),
            shuffle: self.queue.shuffle_enabled(),
            shuffle_seed: self.queue.seed(),
            repeat: self.repeat,
            cols: self.cols,
        }
    }

    /// Pick up a saved session: reopen the playlist, put the queue back on the
    /// same track and position, and restore the mixer and play modes. Anything
    /// that no longer exists (deleted playlist, removed track) degrades
    /// gracefully - at worst the app simply starts empty.
    pub fn restore_session(&mut self, s: &Session) {
        // Column choice applies whether or not a playlist comes back with
        // the session.
        self.cols = s.cols;
        let Some(name) = s.playlist.clone() else {
            return;
        };
        if !self.store.exists(&name) {
            return;
        }
        // Mixer and modes first: open_playlist() below must not clobber them.
        self.set_volume(s.volume);
        if s.muted && self.muted_from.is_none() {
            self.toggle_mute();
        }
        self.set_repeat(s.repeat);
        // Same seed, same shuffle order as the last run.
        self.queue.reseed(s.shuffle_seed);
        self.set_shuffle(s.shuffle);

        self.open_playlist(&name);
        let idx = match s.track_index {
            Some(i) if i < self.playlist.len() => Some(i),
            _ => None,
        };
        if let Some(i) = idx {
            if self.queue.jump_to(i).is_some() {
                // A session that was paused loads paused: the paused flag is
                // part of the play command, so the sink never opens a sound
                // window before the user presses play.
                self.start_current_with(|app| app.queue.current(), !s.was_playing);
                if s.position_ms > 0 {
                    self.audio.seek(Duration::from_millis(s.position_ms));
                }
                if !s.was_playing {
                    self.status = format!("Resumed {name} - space to play");
                } else {
                    self.status = format!("Resumed {name}");
                }
                return;
            }
        }
        self.status = format!("Resumed {name} (previous track is gone)");
    }

    /// User pressed "next": always advances, wrapping at the end.
    pub fn next_track(&mut self) {
        if self.playlist.is_empty() {
            return;
        }
        self.queue.advance_manual();
        self.start_current(|app| app.queue.current());
    }

    /// User pressed "previous": restart the current track if it has been
    /// playing for a while, otherwise go to the previous one.
    pub fn previous_track(&mut self) {
        if self.playlist.is_empty() {
            return;
        }
        if self.audio.playing_index().is_some() && self.audio.position().as_millis() as u64 > 3_000
        {
            self.audio.seek(Duration::ZERO);
            self.status = "Restarted track".into();
            return;
        }
        self.queue.retreat_manual();
        if self.audio.playing_index().is_some() {
            self.start_current(|app| app.queue.current());
        } else {
            // Nothing playing: just move the highlight so the user can hit play.
            self.sync_selection_to_now_playing();
            self.status = "Previous track (press Enter to play)".into();
        }
    }

    /// Queue-only variant of `on_track_finished`, so tests can exercise the
    /// advance rules without touching the audio thread.
    pub fn advance_for_test(&mut self) -> Step {
        if self.repeat == RepeatMode::One {
            // "One" means replay the same track, which the advance rules skip.
            return Step::Track(self.queue.current().unwrap_or(usize::MAX));
        }
        self.queue.advance(self.repeat)
    }

    pub fn simulated_transport(&self) -> bool {
        self.audio.simulated
    }

    /// React to a track that ended by itself (worker event).
    pub fn on_track_finished(&mut self) {
        if self.playlist.is_empty() {
            self.audio.stop();
            return;
        }
        if self.repeat == RepeatMode::One {
            self.start_current(|app| app.queue.current());
            return;
        }
        match self.queue.advance(self.repeat) {
            Step::Track(_) => {
                self.start_current(|app| app.queue.current());
            }
            Step::End => {
                self.audio.stop();
                self.status = "End of playlist".into();
            }
        }
    }

    pub fn seek_by(&mut self, delta_secs: i64) {
        if self.audio.playing_index().is_none() {
            self.error = Some("nothing is playing".into());
            return;
        }
        let cur = self.audio.position().as_secs_f64();
        let target = (cur + delta_secs as f64).max(0.0);
        let target = match self.current_duration() {
            Some(d) => target.min(d.as_secs_f64()),
            None => target,
        };
        self.seek_to(Duration::from_secs_f64(target));
    }

    /// The one place a seek happens: move the sink, tell the user, and bump
    /// the counter MPRIS watchers turn into a `Seeked` signal.
    fn seek_to(&mut self, t: Duration) {
        self.audio.seek(t);
        self.mpris_seeks += 1;
        self.status = format!("Seek {}", fmt_time(t));
    }

    /// Commands arriving from the desktop over MPRIS.
    pub fn on_mpris(&mut self, r: crate::mpris::Remote) {
        use crate::mpris::Remote;
        match r {
            Remote::Play => {
                if self.audio.is_paused() {
                    self.resume();
                } else if self.audio.playing_index().is_none() {
                    self.play_selected();
                }
            }
            Remote::Pause => self.pause(),
            Remote::PlayPause => self.toggle_play(),
            Remote::Stop => self.stop(),
            Remote::Next => self.next_track(),
            Remote::Prev => self.previous_track(),
            Remote::Seek(us) => self.seek_by(us.div_euclid(1_000_000)),
            Remote::SetPosition(us) => {
                if self.audio.playing_index().is_none() {
                    self.error = Some("nothing is playing".into());
                } else if us >= 0 {
                    self.seek_to(Duration::from_micros(us as u64));
                }
            }
            Remote::Volume(v) => self.set_volume(v as f32),
            Remote::Quit => self.request_quit(),
        }
    }

    /// The snapshot MPRIS publishes: everything a desktop is allowed to know.
    pub fn mpris_status(&self) -> crate::mpris::Status {
        let (title, artist, album, path, length_us) = match self.current_track() {
            Some(t) => (
                t.title.clone().unwrap_or_else(|| {
                    t.path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                }),
                t.artist.clone().unwrap_or_default(),
                t.album.clone().unwrap_or_default(),
                t.path.clone(),
                t.duration_ms.unwrap_or(0) * 1000,
            ),
            None => Default::default(),
        };
        crate::mpris::Status {
            has_track: self.audio.playing_index().is_some() || self.audio.is_paused(),
            paused: self.audio.is_paused(),
            title,
            artist,
            album,
            path,
            length_us,
            pos_us: self.audio.position().as_micros() as u64,
            volume: self.volume as f64,
            can_next: self.playlist.tracks.len() > 1,
            can_prev: self.playlist.tracks.len() > 1,
            loop_status: match self.repeat {
                RepeatMode::Off => "None".into(),
                RepeatMode::One => "Track".into(),
                RepeatMode::All => "Playlist".into(),
            },
            shuffle: self.queue.shuffle_enabled(),
            seeks: self.mpris_seeks,
        }
    }

    pub fn seek_to_fraction(&mut self, frac: f64) {
        if self.audio.playing_index().is_none() {
            return;
        }
        match self.current_duration() {
            Some(d) => {
                let t = (d.as_secs_f64() * frac.clamp(0.0, 1.0)) as u64;
                self.seek_to(Duration::from_secs(t));
            }
            None => {
                self.error = Some("duration unknown for this track".into());
            }
        }
    }

    pub fn jump_to_seconds(&mut self, secs: u64) {
        if self.audio.playing_index().is_none() {
            self.error = Some("nothing is playing".into());
            return;
        }
        let target = match self.current_duration() {
            Some(d) => secs.min(d.as_secs()),
            None => secs,
        };
        self.seek_to(Duration::from_secs(target));
    }

    pub fn current_duration(&self) -> Option<Duration> {
        self.current_index().and_then(|i| self.duration_of(i))
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        self.audio.set_volume(self.volume);
        if self.volume > 0.0 {
            self.muted_from = None;
        }
    }

    pub fn toggle_mute(&mut self) {
        if self.volume > 0.0 {
            self.muted_from = Some(self.volume);
            self.set_volume(0.0);
            self.status = "Muted".into();
        } else {
            let back = self.muted_from.take().unwrap_or(1.0);
            self.set_volume(back);
            self.status = format!("Unmuted ({:.0}%)", self.volume * 100.0);
        }
    }

    pub fn toggle_shuffle(&mut self) {
        let on = !self.queue.shuffle_enabled();
        if on {
            // A fresh permutation each time shuffle is switched on.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64 + d.as_secs() * 1000)
                .unwrap_or(0x5eed);
            self.queue.reseed(self.seed ^ now);
        }
        self.queue.set_shuffle(on);
        self.status = if on {
            "Shuffle on".into()
        } else {
            "Shuffle off".into()
        };
    }

    pub fn cycle_repeat(&mut self) {
        self.repeat = self.repeat.next();
        self.status = format!("Repeat: {}", self.repeat.label());
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.queue.set_shuffle(on);
    }

    pub fn set_repeat(&mut self, r: RepeatMode) {
        self.repeat = r;
    }

    // ------------------------------------------------------------- housekeeping

    /// Pull worker events (track finished / decode failed) into state changes.
    pub fn tick(&mut self) {
        self.pump_probe();
        // Desktop commands first, then the snapshot out: one tick, one round.
        if let Some(r) = self.mpris.as_ref().and_then(|m| m.rx.try_recv().ok()) {
            self.on_mpris(r);
        }
        if let Some(m) = self.mpris.as_ref() {
            m.publish(&self.mpris_status());
        }
        let underruns = crate::audio::alsa_underruns();
        if underruns != self.alsa_underruns_seen {
            self.alsa_underruns_seen = underruns;
            if underruns > 0 {
                self.status = format!("alsa recovered {underruns} underrun(s), playback continues");
            }
        }
        if self.error != self.shown_error {
            self.shown_error = self.error.clone();
            self.error_at = std::time::Instant::now();
        }
        if self.error.is_some() && self.error_at.elapsed() > Duration::from_secs(8) {
            self.error = None;
        }
        for ev in self.audio.poll_events() {
            match ev {
                Event::Finished { path } => {
                    let Some(cur) = self.current_index() else {
                        continue;
                    };
                    match self.playlist.tracks.get(cur) {
                        Some(t) if t.path == path => self.on_track_finished(),
                        _ => {}
                    }
                }
                Event::DecodeFailed { path } => {
                    // The worker no longer touches the playing index; clear it
                    // here, but only when the track that failed to decode is
                    // still the one the queue points at.
                    let is_current = self
                        .current_index()
                        .and_then(|i| self.playlist.tracks.get(i))
                        .is_some_and(|t| t.path == path);
                    if is_current {
                        self.audio.clear_playing_index();
                    }
                    let name = path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    self.error = Some(format!("cannot play {name} (unsupported or corrupt)"));
                    self.status = "Stopped after a decode error".into();
                }
            }
        }
        // A short marker, so the status never crowds out the key hints.
        if self.dirty {
            self.status = format!("{}  *unsaved", trim_status(&self.status));
        }
    }
}

/// The blocking event loop: terminal setup, redraw scheduling, key dispatch,
/// and teardown (including stopping audio).
pub fn run_tui(app: &mut App) -> crate::error::Result<()> {
    use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event as CEvent};
    use crossterm::execute;
    use crossterm::terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen, SetTitle,
    };
    use ratatui::backend::CrosstermBackend;
    use ratatui::Terminal;

    enable_raw_mode().map_err(crate::error::Error::Io)?;
    let mut out = std::io::stdout();
    execute!(out, EnterAlternateScreen).map_err(crate::error::Error::Io)?;
    // Mouse capture: clicks, drags and the wheel. Terminals that do not
    // understand the mode simply ignore the sequences.
    execute!(out, EnableMouseCapture).map_err(crate::error::Error::Io)?;
    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = Terminal::new(backend).map_err(crate::error::Error::Io)?;

    // Startup work main.rs could not run before the terminal existed: the
    // folder scan happens on a thread behind a loading screen, and the
    // play/pause decision happens once the playlist is really there.
    if let Some(st) = app.startup.take() {
        if let Some(src) = &st.scan {
            app.loading = Some(format!("Scanning {}", src.display()));
            terminal.draw(|f| crate::ui::draw(f, app))?;
            let depth = app.max_depth;
            let src = src.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let path = scanner::normalize_path(&src.to_string_lossy());
                let tracks = scanner::scan_dir(&path, depth);
                let _ = tx.send((path, tracks));
            });
            let mut scanned: Option<(std::path::PathBuf, Vec<Track>)> = None;
            loop {
                match rx.recv_timeout(Duration::from_millis(80)) {
                    Ok((path, tracks)) => {
                        app.loading = None;
                        scanned = Some((path, tracks));
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        terminal.draw(|f| crate::ui::draw(f, app))?;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        app.loading = None;
                        break;
                    }
                }
            }
            if let Some((path, tracks)) = scanned {
                app.adopt_startup(&path, tracks, st.new_playlist.as_deref());
            }
        }
        if st.resumed && !st.paused {
            // restore_session already picked the track, position and state.
        } else if !st.paused && !app.playlist.is_empty() {
            app.play_selected();
        } else if st.paused {
            app.pause();
        }
    }

    // Media keys and desktop widgets speak MPRIS; without a session bus the
    // app simply runs without them.
    match crate::mpris::start() {
        Ok(m) => app.mpris = Some(m),
        Err(e) => app.status = format!("mpris off ({e})"),
    }

    let frame_target = Duration::from_millis(120);
    // Window title follows the playing track; only repaint when it changes so
    // terminals are not spammed with escape sequences every frame.
    let mut last_title = String::new();
    // The session is saved every few seconds while anything changes, and once
    // more on the way out, so even an abrupt terminal close loses at most a
    // few seconds of position.
    let session_path = session::path_for(app.store.dir());
    let mut last_saved: Option<Session> = None;
    let mut last_save = std::time::Instant::now();
    let result = (|| -> std::result::Result<(), crate::error::Error> {
        let mut last_draw = std::time::Instant::now();
        let mut need_draw = true;
        while !app.quit {
            if need_draw || last_draw.elapsed() >= frame_target {
                terminal.draw(|f| crate::ui::draw(f, app))?;
                last_draw = std::time::Instant::now();
                need_draw = false;
            }
            // Wait for input, but never longer than one animation frame so the
            // progress bar keeps moving.
            if event::poll(frame_target)? {
                match event::read()? {
                    CEvent::Key(k) => {
                        app.on_key(k);
                        need_draw = true;
                    }
                    CEvent::Resize(_, _) => need_draw = true,
                    CEvent::Mouse(m) => need_draw = app.on_mouse(m) || need_draw,
                    _ => {}
                }
            }
            let title = app.window_title();
            if title != last_title {
                execute!(out, SetTitle(title.clone())).ok();
                last_title = title;
            }
            app.tick();
            if last_save.elapsed() >= Duration::from_secs(5) {
                let s = app.session();
                if Some(&s) != last_saved.as_ref() {
                    session::save(&session_path, &s);
                    last_saved = Some(s);
                }
                last_save = std::time::Instant::now();
            }
        }
        Ok(())
    })();

    // Final save, unconditionally: the quit key may have changed things in
    // the last few seconds since the periodic one.
    session::save(&session_path, &app.session());

    disable_raw_mode().ok();
    execute!(std::io::stdout(), DisableMouseCapture).ok();
    execute!(std::io::stdout(), LeaveAlternateScreen).ok();
    // Leave the terminal back at its plain name instead of a stale song title.
    execute!(std::io::stdout(), SetTitle("kkmp".to_string())).ok();
    app.audio.stop();
    result
}

#[derive(Debug)]
/// One worker's result: the index it probed and what it read (or nothing).
enum ProbeMsg {
    Hit(usize, scanner::ProbeInfo),
    Miss,
}

/// The worker pool behind an in-flight metadata pass: shared indices to
/// claim, a stop flag for cancellation, and the results channel.
struct ProbePass {
    stop: Arc<AtomicBool>,
    rx: mpsc::Receiver<ProbeMsg>,
}

/// Fill the gaps a probe found; true when something changed.
fn apply_probe_info(t: &mut Track, info: &scanner::ProbeInfo) -> bool {
    let mut touched = false;
    if let Some(off) = t.start_offset_ms {
        // Only the last pseudo-track lacks a length: the image's probed
        // duration is the album's, and this track's is what remains after
        // its start offset. Deltas from the sheet stay authoritative.
        if t.duration_ms.is_none() {
            if let Some(dur) = info.duration {
                t.set_duration(Some(dur.saturating_sub(Duration::from_millis(off))));
                touched = true;
            }
        }
    } else if t.duration_ms.is_none() && info.duration.is_some() {
        t.set_duration(info.duration);
        touched = true;
    }
    if t.title.is_none() {
        t.title = info.title.clone();
        touched = true;
    }
    if t.artist.is_none() {
        t.artist = info.artist.clone();
        touched = true;
    }
    if t.album.is_none() {
        t.album = info.album.clone();
        touched = true;
    }
    if t.year.is_none() {
        t.year = info.year.clone();
        touched = true;
    }
    touched
}

/// Startup work handed from main.rs to run_tui, so the folder scan can run
/// behind a loading screen and the play decision waits for the real playlist.
pub struct Startup {
    /// Folder to scan before the first frame of real UI.
    pub scan: Option<std::path::PathBuf>,
    /// `--new <name>`: keep the scan under this playlist name.
    pub new_playlist: Option<String>,
    /// True when the session restore already picked a track to play.
    pub resumed: bool,
    /// True for `--start-paused`.
    pub paused: bool,
}

pub struct ProbeQueue {
    pub cursor: usize,
    pub total: usize,
    pub updated: usize,
    pub start: std::time::Instant,
    /// The pass belongs to a browsed copy rather than the live playlist.
    pub to_browse: bool,
}

fn trim_status(s: &str) -> &str {
    s.trim_end_matches("  *unsaved")
}

/// mm:ss (or h:mm:ss for long tracks).
pub fn fmt_time(d: Duration) -> String {
    let total = d.as_secs();
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn fmt_time_opt(d: Option<Duration>) -> String {
    d.map(fmt_time).unwrap_or_else(|| "--:--".into())
}

pub fn fmt_duration_long(d: Duration) -> String {
    let total = d.as_secs();
    let h = total / 3600;
    let m = (total % 3600) / 60;
    match (h, m) {
        (0, 0) => format!("{}s", total % 60),
        (0, _) => format!("{m}m {}s", total % 60),
        _ => format!("{h}h {m:02}m"),
    }
}

// ------------------------------------------------------------------ key handling

impl App {
    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => self.quit = true,
                KeyCode::Char('p') | KeyCode::Char('n') => self.resume(),
                KeyCode::Char('l') => {}
                _ => {}
            }
            return;
        }
        match self.mode {
            Mode::Command => self.on_command_key(key),
            Mode::Normal => self.on_normal_key(key),
        }
    }

    /// Keys while the track context menu is open.
    fn on_menu_key(&mut self, key: KeyEvent) {
        let len = self.menu_len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(m) = &mut self.menu {
                    m.sel = m.sel.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(m) = &mut self.menu {
                    m.sel = (m.sel + 1).min(len.saturating_sub(1));
                }
            }
            KeyCode::Enter => {
                let sel = self.menu.as_ref().map(|m| m.sel).unwrap_or(0);
                self.menu_activate(sel);
            }
            KeyCode::Esc => {
                // In the submenu, Esc goes one level up; at the root it
                // closes the menu.
                let back = matches!(self.menu.as_ref().map(|m| m.kind), Some(MenuKind::AddTo));
                if back {
                    if let Some(m) = &mut self.menu {
                        m.kind = MenuKind::Root;
                        m.sel = 0;
                    }
                } else {
                    self.menu = None;
                }
            }
            _ => {}
        }
    }

    fn on_normal_key(&mut self, key: KeyEvent) {
        // The context menu is modal: it owns every key while open.
        if self.menu.is_some() {
            self.on_menu_key(key);
            return;
        }

        // A pending "delete this playlist?" prompt swallows the next key.
        if self.confirm_remove.is_some() {
            let idx = self.confirm_remove.take().unwrap();
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    if let Some(name) = self.playlist_names.get(idx).cloned() {
                        self.delete_playlist(&name);
                    }
                }
                KeyCode::Esc => self.status = "Delete cancelled".into(),
                _ => self.status = "Delete cancelled".into(),
            }
            return;
        }

        // The seek bar owns the horizontal keys while it is focused.
        if self.focus == Focus::SeekBar {
            match key.code {
                KeyCode::Esc | KeyCode::Char('t') => self.focus = Focus::List,
                KeyCode::Left | KeyCode::Char('a') | KeyCode::Char('h') => {
                    self.seek_to_fraction(self.fraction() - 0.02)
                }
                KeyCode::Right | KeyCode::Char('d') | KeyCode::Char('l') => {
                    self.seek_to_fraction(self.fraction() + 0.02)
                }
                KeyCode::Up => self.seek_to_fraction((self.fraction() - 0.2).max(0.0)),
                KeyCode::Down => self.seek_to_fraction((self.fraction() + 0.2).min(1.0)),
                KeyCode::Home => self.seek_to_fraction(0.0),
                KeyCode::End => self.seek_to_fraction(1.0),
                KeyCode::Char(' ') => self.toggle_play(),
                // Transport stays global even while the seek bar owns the
                // horizontal keys.
                KeyCode::Char('n') | KeyCode::Char(']') => self.next_track(),
                KeyCode::Char('p') | KeyCode::Char('[') => self.previous_track(),
                KeyCode::Char('s') => self.stop(),
                _ => {}
            }
            return;
        }

        // Global keys.
        match key.code {
            KeyCode::Char(':') => {
                self.mode = Mode::Command;
                self.input.clear();
                return;
            }
            KeyCode::Char('/') => {
                self.mode = Mode::Command;
                self.input = "/".into();
                return;
            }
            KeyCode::Char('?') => {
                self.help = !self.help;
                return;
            }
            KeyCode::Esc => {
                // Esc closes what is open first - help, a browsed playlist, a
                // filter - and only quits when there is nothing left to close,
                // under the same guard as q.
                if self.help {
                    self.help = false;
                    return;
                }
                self.error = None;
                if self.browse.is_some() {
                    // Leave the browsed copy; Tracks goes back to the live list.
                    self.browse = None;
                    self.cancel_probe();
                    self.rebuild_rows();
                    self.status = "Back to the playing playlist".into();
                    return;
                }
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild_rows();
                    self.status = "Filter cleared".into();
                    return;
                }
                self.request_quit();
                return;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.cycle_tab(if key.code == KeyCode::BackTab { -1 } else { 1 });
                return;
            }
            KeyCode::Char('1') | KeyCode::Char('2') | KeyCode::Char('3') => {
                self.tab = match key.code {
                    KeyCode::Char('1') => Tab::Playlists,
                    KeyCode::Char('2') => Tab::Tracks,
                    _ => Tab::NowPlaying,
                };
                self.focus = Focus::List;
                return;
            }
            _ => {}
        }

        // Transport and mixer keys, available everywhere.
        match key.code {
            KeyCode::Char(' ') | KeyCode::Char('c') => {
                self.toggle_play();
                return;
            }
            KeyCode::Char('n') | KeyCode::Char(']') => {
                self.next_track();
                return;
            }
            KeyCode::Char('p') | KeyCode::Char('[') => {
                self.previous_track();
                return;
            }
            KeyCode::Char('s') => {
                self.stop();
                return;
            }
            KeyCode::Char('q') => {
                self.request_quit();
                return;
            }
            KeyCode::Char('S') => {
                self.toggle_shuffle();
                return;
            }
            KeyCode::Char('r') => {
                self.cycle_repeat();
                return;
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                let v = (self.volume * 100.0).round() as i32 + 5;
                self.set_volume(v as f32 / 100.0);
                self.status = format!("Volume {:.0}%", self.volume * 100.0);
                return;
            }
            KeyCode::Char('-') | KeyCode::Char('_') => {
                let v = (self.volume * 100.0).round() as i32 - 5;
                self.set_volume(v as f32 / 100.0);
                self.status = format!("Volume {:.0}%", self.volume * 100.0);
                return;
            }
            KeyCode::Char('m') => {
                self.open_menu_for_selection();
                return;
            }
            KeyCode::Char('M') => {
                self.toggle_mute();
                return;
            }
            KeyCode::Char('v') => {
                self.show_cover = !self.show_cover;
                self.cover_bg = None;
                self.status = if self.show_cover {
                    "Cover backdrop shown"
                } else {
                    "Cover backdrop hidden"
                }
                .into();
                return;
            }
            KeyCode::Char('t') => {
                if self.audio.playing_index().is_some() {
                    self.focus = Focus::SeekBar;
                    self.status = "Seek bar focused: arrows to move, Esc to leave".into();
                } else {
                    self.error = Some("nothing is playing".into());
                }
                return;
            }
            _ => {}
        }

        // Tab-specific keys.
        match self.tab {
            Tab::Playlists => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_list(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_list(1),
                KeyCode::Home => self.scroll_list(-10_000),
                KeyCode::End => self.scroll_list(10_000),
                KeyCode::Enter | KeyCode::Char('o') | KeyCode::Char('l') => {
                    self.open_selected_playlist()
                }
                KeyCode::Char('x') | KeyCode::Char('D') => {
                    match self.selected_playlist().map(|s| s.to_string()) {
                        Some(name) => {
                            let idx = self
                                .playlist_names
                                .iter()
                                .position(|n| *n == name)
                                .unwrap_or(usize::MAX);
                            self.confirm_remove = Some(idx);
                            self.status = format!("Delete playlist {name}? press y to confirm");
                        }
                        None => self.error = Some("no playlist selected".into()),
                    }
                }
                KeyCode::Char('N') => {
                    self.mode = Mode::Command;
                    self.input = ":new ".into();
                }
                KeyCode::Char('R') => {
                    self.mode = Mode::Command;
                    self.input = ":rename ".into();
                }
                _ => {}
            },
            Tab::Tracks => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_list(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_list(1),
                KeyCode::PageUp => self.scroll_list(-10),
                KeyCode::PageDown => self.scroll_list(10),
                KeyCode::Home => self.scroll_list(-10_000),
                KeyCode::End => self.scroll_list(10_000),
                KeyCode::Char('g') => self.scroll_list(-10_000),
                KeyCode::Char('G') => self.scroll_list(10_000),
                KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('b') => {
                    self.seek_by(-(self.seek_step as i64))
                }
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('f') => {
                    self.seek_by(self.seek_step as i64)
                }
                KeyCode::Char(',') => self.previous_track(),
                KeyCode::Char('.') => self.next_track(),
                // Playing from a browsed playlist adopts it as the live one.
                KeyCode::Enter | KeyCode::Char('o') => self.play_selected(),
                KeyCode::Char('u') => self.move_selected(-1, false),
                KeyCode::Char('d') => self.move_selected(1, false),
                KeyCode::Char('x') => match self.selected_track() {
                    Some(i) => {
                        let live = !self.browsing();
                        self.remove_track(i, live)
                    }
                    None => self.error = Some("no track selected".into()),
                },
                KeyCode::Char('I') => {
                    self.mode = Mode::Command;
                    self.input = ":add ".into();
                }
                KeyCode::Char('A') => {
                    self.mode = Mode::Command;
                    self.input = ":add-to ".into();
                }
                KeyCode::Char('w') => self.save_playlist(None),
                KeyCode::Char('W') => {
                    self.mode = Mode::Command;
                    self.input = ":save-as ".into();
                }
                _ => {}
            },
            // The Now Playing tab is the live playlist: selection and editing
            // work on it directly, never on a browsed copy.
            Tab::NowPlaying => match key.code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_list(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_list(1),
                KeyCode::PageUp => self.scroll_list(-10),
                KeyCode::PageDown => self.scroll_list(10),
                KeyCode::Home => self.scroll_list(-10_000),
                KeyCode::End => self.scroll_list(10_000),
                KeyCode::Char('g') => self.scroll_list(-10_000),
                KeyCode::Char('G') => self.scroll_list(10_000),
                KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('b') => {
                    self.seek_by(-(self.seek_step as i64))
                }
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('f') => {
                    self.seek_by(self.seek_step as i64)
                }
                KeyCode::Char(',') => self.previous_track(),
                KeyCode::Char('.') => self.next_track(),
                KeyCode::Enter | KeyCode::Char('o') => self.play_selected(),
                KeyCode::Char('u') => self.move_selected(-1, true),
                KeyCode::Char('d') => self.move_selected(1, true),
                KeyCode::Char('x') => match self.now_state.selected() {
                    Some(i) => self.remove_track(i, true),
                    None => self.error = Some("no track selected".into()),
                },
                _ => {}
            },
        }
    }

    fn fraction(&self) -> f64 {
        match self.current_duration() {
            Some(d) if d.as_secs_f64() > 0.0 => {
                (self.audio.position().as_secs_f64() / d.as_secs_f64()).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }

    /// Move the selection in whichever list is on screen.
    pub fn scroll_list(&mut self, delta: i32) {
        match self.tab {
            Tab::Playlists => {
                let len = self.playlist_names.len();
                if len == 0 {
                    return;
                }
                let cur = self.playlists_state.selected().unwrap_or(0) as i32;
                let next = (cur + delta).clamp(0, len as i32 - 1) as usize;
                self.playlists_state.select(Some(next));
            }
            Tab::NowPlaying => {
                let len = self.playlist.len();
                if len == 0 {
                    return;
                }
                let cur = self.now_state.selected().unwrap_or(0) as i32;
                let next = (cur + delta).clamp(0, len as i32 - 1) as usize;
                self.now_state.select(Some(next));
            }
            _ => {
                let len = self.rows.len();
                if len == 0 {
                    return;
                }
                let cur = self.track_state.selected().unwrap_or(0) as i32;
                let next = (cur + delta).clamp(0, len as i32 - 1) as usize;
                self.track_state.select(Some(next));
            }
        }
    }

    pub fn scroll_tracks(&mut self, delta: i32) {
        self.scroll_list(delta);
    }

    pub fn cycle_tab(&mut self, dir: i32) {
        self.tab = match (self.tab, dir) {
            (Tab::Playlists, 1) | (Tab::NowPlaying, -1) => Tab::Tracks,
            (Tab::Tracks, 1) | (Tab::Playlists, -1) => Tab::NowPlaying,
            (Tab::NowPlaying, 1) | (Tab::Tracks, -1) => Tab::Playlists,
            (t, _) => t,
        };
        self.focus = Focus::List;
    }

    pub fn open_selected_playlist(&mut self) {
        let Some(name) = self.selected_playlist().map(|s| s.to_string()) else {
            return;
        };
        if self.audio.playing_index().is_some() {
            // Something is playing: open for browsing so playback and the
            // Now Playing tab keep using the playlist that is playing.
            self.browse_playlist(&name);
        } else {
            self.open_playlist(&name);
            self.tab = Tab::Tracks;
        }
    }

    fn on_command_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.input.clear();
            }
            KeyCode::Enter | KeyCode::Down => {
                let line = self.input.trim().to_string();
                self.mode = Mode::Normal;
                self.input.clear();
                if line == self.filter || line.is_empty() {
                    return;
                }
                if let Some(rest) = line.strip_prefix('/') {
                    self.filter = rest.to_string();
                    self.rebuild_rows();
                    self.tab = Tab::Tracks;
                    self.status = format!(
                        "Filter \"{}\": {}/{} tracks",
                        self.filter,
                        self.rows.len(),
                        self.playlist.len()
                    );
                } else {
                    self.run_command(&line);
                }
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(c) => self.input.push(c),
            _ => {}
        }
    }

    /// Run a `:` command. Returns Err for bad syntax (shown in the status bar).
    pub fn run_command(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        match parse_command(line, &self.filter) {
            Ok(cmd) => self.exec(cmd),
            Err(msg) => self.error = Some(msg),
        }
    }

    fn exec(&mut self, cmd: AppCommand) {
        match cmd {
            AppCommand::Help => self.help = true,
            AppCommand::Quit { force } => {
                if self.dirty && !force {
                    self.error =
                        Some("unsaved playlist changes - use :quit --force or :save first".into());
                } else {
                    self.quit = true;
                }
            }
            AppCommand::Add(path) => self.add_folder(Path::new(&path)),
            AppCommand::AddFile(path) => self.add_file(Path::new(&path)),
            AppCommand::Save(as_name) => self.save_playlist(as_name.as_deref()),
            AppCommand::SaveAs(name) => self.create_from_current(&name),
            AppCommand::New(name) => self.create_playlist(&name),
            AppCommand::Open(name) => {
                self.open_playlist(&name);
                self.tab = Tab::Tracks;
            }
            AppCommand::List => {
                self.tab = Tab::Playlists;
                self.refresh_playlists();
                self.status = format!("{} playlist(s)", self.playlist_names.len());
            }
            AppCommand::Rename(name) => self.rename_playlist(&name),
            AppCommand::Delete(name) => {
                if self.confirm_remove.is_none() {
                    self.confirm_remove = Some(
                        self.playlist_names
                            .iter()
                            .position(|n| n == &name)
                            .unwrap_or(usize::MAX),
                    );
                    self.status = format!("Delete playlist {name}? press y to confirm");
                }
            }
            AppCommand::Play => self.play_selected(),
            AppCommand::Pause => {
                self.pause();
                self.status = "Paused".into();
            }
            AppCommand::Resume => {
                self.resume();
                self.status = "Playing".into();
            }
            AppCommand::Stop => self.stop(),
            AppCommand::Next => self.next_track(),
            AppCommand::Previous => self.previous_track(),
            AppCommand::Restart => self.audio.seek(Duration::ZERO),
            AppCommand::SeekTo(secs) => self.jump_to_seconds(secs),
            AppCommand::SeekBy(delta) => self.seek_by(delta),
            AppCommand::Volume(v) => {
                self.set_volume(v);
                self.status = format!("Volume {:.0}%", self.volume * 100.0);
            }
            AppCommand::Mute => self.toggle_mute(),
            AppCommand::Shuffle(on) => {
                self.set_shuffle(on);
                self.status = format!("Shuffle {}", if on { "on" } else { "off" });
            }
            AppCommand::Repeat(mode) => {
                self.set_repeat(mode);
                self.status = format!("Repeat {}", mode.label());
            }
            AppCommand::Remove(idx) => {
                let live = !self.browsing();
                match idx {
                    Some(i) => self.remove_track(i, live),
                    None => match self.selected_track() {
                        Some(i) => self.remove_track(i, live),
                        None => self.error = Some("no track selected".into()),
                    },
                }
            }
            AppCommand::Move(delta) => self.move_selected(delta, false),
            AppCommand::Sort => self.sort_current(),
            AppCommand::ClearTracks => self.clear_current(),
            AppCommand::AddTo(name) => match self.selected_track() {
                Some(_) => {
                    let name = name.unwrap_or_else(|| {
                        if self.active.is_empty() {
                            "default".to_string()
                        } else {
                            self.active.clone()
                        }
                    });
                    self.add_track_to(&name);
                }
                None => self.error = Some("no track selected".into()),
            },
            AppCommand::Probe => {
                let total = self.visible().len();
                if total == 0 {
                    self.status = "Nothing to read metadata for".into();
                } else {
                    // Incremental like the add-folder pass: the loading
                    // overlay and the status line show progress instead of
                    // a frozen UI while the tags are read.
                    self.start_probe_pass();
                    self.status = format!("Reading durations and tags for {total} track(s)...");
                }
            }
            AppCommand::Paths(on) => self.show_path = on,
            AppCommand::Reseed(seed) => {
                self.seed = seed;
                self.queue.reseed(seed);
                self.status = format!("Shuffle seed set to {seed}");
            }
            AppCommand::Unknown(name) => {
                self.error = Some(format!("unknown command :{name} - try :help"));
            }
        }
    }
}

// -------------------------------------------------------------------- commands

#[derive(Debug, Clone, PartialEq)]
pub enum AppCommand {
    Help,
    Quit { force: bool },
    Add(String),
    AddFile(String),
    Save(Option<String>),
    SaveAs(String),
    New(String),
    Open(String),
    List,
    Rename(String),
    Delete(String),
    Play,
    Pause,
    Resume,
    Stop,
    Next,
    Previous,
    Restart,
    SeekTo(u64),
    SeekBy(i64),
    Volume(f32),
    Mute,
    Shuffle(bool),
    Repeat(RepeatMode),
    Remove(Option<usize>),
    Move(i32),
    Sort,
    ClearTracks,
    AddTo(Option<String>),
    Probe,
    Paths(bool),
    Reseed(u64),
    Unknown(String),
}

/// Parse one command line. `current_filter` is used by bare `clear`.
pub fn parse_command(line: &str, current_filter: &str) -> std::result::Result<AppCommand, String> {
    let line = line.trim();
    let (head, rest) = match line.split_once(char::is_whitespace) {
        Some((h, r)) => (h, r.trim()),
        None => (line, ""),
    };
    let name = head.trim_start_matches(':').to_ascii_lowercase();
    let arg = || -> std::result::Result<&str, String> {
        if rest.is_empty() {
            Err(format!(":{name} needs an argument"))
        } else {
            Ok(rest)
        }
    };
    let cmd = match name.as_str() {
        "help" | "h" | "?" => AppCommand::Help,
        "quit" | "exit" | "q" => AppCommand::Quit {
            force: rest.contains("--force") || rest.contains("-f"),
        },
        "add" => AppCommand::Add(arg()?.to_string()),
        "add-file" | "addfile" => AppCommand::AddFile(arg()?.to_string()),
        "save" => {
            // `:save --as NAME` saves under a new name, which is what keeps two
            // playlists with the same title from clobbering each other.
            if rest.contains("--as") {
                let after = rest.split_once("--as").map(|(_, r)| r.trim()).unwrap_or("");
                if after.is_empty() {
                    return Err("save --as <name> needs a name".into());
                }
                AppCommand::Save(Some(after.to_string()))
            } else if rest.is_empty() {
                AppCommand::Save(None)
            } else if rest.starts_with('-') {
                return Err(format!("unknown option for :save: {rest}"));
            } else {
                AppCommand::Save(Some(rest.to_string()))
            }
        }
        "save-as" | "saveas" => AppCommand::SaveAs(arg()?.to_string()),
        "new" | "create" => AppCommand::New(arg()?.to_string()),
        "open" | "load" => AppCommand::Open(arg()?.to_string()),
        "list" | "ls" => AppCommand::List,
        "rename" => AppCommand::Rename(arg()?.to_string()),
        "delete" | "remove-playlist" | "del" => AppCommand::Delete(arg()?.to_string()),
        "play" => AppCommand::Play,
        "pause" => AppCommand::Pause,
        "resume" | "unpause" => AppCommand::Resume,
        "stop" => AppCommand::Stop,
        "next" => AppCommand::Next,
        "prev" | "previous" => AppCommand::Previous,
        "restart" => AppCommand::Restart,
        "seek" => {
            // `:seek 90`, `:seek +30`, `:seek -30`, `:seek 1:30`
            if rest.is_empty() {
                return Err("seek needs a time, e.g. :seek 90 or :seek -30".into());
            }
            let (sign, body) = match rest.as_bytes()[0] {
                b'+' => (1i64, &rest[1..]),
                b'-' => (-1i64, &rest[1..]),
                _ => (1i64, rest),
            };
            match parse_clock(body.trim()) {
                Some(secs) if sign > 0 => AppCommand::SeekTo(secs),
                Some(secs) => AppCommand::SeekBy(-(secs as i64)),
                None => return Err(format!("cannot read a time in :seek {rest}")),
            }
        }
        "fwd" | "forward" => AppCommand::SeekBy(parse_clock(rest).unwrap_or(10) as i64),
        "back" | "rewind" => AppCommand::SeekBy(-(parse_clock(rest).unwrap_or(10) as i64)),
        "vol" | "volume" => {
            if rest.is_empty() {
                return Err("vol needs a number, e.g. :vol 50".into());
            }
            let v = rest
                .trim_end_matches('%')
                .parse::<f32>()
                .map_err(|_| format!("not a number: {rest}"))?;
            let v = if v <= 1.0 && !rest.contains('.') {
                // ":vol 1" reads as 1% for most people; ":vol 0.1" is 10%.
                v * 100.0
            } else {
                v
            };
            if !(0.0..=100.0).contains(&v) {
                return Err("vol must be 0-100".into());
            }
            AppCommand::Volume(v / 100.0)
        }
        "mute" => AppCommand::Mute,
        "shuffle" => {
            if rest.is_empty() {
                AppCommand::Shuffle(true)
            } else {
                match rest.to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => AppCommand::Shuffle(true),
                    "off" | "false" | "0" => AppCommand::Shuffle(false),
                    other => return Err(format!("shuffle takes on|off, got {other}")),
                }
            }
        }
        "repeat" | "loop" => match rest.to_ascii_lowercase().as_str() {
            "" | "all" | "on" => AppCommand::Repeat(RepeatMode::All),
            "one" => AppCommand::Repeat(RepeatMode::One),
            "off" | "none" => AppCommand::Repeat(RepeatMode::Off),
            other => return Err(format!("repeat takes off|all|one, got {other}")),
        },
        "remove" | "rm" => {
            if rest.is_empty() {
                AppCommand::Remove(None)
            } else {
                match rest.parse::<usize>() {
                    Ok(i) => AppCommand::Remove(Some(i)),
                    Err(_) => return Err(format!("remove takes a track number, got {rest}")),
                }
            }
        }
        "up" => AppCommand::Move(-1),
        "down" => AppCommand::Move(1),
        "move" => match rest {
            "up" => AppCommand::Move(-1),
            "down" => AppCommand::Move(1),
            other => return Err(format!("move takes up|down, got {other}")),
        },
        "sort" => AppCommand::Sort,
        "clear" => {
            // Bare `:clear` means "clear the filter"; `:clear tracks` empties the
            // playlist, which is destructive enough to want its own wording.
            if rest.is_empty() && !current_filter.is_empty() {
                return Err(format!(
                    "a filter is active (\"{current_filter}\"): use :clear tracks to empty the playlist, or press Esc to drop the filter"
                ));
            }
            match rest.to_ascii_lowercase().as_str() {
                "" | "tracks" | "all" | "playlist" => AppCommand::ClearTracks,
                other => return Err(format!("clear takes tracks|all, got {other}")),
            }
        }
        "add-to" | "addto" => AppCommand::AddTo(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "probe" | "durations" => AppCommand::Probe,
        "paths" => AppCommand::Paths(match rest.to_ascii_lowercase().as_str() {
            "" | "on" | "true" | "1" => true,
            "off" | "false" | "0" => false,
            other => return Err(format!("paths takes on|off, got {other}")),
        }),
        "seed" => AppCommand::Reseed(
            rest.parse::<u64>()
                .map_err(|_| format!("seed needs a number, got {rest}"))?,
        ),
        "" => return Err("empty command".into()),
        other => AppCommand::Unknown(other.to_string()),
    };
    Ok(cmd)
}

/// Parse `90`, `1:30`, `1:02:03` into seconds.
pub fn parse_clock(s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    if !s.contains(':') {
        return s.parse::<u64>().ok();
    }
    let mut total = 0u64;
    for part in s.split(':') {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        total = total * 60 + part.parse::<u64>().ok()?;
    }
    Some(total)
}

#[cfg(test)]
mod command_tests {
    use super::*;

    fn cmd(line: &str) -> std::result::Result<AppCommand, String> {
        parse_command(line, "")
    }

    #[test]
    fn transport_commands_parse() {
        assert_eq!(cmd(":next"), Ok(AppCommand::Next));
        assert_eq!(cmd("prev"), Ok(AppCommand::Previous));
        assert_eq!(cmd(":pause"), Ok(AppCommand::Pause));
        assert_eq!(cmd(":quit"), Ok(AppCommand::Quit { force: false }));
        assert_eq!(cmd(":quit --force"), Ok(AppCommand::Quit { force: true }));
    }

    #[test]
    fn empty_line_is_not_an_error() {
        // The UI treats an empty input as "do nothing"; anything else must be
        // reported so a typo does not look like it worked.
        assert!(cmd("").is_err(), "an empty command should not be silent");
        assert!(
            cmd(":nope").is_ok() && matches!(cmd(":nope"), Ok(AppCommand::Unknown(_))),
            "unknown commands are reported by name"
        );
    }

    #[test]
    fn seek_accepts_seconds_offsets_and_clock_times() {
        assert_eq!(cmd(":seek 90"), Ok(AppCommand::SeekTo(90)));
        assert_eq!(cmd(":seek 1:30"), Ok(AppCommand::SeekTo(90)));
        assert_eq!(cmd(":seek -30"), Ok(AppCommand::SeekBy(-30)));
        assert_eq!(cmd(":seek +30"), Ok(AppCommand::SeekTo(30)));
        assert_eq!(
            cmd(":fwd"),
            Ok(AppCommand::SeekBy(10)),
            ":fwd with no argument uses the default step"
        );
        assert!(cmd(":seek nonsense").is_err());
    }

    #[test]
    fn volume_bounds_are_validated() {
        assert_eq!(cmd(":vol 40"), Ok(AppCommand::Volume(0.4)));
        assert_eq!(cmd(":vol 40%"), Ok(AppCommand::Volume(0.4)));
        assert!(cmd(":vol 400").is_err());
        assert!(cmd(":vol loud").is_err());
        assert!(
            cmd(":vol").is_err(),
            ":vol with no argument is a mistake, not a no-op"
        );
    }

    #[test]
    fn shuffle_repeat_and_paths_take_sensible_arguments() {
        assert_eq!(cmd(":shuffle"), Ok(AppCommand::Shuffle(true)));
        assert_eq!(cmd(":shuffle off"), Ok(AppCommand::Shuffle(false)));
        assert!(cmd(":shuffle maybe").is_err());
        assert_eq!(cmd(":repeat one"), Ok(AppCommand::Repeat(RepeatMode::One)));
        assert_eq!(cmd(":repeat"), Ok(AppCommand::Repeat(RepeatMode::All)));
        assert!(cmd(":repeat sideways").is_err());
        assert_eq!(cmd(":paths off"), Ok(AppCommand::Paths(false)));
    }

    #[test]
    fn clear_protects_against_emptying_the_playlist_by_accident() {
        // With a filter active, bare `:clear` is ambiguous, so it errors and
        // tells the user the explicit form instead.
        let with_filter = parse_command(":clear", "jazz");
        assert!(with_filter.is_err(), "ambiguous :clear must ask, not guess");
        assert!(with_filter.unwrap_err().contains(":clear tracks"));
        assert_eq!(cmd(":clear"), Ok(AppCommand::ClearTracks));
        assert_eq!(cmd(":clear tracks"), Ok(AppCommand::ClearTracks));
    }

    #[test]
    fn save_can_write_under_a_different_name() {
        assert_eq!(cmd(":save"), Ok(AppCommand::Save(None)));
        assert_eq!(
            cmd(":save Road Trip"),
            Ok(AppCommand::Save(Some("Road Trip".into())))
        );
        assert_eq!(
            cmd(":save --as Other"),
            Ok(AppCommand::Save(Some("Other".into()))),
            "--as keeps two same-titled playlists separate"
        );
        assert!(cmd(":save --as").is_err());
    }

    #[test]
    fn remove_and_move_parse_indices() {
        assert_eq!(cmd(":remove"), Ok(AppCommand::Remove(None)));
        assert_eq!(cmd(":remove 12"), Ok(AppCommand::Remove(Some(12))));
        assert!(cmd(":remove twelve").is_err());
        assert_eq!(cmd(":move up"), Ok(AppCommand::Move(-1)));
        assert_eq!(cmd(":up"), Ok(AppCommand::Move(-1)));
    }

    #[test]
    fn clock_times_parse() {
        assert_eq!(parse_clock("0"), Some(0));
        assert_eq!(parse_clock("90"), Some(90));
        assert_eq!(parse_clock("1:30"), Some(90));
        assert_eq!(parse_clock("1:00:30"), Some(3630));
        assert_eq!(parse_clock("1:3"), Some(63));
        assert_eq!(parse_clock("abc"), None);
        assert_eq!(parse_clock("1:"), None);
        assert_eq!(parse_clock(""), None);
    }

    #[test]
    fn cli_flags_are_parsed() {
        use crate::cli::{Command, Repeat};
        let argv = [
            "--shuffle",
            "--repeat",
            "one",
            "--volume",
            "50",
            "some/folder",
        ]
        .iter()
        .map(|s| s.to_string());
        match crate::cli::parse(&mut argv.into_iter()).unwrap() {
            Command::Run(o) => {
                assert!(o.shuffle);
                assert_eq!(o.repeat, Repeat::One);
                assert!((o.volume - 0.5).abs() < 1e-6);
                assert_eq!(o.source.unwrap().to_str().unwrap(), "some/folder");
                assert!(o.probe, "metadata is read unless --no-probe is given");
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn cli_rejects_bad_input() {
        let bad = ["--repeat", "sideways"].iter().map(|s| s.to_string());
        assert!(crate::cli::parse(&mut bad.into_iter()).is_err());
        let unknown = ["--nope"].iter().map(|s| s.to_string());
        assert!(crate::cli::parse(&mut unknown.into_iter()).is_err());
        let missing = ["--load"].iter().map(|s| s.to_string());
        assert!(
            crate::cli::parse(&mut missing.into_iter()).is_err(),
            "--load needs a value"
        );
        let two_folders = ["a", "b"].iter().map(|s| s.to_string());
        assert!(
            crate::cli::parse(&mut two_folders.into_iter()).is_err(),
            "only one folder allowed"
        );
        let over = ["--volume", "120"].iter().map(|s| s.to_string());
        assert!(crate::cli::parse(&mut over.into_iter()).is_err());
        let good = ["--help"].iter().map(|s| s.to_string());
        assert_eq!(
            crate::cli::parse(&mut good.into_iter()).unwrap(),
            crate::cli::Command::Help
        );
    }

    #[test]
    fn cli_allows_folders_that_look_like_options_after_double_dash() {
        let argv = ["--", "-weird-folder-name"].iter().map(|s| s.to_string());
        match crate::cli::parse(&mut argv.into_iter()).unwrap() {
            crate::cli::Command::Run(o) => {
                assert_eq!(o.source.unwrap().to_str().unwrap(), "-weird-folder-name")
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }
}
