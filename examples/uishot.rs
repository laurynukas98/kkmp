//! Prints what the UI actually draws, for eyeballing the layout.

use std::time::Duration;

use music_player::app::{App, Tab};
use music_player::track::Track;

use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn show(label: &str, app: &mut App, w: u16, h: u16) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| music_player::ui::draw(f, app)).unwrap();
    let buf = terminal.backend().buffer().clone();
    println!("--- {label} ({w}x{h}) ---");
    for y in 0..buf.area().height {
        let mut s = String::new();
        for x in 0..buf.area().width {
            s.push_str(buf[(x, y)].symbol());
        }
        println!("|{s}|");
    }
    println!();
}

fn main() {
    let dir = std::env::temp_dir().join(format!("kkmp-shot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = music_player::storage::Store::open_at(dir.join("cfg")).unwrap();
    let mut a = App::new(store, 7, false, 6, 10);

    show("empty", &mut a, 90, 18);

    a.active = "Mix".into();
    for (t, ar, secs) in [
        ("First Song", "Alpha", 213u64),
        ("Second Song", "Beta", 45),
        ("Third Song", "Gamma", 3_600),
    ]
    .into_iter()
    {
        let mut tr = Track::new(dir.join(format!("{t}.mp3")));
        tr.title = Some(t.into());
        tr.artist = Some(ar.into());
        tr.set_duration(Some(Duration::from_secs(secs)));
        a.playlist.add(tr);
        a.queue.note_added();
    }
    a.rebuild_rows();
    a.set_volume(0.5);
    a.set_repeat(music_player::playlist::RepeatMode::All);
    a.set_shuffle(true);
    show("populated + shuffle/repeat/volume", &mut a, 90, 18);

    a.queue.jump_to(1);
    a.audio.set_playing_index(1);
    show("playing", &mut a, 90, 18);

    a.error = Some("no such playlist".into());
    show("with error", &mut a, 90, 18);

    a.error = None;
    a.tab = Tab::Playlists;
    show("playlists tab", &mut a, 90, 18);

    a.tab = Tab::Tracks;
    let mut long = Track::new(dir.join("long.mp3"));
    long.title = Some("A really long song title that will not fit on one line at all".into());
    long.artist = Some("An artist with a fairly long name too".into());
    long.set_duration(Some(Duration::from_secs(120)));
    a.playlist.add(long);
    a.queue.note_added();
    a.rebuild_rows();
    show("long title at width 60", &mut a, 60, 14);
    show("narrow width 34", &mut a, 34, 12);
    show("tiny width 20", &mut a, 20, 10);
    std::fs::remove_dir_all(&dir).ok();
}
