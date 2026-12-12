//! SFTP backend on top of `russh` and the raw `russh-sftp` session.
//!
//! The raw session is used rather than the high-level one because the drive
//! needs positional reads and writes, which map one-to-one onto SFTP requests
//! and can be pipelined.

mod connect;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::future::{join_all, try_join_all};
use russh::Disconnect;
use russh::client::Handle;
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::{FileAttributes, FileType, OpenFlags, SftpHandle, StatusCode};
use sf_config::Profile;
use tracing::debug;

use crate::{
    ConnectContext, DirEntry, FileKind, Metadata, OpenOptions, RemoteError, RemoteFile, RemoteFs,
    Result, SetAttrs, Space, join_path,
};
use connect::ClientHandler;

/// Chunk size every SFTP server must accept.
const DEFAULT_CHUNK: u32 = 32 * 1024;
/// Largest chunk used even if the server allows more; keeps a reply within
/// the session's 256 KiB packet limit.
const MAX_CHUNK: u32 = 255 * 1024;

pub struct SftpFs {
    session: Arc<RawSftpSession>,
    handle: Handle<ClientHandler>,
    initial_dir: String,
    caps: Caps,
}

/// What this server supports beyond the base protocol.
#[derive(Debug, Clone, Copy)]
struct Caps {
    read_chunk: u32,
    write_chunk: u32,
    posix_rename: bool,
    statvfs: bool,
    fsync: bool,
}

impl SftpFs {
    pub async fn connect(profile: &Profile, ctx: &ConnectContext) -> Result<Self> {
        let (handle, session, version) = connect::establish(profile, ctx).await?;
        let has = |ext: &str| version.extensions.contains_key(ext);

        let mut caps = Caps {
            read_chunk: DEFAULT_CHUNK,
            write_chunk: DEFAULT_CHUNK,
            posix_rename: has("posix-rename@openssh.com"),
            statvfs: has("statvfs@openssh.com"),
            fsync: has("fsync@openssh.com"),
        };
        if has("limits@openssh.com")
            && let Ok(limits) = session.limits().await
        {
            let clamp = |n: u64| n.clamp(DEFAULT_CHUNK.into(), MAX_CHUNK.into()) as u32;
            // Zero means "no limit" in this extension.
            if limits.max_read_len > 0 {
                caps.read_chunk = clamp(limits.max_read_len);
            }
            if limits.max_write_len > 0 {
                caps.write_chunk = clamp(limits.max_write_len);
            }
        }
        debug!(?caps, "sftp session ready");

        let initial_dir = match &profile.initial_path {
            Some(path) => path.clone(),
            None => session
                .realpath(".")
                .await
                .ok()
                .and_then(|name| name.files.into_iter().next())
                .map(|file| file.filename)
                .unwrap_or_else(|| "/".to_owned()),
        };

        Ok(Self {
            session: Arc::new(session),
            handle,
            initial_dir,
            caps,
        })
    }
}

fn map_err(e: SftpError) -> RemoteError {
    match e {
        SftpError::Status(status) => match status.status_code {
            StatusCode::NoSuchFile => RemoteError::NotFound,
            StatusCode::PermissionDenied => RemoteError::PermissionDenied,
            StatusCode::OpUnsupported => RemoteError::Unsupported,
            StatusCode::NoConnection | StatusCode::ConnectionLost => {
                RemoteError::Disconnected(status.error_message)
            }
            _ if status.error_message.is_empty() => {
                RemoteError::Other(status.status_code.to_string())
            }
            _ => RemoteError::Other(status.error_message),
        },
        SftpError::Timeout => RemoteError::Timeout,
        SftpError::IO(msg) => RemoteError::Disconnected(msg),
        // Either the session task has ended (the channel or connection is
        // gone) or the server broke protocol. Both leave the session unusable,
        // and a fresh connection is the remedy for both.
        SftpError::UnexpectedBehavior(msg) => RemoteError::Disconnected(msg),
        other => RemoteError::Other(other.to_string()),
    }
}

/// SFTP v3 reports most failures as a bare "Failure".
fn is_generic_failure(e: &SftpError) -> bool {
    matches!(e, SftpError::Status(s) if s.status_code == StatusCode::Failure)
}

fn is_eof(e: &SftpError) -> bool {
    matches!(e, SftpError::Status(s) if s.status_code == StatusCode::Eof)
}

fn from_epoch(secs: u32) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.into())
}

fn to_epoch(time: SystemTime) -> u32 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(u32::MAX.into()) as u32)
        .unwrap_or(0)
}

fn metadata(attrs: &FileAttributes) -> Metadata {
    let kind = match attrs.permissions {
        // No mode at all: a plain file is the only sensible guess.
        None => FileKind::File,
        Some(_) => match attrs.file_type() {
            FileType::Dir => FileKind::Dir,
            FileType::File => FileKind::File,
            FileType::Symlink => FileKind::Symlink,
            FileType::Other => FileKind::Other,
        },
    };
    Metadata {
        kind,
        size: attrs.size.unwrap_or(0),
        modified: attrs.mtime.map(from_epoch),
        accessed: attrs.atime.map(from_epoch),
        permissions: attrs.permissions.map(|p| p & 0o7777),
    }
}

#[async_trait]
impl RemoteFs for SftpFs {
    fn initial_dir(&self) -> &str {
        &self.initial_dir
    }

    fn is_connected(&self) -> bool {
        !self.handle.is_closed()
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        let attrs = self.session.stat(path).await.map_err(map_err)?;
        Ok(metadata(&attrs.attrs))
    }

    async fn list(&self, path: &str) -> Result<Vec<DirEntry>> {
        let dir = self.session.opendir(path).await.map_err(map_err)?.handle;

        let mut entries = Vec::new();
        let result = loop {
            match self.session.readdir(&dir).await {
                Ok(batch) => {
                    for file in batch.files {
                        let name = file.filename;
                        if name == "." || name == ".." {
                            continue;
                        }
                        entries.push(DirEntry {
                            name,
                            metadata: metadata(&file.attrs),
                        });
                    }
                }
                Err(e) if is_eof(&e) => break Ok(()),
                Err(e) => break Err(map_err(e)),
            }
        };
        let _ = self.session.close(dir).await;
        result?;

        // Show links as what they point to. Broken links stay links.
        let links: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.metadata.kind == FileKind::Symlink)
            .map(|(i, _)| i)
            .collect();
        let targets = join_all(
            links
                .iter()
                .map(|&i| self.stat_owned(join_path(path, &entries[i].name))),
        )
        .await;
        for (i, target) in links.into_iter().zip(targets) {
            if let Ok(target) = target {
                entries[i].metadata = target;
            }
        }
        Ok(entries)
    }

    async fn open(&self, path: &str, options: OpenOptions) -> Result<Box<dyn RemoteFile>> {
        let mut flags = OpenFlags::empty();
        flags.set(OpenFlags::READ, options.read);
        flags.set(OpenFlags::WRITE, options.write);
        flags.set(OpenFlags::CREATE, options.create || options.create_new);
        flags.set(OpenFlags::EXCLUDE, options.create_new);
        flags.set(OpenFlags::TRUNCATE, options.truncate);

        let handle = match self
            .session
            .open(path, flags, FileAttributes::empty())
            .await
        {
            Ok(handle) => handle.handle,
            Err(e) if is_generic_failure(&e) => {
                // Work out what the bare "Failure" meant.
                return Err(match self.stat(path).await {
                    Ok(meta) if meta.is_dir() => RemoteError::IsADirectory,
                    Ok(_) if options.create_new => RemoteError::AlreadyExists,
                    _ => map_err(e),
                });
            }
            Err(e) => return Err(map_err(e)),
        };
        Ok(Box::new(SftpFile {
            session: self.session.clone(),
            handle,
            caps: self.caps,
            closed: AtomicBool::new(false),
        }))
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        match self.session.mkdir(path, FileAttributes::empty()).await {
            Ok(_) => Ok(()),
            Err(e) if is_generic_failure(&e) && self.stat(path).await.is_ok() => {
                Err(RemoteError::AlreadyExists)
            }
            Err(e) => Err(map_err(e)),
        }
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        match self.session.rmdir(path).await {
            Ok(_) => Ok(()),
            // OpenSSH answers "Failure" for a non-empty directory and
            // "No such file" for a path that is a file.
            Err(e) => Err(match map_err(e) {
                e @ (RemoteError::Other(_) | RemoteError::NotFound) => {
                    match self.stat(path).await {
                        Ok(meta) if meta.is_dir() => RemoteError::DirectoryNotEmpty,
                        Ok(_) => RemoteError::NotADirectory,
                        Err(_) => e,
                    }
                }
                e => e,
            }),
        }
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        match self.session.remove(path).await {
            Ok(_) => Ok(()),
            Err(e) if is_generic_failure(&e) => Err(match self.stat(path).await {
                Ok(meta) if meta.is_dir() => RemoteError::IsADirectory,
                _ => map_err(e),
            }),
            Err(e) => Err(map_err(e)),
        }
    }

    async fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        if replace && self.caps.posix_rename {
            // Atomic replace, where the server offers it.
            return self
                .session
                .posix_rename(from, to)
                .await
                .map(drop)
                .map_err(map_err);
        }

        // The base rename refuses to overwrite, but only says "Failure".
        let target = self.stat(to).await;
        match target {
            Ok(_) if !replace => return Err(RemoteError::AlreadyExists),
            Ok(meta) if meta.is_dir() => self.remove_dir(to).await?,
            Ok(_) => self.remove_file(to).await?,
            Err(_) => {}
        }
        self.session
            .rename(from, to)
            .await
            .map(drop)
            .map_err(map_err)
    }

    async fn set_attrs(&self, path: &str, attrs: SetAttrs) -> Result<()> {
        let mut modified = attrs.modified;
        let mut accessed = attrs.accessed;
        // The protocol can only set both times together.
        if modified.is_some() != accessed.is_some() {
            let current = self.stat(path).await?;
            modified = modified.or(current.modified);
            accessed = accessed.or(current.accessed);
            if modified.is_none() || accessed.is_none() {
                let known = modified.or(accessed);
                modified = known;
                accessed = known;
            }
        }
        let attrs = FileAttributes {
            size: attrs.size,
            permissions: attrs.permissions,
            mtime: modified.map(to_epoch),
            atime: accessed.map(to_epoch),
            ..FileAttributes::empty()
        };
        self.session
            .setstat(path, attrs)
            .await
            .map(drop)
            .map_err(map_err)
    }

    async fn space(&self, path: &str) -> Result<Option<Space>> {
        if !self.caps.statvfs {
            return Ok(None);
        }
        match self.session.statvfs(path).await {
            Ok(vfs) => Ok(Some(Space {
                total: vfs.blocks.saturating_mul(vfs.fragment_size),
                available: vfs.blocks_avail.saturating_mul(vfs.fragment_size),
            })),
            Err(e) => match map_err(e) {
                e @ (RemoteError::Disconnected(_) | RemoteError::Timeout) => Err(e),
                _ => Ok(None),
            },
        }
    }

    async fn disconnect(&self) {
        let _ = self.session.close_session();
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    }
}

impl SftpFs {
    async fn stat_owned(&self, path: String) -> Result<Metadata> {
        self.stat(&path).await
    }
}

struct SftpFile {
    session: Arc<RawSftpSession>,
    handle: SftpHandle,
    caps: Caps,
    closed: AtomicBool,
}

impl SftpFile {
    /// Reads `len` bytes at `offset`, retrying short reads. Shorter than
    /// `len` only at end of file.
    async fn read_chunk(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(len);
        while buf.len() < len {
            let at = offset + buf.len() as u64;
            let want = (len - buf.len()) as u32;
            match self.session.read(&self.handle, at, want).await {
                Ok(data) if data.data.is_empty() => break,
                Ok(data) => buf.extend_from_slice(&data.data),
                Err(e) if is_eof(&e) => break,
                Err(e) => return Err(map_err(e)),
            }
        }
        buf.truncate(len);
        Ok(buf)
    }
}

#[async_trait]
impl RemoteFile for SftpFile {
    async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let chunk = self.caps.read_chunk as usize;
        if len <= chunk {
            return self.read_chunk(offset, len).await;
        }

        // Pipeline the chunks: all requests go out before any reply is awaited.
        let requests = (0..len).step_by(chunk).map(|start| {
            let want = chunk.min(len - start);
            async move {
                let part = self.read_chunk(offset + start as u64, want).await?;
                Result::Ok((want, part))
            }
        });
        let parts: Vec<(usize, Vec<u8>)> = try_join_all(requests).await?;

        let mut out = Vec::with_capacity(len);
        for (want, part) in parts {
            let short = part.len() < want;
            out.extend_from_slice(&part);
            if short {
                break; // end of file
            }
        }
        Ok(out)
    }

    async fn write_at(&self, offset: u64, data: &[u8]) -> Result<()> {
        let chunk = self.caps.write_chunk as usize;
        let requests = data.chunks(chunk).enumerate().map(|(i, part)| async move {
            self.session
                .write(&self.handle, offset + (i * chunk) as u64, part.to_vec())
                .await
                .map(drop)
                .map_err(map_err)
        });
        try_join_all(requests).await.map(drop)
    }

    async fn stat(&self) -> Result<Metadata> {
        let attrs = self.session.fstat(&self.handle).await.map_err(map_err)?;
        Ok(metadata(&attrs.attrs))
    }

    async fn set_len(&self, len: u64) -> Result<()> {
        let attrs = FileAttributes {
            size: Some(len),
            ..FileAttributes::empty()
        };
        self.session
            .fsetstat(&self.handle, attrs)
            .await
            .map(drop)
            .map_err(map_err)
    }

    async fn sync(&self) -> Result<()> {
        if !self.caps.fsync {
            return Ok(());
        }
        self.session
            .fsync(&self.handle)
            .await
            .map(drop)
            .map_err(map_err)
    }

    async fn close(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.session
            .close(&self.handle)
            .await
            .map(drop)
            .map_err(map_err)
    }
}

impl Drop for SftpFile {
    fn drop(&mut self) {
        // Dropped without close(): release the server-side handle anyway.
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let session = self.session.clone();
            let handle = self.handle.clone();
            runtime.spawn(async move {
                let _ = session.close(handle).await;
            });
        }
    }
}
