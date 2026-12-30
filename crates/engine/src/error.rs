use std::io;
use std::path::PathBuf;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("key has {0} bytes, the limit is {max}", max = crate::MAX_KEY_LEN)]
    KeyTooLarge(usize),
    #[error("value has {0} bytes, the limit is {max}", max = crate::MAX_VALUE_LEN)]
    ValueTooLarge(usize),
    #[error("invalid option: {0}")]
    InvalidOption(&'static str),
    /// A file does not match its format in a place that a crash cannot explain.
    #[error("corrupted file {path}: {reason}")]
    Corrupted { path: PathBuf, reason: &'static str },
    /// A write or `fsync` failed earlier. What reached the disk is unknown, so
    /// the engine refuses further writes until it is opened again.
    #[error("writes are disabled after an earlier I/O failure")]
    Poisoned,
    #[error(transparent)]
    Io(#[from] io::Error),
}
