//! Live internet radio: a minimal HTTP/1.1 reader for `http://` and
//! `https://` streams, with Icecast (ICY) metadata.
//!
//! Deliberately small: parse the URL, open a TCP connection (wrapped in TLS
//! for `https://`), send a GET with `Icy-MetaData: 1`, follow redirects, hand
//! the body bytes to the demuxer through [`IcyReader`] - which strips the
//! server's metadata blocks out of the audio stream and publishes what they
//! say to a shared slot the UI reads once per frame.
//!
//! Limits, stated up front:
//! * **TLS is rustls, against the bundled Mozilla roots.** `https://` stations
//!   are carried by rustls (ring provider, webpki-roots trust); a certificate
//!   that does not verify is reported, never downgraded to plain HTTP.
//! * **No seeking.** A live stream has no position to seek to; the UI refuses
//!   the gesture instead of pretending.
//! * Redirects are followed up to five times; chunked transfer encoding is
//!   decoded; everything else about HTTP is ignored.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use symphonia::core::io::MediaSource;

/// What the stream says is playing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioMeta {
    /// The performer, when the stream's metadata separates one.
    pub artist: Option<String>,
    /// The track or show title.
    pub title: String,
}

/// What the station said about its own broadcast in the response headers.
///
/// A station states these once, when the stream opens. A quiet one states
/// nothing and every field stays `None`: nothing here is guessed at. The
/// numbers are also the station's own configuration rather than measured
/// output, which is why they sit beside the song instead of among the file
/// stats that are measured from the bytes actually played.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Broadcast {
    /// Kilobits per second.
    pub bitrate_kbps: Option<u32>,
    /// Hertz.
    pub sample_rate: Option<u32>,
    /// Discrete channels: 1 mono, 2 stereo.
    pub channels: Option<u8>,
}

/// Ceilings, not station rules: past these a stated number is junk that
/// reached the header by accident, and printing it would read worse than
/// printing nothing at all.
const MAX_BITRATE_KBPS: u32 = 3_200;
const MAX_SAMPLE_RATE: u32 = 768_000;
const MAX_CHANNELS: u32 = 8;

impl Broadcast {
    /// Read the broadcast out of a response's headers.
    ///
    /// Two spellings of the same block are in the wild - Icecast documents
    /// `icy-audio-info`, libshout writes `ice-audio-info` - and the keys
    /// inside arrive prefixed three ways (`bitrate`, `ice-bitrate`,
    /// `icy-bitrate`). Matching the shape rather than any one server's exact
    /// spelling is the whole trick: no station is named here, and neither is
    /// any mount.
    pub fn from_headers(headers: &[(String, String)]) -> Self {
        let mut found = Broadcast::default();
        for (name, value) in headers {
            if name != "ice-audio-info" && name != "icy-audio-info" {
                continue;
            }
            for pair in value.split(';') {
                let (key, raw) = match pair.split_once('=') {
                    Some(kv) => kv,
                    None => continue,
                };
                let Ok(stated) = raw.trim().parse::<u32>() else {
                    continue;
                };
                let lowered = key.trim().to_ascii_lowercase();
                let key = lowered
                    .strip_prefix("ice-")
                    .or_else(|| lowered.strip_prefix("icy-"))
                    .unwrap_or(lowered.as_str());
                match key {
                    "bitrate" => found.bitrate_kbps = stated_within(stated, MAX_BITRATE_KBPS),
                    "samplerate" => found.sample_rate = stated_within(stated, MAX_SAMPLE_RATE),
                    "channels" => {
                        found.channels =
                            stated_within(stated, MAX_CHANNELS).and_then(|c| u8::try_from(c).ok())
                    }
                    _ => {}
                }
            }
        }
        // Where both speak, the block wins: two sources disagreeing about one
        // number is worse than picking one. The legacy single-value headers
        // fill only what the block left out.
        if found.bitrate_kbps.is_none() {
            found.bitrate_kbps =
                header_number(headers, "icy-br").and_then(|n| stated_within(n, MAX_BITRATE_KBPS));
        }
        if found.sample_rate.is_none() {
            found.sample_rate =
                header_number(headers, "icy-sr").and_then(|n| stated_within(n, MAX_SAMPLE_RATE));
        }
        found
    }

    /// True when the station stated nothing at all.
    pub fn is_empty(&self) -> bool {
        *self == Broadcast::default()
    }
}

/// A stated number, or nothing: zero is what a server sends when it does not
/// know, and anything past the ceiling is not something a station broadcasts.
fn stated_within(value: u32, limit: u32) -> Option<u32> {
    (1..=limit).contains(&value).then_some(value)
}

/// One numeric header. Names arrive lowercased from [`read_response`].
fn header_number(headers: &[(String, String)], name: &str) -> Option<u32> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| v.trim().parse::<u32>().ok())
}

/// Why a stream could not be opened.
#[derive(Debug, PartialEq, Eq)]
pub enum StreamError {
    /// The URL is not an http:// or https:// address this crate can carry.
    BadUrl(String),
    /// The network or the response misbehaved.
    Io(String),
    /// A status the stream refused with (after redirects were spent).
    HttpStatus(u16),
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::BadUrl(m) => write!(f, "{m}"),
            StreamError::Io(m) => write!(f, "stream error: {m}"),
            StreamError::HttpStatus(c) => write!(f, "stream replied with status {c}"),
        }
    }
}

/// How many redirects one open may follow.
const MAX_REDIRECTS: usize = 5;

/// Connect and header-read timeouts: generous enough for a slow mount, short
/// enough that a dead station fails instead of hanging the worker for ever.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// True when a track path is an internet radio stream rather than a file.
pub fn is_stream(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    // "https://" does not start with "http://" (the fifth char differs), so
    // both schemes have to be named; the scheme decides TLS in parse_url.
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// A stream address, split the way the reader needs it. `tls` is true for
/// `https://`, which sets the default port and decides whether the TCP
/// connection is wrapped in TLS before the HTTP request goes out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub tls: bool,
}

impl Url {
    /// The port a scheme implies when the URL does not name one.
    fn default_port(tls: bool) -> u16 {
        if tls {
            443
        } else {
            80
        }
    }

    /// True when the port is the scheme's default, so the `Host` header may
    /// omit it (RFC 9110: the default port is implied).
    fn port_is_default(&self) -> bool {
        self.port == Self::default_port(self.tls)
    }
}

/// Parse an `http://` or `https://` URL. Other schemes and a missing host
/// come back as a message fit for the status line.
pub fn parse_url(input: &str) -> Result<Url, String> {
    let (scheme, rest) = input
        .split_once("://")
        .ok_or_else(|| format!("not a URL: {input}"))?;
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "http" => false,
        "https" => true,
        other => {
            return Err(format!(
                "only http:// and https:// streams are supported, got {other}://"
            ))
        }
    };
    let (hostport, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    if hostport.is_empty() {
        return Err(format!("no host in URL: {input}"));
    }
    // IPv6 literals carry their own colons: only split on the last one when
    // it sits outside the brackets.
    let default = Url::default_port(tls);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !hostport.starts_with('[') || hostport.matches(']').count() == 1 => {
            match p.parse::<u16>() {
                Ok(port) => (h.to_ascii_lowercase(), port),
                Err(_) => (hostport.to_ascii_lowercase(), default),
            }
        }
        _ => (hostport.to_ascii_lowercase(), default),
    };
    if host.is_empty() {
        return Err(format!("no host in URL: {input}"));
    }
    Ok(Url {
        host,
        port,
        path,
        tls,
    })
}

/// Resolve a redirect's `Location` against the URL that produced it. An
/// absolute `http://` or `https://` target is parsed fresh; a relative one
/// inherits the base's scheme (and so its TLS-ness and port).
pub fn resolve_location(base: &Url, location: &str) -> Result<Url, String> {
    let location = location.trim();
    let lower = location.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return parse_url(location);
    }
    if let Some(rest) = location.strip_prefix('/') {
        return Ok(Url {
            host: base.host.clone(),
            port: base.port,
            path: format!("/{rest}"),
            tls: base.tls,
        });
    }
    // A bare relative name replaces the last segment of the current path.
    let dir = base.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("/");
    Ok(Url {
        host: base.host.clone(),
        port: base.port,
        path: format!("{dir}/{location}"),
        tls: base.tls,
    })
}

/// Parse one Icecast/Shoutcast metadata block into [`RadioMeta`].
///
/// Two shapes occur in the wild: the raw `Artist - Title` string Icecast
/// sends, and Shoutcast's `StreamTitle='...';` wrapper. Trailing NUL padding
/// and whitespace are dropped; a block with nothing usable in it is None, so
/// a stream that idles its metadata never overwrites a real one with blanks.
pub fn parse_icy_payload(bytes: &[u8]) -> Option<RadioMeta> {
    let text = String::from_utf8_lossy(bytes);
    // A server that miscounts its own block length leaves every later block
    // boundary inside the audio, and the "blocks" read back from it are
    // random bytes -- seen in the wild on an AIS streaming server that
    // announced 6-byte blocks and then sent an 80-byte string, which painted
    // binary noise into the Now Playing title. Real metadata is text: at most
    // a stray replacement character from a title cut mid-character. A block
    // that is mostly replacement characters is not metadata, whatever shape
    // it has, and is dropped before it can reach the screen.
    let total = text.chars().count();
    let broken = text.matches('\u{FFFD}').count();
    if broken * 20 > total * 3 {
        return None;
    }
    // NUL padding is stripped; surrounding whitespace is *not* trimmed off
    // the raw Icecast form, because " - Title" splits into "(no artist)" +
    // "Title" only while its leading space is still there.
    let text = text.trim_matches('\0');
    let payload = if let Some(start) = text.find("StreamTitle='") {
        let rest = &text[start + "StreamTitle='".len()..];
        let end = rest.find('\'')?;
        rest[..end].trim()
    } else {
        text
    };
    if payload.trim().is_empty() {
        return None;
    }
    match payload.split_once(" - ") {
        Some((artist, title)) => {
            let title = title.trim();
            if title.is_empty() {
                return None;
            }
            let artist = artist.trim();
            Some(RadioMeta {
                artist: (!artist.is_empty()).then(|| artist.to_string()),
                title: title.to_string(),
            })
        }
        None => Some(RadioMeta {
            artist: None,
            title: payload.trim().to_string(),
        }),
    }
}

/// Reads exactly enough bytes to fill `dst`, stopping early at EOF.
fn read_exact<R: Read>(r: &mut R, dst: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < dst.len() {
        let n = r.read(&mut dst[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Chunked transfer encoding: hands back the decoded body bytes. Chunk
/// extensions after a `;` and the trailing headers after the last chunk are
/// ignored; a stream that ends mid-chunk simply ends.
pub struct ChunkedReader<R: Read> {
    inner: R,
    /// Bytes still to hand out of the current chunk.
    left: usize,
    /// Where in the chunk framing we are.
    state: ChunkState,
    /// True once the 0-sized terminating chunk has been seen.
    done: bool,
    eof: bool,
}

#[derive(PartialEq)]
enum ChunkState {
    /// Reading the next chunk's size line.
    Size,
    /// Swallowing the CRLF that terminates a chunk's data.
    Cr,
}

/// Read one CRLF/LF-terminated line, up to 256 bytes.
fn read_line<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.len() < 256 {
        if r.read(&mut byte)? == 0 {
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(line)
}

impl<R: Read> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            if self.done || self.eof {
                break;
            }
            if self.state == ChunkState::Cr {
                // The two bytes that terminate a chunk's data.
                let mut crlf = [0u8; 2];
                if read_exact(&mut self.inner, &mut crlf)? < 2 {
                    self.eof = true;
                    break;
                }
                self.state = ChunkState::Size;
                continue;
            }
            // Read a chunk's size line only when the current chunk is fully
            // drained. Mid-chunk - the read below handed back fewer bytes than
            // the chunk holds, which is exactly what a socket or a TLS record
            // does - the loop must keep feeding the *current* chunk's bytes,
            // not mistake them for the next chunk's size line. Reading a size
            // line here is what made a real chunked station (nginx in front of
            // Icecast, where TLS returns partial records) die with "bad chunk
            // size" partway through its first chunk: the audio itself is not
            // hex, so the decoder threw the stream away after under a second.
            if self.left == 0 {
                // A new chunk: its size line decides.
                let line = match read_line(&mut self.inner) {
                    Ok(l) => l,
                    Err(e) => {
                        self.eof = true;
                        return if filled > 0 { Ok(filled) } else { Err(e) };
                    }
                };
                if line.is_empty() {
                    self.eof = true;
                    break;
                }
                let hex = {
                    // Chunk extensions after a ';' are ignored.
                    let end = line.iter().position(|b| *b == b';').unwrap_or(line.len());
                    String::from_utf8_lossy(&line[..end]).trim().to_string()
                };
                let size = usize::from_str_radix(&hex, 16).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("bad chunk size: {hex}"))
                })?;
                if size == 0 {
                    self.done = true;
                    break;
                }
                self.left = size;
            }
            let take = self.left.min(buf.len() - filled);
            let n = self.inner.read(&mut buf[filled..filled + take])?;
            if n == 0 {
                // The server cut the stream mid-chunk: end it here rather
                // than spin on a zero read.
                self.eof = true;
                break;
            }
            filled += n;
            self.left -= n;
            if self.left == 0 {
                self.state = ChunkState::Cr;
            }
        }
        Ok(filled)
    }
}

impl<R: Read> ChunkedReader<R> {
    /// Wrap `inner` as a chunked body reader.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            left: 0,
            state: ChunkState::Size,
            done: false,
            eof: false,
        }
    }
}

/// The byte transport behind an open stream connection: either a bare TCP
/// socket (`http://`) or that socket wrapped in TLS (`https://`). Both ends
/// speak the same HTTP/1.1, so everything above this only ever sees one type.
///
/// The TLS variant is `StreamOwned`, which drives the rustls connection over
/// the socket; the socket read timeout (set before the handshake) therefore
/// still applies to encrypted reads, and a stalled station fails instead of
/// hanging the worker.
///
/// Public only because [`SocketBody`] holds it in a public field; nothing
/// outside this module constructs or matches on it.
pub enum BodyStream {
    Plain(TcpStream),
    // Boxed: `StreamOwned` carries rustls' record buffers (~1 KB), and an
    // enum is as wide as its largest variant, so unboxed it would drag every
    // `Plain` stream along at that size too.
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for BodyStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            BodyStream::Plain(s) => s.read(buf),
            BodyStream::Tls(s) => match s.read(buf) {
                // Most internet radio servers never send a TLS close_notify:
                // a station that ends, restarts, or drops a listener simply
                // closes the TCP connection. rustls surfaces that as an
                // "unexpected EOF" error (its docs require applications to
                // handle it), but for a stream body it is the same event a
                // plain-HTTP stream reports as Ok(0) - the audio has ended.
                // Map it to EOF so playback stops cleanly and offers to
                // reconnect instead of failing as a decode error. A genuine
                // TLS fault (bad record, decrypt failure) keeps its error.
                Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                other => other,
            },
        }
    }
}

impl Write for BodyStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            BodyStream::Plain(s) => s.write(buf),
            BodyStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            BodyStream::Plain(s) => s.flush(),
            BodyStream::Tls(s) => s.flush(),
        }
    }
}

/// The socket side of an open stream: the connection plus whatever body bytes
/// were already read past the header terminator, optionally chunk-decoded.
pub enum SocketBody {
    /// Plain body: the connection plus its pre-buffered bytes.
    Plain {
        stream: Mutex<BodyStream>,
        prebuf: VecDeque<u8>,
    },
    /// Chunked body: the connection lives inside the chunk decoder, which
    /// reads through the same pre-buffer.
    Chunked(ChunkedReader<PrebufReader>),
}

/// The raw connection plus its pre-buffered bytes, as one `Read`.
pub struct PrebufReader {
    stream: Mutex<BodyStream>,
    prebuf: VecDeque<u8>,
}

impl Read for PrebufReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.prebuf.is_empty() {
            let take = buf.len().min(self.prebuf.len());
            for (i, b) in self.prebuf.drain(..take).enumerate() {
                buf[i] = b;
            }
            return Ok(take);
        }
        let mut g = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        g.read(buf)
    }
}

impl Read for SocketBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            SocketBody::Chunked(c) => c.read(buf),
            SocketBody::Plain { stream, prebuf } => {
                if !prebuf.is_empty() {
                    let take = buf.len().min(prebuf.len());
                    for (i, b) in prebuf.drain(..take).enumerate() {
                        buf[i] = b;
                    }
                    return Ok(take);
                }
                stream
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner())
                    .read(buf)
            }
        }
    }
}

/// An audio byte source over a live stream: strips Icecast metadata blocks
/// out of the byte flow and publishes each one's content to `sink`.
///
/// Not seekable - that is the point of a live stream - and reports no length:
/// both facts the demuxer and the UI need to know.
pub struct IcyReader<R: Read + Send + Sync> {
    inner: Mutex<R>,
    /// Audio bytes between two metadata blocks (0: the stream carries none).
    metaint: usize,
    /// How many of those bytes are still to come before the next block.
    countdown: usize,
    /// Stripped audio bytes staged for the demuxer.
    pending: VecDeque<u8>,
    sink: Arc<Mutex<Option<RadioMeta>>>,
    eof: bool,
}

impl<R: Read + Send + Sync> IcyReader<R> {
    pub fn new(inner: R, metaint: usize, sink: Arc<Mutex<Option<RadioMeta>>>) -> Self {
        Self {
            inner: Mutex::new(inner),
            metaint,
            countdown: metaint,
            pending: VecDeque::new(),
            sink,
            eof: false,
        }
    }
}

impl<R: Read + Send + Sync> Read for IcyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            if !self.pending.is_empty() {
                // The space left in `buf`, not its whole length: a previous
                // pass may already have staged bytes into it, and a socket
                // read can stage more than the buf can still hold.
                let take = (buf.len() - filled).min(self.pending.len());
                for (i, b) in self.pending.drain(..take).enumerate() {
                    buf[filled + i] = b;
                }
                filled += take;
                continue;
            }
            if self.eof {
                break;
            }
            // Pull a socket read and feed it through the metaint machine.
            let mut tmp = [0u8; 4096];
            let n = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                g.read(&mut tmp)?
            };
            if n == 0 {
                self.eof = true;
                continue;
            }
            let mut i = 0;
            while i < n {
                // metaint 0 means the stream carries no metadata at all: every
                // byte is audio, and treating them as blocks would eat the
                // music.
                if self.metaint == 0 {
                    self.pending.extend(tmp[i..n].iter().copied());
                    break;
                }
                if self.countdown == 0 {
                    // A metadata block starts here: one length byte, then
                    // the block itself. The byte is not a byte count -- it
                    // is the block length divided by 16, the unit the
                    // protocol uses: ffmpeg's libavformat/http.c reads
                    // `ch * 16` bytes, and every real server measured
                    // paints its blocks in that unit (a size byte of 3 is
                    // a 48-byte block: text plus NUL padding to a multiple
                    // of 16). Its bytes are usually sitting in `tmp`
                    // already; only the tail can span into the next socket
                    // reads, and that tail comes straight from the socket.
                    let size = tmp[i] as usize * 16;
                    i += 1;
                    let mut block = vec![0u8; size];
                    let have = (n - i).min(size);
                    block[..have].copy_from_slice(&tmp[i..i + have]);
                    i += have;
                    if have < size {
                        let got = {
                            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            read_exact(&mut *g, &mut block[have..])?
                        };
                        if got == 0 {
                            // The stream ended inside the block: it is
                            // incomplete, and nothing in it is trustworthy.
                            self.eof = true;
                            break;
                        }
                    }
                    self.countdown = self.metaint;
                    if let Some(meta) = parse_icy_payload(&block) {
                        if let Ok(mut g) = self.sink.lock() {
                            *g = Some(meta);
                        }
                    }
                    continue;
                }
                let copy = (n - i).min(self.countdown);
                self.pending.extend(tmp[i..i + copy].iter().copied());
                self.countdown -= copy;
                i += copy;
            }
        }
        Ok(filled)
    }
}

impl<R: Read + Send + Sync> Seek for IcyReader<R> {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a live stream cannot be seeked",
        ))
    }
}

impl<R: Read + Send + Sync> MediaSource for IcyReader<R> {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// Open `url` and return the stream's audio bytes, metadata stripped and
/// published to `sink`, together with whatever the station said about its
/// broadcast in the response headers. An `https://` station is verified
/// against the bundled Mozilla roots.
pub fn open_stream(
    url: &str,
    sink: Arc<Mutex<Option<RadioMeta>>>,
) -> Result<(IcyReader<SocketBody>, Broadcast), StreamError> {
    open_stream_with_roots(url, sink, default_roots())
}

/// The Mozilla root set the bundled `webpki-roots` carries.
fn default_roots() -> RootCertStore {
    RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

/// [`open_stream`] with an explicit trust store. Production always passes
/// [`default_roots`]; the seam exists so a test can verify against a local
/// certificate without weakening what ships.
fn open_stream_with_roots(
    url: &str,
    sink: Arc<Mutex<Option<RadioMeta>>>,
    roots: RootCertStore,
) -> Result<(IcyReader<SocketBody>, Broadcast), StreamError> {
    let mut target = parse_url(url).map_err(StreamError::BadUrl)?;
    let mut redirects = 0;
    loop {
        // Hostname resolution first: connect_timeout wants a resolved address.
        let addr = (&target.host[..], target.port)
            .to_socket_addrs()
            .map_err(|e| StreamError::Io(format!("cannot resolve {}: {e}", target.host)))?
            .next()
            .ok_or_else(|| StreamError::Io(format!("no address for {}", target.host)))?;
        let tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|e| StreamError::Io(format!("cannot reach {}: {e}", target.host)))?;
        tcp.set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|e| StreamError::Io(e.to_string()))?;
        let _ = tcp.set_nodelay(true);

        // https:// upgrades the socket to TLS before any HTTP goes out; the
        // read timeout was set on the socket, so encrypted reads inherit it.
        let mut stream = if target.tls {
            upgrade_to_tls(tcp, &target.host, &roots).map_err(|e| StreamError::Io(e.to_string()))?
        } else {
            BodyStream::Plain(tcp)
        };

        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}{}\r\nIcy-MetaData: 1\r\nUser-Agent: kkmp\r\nAccept: */*\r\n\r\n",
            target.path,
            target.host,
            if target.port_is_default() {
                String::new()
            } else {
                format!(":{}", target.port)
            }
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| StreamError::Io(e.to_string()))?;
        // Flush before reading: over TLS the handshake and the request only
        // leave once the connection is driven, and a server that never sees
        // the GET would leave the response read waiting for a timeout.
        stream.flush().map_err(|e| StreamError::Io(e.to_string()))?;

        let (status, headers, prebuf) = read_response(&mut stream).map_err(StreamError::Io)?;
        let lower = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };

        if (301..=308).contains(&status) {
            let location = lower("location").ok_or(StreamError::HttpStatus(status))?;
            if redirects >= MAX_REDIRECTS {
                return Err(StreamError::HttpStatus(status));
            }
            redirects += 1;
            target = resolve_location(&target, &location).map_err(StreamError::BadUrl)?;
            continue;
        }
        if status != 200 {
            return Err(StreamError::HttpStatus(status));
        }

        let metaint = ["icy-metaint", "x-icecast-metaint"]
            .iter()
            .filter_map(|name| lower(name))
            .find_map(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let chunked = lower("transfer-encoding")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false);
        // Read once, here: the headers are gone the moment the body starts.
        let broadcast = Broadcast::from_headers(&headers);

        let body = if chunked {
            SocketBody::Chunked(ChunkedReader::new(PrebufReader {
                stream: Mutex::new(stream),
                prebuf,
            }))
        } else {
            SocketBody::Plain {
                stream: Mutex::new(stream),
                prebuf,
            }
        };
        return Ok((IcyReader::new(body, metaint, sink), broadcast));
    }
}

/// Build the rustls client config for an `https://` station: the given trust
/// store, no client auth, and an explicit ring provider so nothing has to be
/// installed process-wide (which rustls allows only once).
///
/// Ring is used even though its `default_provider` is deprecated: the
/// post-quantum alternative (aws-lc-rs) needs a CMake/C toolchain to build,
/// which this project does not carry, and a live radio stream has no
/// "harvest now, decrypt later" exposure that post-quantum would defend
/// against. Ring's TLS 1.2/1.3 plus certificate verification is what matters
/// here, and ring does both.
#[allow(deprecated)]
fn tls_client_config(roots: RootCertStore) -> Result<ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(config)
}

/// Wrap a connected socket in TLS for an `https://` station. The hostname is
/// the SNI server name; a host rustls cannot use as a name comes back as a
/// clear error rather than a silently unverified connection.
fn upgrade_to_tls(tcp: TcpStream, host: &str, roots: &RootCertStore) -> io::Result<BodyStream> {
    let config = tls_client_config(roots.clone()).map_err(io::Error::other)?;
    let server_name = ServerName::try_from(host.to_string()).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot use {host} as a TLS server name: {e}"),
        )
    })?;
    let conn = ClientConnection::new(Arc::new(config), server_name).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("TLS setup failed: {e}"),
        )
    })?;
    Ok(BodyStream::Tls(Box::new(StreamOwned::new(conn, tcp))))
}

/// Status code, headers (names lowercased), and the body bytes that arrived
/// with the header terminator.
type Response = (u16, Vec<(String, String)>, VecDeque<u8>);

/// Read the response status line, headers, and whatever body bytes came with
/// them.
fn read_response(stream: &mut impl Read) -> Result<Response, String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    // Headers are bounded: a server that never ends them is not a server.
    while buf.len() < 16 * 1024 {
        if stream.read(&mut byte).map_err(|e| e.to_string())? == 0 {
            return Err("the connection closed before the response headers".into());
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") || buf.ends_with(b"\n\n") {
            break;
        }
    }
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2))
        .ok_or("response headers never ended")?;
    let head = &buf[..split];
    let prebuf: VecDeque<u8> = buf[split..].iter().copied().collect();

    let head_text = String::from_utf8_lossy(head);
    let mut lines = head_text.lines();
    let status_line = lines.next().ok_or("empty response")?.to_string();
    // "HTTP/1.1 200 OK" and Icecast's non-standard "ICY 200 OK" both carry
    // the code as the first purely-numeric token.
    let status = status_line
        .split_whitespace()
        .find_map(|t| t.parse::<u16>().ok())
        .ok_or_else(|| format!("unparseable status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok((status, headers, prebuf))
}

/// Open `url` as something the playback worker can decode: the stream bytes,
/// metadata stripped, straight into the demuxer.
pub fn file_source(
    url: &str,
    sink: Arc<Mutex<Option<RadioMeta>>>,
) -> Result<(crate::decode::FileSource, Broadcast), crate::decode::DecodeError> {
    let (stream, broadcast) =
        open_stream(url, sink).map_err(|e| crate::decode::DecodeError::Io(e.to_string()))?;
    // No extension hint: a stream's URL says nothing about its codec, so the
    // demuxer probes the bytes themselves.
    let source = crate::decode::FileSource::open_reader(stream, None)?;
    Ok((source, broadcast))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::thread;

    /// Serve one connection: read the request up to its blank line, then hand
    /// `respond` the raw stream to write whatever it likes.
    fn serve(
        listener: TcpListener,
        respond: impl FnOnce(TcpStream) + Send + 'static,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut stream = listener
                .incoming()
                .next()
                .expect("a connection")
                .expect("accepted");
            drain_request(&mut stream);
            respond(stream);
        })
    }

    /// Read the request up to its blank line. Draining matters twice over:
    /// the client's write never blocks, and the close that follows never
    /// lands on unread bytes - which on Windows resets the connection (os
    /// error 10054) and can eat a response the client has not read yet.
    fn drain_request(stream: &mut TcpStream) {
        let mut byte = [0u8; 1];
        let mut seen = Vec::new();
        while seen.len() < 4096 {
            if stream.read(&mut byte).unwrap_or(0) == 0 {
                break;
            }
            seen.push(byte[0]);
            if seen.ends_with(b"\r\n\r\n") {
                break;
            }
        }
    }

    fn new_listener() -> TcpListener {
        TcpListener::bind("127.0.0.1:0").unwrap()
    }

    fn sink() -> Arc<Mutex<Option<RadioMeta>>> {
        Arc::new(Mutex::new(None))
    }

    #[test]
    fn url_parsing_covers_the_shapes_stations_use() {
        let u = parse_url("http://radio.example:8000/live.mp3").unwrap();
        assert_eq!(u.host, "radio.example");
        assert_eq!(u.port, 8000);
        assert_eq!(u.path, "/live.mp3");
        assert!(!u.tls);

        let u = parse_url("http://radio.example").unwrap();
        assert_eq!(u.port, 80);
        assert_eq!(u.path, "/");
        assert!(!u.tls);

        let u = parse_url("HTTP://Radio.Example/X").unwrap();
        assert_eq!(u.host, "radio.example");
        assert_eq!(u.path, "/X");

        // https takes the scheme's default port and sets the TLS flag.
        let u = parse_url("https://radio.example/live").unwrap();
        assert_eq!(u.host, "radio.example");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/live");
        assert!(u.tls);

        // An explicit port survives on either scheme.
        let u = parse_url("https://radio.example:8443/live").unwrap();
        assert_eq!(u.port, 8443);
        assert!(u.tls);
    }

    #[test]
    fn anything_but_a_stream_scheme_is_refused_with_a_reason() {
        // Only http and https are streams; another scheme names itself back.
        assert!(parse_url("ftp://x/y").unwrap_err().contains("ftp"));
        assert!(parse_url("http://").is_err());
        assert!(parse_url("not a url").is_err());
    }

    #[test]
    fn both_stream_schemes_count_as_streams() {
        assert!(is_stream(std::path::Path::new("http://a/1")));
        assert!(is_stream(std::path::Path::new("https://a/1")));
        assert!(is_stream(std::path::Path::new("HTTPS://Radio.Example/X")));
        // A folder or a local file is not a stream.
        assert!(!is_stream(std::path::Path::new("/home/music")));
        assert!(!is_stream(std::path::Path::new("song.mp3")));
    }

    #[test]
    fn the_default_port_is_the_one_the_host_header_may_omit() {
        // RFC 9110: a default port is implied, so the Host header drops it.
        assert!(parse_url("http://h/x").unwrap().port_is_default());
        assert!(parse_url("https://h/x").unwrap().port_is_default());
        assert!(!parse_url("http://h:8080/x").unwrap().port_is_default());
        assert!(!parse_url("https://h:8443/x").unwrap().port_is_default());
        // A non-default port on the "default" number is still explicit: 8080
        // on https is not the https default, and 443 on http is not http's.
        assert!(!parse_url("http://h:443/x").unwrap().port_is_default());
        assert!(!parse_url("https://h:80/x").unwrap().port_is_default());
    }

    #[test]
    fn redirects_resolve_against_the_url_that_sent_them() {
        let base = parse_url("http://h/dir/station.mp3").unwrap();
        assert_eq!(
            resolve_location(&base, "http://other/x").unwrap(),
            parse_url("http://other/x").unwrap()
        );
        assert_eq!(resolve_location(&base, "/moved").unwrap().path, "/moved");
        assert_eq!(
            resolve_location(&base, "new.mp3").unwrap().path,
            "/dir/new.mp3"
        );
        // An absolute https target is parsed fresh, carrying its own scheme.
        let r = resolve_location(&base, "https://other/x").unwrap();
        assert!(r.tls);
        assert_eq!(r.port, 443);
        // A relative target stays on the base scheme and port.
        let tls_base = parse_url("https://h:8443/dir/station.mp3").unwrap();
        let r = resolve_location(&tls_base, "/moved").unwrap();
        assert!(r.tls);
        assert_eq!(r.port, 8443);
        assert_eq!(r.path, "/moved");
    }

    #[test]
    fn icy_metadata_comes_in_two_dialects() {
        assert_eq!(
            parse_icy_payload(b"Artist - Title\0\0\0"),
            Some(RadioMeta {
                artist: Some("Artist".into()),
                title: "Title".into()
            })
        );
        assert_eq!(
            parse_icy_payload(b"StreamTitle='A - B';"),
            Some(RadioMeta {
                artist: Some("A".into()),
                title: "B".into()
            })
        );
        assert_eq!(
            parse_icy_payload(b"StreamTitle='OnlyTitle';"),
            Some(RadioMeta {
                artist: None,
                title: "OnlyTitle".into()
            })
        );
        // Nothing usable: a stream idling its metadata must not overwrite a
        // real one with blanks.
        assert_eq!(parse_icy_payload(b""), None);
        assert_eq!(parse_icy_payload(b"\0\0"), None);
        // An empty artist side is a title-only block, not noise...
        assert_eq!(
            parse_icy_payload(b" - Title"),
            Some(RadioMeta {
                artist: None,
                title: "Title".into()
            })
        );
        // ...but an empty title is: there is nothing to show.
        assert_eq!(parse_icy_payload(b"Artist - "), None);
    }

    #[test]
    fn a_block_of_random_bytes_is_not_metadata() {
        // Captured from a real station whose server miscounts its block
        // length: once the framing slips, every "block" read back is audio.
        // Whatever shape such a block has, it must never reach the screen.
        let garbage: &[u8] = b"\x1a\xa002h\x97\x91\x92\x89&\x1c\x12\x186\x12\x84\x06(\x04\x9ay\x08`aH\x10\x9aleQ\x81A\xa3\x00\x10\x11\xa4\xc2@ul\x9f\x8e\xab\x0c\x12\xe069|\xb1\xe4\x03B\x12\xac\x83DbH";
        assert_eq!(parse_icy_payload(garbage), None);
    }

    #[test]
    fn a_title_cut_mid_character_still_parses() {
        // A station whose title is cut between two bytes of one character
        // loses at most a replacement character -- the block is still real
        // metadata and must survive the garbage filter.
        let cut = b"Late Night - \xe6\xb7";
        assert_eq!(
            parse_icy_payload(cut),
            Some(RadioMeta {
                artist: Some("Late Night".into()),
                title: "\u{FFFD}".into()
            })
        );
    }

    #[test]
    fn chunked_bodies_decode_to_their_payload() {
        let data = b"5\r\nhello\r\n7\r\n world!\r\n0\r\n\r\n".to_vec();
        let mut r = ChunkedReader::new(Cursor::new(data));
        let mut out = String::new();
        r.read_to_string(&mut out).unwrap();
        assert_eq!(out, "hello world!");
    }

    /// A socket - or a TLS record - hands back only the bytes the network
    /// delivered, never the whole slice that was asked for. The chunked
    /// decoder used to reach for the *next* chunk's size line the moment a
    /// data read came back short, so the current chunk's remaining audio was
    /// parsed as a (non-hex) length and a real station died mid-chunk. One
    /// byte per read is the harshest partial-read pattern; it must still
    /// decode byte for byte.
    #[test]
    fn a_chunked_body_whose_data_reads_come_back_one_byte_at_a_time() {
        // The second chunk is seeded with CR+LF: a decoder that drifts out of
        // sync and re-reads a length line mid-chunk might otherwise stumble
        // onto a plausible-looking - and wrong - size instead of failing loudly.
        let chunk1 = vec![0xaa_u8; 300];
        let mut chunk2 = vec![0xbb_u8; 200];
        chunk2[100] = b'\r';
        chunk2[101] = b'\n';

        let mut payload = Vec::new();
        for chunk in [&chunk1, &chunk2] {
            payload.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            payload.extend_from_slice(chunk);
            payload.extend_from_slice(b"\r\n");
        }
        payload.extend_from_slice(b"0\r\n\r\n");

        struct Dribble {
            data: Vec<u8>,
            pos: usize,
        }
        impl Read for Dribble {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                // Hand out at most one byte per call, whatever is asked.
                let take = buf.len().min(1).min(self.data.len() - self.pos);
                if take == 0 {
                    return Ok(0);
                }
                buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                Ok(take)
            }
        }

        let mut r = ChunkedReader::new(Dribble {
            data: payload,
            pos: 0,
        });
        let mut out = Vec::new();
        let mut buf = [0u8; 7]; // an awkward size that straddles chunk boundaries
        loop {
            let n = r
                .read(&mut buf)
                .expect("short reads must not desync the chunked decoder");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }

        let mut expected = chunk1;
        expected.extend_from_slice(&chunk2);
        assert_eq!(out, expected, "the payload must decode byte for byte");
    }

    #[test]
    fn icy_reader_strips_metadata_and_publishes_it() {
        // metaint 4: every four audio bytes, one block. The length byte is
        // in units of 16 -- "A - B" padded with NULs to sixteen bytes is
        // announced as 1, exactly the way real servers frame it.
        let mut block = b"A - B".to_vec();
        block.resize(16, 0);
        let mut data: Vec<u8> = vec![1, 2, 3, 4]; // audio
        data.push(1); // length byte: one 16-byte block
        data.extend_from_slice(&block);
        data.extend_from_slice(&[5, 6, 7, 8]); // audio
        let s = sink();
        let mut r = IcyReader::new(Cursor::new(data), 4, s.clone());
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(
            out,
            vec![1, 2, 3, 4, 5, 6, 7, 8],
            "only audio bytes reach the demuxer"
        );
        assert_eq!(
            *s.lock().unwrap(),
            Some(RadioMeta {
                artist: Some("A".into()),
                title: "B".into()
            })
        );
    }

    #[test]
    fn a_metadata_block_split_across_reads_is_still_one_block() {
        // The block's bytes arrive in two socket reads; the reader must not
        // mistake the tail for audio.
        struct TwoReads {
            data: Vec<u8>,
            pos: usize,
        }
        impl Read for TwoReads {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                // Hand out at most 3 bytes per call, whatever is asked.
                let take = buf.len().min(3).min(self.data.len() - self.pos);
                if take == 0 {
                    return Ok(0);
                }
                buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                Ok(take)
            }
        }
        let mut block = b"A - B!?".to_vec();
        block.resize(16, 0);
        let mut data: Vec<u8> = vec![1, 2]; // audio (metaint 2)
        data.push(1); // length byte: one 16-byte block
        data.extend_from_slice(&block);
        data.extend_from_slice(&[3, 4]); // audio
        let s = sink();
        let mut r = IcyReader::new(TwoReads { data, pos: 0 }, 2, s.clone());
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, vec![1, 2, 3, 4]);
        assert_eq!(
            *s.lock().unwrap(),
            Some(RadioMeta {
                artist: Some("A".into()),
                title: "B!?".into()
            })
        );
    }

    #[test]
    fn a_partial_fill_is_not_overrun_by_a_bigger_later_read() {
        // The decoder's buffer can be smaller than what a socket read
        // stages. A first short read leaves the buf partly staged; the next
        // read stages more than the buf can still hold -- the copy must
        // respect the space left, not the whole buf. (Real ICY framing
        // produced exactly this read pattern and panicked the worker.)
        struct SmallThenBig {
            reads: Vec<Vec<u8>>,
            pos: usize,
        }
        impl Read for SmallThenBig {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.reads.len() {
                    return Ok(0);
                }
                let chunk = &self.reads[self.pos];
                self.pos += 1;
                let take = buf.len().min(chunk.len());
                buf[..take].copy_from_slice(&chunk[..take]);
                Ok(take)
            }
        }
        let inner = SmallThenBig {
            reads: vec![vec![1u8, 2, 3], vec![4, 5, 6, 7, 8, 9, 10, 11, 12, 13]],
            pos: 0,
        };
        let mut reader = IcyReader::new(inner, 0, sink());
        let mut buf = [0u8; 8];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn a_zero_length_byte_means_no_change_and_no_block_bytes() {
        // Real servers send a length byte of 0 when the metadata has not
        // changed: no block follows and the audio simply continues.
        let data: Vec<u8> = vec![
            1, 2, 3, 4, // audio (metaint 4)
            0, // no change announced
            5, 6, 7, 8, // audio continues
        ];
        let s = sink();
        let mut r = IcyReader::new(Cursor::new(data), 4, s.clone());
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(s.lock().unwrap().is_none());
    }

    #[test]
    fn a_mock_icecast_server_delivers_audio_and_metadata() {
        let listener = new_listener();
        let port = listener.local_addr().unwrap().port();
        let handle = serve(listener, |mut stream| {
            stream
                .write_all(
                    b"ICY 200 OK\r\ncontent-type: audio/mpeg\r\nicy-metaint: 16\r\n\
                      ice-audio-info: channels=2;samplerate=44100;bitrate=192\r\n\
                      icy-br: 192\r\n\r\n",
                )
                .unwrap();
            stream.write_all(&[7u8; 16]).unwrap();
            // Real framing: the length byte is in units of 16. "Artist -
            // Title" padded with NULs to forty-eight bytes is announced as 3.
            let mut meta = b"Artist - Title".to_vec();
            meta.resize(48, 0);
            stream.write_all(&[3u8]).unwrap();
            stream.write_all(&meta).unwrap();
            stream.write_all(&[9u8; 16]).unwrap();
            // A brief hold so the client's reads never see a closed socket
            // before it has drained what the server wrote.
            thread::sleep(std::time::Duration::from_millis(150));
        });

        let s = sink();
        let (mut reader, broadcast) =
            open_stream(&format!("http://127.0.0.1:{port}/radio"), s.clone()).unwrap();
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), 32, "two metaint-sized chunks of audio");
        assert_eq!(&out[..16], &[7u8; 16]);
        assert_eq!(&out[16..], &[9u8; 16]);
        assert_eq!(
            *s.lock().unwrap(),
            Some(RadioMeta {
                artist: Some("Artist".into()),
                title: "Title".into()
            })
        );
        // What the server stated about its own broadcast arrives with the
        // audio, through the same open: the numbers are read once and the
        // headers do not survive into the body.
        assert_eq!(
            broadcast,
            Broadcast {
                bitrate_kbps: Some(192),
                sample_rate: Some(44100),
                channels: Some(2),
            }
        );
        handle.join().unwrap();
    }

    #[test]
    fn a_redirect_is_followed_to_its_new_home() {
        let second = new_listener();
        let second_port = second.local_addr().unwrap().port();
        let second_handle = serve(second, |mut stream| {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nICY 200\r\n\r\n")
                .unwrap();
            // metaint 0: pure audio, no metadata blocks.
            stream.write_all(&[3u8; 8]).unwrap();
            thread::sleep(std::time::Duration::from_millis(150));
        });

        let first = new_listener();
        let first_port = first.local_addr().unwrap().port();
        let first_handle = serve(first, move |mut stream| {
            stream
                .write_all(format!("HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{second_port}/moved\r\n\r\n").as_bytes())
                .unwrap();
        });

        let s = sink();
        let (mut reader, _) = open_stream(&format!("http://127.0.0.1:{first_port}/x"), s).unwrap();
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, vec![3u8; 8]);
        first_handle.join().unwrap();
        second_handle.join().unwrap();
    }

    #[test]
    fn a_redirect_loop_gives_up_instead_of_spinning() {
        let listener = new_listener();
        let port = listener.local_addr().unwrap().port();
        // Every answer points back at the same address.
        let handle = thread::spawn(move || {
            for _ in 0..=MAX_REDIRECTS {
                let Some(Ok(mut stream)) = listener.incoming().next() else {
                    break;
                };
                // Drain before answering: closing on an unread request
                // resets the connection on Windows, and the reset races
                // the 302 the client is about to read - the loop cap would
                // then surface as an Io error instead of the refused status.
                drain_request(&mut stream);
                let _ = stream.write_all(
                    format!("HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{port}/x\r\n\r\n")
                        .as_bytes(),
                );
                let _ = stream.flush();
            }
        });
        let err = match open_stream(&format!("http://127.0.0.1:{port}/x"), sink()) {
            Ok(_) => panic!("a redirect loop must be refused"),
            Err(e) => e,
        };
        assert!(
            matches!(err, StreamError::HttpStatus(302)),
            "the loop cap must surface as a refused status: {err:?}"
        );
        handle.join().unwrap();
    }

    #[test]
    fn https_reaches_the_connection_stage_instead_of_being_refused() {
        // .example is a reserved TLD that never resolves, so this fails at
        // name resolution deterministically - which is the point: https used
        // to be refused at parse time (BadUrl), and now it gets past the
        // parser and reaches the socket stage (Io).
        let err = match open_stream("https://radio.example/live", sink()) {
            Ok(_) => panic!("radio.example never resolves; the connect must fail"),
            Err(e) => e,
        };
        assert!(
            matches!(err, StreamError::Io(_)),
            "https must reach the connection stage, not be refused at parse: {err:?}"
        );
    }

    /// True when `cmd` runs at all, so a test can step aside instead of
    /// failing on a machine that lacks it.
    fn command_exists(cmd: &str) -> bool {
        std::process::Command::new(cmd)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// The whole https path end to end: a local TLS server serves a canned
    /// response and [`open_stream_with_roots`] carries it through the real
    /// rustls client - config, handshake, [`BodyStream`], header parsing and
    /// the metadata stripper alike. It also pins the drop behaviour: the
    /// server hangs up with a bare TCP close and no TLS `close_notify` (what
    /// real stations and their load balancers do), which has to read as a
    /// clean end of stream rather than an error. Hermetic (localhost, no
    /// network) but it needs python3 for the server side, so it steps aside
    /// without one.
    #[test]
    fn an_https_stream_is_carried_end_to_end_over_tls() {
        if !command_exists("python3") {
            eprintln!("skipping the https round-trip: python3 not found");
            return;
        }
        use std::io::BufRead;

        // A throwaway certificate for "localhost", trusted by nothing but
        // this test's root store.
        let san = vec!["localhost".to_string()];
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(san).expect("generate a test certificate");
        let dir = std::env::temp_dir().join(format!("kkmp_tls_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();

        // The server binds an ephemeral port, prints it, serves exactly one
        // request, and exits. A raw string keeps python's own escapes intact.
        let script = r#"
import socket, ssl, sys
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(sys.argv[1], sys.argv[2])
srv = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
try:
    srv.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
except OSError:
    pass
srv.bind(('::', 0))
srv.listen(1)
print(srv.getsockname()[1], flush=True)
conn, _ = srv.accept()
tls = ctx.wrap_socket(conn, server_side=True)
head = b''
while b'\r\n\r\n' not in head:
    chunk = tls.recv(1)
    if not chunk:
        break
    head += chunk
tls.sendall(b'HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\n\r\n' + b'\xaa' * 4096)
tls.close()
srv.close()
"#;
        let mut child = std::process::Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(&cert_path)
            .arg(&key_path)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the python TLS server");

        // Read the bound port so the test never fights over a fixed one. If
        // the server could not start at all (no IPv6 to bind, say), step aside
        // rather than fail: that is an environment limit, not a bug in kkmp.
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut port = String::new();
        let got = stdout.read_line(&mut port).unwrap_or(0);
        let port = match got {
            0 => None,
            _ => port.trim().parse::<u16>().ok(),
        };
        let Some(port) = port else {
            eprintln!("skipping the https round-trip: the python server printed no port");
            let _ = child.wait();
            std::fs::remove_dir_all(&dir).ok();
            return;
        };

        // Trust the throwaway certificate, then open the stream for real.
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let (mut reader, _) =
            open_stream_with_roots(&format!("https://localhost:{port}/live"), sink(), roots)
                .expect("the https stream opens");

        let mut buf = [0u8; 64];
        let n = reader.read(&mut buf).expect("read audio over TLS");
        assert!(n > 0, "the stream delivered bytes");
        assert!(
            buf[..n].iter().all(|&b| b == 0xaa),
            "the bytes are the server's payload, not noise"
        );

        // Drain the rest of the payload, then require the server's hang-up -
        // a bare TCP close with no TLS `close_notify`, exactly what a station
        // or its load balancer does to a listener - to read as a clean EOF.
        // [`BodyStream::read`] maps rustls' "unexpected EOF" to Ok(0); without
        // that mapping this read surfaces an io error and playback fails as a
        // decode error instead of stopping gracefully and offering reconnect.
        let mut total = n;
        let mut chunk = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let read = reader
                .read(&mut chunk)
                .expect("a dropped TLS stream must end cleanly, not with an io error");
            if read == 0 {
                break;
            }
            total += read;
            assert!(
                std::time::Instant::now() < deadline,
                "draining the dropped stream hung"
            );
        }
        assert_eq!(total, 4096, "the whole payload arrives before the EOF");

        let _ = child.wait();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Header pairs the way [`read_response`] hands them over: names already
    /// lowercased and values trimmed.
    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_station_states_its_broadcast_in_either_spelling() {
        // Icecast documents `icy-audio-info`; libshout writes `ice-audio-info`.
        // Both carry the same block, and a client that only knows one spelling
        // silently loses the rate and the channels on the other.
        let block = "channels=2;samplerate=48000;bitrate=320";
        for name in ["ice-audio-info", "icy-audio-info"] {
            assert_eq!(
                Broadcast::from_headers(&hdrs(&[(name, block)])),
                Broadcast {
                    bitrate_kbps: Some(320),
                    sample_rate: Some(48000),
                    channels: Some(2),
                },
                "{name} was not read"
            );
        }
    }

    #[test]
    fn keys_are_read_whatever_prefix_the_server_put_on_them() {
        // Three prefixes turn up in the wild for the same three numbers.
        for key in ["bitrate", "ice-bitrate", "icy-bitrate"] {
            let headers = hdrs(&[(
                "ice-audio-info",
                &format!("{key}=128;ice-channels=1;ICY-SAMPLERATE= 22050 "),
            )]);
            assert_eq!(
                Broadcast::from_headers(&headers),
                Broadcast {
                    bitrate_kbps: Some(128),
                    sample_rate: Some(22050),
                    channels: Some(1),
                },
                "{key} was not matched"
            );
        }
    }

    #[test]
    fn a_legacy_header_fills_what_the_block_left_out() {
        // `icy-br` and `icy-sr` predate the block and are read by servers
        // themselves, so they are worth falling back to - but only for the
        // fields the block did not state.
        let headers = hdrs(&[
            ("ice-audio-info", "bitrate=192"),
            ("icy-br", "320"),
            ("icy-sr", "44100"),
        ]);
        assert_eq!(
            Broadcast::from_headers(&headers),
            Broadcast {
                bitrate_kbps: Some(192),
                sample_rate: Some(44100),
                channels: None,
            },
            "the block must win where both speak, and icy-sr must still fill the rate"
        );
    }

    #[test]
    fn a_quiet_station_states_nothing_rather_than_something_wrong() {
        // Zero is what a server sends when it does not know; junk is what
        // reaches a header by accident. Neither is a number worth printing.
        for value in ["0", "", "abc", "99999999"] {
            let headers = hdrs(&[("ice-audio-info", &format!("bitrate={value};samplerate=0"))]);
            assert!(
                Broadcast::from_headers(&headers).is_empty(),
                "{value:?} was taken for a broadcast"
            );
        }
        assert!(Broadcast::from_headers(&hdrs(&[("icy-name", "Example Radio")])).is_empty());
        assert!(Broadcast::default().is_empty());
    }
}
