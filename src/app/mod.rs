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
use crate::m3u;
use crate::playlist::{Playlist, RepeatMode};
use crate::queue::{Queue, Step};
use crate::scanner::{self, suggest_playlist_name};
use crate::session::{self, Session};
use crate::storage::Store;
use crate::track::Track;
mod commands;
mod input;
mod ops;
mod play;

use commands::parse_command;
pub use commands::AppCommand;

use crate::ui::{Hit, HitMap};

/// Quit guard copy, shared by both quit paths so they cannot drift apart.
const UNSAVED_GUIDE: &str = "unsaved playlist changes - press :save first, or :quit --force";
/// Shown when an action needs a selection and there is none.
const NO_TRACK: &str = "no track selected";
/// Same, for the Playlists tab.
const NO_PLAYLIST: &str = "no playlist selected";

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

/// Which level of the context menu is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    /// "Remove from playlist" / "Add to playlist ›".
    Root,
    /// Pick one of the other playlists to copy the track into.
    AddTo,
    /// Show / hide a table column; opened by right-clicking the header.
    Cols,
    /// Actions on a saved playlist; opened by right-clicking a Playlists row.
    Playlist,
}

/// The row a context menu was opened over.
///
/// Naming the target is what keeps a menu from acting on a different list
/// than the one under the pointer: an index alone does not say *which* list
/// it indexes, and the Tracks tab's rows are not its tracks whenever a
/// filter is narrowing them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuTarget {
    /// A track row: its index in the playlist it came from, and whether that
    /// playlist is the one playing (`false` for a browsed copy).
    Track { index: usize, live: bool },
    /// A row of the Playlists tab: its index into `playlist_names`.
    Playlist(usize),
    /// The table header. The column menu has no row behind it to act on.
    Header,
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

/// What the track lists group their rows by - the Tracks tab and Now
/// Playing alike. Saved in the session like the column choices, so the view
/// survives a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum GroupBy {
    #[default]
    Off,
    Artist,
    Album,
    Year,
}

impl GroupBy {
    pub const ALL: [GroupBy; 4] = [GroupBy::Off, GroupBy::Artist, GroupBy::Album, GroupBy::Year];

    /// The word used by `:group` and the menu labels.
    pub fn label(&self) -> &'static str {
        match self {
            GroupBy::Off => "off",
            GroupBy::Artist => "artist",
            GroupBy::Album => "album",
            GroupBy::Year => "year",
        }
    }

    pub fn parse(word: &str) -> Option<GroupBy> {
        match word.to_ascii_lowercase().as_str() {
            "off" | "none" => Some(GroupBy::Off),
            "artist" => Some(GroupBy::Artist),
            "album" => Some(GroupBy::Album),
            "year" => Some(GroupBy::Year),
            _ => None,
        }
    }
}

/// One row of a track list's *display* list (Tracks or Now Playing): either
/// a track (its index in the playlist behind it) or a separator header
/// between groups. Selection, clicks and scroll offsets all index this list;
/// `App::rows` stays the filtered track-index list underneath.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewRow {
    Track(usize),
    Header(String),
}

impl ViewRow {
    /// The track behind this row, if it is one.
    pub fn track(&self) -> Option<usize> {
        match self {
            ViewRow::Track(i) => Some(*i),
            ViewRow::Header(_) => None,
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

/// The open context menu: right-click a row or press `m`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub kind: MenuKind,
    /// Cursor within the entries of the current level.
    pub sel: usize,
    /// The row the menu belongs to.
    pub target: MenuTarget,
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
    /// Selection of the Now Playing tab: a row of `now_view`, independent
    /// of what the Tracks tab has selected.
    pub now_state: ListState,
    pub filter: String,
    /// Visible playlist indices for the current filter (row -> playlist index).
    pub rows: Vec<usize>,
    /// The Tracks tab as drawn: `rows` in display order, with a separator
    /// header before each group when `group_by` is not Off.
    pub view: Vec<ViewRow>,
    /// The Now Playing tab as drawn: the whole live playlist in display
    /// order - never filtered, grouped by the same `group_by` choice.
    pub now_view: Vec<ViewRow>,
    pub group_by: GroupBy,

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
    /// How far down the help overlay is scrolled; the overlay is taller than
    /// most terminals, so it scrolls instead of cutting itself off.
    pub help_offset: u16,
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
            view: Vec::new(),
            now_view: Vec::new(),
            group_by: GroupBy::default(),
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
            help_offset: 0,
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
        // Workers read a snapshot of the tracks; indices address it. The queue
        // keeps the same snapshot so results are only applied while their
        // index still addresses the same file.
        let tracks = Arc::new(self.visible().tracks.clone());
        self.probe_queue = Some(ProbeQueue {
            cursor: 0,
            total,
            updated: 0,
            start: std::time::Instant::now(),
            to_browse: self.browsing(),
            snapshot: tracks.clone(),
        });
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
                let next = pending.lock().unwrap_or_else(|e| e.into_inner()).pop();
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
                        // The workers index the snapshot taken when the pass
                        // started; apply only while that index still points
                        // at the same file.
                        let same_file = q
                            .snapshot
                            .get(i)
                            .zip(self.visible().tracks.get(i))
                            .is_some_and(|(was, now)| {
                                was.path == now.path && was.entry == now.entry
                            });
                        if same_file {
                            if let Some(t) = self.visible_mut().tracks.get_mut(i) {
                                if scanner::apply_probe_info(t, &info) {
                                    q.updated += 1;
                                }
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
            .and_then(|row| self.view.get(row))
            .and_then(|r| r.track())
    }

    /// The track the Now Playing selection names, through `now_view`.
    pub fn selected_now_track(&self) -> Option<usize> {
        self.now_state
            .selected()
            .and_then(|row| self.now_view.get(row))
            .and_then(|r| r.track())
    }

    pub fn row_of(&self, track_index: usize) -> Option<usize> {
        self.view
            .iter()
            .position(|r| r.track() == Some(track_index))
    }

    /// The `now_view` row a track sits at, if the list shows it.
    pub fn now_row_of(&self, track_index: usize) -> Option<usize> {
        self.now_view
            .iter()
            .position(|r| r.track() == Some(track_index))
    }

    /// The nearest selectable row in `forward`'s direction from `row`:
    /// separators are drawn but never selected. None when there is no track
    /// row in that direction (e.g. stepping up past the first group header).
    pub fn snap_to_track(&self, row: usize, forward: bool) -> Option<usize> {
        snap_row_in(&self.view, row, forward)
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
        self.rebuild_view();
        self.rebuild_now_view();
        let sel = self.track_state.selected().unwrap_or(0);
        if self.view.is_empty() {
            self.track_state.select(None);
        } else {
            // Clamp into the display list, then off any separator row: the
            // selection must always name a track.
            let mut row = sel.min(self.view.len() - 1);
            row = self.snap_to_track(row, true).unwrap_or(row);
            self.track_state.select(Some(row));
        }
        // The Now Playing selection names a row of `now_view` too, which a
        // grouping change or a smaller playlist can have moved. Only an
        // existing selection is clamped - an untouched one stays untouched.
        if let Some(sel) = self.now_state.selected() {
            if self.now_view.is_empty() {
                self.now_state.select(None);
            } else {
                let mut row = sel.min(self.now_view.len() - 1);
                row = snap_row_in(&self.now_view, row, true).unwrap_or(row);
                self.now_state.select(Some(row));
            }
        }
    }

    /// Rebuild the display list from `rows`: in display order, with a
    /// separator header before each group when `group_by` is not Off. Grouping
    /// sorts the filtered rows by their key; the sort is stable, so tracks
    /// keep their relative order inside a group.
    pub fn rebuild_view(&mut self) {
        let tracks = &self.visible().tracks;
        let mut order: Vec<usize> = self.rows.clone();
        self.sort_by_group(tracks, &mut order);
        let view = self.grouped_rows(tracks, &order);
        self.view = view;
    }

    /// Rebuild the Now Playing display list: the same grouping rules as the
    /// Tracks tab over the whole live playlist. Never filtered - Now Playing
    /// shows the queue that is playing, whatever the Tracks tab browses.
    pub fn rebuild_now_view(&mut self) {
        let tracks = &self.playlist.tracks;
        let mut order: Vec<usize> = (0..tracks.len()).collect();
        self.sort_by_group(tracks, &mut order);
        let view = self.grouped_rows(tracks, &order);
        self.now_view = view;
    }

    /// Stable-sort track indices by their grouping key; a no-op while
    /// grouping is off.
    fn sort_by_group(&self, tracks: &[Track], order: &mut [usize]) {
        if self.group_by != GroupBy::Off {
            order.sort_by(|a, b| {
                self.group_key(&tracks[*a])
                    .to_lowercase()
                    .cmp(&self.group_key(&tracks[*b]).to_lowercase())
            });
        }
    }

    /// The display rows for `order` (track indices in display order): a
    /// separator before each group when grouping is on, plain track rows
    /// otherwise.
    fn grouped_rows(&self, tracks: &[Track], order: &[usize]) -> Vec<ViewRow> {
        let mut view = Vec::with_capacity(order.len());
        let mut last: Option<String> = None;
        for i in order {
            if self.group_by != GroupBy::Off {
                let key = self.group_key(&tracks[*i]);
                if last.as_deref() != Some(key.as_str()) {
                    view.push(ViewRow::Header(key.clone()));
                    last = Some(key);
                }
            }
            view.push(ViewRow::Track(*i));
        }
        view
    }

    /// The grouping key of one track: the value the separator shows.
    fn group_key(&self, t: &Track) -> String {
        match self.group_by {
            GroupBy::Off => String::new(),
            GroupBy::Artist => t.display_artist(),
            GroupBy::Album => t
                .album
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Unknown album".to_string()),
            GroupBy::Year => t
                .year
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Unknown year".to_string()),
        }
    }

    /// Jump the Now Playing selection (and, when the Tracks tab shows the
    /// live playlist, its selection too) to the track that is playing.
    pub fn sync_selection_to_now_playing(&mut self) {
        if let Some(cur) = self.current_index() {
            if let Some(row) = self.now_row_of(cur) {
                self.now_state.select(Some(row));
            }
            if self.browse.is_none() {
                if let Some(row) = self.row_of(cur) {
                    self.track_state.select(Some(row));
                }
            }
        }
    }
}

/// `App::snap_to_track` over any display list: the nearest row that names a
/// track in `forward`'s direction from `row`.
fn snap_row_in(view: &[ViewRow], row: usize, forward: bool) -> Option<usize> {
    if view.get(row).map(|r| r.track().is_some()) == Some(true) {
        return Some(row);
    }
    if forward {
        (row..view.len()).find(|r| view[*r].track().is_some())
    } else {
        (0..=row).rev().find(|r| view[*r].track().is_some())
    }
}

/// One keypress / wheel notch of list scrolling: step from `cur` to the
/// clamped `next`, then over any separators - they are drawn but never
/// selected. At a boundary the clamp can land on a separator with no track
/// behind it in that direction (row 0 of a grouped list is one); the first
/// track on the other side of it is then the nearest one.
fn step_row(view: &[ViewRow], cur: usize, next: usize, delta: i32) -> usize {
    let forward = delta >= 0;
    snap_row_in(view, next, forward)
        .or_else(|| snap_row_in(view, next, !forward))
        .unwrap_or(cur)
}

/// Puts the terminal back the way it was, however `run_tui` ends.
///
/// Teardown written out at the end of the event loop is skipped when a
/// panic unwinds through it - and so are the `?` paths taken after setup
/// succeeds: the shell the person lands back in would keep raw mode, the
/// alternate screen and the mouse capture. Drop runs on every exit path.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        let mut out = std::io::stdout();
        // Back to the plain title instead of a stale song title; terminals
        // that do not understand a command simply ignore it.
        let _ = crossterm::execute!(
            out,
            crossterm::event::DisableMouseCapture,
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::terminal::SetTitle("kkmp".to_string())
        );
    }
}

/// The blocking event loop: terminal setup, redraw scheduling, key dispatch,
/// and teardown (including stopping audio).
pub fn run_tui(app: &mut App) -> crate::error::Result<()> {
    use crossterm::event::{self, EnableMouseCapture, Event as CEvent};
    use crossterm::execute;
    use crossterm::terminal::{enable_raw_mode, EnterAlternateScreen, SetTitle};
    use ratatui::backend::CrosstermBackend;
    use ratatui::Terminal;

    enable_raw_mode().map_err(crate::error::Error::Io)?;
    // From here on, every exit path - a `?`, the quit key, a panic - puts
    // the terminal back; see TerminalGuard.
    let _guard = TerminalGuard;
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
        if st.resumed {
            // restore_session already picked the track, position and state,
            // --start-paused included.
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
    app.audio.stop();
    // The terminal guard restores raw mode, the alternate screen and the
    // mouse capture on the way out, panic included.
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
    /// The track snapshot the workers read. A result is applied only while
    /// its index still addresses the same file, so a removal or a sort
    /// during the pass cannot land tags on an unrelated track.
    pub snapshot: std::sync::Arc<Vec<Track>>,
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

#[cfg(test)]
mod tests {
    use super::TerminalGuard;

    /// The guard's cleanup must not panic even when the terminal calls all
    /// fail (no tty under the test harness): a Drop that panics while a
    /// panic is unwinding would abort the process instead of restoring
    /// anything.
    #[test]
    fn the_terminal_guard_survives_a_headless_drop() {
        let guard = TerminalGuard;
        // Dropping here is the whole test: if cleanup panicked, this would
        // take the test down with it.
        drop(guard);
    }
}
