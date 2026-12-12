//! FUSE adapter (Linux; macOS with macFUSE).
//!
//! FUSE addresses files by inode number, the VFS by path, so this module
//! keeps a table between the two. The kernel's requests arrive on the
//! session's threads; each one is handed to the async runtime and answered
//! from there, so a slow server (or a password prompt) never blocks the
//! other requests.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    AccessFlags, BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem,
    FopenFlags, Generation, INodeNo, LockOwner, MountOption, OpenFlags, Owner, RenameFlags,
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use sf_core::{FileKind, Metadata, OpenOptions, RemoteError, SetAttrs, VPath, Vfs, VfsFile};
use tracing::{debug, warn};

use crate::{MountError, MountOptions};

/// How long the kernel may cache names and attributes. Short, because the
/// files can change on the server at any time.
const TTL: Duration = Duration::from_secs(1);
const BLOCK_SIZE: u32 = 4096;
/// Reported when the server does not say how big it is.
const NOMINAL_SIZE: u64 = 1 << 40;

pub(crate) struct Host {
    session: Option<fuser::BackgroundSession>,
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(session) = self.session.take()
            && let Err(e) = session.umount_and_join()
        {
            warn!("unmount failed: {e}");
        }
    }
}

fn default_mount_point() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("SFTP Folders"))
}

pub(crate) fn mount(
    vfs: Arc<Vfs>,
    runtime: tokio::runtime::Handle,
    options: MountOptions,
) -> Result<(String, Host), MountError> {
    let mount_point = match &options.mount_point {
        Some(path) => PathBuf::from(path),
        None => default_mount_point().ok_or_else(|| MountError::BadMountPoint("".into()))?,
    };
    let shown = mount_point.display().to_string();
    let failed = |reason: String| MountError::Mount {
        mount_point: shown.clone(),
        reason,
    };
    std::fs::create_dir_all(&mount_point).map_err(|e| failed(e.to_string()))?;

    // SAFETY: getuid and getgid cannot fail and have no preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let fs = Fs {
        inner: Arc::new(Inner {
            vfs,
            runtime,
            inodes: Mutex::new(Inodes::new()),
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            uid,
            gid,
        }),
    };
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("sftp-folders".to_owned()),
        MountOption::Subtype("sftp-folders".to_owned()),
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
    ];
    if cfg!(target_os = "macos") {
        // The name Finder shows; Linux rejects options it does not know.
        config.mount_options.push(MountOption::CUSTOM(format!(
            "volname={}",
            options.volume_label
        )));
    }
    let session = fuser::spawn_mount(fs, &mount_point, &config).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MountError::DriverMissing(e.to_string())
        } else {
            failed(e.to_string())
        }
    })?;
    Ok((
        shown,
        Host {
            session: Some(session),
        },
    ))
}

/// Inode numbers of the paths the kernel knows about.
///
/// Entries are never dropped: the table grows with the number of distinct
/// paths touched while mounted, a few dozen bytes each.
struct Inodes {
    paths: HashMap<u64, VPath>,
    numbers: HashMap<String, u64>,
    next: u64,
}

impl Inodes {
    fn new() -> Self {
        let root = INodeNo::ROOT.0;
        Self {
            paths: HashMap::from([(root, VPath::root())]),
            numbers: HashMap::from([(VPath::root().to_string(), root)]),
            next: root + 1,
        }
    }

    fn path(&self, ino: INodeNo) -> Option<VPath> {
        self.paths.get(&ino.0).cloned()
    }

    fn number(&mut self, path: &VPath) -> INodeNo {
        let key = path.to_string();
        if let Some(&ino) = self.numbers.get(&key) {
            return INodeNo(ino);
        }
        let ino = self.next;
        self.next += 1;
        self.paths.insert(ino, path.clone());
        self.numbers.insert(key, ino);
        INodeNo(ino)
    }

    /// A file or folder moved: it and everything below keep their numbers.
    fn renamed(&mut self, from: &VPath, to: &VPath) {
        let (from_key, to_key) = (from.to_string(), to.to_string());
        // Whatever was at the destination has been replaced.
        if let Some(old) = self.numbers.remove(&to_key) {
            self.paths.remove(&old);
        }
        let below = format!("{from_key}/");
        let moved: Vec<String> = self
            .numbers
            .keys()
            .filter(|key| **key == from_key || key.starts_with(&below))
            .cloned()
            .collect();
        for key in moved {
            let Some(ino) = self.numbers.remove(&key) else {
                continue;
            };
            let new_key = format!("{to_key}{}", &key[from_key.len()..]);
            if let Ok(path) = VPath::parse(&new_key) {
                self.paths.insert(ino, path);
                self.numbers.insert(new_key, ino);
            }
        }
    }
}

struct Open {
    ino: INodeNo,
    file: VfsFile,
}

struct Inner {
    vfs: Arc<Vfs>,
    runtime: tokio::runtime::Handle,
    inodes: Mutex<Inodes>,
    handles: Mutex<HashMap<u64, Arc<Open>>>,
    next_handle: AtomicU64,
    uid: u32,
    gid: u32,
}

fn errno(error: &RemoteError) -> Errno {
    match error {
        RemoteError::NotFound => Errno::ENOENT,
        RemoteError::PermissionDenied
        | RemoteError::AuthFailed(_)
        | RemoteError::HostKeyChanged { .. }
        | RemoteError::HostKeyRejected => Errno::EACCES,
        RemoteError::AlreadyExists => Errno::EEXIST,
        RemoteError::NotADirectory => Errno::ENOTDIR,
        RemoteError::IsADirectory => Errno::EISDIR,
        RemoteError::DirectoryNotEmpty => Errno::ENOTEMPTY,
        RemoteError::CrossServer => Errno::EXDEV,
        RemoteError::Unsupported => Errno::ENOTSUP,
        RemoteError::Timeout => Errno::ETIMEDOUT,
        RemoteError::Disconnected(_) | RemoteError::Connect(_) => Errno::ENOTCONN,
        RemoteError::Cancelled => Errno::ECANCELED,
        RemoteError::Other(_) => Errno::EIO,
    }
}

fn file_type(kind: FileKind) -> FileType {
    match kind {
        FileKind::Dir => FileType::Directory,
        // Links are followed by the server; what they point to shows up
        // when the entry is looked up.
        FileKind::File | FileKind::Symlink | FileKind::Other => FileType::RegularFile,
    }
}

impl Inner {
    fn path(&self, ino: INodeNo) -> Result<VPath, Errno> {
        self.inodes.lock().unwrap().path(ino).ok_or(Errno::ENOENT)
    }

    fn child(&self, parent: INodeNo, name: &OsStr) -> Result<VPath, Errno> {
        // Names the configuration cannot hold are not on the drive.
        let name = name.to_str().ok_or(Errno::ENOENT)?;
        Ok(self.path(parent)?.join(name))
    }

    fn handle(&self, fh: FileHandle) -> Result<Arc<Open>, Errno> {
        self.handles
            .lock()
            .unwrap()
            .get(&fh.0)
            .cloned()
            .ok_or(Errno::EBADF)
    }

    fn attr(&self, ino: INodeNo, meta: &Metadata) -> FileAttr {
        let is_dir = meta.is_dir();
        let time = meta.modified.unwrap_or(UNIX_EPOCH);
        let perm = match meta.permissions {
            Some(mode) => (mode & 0o7777) as u16,
            None if is_dir => 0o755,
            None => 0o644,
        };
        FileAttr {
            ino,
            size: if is_dir { 0 } else { meta.size },
            blocks: meta.size.div_ceil(512),
            atime: meta.accessed.unwrap_or(time),
            mtime: time,
            ctime: time,
            crtime: time,
            kind: file_type(meta.kind),
            // The mounting user owns everything: server-side owners mean
            // nothing locally, and only that user can reach the mount.
            perm: if is_dir { perm | 0o700 } else { perm | 0o600 },
            nlink: if is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: BLOCK_SIZE,
            flags: 0,
        }
    }

    /// Attributes of a path as the kernel should see them now. An open,
    /// written file knows its size better than the server does.
    async fn stat(&self, ino: INodeNo, fh: Option<FileHandle>) -> Result<FileAttr, Errno> {
        let open = match fh {
            Some(fh) => self.handle(fh).ok(),
            None => {
                let handles = self.handles.lock().unwrap();
                handles.values().find(|open| open.ino == ino).cloned()
            }
        };
        let meta = match open {
            Some(open) => open.file.stat().await,
            None => self.vfs.stat(&self.path(ino)?).await,
        };
        meta.map(|meta| self.attr(ino, &meta))
            .map_err(|e| errno(&e))
    }

    async fn entry(&self, path: &VPath) -> Result<FileAttr, Errno> {
        let meta = self.vfs.stat(path).await.map_err(|e| errno(&e))?;
        let ino = self.inodes.lock().unwrap().number(path);
        Ok(self.attr(ino, &meta))
    }

    fn register(&self, ino: INodeNo, file: VfsFile) -> FileHandle {
        let fh = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.handles
            .lock()
            .unwrap()
            .insert(fh, Arc::new(Open { ino, file }));
        FileHandle(fh)
    }
}

fn open_options(flags: i32, create: bool) -> OpenOptions {
    let access = flags & libc::O_ACCMODE;
    OpenOptions {
        read: access != libc::O_WRONLY,
        write: access != libc::O_RDONLY,
        create,
        create_new: create && flags & libc::O_EXCL != 0,
        truncate: flags & libc::O_TRUNC != 0,
    }
}

struct Fs {
    inner: Arc<Inner>,
}

impl Fs {
    /// Runs one request on the async runtime.
    fn run<F>(&self, work: impl FnOnce(Arc<Inner>) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.inner.runtime.spawn(work(self.inner.clone()));
    }
}

impl Filesystem for Fs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.to_owned();
        self.run(|fs| async move {
            let found = match fs.child(parent, &name) {
                Ok(path) => fs.entry(&path).await,
                Err(e) => Err(e),
            };
            match found {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            }
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        self.run(|fs| async move {
            match fs.stat(ino, fh).await {
                Ok(attr) => reply.attr(&TTL, &attr),
                Err(e) => reply.error(e),
            }
        });
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let time = |t: TimeOrNow| match t {
            TimeOrNow::SpecificTime(time) => time,
            TimeOrNow::Now => SystemTime::now(),
        };
        let (atime, mtime) = (atime.map(time), mtime.map(time));
        self.run(|fs| async move {
            let result = async {
                let path = fs.path(ino)?;
                if let Some(size) = size {
                    // Through the open file when there is one, so its own
                    // idea of the contents stays right.
                    let open = fh.and_then(|fh| fs.handle(fh).ok());
                    match open {
                        Some(open) => open.file.set_len(size).await,
                        None => {
                            let attrs = SetAttrs {
                                size: Some(size),
                                ..SetAttrs::default()
                            };
                            fs.vfs.set_attrs(&path, attrs).await
                        }
                    }
                    .map_err(|e| errno(&e))?;
                }
                let attrs = SetAttrs {
                    size: None,
                    modified: mtime,
                    accessed: atime,
                    permissions: mode.map(|mode| mode & 0o7777),
                };
                if attrs.modified.is_some()
                    || attrs.accessed.is_some()
                    || attrs.permissions.is_some()
                {
                    match fs.vfs.set_attrs(&path, attrs).await {
                        // A server that cannot set times or modes should
                        // not make every `cp -p` fail.
                        Ok(()) | Err(RemoteError::Unsupported) => {}
                        Err(e) => return Err(errno(&e)),
                    }
                }
                fs.stat(ino, fh).await
            }
            .await;
            match result {
                Ok(attr) => reply.attr(&TTL, &attr),
                Err(e) => reply.error(e),
            }
        });
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let name = name.to_owned();
        self.run(|fs| async move {
            let result = async {
                let path = fs.child(parent, &name)?;
                fs.vfs.create_dir(&path).await.map_err(|e| errno(&e))?;
                fs.entry(&path).await
            }
            .await;
            match result {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            }
        });
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        self.run(|fs| async move {
            let result = match fs.child(parent, &name) {
                Ok(path) => fs.vfs.remove_file(&path).await.map_err(|e| errno(&e)),
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        });
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name.to_owned();
        self.run(|fs| async move {
            let result = match fs.child(parent, &name) {
                Ok(path) => fs.vfs.remove_dir(&path).await.map_err(|e| errno(&e)),
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        });
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let (name, newname) = (name.to_owned(), newname.to_owned());
        self.run(|fs| async move {
            let result = async {
                if flags.contains(RenameFlags::RENAME_EXCHANGE) {
                    return Err(Errno::EINVAL);
                }
                let from = fs.child(parent, &name)?;
                let to = fs.child(newparent, &newname)?;
                let replace = !flags.contains(RenameFlags::RENAME_NOREPLACE);
                fs.vfs
                    .rename(&from, &to, replace)
                    .await
                    .map_err(|e| errno(&e))?;

                let moved = {
                    let mut inodes = fs.inodes.lock().unwrap();
                    let moved = inodes.number(&from);
                    inodes.renamed(&from, &to);
                    moved
                };
                // Open handles of the file follow it.
                let handles = fs.handles.lock().unwrap();
                for open in handles.values().filter(|open| open.ino == moved) {
                    open.file.renamed(to.clone());
                }
                Ok(())
            }
            .await;
            match result {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        });
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        self.run(|fs| async move {
            let result = async {
                let path = fs.path(ino)?;
                let file = fs
                    .vfs
                    .open(&path, open_options(flags.0, false))
                    .await
                    .map_err(|e| errno(&e))?;
                Ok(fs.register(ino, file))
            }
            .await;
            match result {
                Ok(fh) => reply.opened(fh, FopenFlags::empty()),
                Err(e) => reply.error(e),
            }
        });
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let name = name.to_owned();
        self.run(|fs| async move {
            let result = async {
                let path = fs.child(parent, &name)?;
                let file = fs
                    .vfs
                    .open(&path, open_options(flags, true))
                    .await
                    .map_err(|e| errno(&e))?;
                let meta = file.stat().await.map_err(|e| errno(&e))?;
                let ino = fs.inodes.lock().unwrap().number(&path);
                Ok((fs.attr(ino, &meta), fs.register(ino, file)))
            }
            .await;
            match result {
                Ok((attr, fh)) => {
                    reply.created(&TTL, &attr, Generation(0), fh, FopenFlags::empty())
                }
                Err(e) => reply.error(e),
            }
        });
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.run(|fs| async move {
            let result = match fs.handle(fh) {
                Ok(open) => open
                    .file
                    .read_at(offset, size as usize)
                    .await
                    .map_err(|e| errno(&e)),
                Err(e) => Err(e),
            };
            match result {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(e),
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let data = data.to_vec();
        self.run(|fs| async move {
            let result = match fs.handle(fh) {
                Ok(open) => open
                    .file
                    .write_at(offset, &data)
                    .await
                    .map_err(|e| errno(&e)),
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => reply.written(data.len() as u32),
                Err(e) => reply.error(e),
            }
        });
    }

    /// Called at every `close()` of a descriptor: the last chance to report
    /// a failed upload to the program that wrote the file.
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        self.run(|fs| async move {
            let result = match fs.handle(fh) {
                Ok(open) => open.file.sync().await.map_err(|e| errno(&e)),
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        });
    }

    fn fsync(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.flush(req, ino, fh, LockOwner(0), reply);
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let open = self.inner.handles.lock().unwrap().remove(&fh.0);
        self.run(|_| async move {
            if let Some(open) = open
                && let Err(e) = open.file.close().await
            {
                debug!(path = %open.file.path(), "close failed: {e}");
            }
            reply.ok();
        });
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        self.run(|fs| async move {
            let listed = async {
                let path = fs.path(ino)?;
                let entries = fs.vfs.list(&path).await.map_err(|e| errno(&e))?;
                Ok::<_, Errno>((path, entries))
            }
            .await;
            let (path, entries) = match listed {
                Ok(listed) => listed,
                Err(e) => return reply.error(e),
            };

            // Offsets are positions in: ".", "..", then the entries.
            let parent = fs.inodes.lock().unwrap().number(&path.parent());
            let dots = [(ino, "."), (parent, "..")];
            let mut position = 0u64;
            for (number, name) in dots {
                position += 1;
                if position > offset && reply.add(number, position, FileType::Directory, name) {
                    return reply.ok();
                }
            }
            for entry in entries.iter() {
                position += 1;
                if position <= offset {
                    continue;
                }
                let number = fs.inodes.lock().unwrap().number(&path.join(&entry.name));
                if reply.add(
                    number,
                    position,
                    file_type(entry.metadata.kind),
                    &entry.name,
                ) {
                    break;
                }
            }
            reply.ok();
        });
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn statfs(&self, _req: &Request, ino: INodeNo, reply: ReplyStatfs) {
        self.run(|fs| async move {
            let space = match fs.path(ino) {
                Ok(path) => fs.vfs.space(&path).await,
                Err(_) => None,
            };
            let (total, available) = match space {
                Some(space) => (space.total, space.available),
                None => (NOMINAL_SIZE, NOMINAL_SIZE),
            };
            let block = u64::from(BLOCK_SIZE);
            reply.statfs(
                total / block,
                available / block,
                available / block,
                0,
                0,
                BLOCK_SIZE,
                255,
                BLOCK_SIZE,
            );
        });
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        // The server decides, operation by operation.
        reply.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(path: &str) -> VPath {
        VPath::parse(path).unwrap()
    }

    #[test]
    fn inode_numbers_are_stable_and_follow_renames() {
        let mut inodes = Inodes::new();
        assert_eq!(inodes.number(&VPath::root()), INodeNo::ROOT);
        let dir = inodes.number(&p("/Work/dir"));
        let file = inodes.number(&p("/Work/dir/a.txt"));
        let other = inodes.number(&p("/Work/dir2/a.txt"));
        assert_eq!(inodes.number(&p("/Work/dir")), dir);
        assert_ne!(dir, file);

        inodes.renamed(&p("/Work/dir"), &p("/Work/moved"));
        assert_eq!(inodes.path(dir), Some(p("/Work/moved")));
        assert_eq!(inodes.path(file), Some(p("/Work/moved/a.txt")));
        assert_eq!(
            inodes.path(other),
            Some(p("/Work/dir2/a.txt")),
            "prefix only"
        );
        assert_eq!(inodes.number(&p("/Work/moved/a.txt")), file);
        assert_ne!(inodes.number(&p("/Work/dir")), dir, "the old name is free");
    }

    #[test]
    fn rename_over_an_existing_path_replaces_it() {
        let mut inodes = Inodes::new();
        let a = inodes.number(&p("/Work/a"));
        let b = inodes.number(&p("/Work/b"));
        inodes.renamed(&p("/Work/a"), &p("/Work/b"));
        assert_eq!(inodes.number(&p("/Work/b")), a);
        assert_eq!(inodes.path(b), None);
    }

    #[test]
    fn open_flags_map_to_options() {
        let o = open_options(libc::O_RDONLY, false);
        assert!(o.read && !o.write && !o.create && !o.truncate);
        let o = open_options(libc::O_WRONLY | libc::O_TRUNC, false);
        assert!(!o.read && o.write && o.truncate);
        let o = open_options(libc::O_RDWR | libc::O_EXCL, true);
        assert!(o.read && o.write && o.create && o.create_new);
        let o = open_options(libc::O_WRONLY, true);
        assert!(o.create && !o.create_new);
    }
}
