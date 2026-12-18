//! What a FLAC file says about itself.
//!
//! A rip of a whole album is often stored as a single FLAC with the track
//! layout embedded in the file: RFC 9639 section 8.7 defines a CUESHEET
//! metadata block holding the same track/index structure a `.cue` sheet
//! carries as text. Without reading it, such an album shows up as one long
//! untitled track even though the file knows exactly where each track
//! begins. This module walks the metadata blocks of a FLAC file on disk and
//! turns such an embedded chart into the same [`CueSheet`] a sibling `.cue`
//! file would produce.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::cue::{CueSheet, CueTrack};

/// The metadata block types this module cares about while walking. RFC 9639
/// section 8.1: the high bit of the first header byte is the last-block flag,
/// the low seven are the type.
const STREAMINFO: u8 = 0;
const CUESHEET: u8 = 5;

/// The embedded cue sheet of a FLAC file, if it carries one.
///
/// Only the metadata at the head of the file is read: block contents that
/// are not needed - picture blocks run to megabytes - are skipped by
/// seeking. Files that are not FLAC, carry no CUESHEET block, or carry a
/// chart that splits nothing come back as `None`.
pub fn embedded_cue(path: &Path) -> Option<CueSheet> {
    let mut file = File::open(path).ok()?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).ok()?;
    if &magic != b"fLaC" {
        return None;
    }
    let mut sample_rate = None;
    let mut chart = None;
    // A bound on the walk keeps a malformed file from costing unbounded I/O;
    // real files carry a handful of blocks.
    for _ in 0..256 {
        let mut hdr = [0u8; 4];
        if file.read_exact(&mut hdr).is_err() {
            break;
        }
        let last = hdr[0] & 0x80 != 0;
        let kind = hdr[0] & 0x7f;
        let len = (usize::from(hdr[1]) << 16) | (usize::from(hdr[2]) << 8) | usize::from(hdr[3]);
        let mut consumed = 0;
        match kind {
            STREAMINFO if sample_rate.is_none() => {
                // The sample rate is the top 20 bits of the four bytes at
                // offset 10 (RFC 9639 section 8.2); the block is 34 bytes,
                // so a short read means the file is malformed anyway.
                let mut info = vec![0u8; len.min(34)];
                if file.read_exact(&mut info).is_ok() && info.len() >= 14 {
                    let hz = u32::from_be_bytes([info[10], info[11], info[12], info[13]]) >> 12;
                    if (8_000..=384_000).contains(&hz) {
                        sample_rate = Some(hz);
                    }
                }
                consumed = info.len();
            }
            CUESHEET if chart.is_none() => {
                // A real chart is far below this; the bound also keeps a
                // lying block length from turning into a huge allocation.
                if len <= 1 << 20 {
                    let mut buf = vec![0u8; len];
                    if file.read_exact(&mut buf).is_ok() {
                        consumed = len;
                        chart = Some(buf);
                    }
                }
            }
            _ => {}
        }
        let skipped = len - consumed;
        if skipped > 0 && file.seek(SeekFrom::Current(skipped as i64)).is_err() {
            break;
        }
        if last {
            break;
        }
    }
    let (chart, sample_rate) = (chart?, sample_rate?);
    parse_chart(&chart, sample_rate)
}

/// Turn a CUESHEET block body into a sheet. The block carries no text, so
/// titles are synthesised from the track position, and the lead-out track -
/// which marks where the audio ends rather than being a track itself -
/// becomes `end_ms`.
fn parse_chart(body: &[u8], sample_rate: u32) -> Option<CueSheet> {
    // RFC 9639 section 8.7: a 128-byte catalog, the 64-bit lead-in sample
    // count, the CD flag plus 258.875 reserved bytes (259 together), then
    // the 8-bit track count.
    const HEADER: usize = 128 + 8 + 259;
    if body.len() < HEADER + 1 {
        return None;
    }
    let count = body[HEADER];
    if count == 0 {
        return None;
    }
    let mut sheet = CueSheet {
        file: None,
        album: None,
        artist: None,
        tracks: Vec::new(),
        end_ms: None,
    };
    let mut off = HEADER + 1;
    let mut lead_out = None;
    for _ in 0..count {
        // One track (section 8.7.1): an 8-byte offset, the 1-byte number, a
        // 12-byte ISRC, type plus pre-emphasis plus 13.75 reserved bytes
        // (14 together), the 1-byte index count - then the index points.
        if off + 36 > body.len() {
            return None;
        }
        let number = body[off + 8];
        let index_count = body[off + 35];
        let offset = u64::from_be_bytes(body[off..off + 8].try_into().unwrap());
        off += 36;
        // A CD track's first index point may be the pre-gap (number 0); the
        // track's audio starts at index 1, whose offset is relative to the
        // track offset.
        let mut audio = None;
        for _ in 0..index_count {
            if off + 12 > body.len() {
                return None;
            }
            let idx_offset = u64::from_be_bytes(body[off..off + 8].try_into().unwrap());
            let idx_number = body[off + 8];
            if idx_number == 1 {
                audio = Some(offset.saturating_add(idx_offset));
            }
            off += 12;
        }
        // The lead-out marks the end of the audio: number 170 for CD-DA, 255
        // otherwise, and it carries no index points.
        if number == 170 || number == 255 {
            lead_out = Some(offset);
            continue;
        }
        sheet.tracks.push(CueTrack {
            title: Some(format!("Track {:02}", sheet.tracks.len() + 1)),
            performer: None,
            offset_ms: to_ms(audio.unwrap_or(offset), sample_rate),
        });
    }
    sheet.end_ms = lead_out.map(|s| to_ms(s, sample_rate));
    if sheet.tracks.is_empty() {
        return None;
    }
    Some(sheet)
}

fn to_ms(samples: u64, sample_rate: u32) -> u64 {
    // u128 so a chart claiming absurd sample counts cannot overflow.
    ((samples as u128) * 1000 / u128::from(sample_rate)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The CUESHEET block metaflac 1.4.2 wrote for a three-track sheet over
    /// a 44.1 kHz file (tracks at 0, 15 s and 30 s, lead-out at 45 s), kept
    /// byte for byte: the parser is checked against what a real encoder
    /// produces, not against this module's own idea of the format.
    const REAL_BLOCK: &str = "\
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000158888000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000000000000 \
        00000000000000000000000400000000 \
        00000000010000000000000000000000 \
        00000000000000000000000000000001 \
        00000000000000000100000000000000 \
        000a17fc020000000000000000000000 \
        00000000000000000000000000000001 \
        00000000000000000100000000000000 \
        00142ff8030000000000000000000000 \
        00000000000000000000000000000001 \
        00000000000000000100000000000000 \
        001e47f4aa0000000000000000000000 \
        00000000000000000000000000000000";

    fn unhex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .flat_map(|chunk| {
                chunk.as_bytes().chunks(2).map(|p| {
                    let hi = (p[0] as char).to_digit(16).unwrap() as u8;
                    let lo = (p[1] as char).to_digit(16).unwrap() as u8;
                    hi << 4 | lo
                })
            })
            .collect()
    }

    /// A STREAMINFO block whose sample rate is 44.1 kHz: the top 20 bits of
    /// the four bytes at offset 10 hold it.
    fn streaminfo_44k() -> Vec<u8> {
        let mut info = vec![0u8; 34];
        info[10..14].copy_from_slice(&(44_100u32 << 12).to_be_bytes());
        info
    }

    /// One CUESHEET track record with the given number and index points.
    fn track_record(offset: u64, number: u8, indexes: &[(u64, u8)]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&offset.to_be_bytes());
        v.push(number);
        v.extend_from_slice(&[0u8; 12]); // ISRC
        v.extend_from_slice(&[0u8; 14]); // type + pre-emphasis + reserved
        v.push(indexes.len() as u8);
        for (off, num) in indexes {
            v.extend_from_slice(&off.to_be_bytes());
            v.push(*num);
            v.extend_from_slice(&[0u8; 3]); // reserved
        }
        v
    }

    /// A chart body with the given track records.
    fn chart_body(tracks: &[Vec<u8>]) -> Vec<u8> {
        let mut chart = vec![0u8; 128]; // catalog
        chart.extend_from_slice(&0u64.to_be_bytes()); // lead-in
        chart.extend_from_slice(&[0u8; 259]); // CD flag + reserved
        chart.push(tracks.len() as u8);
        for t in tracks {
            chart.extend_from_slice(t);
        }
        chart
    }

    /// A whole FLAC file: marker, the given blocks, then audio bytes.
    fn flac_file(blocks: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut out = b"fLaC".to_vec();
        for (i, (kind, body)) in blocks.iter().enumerate() {
            let last = i + 1 == blocks.len();
            out.push(if last { 0x80 | kind } else { *kind });
            out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
            out.extend_from_slice(body);
        }
        out.extend_from_slice(b"audio bytes nobody decodes during a scan");
        out
    }

    #[test]
    fn a_real_cuesheet_block_becomes_a_sheet() {
        let sheet = parse_chart(&unhex(REAL_BLOCK), 44_100).expect("a real block parses");
        assert_eq!(sheet.tracks.len(), 3, "the lead-out is not a track");
        assert_eq!(sheet.tracks[0].offset_ms, 0);
        assert_eq!(sheet.tracks[1].offset_ms, 15_000);
        assert_eq!(sheet.tracks[2].offset_ms, 30_000);
        assert_eq!(sheet.tracks[0].title.as_deref(), Some("Track 01"));
        assert_eq!(sheet.tracks[2].title.as_deref(), Some("Track 03"));
        // The lead-out offset is where the audio ends.
        assert_eq!(sheet.end_ms, Some(45_000));
    }

    #[test]
    fn a_pre_gap_track_starts_at_its_audio_index() {
        // A CD track whose first index point is the pre-gap: audio starts
        // at index 1, 588 samples (one CD frame) into the track.
        let body = chart_body(&[
            track_record(0, 1, &[(0, 0), (588, 1)]),
            track_record(100_000, 170, &[]),
        ]);
        let sheet = parse_chart(&body, 44_100).expect("parses");
        assert_eq!(sheet.tracks.len(), 1);
        assert_eq!(sheet.tracks[0].offset_ms, 588 * 1000 / 44_100);
    }

    #[test]
    fn a_file_is_walked_to_its_embedded_chart() {
        let dir = std::env::temp_dir().join(format!("kkmp_flac_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("album.flac");
        std::fs::write(
            &path,
            flac_file(&[
                (STREAMINFO, streaminfo_44k()),
                (
                    CUESHEET,
                    chart_body(&[
                        track_record(0, 1, &[(0, 1)]),
                        track_record(661_500, 2, &[(0, 1)]),
                        track_record(1_323_000, 170, &[]),
                    ]),
                ),
            ]),
        )
        .unwrap();
        let sheet = embedded_cue(&path).expect("the embedded chart is found");
        assert_eq!(sheet.tracks.len(), 2);
        assert_eq!(sheet.tracks[1].offset_ms, 15_000);
        assert_eq!(sheet.end_ms, Some(30_000));

        // An unneeded block between the two: the walk must skip its bytes
        // without reading them, and still find the chart.
        let path2 = dir.join("picture.flac");
        std::fs::write(
            &path2,
            flac_file(&[
                (STREAMINFO, streaminfo_44k()),
                (2, vec![0xab; 5000]), // APPLICATION stand-in for a picture block
                (
                    CUESHEET,
                    chart_body(&[
                        track_record(0, 1, &[(0, 1)]),
                        track_record(441_000, 2, &[(0, 1)]),
                        track_record(882_000, 170, &[]),
                    ]),
                ),
            ]),
        )
        .unwrap();
        assert!(
            embedded_cue(&path2).is_some(),
            "a skipped block does not hide the chart"
        );

        // Not a FLAC, and a FLAC without a chart: both are simply None.
        let plain = dir.join("plain.mp3");
        std::fs::write(&plain, b"not flac at all").unwrap();
        assert!(embedded_cue(&plain).is_none());
        let no_chart = dir.join("nochart.flac");
        std::fs::write(&no_chart, flac_file(&[(STREAMINFO, streaminfo_44k())])).unwrap();
        assert!(embedded_cue(&no_chart).is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_malformed_chart_is_ignored() {
        assert!(parse_chart(&[0u8; 10], 44_100).is_none(), "too short");
        assert!(parse_chart(&chart_body(&[]), 44_100).is_none(), "no tracks");
        // A track count that lies about the records that follow.
        let mut lying = chart_body(&[track_record(0, 1, &[(0, 1)])]);
        lying[128 + 8 + 259] = 5;
        assert!(
            parse_chart(&lying, 44_100).is_none(),
            "a truncated chart is ignored"
        );
    }
}
