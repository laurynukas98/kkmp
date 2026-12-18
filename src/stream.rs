//! Live internet radio: a minimal HTTP/1.1 reader for plain `http://` streams,
//! with Icecast (ICY) metadata.
//!
//! Deliberately tiny and dependency-free: parse the URL, open a TCP
//! connection, send a GET with `Icy-MetaData: 1`, follow redirects, hand the
//! body bytes to the demuxer through [`IcyReader`] - which strips the server's
//! metadata blocks out of the audio stream and publishes what they say to a
//! shared slot the UI reads once per frame.
//!
//! Limits, stated up front:
//! * **No TLS.** `https://` stations are refused with a clear message rather
//!   than half-supported: the crate carries no TLS stack, and a silent
//!   failure there would be worse than an honest refusal.
//! * **No seeking.** A live stream has no position to seek to; the UI refuses
//!   the gesture instead of pretending.
//! * Redirects are followed up to five times; chunked transfer encoding is
//!   decoded; everything else about HTTP is ignored.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex};

use symphonia::core::io::MediaSource;

/// What the stream says is playing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioMeta {
    /// The performer, when the stream's metadata separates one.
    pub artist: Option<String>,
    /// The track or show title.
    pub title: String,
}

/// Why a stream could not be opened.
#[derive(Debug, PartialEq, Eq)]
pub enum StreamError {
    /// The URL is not a plain http:// address this crate can carry.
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
    path.to_string_lossy()
        .to_ascii_lowercase()
        .starts_with("http://")
}

/// An `http://` address, split the way the reader needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Parse an `http://` URL. Everything else - `https://`, other schemes, a
/// missing host - comes back as a message fit for the status line.
pub fn parse_http_url(input: &str) -> Result<Url, String> {
    let (scheme, rest) = input
        .split_once("://")
        .ok_or_else(|| format!("not a URL: {input}"))?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" => {}
        "https" => {
            return Err(
                "https:// streams need TLS, which kkmp does not carry: use the plain http:// address of the station"
                    .to_string(),
            )
        }
        other => return Err(format!("only http:// streams are supported, got {other}://")),
    }
    let (hostport, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    if hostport.is_empty() {
        return Err(format!("no host in URL: {input}"));
    }
    // IPv6 literals carry their own colons: only split on the last one when
    // it sits outside the brackets.
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if !hostport.starts_with('[') || hostport.matches(']').count() == 1 => {
            match p.parse::<u16>() {
                Ok(port) => (h.to_ascii_lowercase(), port),
                Err(_) => (hostport.to_ascii_lowercase(), 80),
            }
        }
        _ => (hostport.to_ascii_lowercase(), 80),
    };
    if host.is_empty() {
        return Err(format!("no host in URL: {input}"));
    }
    Ok(Url { host, port, path })
}

/// Resolve a redirect's `Location` against the URL that produced it.
pub fn resolve_location(base: &Url, location: &str) -> Result<Url, String> {
    let location = location.trim();
    if location.to_ascii_lowercase().starts_with("http://") {
        return parse_http_url(location);
    }
    if location.to_ascii_lowercase().starts_with("https://") {
        return Err(
            "https:// streams need TLS, which kkmp does not carry: use the plain http:// address of the station"
                .to_string(),
        );
    }
    if let Some(rest) = location.strip_prefix('/') {
        return Ok(Url {
            host: base.host.clone(),
            port: base.port,
            path: format!("/{rest}"),
        });
    }
    // A bare relative name replaces the last segment of the current path.
    let dir = base.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("/");
    Ok(Url {
        host: base.host.clone(),
        port: base.port,
        path: format!("{dir}/{location}"),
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

/// The socket side of an open stream: the connection plus whatever body bytes
/// were already read past the header terminator, optionally chunk-decoded.
pub enum SocketBody {
    /// Plain body: the connection plus its pre-buffered bytes.
    Plain {
        stream: Mutex<TcpStream>,
        prebuf: VecDeque<u8>,
    },
    /// Chunked body: the connection lives inside the chunk decoder, which
    /// reads through the same pre-buffer.
    Chunked(ChunkedReader<PrebufReader>),
}

/// The raw connection plus its pre-buffered bytes, as one `Read`.
pub struct PrebufReader {
    stream: Mutex<TcpStream>,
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
/// published to `sink`.
pub fn open_stream(
    url: &str,
    sink: Arc<Mutex<Option<RadioMeta>>>,
) -> Result<IcyReader<SocketBody>, StreamError> {
    let mut target = parse_http_url(url).map_err(StreamError::BadUrl)?;
    let mut redirects = 0;
    loop {
        // Hostname resolution first: connect_timeout wants a resolved address.
        let addr = (&target.host[..], target.port)
            .to_socket_addrs()
            .map_err(|e| StreamError::Io(format!("cannot resolve {}: {e}", target.host)))?
            .next()
            .ok_or_else(|| StreamError::Io(format!("no address for {}", target.host)))?;
        let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
            .map_err(|e| StreamError::Io(format!("cannot reach {}: {e}", target.host)))?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|e| StreamError::Io(e.to_string()))?;
        let _ = stream.set_nodelay(true);

        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {}{}\r\nIcy-MetaData: 1\r\nUser-Agent: kkmp\r\nAccept: */*\r\n\r\n",
            target.path,
            target.host,
            if target.port == 80 {
                String::new()
            } else {
                format!(":{}", target.port)
            }
        );
        let mut stream = stream;
        stream
            .write_all(request.as_bytes())
            .map_err(|e| StreamError::Io(e.to_string()))?;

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
        return Ok(IcyReader::new(body, metaint, sink));
    }
}

/// Status code, headers (names lowercased), and the body bytes that arrived
/// with the header terminator.
type Response = (u16, Vec<(String, String)>, VecDeque<u8>);

/// Read the response status line, headers, and whatever body bytes came with
/// them.
fn read_response(stream: &mut TcpStream) -> Result<Response, String> {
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
) -> Result<crate::decode::FileSource, crate::decode::DecodeError> {
    let stream =
        open_stream(url, sink).map_err(|e| crate::decode::DecodeError::Io(e.to_string()))?;
    // No extension hint: a stream's URL says nothing about its codec, so the
    // demuxer probes the bytes themselves.
    crate::decode::FileSource::open_reader(stream, None)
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
            // Drain the request so the client's write never blocks.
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
            respond(stream);
        })
    }

    fn new_listener() -> TcpListener {
        TcpListener::bind("127.0.0.1:0").unwrap()
    }

    fn sink() -> Arc<Mutex<Option<RadioMeta>>> {
        Arc::new(Mutex::new(None))
    }

    #[test]
    fn url_parsing_covers_the_shapes_stations_use() {
        let u = parse_http_url("http://radio.example:8000/live.mp3").unwrap();
        assert_eq!(u.host, "radio.example");
        assert_eq!(u.port, 8000);
        assert_eq!(u.path, "/live.mp3");

        let u = parse_http_url("http://radio.example").unwrap();
        assert_eq!(u.port, 80);
        assert_eq!(u.path, "/");

        let u = parse_http_url("HTTP://Radio.Example/X").unwrap();
        assert_eq!(u.host, "radio.example");
        assert_eq!(u.path, "/X");
    }

    #[test]
    fn anything_but_plain_http_is_refused_with_a_reason() {
        let e = parse_http_url("https://radio.example/live").unwrap_err();
        assert!(e.contains("https"), "the message must name TLS: {e}");
        assert!(parse_http_url("ftp://x/y").unwrap_err().contains("ftp"));
        assert!(parse_http_url("http://").is_err());
        assert!(parse_http_url("not a url").is_err());
    }

    #[test]
    fn redirects_resolve_against_the_url_that_sent_them() {
        let base = parse_http_url("http://h/dir/station.mp3").unwrap();
        assert_eq!(
            resolve_location(&base, "http://other/x").unwrap(),
            parse_http_url("http://other/x").unwrap()
        );
        assert_eq!(resolve_location(&base, "/moved").unwrap().path, "/moved");
        assert_eq!(
            resolve_location(&base, "new.mp3").unwrap().path,
            "/dir/new.mp3"
        );
        assert!(resolve_location(&base, "https://x")
            .unwrap_err()
            .contains("https"));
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
                .write_all(b"ICY 200 OK\r\ncontent-type: audio/mpeg\r\nicy-metaint: 16\r\n\r\n")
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
        let mut reader = open_stream(&format!("http://127.0.0.1:{port}/radio"), s.clone()).unwrap();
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
        let mut reader = open_stream(&format!("http://127.0.0.1:{first_port}/x"), s).unwrap();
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
    fn https_is_refused_before_any_socket_is_touched() {
        let err = match open_stream("https://radio.example/live", sink()) {
            Ok(_) => panic!("https must be refused before any socket is touched"),
            Err(e) => e,
        };
        assert!(matches!(err, StreamError::BadUrl(_)), "{err:?}");
        assert!(err.to_string().contains("https"));
    }
}
