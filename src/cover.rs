//! Embedded album art, read straight out of the audio file.
//!
//! No tag library: the three container formats we care about each keep their
//! picture in a place that is cheap to find without parsing the whole file -
//!
//! * **mp3** - an `APIC` frame in the ID3v2 tag at the start of the file;
//! * **flac** - a `PICTURE` metadata block, also at the start;
//! * **ogg** - a `METADATA_BLOCK_PICTURE=` comment (base64) in the Vorbis
//!   comment header, within the first pages.
//!
//! Rips that carry the jacket as a file instead (`cover.jpg`, `folder.jpg`
//! & co) are covered too: next to the track on disk, or as a sibling entry in
//! the same zip/rar/7z. Listing an archive is header-only for all three, and
//! reading the jacket decompresses just that one entry - never the music.
//! Embedded art in rar entries is the one skipped case: not worth
//! decompressing a whole album rip just to peek at its tag.
//!
//! Every parser stops at the first picture and never reads more than a few
//! hundred KB, so this is safe to run per-track during the metadata pass.

use std::io::Read;
use std::path::Path;

use ratatui::style::Color;

use crate::archive;

/// A picture found in a tag: declared MIME type plus the encoded image bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cover {
    pub mime: String,
    pub data: Vec<u8>,
}

/// Refuse absurd "covers" - a corrupted length field must not allocate GBs.
const MAX_COVER: usize = 16 << 20;

/// How much of the start of a file the parsers may look at.
const SCAN_CAP: u64 = 512 << 10;

/// Extract the embedded cover of a track, on disk or inside a zip. Returns
/// `None` when there is none, the format is unsupported, or the file cannot
/// be read.
impl Cover {
    /// Assemble from raw encoded bytes.
    pub fn new(mime: String, data: Vec<u8>) -> Self {
        Self { mime, data }
    }
}

pub fn extract(path: &Path, entry: Option<&str>) -> Option<Cover> {
    let ext = entry
        .and_then(|e| {
            Path::new(e)
                .extension()?
                .to_str()
                .map(str::to_ascii_lowercase)
        })
        .or_else(|| {
            path.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
        })?;

    // Embedded art in a rar entry would need a full decompression just to
    // peek, so that one case is skipped - but a jacket file sitting beside it
    // is header-listing only and still applies.
    let in_rar = entry.map(|e| {
        let aext = path
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| x.to_ascii_lowercase())
            .unwrap_or_default();
        aext == "rar" && !e.is_empty()
    }) == Some(true);
    if in_rar {
        let mut c = standalone_cover(path, entry)?;
        c.data = strip_to_magic(c.data);
        return Some(c);
    }

    let mut source: Box<dyn Read> = match entry {
        None => Box::new(std::fs::File::open(path).ok()?),
        Some(e) => match archive::open_entry(path, e) {
            Ok(s) => Box::new(s),
            Err(_) => return None,
        },
    };

    match ext.as_str() {
        "mp3" | "mpa" => id3v2_apic(&mut source),
        "flac" => flac_picture(&mut source),
        "ogg" | "oga" | "opus" => ogg_vorbis_picture(&mut source),
        "m4a" | "m4b" | "m4v" | "mp4" | "aac" => mp4_covr(&mut source),
        _ => None,
    }
    .or_else(|| standalone_cover(path, entry))
    .map(|mut c| {
        c.data = strip_to_magic(c.data);
        c
    })
}

/// Some taggers store a length field (or other junk) in front of the image
/// bytes inside the picture payload - one doujin rip prefixed the JPEG with a
/// big-endian u32 size. Decoders want the magic at byte zero, so skip any
/// leading bytes up to a known image magic within the first 64.
fn strip_to_magic(data: Vec<u8>) -> Vec<u8> {
    const MAGICS: [&[u8]; 4] = [b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff", b"GIF8", b"RIFF"];
    let head = &data[..data.len().min(64)];
    let cut = MAGICS
        .iter()
        .filter_map(|m| head.windows(m.len()).position(|w| w == *m))
        .min();
    match cut {
        Some(0) | None => data,
        Some(n) => data[n..].to_vec(),
    }
}

/// Embedded art in the mp4 family lives in a `covr` box, usually inside
/// `moov` (sometimes under `udta`). Muxers disagree about the format byte in
/// front of the image, so the payload is sniffed for magic instead.
fn mp4_covr(r: &mut dyn Read) -> Option<Cover> {
    covr_walk(r, 0)
}

fn covr_walk(r: &mut dyn Read, depth: u32) -> Option<Cover> {
    for _ in 0..4096 {
        let mut hdr = [0u8; 8];
        r.read_exact(&mut hdr).ok()?;
        let size = u32::from_be_bytes(hdr[..4].try_into().unwrap());
        let kind = &hdr[4..8];
        let body = match size {
            0 => u64::MAX,
            1 => {
                let mut large = [0u8; 8];
                r.read_exact(&mut large).ok()?;
                u64::from_be_bytes(large).saturating_sub(16)
            }
            n => u64::from(n).saturating_sub(8),
        };
        if kind == b"covr" {
            let mut payload = Vec::new();
            (&mut *r).take(body).read_to_end(&mut payload).ok()?;
            if payload.is_empty() || payload.len() > MAX_COVER {
                return None;
            }
            return cover_from_payload(payload);
        }
        if depth < 3 && (kind == b"moov" || kind == b"udta") {
            if let Some(found) = covr_walk(&mut (&mut *r).take(body), depth + 1) {
                return Some(found);
            }
        }
        std::io::copy(&mut (&mut *r).take(body), &mut std::io::sink()).ok()?;
    }
    None
}

fn cover_from_payload(payload: Vec<u8>) -> Option<Cover> {
    let data = strip_to_magic(payload);
    let head = &data[..data.len().min(4)];
    let mime = if head.starts_with(b"\x89PNG") {
        "image/png"
    } else if head.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else {
        return None;
    };
    Some(Cover::new(mime.into(), data))
}

/// Conventional names for a jacket image sitting next to the music, either on
/// disk or as a sibling entry inside the archive.
const COVER_STEMS: [&str; 9] = [
    "cover",
    "front",
    "folder",
    "albumart",
    "album_art",
    "album",
    "jacket",
    "art",
    "coverart",
];
const COVER_EXTS: [&str; 5] = ["jpg", "jpeg", "png", "webp", "bmp"];

fn is_cover_name(name: &str) -> bool {
    let p = Path::new(name);
    match (p.file_stem(), p.extension()) {
        (Some(stem), Some(ext)) => {
            let stem = stem.to_string_lossy().to_ascii_lowercase();
            let ext = ext.to_string_lossy().to_ascii_lowercase();
            COVER_STEMS.contains(&stem.as_str()) && COVER_EXTS.contains(&ext.as_str())
        }
        _ => false,
    }
}

fn mime_for(ext: &str) -> String {
    match ext {
        "png" => "image/png".into(),
        "webp" => "image/webp".into(),
        "bmp" => "image/bmp".into(),
        _ => "image/jpeg".into(),
    }
}

/// Fallback for rips that carry the jacket as a file instead of an embedded
/// tag: look for `cover.jpg` & co next to the track (on disk) or as a sibling
/// entry in the same archive directory.
fn standalone_cover(path: &Path, entry: Option<&str>) -> Option<Cover> {
    match entry {
        // Inside an archive (zip, rar or 7z): the entry list is header-only
        // for all three; reading the jacket decompresses just that entry.
        Some(e) => sibling_cover_in_archive(path, e).or_else(|| disk_cover(path.parent()?)),
        // On disk: same idea over the track's directory.
        None => disk_cover(path.parent()?),
    }
}

/// A cover-named entry in the same archive directory as the track.
fn sibling_cover_in_archive(archive: &Path, entry: &str) -> Option<Cover> {
    let dir = Path::new(entry)
        .parent()
        .map(|d| d.to_string_lossy().to_string());
    let entries = archive::list_all(archive).ok()?;
    let hit = entries.into_iter().find(|en| {
        if !is_cover_name(&en.name) || en.size == 0 || en.size > MAX_COVER as u64 {
            return false;
        }
        let parent = Path::new(&en.name)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        match &dir {
            Some(d) => parent == *d,
            None => parent.is_empty(),
        }
    })?;
    let ext = Path::new(&hit.name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jpg")
        .to_ascii_lowercase();
    let mut data = Vec::new();
    archive::open_entry(archive, &hit.name)
        .and_then(|mut s| s.read_to_end(&mut data))
        .ok()?;
    Some(Cover::new(mime_for(&ext), data))
}

/// A cover-named file in a directory on disk.
fn disk_cover(dir: &Path) -> Option<Cover> {
    let rd = std::fs::read_dir(dir).ok()?;
    let hit = rd.flatten().find(|de| {
        de.path().is_file()
            && is_cover_name(&de.file_name().to_string_lossy())
            && de
                .metadata()
                .map(|m| m.len() <= MAX_COVER as u64)
                .unwrap_or(false)
    })?;
    let ext = hit
        .file_name()
        .to_string_lossy()
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let data = std::fs::read(hit.path()).ok()?;
    Some(Cover::new(mime_for(&ext), data))
}

// --------------------------------------------------------------------- ID3v2

/// Find the first APIC frame in an ID3v2 tag (v2.2 through v2.4).
fn id3v2_apic(r: &mut dyn Read) -> Option<Cover> {
    let mut head = [0u8; 10];
    read_exact_or(r, &mut head)?;
    if &head[0..3] != b"ID3" {
        return None;
    }
    let version = head[3];
    let flags = head[5];
    let tag_size = synchsafe(&head[6..10]) as usize;
    if version > 4 || tag_size > 32 << 20 {
        return None;
    }
    let mut buf = vec![0u8; tag_size.min(SCAN_CAP as usize - 10)];
    r.read_exact(&mut buf).ok()?;

    let mut pos = 0;
    if flags & 0x40 != 0 {
        // Extended header: skip it (size semantics differ per version; the
        // frame walk restarts after it either way).
        let skip = if version >= 4 {
            synchsafe(&buf[0..4]) as usize
        } else {
            u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize
        };
        pos += if version >= 4 { skip } else { skip + 4 };
    }
    // Frame header: id (3 bytes for v2.2, else 4), size, and flags (v2.2 has
    // none). v2.2 size is 3 plain bytes; v4 size is synchsafe; v3 is plain.
    while pos + 6 <= buf.len() {
        let (id_len, hdr_len) = if version == 2 { (3, 6) } else { (4, 10) };
        if pos + hdr_len > buf.len() {
            break;
        }
        let id = String::from_utf8_lossy(&buf[pos..pos + id_len]).into_owned();
        if id.as_bytes()[0] == 0 {
            break; // padding
        }
        let size = if version == 2 {
            u32::from_be_bytes([0, buf[pos + 3], buf[pos + 4], buf[pos + 5]]) as usize
        } else if version >= 4 {
            synchsafe(&buf[pos + 4..pos + 8]) as usize
        } else {
            u32::from_be_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]) as usize
        };
        let data_start = pos + hdr_len;
        let data_end = data_start + size;
        if size == 0 || data_end > buf.len() {
            break;
        }
        if id == "APIC" {
            return parse_apic(&buf[data_start..data_end]);
        }
        pos = data_end;
    }
    None
}

/// APIC payload: text-encoding, MIME (always latin-1, NUL-terminated),
/// picture type, description (NUL-terminated per the encoding), then bytes.
fn parse_apic(frame: &[u8]) -> Option<Cover> {
    if frame.is_empty() {
        return None;
    }
    let encoding = frame[0];
    let mut i = 1;
    let nul = frame[i..].iter().position(|&b| b == 0)?;
    let mime = String::from_utf8_lossy(&frame[i..i + nul]).into_owned();
    i += nul + 1;
    i += 1; // picture type
            // Description: one or two NULs depending on the text encoding.
    i += match encoding {
        1 | 2 => {
            let start = i;
            loop {
                if i + 1 >= frame.len() {
                    return None;
                }
                if frame[i] == 0 && frame[i + 1] == 0 {
                    i += 2;
                    break;
                }
                i += 1;
            }
            i - start
        }
        _ => {
            let start = i;
            i += frame[i..].iter().position(|&b| b == 0)? + 1;
            i - start
        }
    };
    let data = &frame[i.min(frame.len())..];
    if data.is_empty() || data.len() > MAX_COVER {
        return None;
    }
    let mime = if mime.is_empty() || mime == "-->" {
        String::from("image/jpeg")
    } else {
        mime
    };
    Some(Cover::new(mime, data.to_vec()))
}

fn synchsafe(b: &[u8]) -> u32 {
    ((b[0] as u32 & 0x7f) << 21)
        | ((b[1] as u32 & 0x7f) << 14)
        | ((b[2] as u32 & 0x7f) << 7)
        | (b[3] as u32 & 0x7f)
}

// ----------------------------------------------------------------------- FLAC

/// Walk FLAC metadata blocks from the start; the first PICTURE block wins.
fn flac_picture(r: &mut dyn Read) -> Option<Cover> {
    let mut magic = [0u8; 4];
    read_exact_or(r, &mut magic)?;
    if &magic != b"fLaC" {
        return None;
    }
    let mut scanned = 0u64;
    loop {
        let mut hdr = [0u8; 4];
        read_exact_or(r, &mut hdr)?;
        scanned += 4;
        let last = hdr[0] & 0x80 != 0;
        let kind = hdr[0] & 0x7f;
        let len = ((hdr[1] as u64) << 16) | ((hdr[2] as u64) << 8) | hdr[3] as u64;
        if kind == 6 {
            // PICTURE: type, mime, description (all length-prefixed), then
            // width/height/depth/colors, then the image bytes.
            let mut meta = vec![0u8; (len.min(MAX_COVER as u64)) as usize];
            r.read_exact(&mut meta).ok()?;
            return flac_picture_payload(&meta);
        }
        if last || scanned >= SCAN_CAP {
            return None;
        }
        // Skip the block.
        let mut sink = std::io::sink();
        std::io::copy(&mut r.take(len), &mut sink).ok()?;
    }
}

fn flac_picture_payload(meta: &[u8]) -> Option<Cover> {
    let mut i = 4; // picture type
    let mime_len = be_u32(meta, i)? as usize;
    i += 4;
    let mime = String::from_utf8_lossy(meta.get(i..i + mime_len)?).into_owned();
    i += mime_len;
    let desc_len = be_u32(meta, i)? as usize;
    i += 4 + desc_len;
    i += 16; // width, height, depth, colors
    let data = meta.get(i..)?;
    if data.is_empty() || data.len() > MAX_COVER {
        return None;
    }
    Some(Cover::new(
        if mime.is_empty() {
            String::from("image/jpeg")
        } else {
            mime
        },
        data.to_vec(),
    ))
}

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

// ------------------------------------------------------------------------ OGG

/// Collect the Vorbis comment packet from the first pages and pull out
/// METADATA_BLOCK_PICTURE.
fn ogg_vorbis_picture(r: &mut dyn Read) -> Option<Cover> {
    let mut scanned = 0u64;
    let mut packet: Vec<u8> = Vec::new();
    let mut in_packet = false;
    loop {
        if scanned >= SCAN_CAP {
            return None;
        }
        let mut sig = [0u8; 27];
        read_exact_or(r, &mut sig)?;
        scanned += 27;
        if &sig[0..4] != b"OggS" {
            return None;
        }
        let htype = sig[5];
        let seg_count = sig[26] as usize;
        let mut segments = vec![0u8; seg_count];
        r.read_exact(&mut segments).ok()?;
        scanned += seg_count as u64;
        let payload_len: usize = segments.iter().map(|&s| s as usize).sum();
        let mut payload = vec![0u8; payload_len];
        r.read_exact(&mut payload).ok()?;
        scanned += payload_len as u64;

        if htype & 0x02 != 0 {
            in_packet = true;
            packet.clear();
        }
        if in_packet {
            packet.extend_from_slice(&payload);
            if htype & 0x01 == 0 {
                // Packet complete.
                if let Some(c) = vorbis_comment_picture(&packet) {
                    return Some(c);
                }
                in_packet = false;
            }
        }
    }
}

/// A complete Vorbis comment packet: \x03vorbis, vendor, then the comment
/// list. Returns the picture when a METADATA_BLOCK_PICTURE is present.
fn vorbis_comment_picture(packet: &[u8]) -> Option<Cover> {
    if !packet.starts_with(b"\x03vorbis") {
        return None;
    }
    let mut i = 8;
    let vendor_len = le_u32(packet, i)? as usize;
    i += 4 + vendor_len;
    let count = le_u32(packet, i)? as usize;
    i += 4;
    for _ in 0..count {
        let len = le_u32(packet, i)? as usize;
        i += 4;
        let comment = packet.get(i..i + len)?;
        i += len;
        if let Some(b64) = comment.strip_prefix(b"METADATA_BLOCK_PICTURE=") {
            let decoded = base64_decode(std::str::from_utf8(b64).ok()?)?;
            return flac_picture_payload(&decoded);
        }
    }
    None
}

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Minimal standard-alphabet base64 decoder (vorbis comments are never
/// URL-safe, and whitespace inside the value is tolerated).
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const T: [i8; 128] = {
        let mut t = [-1i8; 128];
        let mut i = 0;
        while i < 26 {
            t[b'A' as usize + i] = i as i8;
            t[b'a' as usize + i] = (i + 26) as i8;
            i += 1;
        }
        let mut d = 0;
        while d < 10 {
            t[b'0' as usize + d] = (d + 52) as i8;
            d += 1;
        }
        t[b'+' as usize] = 62;
        t[b'/' as usize] = 63;
        t
    };
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    for &b in s.as_bytes() {
        match b {
            b'=' => break,
            b'\n' | b'\r' | b' ' => continue,
            _ => {
                let v = if (b as usize) < 128 {
                    T[b as usize]
                } else {
                    -1
                };
                if v < 0 {
                    return None;
                }
                acc = (acc << 6) | v as u32;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push((acc >> bits) as u8);
                }
            }
        }
    }
    Some(out)
}

fn read_exact_or(r: &mut dyn Read, buf: &mut [u8]) -> Option<()> {
    r.read_exact(buf).ok()?;
    Some(())
}

/// Render a cover into `w` x `h` terminal cells using quadrant blocks: each
/// cell samples a 2x2 pixel patch and picks the block character (`▘▝▖▗▚▞▜▙█▀▄`)
/// that fills exactly those sub-pixels, with the pixel colour as fg/bg. Works
/// in any terminal with a font that has the blocks - no kitty/sixel protocol.
/// Returned as raw cells for callers that write straight into the buffer -
/// the dimmed list background, for instance. `dim` scales every colour
/// channel (a low value keeps the art as atmosphere, text stays readable).
pub fn background_cells(
    cover: &Cover,
    w: usize,
    h: usize,
    dim: f32,
) -> Option<Vec<Vec<(char, Color, Color)>>> {
    sample_cells(cover, w, h, dim)
}

fn sample_cells(
    cover: &Cover,
    w: usize,
    h: usize,
    dim: f32,
) -> Option<Vec<Vec<(char, Color, Color)>>> {
    if w == 0 || h == 0 {
        return None;
    }
    let img = image::load_from_memory(&cover.data).ok()?;
    // 2x2 samples per cell; the triangle filter averages the source down so
    // large jackets do not alias into noise.
    let rgb = img
        .resize_exact(
            (w as u32) * 2,
            (h as u32) * 2,
            image::imageops::FilterType::Triangle,
        )
        .to_rgb8();

    let px = |x: usize, y: usize| -> [u8; 3] { rgb.get_pixel(x as u32, y as u32).0 };
    let scale = |p: [u8; 3]| -> [u8; 3] {
        [
            (p[0] as f32 * dim).round().clamp(0.0, 255.0) as u8,
            (p[1] as f32 * dim).round().clamp(0.0, 255.0) as u8,
            (p[2] as f32 * dim).round().clamp(0.0, 255.0) as u8,
        ]
    };
    let col = |p: [u8; 3]| Color::Rgb(scale(p)[0], scale(p)[1], scale(p)[2]);
    // Mean of a few quadrant colours, dimmed the same way. Mixed-quadrant
    // cells fill their "rest of the cell" with this real neighbour colour -
    // never Color::Reset, which would punch a grey hole through the art.
    let mean = |ps: &[[u8; 3]]| -> [u8; 3] {
        let n = ps.len() as f32;
        let m = |i: usize| ps.iter().map(|p| p[i] as f32).sum::<f32>() / n;
        scale([m(0).round() as u8, m(1).round() as u8, m(2).round() as u8])
    };
    let mcol = |ps: &[[u8; 3]]| {
        let m = mean(ps);
        Color::Rgb(m[0], m[1], m[2])
    };

    let mut grid = Vec::with_capacity(h);
    for cy in 0..h {
        let mut row = Vec::with_capacity(w);
        for cx in 0..w {
            let ul = px(cx * 2, cy * 2);
            let ur = px(cx * 2 + 1, cy * 2);
            let ll = px(cx * 2, cy * 2 + 1);
            let lr = px(cx * 2 + 1, cy * 2 + 1);
            // bit 3 = top-left, 2 = top-right, 1 = bottom-left, 0 = bottom-right.
            // Quantize to 4 bits/channel so smooth gradients group instead of
            // aliasing every pixel into its own colour.
            let q = |p: [u8; 3]| [p[0] >> 4, p[1] >> 4, p[2] >> 4];
            let (qu, qr, ql, qd) = (q(ul), q(ur), q(ll), q(lr));
            let bits = if qu == qr && qu == ql && qu == qd {
                0b1111
            } else if qu == qr && ql == qd && qu != ql {
                0b1100 // top / bottom halves
            } else if qu == ql && qr == qd && qu != qr {
                0b1010 // left / right halves
            } else {
                // Mark whichever quadrants differ from all three others.
                let mut b = 0u8;
                if qu != qr && qu != ql && qu != qd {
                    b |= 0b1000;
                }
                if qr != qu && qr != ql && qr != qd {
                    b |= 0b0100;
                }
                if ql != qu && ql != qr && ql != qd {
                    b |= 0b0010;
                }
                if qd != qu && qd != qr && qd != ql {
                    b |= 0b0001;
                }
                if b == 0 {
                    0b1111
                } else {
                    b
                }
            };
            row.push(match bits {
                0b1111 => ('\u{2588}', col(ul), col(lr)),
                0b1100 => ('\u{2580}', col(ul), col(ll)), // top half
                0b0011 => ('\u{2584}', col(lr), col(ul)), // bottom half
                0b1010 => ('\u{258c}', col(ul), col(ur)), // left half
                0b0101 => ('\u{2590}', col(ur), col(ul)), // right half
                0b1000 => ('\u{2598}', col(ul), mcol(&[ur, ll, lr])),
                0b0100 => ('\u{259d}', col(ur), mcol(&[ul, ll, lr])),
                0b0010 => ('\u{2596}', col(ll), mcol(&[ul, ur, lr])),
                0b0001 => ('\u{2597}', col(lr), mcol(&[ul, ur, ll])),
                0b1001 => ('\u{259a}', col(ul), mcol(&[ur, ll])),
                0b0110 => ('\u{259e}', col(ur), mcol(&[ul, lr])),
                // Three-plus-way splits have no clean glyph: a solid block in
                // the average colour beats a blank cell (a hole in the art).
                _ => {
                    let m = mcol(&[ul, ur, ll, lr]);
                    ('\u{2588}', m, m)
                }
            });
        }
        grid.push(row);
    }
    Some(grid)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PICTURE-block payload with a fake image, shared by the flac/ogg tests.
    fn picture_payload() -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&3u32.to_be_bytes()); // picture type: cover (front)
        p.extend_from_slice(&9u32.to_be_bytes()); // mime length
        p.extend_from_slice(b"image/png");
        p.extend_from_slice(&0u32.to_be_bytes()); // description length
        p.extend_from_slice(&100u32.to_be_bytes()); // width
        p.extend_from_slice(&100u32.to_be_bytes()); // height
        p.extend_from_slice(&24u32.to_be_bytes()); // depth
        p.extend_from_slice(&0u32.to_be_bytes()); // colors
        p.extend_from_slice(b"\x89PNG-fake-image-bytes");
        p
    }

    #[test]
    fn base64_round_trips() {
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(base64_decode("").unwrap(), Vec::<u8>::new());
        assert!(base64_decode("!!!").is_none());
    }

    #[test]
    fn flac_picture_is_found() {
        let pic = picture_payload();
        let mut f = Vec::new();
        f.extend_from_slice(b"fLaC");
        // STREAMINFO block, then the PICTURE block.
        f.extend_from_slice(&[0x00, 0x00, 0x00, 0x22]);
        f.extend_from_slice(&[0u8; 34]);
        f.push(0x06);
        f.extend_from_slice(&[
            (pic.len() >> 16) as u8,
            (pic.len() >> 8) as u8,
            pic.len() as u8,
        ]);
        f.extend_from_slice(&pic);
        let cover = flac_picture(&mut f.as_slice()).unwrap();
        assert_eq!(cover.mime, "image/png");
        assert!(cover.data.ends_with(b"fake-image-bytes"));
    }

    #[test]
    fn id3v2_apic_is_found() {
        // ID3v2.3 header + one APIC frame.
        let mut frame = vec![0u8]; // latin-1 description
        frame.extend_from_slice(b"image/jpeg\0");
        frame.push(3); // picture type
        frame.push(0); // empty description terminator
        frame.extend_from_slice(b"\xff\xd8-fake-jpeg");
        let mut tag = Vec::new();
        tag.extend_from_slice(b"APIC");
        tag.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        tag.extend_from_slice(&[0, 0]); // flags
        tag.extend_from_slice(&frame);
        let mut f = Vec::new();
        f.extend_from_slice(b"ID3");
        f.push(3);
        f.push(0);
        f.push(0);
        // synchsafe size
        let n = tag.len() as u32;
        f.extend_from_slice(&[(n >> 21) as u8, (n >> 14) as u8, (n >> 7) as u8, n as u8]);
        f.extend_from_slice(&tag);
        let cover = id3v2_apic(&mut f.as_slice()).unwrap();
        assert_eq!(cover.mime, "image/jpeg");
        assert!(cover.data.ends_with(b"fake-jpeg"));
    }

    #[test]
    fn ogg_vorbis_picture_is_found() {
        // Build METADATA_BLOCK_PICTURE, base64 it, wrap in a comment packet.
        let mut table = b"METADATA_BLOCK_PICTURE=".to_vec();
        let b64 = encode_b64_for_test(&picture_payload());
        table.extend_from_slice(b64.as_bytes());

        let mut packet = b"\x03vorbis\0".to_vec(); // 8-byte header
        packet.extend_from_slice(&0u32.to_le_bytes()); // no vendor
        packet.extend_from_slice(&1u32.to_le_bytes()); // one comment
        packet.extend_from_slice(&(table.len() as u32).to_le_bytes());
        packet.extend_from_slice(&table);

        // One Ogg page carrying the whole packet.
        let segs: Vec<u8> = if packet.len() < 255 {
            vec![packet.len() as u8]
        } else {
            let mut v = vec![255u8; packet.len() / 255];
            v.push((packet.len() % 255) as u8);
            v
        };
        let mut page = b"OggS".to_vec();
        page.push(0); // version
        page.push(0x02); // first page of a packet
        page.extend_from_slice(&[0u8; 20]); // granule, serial, seq, crc
        page.push(segs.len() as u8);
        page.extend_from_slice(&segs);
        page.extend_from_slice(&packet);

        let cover = ogg_vorbis_picture(&mut page.as_slice()).unwrap();
        assert_eq!(cover.mime, "image/png");
        assert!(cover.data.ends_with(b"fake-image-bytes"));
    }

    /// Tiny base64 encoder, only for building the test fixture.
    fn encode_b64_for_test(data: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
            out.push(A[(n >> 18) as usize & 63] as char);
            out.push(A[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                A[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                A[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn standalone_cover_found_in_zip_and_on_disk() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("kkmp_cover_solo_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // A zip whose flac carries no PICTURE block but has a cover.jpg next
        // to it - the FELT-rip shape.
        let zpath = dir.join("lib.zip");
        let file = std::fs::File::create(&zpath).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zip.start_file("album/01 - t.flac", opts).unwrap();
        zip.write_all(b"fLaCnot really a picture block").unwrap();
        zip.start_file("album/cover.jpg", opts).unwrap();
        zip.write_all(b"JPGDATA").unwrap();
        zip.finish().unwrap();

        let c = extract(&zpath, Some("album/01 - t.flac")).unwrap();
        assert_eq!(c.mime, "image/jpeg");
        assert_eq!(c.data, b"JPGDATA");

        // No cover file in that directory -> nothing.
        assert!(extract(&zpath, Some("other/01 - t.flac")).is_none());

        // Same idea on disk: cover.png beside the track.
        let adir = dir.join("disk");
        std::fs::create_dir_all(&adir).unwrap();
        std::fs::write(adir.join("01 - t.flac"), b"fLaCnope").unwrap();
        std::fs::write(adir.join("cover.png"), b"PNGDATA").unwrap();
        let c2 = extract(&adir.join("01 - t.flac"), None).unwrap();
        assert_eq!(c2.mime, "image/png");
        assert_eq!(c2.data, b"PNGDATA");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn standalone_cover_from_7z_and_from_the_archive_directory() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("kkmp_cover_7z_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 7z: the same sibling rule as zip - listing is header-only.
        let z7 = dir.join("lib.7z");
        let file = std::fs::File::create(&z7).unwrap();
        let mut w = sevenz_rust2::ArchiveWriter::new(file).unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("album/01 - t.flac"),
            Some(std::io::Cursor::new(b"fLaCnope".to_vec())),
        )
        .unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("album/folder.jpg"),
            Some(std::io::Cursor::new(b"JPGDATA".to_vec())),
        )
        .unwrap();
        w.finish().unwrap();
        let c = extract(&z7, Some("album/01 - t.flac")).unwrap();
        assert_eq!(c.data, b"JPGDATA", "7z siblings carry the jacket too");

        // Nothing inside the archive: fall back to the archive's own directory.
        let z2 = dir.join("lib2.zip");
        let file = std::fs::File::create(&z2).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zip.start_file("album/01 - t.flac", opts).unwrap();
        zip.write_all(b"fLaCnope").unwrap();
        zip.finish().unwrap();
        std::fs::write(dir.join("cover.jpg"), b"OUTSIDE").unwrap();
        let c2 = extract(&z2, Some("album/01 - t.flac")).unwrap();
        assert_eq!(
            c2.data, b"OUTSIDE",
            "a jacket beside the archive still shows"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[ignore = "needs KKMP_RAR_SAMPLE: a rar album carrying its jacket as a file"]
    fn standalone_cover_from_a_real_rar() {
        let path = std::env::var("KKMP_RAR_SAMPLE").expect("set KKMP_RAR_SAMPLE");
        let path = Path::new(&path);
        let entries = archive::list_all(path).unwrap();
        let track = entries.iter().find(|e| {
            Path::new(&e.name).extension().is_some_and(|x| {
                ["flac", "m4a", "mp3", "ogg", "wav"]
                    .contains(&x.to_string_lossy().to_ascii_lowercase().as_str())
            })
        });
        let track = track.expect("an audio entry in the sample");
        let c = extract(path, Some(&track.name))
            .expect("the jacket file beside the track, inside the rar");
        assert!(c.data.len() > 16, "cover bytes look too short");
    }

    #[test]
    fn a_length_prefixed_picture_still_decodes() {
        // The IMAGINARY JOURNEY rip stores a big-endian u32 size in front of
        // the JPEG inside the FLAC PICTURE payload; strip_to_magic must drop
        // it so the decoder sees the magic at byte zero.
        let png: Vec<u8> = {
            let img = image::RgbImage::from_pixel(2, 2, image::Rgb([1, 2, 3]));
            let mut v = Vec::new();
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut std::io::Cursor::new(&mut v), image::ImageFormat::Png)
                .unwrap();
            v
        };
        let mut prefixed = vec![0x00, 0x00, 0x12, 0x34];
        prefixed.extend_from_slice(&png);
        let stripped = strip_to_magic(prefixed.clone());
        assert_eq!(stripped, png);
        assert!(image::load_from_memory(&stripped).is_ok());
        // Untouched when clean, and when nothing recognizable is there.
        assert_eq!(strip_to_magic(png.clone()), png);
        assert_eq!(strip_to_magic(vec![9, 9, 9, 9]), vec![9, 9, 9, 9]);
    }

    #[test]
    fn background_cells_dim_the_art() {
        // A solid-colour PNG: every quadrant matches, so the cell comes out
        // as a full block whose colours are exactly scaled by `dim`.
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([100, 200, 50]));
        let mut data = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut data),
                image::ImageFormat::Png,
            )
            .unwrap();
        let cover = Cover::new("image/png".into(), data);

        let full = background_cells(&cover, 1, 1, 1.0).unwrap();
        let dim = background_cells(&cover, 1, 1, 0.5).unwrap();
        let rgb = |c: &Color| match c {
            Color::Rgb(r, g, b) => (*r, *g, *b),
            _ => panic!("expected a truecolor cell"),
        };
        assert_eq!(rgb(&full[0][0].1), (100, 200, 50));
        assert_eq!(rgb(&dim[0][0].1), (50, 100, 25));
        assert_eq!(
            dim[0][0].0, full[0][0].0,
            "the glyph choice must not change"
        );
    }
}

#[test]
fn jacket_names_match_beyond_the_old_six() {
    assert!(is_cover_name("art.webp"));
    assert!(is_cover_name("album_art.jpg"));
    assert!(is_cover_name("coverart.bmp"));
    assert!(is_cover_name("COVER.JPEG"));
    assert!(!is_cover_name("notes.txt"));
    assert!(!is_cover_name("back.webp"));
}

#[cfg(test)]
fn box_of(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = (payload.len() as u32 + 8).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

#[test]
fn covr_box_yields_the_embedded_jpeg() {
    let dir = std::env::temp_dir().join(format!("kkmp_covr_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let jpeg = b"\xff\xd8\xff\xe0trailing junk".to_vec();
    let mut payload = vec![0x0d];
    payload.extend(jpeg.clone());
    let moov = box_of(b"moov", &box_of(b"covr", &payload));
    let with = dir.join("with.m4a");
    std::fs::write(&with, [box_of(b"ftyp", b"isom"), moov.clone()].concat()).unwrap();
    let c = extract(&with, None).unwrap();
    assert_eq!(c.mime, "image/jpeg");
    assert_eq!(c.data, jpeg);

    let without = dir.join("without.m4a");
    std::fs::write(&without, box_of(b"ftyp", b"isom")).unwrap();
    assert!(extract(&without, None).is_none());
    std::fs::remove_dir_all(&dir).ok();
}
