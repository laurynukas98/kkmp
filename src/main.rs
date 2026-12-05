use std::io::Write;
use std::process::ExitCode;

use music_player::app::App;
use music_player::cli::{self, Command, Options, Repeat};
use music_player::error::Result;
use music_player::playlist::RepeatMode;

const VERSION: &str = concat!("kkmp ", env!("CARGO_PKG_VERSION"));

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            // TUI is not up yet here, so stderr is the right place.
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let mut it = std::env::args().skip(1);
    match cli::parse(&mut it)? {
        Command::Help => {
            print!("{}", cli::HELP);
            Ok(ExitCode::SUCCESS)
        }
        Command::Version => {
            println!("{VERSION}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Run(opts) => run(opts).map(|_| ExitCode::SUCCESS),
    }
}

fn run(opts: Options) -> Result<()> {
    let store = music_player::storage::Store::open_at(&opts.config)?;

    let seed = if opts.shuffle_seed != 0 {
        opts.shuffle_seed
    } else {
        // Entropy from the clock so shuffling differs run to run.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x51f0_0000);
        now ^ std::process::id() as u64
    };

    let mut app = App::new(store, seed, opts.probe, opts.max_depth, opts.seek_step);

    // Startup options are applied to the same state the TUI edits at runtime.
    match opts.repeat {
        Repeat::Off => app.set_repeat(RepeatMode::Off),
        Repeat::All => app.set_repeat(RepeatMode::All),
        Repeat::One => app.set_repeat(RepeatMode::One),
    }
    app.set_volume(opts.volume);

    // Without explicit --load/folder arguments, pick up the last session:
    // same playlist, same track, same position. CLI arguments always win.
    let mut resumed = false;
    if opts.load.is_none() && opts.source.is_none() {
        let path = music_player::session::path_for(app.store.dir());
        if let Some(s) = music_player::session::load(&path) {
            app.restore_session(&s);
            resumed = !app.playlist.is_empty();
        }
    }

    if let Some(name) = &opts.load {
        app.open_playlist(name);
    }
    if let Some(src) = &opts.source {
        app.add_folder(src);
        if let Some(name) = &opts.new_playlist {
            app.save_playlist(Some(name));
        } else if app.active.is_empty() {
            app.error = Some("use --new <name> (or :save <name>) to keep this playlist".into());
        }
    }
    if opts.shuffle {
        app.set_shuffle(true);
    }
    if resumed && !opts.start_paused {
        // restore_session already picked the track, the position and the
        // play/pause state - nothing else to do.
    } else if !opts.start_paused && !app.playlist.is_empty() {
        app.play_selected();
    } else if opts.start_paused {
        app.pause();
    }

    // Refuse to open a TUI on a non-tty with a clear message instead of a
    // garbled screen.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        let mut err = std::io::stderr();
        let _ = writeln!(
            err,
            "error: stdin is not a terminal - kkmp needs an interactive terminal.\n\
             Pipe-free usage: kkmp <folder> opens the player; playlists are JSON at\n\
             {}",
            app.store.dir().display()
        );
        return Err(music_player::error::Error::Other(
            "stdin is not a terminal".into(),
        ));
    }

    music_player::app::run_tui(&mut app)
}
