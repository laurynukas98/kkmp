//! `.m3u` / `.m3u8` playlist parsing — the format internet radio lists are
//! distributed in.
//!
//! An M3U file is a plain-text list: one target per line (a URL for a stream,
//! a path for a file), optionally preceded by an `#EXTINF` line whose text
//! after the comma is the display name. Comments (`#...`) and blank lines are
//! ignored. Anything else in the file is tolerated, not fatal: a radio list
//! written by someone else's tool should still load.

/// One entry of an M3U file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct M3uEntry {
    /// The target exactly as written: an `http://` URL, or a path that may be
    /// relative to the playlist file's own directory.
    pub target: String,
    /// The `#EXTINF` display name, when the file gave one.
    pub name: Option<String>,
}

/// True for the extensions this crate treats as M3U playlists.
pub fn is_playlist(path: &std::path::Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("m3u") | Some("m3u8")
    )
}

/// Parse an M3U file's text. Order is preserved; targets and names are
/// trimmed, and a name that is only whitespace counts as none.
pub fn parse(text: &str) -> Vec<M3uEntry> {
    let mut out = Vec::new();
    let mut pending_name: Option<String> = None;
    // A leading BOM would otherwise become part of the first line.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            // #EXTINF:<seconds>,<title> — the title is the display name.
            if let Some(info) = rest
                .strip_prefix("EXTINF:")
                .or(rest.strip_prefix("extinf:"))
            {
                let title = match info.split_once(',') {
                    Some((_, t)) => t.trim().to_string(),
                    None => String::new(),
                };
                pending_name = Some(title);
            }
            // Every other directive (#EXTM3U, #EXTGRP, unknown tags) is
            // ignored, but it must not swallow a pending name either.
            continue;
        }
        let target = line.to_string();
        let name = pending_name.take().filter(|s| !s.trim().is_empty());
        out.push(M3uEntry { target, name });
    }
    out
}

/// Read and parse an M3U file. IO errors come back as strings so callers can
/// put them straight into the status line.
pub fn read_file(path: &std::path::Path) -> Result<Vec<M3uEntry>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(parse(&String::from_utf8_lossy(&bytes)))
}

use std::path::Path;

/// Turn parsed entries into tracks. A URL entry becomes a stream track named
/// after its `#EXTINF` name, or its host when the list gave none; a path
/// entry resolves against `base` - the playlist file's own directory - when
/// it is relative, and is used as written when it is absolute.
pub fn to_tracks(entries: &[M3uEntry], base: Option<&Path>) -> Vec<crate::track::Track> {
    use crate::track::Track;
    entries
        .iter()
        .map(|e| {
            if crate::stream::is_stream(Path::new(&e.target)) {
                let mut t = Track::new(&e.target);
                t.title = Some(
                    e.name
                        .clone()
                        .unwrap_or_else(|| host_of(&e.target).unwrap_or_else(|| "radio".into())),
                );
                t
            } else {
                let target = Path::new(&e.target);
                let resolved = if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    base.map(|b| b.join(target))
                        .unwrap_or_else(|| target.to_path_buf())
                };
                let mut t = Track::new(resolved);
                t.title = e.name.clone();
                t
            }
        })
        .collect()
}

/// The host part of a stream URL, for naming a station the list left bare.
fn host_of(url: &str) -> Option<String> {
    crate::stream::parse_http_url(url).ok().map(|p| p.host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_targets_keep_their_order() {
        let text = "#EXTM3U\nhttp://a/1\n\nhttp://b/2\n";
        let entries = parse(text);
        assert_eq!(
            entries,
            vec![
                M3uEntry {
                    target: "http://a/1".into(),
                    name: None
                },
                M3uEntry {
                    target: "http://b/2".into(),
                    name: None
                },
            ]
        );
    }

    #[test]
    fn extinf_names_the_next_target() {
        let text = "#EXTM3U\n#EXTINF:0,Station One - https://a\nhttp://a\n#EXTINF:-1,Second\n/local/path.mp3\n";
        let entries = parse(text);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name.as_deref(), Some("Station One - https://a"));
        assert_eq!(entries[1].name.as_deref(), Some("Second"));
        assert_eq!(entries[1].target, "/local/path.mp3");
    }

    #[test]
    fn extinf_without_a_comma_is_a_nameless_entry() {
        let entries = parse("#EXTINF:123\nhttp://a\n");
        assert_eq!(entries[0].name, None);
        assert_eq!(entries[0].target, "http://a");
    }

    #[test]
    fn windows_line_endings_and_a_bom_are_tolerated() {
        let text = "\u{feff}#EXTM3U\r\n#EXTINF:0,Named\r\nhttp://a\r\n";
        let entries = parse(text);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].target, "http://a");
        assert_eq!(entries[0].name.as_deref(), Some("Named"));
    }

    #[test]
    fn a_pending_name_survives_other_directives() {
        // #EXTINF names the next *target*; directives in between (a tag this
        // crate does not know) neither consume nor reset it.
        let entries = parse("#EXTINF:0,Dangling\n#EXTGRP:x\nhttp://a\n");
        assert_eq!(entries[0].name.as_deref(), Some("Dangling"));
        // A trailing EXTINF with no target after it names nothing.
        let entries = parse("http://a\n#EXTINF:0,x\n");
        assert_eq!(entries[0].name, None, "a trailing EXTINF names nothing");
    }

    #[test]
    fn playlist_detection_covers_both_extensions() {
        assert!(is_playlist(std::path::Path::new("a/b.M3U8")));
        assert!(is_playlist(std::path::Path::new("x.m3u")));
        assert!(!is_playlist(std::path::Path::new("x.mp3")));
        assert!(!is_playlist(std::path::Path::new("noext")));
    }
}
