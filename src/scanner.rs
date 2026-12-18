use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cue;
use crate::flac;

use symphonia::core::codecs::CODEC_TYPE_NULL;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, StandardTagKey};
use symphonia::core::probe::Hint;

use crate::archive;
use crate::m3u;
use crate::track::{is_audio_file, Track};

/// Recursively collect audio files under `root`, sorted by path.
pub fn scan_dir(root: &Path, max_depth: usize) -> Vec<Track> {
    let mut out = Vec::new();
    if root.is_file() {
        if is_audio_file(root) {
            out.push(Track::new(root.to_path_buf()));
        } else if m3u::is_playlist(root) {
            // A radio list handed straight to the scanner: every entry is a
            // track, paths resolved against the list's own directory.
            if let Ok(entries) = m3u::read_file(root) {
                out.extend(m3u::to_tracks(&entries, root.parent()));
            }
        } else if archive::is_archive(root) {
            if let Ok(inner) = archive::list_audio_entries(root) {
                for e in inner {
                    out.push(Track {
                        path: root.to_path_buf(),
                        entry: Some(e.name),
                        ..Default::default()
                    });
                }
            }
        }
        return expand_cues(out);
    }
    walk(root, 0, max_depth, &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    expand_cues(out)
}

/// Replace album images that ship a cue sheet with one pseudo-track per sheet
/// track: titles and performers come from the sheet, and each pseudo-track
/// carries the offset into the shared image where it starts. Images without a
/// sheet (or with a sheet that splits nothing) pass through untouched.
pub fn expand_cues(tracks: Vec<Track>) -> Vec<Track> {
    let mut cache: std::collections::HashMap<PathBuf, Vec<cue::CueSheet>> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(tracks.len());
    for t in tracks {
        let (container, image) = match &t.entry {
            Some(e) => (t.path.clone(), e.clone()),
            None => (
                t.path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf(),
                t.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
        };
        let sheets = cache
            .entry(container.clone())
            .or_insert_with(|| load_cues(&container, t.entry.is_some()));
        // An external sheet wins; a FLAC that carries the chart inside
        // itself is the fallback, and only for files on disk - entries
        // inside an archive are not opened for this.
        let external = sheets
            .iter()
            .find(|s| s.file.as_deref().is_some_and(|f| cue::same_name(f, &image)))
            .filter(|s| s.tracks.len() > 1)
            .cloned();
        let embedded = if external.is_none() && t.entry.is_none() && is_flac(&t.path) {
            flac::embedded_cue(&t.path).filter(|s| s.tracks.len() > 1)
        } else {
            None
        };
        let sheet = external.or(embedded);
        let Some(sheet) = sheet else {
            out.push(t);
            continue;
        };
        for (i, ct) in sheet.tracks.iter().enumerate() {
            let dur = match sheet.tracks.get(i + 1) {
                Some(n) => Some(n.offset_ms.saturating_sub(ct.offset_ms)),
                // A sheet that knows where the image ends - a FLAC lead-out
                // does - lengths the last pseudo-track exactly; a text sheet
                // does not, and only the probe knows it.
                None => sheet.end_ms.map(|e| e.saturating_sub(ct.offset_ms)),
            };
            out.push(Track {
                path: t.path.clone(),
                entry: t.entry.clone(),
                title: ct.title.clone(),
                artist: ct.performer.clone().or_else(|| sheet.artist.clone()),
                album: sheet.album.clone(),
                duration_ms: dur,
                start_offset_ms: Some(ct.offset_ms),
                file_size: t.file_size,
                ..Default::default()
            });
        }
    }
    out
}

/// Cue sheets sharing a container with the image: sibling files on disk, or
/// entries inside the archive. Unreadable or malformed sheets are skipped.
fn load_cues(container: &Path, in_archive: bool) -> Vec<cue::CueSheet> {
    let mut out = Vec::new();
    let mut push = |bytes: &[u8]| {
        if let Some(text) = cue::decode(bytes) {
            if let Some(sheet) = cue::parse(&text) {
                out.push(sheet);
            }
        }
    };
    if in_archive {
        let Ok(entries) = archive::list_all(container) else {
            return out;
        };
        for e in entries {
            if !e.name.to_ascii_lowercase().ends_with(".cue") {
                continue;
            }
            let Ok(src) = archive::open_entry(container, &e.name) else {
                continue;
            };
            let mut buf = Vec::new();
            // A sheet is text; anything bigger is not one.
            if src.take(4 << 20).read_to_end(&mut buf).is_ok() {
                push(&buf);
            }
        }
    } else {
        let Ok(rd) = std::fs::read_dir(container) else {
            return out;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if !path
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".cue")
            {
                continue;
            }
            if let Ok(buf) = std::fs::read(&path) {
                push(&buf);
            }
        }
    }
    out
}

fn is_flac(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("flac"))
}

/// `depth` counts how many directories deep the *contents* being listed are,
/// so `max_depth = 1` lists only the top-level folder's files.
fn walk(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<Track>) {
    if depth > max_depth {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return, // unreadable dir: skip silently
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Skip hidden files/dirs; a symlinked dir stays skipped (avoids
        // cycles), but a symlink to a file must still be a track.
        if name.starts_with('.') {
            continue;
        }
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        // On Unix the link reports itself: follow it once so a linked audio
        // file is found. Anything the link does not resolve to a plain file
        // (dirs, broken links) is skipped.
        let is_dir = if ft.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(m) if m.is_file() => false,
                Ok(_) | Err(_) => continue,
            }
        } else {
            ft.is_dir()
        };
        if is_dir {
            walk(&path, depth + 1, max_depth, out);
        } else if is_audio_file(&path) {
            let mut t = Track::new(path.clone());
            if let Ok(m) = std::fs::metadata(&path) {
                t.file_size = Some(m.len());
            }
            out.push(t);
        } else if m3u::is_playlist(&path) {
            // A radio list inside the scanned folder: its entries become
            // tracks of their own, relative paths against the list's
            // directory.
            if let Ok(entries) = m3u::read_file(&path) {
                out.extend(m3u::to_tracks(&entries, path.parent()));
            }
        } else if archive::is_archive(&path) {
            // Audio inside the archive becomes tracks of their own; the
            // archive itself is never touched beyond listing it.
            if let Ok(inner) = archive::list_audio_entries(&path) {
                for e in inner {
                    out.push(Track {
                        path: path.clone(),
                        entry: Some(e.name),
                        file_size: Some(e.packed),
                        ..Default::default()
                    });
                }
            }
        }
    }
}

/// Fill in tags/duration for tracks that are missing them. Mutates `tracks`.
/// Returns the number of tracks updated.
pub fn probe_all(tracks: &mut [Track]) -> usize {
    let mut n = 0;
    for t in tracks.iter_mut() {
        // Sizes on disk are free to read; the symphonia pass is only worth
        // its time while something is still missing.
        if t.file_size.is_none() && t.entry.is_none() {
            if let Ok(m) = std::fs::metadata(&t.path) {
                t.file_size = Some(m.len());
            }
        }
        if t.duration().is_some()
            && t.title.is_some()
            && t.artist.is_some()
            && t.sample_rate.is_some()
            && t.file_size.is_some()
        {
            continue;
        }
        if let Some(info) = probe_track(t) {
            if apply_probe_info(t, &info) {
                n += 1;
            }
        }
    }
    n
}

#[derive(Debug, Clone, Default)]
pub struct ProbeInfo {
    pub duration: Option<Duration>,
    pub tags: RawTags,
    pub sample_rate: Option<u32>,
}

/// Tag values as the probe found them, before they are merged into a Track.
#[derive(Debug, Default, Clone)]
pub struct RawTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    /// Kept apart from `artist` on purpose: a FLAC carrying only ALBUMARTIST
    /// must not let that key outrank a real ARTIST tag elsewhere in the
    /// packet.
    pub albumartist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
}

/// Read duration + tags for one track, whether it lives on disk or inside a
/// zip/rar archive. Returns None on error.
pub fn probe_track(t: &Track) -> Option<ProbeInfo> {
    match &t.entry {
        None => probe_file(&t.path),
        Some(entry) => {
            let source = archive::open_entry(&t.path, entry).ok()?;
            let ext = archive::entry_hint_ext(entry);
            probe_source(source, ext.as_deref())
        }
    }
}

/// Read duration + tags in a single symphonia pass. Returns None on error.
pub fn probe_file(path: &Path) -> Option<ProbeInfo> {
    let file = File::open(path).ok()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    probe_source(file, ext.as_deref())
}

fn probe_source<R>(source: R, ext: Option<&str>) -> Option<ProbeInfo>
where
    R: MediaSource + 'static,
{
    let mss = MediaSourceStream::new(Box::new(source), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = ext {
        hint.with_extension(ext);
    }

    let format_opts = FormatOptions {
        enable_gapless: true,
        ..Default::default()
    };
    let metadata_opts = MetadataOptions::default();

    let mut probed =
        match symphonia::default::get_probe().format(&hint, mss, &format_opts, &metadata_opts) {
            Ok(p) => p,
            Err(_) => return None,
        };

    let params = probed.format.default_track()?.codec_params.clone();
    if params.codec == CODEC_TYPE_NULL {
        return None;
    }

    // Duration: n_frames * time_base when the container reports it.
    let mut duration = params.time_base.zip(params.n_frames).map(|(base, frames)| {
        let t = base.calc_time(frames);
        Duration::from_secs(t.seconds) + Duration::from_nanos((t.frac * 1e9) as u64)
    });

    // Tags in front of the container (ID3v2 on an MP3) are read while probing,
    // so both places must be checked.
    let mut found = RawTags::default();
    if let Some(mut md) = probed.metadata.get() {
        merge_tags(&mut found, collect_tags(&mut md));
    }
    {
        let mut md = probed.format.metadata();
        merge_tags(&mut found, collect_tags(&mut md));
    }
    // Some containers (notably MP3 without a VBR header) report no frame count,
    // so decode-count as a fallback.
    if duration.is_none() {
        if let Some(tb) = params.time_base {
            duration = decode_duration(probed.format, tb);
        }
    }

    Some(ProbeInfo {
        duration,
        sample_rate: params.sample_rate,
        tags: found,
    })
}

fn decode_duration(
    mut format: Box<dyn FormatReader>,
    time_base: symphonia::core::units::TimeBase,
) -> Option<Duration> {
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::errors::Error;
    let codec_params = format.default_track()?.codec_params.clone();
    let mut decoder =
        match symphonia::default::get_codecs().make(&codec_params, &DecoderOptions::default()) {
            Ok(d) => d,
            Err(_) => return None,
        };
    let mut frames: u64 = 0;
    loop {
        match format.next_packet() {
            Ok(packet) => {
                if let Ok(buf) = decoder.decode(&packet) {
                    frames += buf.capacity() as u64;
                }
            }
            Err(Error::DecodeError(_)) => continue,
            Err(_) => break,
        }
    }
    if frames == 0 {
        return None;
    }
    let t = time_base.calc_time(frames);
    Some(Duration::from_secs(t.seconds) + Duration::from_nanos((t.frac * 1e9) as u64))
}

fn merge_tags(into: &mut RawTags, from: RawTags) {
    if into.title.is_none() {
        into.title = from.title;
    }
    if into.artist.is_none() {
        into.artist = from.artist;
    }
    if into.albumartist.is_none() {
        into.albumartist = from.albumartist;
    }
    if into.album.is_none() {
        into.album = from.album;
    }
    if into.year.is_none() {
        into.year = from.year;
    }
}

fn collect_tags(meta: &mut symphonia::core::meta::Metadata<'_>) -> RawTags {
    let mut found = RawTags::default();
    if let Some(rev) = meta.skip_to_latest() {
        for tag in rev.tags() {
            let value = match &tag.value {
                symphonia::core::meta::Value::String(s) => s.clone(),
                symphonia::core::meta::Value::UnsignedInt(n) => n.to_string(),
                symphonia::core::meta::Value::SignedInt(n) => n.to_string(),
                _ => continue,
            };
            if value.trim().is_empty() {
                continue;
            }
            match tag.std_key {
                Some(StandardTagKey::TrackTitle) if found.title.is_none() => {
                    found.title = Some(value)
                }
                Some(StandardTagKey::Artist) if found.artist.is_none() => {
                    found.artist = Some(value)
                }
                Some(StandardTagKey::AlbumArtist) if found.albumartist.is_none() => {
                    found.albumartist = Some(value)
                }
                Some(StandardTagKey::Album) if found.album.is_none() => found.album = Some(value),
                // symphonia has no Year key; ID3's TYER/TDAT land on Date.
                Some(StandardTagKey::Date) if found.year.is_none() => found.year = Some(value),
                _ => {}
            }
        }
    }
    found
}

/// Fill the gaps a probe found; true when something changed. The one place
/// probe results meet a Track, so the worker pool, `probe_all` and the
/// playback refresh cannot disagree about what a probe writes.
pub fn apply_probe_info(t: &mut Track, info: &ProbeInfo) -> bool {
    let mut touched = false;
    if let Some(off) = t.start_offset_ms {
        // Only the last pseudo-track lacks a length: the image's probed
        // duration is the album's, and this track's is what remains after
        // its start offset. Deltas from the sheet stay authoritative.
        if t.duration_ms.is_none() {
            if let Some(dur) = info.duration {
                t.set_duration(Some(dur.saturating_sub(Duration::from_millis(off))));
                touched = true;
            }
        }
    } else if t.duration_ms.is_none() && info.duration.is_some() {
        t.set_duration(info.duration);
        touched = true;
    }
    if t.title.is_none() {
        t.title = info.tags.title.clone();
        touched = true;
    }
    if t.artist.is_none() {
        t.artist = info.tags.artist.clone();
        touched = true;
    }
    if t.albumartist.is_none() {
        t.albumartist = info.tags.albumartist.clone();
        touched = true;
    }
    if t.album.is_none() {
        t.album = info.tags.album.clone();
        touched = true;
    }
    if t.year.is_none() {
        t.year = info.tags.year.clone();
        touched = true;
    }
    if t.sample_rate.is_none() && info.sample_rate.is_some() {
        t.sample_rate = info.sample_rate;
        touched = true;
    }
    touched
}

/// Expand `~` and make the path absolute without resolving symlinks.
pub fn normalize_path(p: &str) -> PathBuf {
    let path = if p == "~" {
        dirs_home()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(p))
    } else if let Some(rest) = p.strip_prefix("~/") {
        match dirs_home() {
            Some(h) => PathBuf::from(h).join(rest),
            None => PathBuf::from(p),
        }
    } else {
        PathBuf::from(p)
    };
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Expand `~` in user-supplied paths: `USERPROFILE` on Windows (`HOME` is
/// usually unset there), `HOME` elsewhere.
fn dirs_home() -> Option<String> {
    #[cfg(not(windows))]
    {
        std::env::var("HOME").ok().filter(|s| !s.is_empty())
    }
    #[cfg(windows)]
    {
        for var in ["USERPROFILE", "HOME"] {
            if let Ok(h) = std::env::var(var) {
                if !h.is_empty() {
                    return Some(h);
                }
            }
        }
        None
    }
}

/// Suggest a playlist name from a folder name.
pub fn suggest_playlist_name(root: &Path) -> String {
    root.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| String::from("playlist"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_TRACK_CUE: &str = "PERFORMER \"Al\"
TITLE \"Album\"
FILE \"img.wav\" WAVE
 TRACK 01 AUDIO
  TITLE \"One\"
  INDEX 01 00:00:00
 TRACK 02 AUDIO
  TITLE \"Two\"
  INDEX 01 00:02:00
";

    /// A radio list inside the scanned folder contributes its entries: URLs
    /// become stream tracks, relative paths resolve against the list.
    #[test]
    fn scan_picks_up_m3u_lists_inside_the_folder() {
        let dir = std::env::temp_dir().join(format!("kkmp_m3u_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("song.wav"), b"x").unwrap();
        std::fs::write(
            dir.join("radio.m3u"),
            "#EXTM3U\n#EXTINF:0,Named\nhttp://a/1\nsub/tone.wav\n",
        )
        .unwrap();
        let tracks = scan_dir(&dir, 2);
        let stream = tracks
            .iter()
            .find(|t| t.is_stream())
            .expect("the station is a track of its own");
        assert_eq!(stream.display_title(), "Named");
        let local = tracks
            .iter()
            .find(|t| t.path.ends_with("sub/tone.wav"))
            .expect("the local entry is a track too");
        assert_eq!(
            local.path,
            dir.join("sub/tone.wav"),
            "relative targets resolve against the list's directory"
        );
        assert_eq!(
            tracks.len(),
            3,
            "song.wav plus the list's two entries; the list file itself is not a track"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A symlink to an audio file is a track; a symlink to a directory is
    /// still skipped (the cycle guard).
    #[cfg(unix)]
    #[test]
    fn symlinked_audio_files_are_scanned_but_linked_dirs_are_not() {
        let dir = std::env::temp_dir().join(format!("kkmp_symlink_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::write(dir.join("real/song.wav"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("real/song.wav"), dir.join("linked.wav")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("linked-dir")).unwrap();
        let tracks = scan_dir(&dir, 2);
        let names: Vec<String> = tracks
            .iter()
            .map(|t| {
                t.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        let has = |n: &str| names.iter().any(|x| x == n);
        assert!(has("song.wav"), "the real file is found: {names:?}");
        assert!(
            has("linked.wav"),
            "a symlink to a file is a track: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("linked-dir")),
            "a linked dir must not be walked (cycles): {names:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_sibling_cue_expands_the_image_into_pseudo_tracks() {
        let dir = std::env::temp_dir().join(format!("kkmp_cue_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("img.wav"), b"x").unwrap();
        std::fs::write(dir.join("img.cue"), TWO_TRACK_CUE).unwrap();
        let tracks = scan_dir(&dir, 1);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title.as_deref(), Some("One"));
        assert_eq!(tracks[0].artist.as_deref(), Some("Al"));
        assert_eq!(tracks[0].album.as_deref(), Some("Album"));
        assert_eq!(tracks[0].start_offset_ms, Some(0));
        assert_eq!(tracks[1].title.as_deref(), Some("Two"));
        assert_eq!(tracks[1].start_offset_ms, Some(2_000));
        // The last track's length is the image's, and only the probe knows it.
        assert_eq!(tracks[1].duration_ms, None);
        assert_eq!(tracks[0].duration_ms, Some(2_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_image_without_a_cue_stays_one_track() {
        let dir = std::env::temp_dir().join(format!("kkmp_nocue_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("img.wav"), b"x").unwrap();
        // A sheet for some *other* image: it must not touch this one.
        std::fs::write(
            dir.join("other.cue"),
            TWO_TRACK_CUE.replace("img.wav", "gone.wav"),
        )
        .unwrap();
        let tracks = scan_dir(&dir, 1);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].start_offset_ms, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A minimal FLAC carrying a three-track CUESHEET block: 44.1 kHz,
    /// tracks at 0, 15 s and 30 s, lead-out at 45 s.
    fn embedded_cue_flac() -> Vec<u8> {
        fn track(offset: u64, number: u8) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(&offset.to_be_bytes());
            v.push(number);
            v.extend_from_slice(&[0u8; 12]); // ISRC
            v.extend_from_slice(&[0u8; 14]); // type + pre-emphasis + reserved
            v.push(1); // one index point
            v.extend_from_slice(&0u64.to_be_bytes());
            v.push(1);
            v.extend_from_slice(&[0u8; 3]);
            v
        }
        let mut chart = vec![0u8; 128]; // catalog
        chart.extend_from_slice(&0u64.to_be_bytes()); // lead-in
        chart.extend_from_slice(&[0u8; 259]); // CD flag + reserved
        chart.push(4); // three tracks plus the lead-out
        chart.extend(track(0, 1));
        chart.extend(track(661_500, 2));
        chart.extend(track(1_323_000, 3));
        chart.extend(track(1_984_500, 170));
        let mut info = vec![0u8; 34];
        info[10..14].copy_from_slice(&(44_100u32 << 12).to_be_bytes());
        let mut out = b"fLaC".to_vec();
        out.push(0);
        out.extend_from_slice(&(info.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(&info);
        out.push(0x80 | 5);
        out.extend_from_slice(&(chart.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(&chart);
        out
    }

    #[test]
    fn an_embedded_cue_splits_a_flac_like_a_sibling_sheet() {
        let dir = std::env::temp_dir().join(format!("kkmp_embedded_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("album.flac"), embedded_cue_flac()).unwrap();
        let tracks = scan_dir(&dir, 1);
        assert_eq!(tracks.len(), 3, "the embedded chart splits the file");
        assert_eq!(tracks[0].title.as_deref(), Some("Track 01"));
        assert_eq!(tracks[0].start_offset_ms, Some(0));
        assert_eq!(tracks[1].start_offset_ms, Some(15_000));
        assert_eq!(tracks[1].duration_ms, Some(15_000));
        // The lead-out gives the last track an exact length.
        assert_eq!(tracks[2].duration_ms, Some(15_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A 7z holding the image and its sheet: expansion must look inside too.
    fn make_cued_7z(dir: &Path) -> PathBuf {
        let path = dir.join("album.7z");
        let file = File::create(&path).unwrap();
        let mut w = sevenz_rust2::ArchiveWriter::new(file).unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("img.wav"),
            Some(std::io::Cursor::new(vec![7u8; 1000])),
        )
        .unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("img.cue"),
            Some(std::io::Cursor::new(TWO_TRACK_CUE.as_bytes().to_vec())),
        )
        .unwrap();
        w.finish().unwrap();
        path
    }

    #[test]
    fn a_cue_inside_a_7z_expands_the_entry_too() {
        let dir = std::env::temp_dir().join(format!("kkmp_cue7z_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let archive = make_cued_7z(&dir);
        let tracks = scan_dir(&dir, 1);
        assert_eq!(tracks.len(), 2);
        assert!(tracks.iter().all(|t| t.path == archive));
        assert!(tracks.iter().all(|t| t.entry.as_deref() == Some("img.wav")));
        assert_eq!(tracks[0].title.as_deref(), Some("One"));
        assert_eq!(tracks[1].start_offset_ms, Some(2_000));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn is_audio_file_checks_extension_case() {
        assert!(is_audio_file(Path::new("a.mp3")));
        assert!(is_audio_file(Path::new("a.FLAC")));
        assert!(!is_audio_file(Path::new("a.txt")));
        assert!(!is_audio_file(Path::new("noext")));
    }

    #[test]
    fn scan_finds_only_audio_and_sorts() {
        let dir = std::env::temp_dir().join(format!("kkmp_scan_{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        for f in ["b.mp3", "a.flac", "notes.txt", ".hidden.mp3"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        std::fs::write(sub.join("c.wav"), b"x").unwrap();
        let mut found = scan_dir(&dir, 4);
        let names: Vec<String> = found
            .iter()
            .map(|t| {
                t.path
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(names, vec!["a.flac", "b.mp3", "sub/c.wav"]);
        found[0].set_duration(Some(Duration::from_millis(1500)));
        assert!(found.iter().any(|t| t.duration_ms.is_some()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
