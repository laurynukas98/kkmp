//! Audio files that live *inside* zip/rar/7z archives.
//!
//! The scanner lists the audio entries of an archive, and playback reads an
//! entry through a `Read + Seek` stream that decodes on the fly - nothing is
//! ever extracted to disk, and a compressed entry is never buffered whole.
//!
//! Two strategies, picked per archive kind:
//!
//! * **zip, stored (uncompressed) entry** - the entry's bytes sit verbatim in
//!   the archive at a known offset, so reads and seeks go straight to the file
//!   (O(1) seek, no decompression at all). The data offset is parsed from the
//!   entry's local file header.
//! * **zip, deflated entry** - decompression is sequential, so reads are served
//!   from a window of decompressed bytes. Advancing past the window re-opens
//!   the entry and skips forward to the new position: correct, but the skip
//!   costs O(position) inflate. For music-sized entries that is a brief stall
//!   once every chunk (~1 MiB of audio data), never a wall of work up front.
//! * **rar** - the pure-Rust reader can only stream an entry start-to-finish,
//!   so the entry is decompressed into memory once when playback starts. RAM,
//!   not disk: no temp files, no extraction artifacts.
//! * **7z, stored (uncompressed) entry in a non-solid archive** - the entry's
//!   bytes sit verbatim in the archive at a known offset, so reads and seeks
//!   go straight to the file: no decompression and no buffering at all.
//! * **7z, compressed or solid** - same treatment as rar: the entry is
//!   decompressed into memory when playback starts. Solid 7z archives (the
//!   common shape of packed album releases) decode everything before the
//!   requested file first, so the last track of a ten-track solid album pays
//!   for the first nine - a one-off cost at track change, never repeated
//!   during playback.

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use rar_reader::{Archive as RarArchive, EntryKind, Limits as RarLimits};
use symphonia::core::io::MediaSource;
use zip::ZipArchive;

use crate::track::is_audio_file;

pub const ARCHIVE_EXTENSIONS: &[&str] = &["zip", "rar", "7z"];

/// Window of decompressed bytes held for a deflated zip entry.
const CHUNK: usize = 1 << 20; // 1 MiB

pub fn is_archive(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let e = e.to_ascii_lowercase();
            ARCHIVE_EXTENSIONS.contains(&e.as_str())
        })
        .unwrap_or(false)
}

fn extension_of(name: &str) -> Option<String> {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
}

/// One audio file inside an archive, as the scanner reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Full path of the entry inside the archive, `/`-separated.
    pub name: String,
    /// Uncompressed size in bytes.
    pub size: u64,
    /// Compressed (packed) size in bytes: what the archive actually stores
    /// for this entry. What a bitrate display should be computed from.
    pub packed: u64,
}

/// Directories macOS/Windows tools tuck metadata into; never music.
fn is_junk(name: &str) -> bool {
    name.starts_with("__MACOSX/")
        || name.starts_with('.')
        || name.split('/').any(|p| p.starts_with('.'))
}

fn keep(name: &str) -> bool {
    !name.ends_with('/') && !is_junk(name) && is_audio_file(Path::new(name))
}

/// A nested archive large enough to be worth looking into is extracted whole
/// into memory, so the scan must not choke on a huge one: anything larger
/// stays closed. 256 MiB covers a full CD rip of music.
const NEST_CAP: u64 = 256 << 20;

/// Whether a name looks like an archive that can be looked into. Only zip
/// opens from memory; a nested rar or 7z would need its reader pointed at a
/// file path, so those stay closed.
fn nestable(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

/// Extract a nested archive from its outer archive, bounded by `cap`.
/// `None` means it is too large to look into.
fn nested_bytes(outer: &Path, entry: &str, cap: u64) -> io::Result<Option<Vec<u8>>> {
    let mut src = open_entry(outer, entry)?;
    // Read cap + 1 bytes: a cap+1'th byte means "too large". The add is
    // saturating so an "unbounded" cap stays unbounded: wrapping u64::MAX
    // over to zero would read nothing and hand back empty bytes instead.
    let mut buf = Vec::new();
    src.by_ref()
        .take(cap.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > cap {
        return Ok(None);
    }
    Ok(Some(buf))
}

/// List the audio entries of a zip, rar or 7z archive, in archive order.
/// An archive nested one level deep is looked into as well: its entries
/// appear prefixed with the nested name. A deeper nest stays closed - each
/// level would cost another whole extraction - and a nested archive that is
/// corrupt or larger than [`NEST_CAP`] simply does not open.
pub fn list_audio_entries(archive: &Path) -> io::Result<Vec<ArchiveEntry>> {
    let mut out = list(archive, keep)?;
    let nested = list(archive, |name| {
        !name.ends_with('/') && !is_junk(name) && nestable(name)
    })?;
    for e in nested {
        // A broken or huge nested archive must not sink the whole listing.
        let Ok(Some(bytes)) = nested_bytes(archive, &e.name, NEST_CAP) else {
            continue;
        };
        let Ok(mut inner) = ZipArchive::new(Cursor::new(bytes)) else {
            continue;
        };
        for i in 0..inner.len() {
            let Ok(f) = inner.by_index(i) else {
                continue;
            };
            let Ok(name) = f.name() else {
                continue;
            };
            if keep(&name) {
                out.push(ArchiveEntry {
                    name: format!("{}/{name}", e.name),
                    size: f.size(),
                    packed: f.compressed_size(),
                });
            }
        }
    }
    Ok(out)
}

/// Every regular file entry, unfiltered - used by the cover-art lookup, which
/// wants `cover.jpg` and friends as much as the music.
pub fn list_all(archive: &Path) -> io::Result<Vec<ArchiveEntry>> {
    list(archive, |name| !name.ends_with('/') && !is_junk(name))
}

fn list(archive: &Path, filter: fn(&str) -> bool) -> io::Result<Vec<ArchiveEntry>> {
    let ext = archive
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "zip" => list_zip(archive, filter),
        "rar" => list_rar(archive, filter),
        "7z" => list_7z(archive, filter),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not an archive: {}", archive.display()),
        )),
    }
}

fn list_zip(archive: &Path, filter: fn(&str) -> bool) -> io::Result<Vec<ArchiveEntry>> {
    let file = File::open(archive)?;
    let mut zip = ZipArchive::new(file)?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let f = match zip.by_index(i) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let name = match f.name() {
            Ok(n) => n.into_owned(),
            Err(_) => continue,
        };
        if filter(&name) {
            out.push(ArchiveEntry {
                name,
                size: f.size(),
                packed: f.compressed_size(),
            });
        }
    }
    Ok(out)
}

fn list_rar(archive: &Path, filter: fn(&str) -> bool) -> io::Result<Vec<ArchiveEntry>> {
    let rar = RarArchive::open_path(archive, RarLimits::default())
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(rar
        .entries()
        .iter()
        .filter(|e| matches!(e.kind, EntryKind::File) && filter(&e.name))
        .map(|e| ArchiveEntry {
            name: e.name.clone(),
            size: e.size,
            packed: if e.packed_size == 0 {
                e.size
            } else {
                e.packed_size
            },
        })
        .collect())
}

fn list_7z(archive: &Path, filter: fn(&str) -> bool) -> io::Result<Vec<ArchiveEntry>> {
    let archive = sevenz_rust2::Archive::open(archive).map_err(io::Error::other)?;
    Ok(archive
        .files
        .iter()
        .filter(|e| e.has_stream && !e.is_directory && filter(&e.name))
        .map(|e| ArchiveEntry {
            name: e.name.clone(),
            size: e.size,
            // Solid blocks report no per-file packed size; the uncompressed
            // size is the honest fallback, same as rar.
            packed: if e.compressed_size == 0 {
                e.size
            } else {
                e.compressed_size
            },
        })
        .collect())
}

/// Find a zip entry by name and describe where its data lives.
struct ZipEntryInfo {
    index: usize,
    size: u64,
    /// Absolute file offset of the entry data, for stored entries only.
    stored_at: Option<u64>,
}

fn zip_entry_info(archive: &File, name: &str) -> io::Result<ZipEntryInfo> {
    let mut zip = ZipArchive::new(archive.try_clone()?)?;
    for i in 0..zip.len() {
        let f = zip.by_index(i)?;
        if f.name()?.as_ref() == name {
            let header_start = f.header_start();
            let stored_at = if f.compression() == zip::CompressionMethod::Stored {
                Some(stored_data_offset(archive, header_start)?)
            } else {
                None
            };
            return Ok(ZipEntryInfo {
                index: i,
                size: f.size(),
                stored_at,
            });
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no entry {name:?} in archive"),
    ))
}

/// Parse the 30-byte local file header at `header_start` to find where the
/// entry's (stored) data begins: header + name + extra field.
fn stored_data_offset(file: &File, header_start: u64) -> io::Result<u64> {
    let mut f = file.try_clone()?;
    f.seek(SeekFrom::Start(header_start))?;
    let mut head = [0u8; 30];
    f.read_exact(&mut head)?;
    if &head[0..4] != b"PK\x03\x04" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local file header signature missing",
        ));
    }
    let name_len = u16::from_le_bytes([head[26], head[27]]) as u64;
    let extra_len = u16::from_le_bytes([head[28], head[29]]) as u64;
    Ok(header_start + 30 + name_len + extra_len)
}

/// A `Read + Seek` stream over one zip entry, decoded on the fly.
pub struct EntryReader {
    file: File,
    index: usize,
    size: u64,
    /// Set for stored entries: reads/seeks bypass the decompression path.
    stored_at: Option<u64>,
    pos: u64,
    /// Decompressed window for deflated entries; `cache_start` is the entry
    /// offset of `cache[0]`.
    cache: Vec<u8>,
    cache_start: u64,
}

impl EntryReader {
    pub fn open(file: File, name: &str) -> io::Result<EntryReader> {
        let info = zip_entry_info(&file, name)?;
        Ok(EntryReader {
            file,
            index: info.index,
            size: info.size,
            stored_at: info.stored_at,
            pos: 0,
            cache: Vec::new(),
            cache_start: 0,
        })
    }

    /// Decompress from the entry start up to `target`, then fill the window.
    fn refill(&mut self, target: u64) -> io::Result<()> {
        let mut f = self.file.try_clone()?;
        let mut zip = ZipArchive::new(&mut f)?;
        let mut entry = zip.by_index(self.index)?;
        // Inflate-and-discard up to the requested position.
        io::copy(&mut (&mut entry).take(target), &mut io::sink())?;
        let mut cache = vec![0u8; CHUNK];
        let mut filled = 0;
        while filled < cache.len() {
            match entry.read(&mut cache[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        cache.truncate(filled);
        self.cache = cache;
        self.cache_start = target;
        Ok(())
    }
}

impl Read for EntryReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.size {
            return Ok(0);
        }
        if let Some(at) = self.stored_at {
            // Stored: the bytes are verbatim in the archive. Clamp at the entry
            // size - past it lies the *next* entry's data, not this one's EOF.
            let mut f = self.file.try_clone()?;
            f.seek(SeekFrom::Start(at + self.pos))?;
            let want = buf.len().min((self.size - self.pos) as usize);
            let n = f.read(&mut buf[..want])?;
            self.pos += n as u64;
            return Ok(n);
        }
        if self.pos < self.cache_start || self.pos >= self.cache_start + self.cache.len() as u64 {
            self.refill(self.pos)?;
            if self.cache.is_empty() {
                return Ok(0); // window refill hit EOF
            }
        }
        let start = (self.pos - self.cache_start) as usize;
        let n = buf
            .len()
            .min(self.cache.len() - start)
            .min((self.size - self.pos) as usize);
        buf[..n].copy_from_slice(&self.cache[start..start + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for EntryReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let base = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::End(p) => self.size as i64 + p,
            SeekFrom::Current(p) => self.pos as i64 + p,
        };
        if base < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative seek position",
            ));
        }
        self.pos = base as u64;
        Ok(self.pos)
    }
}

impl MediaSource for EntryReader {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.size)
    }
}

/// What playback and probing actually consume: any seekable byte source.
pub enum EntrySource {
    /// Zip entry, decoded lazily.
    Zip(EntryReader),
    /// A 7z entry stored verbatim (method Copy) in a non-solid archive: the
    /// bytes sit in the file at a known offset, so reads and seeks go straight
    /// to disk - no decompression, no buffering.
    Direct(Direct7z),
    /// Rar or 7z entry, decompressed into memory up front (neither reader
    /// can seek into the middle of a compressed stream).
    Mem(Cursor<Vec<u8>>),
}

/// A 7z entry stored verbatim in the archive file: a window onto the packed
/// stream, which *is* the entry. Seeking is O(1) because nothing is transformed.
pub struct Direct7z {
    file: File,
    /// Absolute file offset of the entry's first byte.
    offset: u64,
    /// Entry length in bytes.
    len: u64,
    /// Bytes consumed so far, relative to `offset`.
    pos: u64,
}

impl Read for Direct7z {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min((self.len - self.pos) as usize);
        if n == 0 {
            return Ok(0);
        }
        self.file.seek(SeekFrom::Start(self.offset + self.pos))?;
        let n = self.file.by_ref().take(n as u64).read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Direct7z {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::End(p) => self.len as i64 + p,
            SeekFrom::Current(p) => self.pos as i64 + p,
        };
        // Clamped like a Cursor: past the end is allowed, reads then yield 0.
        self.pos = target.max(0) as u64;
        Ok(self.pos)
    }
}

impl MediaSource for Direct7z {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

impl Read for EntrySource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            EntrySource::Zip(r) => r.read(buf),
            EntrySource::Direct(d) => d.read(buf),
            EntrySource::Mem(c) => c.read(buf),
        }
    }
}

impl Seek for EntrySource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self {
            EntrySource::Zip(r) => r.seek(pos),
            EntrySource::Direct(d) => d.seek(pos),
            EntrySource::Mem(c) => c.seek(pos),
        }
    }
}

impl MediaSource for EntrySource {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        match self {
            EntrySource::Zip(r) => r.byte_len(),
            EntrySource::Direct(d) => d.byte_len(),
            EntrySource::Mem(c) => Some(c.get_ref().len() as u64),
        }
    }
}

/// Open `entry` inside `archive` as a playable byte stream.
pub fn open_entry(archive: &Path, entry: &str) -> io::Result<EntrySource> {
    // A name with a slash may live inside a nested archive: extract the
    // prefix, then open the rest within it.
    if let Some((prefix, rest)) = entry.split_once('/') {
        if nestable(prefix) {
            return nested_entry(archive, prefix, rest);
        }
    }
    let ext = archive
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "zip" => Ok(EntrySource::Zip(EntryReader::open(
            File::open(archive)?,
            entry,
        )?)),
        "rar" => Ok(EntrySource::Mem(Cursor::new(rar_entry_bytes(
            archive, entry,
        )?))),
        "7z" => Ok(match sevenz_direct(archive, entry)? {
            Some(src) => src,
            None => EntrySource::Mem(Cursor::new(sevenz_entry_bytes(archive, entry)?)),
        }),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not an archive: {}", archive.display()),
        )),
    }
}

/// Open an entry inside a nested zip archive: the nested archive is extracted
/// whole (bounded by [`NEST_CAP`]) and the entry is read out of it into
/// memory, the same way rar and 7z entries are already handled.
fn nested_entry(outer: &Path, prefix: &str, entry: &str) -> io::Result<EntrySource> {
    let bytes = nested_bytes(outer, prefix, NEST_CAP)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("nested archive {prefix} is too large to open"),
        )
    })?;
    let mut zip = ZipArchive::new(Cursor::new(bytes))?;
    let mut f = zip.by_name(entry).map_err(|_| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("no entry {entry:?} in nested archive {prefix}"),
        )
    })?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(EntrySource::Mem(Cursor::new(buf)))
}

/// Decompress one rar entry fully into memory (RAR streams cannot seek).
fn rar_entry_bytes(archive: &Path, entry: &str) -> io::Result<Vec<u8>> {
    let mut rar = RarArchive::open_path(archive, RarLimits::default())
        .map_err(|e| io::Error::other(e.to_string()))?;
    let idx = rar
        .entries()
        .iter()
        .position(|e| matches!(e.kind, EntryKind::File) && e.name == entry)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no entry {entry:?} in archive"),
            )
        })?;
    let mut out = Vec::new();
    rar.extract(idx, &mut out)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(out)
}

/// A stored (method Copy) entry of a non-solid 7z needs no decoder at all:
/// its bytes sit verbatim in the file, so playback can read and seek them
/// directly instead of buffering the whole entry. `Ok(None)` means the entry
/// needs the decompressing fallback; anything worse than that is an error.
fn sevenz_direct(archive: &Path, entry: &str) -> io::Result<Option<EntrySource>> {
    let head = sevenz_rust2::Archive::open(archive).map_err(io::Error::other)?;
    // Solid blocks mix several files into one packed stream: no single offset.
    if head.is_solid {
        return Ok(None);
    }
    let Some(file_index) = head.files.iter().position(|f| f.name == entry) else {
        return Ok(None);
    };
    let file = &head.files[file_index];
    if !file.has_stream {
        return Ok(None);
    }
    // Only the COPY codec is a verbatim window; anything compressed needs a
    // decoder stack sevenz-rust2 keeps private.
    let reader = sevenz_rust2::ArchiveReader::open(archive, sevenz_rust2::Password::empty())
        .map_err(io::Error::other)?;
    let mut methods = Vec::new();
    reader
        .file_compression_methods(entry, &mut methods)
        .map_err(io::Error::other)?;
    if methods != vec![sevenz_rust2::EncoderMethod::COPY] {
        return Ok(None);
    }
    let Some(block_index) = head.stream_map.file_block_index[file_index] else {
        return Ok(None);
    };
    let pack_index = head.stream_map.block_first_pack_stream_index()[block_index];
    // The pack stream must be exactly this entry and nothing else: same stored
    // length. A mismatch means the offsets do not describe a lone stored file.
    if head.pack_sizes().get(pack_index).copied() != Some(file.size) {
        return Ok(None);
    }
    let offset = sevenz_rust2::SIGNATURE_HEADER_SIZE
        + head.pack_pos()
        + head.stream_map.pack_stream_offsets()[pack_index];
    Ok(Some(EntrySource::Direct(Direct7z {
        file: File::open(archive)?,
        offset,
        len: file.size,
        pos: 0,
    })))
}

/// Decompress one 7z entry fully into memory (7z streams cannot seek).
/// Encrypted archives fail here and wherever the scanner lists them: no
/// password prompt in a terminal player, they are simply not music sources.
fn sevenz_entry_bytes(archive: &Path, entry: &str) -> io::Result<Vec<u8>> {
    let mut reader = sevenz_rust2::ArchiveReader::open(archive, sevenz_rust2::Password::empty())
        .map_err(io::Error::other)?;
    reader.read_file(entry).map_err(io::Error::other)
}

/// Extension hint for symphonia, from the entry name.
pub fn entry_hint_ext(entry: &str) -> Option<String> {
    extension_of(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A zip with one stored and one deflated entry, both carrying known bytes.
    fn make_zip(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("lib.zip");
        let file = File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts_stored: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let opts_deflated: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let stored_data: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        zip.start_file("album/01 - one.wav", opts_stored).unwrap();
        zip.write_all(&stored_data).unwrap();
        // Bigger than one refill window, so reads cross a boundary. Runs of
        // one byte deflate to almost nothing, so this stays fast.
        let deflated_data: Vec<u8> = vec![7u8; CHUNK + 1234];
        zip.start_file("album/02 - two.mp3", opts_deflated).unwrap();
        zip.write_all(&deflated_data).unwrap();
        zip.start_file("cover.jpg", opts_stored).unwrap();
        zip.write_all(b"not audio").unwrap();
        zip.start_file("notes.txt", opts_stored).unwrap();
        zip.write_all(b"ignore me").unwrap();
        zip.finish().unwrap();
        path
    }

    #[test]
    fn lists_only_audio_entries() {
        let dir = std::env::temp_dir().join(format!("kkmp_zip_list_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_zip(&dir);
        let entries = list_audio_entries(&path).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["album/01 - one.wav", "album/02 - two.mp3"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A zip built in memory from (name, bytes) pairs, stored so the fixture
    /// stays small and the bytes survive round trips exactly.
    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts: zip::write::FileOptions<'_, '_, ()> = zip::write::FileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, data) in entries {
                z.start_file(name.to_string(), opts).unwrap();
                z.write_all(data).unwrap();
            }
            z.finish().unwrap();
        }
        buf
    }

    /// An outer zip holding a top-level track and a nested zip; the nested
    /// zip holds two tracks and a second-level zip with a track of its own.
    fn make_nested_zip(dir: &Path) -> std::path::PathBuf {
        let deep = zip_bytes(&[("disc/deep.mp3", b"dddddddd".as_slice())]);
        let inner = zip_bytes(&[
            ("disc/01 - a.mp3", b"aaaaaaaa".as_slice()),
            ("disc/02 - b.mp3", b"bbbbbbbb".as_slice()),
            ("disc/deep.zip", deep.as_slice()),
        ]);
        let path = dir.join("nested.zip");
        let mut z = zip::ZipWriter::new(File::create(&path).unwrap());
        let opts: zip::write::FileOptions<'_, '_, ()> =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
        z.start_file("00 - top.mp3", opts).unwrap();
        z.write_all(b"tttttttt").unwrap();
        z.start_file("inner.zip", opts).unwrap();
        z.write_all(&inner).unwrap();
        z.finish().unwrap();
        path
    }

    #[test]
    fn a_nested_zip_shows_its_tracks() {
        let dir = std::env::temp_dir().join(format!("kkmp_zip_nest_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_nested_zip(&dir);
        let entries = list_audio_entries(&path).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        // Top level first, then the nested archive's own tracks, prefixed.
        assert_eq!(
            names,
            vec![
                "00 - top.mp3",
                "inner.zip/disc/01 - a.mp3",
                "inner.zip/disc/02 - b.mp3"
            ]
        );
        // A second-level nest stays closed.
        assert!(!names.iter().any(|n| n.contains("deep")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_nested_track_opens_for_playback() {
        let dir = std::env::temp_dir().join(format!("kkmp_zip_nestplay_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_nested_zip(&dir);
        let mut src = open_entry(&path, "inner.zip/disc/01 - a.mp3").unwrap();
        let mut buf = Vec::new();
        src.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"aaaaaaaa");
        // A name that is not inside the nested archive is not found.
        assert!(open_entry(&path, "inner.zip/disc/99 - nope.mp3").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_too_big_nested_archive_stays_closed() {
        let dir = std::env::temp_dir().join(format!("kkmp_zip_nestcap_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_nested_zip(&dir);
        // The nested zip is far bigger than four bytes: it stays closed.
        assert!(nested_bytes(&path, "inner.zip", 4).unwrap().is_none());
        // A cap above its size opens it - and an "unbounded" cap must mean
        // the whole content: a wrapped cap + 1 would read nothing and hand
        // back Some(empty), which is_some() alone would not catch.
        let bytes = nested_bytes(&path, "inner.zip", u64::MAX)
            .unwrap()
            .expect("a cap above the size opens the archive");
        let inner = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(
            inner.len(),
            3,
            "the inner zip's own entries come back whole"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_zip_nests_are_nestable() {
        assert!(nestable("disc1.zip"));
        assert!(nestable("DISC1.ZIP"));
        // rar and 7z readers need a file path; they stay closed.
        assert!(!nestable("disc1.rar"));
        assert!(!nestable("disc1.7z"));
        assert!(!nestable("track.mp3"));
    }

    #[test]
    fn stored_entry_reads_and_seeks_exactly() {
        let dir = std::env::temp_dir().join(format!("kkmp_zip_stored_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_zip(&dir);
        let mut r = EntryReader::open(File::open(&path).unwrap(), "album/01 - one.wav").unwrap();
        assert_eq!(r.byte_len(), Some(300_000));
        // Seek to an odd spot near the end and read across it.
        r.seek(SeekFrom::Start(299_990)).unwrap();
        let mut tail = Vec::new();
        r.read_to_end(&mut tail).unwrap();
        assert_eq!(
            tail,
            &(0..300_000).map(|i| (i % 251) as u8).collect::<Vec<u8>>()[299_990..]
        );
        // And the whole file, start to finish.
        let mut r = EntryReader::open(File::open(&path).unwrap(), "album/01 - one.wav").unwrap();
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        assert_eq!(all.len(), 300_000);
        assert_eq!(all[12_345], (12_345 % 251) as u8);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deflated_entry_reads_across_window_boundaries() {
        let dir = std::env::temp_dir().join(format!("kkmp_zip_deflate_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_zip(&dir);
        let mut r = EntryReader::open(File::open(&path).unwrap(), "album/02 - two.mp3").unwrap();
        assert_eq!(r.byte_len(), Some((CHUNK + 1234) as u64));
        let mut all = Vec::new();
        r.read_to_end(&mut all).unwrap();
        assert_eq!(all, vec![7u8; CHUNK + 1234]);
        // Seek backwards across a refill boundary and re-read.
        let mut r = EntryReader::open(File::open(&path).unwrap(), "album/02 - two.mp3").unwrap();
        let mut tmp = vec![0u8; 10];
        r.read_exact(&mut tmp).unwrap();
        r.seek(SeekFrom::Start(CHUNK as u64 - 5)).unwrap();
        let mut mid = vec![0u8; 20];
        r.read_exact(&mut mid).unwrap();
        assert_eq!(mid, vec![7u8; 20]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A 7z with one audio entry, one cover and one junk file, written by the
    /// same crate that reads it: no external 7z tooling in the test path.
    fn make_7z(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("lib.7z");
        let file = File::create(&path).unwrap();
        let mut w = sevenz_rust2::ArchiveWriter::new(file).unwrap();
        let data: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("album/01 - one.wav"),
            Some(Cursor::new(data.clone())),
        )
        .unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("cover.jpg"),
            Some(Cursor::new(b"not audio".to_vec())),
        )
        .unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("notes.txt"),
            Some(Cursor::new(b"ignore me".to_vec())),
        )
        .unwrap();
        w.finish().unwrap();
        path
    }

    /// A 7z whose entries are stored verbatim (method Copy), the shape most
    /// archive tools produce for already-compressed audio.
    fn make_stored_7z(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("stored.7z");
        let file = File::create(&path).unwrap();
        let mut w = sevenz_rust2::ArchiveWriter::new(file).unwrap();
        w.set_content_methods(vec![sevenz_rust2::EncoderConfiguration::new(
            sevenz_rust2::EncoderMethod::COPY,
        )]);
        let data: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("album/01 - one.wav"),
            Some(Cursor::new(data.clone())),
        )
        .unwrap();
        w.finish().unwrap();
        path
    }

    #[test]
    fn stored_7z_entries_stream_straight_from_the_file() {
        let dir = std::env::temp_dir().join(format!("kkmp_7z_direct_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_stored_7z(&dir);
        let mut src = open_entry(&path, "album/01 - one.wav").unwrap();
        assert!(
            matches!(src, EntrySource::Direct(_)),
            "a stored entry of a non-solid 7z must not be buffered"
        );
        assert_eq!(src.byte_len(), Some(300_000));
        let mut all = Vec::new();
        src.read_to_end(&mut all).unwrap();
        assert_eq!(
            all,
            (0..300_000).map(|i| (i % 251) as u8).collect::<Vec<u8>>()
        );
        // Seeks are O(1) windows into the file: jump around and re-read.
        let mut src = open_entry(&path, "album/01 - one.wav").unwrap();
        let mut tmp = vec![0u8; 16];
        src.read_exact(&mut tmp).unwrap();
        src.seek(SeekFrom::Start(250_000)).unwrap();
        let mut mid = vec![0u8; 16];
        src.read_exact(&mut mid).unwrap();
        assert_eq!(
            mid,
            (250_000..250_016)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<u8>>()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compressed_7z_entries_fall_back_to_memory() {
        let dir = std::env::temp_dir().join(format!("kkmp_7z_fb_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // make_7z writes with the writer's default (LZMA2).
        let path = make_7z(&dir);
        let mut src = open_entry(&path, "album/01 - one.wav").unwrap();
        assert!(
            matches!(src, EntrySource::Mem(_)),
            "a compressed entry still needs the decompressing fallback"
        );
        let mut all = Vec::new();
        src.read_to_end(&mut all).unwrap();
        assert_eq!(
            all,
            (0..300_000).map(|i| (i % 251) as u8).collect::<Vec<u8>>()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sevenz_lists_only_audio_entries() {
        let dir = std::env::temp_dir().join(format!("kkmp_7z_list_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_7z(&dir);
        assert!(is_archive(&path));
        let entries = list_audio_entries(&path).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["album/01 - one.wav"]);
        assert_eq!(entries[0].size, 300_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sevenz_entry_reads_back_byte_exact() {
        let dir = std::env::temp_dir().join(format!("kkmp_7z_read_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_7z(&dir);
        let mut src = open_entry(&path, "album/01 - one.wav").unwrap();
        let mut all = Vec::new();
        src.read_to_end(&mut all).unwrap();
        assert_eq!(
            all,
            (0..300_000).map(|i| (i % 251) as u8).collect::<Vec<u8>>()
        );
        // And a seek in the middle of the decompressed stream.
        let mut src = open_entry(&path, "album/01 - one.wav").unwrap();
        src.seek(SeekFrom::Start(123_456)).unwrap();
        let mut tail = Vec::new();
        src.read_to_end(&mut tail).unwrap();
        assert_eq!(tail.len(), 300_000 - 123_456);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sevenz_missing_entry_is_an_error() {
        let dir = std::env::temp_dir().join(format!("kkmp_7z_missing_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_7z(&dir);
        assert!(open_entry(&path, "nope.flac").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Off by default: pointed at a real packed album (solid 7z, FLAC, junk
    /// files) via `KKMP_7Z_SAMPLE`. Run manually to prove the reader handles
    /// what the tooling in the wild actually produces.
    #[test]
    #[ignore]
    fn sevenz_real_solid_album() {
        let path = std::env::var("KKMP_7Z_SAMPLE").expect("set KKMP_7Z_SAMPLE to a .7z file");
        let path = std::path::Path::new(&path);
        let entries = list_audio_entries(path).unwrap();
        assert!(!entries.is_empty(), "a packed album has at least one track");
        let first = &entries[0];
        let mut src = open_entry(path, &first.name).unwrap();
        let mut head = vec![0u8; 4];
        src.read_exact(&mut head).unwrap();
        // FLAC / OGG / MP3 / WAV magic - the entry really is the audio.
        let magic = &head[..head.iter().rposition(|b| *b != 0).map_or(4, |i| i + 1)];
        assert!(
            magic.starts_with(b"fLaC")
                || magic.starts_with(b"OggS")
                || magic.starts_with(b"ID3")
                || magic.starts_with(b"RIFF")
                || magic[0] == 0xFF,
            "entry should start with audio magic, got {head:?}"
        );
    }

    #[test]
    fn missing_entry_is_an_error() {
        let dir = std::env::temp_dir().join(format!("kkmp_zip_missing_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_zip(&dir);
        assert!(EntryReader::open(File::open(&path).unwrap(), "nope.flac").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
