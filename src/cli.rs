use std::path::PathBuf;

use crate::error::{Error, Result};

/// What the user asked for on the command line.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Launch the TUI.
    Run(Options),
    /// Print key bindings and commands.
    Help,
    /// Print the version.
    Version,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    /// Optional folder to scan and add on startup.
    pub source: Option<PathBuf>,
    /// Playlist to load on startup.
    pub load: Option<String>,
    /// Playlist name to save the startup scan under.
    pub new_playlist: Option<String>,
    pub start_paused: bool,
    pub shuffle: bool,
    /// None when --repeat was not given, so a restored session keeps its own
    /// mode instead of the default.
    pub repeat: Option<Repeat>,
    /// 0.0 - 1.0; None when --volume was not given, for the same reason.
    pub volume: Option<f32>,
    pub config: PathBuf,
    /// Read durations/tags during the startup scan. On by default: it is what
    /// fills the Length column. `--no-probe` skips it for very large libraries.
    pub probe: bool,
    pub max_depth: usize,
    pub seek_step: u64,
    pub shuffle_seed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            source: None,
            load: None,
            new_playlist: None,
            start_paused: false,
            shuffle: false,
            repeat: None,
            volume: None,
            config: default_config_path(),
            probe: true,
            max_depth: 6,
            seek_step: 10,
            shuffle_seed: 0,
        }
    }
}

pub fn default_config_path() -> PathBuf {
    crate::storage::Store::default_dir()
}

/// Hand-rolled parser (clap is not a dependency here, and the surface is small
/// enough that an explicit parser gives better error messages).
pub fn parse<I: Iterator<Item = String>>(argv: &mut I) -> Result<Command> {
    let mut opts = Options::default();
    let mut positional: Option<PathBuf> = None;

    // `--` ends option parsing so folders starting with '-' work.
    let mut no_more_opts = false;

    while let Some(a) = argv.next() {
        if no_more_opts {
            set_positional(&mut positional, &a)?;
            continue;
        }
        match a.as_str() {
            "--" => no_more_opts = true,
            "-h" | "--help" | "help" => return Ok(Command::Help),
            "-V" | "--version" | "version" => return Ok(Command::Version),
            "--load" | "--load-playlist" => {
                opts.load = Some(value(argv, "--load")?);
            }
            "--new" | "--new-playlist" => {
                opts.new_playlist = Some(value(argv, "--new")?);
            }
            "--start-paused" => opts.start_paused = true,
            "--shuffle" => opts.shuffle = true,
            "--repeat" => {
                let v = value(argv, "--repeat")?;
                opts.repeat = Some(match v.as_str() {
                    "off" | "none" => Repeat::Off,
                    "all" | "on" | "playlist" => Repeat::All,
                    "one" | "track" => Repeat::One,
                    other => {
                        return Err(Error::Other(format!(
                            "--repeat takes off|all|one, got {other}"
                        )))
                    }
                });
            }
            "--volume" => {
                let raw = value(argv, "--volume")?;
                let v: f32 = raw
                    .trim_end_matches('%')
                    .parse()
                    .map_err(|_| Error::Other(format!("--volume wants 0-100, got {raw}")))?;
                if !(0.0..=100.0).contains(&v) {
                    return Err(Error::Other("--volume must be between 0 and 100".into()));
                }
                opts.volume = Some(v / 100.0);
            }
            "--config" => opts.config = PathBuf::from(value(argv, "--config")?),
            "--probe" => opts.probe = true,
            "--no-probe" => opts.probe = false,
            "--max-depth" => {
                let v = value(argv, "--max-depth")?;
                opts.max_depth = v
                    .parse()
                    .map_err(|_| Error::Other(format!("--max-depth wants a number, got {v}")))?;
            }
            "--seek-step" => {
                let v = value(argv, "--seek-step")?;
                opts.seek_step = v
                    .parse()
                    .map_err(|_| Error::Other(format!("--seek-step wants seconds, got {v}")))?;
            }
            "--seed" => {
                let v = value(argv, "--seed")?;
                opts.shuffle_seed = v
                    .parse()
                    .map_err(|_| Error::Other(format!("--seed wants a number, got {v}")))?;
            }
            other if other.starts_with("--") => {
                return Err(Error::Other(format!("unknown option {other} (try --help)")))
            }
            _ => set_positional(&mut positional, &a)?,
        }
    }

    opts.source = positional;
    // --new names the startup *scan*; with nothing to scan there is nothing
    // to save, and silence would hide the mistake.
    if opts.new_playlist.is_some() && opts.source.is_none() {
        return Err(Error::Other(
            "--new needs a folder to scan: kkmp FOLDER --new NAME".into(),
        ));
    }
    Ok(Command::Run(opts))
}

fn set_positional(slot: &mut Option<PathBuf>, a: &str) -> Result<()> {
    if slot.is_some() {
        return Err(Error::Other(
            "expected at most one folder argument (try --help)".into(),
        ));
    }
    *slot = Some(PathBuf::from(a));
    Ok(())
}

fn value<I: Iterator<Item = String>>(argv: &mut I, flag: &str) -> Result<String> {
    match argv.next() {
        Some(v) => Ok(v),
        None => Err(Error::Other(format!("{flag} needs a value"))),
    }
}

pub const HELP: &str = "\
kkmp - a terminal music player with playlists

USAGE:
    kkmp [OPTIONS] [FOLDER]

ARGS:
    FOLDER                  Scan this folder recursively on startup

OPTIONS:
    --load <name>           Load a saved playlist on startup
    --new <name>            Save the startup scan under this playlist name
    --start-paused          Do not start playing immediately
    --shuffle               Shuffle the queue
    --repeat <m>            off (default) | all | one
    --volume <0-100>        Start at this volume (default 100)
    --config <path>         Playlist dir ($KKMP_HOME or the platform config
                            dir, e.g. ~/.config/kkmp; see README)
    --probe                 (default) read durations/tags while scanning
    --no-probe              skip the metadata pass (fastest scan)
    --max-depth <n>         Folder scan depth (default 6)
    --seek-step <secs>      Left/right seek step (default 10)
    --seed <n>              Shuffle seed (default: random)
    -h, --help              Show this help
    -V, --version           Show version

IN THE TUI:
    :help                   keys and commands
";
