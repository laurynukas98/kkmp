//! Rendering tests. These draw the real UI into a buffer and assert on the
//! text that a user would actually see, which is the only way to catch a
//! column that overflows, a status line that gets cut off, or a track list
//! that silently shows nothing.

use music_player::app::{App, GroupBy, Mode, Tab};
use music_player::stream::Broadcast;
use music_player::track::Track;

mod helpers;

use ratatui::backend::TestBackend;
use ratatui::Terminal;

/// A terminal with the app drawn into it, plus the screen as plain text.
struct Screen {
    lines: Vec<String>,
}

impl Screen {
    fn contains(&self, needle: &str) -> bool {
        self.lines.iter().any(|l| l.contains(needle))
    }
    fn dump(&self) -> String {
        self.lines
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{i:>3}| {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn render(app: &mut App, width: u16, height: u16) -> Screen {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|f| music_player::ui::draw(f, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let area = buffer.area();
    let mut lines = Vec::new();
    for y in 0..area.height {
        let mut s = String::new();
        for x in 0..area.width {
            s.push_str(buffer[(x, y)].symbol());
        }
        lines.push(s.trim_end().to_string());
    }
    Screen { lines }
}

fn app(name: &str) -> App {
    let dir = helpers::fixture(name);
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        1,
        false,
        3,
        10,
    );
    a.active = "Mix".into();
    a
}

fn track(dir: &std::path::Path, name: &str, title: &str, artist: &str, secs: u64) -> Track {
    let mut t = Track::new(dir.join(name));
    t.title = Some(title.into());
    t.artist = Some(artist.into());
    t.set_duration(Some(std::time::Duration::from_secs(secs)));
    t
}

fn populated(name: &str) -> App {
    let dir = helpers::fixture(name);
    let mut a = app(name);
    a.playlist
        .add(track(&dir, "one.mp3", "First Song", "Alpha", 213));
    a.playlist
        .add(track(&dir, "two.mp3", "Second Song", "Beta", 45));
    a.playlist
        .add(track(&dir, "three.mp3", "Third Song", "Gamma", 3_600));
    for _ in 0..3 {
        a.queue.note_added();
    }
    a.rebuild_rows();
    a
}

#[test]
fn empty_state_tells_the_user_what_to_do() {
    let mut a = app("empty");
    let s = render(&mut a, 100, 24);
    assert!(
        s.contains("no tracks") || s.contains("No tracks"),
        "an empty player should say so, screen was:\n{}",
        s.dump()
    );
}

#[test]
fn track_list_shows_title_artist_and_duration() {
    let mut a = populated("list");
    let s = render(&mut a, 100, 24);
    assert!(s.contains("First Song"), "title missing:\n{}", s.dump());
    assert!(s.contains("Alpha"), "artist missing:\n{}", s.dump());
    assert!(s.contains("3:33"), "duration missing:\n{}", s.dump());
    assert!(
        s.contains("1:00:00"),
        "long durations should use h:mm:ss:\n{}",
        s.dump()
    );
}

#[test]
fn row_numbers_are_shown_and_line_up() {
    let mut a = populated("numbers");
    let s = render(&mut a, 100, 24);
    // All three tracks are listed somewhere, numbered 1..3.
    for n in ["1 ", "2 ", "3 "] {
        assert!(
            s.contains(n),
            "expected a row numbered {n:?}:\n{}",
            s.dump()
        );
    }
}

#[test]
fn the_playing_track_is_marked() {
    let dir = helpers::fixture("mark");
    let mut a = populated("mark");
    let _ = &dir;
    a.queue.jump_to(1);
    a.audio.set_playing_index(1);
    let s = render(&mut a, 100, 24);
    assert!(
        s.contains("Second Song"),
        "the now-playing line should name the track:\n{}",
        s.dump()
    );
}

#[test]
fn an_absurd_duration_does_not_break_the_layout() {
    // Corrupt tags can report a huge duration; the column must not overflow or
    // panic.
    let mut a = populated("weird");
    a.playlist.tracks[0].set_duration(Some(std::time::Duration::MAX));
    let s = render(&mut a, 100, 24);
    let text = s.lines.join("\n");
    assert!(
        !text.contains("nan"),
        "NaN must not reach the screen:\n{text}"
    );
    assert!(!text.contains("-1:-1"), "invalid time on screen:\n{text}");
}

#[test]
fn help_overlay_lists_the_real_keys() {
    let mut a = populated("help");
    a.help = true;
    let s = render(&mut a, 100, 30);
    for key in ["space", "n", "p", "s", ":"] {
        assert!(
            s.contains(key),
            "help should mention {key:?}, was:\n{}",
            s.dump()
        );
    }
}

#[test]
fn command_mode_shows_the_typed_line() {
    let mut a = populated("cmd");
    a.mode = Mode::Command;
    a.input = ":vol 40".into();
    let s = render(&mut a, 100, 24);
    assert!(
        s.contains(":vol 40"),
        "the command line should be visible:\n{}",
        s.dump()
    );
}

#[test]
fn an_error_is_shown_as_a_dismissable_notice() {
    let mut a = populated("err");
    a.error = Some("no such playlist".into());
    a.tick(); // the run loop calls this; it is what promotes the error to a notice
    let s = render(&mut a, 100, 24);
    assert!(
        s.contains("no such playlist"),
        "errors must be visible:\n{}",
        s.dump()
    );
    assert!(
        a.shown_error.is_some(),
        "the notice needs a dismiss state so it does not stick forever"
    );
}

#[test]
fn a_narrow_terminal_does_not_panic_or_garble() {
    // Small widths are where layout code usually breaks.
    for (w, h) in [(30, 8), (24, 6), (40, 10), (200, 50)] {
        let mut a = populated(&format!("narrow{w}x{h}"));
        a.queue.jump_to(0);
        a.audio.set_playing_index(0);
        let s = render(&mut a, w, h);
        assert_eq!(
            s.lines.len() as u16,
            h,
            "the screen should always be fully drawn at {w}x{h}"
        );
    }
}

#[test]
fn a_narrow_terminal_keeps_the_header_state_that_fits() {
    // The tab titles alone take 28 columns. Beside them only the repeat
    // state fits at phone-ish widths, and repeat is the part worth keeping:
    // volume also appears in the now playing box, repeat appears nowhere
    // else. Below ~40 columns nothing fits and the state yields entirely.
    let mut a = populated("narrow-header");
    a.set_repeat(music_player::playlist::RepeatMode::All);

    // The footer names the same keys, so every assertion is scoped to the
    // header line itself.
    let s = render(&mut a, 44, 12);
    let head = &s.lines[0];
    assert!(
        head.contains("repeat all"),
        "the repeat state should survive at 44 columns:\n{}",
        s.dump()
    );
    assert!(
        !head.contains("shuffle") && !head.contains("vol"),
        "only the most valuable part fits beside the tabs:\n{}",
        s.dump()
    );

    let s = render(&mut a, 36, 12);
    assert!(
        !s.lines[0].contains("repeat"),
        "nothing fits beside the tabs at 36 columns:\n{}",
        s.dump()
    );

    // Wide enough for everything, in the usual order.
    let s = render(&mut a, 100, 24);
    let head = &s.lines[0];
    let sh = head.find("shuffle").unwrap_or(usize::MAX);
    let rp = head.find("repeat").unwrap_or(usize::MAX);
    let vo = head.find("vol").unwrap_or(usize::MAX);
    assert!(
        sh < rp && rp < vo && vo != usize::MAX,
        "the wide header keeps all three parts in order:\n{head}"
    );
}

#[test]
fn filter_narrows_the_list_without_losing_the_status_count() {
    let mut a = populated("filter");
    a.filter = "beta".into();
    a.rebuild_rows();
    let s = render(&mut a, 100, 24);
    assert!(
        s.contains("Second Song"),
        "matching row should show:\n{}",
        s.dump()
    );
    // The now playing box still names the loaded track while the list is
    // filtered, so the hidden-row check counts how often it appears: once in
    // the box, never as a list row.
    assert_eq!(
        s.lines.iter().filter(|l| l.contains("First Song")).count(),
        1,
        "non-matching rows must be hidden:\n{}",
        s.dump()
    );
}

#[test]
fn tabs_are_visible_and_switchable() {
    let mut a = populated("tabs");
    a.tab = Tab::Playlists;
    let s = render(&mut a, 100, 24);
    assert!(
        s.contains("playlists"),
        "the tab bar should name the tabs:\n{}",
        s.dump()
    );
    assert!(
        s.contains("Mix"),
        "the saved playlist should be listed:\n{}",
        s.dump()
    );
}

#[test]
fn volume_and_repeat_state_are_reported() {
    let mut a = populated("state");
    a.set_volume(0.5);
    a.set_repeat(music_player::playlist::RepeatMode::All);
    a.set_shuffle(true);
    let s = render(&mut a, 110, 24);
    let text = s.lines.join("\n");
    assert!(
        text.contains("50%") || text.contains("50 %"),
        "volume should be readable:\n{text}"
    );
    assert!(
        text.contains("all"),
        "repeat mode should be readable:\n{text}"
    );
}

#[test]
fn long_titles_are_truncated_not_wrapped_over_the_row() {
    let dir = helpers::fixture("long");
    let mut a = app("long");
    a.playlist.add(track(
        &dir,
        "long.mp3",
        "A really long song title that will not fit on one line at all",
        "An artist with a fairly long name too",
        120,
    ));
    a.queue.note_added();
    a.rebuild_rows();
    let s = render(&mut a, 60, 20);
    // The title is cut to the column width, so it cannot spill onto a second
    // row: the box head and the table row each appear exactly once.
    let hits: Vec<&String> = s
        .lines
        .iter()
        .filter(|l| l.contains("really long"))
        .collect();
    assert_eq!(
        hits.len(),
        2,
        "a long title must stay on a single row (box head + table row):\n{}",
        s.dump()
    );
    for l in &s.lines {
        assert!(
            l.chars().count() <= 60,
            "nothing may be drawn wider than the terminal ({} chars): {l:?}\n{}",
            l.chars().count(),
            s.dump()
        );
    }
}

#[test]
fn selecting_an_already_visible_row_leaves_the_view_alone() {
    // Regression: the table state was rebuilt every frame at offset 0, so
    // ratatui re-scrolled from the top on every draw and pinned the selected
    // row to the bottom of the window. Wheel-scrolling to a middle row and
    // clicking it made the whole view jump.
    let mut a = populated("view-still");
    let dir = helpers::fixture("view-still");
    for i in 0..60 {
        a.playlist.add(track(
            &dir,
            &format!("t{i:03}.mp3"),
            &format!("Song {i}"),
            "Artist",
            60,
        ));
    }
    a.rebuild_rows();

    // Wheel down until row 50 is on screen: the first draw scrolls the bare
    // minimum to bring it into view.
    a.track_state.select(Some(50));
    render(&mut a, 100, 30);
    let scrolled = a.track_offset;
    assert!(scrolled > 0, "row 50 should have needed scrolling to");

    // A click on a row that is already visible must not move the view.
    a.track_state.select(Some(45));
    render(&mut a, 100, 30);
    assert_eq!(
        a.track_offset, scrolled,
        "a mid-list selection must leave the scroll where the user put it"
    );
}

#[test]
fn the_playlists_list_keeps_its_scroll_too() {
    let mut a = app("playlist-scroll");
    a.tab = Tab::Playlists;
    // The tab renders its cached metadata rows, one per saved playlist.
    for i in 0..40 {
        a.playlist_meta
            .push((format!("pl{i:02}"), 3, std::time::Duration::from_secs(60)));
    }
    a.playlists_state.select(Some(35));
    render(&mut a, 100, 30);
    let scrolled = a.playlist_offset;
    assert!(scrolled > 0, "row 35 should have needed scrolling to");

    a.playlists_state.select(Some(30));
    render(&mut a, 100, 30);
    assert_eq!(a.playlist_offset, scrolled);
}

#[test]
fn columns_default_to_the_classic_four_and_can_be_added() {
    let mut a = populated("cols-default");
    let s = render(&mut a, 100, 24);
    for h in ["#", "TITLE", "ARTIST", "LENGTH"] {
        assert!(s.contains(h), "{h} should show by default:\n{}", s.dump());
    }
    for h in ["FORMAT", "YEAR", "ALBUM"] {
        assert!(!s.contains(h), "{h} should be hidden by default");
    }

    a.cols.format = true;
    a.cols.year = true;
    a.cols.album = true;
    let s = render(&mut a, 100, 24);
    for h in ["FORMAT", "YEAR", "ALBUM"] {
        assert!(s.contains(h), "{h} should show once enabled:\n{}", s.dump());
    }

    a.cols.album = false;
    let s = render(&mut a, 100, 24);
    assert!(!s.contains("ALBUM"), "hiding a column removes its header");
    assert!(s.contains("TITLE"), "the rest survive");
}

const BLOCKS: &str = "▁▂▃▄▅▆▇█";

#[test]
fn the_header_equalizer_shows_only_in_clear_space_while_playing() {
    let mut a = populated("viz");
    a.audio.set_playing_index(0);

    // Wide terminal: the middle of the top line is clear, so the wave shows.
    let s = render(&mut a, 100, 24);
    let top = s.dump().lines().next().unwrap().to_string();
    assert!(
        top.chars().any(|c| BLOCKS.contains(c)),
        "playing should animate the header:\n{top}"
    );

    // Narrow: the tab titles own the middle, so the wave disappears.
    let s = render(&mut a, 40, 24);
    let top = s.dump().lines().next().unwrap().to_string();
    assert!(
        !top.chars().any(|c| BLOCKS.contains(c)),
        "overlap with text means vanish: {top}"
    );

    // Paused: nothing is playing, nothing reacts.
    a.audio.pause();
    let s = render(&mut a, 100, 24);
    let top = s.dump().lines().next().unwrap().to_string();
    assert!(
        !top.chars().any(|c| BLOCKS.contains(c)),
        "paused means no animation: {top}"
    );
}

#[test]
fn loading_overlay_names_the_phase() {
    let mut a = app("loading-overlay");
    a.loading = Some("Scanning /music".into());
    let buf = render(&mut a, 80, 24);
    assert!(buf.contains("Scanning /music"));
    // The spinner actually spins: one braille pattern on the message line.
    assert!(
        buf.lines
            .iter()
            .any(|l| l.chars().any(|c| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(c))),
        "a loading screen without a spinner is just text"
    );
}

#[test]
fn loading_overlay_shows_metadata_progress() {
    let mut a = app("loading-probe");
    a.probe_queue = Some(music_player::app::ProbeQueue {
        cursor: 3,
        total: 10,
        updated: 1,
        start: std::time::Instant::now(),
        to_browse: false,
        snapshot: std::sync::Arc::new(vec![]),
    });
    let buf = render(&mut a, 80, 24);
    assert!(buf.contains("Reading titles & tags… 3/10"));
}

/// A fullwidth title used to undercount its width, so the now-playing stats
/// block was padded past the panel's right edge and clipped off the line.
#[test]
fn fullwidth_titles_keep_the_now_playing_stats_on_the_line() {
    let mut a = populated("fullwidth-now");
    {
        let t = &mut a.playlist.tracks[0];
        t.title = Some("・－・・ －－－ ・・・－ ・".into());
        t.artist = Some("Alpha".into());
        t.sample_rate = Some(44_100);
        t.file_size = Some(296_000_000);
        t.set_duration(Some(std::time::Duration::from_secs(296)));
    }
    a.audio.set_playing_index(0);
    let screen = render(&mut a, 100, 24);
    assert!(screen.contains("44.1kHz"), "{}", screen.dump());
    assert!(
        screen.contains("282.3M"),
        "the stats tail was padded off the edge: {}",
        screen.dump()
    );
}

/// Drive a delete the way a user does - select the row, `x`, confirm with `y` -
/// and check the panel itself, not the status line that names what happened.
#[test]
fn a_deleted_playlist_disappears_from_the_panel() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);

    let dir = helpers::fixture("delete-refresh");
    let store = music_player::storage::Store::open_at(dir.join("cfg")).unwrap();
    for n in ["Alpha", "Beta"] {
        store
            .save(&music_player::playlist::Playlist::new(n))
            .unwrap();
    }
    let mut a = App::new(store, 1, false, 3, 10);
    a.refresh_playlists();
    a.tab = Tab::Playlists;
    a.playlists_state.select(Some(0));

    let before = render(&mut a, 100, 24);
    assert!(before.contains("Alpha"), "precondition: both rows drawn");

    a.on_key(key(KeyCode::Char('x')));
    a.on_key(key(KeyCode::Char('y')));

    // Only the panel rows: line 23 is the footer, which legitimately says
    // "Deleted playlist Alpha".
    let after = render(&mut a, 100, 24);
    let panel: Vec<&String> = after.lines.iter().take(22).collect();
    let gone = panel.iter().any(|l| l.contains("Alpha"));
    assert!(!gone, "the deleted row is still drawn:\n{}", after.dump());
    assert!(
        after.contains("Beta"),
        "the survivor must stay:\n{}",
        after.dump()
    );
}

/// Deleting the playlist that is playing, or the one being browsed, takes both
/// pieces of state down with it; neither may leave a ghost row behind.
#[test]
fn deleting_the_active_or_browsed_playlist_refreshes_the_panel() {
    let build = |tag: &str| {
        let dir = helpers::fixture(tag);
        let store = music_player::storage::Store::open_at(dir.join("cfg")).unwrap();
        for n in ["Alpha", "Beta"] {
            let mut pl = music_player::playlist::Playlist::new(n);
            pl.tracks
                .push(Track::new(std::path::Path::new(&format!("/{n}.mp3"))));
            store.save(&pl).unwrap();
        }
        let mut a = App::new(store, 1, false, 3, 10);
        a.refresh_playlists();
        a.tab = Tab::Playlists;
        a
    };

    // Deleting the playlist that is currently loaded.
    let mut a = build("delete-active");
    a.active = "Alpha".into();
    a.playlist = a.store.load("Alpha").unwrap();
    a.queue.set_len(a.playlist.len());
    a.delete_playlist("Alpha");
    let s = render(&mut a, 100, 24);
    let rows: Vec<&String> = s.lines.iter().take(22).collect();
    assert!(
        !rows.iter().any(|l| l.contains("Alpha")),
        "ghost row after deleting the active playlist:\n{}",
        s.dump()
    );

    // Deleting the playlist currently being browsed.
    let mut b = build("delete-browsed");
    b.browse_playlist("Alpha");
    b.tab = Tab::Playlists;
    b.delete_playlist("Alpha");
    let s = render(&mut b, 100, 24);
    let rows: Vec<&String> = s.lines.iter().take(22).collect();
    assert!(
        !rows.iter().any(|l| l.contains("Alpha")),
        "ghost row after deleting the browsed playlist:\n{}",
        s.dump()
    );
}

/// A scrolled list keeps its offset between frames (`playlist_offset`). Deleting
/// a row must not leave the view pointing past the end of the shrunken list.
#[test]
fn deleting_from_a_scrolled_playlist_list_refreshes_the_panel() {
    let dir = helpers::fixture("delete-scrolled");
    let store = music_player::storage::Store::open_at(dir.join("cfg")).unwrap();
    for n in ["a1", "a2", "a3", "a4", "a5", "a6"] {
        store
            .save(&music_player::playlist::Playlist::new(n))
            .unwrap();
    }
    let mut a = App::new(store, 1, false, 3, 6);
    a.refresh_playlists();
    a.tab = Tab::Playlists;
    // Scroll to the bottom so the offset is well past zero. The screen is
    // tall enough that the whole remaining list fits after the delete, which
    // is what "the neighbours stay" is about.
    a.playlists_state.select(Some(5));
    let scrolled = render(&mut a, 100, 12);
    assert!(
        a.playlist_offset > 0,
        "setup should have scrolled: {}",
        scrolled.dump()
    );

    a.delete_playlist("a3");

    let after = render(&mut a, 100, 12);
    // Everything but the status line: that one legitimately echoes the name.
    let rows: Vec<&String> = after.lines.iter().take(11).collect();
    assert!(
        !rows.iter().any(|l| l.contains("a3")),
        "ghost row after deleting from a scrolled list:\n{}",
        after.dump()
    );
    // The panel is scrolled, so the tail of the five is what stays on screen.
    assert!(
        after.contains("playlists (5)"),
        "the count should drop:\n{}",
        after.dump()
    );
    assert!(
        after.contains("a4") && after.contains("a6"),
        "the neighbours stay:\n{}",
        after.dump()
    );
}

/// Removing a track must also update the track count the Playlists panel shows
/// for that playlist, not just the row itself.
#[test]
fn removing_a_track_updates_the_count_in_the_panel() {
    let dir = helpers::fixture("remove-track-count");
    let store = music_player::storage::Store::open_at(dir.join("cfg")).unwrap();
    let mut pl = music_player::playlist::Playlist::new("Mix");
    for i in 0..3 {
        pl.tracks
            .push(Track::new(std::path::Path::new(&format!("/t{i}.mp3"))));
    }
    store.save(&pl).unwrap();

    let mut a = App::new(store, 1, false, 3, 10);
    a.refresh_playlists();
    a.active = "Mix".into();
    a.playlist = a.store.load("Mix").unwrap();
    a.queue.set_len(a.playlist.len());
    a.rebuild_rows();
    a.tab = Tab::Playlists;

    let before = render(&mut a, 100, 24);
    assert!(
        before.contains("   3 track(s)"),
        "precondition:\n{}",
        before.dump()
    );

    a.tab = Tab::Tracks;
    a.track_state.select(Some(1));
    a.remove_track(1, true);

    a.tab = Tab::Playlists;
    let after = render(&mut a, 100, 24);
    assert!(
        after.contains("   2 track(s)"),
        "the panel still shows the old count:\n{}",
        after.dump()
    );
}

/// A live station shows its own name in the list and says LIVE in Now
/// Playing; whatever metadata the stream would publish belongs to that box
/// only, never to the list entry.
#[test]
fn a_stream_shows_live_and_keeps_its_station_name() {
    let mut a = app("radio-render");
    let mut t = Track::new("http://radio.example/live");
    t.title = Some("Station Nine".into());
    a.playlist.add(t);
    a.queue.note_added();
    a.rebuild_rows();
    a.audio.set_playing_index(0);

    a.tab = Tab::Tracks;
    let list = render(&mut a, 100, 24);
    assert!(list.contains("Station Nine"), "{}", list.dump());

    a.tab = Tab::NowPlaying;
    let now = render(&mut a, 100, 24);
    assert!(now.contains("LIVE"), "{}", now.dump());
    assert!(
        now.contains("Station Nine"),
        "the station's own name stands in until the stream speaks"
    );
}

#[test]
fn the_silent_notice_steps_out_of_the_way_while_playing() {
    // A headless host runs on the simulated transport. The notice says so at
    // idle, but a box sitting over the list for the whole session would hide
    // the very tracks it is meant to sit beside: once something plays, the
    // moving position bar is the signal.
    let mut a = populated("list");
    // The forced-silent test host starts with an "audio unavailable" error,
    // which the event loop clears after 8 seconds; what remains is the grey
    // notice. Settle directly into that steady state instead of waiting it
    // out. A host with a live device never shows the notice at all.
    if !a.audio.audio_dead() {
        return;
    }
    a.error = None;
    a.shown_error = None;

    let idle = render(&mut a, 100, 24);
    assert!(
        idle.contains("no audio device"),
        "idle carries the notice:\n{}",
        idle.dump()
    );

    a.audio.set_playing_index(0);
    let playing = render(&mut a, 100, 24);
    assert!(
        !playing.contains("no audio device"),
        "playing must not cover the list:\n{}",
        playing.dump()
    );
}

#[test]
fn a_grouped_list_keeps_its_first_separator_at_the_top() {
    let mut a = populated("group-scroll");
    a.set_grouping(GroupBy::Artist);
    // Rows: [separator Alpha, First Song, separator Beta, Second Song,
    // separator Gamma, Third Song]. The selection sits on the first track
    // while the persisted offset has scrolled past the separator above it:
    // the offset rule must pull the window back up, or the separator stays
    // clipped off the top for good (it can never be selected, so nothing
    // else would ever scroll it back into view).
    a.track_state.select(Some(1));
    a.track_offset = 1;
    let s = render(&mut a, 90, 16);
    let header_row = s
        .lines
        .iter()
        .position(|l| l.contains("TITLE"))
        .expect("the column header is drawn");
    assert!(
        s.lines[header_row + 1].contains("▍ Alpha"),
        "the first separator must sit right below the column header, screen was:\n{}",
        s.dump()
    );
}

#[test]
fn the_now_playing_tab_draws_group_separators() {
    let mut a = populated("now-group-draw");
    a.set_grouping(GroupBy::Artist);
    a.tab = Tab::NowPlaying;
    let s = render(&mut a, 90, 16);
    for label in ["▍ Alpha", "▍ Beta", "▍ Gamma"] {
        assert!(
            s.contains(label),
            "missing {label}, screen was:\n{}",
            s.dump()
        );
    }
}

/// A station states its rate, bitrate and channels when it opens, and they
/// ride in the slot the file stats use: the same right-aligned detail beside
/// the song, reading the same way.
#[test]
fn a_station_states_its_rate_bitrate_and_channels() {
    let mut a = app("broadcast-render");
    let mut t = Track::new("https://radio.example/live");
    t.title = Some("Station Nine".into());
    a.playlist.add(t);
    a.queue.note_added();
    a.rebuild_rows();
    a.audio.set_playing_index(0);
    a.audio.note_broadcast(Broadcast {
        bitrate_kbps: Some(192),
        sample_rate: Some(44100),
        channels: Some(2),
    });

    a.tab = Tab::NowPlaying;
    let now = render(&mut a, 100, 24);
    let text = now.dump();
    for wanted in ["44.1kHz", "192kbps", "stereo"] {
        assert!(
            now.contains(wanted),
            "{wanted} is missing from Now Playing:\n{text}"
        );
    }
    // The numbers belong to the station now playing, never to the list entry:
    // the row keeps the name it was added under.
    a.tab = Tab::Tracks;
    let list = render(&mut a, 100, 24);
    let row = list
        .lines
        .iter()
        .find(|l| l.contains("Unknown artist"))
        .expect("the station's row is drawn");
    assert!(
        !row.contains("kbps") && !row.contains("kHz"),
        "the row must keep showing the station, not its broadcast:\n{}",
        list.dump()
    );
}

/// A station that says nothing about its broadcast gets no numbers rather
/// than a row of blanks, and a channel count nobody uses keeps its number.
#[test]
fn a_quiet_station_shows_no_numbers_and_unusual_channels_keep_their_count() {
    let mut a = app("quiet-broadcast");
    let mut t = Track::new("https://radio.example/live");
    t.title = Some("Station Nine".into());
    a.playlist.add(t);
    a.queue.note_added();
    a.rebuild_rows();
    a.audio.set_playing_index(0);

    a.tab = Tab::NowPlaying;
    let quiet = render(&mut a, 100, 24);
    assert!(
        !quiet.contains("kbps") && !quiet.contains("kHz"),
        "a station that stated nothing must not invent numbers:\n{}",
        quiet.dump()
    );

    let mono = music_player::ui::stream_stats(&Broadcast {
        bitrate_kbps: Some(64),
        sample_rate: Some(22050),
        channels: Some(1),
    });
    assert_eq!(
        mono,
        // 22.05 kHz is not a round tenth of a kHz, so the rate keeps its Hz.
        vec!["22050Hz".to_string(), "64kbps".into(), "mono".into()]
    );

    let unusual = music_player::ui::stream_stats(&Broadcast {
        bitrate_kbps: None,
        sample_rate: None,
        channels: Some(6),
    });
    assert_eq!(unusual, vec!["6 channels".to_string()]);

    assert!(
        music_player::ui::stream_stats(&Broadcast::default()).is_empty(),
        "a station that stated nothing contributes nothing"
    );
}
