use std::fmt;

/// Error categories, mirroring `MessageHelper::ErrorCode` of the original code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Malformed or unexpected data.
    Data,
    /// The operation did not complete in time.
    Timeout,
    /// The connection is not in a usable state (closed, not connected).
    State,
    /// An operating system call failed.
    Syscall,
    /// A size limit has been exceeded.
    Size,
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            ErrorKind::Data => "E_DATA",
            ErrorKind::Timeout => "E_TIMEOUT",
            ErrorKind::State => "E_STATE",
            ErrorKind::Syscall => "E_SYSCALL",
            ErrorKind::Size => "E_SIZE",
        };
        f.write_str(s)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{msg} ({kind})")]
pub struct Error {
    pub kind: ErrorKind,
    pub msg: String,
}

impl Error {
    pub fn new(kind: ErrorKind, msg: impl Into<String>) -> Self {
        Self { kind, msg: msg.into() }
    }

    pub fn data(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Data, msg)
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Timeout, msg)
    }

    pub fn state(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::State, msg)
    }

    pub fn is_timeout(&self) -> bool {
        self.kind == ErrorKind::Timeout
    }

    /// Adds context to the error message, keeping the kind.
    pub fn context(mut self, ctx: &str) -> Self {
        self.msg = format!("{ctx}: {}", self.msg);
        self
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        let kind = match e.kind() {
            K::WouldBlock | K::TimedOut => ErrorKind::Timeout,
            K::UnexpectedEof | K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::NotConnected => {
                ErrorKind::State
            }
            K::InvalidData | K::InvalidInput => ErrorKind::Data,
            _ => ErrorKind::Syscall,
        };
        Self::new(kind, e.to_string())
    }
}

impl From<rmp_serde::encode::Error> for Error {
    fn from(e: rmp_serde::encode::Error) -> Self {
        Self::data(format!("msgpack encode: {e}"))
    }
}

impl From<rmp_serde::decode::Error> for Error {
    fn from(e: rmp_serde::decode::Error) -> Self {
        Self::data(format!("msgpack decode: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
