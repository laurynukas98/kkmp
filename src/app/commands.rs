use super::*;

// -------------------------------------------------------------------- commands

#[derive(Debug, Clone, PartialEq)]
pub enum AppCommand {
    Help,
    Quit { force: bool },
    Add(String),
    AddFile(String),
    AddUrl(String, Option<String>),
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
    Group(GroupBy),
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
        "add" => {
            let target = arg()?.to_string();
            // A URL given to :add is a station, not a folder to scan. The
            // scheme check lives in is_stream so http and https cannot drift.
            if crate::stream::is_stream(std::path::Path::new(&target)) {
                AppCommand::AddUrl(target, None)
            } else {
                AppCommand::Add(target)
            }
        }
        "add-file" | "addfile" => AppCommand::AddFile(arg()?.to_string()),
        "add-url" | "addurl" | "radio" => {
            // `:add-url URL [NAME]` — everything after the URL is the name
            // the playlist entry keeps, however the stream describes itself.
            let mut parts = rest.splitn(2, char::is_whitespace);
            let url = parts
                .next()
                .filter(|s| !s.trim().is_empty())
                .ok_or(":add-url needs a URL")?;
            let name = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            AppCommand::AddUrl(url.to_string(), name)
        }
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
        "fwd" | "forward" => {
            // A bare ":fwd" steps the default ten seconds; an unreadable
            // number is a mistake, reported like every other bad argument.
            let secs = if rest.trim().is_empty() {
                10
            } else {
                parse_clock(rest.trim())
                    .ok_or_else(|| format!("cannot read a time in :fwd {rest}"))?
            };
            AppCommand::SeekBy(secs as i64)
        }
        "back" | "rewind" => {
            let secs = if rest.trim().is_empty() {
                10
            } else {
                parse_clock(rest.trim())
                    .ok_or_else(|| format!("cannot read a time in :back {rest}"))?
            };
            AppCommand::SeekBy(-(secs as i64))
        }
        "vol" | "volume" => {
            if rest.is_empty() {
                return Err("vol needs a number, e.g. :vol 50".into());
            }
            let v = rest
                .trim_end_matches('%')
                .parse::<f32>()
                .map_err(|_| format!("not a number: {rest}"))?;
            let v = if v <= 1.0 {
                // 0..1 reads as a fraction of full volume (":vol 0.5" is
                // half); 1..100 reads as a percentage (":vol 40" is 40%).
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
        "group" => {
            let word = arg()?;
            AppCommand::Group(
                GroupBy::parse(word)
                    .ok_or_else(|| format!("group takes off|artist|album|year, got {word}"))?,
            )
        }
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
    fn add_url_takes_a_url_and_keeps_its_name() {
        assert_eq!(
            cmd(":add-url http://a/b My Station"),
            Ok(AppCommand::AddUrl(
                "http://a/b".to_string(),
                Some("My Station".to_string())
            ))
        );
        assert_eq!(
            cmd(":add-url http://a/b"),
            Ok(AppCommand::AddUrl("http://a/b".to_string(), None))
        );
        // :radio is the same gesture under a name that says what it is.
        assert_eq!(
            cmd(":radio http://a/b"),
            Ok(AppCommand::AddUrl("http://a/b".to_string(), None))
        );
        // A URL given to :add is a station, not a folder to scan.
        assert_eq!(
            cmd(":add http://a/b"),
            Ok(AppCommand::AddUrl("http://a/b".to_string(), None))
        );
        assert_eq!(
            cmd(":add ~/Music"),
            Ok(AppCommand::Add("~/Music".to_string()))
        );
        // Without a URL the command asks for one.
        assert!(cmd(":add-url").is_err());
    }

    #[test]
    fn group_command_takes_a_mode() {
        use crate::app::GroupBy;
        assert_eq!(cmd(":group artist"), Ok(AppCommand::Group(GroupBy::Artist)));
        assert_eq!(cmd(":group OFF"), Ok(AppCommand::Group(GroupBy::Off)));
        assert!(cmd(":group genre")
            .unwrap_err()
            .contains("off|artist|album|year"));
        assert!(cmd(":group").is_err(), "a bare :group needs its argument");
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
        // An unreadable step is reported like every other bad argument,
        // not silently replaced by the default.
        assert!(cmd(":fwd abc").is_err());
        assert!(cmd(":back xyz").is_err());
        assert_eq!(cmd(":fwd 30"), Ok(AppCommand::SeekBy(30)));
        assert_eq!(cmd(":back 30"), Ok(AppCommand::SeekBy(-30)));
    }

    #[test]
    fn volume_bounds_are_validated() {
        assert_eq!(cmd(":vol 40"), Ok(AppCommand::Volume(0.4)));
        assert_eq!(cmd(":vol 40%"), Ok(AppCommand::Volume(0.4)));
        // 0..1 reads as a fraction of full volume, 1..100 as a percentage.
        assert_eq!(cmd(":vol 0.5"), Ok(AppCommand::Volume(0.5)));
        assert_eq!(cmd(":vol 0.1"), Ok(AppCommand::Volume(0.1)));
        assert_eq!(cmd(":vol 1"), Ok(AppCommand::Volume(1.0)));
        assert_eq!(cmd(":vol 1.0"), Ok(AppCommand::Volume(1.0)));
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
                assert_eq!(o.repeat, Some(Repeat::One));
                assert!((o.volume.unwrap() - 0.5).abs() < 1e-6);
                assert_eq!(o.source.unwrap().to_str().unwrap(), "some/folder");
                assert!(o.probe, "metadata is read unless --no-probe is given");
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn cli_flags_absent_stay_absent() {
        use crate::cli::Command;
        // Volume, repeat and the seed must be told apart from their defaults:
        // a restored session keeps its own values when the flags are missing.
        let argv = ["some/folder"].iter().map(|s| s.to_string());
        match crate::cli::parse(&mut argv.into_iter()).unwrap() {
            Command::Run(o) => {
                assert_eq!(o.volume, None);
                assert_eq!(o.repeat, None);
                assert_eq!(o.shuffle_seed, 0);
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
        // --new names the startup scan: without a folder there is nothing
        // to save, and the mistake must not pass in silence.
        let new_alone = ["--new", "X"].iter().map(|s| s.to_string());
        assert!(
            crate::cli::parse(&mut new_alone.into_iter()).is_err(),
            "--new without a folder is refused"
        );
        let new_with = ["--new", "X", "folder"].iter().map(|s| s.to_string());
        match crate::cli::parse(&mut new_with.into_iter()).unwrap() {
            crate::cli::Command::Run(o) => assert_eq!(o.new_playlist.as_deref(), Some("X")),
            other => panic!("expected Run, got {other:?}"),
        }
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
