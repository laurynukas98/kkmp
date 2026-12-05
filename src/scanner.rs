use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use symphonia::core::codecs::CODEC_TYPE_NULL;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::{MetadataOptions, StandardTagKey};
use symphonia::core::probe::Hint;

use crate::archive;
use crate::track::{is_audio_file, Track};

/// Recursively collect audio files under `root`, sorted by path.
pub fn scan_dir(root: &Path, max_depth: usize) -> Vec<Track> {
    let mut out = Vec::new();
    if root.is_file() {
        if is_audio_file(root) {
            out.push(Track::new(root.to_path_buf()));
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
        return out;
    }
    walk(root, 0, max_depth, &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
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
        // Skip hidden files/dirs and symlinked dirs (avoids cycles).
        if name.starts_with('.') {
            continue;
        }
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if ft.is_dir() {
            walk(&path, depth + 1, max_depth, out);
        } else if ft.is_file() && is_audio_file(&path) {
            let mut t = Track::new(path.clone());
            if let Ok(m) = std::fs::metadata(&path) {
                t.file_size = Some(m.len());
            }
            out.push(t);
        } else if ft.is_file() && archive::is_archive(&path) {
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
            let mut touched = false;
            if t.duration_ms.is_none() && info.duration.is_some() {
                t.set_duration(info.duration);
                touched = true;
            }
            if t.title.is_none() && info.title.is_some() {
                t.title = info.title;
                touched = true;
            }
            if t.artist.is_none() && info.artist.is_some() {
                t.artist = info.artist;
                touched = true;
            }
            if t.album.is_none() && info.album.is_some() {
                t.album = info.album;
                touched = true;
            }
            if t.year.is_none() && info.year.is_some() {
                t.year = info.year;
                touched = true;
            }
            if t.sample_rate.is_none() && info.sample_rate.is_some() {
                t.sample_rate = info.sample_rate;
                touched = true;
            }
            if touched {
                n += 1;
            }
        }
    }
    n
}

#[derive(Debug, Default)]
pub struct ProbeInfo {
    pub duration: Option<Duration>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub sample_rate: Option<u32>,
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
    let mut found = (None, None, None, None);
    if let Some(mut md) = probed.metadata.get() {
        merge_tags(&mut found, collect_tags(&mut md));
    }
    {
        let mut md = probed.format.metadata();
        merge_tags(&mut found, collect_tags(&mut md));
    }
    let (title, artist, album, year) = found;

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
        title,
        artist,
        album,
        year,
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

fn merge_tags(
    into: &mut (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
    from: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ),
) {
    let (a, b, c, d) = into;
    let (w, x, y, z) = from;
    if a.is_none() && w.is_some() {
        *a = w;
    }
    if b.is_none() && x.is_some() {
        *b = x;
    }
    if c.is_none() && y.is_some() {
        *c = y;
    }
    if d.is_none() && z.is_some() {
        *d = z;
    }
}

fn collect_tags(
    meta: &mut symphonia::core::meta::Metadata<'_>,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let mut title = None;
    let mut artist = None;
    let mut album = None;
    let mut year = None;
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
                Some(StandardTagKey::TrackTitle) => {
                    if title.is_none() {
                        title = Some(value);
                    }
                }
                Some(StandardTagKey::Artist) | Some(StandardTagKey::AlbumArtist) => {
                    if artist.is_none() {
                        artist = Some(value);
                    }
                }
                Some(StandardTagKey::Album) if album.is_none() => album = Some(value),
                // symphonia has no Year key; ID3's TYER/TDAT land on Date.
                Some(StandardTagKey::Date) if year.is_none() => year = Some(value),
                _ => {}
            }
        }
    }
    (title, artist, album, year)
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

fn dirs_home() -> Option<String> {
    std::env::var("HOME").ok().filter(|s| !s.is_empty())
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
