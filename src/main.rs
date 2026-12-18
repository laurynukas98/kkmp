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

    // Without explicit --load/folder arguments, pick up the last session:
    // same playlist, same track, same position.
    let mut resumed = false;
    if opts.load.is_none() && opts.source.is_none() {
        let path = music_player::session::path_for(app.store.dir());
        if let Some(s) = music_player::session::load(&path) {
            app.restore_session(&s, opts.start_paused);
            resumed = !app.playlist.is_empty();
        }
    }

    if let Some(name) = &opts.load {
        app.open_playlist(name);
    }

    // Startup options are applied to the same state the TUI edits at runtime.
    // They come after the restore so that what was typed on the command line
    // always wins over what the saved session carries.
    if let Some(v) = opts.volume {
        app.set_volume(v);
    }
    match opts.repeat {
        Some(Repeat::Off) => app.set_repeat(RepeatMode::Off),
        Some(Repeat::All) => app.set_repeat(RepeatMode::All),
        Some(Repeat::One) => app.set_repeat(RepeatMode::One),
        None => {}
    }
    if opts.shuffle {
        app.set_shuffle(true);
    }
    if opts.shuffle_seed != 0 {
        // An explicit --seed beats the one the session restored.
        app.queue.reseed(opts.shuffle_seed);
    }
    // The scan and the play decision both need the terminal first: the scan
    // runs behind a loading screen, the decision waits for the real playlist.
    // run_tui does them; main only hands the work over.
    app.startup = Some(music_player::app::Startup {
        scan: opts.source.clone(),
        new_playlist: opts.new_playlist.clone(),
        resumed,
        paused: opts.start_paused,
    });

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
