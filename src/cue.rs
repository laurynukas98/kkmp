//! Cue-sheet awareness.
//!
//! A rip often stores a whole album as one image plus a `.cue` sheet that
//! describes the tracks inside it. A scanner only sees one file, so without
//! this the album shows up as a single untitled track whose metadata lives in
//! the sheet (or in `cue_trackNN_*` tag keys) instead of the image.
//!
//! The sheet is parsed into [`CueSheet`]; the scanner then replaces the image
//! with one pseudo-track per sheet track, each carrying the offset into the
//! shared image where it starts ([`crate::track::Track::start_offset_ms`]).

use std::path::Path;

/// One TRACK block of a sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueTrack {
    pub title: Option<String>,
    pub performer: Option<String>,
    /// Offset of `INDEX 01` from the start of the image, in milliseconds.
    pub offset_ms: u64,
}

/// A parsed sheet: the image it describes plus its tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CueSheet {
    /// The image file name as written in the `FILE` line.
    pub file: Option<String>,
    /// The sheet-level TITLE, i.e. the album name.
    pub album: Option<String>,
    /// The sheet-level PERFORMER, i.e. the album artist: tracks without their
    /// own PERFORMER fall back to it.
    pub artist: Option<String>,
    pub tracks: Vec<CueTrack>,
    /// Where the image ends, in milliseconds, when the sheet knows it. A
    /// sheet parsed from text never does - only the probe or a FLAC lead-out
    /// track can say - so this is `None` for those and lets the scanner give
    /// the last pseudo-track an exact length instead of "unknown".
    pub end_ms: Option<u64>,
}

/// Decode cue-sheet bytes: UTF-8 with or without a BOM, or UTF-16 LE/BE with
/// one - rippers still write both, and a BOM shown as `ï»¿` breaks parsing.
pub fn decode(bytes: &[u8]) -> Option<String> {
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => Some(String::from_utf8_lossy(rest).into_owned()),
        [0xFF, 0xFE, rest @ ..] => Some(String::from_utf16_lossy(
            &rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<u16>>(),
        )),
        [0xFE, 0xFF, rest @ ..] => Some(String::from_utf16_lossy(
            &rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect::<Vec<u16>>(),
        )),
        _ => Some(String::from_utf8_lossy(bytes).into_owned()),
    }
}

/// Parse sheet text into a [`CueSheet`]. `None` when there is no FILE line or
/// no track at all - an unusable sheet is simply ignored by the scanner.
pub fn parse(text: &str) -> Option<CueSheet> {
    let mut sheet = CueSheet {
        file: None,
        album: None,
        artist: None,
        tracks: Vec::new(),
        end_ms: None,
    };
    for raw in text.lines() {
        let line = raw.trim();
        let (key, rest) = match line.split_once([' ', '\t']) {
            Some((k, r)) => (k, r.trim()),
            None => (line, ""),
        };
        let key = key.to_ascii_uppercase();
        match key.as_str() {
            "FILE" => {
                if let Some(f) = quoted_value(rest) {
                    sheet.file = Some(f.to_string());
                }
            }
            "TITLE" => {
                // A malformed line is skipped, not fatal: one broken sheet
                // line must not cost the whole album.
                let Some(t) = quoted(rest) else { continue };
                if sheet.tracks.is_empty() {
                    sheet.album = Some(t.to_string());
                } else if let Some(last) = sheet.tracks.last_mut() {
                    last.title = Some(t.to_string());
                }
            }
            "PERFORMER" => {
                let Some(p) = quoted(rest) else { continue };
                match sheet.tracks.last_mut() {
                    Some(last) => last.performer = Some(p.to_string()),
                    // Before the first TRACK this is the album artist.
                    None => sheet.artist = Some(p.to_string()),
                }
            }
            "TRACK" => {
                sheet.tracks.push(CueTrack {
                    title: None,
                    performer: None,
                    offset_ms: 0,
                });
            }
            "INDEX" => {
                // Only the first INDEX of a track is the track start.
                let mut it = rest.split_whitespace();
                let (Some(num), Some(at)) = (it.next(), it.next()) else {
                    continue;
                };
                if num != "01" || sheet.tracks.is_empty() {
                    continue;
                }
                let last = sheet.tracks.last_mut()?;
                if last.offset_ms != 0 {
                    continue;
                }
                let mut p = at.split(':');
                let (Some(mm), Some(ss), Some(ff)) = (p.next(), p.next(), p.next()) else {
                    continue;
                };
                let (Ok(mm), Ok(ss), Ok(ff)) =
                    (mm.parse::<u64>(), ss.parse::<u64>(), ff.parse::<u64>())
                else {
                    continue;
                };
                // INDEX frames are 1/75 s, not hundredths.
                last.offset_ms = mm * 60_000 + ss * 1_000 + ff * 1_000 / 75;
            }
            _ => {}
        }
    }
    if sheet.file.is_none() || sheet.tracks.is_empty() {
        return None;
    }
    Some(sheet)
}

/// `"..."` -> `...`; unquoted values are taken as-is when present.
fn quoted(s: &str) -> Option<&str> {
    let s = s.trim();
    let s = s.strip_prefix('"').unwrap_or(s);
    let s = s.strip_suffix('"').unwrap_or(s);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Like [`quoted`], but for values followed by a type token (`FILE "x" WAVE`):
/// the closing quote, not the end of the line, ends the value.
fn quoted_value(s: &str) -> Option<&str> {
    let s = s.trim();
    match s.strip_prefix('"') {
        Some(inner) => {
            let (v, _) = inner.split_once('"')?;
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
        None => {
            let v = s.split_whitespace().next()?;
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        }
    }
}

/// Cue `FILE` values are usually the bare image name; accept a stray path too.
pub fn same_name(cue_file: &str, image: &str) -> bool {
    let norm = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    };
    let a = norm(Path::new(cue_file));
    let b = norm(Path::new(image));
    !a.is_empty() && a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_sheet_with_bom_cd_frames_and_track_metadata() {
        let text = "\u{feff}REM DATE 2021.12.31\n\
            PERFORMER \"Alstroemeria Records\"\n\
            TITLE \"So Many Colours\"\n\
            FILE \"Alstroemeria Records - So Many Colours.flac\" WAVE\n\
              TRACK 01 AUDIO\n\
                TITLE \"So Many Colours\"\n\
                PERFORMER \"yukina\"\n\
                INDEX 01 00:00:00\n\
              TRACK 02 AUDIO\n\
                TITLE \"Closing Refrain\"\n\
                PERFORMER \"nomico\"\n\
                INDEX 01 04:00:38\n";
        let sheet = parse(text).expect("a well-formed sheet parses");
        assert_eq!(
            sheet.file.as_deref(),
            Some("Alstroemeria Records - So Many Colours.flac")
        );
        assert_eq!(sheet.album.as_deref(), Some("So Many Colours"));
        assert_eq!(sheet.tracks.len(), 2);
        assert_eq!(sheet.tracks[0].offset_ms, 0);
        assert_eq!(sheet.tracks[0].title.as_deref(), Some("So Many Colours"));
        assert_eq!(sheet.tracks[0].performer.as_deref(), Some("yukina"));
        // 04:00:38 -> 4 min + 0 s + 38/75 s.
        assert_eq!(sheet.tracks[1].offset_ms, 4 * 60_000 + 38 * 1_000 / 75);
        assert_eq!(sheet.tracks[1].title.as_deref(), Some("Closing Refrain"));
    }

    #[test]
    fn a_sheet_without_tracks_or_file_is_rejected() {
        assert!(parse("PERFORMER \"x\"\nTITLE \"y\"\n").is_none());
        assert!(parse("TRACK 01 AUDIO\n INDEX 01 00:00:00\n").is_none());
    }

    #[test]
    fn utf16_sheets_decode_in_both_endians() {
        let le: Vec<u8> = std::iter::once(0xFFu8)
            .chain(std::iter::once(0xFE))
            .chain(
                "FILE \"a.flac\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:01:00\n"
                    .encode_utf16()
                    .flat_map(|c| c.to_le_bytes()),
            )
            .collect();
        let sheet = parse(&decode(&le).unwrap()).expect("utf16le sheet");
        assert_eq!(sheet.tracks[0].offset_ms, 1_000);

        let be: Vec<u8> = std::iter::once(0xFEu8)
            .chain(std::iter::once(0xFF))
            .chain(
                "FILE \"a.flac\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:02:00\n"
                    .encode_utf16()
                    .flat_map(|c| c.to_be_bytes()),
            )
            .collect();
        let sheet = parse(&decode(&be).unwrap()).expect("utf16be sheet");
        assert_eq!(sheet.tracks[0].offset_ms, 2_000);
    }

    #[test]
    fn file_names_match_ignoring_case_and_directories() {
        assert!(same_name("IMG.FLAC", "img.flac"));
        assert!(same_name("dir/img.flac", "img.flac"));
        assert!(!same_name("other.flac", "img.flac"));
    }
}
