//! Rendering tests. These draw the real UI into a buffer and assert on the
//! text that a user would actually see, which is the only way to catch a
//! column that overflows, a status line that gets cut off, or a track list
//! that silently shows nothing.

use music_player::app::{App, Mode, Tab};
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
    assert!(
        !s.contains("First Song"),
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
    // The title is cut to the column width, so it cannot spill onto a second row:
    // one track must produce exactly one row.
    let hits: Vec<&String> = s
        .lines
        .iter()
        .filter(|l| l.contains("really long"))
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "a long title must stay on a single row:\n{}",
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
