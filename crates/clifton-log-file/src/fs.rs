//! The filesystem interface the file log is written against (M2 design, S1).
//!
//! Path-based and minimal: exactly what an append-only, segmented log needs. Directories are
//! implicit: the directory of `"log/00000001.seg"` is `"log"`, of `"MANIFEST"` it is `""`.
//!
//! Durability follows POSIX: data written with [`Fs::append`] or [`Fs::truncate`] is durable only
//! after [`Fs::sync`] on that file succeeds; a [`Fs::create`] or [`Fs::remove`] is durable only after
//! [`Fs::sync_dir`] on its directory succeeds (A1, A2). After a failed `sync`, the durability of
//! everything written since the last successful one is **unknown**, and a later `sync` may succeed
//! without making it durable ("fsyncgate", M2 design S3).

use std::fmt;

/// A filesystem error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsError {
    /// The file does not exist.
    NotFound,
    /// The file already exists.
    AlreadyExists,
    /// The disk is full (`ENOSPC`). Nothing was written.
    NoSpace,
    /// An I/O error (`EIO`).
    Io(String),
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsError::NotFound => write!(f, "not found"),
            FsError::AlreadyExists => write!(f, "already exists"),
            FsError::NoSpace => write!(f, "no space left on device"),
            FsError::Io(m) => write!(f, "I/O error: {m}"),
        }
    }
}

impl std::error::Error for FsError {}

/// The directory part of `path` (`""` for a path without `/`).
pub fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

/// The file name part of `path`.
pub fn file_name(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// A minimal POSIX-like filesystem.
pub trait Fs {
    /// Creates an empty file. Fails with [`FsError::AlreadyExists`] if it exists.
    fn create(&mut self, path: &str) -> Result<(), FsError>;
    /// Whether the file exists (as reads see it).
    fn exists(&mut self, path: &str) -> bool;
    /// Appends `data` at the end of the file. On error nothing is written.
    fn append(&mut self, path: &str, data: &[u8]) -> Result<(), FsError>;
    /// The whole contents of the file, as reads see it (which may include data that is not
    /// durable).
    fn read(&mut self, path: &str) -> Result<Vec<u8>, FsError>;
    /// The file's size in bytes, as reads see it.
    fn size(&mut self, path: &str) -> Result<u64, FsError>;
    /// Sets the file's size: cuts it, or extends it with zeros.
    fn truncate(&mut self, path: &str, len: u64) -> Result<(), FsError>;
    /// Makes the file's data durable (`fsync`).
    fn sync(&mut self, path: &str) -> Result<(), FsError>;
    /// Makes creations and removals in `dir` durable (`fsync` of the directory).
    fn sync_dir(&mut self, dir: &str) -> Result<(), FsError>;
    /// The names (not paths) of the files in `dir`, sorted bytewise.
    fn list(&mut self, dir: &str) -> Result<Vec<String>, FsError>;
    /// Removes the file.
    fn remove(&mut self, path: &str) -> Result<(), FsError>;
}
