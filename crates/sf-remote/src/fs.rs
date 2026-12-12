use std::time::SystemTime;

use async_trait::async_trait;

use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    /// A symlink whose target could not be resolved.
    Symlink,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata {
    pub kind: FileKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    /// Unix permission bits (the low 12 bits of the mode), when known.
    pub permissions: Option<u32>,
}

impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.kind == FileKind::Dir
    }

    /// No write bit for anyone. Only meaningful when permissions are known.
    pub fn is_readonly(&self) -> bool {
        self.permissions.is_some_and(|p| p & 0o222 == 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub metadata: Metadata,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenOptions {
    pub read: bool,
    pub write: bool,
    /// Create the file if it does not exist.
    pub create: bool,
    /// Fail if the file already exists (implies `create`).
    pub create_new: bool,
    pub truncate: bool,
}

impl OpenOptions {
    pub fn read_only() -> Self {
        Self {
            read: true,
            ..Self::default()
        }
    }

    pub fn read_write() -> Self {
        Self {
            read: true,
            write: true,
            ..Self::default()
        }
    }
}

/// Attributes to change; `None` leaves an attribute alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetAttrs {
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub permissions: Option<u32>,
}

/// Capacity of the remote filesystem, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    /// Free bytes available to this user.
    pub available: u64,
}

/// One connected remote server. Paths are absolute, `/`-separated.
#[async_trait]
pub trait RemoteFs: Send + Sync {
    /// The directory the session started in (the user's home, usually).
    fn initial_dir(&self) -> &str;

    /// False once the connection has dropped.
    fn is_connected(&self) -> bool;

    /// Metadata of `path`, following symlinks.
    async fn stat(&self, path: &str) -> Result<Metadata>;

    /// Entries of a directory, without `.` and `..`. Symlinks are resolved,
    /// so a link to a directory is listed as a directory.
    async fn list(&self, path: &str) -> Result<Vec<DirEntry>>;

    async fn open(&self, path: &str, options: OpenOptions) -> Result<Box<dyn RemoteFile>>;

    async fn create_dir(&self, path: &str) -> Result<()>;

    /// Removes an empty directory.
    async fn remove_dir(&self, path: &str) -> Result<()>;

    async fn remove_file(&self, path: &str) -> Result<()>;

    /// Renames or moves. With `replace`, an existing file at `to` is
    /// overwritten; without it the call fails with `AlreadyExists`.
    async fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()>;

    async fn set_attrs(&self, path: &str, attrs: SetAttrs) -> Result<()>;

    /// Disk capacity, or `None` if the server cannot tell.
    async fn space(&self, path: &str) -> Result<Option<Space>>;

    async fn disconnect(&self);
}

/// An open remote file with random access.
#[async_trait]
pub trait RemoteFile: Send + Sync {
    /// Reads up to `len` bytes at `offset`. Shorter only at end of file.
    async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>>;

    /// Writes all of `data` at `offset`, extending the file if needed.
    async fn write_at(&self, offset: u64, data: &[u8]) -> Result<()>;

    async fn stat(&self) -> Result<Metadata>;

    async fn set_len(&self, len: u64) -> Result<()>;

    /// Asks the server to flush to stable storage; a no-op where unsupported.
    async fn sync(&self) -> Result<()>;

    async fn close(&self) -> Result<()>;
}

/// Joins a remote directory and a child name with exactly one `/`.
pub fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_path_handles_root_and_nested() {
        assert_eq!(join_path("/", "a"), "/a");
        assert_eq!(join_path("/home/me", "a.txt"), "/home/me/a.txt");
        assert_eq!(join_path("/home/me/", "a.txt"), "/home/me/a.txt");
    }
}
