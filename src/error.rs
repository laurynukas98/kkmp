use std::fmt;

/// Crate-wide error type. Kept simple on purpose: a TUI surfaces these strings
/// directly in a status/error line.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Json(serde_json::Error),
    /// A playlist/track index was out of range.
    OutOfRange,
    /// No audio device could be opened (headless/CI/SSH).
    NoAudioDevice(String),
    /// A file could not be decoded.
    Decode(String),
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Json(e) => write!(f, "json error: {e}"),
            Error::OutOfRange => write!(f, "index out of range"),
            Error::NoAudioDevice(s) => write!(f, "no audio device: {s}"),
            Error::Decode(s) => write!(f, "decode error: {s}"),
            Error::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
