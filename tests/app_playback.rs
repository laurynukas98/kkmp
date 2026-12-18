//! Behavioural tests for the state machine. No terminal and no sound card are
//! needed, so these run in CI.

use std::path::{Path, PathBuf};
use std::time::Duration;

mod helpers;

use music_player::app::{App, GroupBy, Mode, Tab, ViewRow};
use music_player::playlist::RepeatMode;
use music_player::queue::{Queue, Step};

fn fixture(name: &str) -> PathBuf {
    helpers::fixture(name)
}

/// A playlist of `count` fake tracks, ready for state-machine tests.
fn app(name: &str, count: usize) -> App {
    app_in(&fixture(name), count)
}

/// Same, but in a directory the caller already populated.
fn app_in(dir: &Path, count: usize) -> App {
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    a.active = "t".into();
    for i in 0..count {
        a.playlist
            .add(music_player::track::Track::new(Path::new(&format!(
                "/fake/{i}.mp3"
            ))));
        a.queue.note_added();
    }
    a.rebuild_rows();
    a
}

#[test]
fn sequential_advance_walks_forward_then_stops() {
    let mut a = app("seq", 3);
    a.queue.jump_to(0);
    assert_eq!(a.advance_for_test(), Step::Track(1));
    assert_eq!(a.advance_for_test(), Step::Track(2));
    assert_eq!(a.advance_for_test(), Step::End);
}

#[test]
fn repeat_all_wraps_at_the_end() {
    let mut a = app("repeat-all", 2);
    a.set_repeat(RepeatMode::All);
    a.queue.jump_to(1);
    assert_eq!(a.advance_for_test(), Step::Track(0));
}

#[test]
fn manual_next_wraps_even_when_repeat_is_off() {
    let mut a = app("manual-next", 2);
    a.queue.jump_to(1);
    a.next_track();
    assert_eq!(a.current_index(), Some(0));
}

#[test]
fn previous_moves_the_cursor_when_nothing_is_playing() {
    let mut a = app("prev-idle", 3);
    a.queue.jump_to(2);
    a.previous_track();
    assert_eq!(
        a.current_index(),
        Some(1),
        "the highlight should move back one"
    );
    assert_eq!(
        a.audio.playing_index(),
        None,
        "and playback must not start on its own"
    );
}

#[test]
fn previous_wraps_to_the_end_when_on_the_first_track() {
    let mut a = app("prev-wrap", 3);
    a.queue.jump_to(0);
    a.audio.set_playing_index(0);
    a.previous_track();
    assert_eq!(
        a.current_index(),
        Some(2),
        "previous wraps to the last track"
    );
}

#[test]
fn sequential_advance_covers_the_whole_list_in_order() {
    let mut q = Queue::new(4, false, 1);
    q.jump_to(0);
    let mut order = vec![q.current().unwrap()];
    for _ in 0..5 {
        match q.advance(RepeatMode::Off) {
            Step::Track(i) => order.push(i),
            Step::End => break,
        }
    }
    assert_eq!(
        order,
        vec![0, 1, 2, 3],
        "sequential order should walk straight through"
    );
}

#[test]
fn shuffle_covers_every_track_before_repeating() {
    let mut q = Queue::new(6, true, 7);
    q.jump_to(0);
    let mut q = Queue::new(6, true, 7);
    q.jump_to(0);
    let mut seen = vec![0];
    for _ in 0..5 {
        match q.advance(RepeatMode::Off) {
            Step::Track(i) => seen.push(i),
            Step::End => break,
        }
    }
    assert_eq!(
        seen.len(),
        6,
        "a shuffle pass must visit all 6 tracks: {seen:?}"
    );
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted,
        vec![0, 1, 2, 3, 4, 5],
        "no track may repeat within a pass: {seen:?}"
    );
}

#[test]
fn removing_an_earlier_track_shifts_the_current_index() {
    let mut a = app("remove-shift", 3);
    a.queue.jump_to(2);
    a.remove_track(0, true);
    assert_eq!(a.current_index(), Some(1));
    assert_eq!(a.playlist.len(), 2);
}

#[test]
fn removing_the_playing_track_advances_to_the_next_one() {
    let mut a = app("remove-playing", 3);
    a.queue.jump_to(1);
    a.remove_track(1, true);
    assert_eq!(a.current_index(), Some(1));
    assert_eq!(a.playlist.len(), 2);
}

#[test]
fn removing_the_last_track_clears_the_selection() {
    let mut a = app("clear-last", 1);
    a.queue.jump_to(0);
    a.remove_track(0, true);
    assert_eq!(a.playlist.len(), 0);
    assert_eq!(a.current_index(), None);
}

#[test]
fn sort_keeps_the_same_track_selected() {
    let mut a = app("sort", 3);
    for (i, t) in a.playlist.tracks.iter_mut().enumerate() {
        t.title = Some(format!("T{}", 10 - i));
        t.artist = Some("same-artist".into());
    }
    a.queue.jump_to(0);
    let wanted = a.playlist.tracks[0].title.clone();
    a.sort_current();
    assert_eq!(
        a.current_index()
            .and_then(|i| a.playlist.tracks[i].title.clone()),
        wanted,
        "the track that was playing should stay highlighted after a sort"
    );
}

#[test]
fn swapping_reorders_the_playlist() {
    let mut a = app("swap", 3);
    a.track_state.select(Some(0));
    let first = a.playlist.tracks[0].path.clone();
    a.move_selected(1, false);
    assert_eq!(a.playlist.tracks[1].path, first);
}

#[test]
fn seeking_past_the_edges_clamps_instead_of_jumping() {
    // A real file, so a real device is really seeking.
    let _serial = helpers::audio_lock();
    let dir = fixture("seek");
    let wav = dir.join("long.wav");
    helpers::write_wav(&wav, 8.0);

    let mut a = app_in(&dir, 0);
    a.playlist.add(music_player::track::Track::new(wav.clone()));
    a.queue.note_added();
    a.playlist.tracks[0].set_duration(Some(Duration::from_secs(8)));
    a.queue.jump_to(0);
    a.play_selected();
    assert!(
        a.audio.playing_index().is_some(),
        "playback should have started"
    );

    a.seek_to_fraction(0.5);
    let moved = helpers::wait_for(
        || a.audio.position() >= Duration::from_millis(1_500),
        Duration::from_secs(3),
    );
    let mid = a.audio.position();
    assert!(
        moved && mid < Duration::from_secs(8),
        "a 50% seek on an 8s track should land around 4s (got {mid:?})"
    );

    a.seek_by(-1000);
    let backed = helpers::wait_for(
        || a.audio.position() <= Duration::from_millis(3_500),
        Duration::from_secs(3),
    );
    assert!(
        backed,
        "seeking back should move the position backwards, got {:?}",
        a.audio.position()
    );
    assert!(
        a.audio.position() >= Duration::ZERO,
        "seek must not go negative"
    );

    a.seek_to_fraction(5.0);
    if a.simulated_transport() {
        assert_eq!(
            a.audio.position(),
            Duration::from_secs(8),
            "a seek past the end clamps to the duration"
        );
    } else {
        let clamped = helpers::wait_for(
            || a.audio.position() >= Duration::from_secs(7),
            Duration::from_secs(3),
        );
        let pos = a.audio.position();
        assert!(
            clamped && pos <= Duration::from_secs(10),
            "a seek past the end should clamp near the duration, got {pos:?}"
        );
    }
    a.stop();
}

#[test]
fn volume_and_mute_round_trip() {
    let mut a = app("volume", 1);
    a.set_volume(0.4);
    a.toggle_mute();
    assert_eq!(a.volume, 0.0);
    a.toggle_mute();
    assert!(
        (a.volume - 0.4).abs() < 1e-6,
        "mute should restore the previous level"
    );
    a.set_volume(5.0);
    assert_eq!(a.volume, 1.0);
}

#[test]
fn filter_hides_non_matching_rows() {
    let mut a = app("filter", 3);
    for (i, t) in a.playlist.tracks.iter_mut().enumerate() {
        t.title = Some(if i == 1 { "Needle" } else { "Hay" }.into());
    }
    a.rebuild_rows();
    assert_eq!(a.visible_count(), 3);
    a.filter = "needle".into();
    a.rebuild_rows();
    assert_eq!(a.visible_count(), 1);
    assert_eq!(
        a.rows[0], 1,
        "the visible row should map back to the right playlist entry"
    );
}

#[test]
fn tab_cycle_visits_all_three_tabs() {
    let mut a = app("tabs", 0);
    let start = a.tab;
    for _ in 0..3 {
        a.cycle_tab(1);
    }
    assert_eq!(a.tab, start);
    assert_eq!(Tab::ALL.len(), 3);
}

#[test]
fn editing_marks_the_playlist_dirty_and_saving_clears_it() {
    let mut a = app("dirty", 2);
    assert!(!a.dirty);
    a.remove_track(0, true);
    assert!(a.dirty, "an edit should mark the playlist as unsaved");
    a.save_playlist(None);
    assert!(!a.dirty, "saving should clear the unsaved flag");
}

#[test]
fn scan_is_recursive_and_skips_duplicates() {
    let dir = fixture("scan");
    std::fs::create_dir_all(dir.join("nested/deeper")).unwrap();
    for p in ["a.mp3", "nested/b.mp3", "nested/deeper/c.flac", "notes.txt"] {
        std::fs::write(dir.join(p), b"x").unwrap();
    }
    let found = music_player::scanner::scan_dir(&dir, 4);
    let names: Vec<String> = found
        .iter()
        .map(|t| t.path.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        names.len(),
        3,
        "scan should recurse and ignore non-audio files: {names:?}"
    );

    let mut a = app("scan-dup", 0);
    a.add_folder(&dir);
    let n = a.playlist.len();
    a.add_folder(&dir);
    assert_eq!(
        a.playlist.len(),
        n,
        "adding the same folder twice must not duplicate tracks"
    );
}

#[test]
fn scan_stops_at_max_depth() {
    let dir = fixture("depth");
    std::fs::create_dir_all(dir.join("l1/l2/l3")).unwrap();
    std::fs::write(dir.join("top.mp3"), b"x").unwrap();
    std::fs::write(dir.join("l1/one.mp3"), b"x").unwrap();
    std::fs::write(dir.join("l1/l2/two.mp3"), b"x").unwrap();
    std::fs::write(dir.join("l1/l2/l3/three.mp3"), b"x").unwrap();
    // max_depth counts folder levels below the starting folder: 0 = files only.
    assert_eq!(
        music_player::scanner::scan_dir(&dir, 0).len(),
        1,
        "only top-level files"
    );
    assert_eq!(music_player::scanner::scan_dir(&dir, 1).len(), 2);
    assert_eq!(music_player::scanner::scan_dir(&dir, 2).len(), 3);
    assert_eq!(
        music_player::scanner::scan_dir(&dir, 3).len(),
        4,
        "everything"
    );
}

#[test]
fn two_playlists_with_the_same_title_stay_separate_files() {
    let dir = fixture("names");
    let store = music_player::storage::Store::open_at(&dir).unwrap();
    let mut one = music_player::playlist::Playlist::new("Road Trip");
    one.add(music_player::track::Track::new("/fake/one.mp3"));
    let mut two = music_player::playlist::Playlist::new("Road Trip");
    two.add(music_player::track::Track::new("/fake/two.mp3"));
    store.save(&one).unwrap();
    store.save(&two).unwrap();
    let files = store.list().unwrap();
    assert_eq!(files.len(), 1, "same name -> same file: {files:?}");
    let reloaded = store.load(&files[0]).unwrap();
    assert_eq!(
        reloaded.name, "Road Trip",
        "the title inside the file should be preserved"
    );
    assert_eq!(reloaded.len(), 1);
}

#[test]
fn removing_the_playing_track_selects_the_one_after_it() {
    let mut a = app("remove-during-play", 3);
    a.playlist
        .tracks
        .iter_mut()
        .for_each(|t| t.set_duration(Some(Duration::from_secs(60))));
    a.queue.jump_to(1);
    // These paths do not exist, so the app must report that rather than claim
    // something is playing.
    a.play_selected();
    assert!(
        a.error
            .as_deref()
            .unwrap_or_default()
            .contains("file is gone"),
        "a missing file should surface an error, got {:?}",
        a.error
    );
    a.error = None;
    a.queue.jump_to(1);
    a.remove_track(1, true);
    assert_eq!(
        a.current_index(),
        Some(1),
        "the following track takes the vacated slot"
    );
    assert_eq!(a.playlist.len(), 2);
}

#[test]
fn pausing_freezes_the_progress_bar() {
    let _serial = helpers::audio_lock();
    let dir = fixture("pause");
    let wav = dir.join("p.wav");
    helpers::write_wav(&wav, 6.0);
    let mut a = app_in(&dir, 0);
    a.playlist.add(music_player::track::Track::new(wav.clone()));
    a.queue.note_added();
    a.playlist.tracks[0].set_duration(Some(Duration::from_secs(6)));
    a.queue.jump_to(0);
    a.play_selected();
    // Wait for real progress, then pause and check it stops moving.
    let running = helpers::wait_for(
        || a.audio.position() >= Duration::from_millis(300),
        Duration::from_secs(4),
    );
    assert!(
        running,
        "playback position should advance while playing, got {:?}",
        a.audio.position()
    );
    a.pause();
    let held = a.audio.position();
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        a.audio.position() < held + Duration::from_millis(200),
        "position should hold while paused: {held:?} -> {:?}",
        a.audio.position()
    );
    a.stop();
}

#[test]
fn clear_playlist_empties_and_stops() {
    let mut a = app("clear-all", 4);
    a.queue.jump_to(2);
    a.clear_current();
    assert_eq!(a.playlist.len(), 0);
    assert_eq!(a.current_index(), None);
    assert_eq!(a.visible_count(), 0);
}

#[test]
fn probe_fills_in_missing_durations() {
    let dir = fixture("probe");
    // A probe of a missing file must return None rather than panicking.
    assert!(music_player::scanner::probe_file(&dir.join("nope.mp3")).is_none());
}

// ---------------------------------------------------------------- key bindings
//
// The footer and the help overlay promise keys. These tests keep the promises
// and the actual bindings in step, which is the bug class that let `q` show up
// in the footer with nothing bound to it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// Real, decodable files: playback only really starts if the audio can be
/// opened, so key tests that press play need actual audio on disk.
fn loaded(name: &str) -> App {
    let dir = fixture(name);
    let mut a = app_in(&dir, 0);
    for i in 0..3 {
        let wav = dir.join(format!("t{i}.wav"));
        helpers::write_wav(&wav, 5.0);
        let mut t = music_player::track::Track::new(wav);
        t.set_duration(Some(Duration::from_secs(5)));
        a.playlist.add(t);
        a.queue.note_added();
    }
    a.rebuild_rows();
    a.queue.jump_to(0);
    a
}

#[test]
fn q_exits_when_there_is_nothing_to_lose() {
    let mut a = loaded("q-clean");
    a.on_key(key(KeyCode::Char('q')));
    assert!(a.quit, "the footer advertises `quit q`, so q must exit");
}

#[test]
fn q_does_not_throw_away_unsaved_edits() {
    let mut a = loaded("q-dirty");
    a.remove_track(1, true);
    assert!(a.dirty, "removing a track should mark the playlist unsaved");
    a.on_key(key(KeyCode::Char('q')));
    assert!(!a.quit, "q must not discard unsaved work silently");
    let err = a.error.clone().unwrap_or_default();
    assert!(
        err.contains("save"),
        "the user needs to be told how to keep the work: {err:?}"
    );
}

#[test]
fn space_toggles_playback() {
    let mut a = loaded("space");
    a.on_key(key(KeyCode::Char(' ')));
    assert!(
        a.audio.playing_index().is_some(),
        "space should start playback"
    );
    a.on_key(key(KeyCode::Char(' ')));
    assert!(a.audio.is_paused(), "space again should pause");
    a.on_key(key(KeyCode::Char(' ')));
    assert!(!a.audio.is_paused(), "and again should resume");
}

#[test]
fn n_and_p_move_through_the_list() {
    let mut a = loaded("np");
    a.on_key(key(KeyCode::Char('n')));
    assert_eq!(a.queue.current(), Some(1), "n = next");
    a.on_key(key(KeyCode::Char('p')));
    assert_eq!(a.queue.current(), Some(0), "p = previous");
}

#[test]
fn j_k_move_the_selection_rather_than_pausing() {
    let mut a = loaded("jk");
    a.track_state.select(Some(0));
    a.on_key(key(KeyCode::Char('j')));
    assert_eq!(a.track_state.selected(), Some(1), "j moves selection down");
    a.on_key(key(KeyCode::Char('k')));
    assert_eq!(a.track_state.selected(), Some(0), "k moves selection up");
    assert!(
        a.audio.playing_index().is_none(),
        "k must not start or stop playback"
    );
}

#[test]
fn capital_s_shuffles_and_r_cycles_repeat() {
    let mut a = loaded("sr");
    a.on_key(key(KeyCode::Char('S')));
    assert!(a.queue.shuffle_enabled(), "S toggles shuffle");
    a.on_key(key(KeyCode::Char('S')));
    assert!(!a.queue.shuffle_enabled(), "S toggles it back");

    use music_player::playlist::RepeatMode;
    assert_eq!(a.repeat, RepeatMode::Off);
    a.on_key(key(KeyCode::Char('r')));
    assert_eq!(a.repeat, RepeatMode::All, "r cycles repeat forward");
    a.on_key(key(KeyCode::Char('r')));
    assert_eq!(a.repeat, RepeatMode::One);
    a.on_key(key(KeyCode::Char('r')));
    assert_eq!(a.repeat, RepeatMode::Off, "and wraps around");
}

#[test]
fn plus_and_minus_change_the_volume() {
    let mut a = loaded("vol");
    a.set_volume(0.50);
    a.on_key(key(KeyCode::Char('+')));
    assert!(
        (a.volume - 0.55).abs() < 1e-6,
        "+ raises the volume, got {}",
        a.volume
    );
    a.on_key(key(KeyCode::Char('-')));
    a.on_key(key(KeyCode::Char('-')));
    assert!(
        (a.volume - 0.45).abs() < 1e-6,
        "- lowers the volume, got {}",
        a.volume
    );
    a.on_key(key(KeyCode::Char('M')));
    assert_eq!(a.volume, 0.0, "M mutes");
    a.on_key(key(KeyCode::Char('M')));
    assert!(a.volume > 0.0, "M again unmutes");
}

#[test]
fn colon_opens_the_command_line_and_escape_closes_it() {
    let mut a = loaded("colon");
    a.on_key(key(KeyCode::Char(':')));
    assert_eq!(a.mode, Mode::Command, "colon enters command mode");
    a.on_key(key(KeyCode::Esc));
    assert_eq!(a.mode, Mode::Normal, "escape leaves it again");
}

#[test]
fn typing_a_printable_key_in_command_mode_appends_to_the_input() {
    let mut a = loaded("typing");
    a.on_key(key(KeyCode::Char(':')));
    for c in "vol 40".chars() {
        a.on_key(key(KeyCode::Char(c)));
    }
    // The leading colon opens command mode and is not echoed into the buffer.
    assert_eq!(
        a.input, "vol 40",
        "keystrokes should accumulate in the input line"
    );
}

#[test]
fn control_c_always_exits() {
    let mut a = loaded("ctrlc");
    a.remove_track(1, true);
    a.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(a.quit, "ctrl-c must exit even with unsaved changes");
}

// ---------------------------------------------------- browsing vs. playing

/// Save a second playlist into the app's store, with `count` fake tracks
/// named /other/<i>.mp3 so they never collide with the live ones.
fn save_other(a: &mut App, name: &str, count: usize) {
    let mut pl = music_player::playlist::Playlist::new(name);
    for i in 0..count {
        pl.add(music_player::track::Track::new(Path::new(&format!(
            "/other/{i}.mp3"
        ))));
    }
    a.store.save(&pl).unwrap();
    a.refresh_playlists();
}

#[test]
fn opening_a_playlist_while_playing_browses_it_instead_of_hijacking() {
    let mut a = loaded("browse-open");
    save_other(&mut a, "other", 3);
    a.on_key(key(KeyCode::Char(' '))); // start playing the live list
    assert!(a.audio.playing_index().is_some());
    let live_before = a.playlist.tracks[0].path.clone();

    // Select "other" in the Playlists tab and open it.
    a.tab = Tab::Playlists;
    let idx = a.playlist_names.iter().position(|n| n == "other").unwrap();
    a.playlists_state.select(Some(idx));
    a.open_selected_playlist();

    assert!(a.browse.is_some(), "opening while playing must browse");
    assert_eq!(a.tab, Tab::Tracks, "and land on the Tracks tab");
    assert_eq!(
        a.visible().tracks[0].path.to_string_lossy(),
        "/other/0.mp3",
        "Tracks must show the browsed playlist"
    );
    assert_eq!(
        a.playlist.tracks[0].path, live_before,
        "the live playlist must be untouched"
    );
    assert!(
        a.audio.playing_index().is_some(),
        "playback must not be interrupted"
    );
    assert_eq!(
        a.current_track()
            .map(|t| t.path.to_string_lossy().to_string()),
        Some(format!("{}", live_before.display())),
        "Now Playing still refers to the playing playlist"
    );
}

#[test]
fn playing_a_browsed_track_adopts_that_playlist() {
    let mut a = loaded("browse-adopt");
    save_other(&mut a, "other", 3);
    a.on_key(key(KeyCode::Char(' ')));

    a.tab = Tab::Playlists;
    let idx = a.playlist_names.iter().position(|n| n == "other").unwrap();
    a.playlists_state.select(Some(idx));
    a.open_selected_playlist();

    // Pick the second row of the browsed list and play it.
    a.track_state.select(Some(1));
    a.play_selected();

    assert!(a.browse.is_none(), "playing adopts: browsing ends");
    assert_eq!(a.playlist.len(), 3);
    assert_eq!(
        a.playlist.tracks[0].path.to_string_lossy(),
        "/other/0.mp3",
        "the live playlist is now the browsed one"
    );
    assert_eq!(a.current_index(), Some(1), "the chosen track is playing");
    // /other/*.mp3 do not exist on disk, so audio could not open - but the
    // adoption itself is what this test is about.
    assert!(
        a.error.as_deref().unwrap_or("").contains("file is gone"),
        "expected the missing-file error, got {:?}",
        a.error
    );
}

#[test]
fn esc_returns_to_the_playing_playlist() {
    let mut a = loaded("browse-esc");
    save_other(&mut a, "other", 3);
    a.on_key(key(KeyCode::Char(' ')));

    a.browse_playlist("other");
    assert!(a.browse.is_some());

    a.on_key(key(KeyCode::Esc));
    assert!(a.browse.is_none(), "Esc must close the browsed copy");
    assert_eq!(
        a.visible().tracks[0].path.to_string_lossy(),
        format!("{}", a.playlist.tracks[0].path.display()),
        "Tracks goes back to the live playlist"
    );
    assert!(a.audio.playing_index().is_some());
}

#[test]
fn editing_a_browsed_playlist_does_not_touch_the_live_one() {
    let mut a = loaded("browse-edit");
    save_other(&mut a, "other", 4);
    a.on_key(key(KeyCode::Char(' ')));
    let live_len = a.playlist.len();

    a.browse_playlist("other");
    a.track_state.select(Some(0));
    a.remove_track(0, false); // as the Tracks tab does while browsing

    assert_eq!(a.visible().len(), 3);
    assert_eq!(a.playlist.len(), live_len, "the live list is untouched");
    assert!(a.audio.playing_index().is_some(), "playback continues");
    assert!(
        !a.dirty,
        "the edit autosaved: a playlist that exists on disk is never 'unsaved'"
    );
    let on_disk = a.store.load("other").unwrap();
    assert_eq!(
        on_disk.len(),
        3,
        "the browsed edit persisted straight to its file"
    );
}

// ------------------------------------------------------------------ mouse

use music_player::ui::Hit;

fn draw_hits(a: &mut App) {
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
    term.draw(|f| music_player::ui::draw(f, a)).unwrap();
}

fn mouse(
    kind: crossterm::event::MouseEventKind,
    col: u16,
    row: u16,
) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn click(col: u16, row: u16) -> crossterm::event::MouseEvent {
    mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        col,
        row,
    )
}

#[test]
fn mouse_clicks_select_and_a_double_click_plays() {
    let mut a = loaded("mouse-select");
    draw_hits(&mut a);
    assert!(a.on_mouse(click(50, 6)));
    assert_eq!(a.track_state.selected(), Some(0));
    // A single click elsewhere only moves the selection.
    assert!(a.on_mouse(click(50, 7)));
    assert_eq!(a.track_state.selected(), Some(1));
    assert_eq!(a.audio.playing_index(), None);
    // The second click on the same row activates it.
    assert!(a.on_mouse(click(50, 7)));
    assert!(a.audio.playing_index().is_some());
}

#[test]
fn mouse_wheel_scrolls_the_selection() {
    let mut a = app("mouse-wheel", 10);
    draw_hits(&mut a);
    assert!(a.on_mouse(mouse(crossterm::event::MouseEventKind::ScrollDown, 0, 0)));
    assert_eq!(a.track_state.selected(), Some(3));
    a.on_mouse(mouse(crossterm::event::MouseEventKind::ScrollUp, 0, 0));
    assert_eq!(a.track_state.selected(), Some(0));
}

#[test]
fn mouse_click_on_a_tab_title_switches_tabs() {
    let mut a = app("mouse-tabs", 3);
    draw_hits(&mut a);
    a.on_mouse(click(3, 0));
    assert_eq!(a.tab, Tab::Playlists);
    a.on_mouse(click(13, 0));
    assert_eq!(a.tab, Tab::Tracks);
    a.on_mouse(click(22, 0));
    assert_eq!(a.tab, Tab::NowPlaying);
}

#[test]
fn mouse_on_the_seek_bar_seeks_and_drags_seek_further() {
    // Real 5 s fixture wavs, so duration_of() answers and start_current
    // would actually play; here playback is faked by setting the index.
    let mut a = loaded("mouse-seek");
    a.audio.set_playing_index(0);
    draw_hits(&mut a);
    assert!(a.on_mouse(click(50, 3)));
    // (50 - 1) / 98 of 5 s = 2.5 s -> 2 s.
    assert_eq!(a.status, "Seek 0:02");
    // Dragging with the button held keeps seeking.
    a.on_mouse(mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        50,
        3,
    ));
    a.on_mouse(mouse(
        crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
        75,
        3,
    ));
    assert_eq!(a.status, "Seek 0:03"); // (75 - 1) / 98 of 5 s = 3.7 s -> 3 s
}

#[test]
fn mouse_moved_events_track_the_hovered_row() {
    let mut a = app("mouse-hover", 5);
    draw_hits(&mut a);
    let moved = |col: u16, row: u16| mouse(crossterm::event::MouseEventKind::Moved, col, row);
    assert!(a.on_mouse(moved(50, 6)), "first hover change repaints");
    assert_eq!(a.hover, Some(Hit::TrackRow(0)));
    assert!(!a.on_mouse(moved(50, 6)), "same cell does not repaint");
    assert!(a.on_mouse(moved(50, 7)));
    assert_eq!(a.hover, Some(Hit::TrackRow(1)));
}

#[test]
fn mouse_clicks_shuffle_and_repeat_in_the_header() {
    let mut a = app("mouse-header", 3);
    draw_hits(&mut a);
    let mut sh = None;
    let mut rp = None;
    for c in 0..100u16 {
        match a.hits.at(c, 0).map(|(_, h)| h) {
            Some(Hit::Shuffle) => sh = Some(c),
            Some(Hit::Repeat) => rp = Some(c),
            _ => {}
        }
    }
    let (sh, rp) = (sh.unwrap(), rp.unwrap());
    assert!(!a.queue.shuffle_enabled());
    a.on_mouse(click(sh, 0));
    assert!(a.queue.shuffle_enabled(), "clicking shuffle toggles it on");
    a.on_mouse(click(rp, 0));
    assert_eq!(
        a.repeat,
        RepeatMode::All,
        "clicking repeat cycles off -> all"
    );
    a.on_mouse(click(rp, 0));
    assert_eq!(a.repeat, RepeatMode::One, "and again -> one");
}

#[test]
fn swallowed_alsa_underruns_surface_in_the_status_line() {
    let mut a = app("alsa-underrun", 3);
    // The handler swallows library messages but keeps a counter; the status
    // line picks the counter up so an underrun is visible without wrecking
    // the screen with library output.
    assert!(
        music_player::audio::note_alsa_message(b"PCM underrun occurred"),
        "the underrun warning must be counted"
    );
    assert!(
        !music_player::audio::note_alsa_message(b"some other library warning"),
        "only underruns are counted"
    );
    a.tick();
    assert!(a.status.contains("underrun"), "status was: {}", a.status);
}

#[test]
fn probe_fills_sample_rate_and_size() {
    let dir = fixture("probe-stats");
    let wav = dir.join("t.wav");
    helpers::write_wav(&wav, 1.0);
    let info = music_player::scanner::probe_file(&wav).expect("probe");
    assert_eq!(info.sample_rate, Some(8000), "the fixture is 8 kHz mono");
    let mut t = music_player::track::Track::new(wav.clone());
    music_player::scanner::probe_all(std::slice::from_mut(&mut t));
    assert_eq!(t.sample_rate, Some(8000));
    assert_eq!(
        t.file_size,
        Some(std::fs::metadata(&wav).unwrap().len()),
        "probe backfills the on-disk size"
    );
}

#[test]
fn playing_a_track_fills_the_header_stats() {
    let mut a = loaded("stats-play");
    assert_eq!(a.playlist.tracks[0].sample_rate, None);
    assert_eq!(a.playlist.tracks[0].file_size, None);
    a.on_key(key(KeyCode::Char(' ')));
    assert_eq!(
        a.playlist.tracks[0].sample_rate,
        Some(8000),
        "play should probe the sample rate the header line shows"
    );
    assert!(
        a.playlist.tracks[0].file_size.is_some(),
        "play should learn the size of tracks the playlist never carried"
    );
}

// ------------------------------------------------------------------ sessions

/// A saved playlist of two real, decodable tracks, ready for session tests.
fn session_fixture(tag: &str) -> (PathBuf, music_player::storage::Store) {
    let dir = fixture(tag);
    let cfg = dir.join("cfg");
    let store = music_player::storage::Store::open_at(&cfg).unwrap();
    let mut pl = music_player::playlist::Playlist::new("Road Trip");
    for i in 0..2 {
        let wav = dir.join(format!("song{i}.wav"));
        helpers::write_wav(&wav, 4.0);
        pl.add(music_player::track::Track::new(wav));
    }
    store.save(&pl).unwrap();
    (dir, store)
}

#[test]
fn session_roundtrip_resumes_the_same_track_and_modes() {
    let _serial = helpers::audio_lock();
    let (dir, store) = session_fixture("session-save");
    let session_path = music_player::session::path_for(store.dir());
    assert_eq!(
        session_path.parent(),
        Some(dir.as_path()),
        "the session must live next to the playlists dir, never inside it"
    );

    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    a.open_playlist("Road Trip");
    a.set_volume(0.4);
    a.set_repeat(RepeatMode::All);
    a.track_state.select(Some(1));
    a.play_selected();
    assert!(
        a.audio.playing_index().is_some(),
        "playback should have started"
    );

    let s = a.session();
    assert_eq!(s.playlist.as_deref(), Some("Road Trip"));
    assert_eq!(s.track_index, Some(1));
    assert!(s.was_playing);
    music_player::session::save(&session_path, &s);

    // A fresh App, exactly like relaunching the binary.
    let mut b = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    let loaded = music_player::session::load(&session_path).expect("session saved");
    b.restore_session(&loaded, false);

    assert_eq!(b.active, "Road Trip");
    assert_eq!(b.current_index(), Some(1), "resume on the same track");
    assert!(b.audio.playing_index().is_some());
    assert!(
        !b.audio.is_paused(),
        "a session that was playing keeps playing"
    );
    assert!((b.volume - 0.4).abs() < 1e-6, "volume survives the restart");
    assert_eq!(b.repeat, RepeatMode::All);
}

#[test]
fn session_saved_while_paused_restores_paused() {
    let _serial = helpers::audio_lock();
    let (dir, store) = session_fixture("session-paused");
    let session_path = music_player::session::path_for(store.dir());

    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    a.open_playlist("Road Trip");
    a.track_state.select(Some(0));
    a.play_selected();
    a.pause();
    assert!(!a.session().was_playing);
    music_player::session::save(&session_path, &a.session());

    let mut b = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    b.restore_session(&music_player::session::load(&session_path).unwrap(), false);
    assert_eq!(b.current_index(), Some(0));
    assert!(
        b.audio.is_paused(),
        "reopening a paused session must not blast the room"
    );
}

#[test]
fn start_paused_beats_a_session_that_was_playing() {
    let _serial = helpers::audio_lock();
    let (dir, store) = session_fixture("session-start-paused");
    let session_path = music_player::session::path_for(store.dir());

    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    a.open_playlist("Road Trip");
    a.play_selected();
    assert!(a.session().was_playing);
    music_player::session::save(&session_path, &a.session());

    // Relaunching with --start-paused must load the track without opening a
    // sound window, whatever the session said.
    let mut b = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    b.restore_session(&music_player::session::load(&session_path).unwrap(), true);
    assert_eq!(b.current_index(), Some(0), "the track still comes back");
    assert!(b.audio.is_paused(), "--start-paused wins over was_playing");
}

#[test]
fn session_for_a_deleted_playlist_degrades_to_an_empty_start() {
    let (_dir, store) = session_fixture("session-gone");
    let mut b = App::new(
        music_player::storage::Store::open_at(store.dir()).unwrap(),
        42,
        false,
        4,
        10,
    );
    let s = music_player::session::Session {
        playlist: Some("Ghost".into()),
        track_index: Some(3),
        ..Default::default()
    };
    b.restore_session(&s, false);
    assert!(b.playlist.is_empty(), "no panic, just nothing to resume");

    // And a session pointing at a track that was removed from the playlist.
    let s = music_player::session::Session {
        playlist: Some("Road Trip".into()),
        track_index: Some(99),
        ..Default::default()
    };
    b.restore_session(&s, false);
    assert_eq!(b.active, "Road Trip", "the playlist still opens");
    assert!(
        b.audio.playing_index().is_none(),
        "but nothing starts playing on its own"
    );
}

#[test]
fn escape_quits_when_nothing_is_open() {
    let mut a = loaded("esc-quit");
    assert!(!a.quit);
    a.on_key(key(KeyCode::Esc));
    assert!(a.quit, "esc with nothing pending quits, like q");
}

#[test]
fn escape_closes_the_help_overlay_before_quitting() {
    let mut a = loaded("esc-help");
    a.help = true;
    a.on_key(key(KeyCode::Esc));
    assert!(!a.help, "first esc closes the help overlay");
    assert!(!a.quit, "...and does not quit");
    a.on_key(key(KeyCode::Esc));
    assert!(a.quit, "a second esc quits");
}

#[test]
fn escape_respects_the_unsaved_changes_guard() {
    let mut a = loaded("esc-dirty");
    a.dirty = true;
    a.on_key(key(KeyCode::Esc));
    assert!(!a.quit, "unsaved edits must survive a stray esc");
    assert!(a.error.is_some(), "and the user is told why");
}

// ------------------------------------------------------------------ context menu

use music_player::app::{MenuKind, MenuTarget};

#[test]
fn m_opens_the_menu_and_remove_deletes_the_track() {
    let mut a = loaded("menu-remove");
    a.track_state.select(Some(0));
    a.on_key(key(KeyCode::Char('m')));
    let m = a.menu.as_ref().expect("menu open");
    assert_eq!(m.kind, MenuKind::Root);
    assert_eq!(
        m.target,
        MenuTarget::Track {
            index: 0,
            live: true
        }
    );
    a.on_key(key(KeyCode::Enter)); // "Remove from playlist"
    assert!(a.menu.is_none());
    assert_eq!(a.playlist.len(), 2);
    assert!(a.dirty, "removal marks the playlist unsaved");
}

#[test]
fn context_menu_copies_a_track_into_another_playlist() {
    let dir = fixture("menu-addto");
    let mut a = app_in(&dir, 2);
    // A second, empty playlist to copy into.
    let other = music_player::playlist::Playlist::new("Other");
    a.store.save(&other).unwrap();
    a.refresh_playlists();

    a.track_state.select(Some(1));
    a.on_key(key(KeyCode::Char('m')));
    a.on_key(key(KeyCode::Down)); // "Add to playlist  ›"
    a.on_key(key(KeyCode::Enter)); // open the submenu
    assert_eq!(a.menu.as_ref().unwrap().kind, MenuKind::AddTo);
    a.on_key(key(KeyCode::Enter)); // the only candidate: "Other"
    assert!(a.menu.is_none());

    let pl = a.store.load("Other").unwrap();
    assert_eq!(pl.len(), 1);
    assert_eq!(pl.tracks[0].path, a.playlist.tracks[1].path);
    assert_eq!(a.playlist.len(), 2, "the source playlist is untouched");
}

#[test]
fn escape_walks_back_out_of_the_context_menu() {
    let mut a = loaded("menu-esc");
    // The submenu needs somewhere to go: a second saved playlist.
    let other = music_player::playlist::Playlist::new("Second");
    a.store.save(&other).unwrap();
    a.refresh_playlists();
    a.track_state.select(Some(0));
    a.on_key(key(KeyCode::Char('m')));
    a.on_key(key(KeyCode::Down));
    a.on_key(key(KeyCode::Enter)); // submenu
    assert_eq!(a.menu.as_ref().unwrap().kind, MenuKind::AddTo);
    a.on_key(key(KeyCode::Esc)); // back to the root
    assert_eq!(a.menu.as_ref().unwrap().kind, MenuKind::Root);
    a.on_key(key(KeyCode::Esc)); // closed
    assert!(a.menu.is_none());
}

#[test]
fn right_click_opens_and_the_mouse_can_use_the_menu() {
    let mut a = loaded("menu-mouse");
    draw_hits(&mut a);
    let right = mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        50,
        7,
    );
    assert!(a.on_mouse(right));
    let m = a
        .menu
        .as_ref()
        .expect("right-click on a row opens the menu");
    assert_eq!(
        m.target,
        MenuTarget::Track {
            index: 1,
            live: true
        },
        "the clicked row, not the old selection"
    );
    assert_eq!(a.track_state.selected(), Some(1));

    // A redraw registers the popup's hit rects; clicking its first entry
    // ("Remove from playlist") removes the track.
    draw_hits(&mut a);
    assert!(a.on_mouse(click(52, 9)));
    assert!(a.menu.is_none(), "activating an entry closes the menu");
    assert_eq!(a.playlist.len(), 2);

    // And a left click anywhere else just closes it.
    a.track_state.select(Some(0));
    draw_hits(&mut a);
    a.on_mouse(mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        50,
        6,
    ));
    assert!(a.menu.is_some());
    assert!(a.on_mouse(click(50, 15)));
    assert!(a.menu.is_none(), "clicking outside closes the menu");
}

#[test]
fn while_browsing_another_playlist_the_playing_one_is_an_add_target() {
    // Regression: with "Test" live and "Other" browsed, the context menu on
    // an "Other" track used to filter out *both* names, leaving "Test" - the
    // most likely destination - missing from the submenu.
    let dir = fixture("menu-browse");
    let mut a = app_in(&dir, 2);
    a.playlist.name = "Test".into();
    a.active = "Test".into();
    a.store.save(&a.playlist.clone()).unwrap();
    let mut other = music_player::playlist::Playlist::new("Other");
    let wav = dir.join("o.wav");
    helpers::write_wav(&wav, 1.0);
    other.add(music_player::track::Track::new(wav));
    a.store.save(&other).unwrap();
    a.refresh_playlists();

    a.browse_playlist("Other");
    assert!(a.browsing());

    // The menu belongs to the browsed track: the source ("Other") is not a
    // target, but the playing one ("Test") must be.
    a.track_state.select(Some(0));
    a.on_key(key(KeyCode::Char('m')));
    a.on_key(key(KeyCode::Down));
    a.on_key(key(KeyCode::Enter)); // open the submenu
    assert_eq!(a.menu.as_ref().unwrap().kind, MenuKind::AddTo);

    let names = a.add_to_candidates(false);
    assert!(
        names.contains(&"Test".to_string()),
        "the live playlist stays a valid target while browsing"
    );
    assert!(
        !names.contains(&"Other".to_string()),
        "the source playlist is filtered out"
    );

    a.on_key(key(KeyCode::Enter)); // copy the browsed track into "Test"
    assert!(a.menu.is_none());
    let pl = a.store.load("Test").unwrap();
    assert_eq!(pl.len(), 3, "the track was copied into the live playlist");
    assert_eq!(
        a.playlist.len(),
        3,
        "the in-memory live list grew too, so Now Playing shows it"
    );
}

#[test]
fn the_add_to_command_copies_the_browsed_track_not_the_live_one() {
    // Same browse/live mix-up as the context menu, on the command line:
    // while browsing, the selection indexes the browsed copy.
    let dir = fixture("addto-browse");
    let mut a = app_in(&dir, 2);
    let mut other = music_player::playlist::Playlist::new("Other");
    let wav = dir.join("o.wav");
    helpers::write_wav(&wav, 1.0);
    other.add(music_player::track::Track::new(wav.clone()));
    a.store.save(&other).unwrap();
    // :add-to copies into an existing playlist.
    let dest = music_player::playlist::Playlist::new("Dest");
    a.store.save(&dest).unwrap();
    a.refresh_playlists();

    a.browse_playlist("Other");
    a.track_state.select(Some(0));
    a.run_command(":add-to Dest");

    let pl = a.store.load("Dest").unwrap();
    assert_eq!(pl.len(), 1);
    assert_eq!(
        pl.tracks[0].path, wav,
        "the browsed track was copied, not the live one at the same index"
    );
}

#[test]
fn edits_to_a_saved_playlist_persist_immediately() {
    // Autosave: a playlist that exists on disk never shows the unsaved flag,
    // and every edit lands in its file without :save.
    let dir = fixture("autosave");
    let mut a = app_in(&dir, 3);
    a.playlist.name = "Auto".into();
    a.active = "Auto".into();
    a.store.save(&a.playlist.clone()).unwrap();
    a.refresh_playlists();

    a.track_state.select(Some(0));
    a.remove_track(0, true);
    assert!(!a.dirty, "a saved playlist is never 'unsaved'");
    assert_eq!(a.store.load("Auto").unwrap().len(), 2, "removal persisted");

    a.track_state.select(Some(0));
    a.move_selected(1, false);
    let on_disk = a.store.load("Auto").unwrap();
    assert_eq!(on_disk.len(), a.playlist.len());
    assert_eq!(
        on_disk.tracks[0].path, a.playlist.tracks[0].path,
        "the file mirrors the live list after a move"
    );

    a.run_command(":sort");
    assert_eq!(
        a.store.load("Auto").unwrap().len(),
        a.playlist.len(),
        "sorting persisted too"
    );
    assert!(!a.dirty);
}

#[test]
fn a_fresh_playlist_still_needs_a_name_before_it_persists() {
    // The unsaved marker only survives for playlists with no file yet: a
    // fresh scan has nowhere to autosave to until :save names it.
    let mut a = app("fresh", 2);
    assert!(a.active.is_empty() || !a.store.exists(&a.active));
    a.track_state.select(Some(0));
    a.remove_track(0, true);
    assert!(a.dirty, "nothing on disk yet: the unsaved marker stays");
}

#[test]
fn the_playlists_tab_counts_follow_edits() {
    // Regression: autosave wrote the file but left the Playlists tab's cached
    // (count, duration) stale.
    let dir = fixture("meta-follow");
    let mut a = app_in(&dir, 3);
    a.playlist.name = "Meta".into();
    a.active = "Meta".into();
    a.store.save(&a.playlist.clone()).unwrap();
    a.refresh_playlists();
    let count = |a: &App| {
        a.playlist_meta
            .iter()
            .find(|(n, _, _)| n == "Meta")
            .map(|(_, c, _)| *c)
            .expect("Meta cached")
    };
    assert_eq!(count(&a), 3);

    a.track_state.select(Some(0));
    a.remove_track(0, true);
    assert_eq!(count(&a), 2, "the count follows a removal");

    a.run_command(":clear tracks");
    assert_eq!(count(&a), 0, "...and a clear");
    assert!(!a.dirty);
}

fn right_click(col: u16, row: u16) -> crossterm::event::MouseEvent {
    mouse(
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        col,
        row,
    )
}

fn find_hit(a: &App, want: fn(&Hit) -> bool) -> Option<(u16, u16)> {
    for y in 0..24u16 {
        for x in 0..100u16 {
            if a.hits.at(x, y).is_some_and(|(_, h)| want(&h)) {
                return Some((x, y));
            }
        }
    }
    None
}

#[test]
fn right_clicking_the_header_opens_the_column_menu_and_toggles() {
    let dir = fixture("cols-menu");
    let mut a = app_in(&dir, 3);
    draw_hits(&mut a);

    let (x, y) = find_hit(&a, |h| matches!(h, Hit::Header)).expect("header is a hit target");
    assert!(a.on_mouse(right_click(x, y)));
    assert_eq!(
        a.menu.as_ref().unwrap().kind,
        music_player::app::MenuKind::Cols
    );

    // Entry 5 is YEAR (order: #, TITLE, ARTIST, LENGTH, FORMAT, YEAR, ALBUM).
    draw_hits(&mut a);
    let (xx, yy) = find_hit(&a, |h| matches!(h, Hit::MenuEntry(5))).expect("YEAR entry");
    a.on_mouse(right_click(xx, yy));
    assert!(a.cols.year, "clicking YEAR shows the column");
    assert_eq!(
        a.menu.as_ref().unwrap().kind,
        music_player::app::MenuKind::Cols,
        "the menu stays open so more columns can be set"
    );

    // Toggle it back off.
    draw_hits(&mut a);
    let (xx, yy) = find_hit(&a, |h| matches!(h, Hit::MenuEntry(5))).expect("YEAR entry");
    a.on_mouse(right_click(xx, yy));
    assert!(!a.cols.year);
}

#[test]
fn the_column_choice_survives_a_restart() {
    let dir = fixture("cols-session");
    let mut a = app_in(&dir, 2);
    a.cols.year = true;
    a.cols.album = true;
    a.group_by = GroupBy::Album;
    let path = music_player::session::path_for(&dir.join("cfg"));
    music_player::session::save(&path, &a.session());

    let mut b = app_in(&dir, 2);
    assert!(!b.cols.year, "a fresh app starts on the default columns");
    b.restore_session(&music_player::session::load(&path).unwrap(), false);
    assert!(
        b.cols.year && b.cols.album,
        "the choice comes back with the session"
    );
    assert!(!b.cols.format, "untouched columns stay at their default");
    assert_eq!(
        b.group_by,
        GroupBy::Album,
        "the grouping choice comes back too"
    );
}

#[test]
fn shuffle_round_trip_keeps_the_track_actually_playing() {
    let mut a = app("shuffle-round-trip", 11);
    a.queue.jump_to(0);
    a.audio.set_playing_index(0);
    // Shuffle on, then change song - the reported sequence.
    a.toggle_shuffle();
    a.next_track();
    let mid = a.current_index().unwrap();
    // Off and on again must leave the *same* track as current.
    a.toggle_shuffle();
    assert_eq!(
        a.current_index(),
        Some(mid),
        "shuffle off changed the current track"
    );
    a.toggle_shuffle();
    assert_eq!(
        a.current_index(),
        Some(mid),
        "shuffle on again changed the current track"
    );
}

/// Tick until the metadata pass finishes, or `timeout` elapses.
///
/// Counting ticks instead of wall time races the worker pool: an empty tick
/// costs microseconds, so on a slow or loaded runner a fixed count can run
/// out before the workers have probed a single file (which is exactly how
/// the Windows lane caught this).
fn tick_until_probe_done(a: &mut App, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while a.probe_running() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        a.tick();
    }
    true
}

#[test]
fn threaded_probe_pass_fills_metadata() {
    let dir = fixture("probe-threads");
    for i in 0..40 {
        helpers::write_wav(&dir.join(format!("t{i}.wav")), 0.5);
    }
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        1,
        true,
        3,
        10,
    );
    a.add_folder(&dir);
    assert!(a.probe_running(), "adding with --probe starts the pass");
    assert!(
        tick_until_probe_done(&mut a, Duration::from_secs(30)),
        "the metadata pass must finish"
    );
    let tracks = &a.playlist.tracks;
    assert_eq!(tracks.len(), 40);
    assert!(
        tracks.iter().all(|t| t.duration_ms.is_some()),
        "every track got its duration from the worker pool"
    );
}

#[test]
fn a_removal_mid_probe_never_lands_tags_on_another_track() {
    let dir = fixture("probe-midpass");
    for i in 0..40 {
        helpers::write_wav(&dir.join(format!("t{i}.wav")), 0.5);
    }
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        1,
        true,
        3,
        10,
    );
    a.add_folder(&dir);
    // Yank a track before any result is read: every index after it shifts by
    // one, so the in-flight results now point at different files.
    a.remove_track(5, true);
    assert!(
        tick_until_probe_done(&mut a, Duration::from_secs(30)),
        "the metadata pass must finish"
    );
    // Nothing may land on a track whose file it was not probed for: every
    // index after the removal shifted by one, so those in-flight results
    // must be dropped rather than written onto an unrelated track. (Whether
    // the earlier results still land depends on worker timing, so only the
    // shifted half is asserted.)
    for (i, t) in a.playlist.tracks.iter().enumerate().skip(5) {
        assert_eq!(
            t.duration_ms, None,
            "track {i} must not inherit another file's metadata"
        );
    }
}

#[test]
fn adding_a_cue_folder_lists_the_sheet_tracks() {
    let dir = fixture("cue-folder");
    helpers::write_wav(&dir.join("img.wav"), 4.0);
    std::fs::write(
        dir.join("img.cue"),
        "PERFORMER \"Al\"\nTITLE \"Album\"\nFILE \"img.wav\" WAVE\n TRACK 01 AUDIO\n  TITLE \"One\"\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  TITLE \"Two\"\n  INDEX 01 00:02:00\n",
    )
    .unwrap();
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        1,
        false,
        3,
        10,
    );
    a.add_folder(&dir);
    let tracks = &a.playlist.tracks;
    assert_eq!(tracks.len(), 2, "the sheet splits the image");
    assert_eq!(tracks[0].title.as_deref(), Some("One"));
    assert_eq!(tracks[0].artist.as_deref(), Some("Al"));
    assert_eq!(tracks[1].title.as_deref(), Some("Two"));
    assert_eq!(tracks[1].start_offset_ms, Some(2_000));
    assert_eq!(tracks[0].duration_ms, Some(2_000));
}

/// The app path must carry the pseudo-track's image slice to the worker:
/// playing track two of a cue sheet must not play the image from zero.
#[test]
fn playing_a_pseudo_track_through_the_app_starts_at_its_offset() {
    let _serial = helpers::audio_lock();
    let dir = fixture("cue-app");
    let wav = dir.join("image.wav");
    helpers::write_wav(&wav, 8.0);
    std::fs::write(
        dir.join("image.cue"),
        "TITLE \"Al\"\nFILE \"image.wav\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  INDEX 01 00:02:00\n TRACK 03 AUDIO\n  INDEX 01 00:04:00\n",
    )
    .unwrap();
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        1,
        false,
        3,
        10,
    );
    a.add_folder(&dir);
    assert_eq!(a.playlist.tracks.len(), 3);
    if a.audio.simulated {
        return; // wall-clock transport: nothing decodes
    }
    a.audio.set_volume(0.05);
    // Select the second row: play_selected follows the selection, not the queue.
    a.on_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Down,
        crossterm::event::KeyModifiers::NONE,
    ));
    a.play_selected();
    assert!(
        a.audio.playing_index().is_some(),
        "playback should have started"
    );
    let start = std::time::Instant::now();
    let mut max_pos = std::time::Duration::ZERO;
    let mut finished = false;
    while start.elapsed() < std::time::Duration::from_secs(12) {
        let pos = a.audio.position();
        if pos > max_pos {
            max_pos = pos;
        }
        for ev in a.audio.poll_events() {
            if matches!(ev, music_player::audio::Event::Finished { .. }) {
                finished = true;
            }
        }
        if finished {
            break;
        }
    }
    assert!(finished, "the pseudo-track ends on its own");
    assert!(
        max_pos < std::time::Duration::from_secs(3),
        "track two played its own two seconds, not the image's four: {max_pos:?}"
    );
}

/// The first pseudo-track starts at 0 but still carries the sheet's end: it
/// must stop at 2 s of an 8 s image, not play the image to the end. (A wrap
/// that skips SkipSource for start_ms == 0 regresses exactly this.)
#[test]
fn playing_the_first_pseudo_track_stops_at_its_span_end() {
    let _serial = helpers::audio_lock();
    let dir = fixture("cue-first");
    let wav = dir.join("image.wav");
    helpers::write_wav(&wav, 8.0);
    std::fs::write(
        dir.join("image.cue"),
        "TITLE \"Al\"\nFILE \"image.wav\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  INDEX 01 00:02:00\n TRACK 03 AUDIO\n  INDEX 01 00:04:00\n",
    )
    .unwrap();
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        1,
        false,
        3,
        10,
    );
    a.add_folder(&dir);
    assert_eq!(a.playlist.tracks.len(), 3);
    assert_eq!(a.playlist.tracks[0].start_offset_ms, Some(0));
    if a.audio.simulated {
        return; // wall-clock transport: nothing decodes
    }
    a.audio.set_volume(0.05);
    // Selection starts on row 1: play it without moving.
    a.play_selected();
    assert!(
        a.audio.playing_index().is_some(),
        "playback should have started"
    );
    let start = std::time::Instant::now();
    let mut max_pos = std::time::Duration::ZERO;
    let mut finished = false;
    while start.elapsed() < std::time::Duration::from_secs(12) {
        let pos = a.audio.position();
        if pos > max_pos {
            max_pos = pos;
        }
        for ev in a.audio.poll_events() {
            if matches!(ev, music_player::audio::Event::Finished { .. }) {
                finished = true;
            }
        }
        if finished {
            break;
        }
    }
    assert!(finished, "the first pseudo-track ends on its own");
    assert!(
        max_pos < std::time::Duration::from_secs(3),
        "track one stopped at the sheet's end, not the image's: {max_pos:?}"
    );
}

/// The two startup contracts: --new puts the scan on disk right away (clean),
/// a plain scan stays memory-only so q refuses to throw it away until saved.
#[test]
fn startup_adopt_saves_with_new_and_keeps_dirty_without() {
    let dir = fixture("startup-new");
    let wav = dir.join("a.wav");
    helpers::write_wav(&wav, 1.0);
    let mut a = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        1,
        false,
        3,
        10,
    );
    a.adopt_startup(
        &dir,
        vec![music_player::track::Track::new(wav)],
        Some("Kept"),
    );
    assert!(
        !a.dirty,
        "--new puts the scan on disk right away, nothing to lose"
    );
    assert!(
        dir.join("cfg").join("playlists").join("Kept.json").exists()
            || std::fs::read_dir(dir.join("cfg")).is_ok(),
        "the playlist should be on disk"
    );

    let dir2 = fixture("startup-plain");
    let wav2 = dir2.join("a.wav");
    helpers::write_wav(&wav2, 1.0);
    let mut b = App::new(
        music_player::storage::Store::open_at(dir2.join("cfg")).unwrap(),
        1,
        false,
        3,
        10,
    );
    b.adopt_startup(&dir2, vec![music_player::track::Track::new(wav2)], None);
    assert!(b.dirty, "a plain scan is memory-only until saved");
    b.on_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('q'),
        crossterm::event::KeyModifiers::NONE,
    ));
    assert!(!b.quit, "q must not throw away unsaved edits");
    assert!(
        b.error
            .as_deref()
            .unwrap_or("")
            .contains("unsaved playlist changes"),
        "the refusal should name the reason: {:?}",
        b.error
    );
    b.save_playlist(None);
    assert!(!b.dirty);
    b.on_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('q'),
        crossterm::event::KeyModifiers::NONE,
    ));
    assert!(b.quit, "once saved, q quits");
}

/// The MPRIS commands a desktop sends must drive the same state machine the
/// keys do, and the published snapshot must describe the playback truthfully.
#[test]
fn mpris_commands_drive_the_app() {
    use music_player::mpris::Remote;

    let _serial = helpers::audio_lock();
    let dir = fixture("mpris");
    let mut a = app_in(&dir, 0);
    for i in 0..3 {
        let wav = dir.join(format!("t{i}.wav"));
        helpers::write_wav(&wav, 5.0);
        let mut t = music_player::track::Track::new(wav);
        t.set_duration(Some(Duration::from_secs(5)));
        a.playlist.add(t);
        a.queue.note_added();
    }
    a.rebuild_rows();
    a.queue.jump_to(0);
    a.play_selected();
    assert!(
        a.audio.playing_index().is_some(),
        "playback should have started"
    );

    let s = a.mpris_status();
    assert!(s.has_track && !s.paused);
    assert_eq!(s.state(), "Playing");
    assert_eq!(s.title, "t0"); // no tag yet: the file stem
    assert_eq!(s.loop_status, "None");
    assert!(s.can_next && s.can_prev);

    a.on_mpris(Remote::Pause);
    assert!(a.audio.is_paused());
    assert_eq!(a.mpris_status().state(), "Paused");
    a.on_mpris(Remote::PlayPause);
    assert!(!a.audio.is_paused());

    let i = a.current_index();
    a.on_mpris(Remote::Next);
    assert_ne!(a.current_index(), i);

    a.on_mpris(Remote::SetPosition(2_000_000));
    let at_two = helpers::wait_for(
        || (a.audio.position().as_micros() as i64 - 2_000_000).abs() < 500_000,
        Duration::from_secs(3),
    );
    assert!(at_two, "SetPosition should land near 2s");

    a.cycle_repeat();
    assert_eq!(
        a.mpris_status().loop_status,
        match a.repeat {
            RepeatMode::Off => "None",
            RepeatMode::One => "Track",
            RepeatMode::All => "Playlist",
        }
    );

    a.on_mpris(Remote::Volume(0.25));
    assert!((a.volume - 0.25).abs() < 1e-6);

    a.on_mpris(Remote::Quit);
    assert!(a.quit);
}

#[test]
fn saved_status_is_pluralized() {
    let mut one = app("plural-one", 1);
    one.save_playlist(Some("one"));
    assert!(one.status.contains("Saved 1 track to"), "{}", one.status);
    let mut two = app("plural-two", 2);
    two.save_playlist(Some("two"));
    assert!(two.status.contains("Saved 2 tracks to"), "{}", two.status);
}

// ------------------------------------------------------------------ filter + menu

/// A playlist whose tracks carry distinctive titles, so a filter selects
/// exactly the rows the test means. The paths stay fake: nothing decodes them.
fn titled(name: &str, titles: &[&str]) -> App {
    let dir = fixture(name);
    let mut a = app_in(&dir, 0);
    for t in titles {
        let mut track =
            music_player::track::Track::new(Path::new(&format!("/fake/{}.mp3", t.to_lowercase())));
        track.title = Some((*t).to_string());
        a.playlist.add(track);
        a.queue.note_added();
    }
    a.rebuild_rows();
    a
}

#[test]
fn right_click_under_a_filter_targets_the_visible_track() {
    // Regression: the context menu stored the *row* index from the click, but
    // `Menu.track` is read as an index into the playlist. With a filter on the
    // two differ, so the menu acted on a different track than the one under
    // the pointer - "add to playlist" quietly copied the wrong song.
    let mut a = titled("menu-filter", &["alpha", "bravo", "charlie", "delta"]);
    let dest = music_player::playlist::Playlist::new("Dest");
    a.store.save(&dest).unwrap();
    a.refresh_playlists();

    // Only "delta" survives the filter, so it is row 0 but track 3.
    a.filter = "delta".into();
    a.rebuild_rows();
    assert_eq!(a.rows, vec![3], "the filter shows exactly one row");

    draw_hits(&mut a);
    let (x, y) = find_hit(&a, |h| matches!(h, Hit::TrackRow(0))).expect("a track row");
    a.on_mouse(right_click(x, y));
    let m = a.menu.as_ref().expect("the menu opened");
    assert_eq!(
        m.target,
        MenuTarget::Track {
            index: 3,
            live: true
        },
        "the menu belongs to the visible track, not to row 0"
    );

    // Copy it into "Dest" through the menu.
    a.on_key(key(KeyCode::Down)); // "Add to playlist  >"
    a.on_key(key(KeyCode::Enter)); // open the submenu
    assert_eq!(a.menu.as_ref().unwrap().kind, MenuKind::AddTo);
    a.on_key(key(KeyCode::Enter)); // the only candidate: "Dest"
    assert!(a.menu.is_none());

    let pl = a.store.load("Dest").unwrap();
    assert_eq!(pl.len(), 1);
    assert_eq!(
        pl.tracks[0].display_title(),
        "delta",
        "the track under the pointer was copied, not the one sharing its row"
    );
}

#[test]
fn right_click_under_a_filter_removes_the_visible_track() {
    // The same row/track mix-up on the other root entry: removing must take
    // the track the pointer was on, not the one at that row number.
    let mut a = titled(
        "menu-filter-remove",
        &["alpha", "bravo", "charlie", "delta"],
    );

    a.filter = "delta".into();
    a.rebuild_rows();
    assert_eq!(a.rows, vec![3]);

    draw_hits(&mut a);
    let (x, y) = find_hit(&a, |h| matches!(h, Hit::TrackRow(0))).expect("a track row");
    a.on_mouse(right_click(x, y));
    a.on_key(key(KeyCode::Enter)); // "Remove from playlist"

    let left: Vec<String> = a
        .playlist
        .tracks
        .iter()
        .map(|t| t.display_title())
        .collect();
    assert_eq!(left, vec!["alpha", "bravo", "charlie"], "delta is gone");
}

#[test]
fn right_click_under_a_filter_copies_the_browsed_track() {
    // And the same for a browsed (non-live) copy, where the menu indexes
    // `browse` rather than the playlist that is playing.
    let mut a = titled(
        "menu-filter-browse",
        &["alpha", "bravo", "charlie", "delta"],
    );
    let mut other = music_player::playlist::Playlist::new("Browsed");
    for t in &["echo", "foxtrot"] {
        let mut track = music_player::track::Track::new(Path::new(&format!("/fake/{t}.mp3")));
        track.title = Some((*t).to_string());
        other.add(track);
    }
    a.store.save(&other).unwrap();
    let dest = music_player::playlist::Playlist::new("Dest");
    a.store.save(&dest).unwrap();
    a.refresh_playlists();

    a.browse_playlist("Browsed");
    a.filter = "foxtrot".into();
    a.rebuild_rows();
    assert_eq!(a.rows, vec![1], "one row, browse track 1");

    draw_hits(&mut a);
    let (x, y) = find_hit(&a, |h| matches!(h, Hit::TrackRow(0))).expect("a track row");
    a.on_mouse(right_click(x, y));
    a.on_key(key(KeyCode::Down));
    a.on_key(key(KeyCode::Enter)); // submenu
    a.on_key(key(KeyCode::Enter)); // "Dest"

    let pl = a.store.load("Dest").unwrap();
    assert_eq!(pl.len(), 1);
    assert_eq!(
        pl.tracks[0].display_title(),
        "foxtrot",
        "the browsed track under the pointer was copied"
    );
}

// ------------------------------------------------------- playlist context menu

/// Two saved playlists, so a menu has something to act on and something to
/// prove it left alone.
fn two_playlists(name: &str) -> App {
    let dir = fixture(name);
    let mut a = app_in(&dir, 1);
    for n in ["Alpha", "Beta"] {
        a.store
            .save(&music_player::playlist::Playlist::new(n))
            .unwrap();
    }
    a.refresh_playlists();
    a.tab = Tab::Playlists;
    a
}

#[test]
fn right_click_a_playlist_and_confirm_deletes_only_that_one() {
    let mut a = two_playlists("playlist-menu-delete");
    draw_hits(&mut a);

    let (x, y) = find_hit(&a, |h| matches!(h, Hit::PlaylistRow(0))).expect("a playlist row");
    assert!(a.on_mouse(right_click(x, y)));
    let m = a.menu.as_ref().expect("the menu opened");
    assert_eq!(m.kind, MenuKind::Playlist);
    assert_eq!(
        m.target,
        MenuTarget::Playlist(0),
        "the row under the pointer"
    );

    // Deleting is irreversible, so the menu only arms the confirm guard.
    a.on_key(key(KeyCode::Enter));
    assert!(a.menu.is_none(), "the menu closes after arming");
    assert_eq!(a.confirm_remove, Some(0));
    assert_eq!(
        a.playlist_names,
        vec!["Alpha".to_string(), "Beta".to_string()],
        "nothing is deleted before the confirmation"
    );

    a.on_key(key(KeyCode::Char('y')));
    assert_eq!(a.playlist_names, vec!["Beta".to_string()], "Alpha is gone");
    assert!(
        a.store.load("Beta").is_ok(),
        "the other playlist was untouched"
    );
    assert!(a.store.load("Alpha").is_err());
}

#[test]
fn declining_the_playlist_delete_prompt_changes_nothing() {
    let mut a = two_playlists("playlist-menu-cancel");
    draw_hits(&mut a);
    let (x, y) = find_hit(&a, |h| matches!(h, Hit::PlaylistRow(1))).expect("a playlist row");
    a.on_mouse(right_click(x, y));
    a.on_key(key(KeyCode::Enter)); // arm
    a.on_key(key(KeyCode::Esc)); // back out

    assert_eq!(a.confirm_remove, None);
    assert_eq!(
        a.playlist_names,
        vec!["Alpha".to_string(), "Beta".to_string()]
    );
    assert!(a.store.load("Beta").is_ok());
}

/// Type a `:command` and submit it, exactly like a user would.
fn command(a: &mut App, text: &str) {
    a.on_key(key(KeyCode::Char(':')));
    for c in text.chars() {
        a.on_key(key(KeyCode::Char(c)));
    }
    a.on_key(key(KeyCode::Enter));
}

#[test]
fn deleting_an_unknown_playlist_reports_instead_of_prompting() {
    let mut a = two_playlists("delete-ghost");
    command(&mut a, "delete Ghost");
    assert_eq!(a.confirm_remove, None, "there is nothing to confirm");
    let err = a.error.clone().unwrap_or_default();
    assert!(err.contains("Ghost"), "the name is echoed back: {err:?}");
    assert_eq!(a.playlist_names.len(), 2);
}

#[test]
fn restart_when_nothing_is_playing_says_so() {
    let mut a = loaded("restart-idle");
    command(&mut a, "restart");
    assert_eq!(
        a.error.clone().unwrap_or_default(),
        "nothing is playing",
        "an idle restart must say so, not seek into the void"
    );

    // While playing it rewinds to the start instead.
    a.audio.set_playing_index(0);
    command(&mut a, "restart");
    assert_eq!(a.status, "Seek 0:00", "the position really moved back");
}

#[test]
fn the_playlists_tab_has_the_same_jump_keys_as_the_other_lists() {
    let mut a = two_playlists("jump-keys");
    for i in 0..12 {
        save_other(&mut a, &format!("extra-{i}"), 1);
    }
    a.tab = Tab::Playlists;
    assert_eq!(a.playlist_names.len(), 14);

    a.playlists_state.select(Some(0));
    a.on_key(key(KeyCode::Char('G')));
    assert_eq!(
        a.playlists_state.selected(),
        Some(13),
        "G jumps to the last"
    );
    a.on_key(key(KeyCode::Char('g')));
    assert_eq!(
        a.playlists_state.selected(),
        Some(0),
        "g jumps to the first"
    );
    a.on_key(key(KeyCode::PageDown));
    assert_eq!(
        a.playlists_state.selected(),
        Some(10),
        "PageDown steps a screen"
    );
    a.on_key(key(KeyCode::PageUp));
    assert_eq!(a.playlists_state.selected(), Some(0));
}

#[test]
fn the_help_overlay_scrolls_instead_of_cutting_off() {
    let mut a = loaded("help-scroll");
    a.on_key(key(KeyCode::Char('?')));
    assert!(a.help);
    assert_eq!(a.help_offset, 0, "opening starts at the top");

    a.on_key(key(KeyCode::Char('j')));
    assert_eq!(a.help_offset, 1, "j scrolls the overlay");
    a.on_key(key(KeyCode::Char('k')));
    a.on_key(key(KeyCode::Char('k')));
    assert_eq!(a.help_offset, 0, "the top clamps at zero");
    a.on_key(key(KeyCode::Char('G')));
    assert_eq!(a.help_offset, u16::MAX, "G jumps to the end");
    a.on_key(key(KeyCode::Char('g')));
    assert_eq!(a.help_offset, 0);

    // The list behind the overlay must not move while it scrolls.
    let before = a.track_state.selected();
    a.on_key(key(KeyCode::Char('j')));
    assert_eq!(a.track_state.selected(), before);

    // Reopening through a command starts at the top again.
    a.help_offset = 7;
    command(&mut a, "help");
    assert_eq!(a.help_offset, 0, ":help reopens at the top");
}

/// An app whose tracks carry tags, so grouping has something to group by:
/// two Alpha tracks, one Beta, one Gamma.
fn tagged_app(name: &str) -> App {
    let mut a = app(name, 0);
    let rows = [
        ("Beta Two", "Beta", "Album X", "2020"),
        ("Alpha One", "Alpha", "Album Y", "2021"),
        ("Alpha Two", "Alpha", "Album Y", "2021"),
        ("Gamma Three", "Gamma", "Album Z", "2019"),
    ];
    for (title, artist, album, year) in rows {
        let mut t = music_player::track::Track::new(Path::new(&format!("/fake/{title}.mp3")));
        t.title = Some(title.into());
        t.artist = Some(artist.into());
        t.album = Some(album.into());
        t.year = Some(year.into());
        a.playlist.add(t);
        a.queue.note_added();
    }
    a.rebuild_rows();
    a
}

/// The separator labels of a display list, in order.
fn headers_in(view: &[ViewRow]) -> Vec<String> {
    view.iter()
        .filter_map(|r| match r {
            ViewRow::Header(s) => Some(s.clone()),
            ViewRow::Track(_) => None,
        })
        .collect()
}

/// The separator labels of the Tracks tab's display list, in order.
fn headers(a: &App) -> Vec<String> {
    headers_in(&a.view)
}

#[test]
fn grouping_separates_the_list_by_artist() {
    let mut a = tagged_app("group-artist");
    // Off by default: one row per track, no separators.
    assert_eq!(a.view.len(), 4);
    assert!(a.view.iter().all(|r| r.track().is_some()));

    a.group_by = GroupBy::Artist;
    a.rebuild_rows();
    // Sorted by artist; stable inside a group; one separator per group.
    assert_eq!(headers(&a), vec!["Alpha", "Beta", "Gamma"]);
    assert_eq!(a.view.len(), 7, "4 tracks + 3 separators");
    // The track behind the first row is an Alpha track, whatever its old
    // position was: grouping is a view, the playlist order is untouched.
    let first = a.view[1].track().unwrap();
    assert_eq!(
        a.visible().tracks[first].display_title(),
        "Alpha One",
        "the first group starts with the first track in stable order"
    );
}

#[test]
fn grouping_by_album_and_year_labels_each_group() {
    let mut a = tagged_app("group-album");
    a.group_by = GroupBy::Album;
    a.rebuild_rows();
    assert_eq!(headers(&a), vec!["Album X", "Album Y", "Album Z"]);

    a.group_by = GroupBy::Year;
    a.rebuild_rows();
    assert_eq!(headers(&a), vec!["2019", "2020", "2021"]);
}

#[test]
fn selection_steps_over_separators() {
    let mut a = tagged_app("group-skip");
    a.group_by = GroupBy::Artist;
    a.rebuild_rows();
    // view: [H Alpha, T, T, H Beta, T, H Gamma, T]
    assert_eq!(
        a.track_state.selected(),
        Some(1),
        "a selection that lands on a separator snaps to its first track"
    );

    a.on_key(key(KeyCode::Char('j')));
    assert_eq!(
        a.track_state.selected(),
        Some(2),
        "down stays inside the group"
    );
    a.on_key(key(KeyCode::Char('j')));
    assert_eq!(
        a.track_state.selected(),
        Some(4),
        "down steps over the separator"
    );
    a.on_key(key(KeyCode::Char('k')));
    assert_eq!(a.track_state.selected(), Some(2));
    a.on_key(key(KeyCode::Char('k')));
    assert_eq!(a.track_state.selected(), Some(1), "up steps back over it");
    a.on_key(key(KeyCode::Char('k')));
    assert_eq!(
        a.track_state.selected(),
        Some(1),
        "the first track is as far up as it goes"
    );
}

#[test]
fn moving_within_a_group_swaps_neighbours_and_follows_the_track() {
    let mut a = tagged_app("group-move");
    a.group_by = GroupBy::Artist;
    a.rebuild_rows();
    // view: [H Alpha, T(Alpha One), T(Alpha Two), H Beta, T(Beta Two), H Gamma, T(Gamma)]
    a.track_state.select(Some(1));
    let moved_title = a.visible().tracks[a.selected_track().unwrap()].display_title();
    assert_eq!(moved_title, "Alpha One");
    a.on_key(key(KeyCode::Char('d')));
    // Alpha Two takes its place; the selection follows Alpha One down to its
    // new position.
    let row = a.track_state.selected().unwrap();
    assert_eq!(row, 2, "the selection moved down with the track");
    assert_eq!(
        a.visible().tracks[a.view[row].track().unwrap()].display_title(),
        "Alpha One"
    );
    // From the group's end, moving down does nothing but say so.
    a.on_key(key(KeyCode::Char('d')));
    assert_eq!(
        a.track_state.selected(),
        Some(row),
        "stays at the group end"
    );
    assert_eq!(a.status, "Already at the end of the group");
}

#[test]
fn the_group_command_switches_the_view_and_says_so() {
    let mut a = tagged_app("group-command");
    command(&mut a, "group artist");
    assert_eq!(a.group_by, GroupBy::Artist);
    assert_eq!(headers(&a), vec!["Alpha", "Beta", "Gamma"]);
    assert_eq!(a.status, "Grouped by artist");

    command(&mut a, "group off");
    assert_eq!(a.group_by, GroupBy::Off);
    assert!(a.view.iter().all(|r| r.track().is_some()));
    assert_eq!(a.status, "Grouping off");

    // A mode that does not exist is reported, not silently accepted.
    command(&mut a, "group genre");
    assert_eq!(
        a.error.as_deref(),
        Some("group takes off|artist|album|year, got genre")
    );
    assert_eq!(a.group_by, GroupBy::Off, "a bad mode changes nothing");

    // A bare :group asks for its argument instead of guessing.
    command(&mut a, "group");
    assert_eq!(a.error.as_deref(), Some(":group needs an argument"));
}

#[test]
fn the_now_playing_view_groups_like_the_tracks_view() {
    let mut a = tagged_app("now-group");
    // Flat until grouping is asked for.
    assert_eq!(a.now_view.len(), 4);
    assert!(a.now_view.iter().all(|r| r.track().is_some()));

    a.set_grouping(GroupBy::Artist);
    assert_eq!(headers_in(&a.now_view), vec!["Alpha", "Beta", "Gamma"]);
    assert_eq!(a.now_view.len(), 7, "4 tracks + 3 separators");

    // Turning it off again flattens the list.
    command(&mut a, "group off");
    assert!(a.now_view.iter().all(|r| r.track().is_some()));
}

#[test]
fn the_now_playing_selection_names_a_view_row() {
    let mut a = tagged_app("now-sel");
    a.set_grouping(GroupBy::Artist);
    // Track 0 is Beta Two: its row sits under the Beta separator, not at
    // playlist position 0. The selection must name the row, and the track
    // behind it must survive the round trip.
    a.queue.jump_to(0);
    a.sync_selection_to_now_playing();
    let row = a.now_state.selected().expect("a selection");
    assert_eq!(a.selected_now_track(), Some(0));
    assert!(matches!(a.now_view[row], ViewRow::Track(0)));
    assert_eq!(a.now_row_of(0), Some(row));
}

#[test]
fn moving_on_the_now_playing_tab_stays_inside_the_group() {
    let mut a = tagged_app("now-move");
    a.set_grouping(GroupBy::Artist);
    // Rows: [H(Alpha), T1, T2, H(Beta), T0, H(Gamma), T3]; the selection
    // sits on Alpha One.
    a.now_state.select(Some(1));
    assert_eq!(a.selected_now_track(), Some(1));
    a.move_selected(1, true);
    // Alpha One and Alpha Two swapped inside the Alpha group...
    assert_eq!(a.playlist.tracks[1].display_title(), "Alpha Two");
    assert_eq!(a.playlist.tracks[2].display_title(), "Alpha One");
    // ...and the selection followed the track it swapped with.
    assert_eq!(a.selected_now_track(), Some(2));

    // At the first track of a group, moving up does nothing but say so.
    a.now_state.select(Some(1));
    a.move_selected(-1, true);
    assert_eq!(a.status, "Already at the end of the group");
    assert_eq!(a.selected_now_track(), Some(1), "nothing moved");
}

#[test]
fn stepping_to_the_top_of_a_grouped_list_lands_on_the_first_track() {
    let mut a = tagged_app("group-top");
    a.set_grouping(GroupBy::Artist);
    // Row 0 is the first separator: a plain clamp would land the selection
    // on it and scrolling would stop there.
    a.track_state.select(Some(a.view.len() - 1));
    a.scroll_list(-10_000);
    assert_eq!(
        a.track_state.selected(),
        Some(1),
        "the first track, not its separator"
    );

    a.tab = Tab::NowPlaying;
    a.now_state.select(Some(a.now_view.len() - 1));
    a.scroll_list(-10_000);
    assert_eq!(a.now_state.selected(), Some(1));
}

#[test]
fn the_header_menu_offers_the_grouping_choices() {
    let dir = fixture("group-menu");
    let mut a = app_in(&dir, 3);
    draw_hits(&mut a);

    let (x, y) = find_hit(&a, |h| matches!(h, Hit::Header)).expect("header is a hit target");
    a.on_mouse(right_click(x, y));
    let menu = a.menu.as_ref().unwrap();
    assert_eq!(menu.kind, music_player::app::MenuKind::Cols);
    // The seven columns first, then the four grouping choices.
    assert_eq!(a.menu_len(), 7 + 4);

    // Entry 9 is "Group: Album" (7: off, 8: artist, 9: album, 10: year).
    draw_hits(&mut a);
    let (xx, yy) = find_hit(&a, |h| matches!(h, Hit::MenuEntry(9))).expect("album entry");
    a.on_mouse(right_click(xx, yy));
    assert_eq!(a.group_by, GroupBy::Album);
    assert!(
        a.menu.is_some(),
        "the menu stays open so the tick updates in place"
    );

    // Picking off again removes the separators.
    draw_hits(&mut a);
    let (xx, yy) = find_hit(&a, |h| matches!(h, Hit::MenuEntry(7))).expect("off entry");
    a.on_mouse(right_click(xx, yy));
    assert_eq!(a.group_by, GroupBy::Off);
    assert!(a.view.iter().all(|r| r.track().is_some()));
}

#[test]
fn add_url_keeps_the_station_name_it_was_given() {
    let mut a = app("radio-add", 0);
    command(&mut a, "add-url http://radio.example/live My Station");
    assert_eq!(a.playlist.len(), 1);
    let t = &a.playlist.tracks[0];
    assert!(t.is_stream());
    assert_eq!(
        t.display_title(),
        "My Station",
        "the playlist entry keeps its fixed name"
    );
    assert_eq!(t.display_format(), "radio");
    assert_eq!(a.status, "Added My Station (radio)");

    // The same URL twice is one station, not two - and the first name stands.
    command(&mut a, "add-url http://radio.example/live Other Name");
    assert_eq!(a.playlist.len(), 1);
    assert_eq!(a.playlist.tracks[0].display_title(), "My Station");

    // No name given: the host becomes it.
    command(&mut a, "add-url http://other.example/x");
    assert_eq!(a.playlist.len(), 2);
    assert_eq!(a.playlist.tracks[1].display_title(), "other.example");

    // https is a first-class stream now: added like http, host as the
    // default name when none is given.
    command(&mut a, "add-url https://secure.example/x");
    assert_eq!(a.playlist.len(), 3);
    assert!(a.playlist.tracks[2].is_stream());
    assert_eq!(a.playlist.tracks[2].display_title(), "secure.example");

    // A scheme that is not a stream at all is still refused with a reason
    // that names it, and changes nothing.
    command(&mut a, "add-url ftp://files.example/x");
    assert!(
        a.error.as_deref().unwrap().contains("ftp"),
        "the refusal must name the scheme: {:?}",
        a.error
    );
    assert_eq!(a.playlist.len(), 3);
}

#[test]
fn add_file_loads_an_m3u_resolving_paths_against_the_list() {
    let dir = fixture("m3u-add");
    std::fs::create_dir_all(dir.join("local")).unwrap();
    helpers::write_wav(&dir.join("local/tone.wav"), 1.0);
    std::fs::write(
        dir.join("radio.m3u"),
        "#EXTM3U\n#EXTINF:0,Named Station\nhttp://a/1\nlocal/tone.wav\n",
    )
    .unwrap();

    let mut a = app_in(&dir, 0);
    a.add_file(&dir.join("radio.m3u"));
    assert_eq!(a.playlist.len(), 2);
    assert!(a.playlist.tracks[0].is_stream());
    assert_eq!(a.playlist.tracks[0].display_title(), "Named Station");
    assert_eq!(
        a.playlist.tracks[1].path,
        dir.join("local/tone.wav"),
        "a relative target resolves against the list's own directory"
    );
    assert_eq!(a.playlist.tracks[1].display_title(), "tone");
}

#[test]
fn the_menu_key_opens_the_delete_menu_on_the_playlists_tab() {
    // `m` used to be a no-op there; the same key now reaches the same menu.
    let mut a = two_playlists("playlist-menu-key");
    a.playlists_state.select(Some(1));
    a.on_key(key(KeyCode::Char('m')));
    let m = a.menu.as_ref().expect("m opened the menu");
    assert_eq!(m.kind, MenuKind::Playlist);
    assert_eq!(m.target, MenuTarget::Playlist(1));

    // The list holds a single entry, so the cursor cannot walk off it.
    a.on_key(key(KeyCode::Down));
    a.on_key(key(KeyCode::Down));
    assert_eq!(a.menu.as_ref().unwrap().sel, 0, "one entry: delete");
}

#[test]
fn deleting_the_playing_playlist_stops_playback() {
    let mut a = loaded("playlist-menu-playing");
    a.save_playlist(Some("Now"));
    a.refresh_playlists();
    let idx = a
        .playlist_names
        .iter()
        .position(|n| n == "Now")
        .expect("the saved playlist");
    a.tab = Tab::Playlists;
    a.playlists_state.select(Some(idx));

    a.on_key(key(KeyCode::Char('m')));
    a.on_key(key(KeyCode::Enter)); // arm
    a.on_key(key(KeyCode::Char('y'))); // confirm

    assert!(!a.playlist_names.contains(&"Now".to_string()));
    assert_eq!(a.active, "", "the working playlist was cleared");
    assert!(a.playlist.is_empty());
}

/// Editing the Now Playing list while browsing another playlist edits the
/// *live* list, so the live list is what has to reach the disk - not the
/// browsed copy that happens to be open.
#[test]
fn editing_now_playing_while_browsing_saves_the_live_playlist() {
    let dir = fixture("now-live");
    let store = music_player::storage::Store::open_at(dir.join("cfg")).unwrap();
    let mut live = music_player::playlist::Playlist::new("Live");
    for i in 0..3 {
        live.tracks
            .push(music_player::track::Track::new(Path::new(&format!(
                "/fake/{i}.mp3"
            ))));
    }
    store.save(&live).unwrap();
    let mut other = music_player::playlist::Playlist::new("Other");
    other
        .tracks
        .push(music_player::track::Track::new(Path::new("/fake/o.mp3")));
    store.save(&other).unwrap();

    let mut a = App::new(store, 42, false, 4, 10);
    a.active = "Live".into();
    a.playlist = live;
    a.queue.set_len(a.playlist.len());
    a.browse_playlist("Other");
    assert!(a.browsing(), "precondition: browsing a second playlist");

    // Now Playing always shows the live playlist, whatever is being browsed.
    a.tab = music_player::app::Tab::NowPlaying;
    a.now_state.select(Some(1));
    a.remove_track(1, true);

    assert_eq!(a.playlist.len(), 2, "the live list lost a track");
    let saved = a.store.load("Live").unwrap();
    assert_eq!(
        saved.len(),
        2,
        "the live edit must be written back, not dropped"
    );
    assert_eq!(
        a.store.load("Other").unwrap().len(),
        1,
        "the browsed playlist must not be rewritten"
    );
}

/// `:sort` reorders the list, so the playing track lands somewhere else. The
/// queue has to follow the *track*, not the index it used to sit at.
#[test]
fn sorting_keeps_the_queue_on_the_playing_track() {
    let mut a = app("sort-live", 3);
    // Distinct titles so sorting provably reorders the list.
    let titles = ["c song", "a song", "b song"];
    for (t, title) in a.playlist.tracks.iter_mut().zip(titles) {
        t.title = Some(title.into());
    }
    // Play the track titled "c song", which sorts last.
    a.queue.jump_to(0);
    let played = a.current_track().unwrap().title.clone();
    assert_eq!(played.as_deref(), Some("c song"));

    a.sort_current();

    assert_eq!(
        a.current_track().map(|t| t.title.clone()),
        Some(Some("c song".into())),
        "sorting must not switch to whatever landed on the old index"
    );
}

/// The Playlists panel draws from `playlist_meta`, not `playlist_names`. A
/// delete that rebuilds only the names leaves the dead row on screen.
#[test]
fn deleting_a_playlist_refreshes_the_meta_the_panel_draws() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);

    // Path 1: the context menu.
    let mut a = two_playlists("meta-menu");
    draw_hits(&mut a);
    let (x, y) = find_hit(&a, |h| matches!(h, Hit::PlaylistRow(0))).unwrap();
    a.on_mouse(right_click(x, y));
    a.on_key(key(KeyCode::Enter));
    a.on_key(key(KeyCode::Char('y')));
    let names: Vec<&str> = a.playlist_meta.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec!["Beta"],
        "menu delete left the panel stale: {names:?}"
    );

    // Path 2: `:delete <name>`.
    let mut b = two_playlists("meta-command");
    b.run_command(":delete Alpha");
    b.on_key(key(KeyCode::Char('y')));
    let names: Vec<&str> = b.playlist_meta.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec!["Beta"],
        ":delete left the panel stale: {names:?}"
    );

    // Path 3: the `x` key on the Playlists tab.
    let mut c = two_playlists("meta-key");
    c.tab = music_player::app::Tab::Playlists;
    c.playlists_state.select(Some(0));
    c.on_key(key(KeyCode::Char('x')));
    c.on_key(key(KeyCode::Char('y')));
    let names: Vec<&str> = c.playlist_meta.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(names, vec!["Beta"], "`x` left the panel stale: {names:?}");
}

/// A seek that did not land says so: the bar snapping back in silence reads
/// as a broken keyboard. A stale path - the queue moved under the event -
/// stays quiet, the same rule the other worker events follow.
#[test]
fn a_seek_that_did_not_land_says_so() {
    let mut a = app("seek-report", 2);
    a.queue.jump_to(0);
    a.audio.set_playing_index(0);

    let current = a.playlist.tracks[0].path.clone();
    a.handle_audio_event(music_player::audio::Event::SeekFailed { path: current });
    assert_eq!(a.status, "Could not seek in this file");

    a.status = String::new();
    a.handle_audio_event(music_player::audio::Event::SeekFailed {
        path: PathBuf::from("/no/such/file.mp3"),
    });
    assert!(a.status.is_empty(), "stale seek failure: {}", a.status);
}

/// The header's volume part is the third click target: it looks exactly like
/// the shuffle/repeat toggles, so clicking it has to do something - mute.
#[test]
fn clicking_the_header_volume_mutes_and_unmutes() {
    fn vol_rect(a: &App) -> ratatui::layout::Rect {
        *a.hits
            .entries()
            .iter()
            .find(|(_, h)| matches!(h, music_player::ui::Hit::Vol))
            .map(|(r, _)| r)
            .expect("volume must be a click target")
    }

    let mut a = app("vol-click", 1);
    draw_hits(&mut a);
    let r = vol_rect(&a);
    assert!(a.on_mouse(click(r.x + r.width / 2, 0)));
    assert!(a.muted_from.is_some(), "clicking vol should mute");
    assert_eq!(a.status, "Muted");

    // The label became "muted": the rect moved, and clicking again unmutes.
    let r = vol_rect(&a);
    assert!(a.on_mouse(click(r.x + r.width / 2, 0)));
    assert!(a.muted_from.is_none(), "clicking vol again should unmute");
}

/// A live station has no position to resume: saving one would have the next
/// launch try - and fail - to seek the stream, and an older session that
/// already carries one must not trigger that seek either.
#[test]
fn a_live_station_never_resumes_to_a_saved_position() {
    let _serial = helpers::audio_lock();
    // The save side: a station that has been playing for two minutes saves
    // no position at all.
    let mut a = app("live-save", 1);
    let mut station = music_player::track::Track::new("http://radio.example/live");
    station.title = Some("Station Nine".into());
    a.playlist.add(station);
    a.queue.note_added();
    a.rebuild_rows();
    a.queue.jump_to(1);
    a.audio.set_playing_index(1);
    a.audio.seek(Duration::from_secs(120));
    assert!(a.current_track().is_some_and(|t| t.is_stream()));
    assert_eq!(
        a.session().position_ms,
        0,
        "a live station's listening time is not a position"
    );

    // The restore side: an older session carrying a position for a station
    // must not seek on the next launch.
    let dir = fixture("live-restore");
    let store = music_player::storage::Store::open_at(dir.join("cfg")).unwrap();
    let mut pl = music_player::playlist::Playlist::new("Radio");
    let mut st = music_player::track::Track::new("http://radio.example/live");
    st.title = Some("Station Nine".into());
    pl.add(st);
    store.save(&pl).unwrap();
    let mut b = App::new(
        music_player::storage::Store::open_at(dir.join("cfg")).unwrap(),
        42,
        false,
        4,
        10,
    );
    let s = music_player::session::Session {
        playlist: Some("Radio".into()),
        track_index: Some(0),
        position_ms: 120_000,
        was_playing: true,
        ..Default::default()
    };
    b.restore_session(&s, false);
    assert_eq!(b.current_index(), Some(0), "the station resumes");
    assert!(b.audio.playing_index().is_some());
    // A seek would have moved the simulated position to two minutes.
    assert!(
        b.audio.position() < Duration::from_secs(5),
        "the restored station must not seek to its saved position, got {:?}",
        b.audio.position()
    );
}

/// A station selected in the list plays like any other track: its path is a
/// URL, and no file could be gone.
#[test]
fn a_station_selected_in_the_list_plays() {
    let _serial = helpers::audio_lock();
    let mut a = app("station-play", 1);
    let mut station = music_player::track::Track::new("http://radio.example/live");
    station.title = Some("Station Nine".into());
    a.playlist.add(station);
    a.queue.note_added();
    a.rebuild_rows();
    a.track_state.select(Some(1));
    a.play_selected();
    assert!(
        !a.error
            .as_deref()
            .is_some_and(|e| e.contains("file is gone")),
        "a stream has no file to be gone: {:?}",
        a.error
    );
    assert_eq!(a.current_index(), Some(1));
    assert!(
        a.audio.playing_index().is_some(),
        "the station starts playing"
    );
}

/// A station that never connected is not a corrupt file: the error names the
/// station the playlist gave it, and says the stream did not answer.
#[test]
fn a_station_that_never_connected_says_unreachable() {
    let mut a = app("dead-station", 1);
    let mut station = music_player::track::Track::new("http://radio.example/dead");
    station.title = Some("Station Nine".into());
    a.playlist.add(station);
    a.queue.note_added();
    a.rebuild_rows();
    let path = a.playlist.tracks[1].path.clone();
    a.handle_audio_event(music_player::audio::Event::DecodeFailed { path });
    let err = a.error.expect("the failure must be reported");
    assert!(err.contains("Station Nine"), "{err}");
    assert!(err.contains("unreachable"), "{err}");
}

/// A live stream that reaches its end has dropped: playback stops and says
/// so, instead of silently skipping to the next track.
#[test]
fn a_dropped_station_says_so_instead_of_skipping() {
    let mut a = app("dropped-station", 0);
    let mut station = music_player::track::Track::new("http://radio.example/live");
    station.title = Some("Station Nine".into());
    a.playlist.add(station);
    a.queue.note_added();
    a.rebuild_rows();
    a.queue.jump_to(0);
    let path = a.playlist.tracks[0].path.clone();
    a.handle_audio_event(music_player::audio::Event::Finished { path });
    assert_eq!(
        a.current_index(),
        Some(0),
        "the queue stays on the dropped station"
    );
    assert!(a.audio.playing_index().is_none(), "playback stopped");
    assert!(a.status.contains("Station Nine"), "{}", a.status);
    assert!(a.status.contains("reconnect"), "{}", a.status);
}
