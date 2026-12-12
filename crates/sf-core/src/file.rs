use std::sync::Arc;
use std::time::{Duration, Instant};

use sf_remote::{Metadata, OpenOptions, RemoteFile, Result};

use crate::{VPath, Vfs};

/// An open file on the drive.
///
/// The server-side handle is opened on first use and reopened transparently
/// if the connection drops, so a long copy survives a reconnect.
pub struct VfsFile {
    vfs: Arc<Vfs>,
    /// Changes if the file is renamed while open.
    path: std::sync::Mutex<VPath>,
    write: bool,
    handle: tokio::sync::Mutex<Option<Arc<dyn RemoteFile>>>,
    read_ahead: std::sync::Mutex<Option<ReadAhead>>,
}

/// Reads smaller than this are served from a read-ahead block of this size.
/// Many programs read in 4 KiB steps; one round trip per step would make
/// them crawl.
const READ_AHEAD: usize = 256 * 1024;
/// How long a read-ahead block is trusted. Short, since another program (or
/// another handle) may change the file.
const READ_AHEAD_TTL: Duration = Duration::from_secs(2);

/// The most recently fetched block of the file.
struct ReadAhead {
    offset: u64,
    data: Arc<Vec<u8>>,
    /// The block ends at the end of the file.
    eof: bool,
    fetched: Instant,
}

impl ReadAhead {
    /// The bytes for a read, if this block can answer it completely.
    fn serve(&self, offset: u64, len: usize) -> Option<Vec<u8>> {
        if self.fetched.elapsed() > READ_AHEAD_TTL || offset < self.offset {
            return None;
        }
        let start = usize::try_from(offset - self.offset).ok()?;
        if start > self.data.len() {
            return None;
        }
        let end = start.saturating_add(len).min(self.data.len());
        // A read running past the block is only complete if the block
        // reaches the end of the file.
        if end - start < len && !self.eof {
            return None;
        }
        Some(self.data[start..end].to_vec())
    }
}

/// Runs an operation on the remote handle; after a dropped connection,
/// reopens the handle and runs it once more.
macro_rules! with_retry {
    ($self:ident, |$file:ident| $body:expr) => {{
        let $file = $self.remote().await?;
        match $body {
            Err(e) if e.is_disconnect() => {
                $self.handle.lock().await.take();
                let $file = $self.remote().await?;
                $body
            }
            other => other,
        }
    }};
}

impl VfsFile {
    pub(crate) fn new(vfs: Arc<Vfs>, path: VPath, write: bool) -> Self {
        Self {
            vfs,
            path: std::sync::Mutex::new(path),
            write,
            handle: tokio::sync::Mutex::new(None),
            read_ahead: std::sync::Mutex::new(None),
        }
    }

    /// Uses an already opened remote handle.
    pub(crate) async fn adopt(&self, handle: Arc<dyn RemoteFile>) {
        *self.handle.lock().await = Some(handle);
    }

    pub fn path(&self) -> VPath {
        self.path.lock().unwrap().clone()
    }

    /// Tells the file it now lives at another path, so that a reopen after
    /// a reconnect finds it.
    pub fn renamed(&self, path: VPath) {
        *self.path.lock().unwrap() = path;
    }

    async fn remote(&self) -> Result<Arc<dyn RemoteFile>> {
        let mut handle = self.handle.lock().await;
        if let Some(file) = &*handle {
            return Ok(file.clone());
        }
        // Never create or truncate here: this also runs when reopening
        // after a reconnect, when the file already holds data.
        let options = OpenOptions {
            read: true,
            write: self.write,
            ..OpenOptions::default()
        };
        let file = self.vfs.open_remote(&self.path(), options).await?;
        *handle = Some(file.clone());
        Ok(file)
    }

    pub async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        if len >= READ_AHEAD {
            return with_retry!(self, |file| file.read_at(offset, len).await);
        }
        let cached = self
            .read_ahead
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|b| b.serve(offset, len));
        if let Some(data) = cached {
            return Ok(data);
        }

        let block = with_retry!(self, |file| file.read_at(offset, READ_AHEAD).await)?;
        let block = ReadAhead {
            offset,
            eof: block.len() < READ_AHEAD,
            data: Arc::new(block),
            fetched: Instant::now(),
        };
        let data = block.data[..len.min(block.data.len())].to_vec();
        *self.read_ahead.lock().unwrap() = Some(block);
        Ok(data)
    }

    fn forget_read_ahead(&self) {
        self.read_ahead.lock().unwrap().take();
    }

    pub async fn write_at(&self, offset: u64, data: &[u8]) -> Result<()> {
        self.forget_read_ahead();
        let result = with_retry!(self, |file| file.write_at(offset, data).await);
        self.vfs.invalidate(&self.path()).await;
        result
    }

    pub async fn set_len(&self, len: u64) -> Result<()> {
        self.forget_read_ahead();
        let result = with_retry!(self, |file| file.set_len(len).await);
        self.vfs.invalidate(&self.path()).await;
        result
    }

    /// Attributes straight from the server, bypassing the cache.
    pub async fn stat(&self) -> Result<Metadata> {
        with_retry!(self, |file| file.stat().await)
    }

    pub async fn sync(&self) -> Result<()> {
        let Some(file) = self.handle.lock().await.clone() else {
            return Ok(()); // never used, nothing to flush
        };
        file.sync().await
    }

    /// Releases the server-side handle. The file can still be used; it
    /// reopens on demand.
    pub async fn close(&self) -> Result<()> {
        match self.handle.lock().await.take() {
            Some(file) => file.close().await,
            None => Ok(()),
        }
    }
}
