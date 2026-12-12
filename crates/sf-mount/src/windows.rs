//! WinFsp adapter.
//!
//! WinFsp calls into [`DriveFs`] from its dispatcher threads. Those are plain
//! OS threads, so each callback blocks on the tokio runtime for the async
//! VFS call it needs.

use std::ffi::c_void;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sf_core::{
    DirEntry, FileKind, Metadata, OpenOptions, RemoteError, SetAttrs, VPath, Vfs, VfsFile,
};
use tracing::{debug, warn};
use winfsp::U16CStr;
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};

use crate::{MountError, MountOptions};

pub(crate) type Host = FileSystemHost<DriveFs>;

// NTSTATUS values, as the i32 bit patterns WinFsp expects.
const STATUS_END_OF_FILE: i32 = 0xC000_0011_u32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035_u32 as i32;
const STATUS_LOGON_FAILURE: i32 = 0xC000_006D_u32 as i32;
const STATUS_IO_TIMEOUT: i32 = 0xC000_00B5_u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BA_u32 as i32;
const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;
const STATUS_NOT_SAME_DEVICE: i32 = 0xC000_00D4_u32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101_u32 as i32;
const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103_u32 as i32;
const STATUS_CANCELLED: i32 = 0xC000_0120_u32 as i32;
const STATUS_IO_DEVICE_ERROR: i32 = 0xC000_0185_u32 as i32;
const STATUS_CONNECTION_DISCONNECTED: i32 = 0xC000_020C_u32 as i32;
const STATUS_CONNECTION_REFUSED: i32 = 0xC000_0236_u32 as i32;
const STATUS_HOST_UNREACHABLE: i32 = 0xC000_023D_u32 as i32;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

// Create options.
const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;

// Access rights that mean the caller intends to change file contents.
const FILE_WRITE_DATA: u32 = 0x2;
const FILE_APPEND_DATA: u32 = 0x4;

/// Cleanup flag: the file was marked for deletion.
const FSP_CLEANUP_DELETE: u32 = 0x01;

/// Size reported for the drive. The real answer differs per server folder
/// and is unknown until one is connected, so this is only a plausible number
/// that keeps copy dialogs from refusing for lack of space.
const VOLUME_SIZE: u64 = 1 << 40;

const ALLOCATION_UNIT: u64 = 4096;
/// Dispatcher threads. Generous, because a thread waiting on a password
/// prompt for one server must not stall access to the others.
const THREADS: u32 = 16;
/// How long the kernel waits for one request, in milliseconds. Long enough
/// to type a password.
const IRP_TIMEOUT_MS: u32 = 5 * 60 * 1000;

fn status(code: i32) -> winfsp::FspError {
    winfsp::FspError::NTSTATUS(code)
}

fn map_err(e: RemoteError) -> winfsp::FspError {
    status(match e {
        RemoteError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        RemoteError::PermissionDenied => STATUS_ACCESS_DENIED,
        RemoteError::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
        RemoteError::NotADirectory => STATUS_NOT_A_DIRECTORY,
        RemoteError::IsADirectory => STATUS_FILE_IS_A_DIRECTORY,
        RemoteError::DirectoryNotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        RemoteError::CrossServer => STATUS_NOT_SAME_DEVICE,
        RemoteError::Unsupported => STATUS_NOT_SUPPORTED,
        RemoteError::Timeout => STATUS_IO_TIMEOUT,
        RemoteError::Disconnected(_) => STATUS_CONNECTION_DISCONNECTED,
        RemoteError::Connect(_) => STATUS_HOST_UNREACHABLE,
        RemoteError::AuthFailed(_) => STATUS_LOGON_FAILURE,
        RemoteError::Cancelled => STATUS_CANCELLED,
        RemoteError::HostKeyChanged { .. } | RemoteError::HostKeyRejected => {
            STATUS_CONNECTION_REFUSED
        }
        RemoteError::Other(_) => STATUS_IO_DEVICE_ERROR,
    })
}

/// Seconds between the Windows epoch (1601) and the Unix epoch (1970).
const EPOCH_DIFF_SECS: u64 = 11_644_473_600;

/// `SystemTime` to FILETIME (100 ns ticks since 1601).
fn to_filetime(time: SystemTime) -> u64 {
    let since_unix = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    (since_unix.as_secs() + EPOCH_DIFF_SECS) * 10_000_000
        + u64::from(since_unix.subsec_nanos()) / 100
}

/// FILETIME to `SystemTime`; `None` for the "leave unchanged" values.
fn from_filetime(ticks: u64) -> Option<SystemTime> {
    if ticks == 0 || ticks == u64::MAX {
        return None;
    }
    let secs = (ticks / 10_000_000).checked_sub(EPOCH_DIFF_SECS)?;
    let nanos = (ticks % 10_000_000) * 100;
    Some(UNIX_EPOCH + Duration::new(secs, nanos as u32))
}

fn attributes(meta: &Metadata) -> u32 {
    if meta.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    }
}

pub(crate) struct DriveFs {
    vfs: Arc<Vfs>,
    runtime: tokio::runtime::Handle,
    label: String,
    /// Timestamp for folders that have none (the root and server folders).
    mounted_at: u64,
}

/// One open file or directory.
pub(crate) struct Handle {
    /// Changes when the open file is renamed.
    path: RwLock<VPath>,
    is_dir: bool,
    /// `None` for directories.
    file: Option<VfsFile>,
    /// Last attributes seen or produced through this handle.
    meta: Mutex<Metadata>,
    /// Contents were changed through this handle. Some backends only send
    /// changes to the server when the file is closed, so until then this
    /// handle knows the file better than the server does.
    written: AtomicBool,
    /// Timestamps the caller asked for, to re-apply once the contents have
    /// reached the server (an upload would otherwise reset them).
    times: Mutex<Option<SetAttrs>>,
    dir_buffer: SyncDirBuffer,
}

/// WinFsp serialises access to a directory buffer itself (acquiring it takes
/// a lock inside the buffer), so sharing it between dispatcher threads is
/// sound even though the wrapper type holds a raw pointer.
struct SyncDirBuffer(DirBuffer);
unsafe impl Sync for SyncDirBuffer {}
unsafe impl Send for SyncDirBuffer {}

impl Handle {
    fn path(&self) -> VPath {
        self.path.read().unwrap().clone()
    }

    fn meta(&self) -> Metadata {
        self.meta.lock().unwrap().clone()
    }

    fn file(&self) -> winfsp::Result<&VfsFile> {
        self.file
            .as_ref()
            .ok_or_else(|| status(STATUS_FILE_IS_A_DIRECTORY))
    }

    /// Records a new size after a write or truncate through this handle.
    fn resized(&self, size: u64) -> Metadata {
        self.written.store(true, Ordering::SeqCst);
        let mut meta = self.meta.lock().unwrap();
        meta.size = size;
        meta.modified = Some(SystemTime::now());
        meta.clone()
    }
}

impl DriveFs {
    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    fn parse(&self, name: &U16CStr) -> winfsp::Result<VPath> {
        VPath::parse(&name.to_string_lossy()).map_err(map_err)
    }

    fn fill(&self, info: &mut FileInfo, meta: &Metadata) {
        let size = if meta.is_dir() { 0 } else { meta.size };
        let modified = meta.modified.map_or(self.mounted_at, to_filetime);
        info.file_attributes = attributes(meta);
        info.reparse_tag = 0;
        info.file_size = size;
        info.allocation_size = size.div_ceil(ALLOCATION_UNIT) * ALLOCATION_UNIT;
        info.creation_time = modified;
        info.last_write_time = modified;
        info.change_time = modified;
        info.last_access_time = meta.accessed.map_or(modified, to_filetime);
        info.index_number = 0;
        info.hard_links = 0;
        info.ea_size = 0;
    }

    fn handle(&self, path: VPath, meta: Metadata, file: Option<VfsFile>) -> Handle {
        Handle {
            path: RwLock::new(path),
            is_dir: meta.is_dir(),
            file,
            meta: Mutex::new(meta),
            written: AtomicBool::new(false),
            times: Mutex::new(None),
            dir_buffer: SyncDirBuffer(DirBuffer::new()),
        }
    }

    fn dir_info(&self, name: &str, meta: &Metadata) -> Option<DirInfo> {
        let mut info = DirInfo::<255>::new();
        // Names longer than a path component may be cannot be shown.
        info.set_name(name).ok()?;
        self.fill(info.file_info_mut(), meta);
        Some(info)
    }
}

impl FileSystemContext for DriveFs {
    type FileContext = Handle;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let path = self.parse(file_name)?;
        let meta = self.block_on(self.vfs.stat(&path)).map_err(map_err)?;
        // No security descriptor: remote permissions do not map onto
        // Windows ACLs, and the server enforces its own anyway.
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: attributes(&meta),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Handle> {
        let path = self.parse(file_name)?;
        let meta = self.block_on(self.vfs.stat(&path)).map_err(map_err)?;
        if meta.is_dir() && create_options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(status(STATUS_FILE_IS_A_DIRECTORY));
        }
        if !meta.is_dir() && create_options & FILE_DIRECTORY_FILE != 0 {
            return Err(status(STATUS_NOT_A_DIRECTORY));
        }

        let file = if meta.is_dir() {
            None
        } else {
            let options = OpenOptions {
                read: true,
                write: granted_access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0,
                ..OpenOptions::default()
            };
            // Lazy: nothing is opened on the server until the first read
            // or write.
            Some(
                self.block_on(self.vfs.open(&path, options))
                    .map_err(map_err)?,
            )
        };
        self.fill(file_info.as_mut(), &meta);
        Ok(self.handle(path, meta, file))
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Handle> {
        let path = self.parse(file_name)?;
        let now = Some(SystemTime::now());
        let (kind, file) = if create_options & FILE_DIRECTORY_FILE != 0 {
            self.block_on(self.vfs.create_dir(&path)).map_err(map_err)?;
            (FileKind::Dir, None)
        } else {
            let options = OpenOptions {
                read: true,
                write: true,
                create_new: true,
                ..OpenOptions::default()
            };
            let file = self
                .block_on(self.vfs.open(&path, options))
                .map_err(map_err)?;
            (FileKind::File, Some(file))
        };
        let meta = Metadata {
            kind,
            size: 0,
            modified: now,
            accessed: now,
            permissions: None,
        };
        self.fill(file_info.as_mut(), &meta);
        Ok(self.handle(path, meta, file))
    }

    fn overwrite(
        &self,
        context: &Handle,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.block_on(context.file()?.set_len(0)).map_err(map_err)?;
        self.fill(file_info, &context.resized(0));
        Ok(())
    }

    fn cleanup(&self, context: &Handle, _file_name: Option<&U16CStr>, flags: u32) {
        let path = context.path();
        if flags & FSP_CLEANUP_DELETE == 0 {
            // The last handle of a modified file is closing. Finish sending
            // its contents before the caller's close returns, so that what
            // it does next (list the folder, reopen the file) sees them.
            if let Some(file) = &context.file
                && context.written.swap(false, Ordering::SeqCst)
            {
                let times = context.times.lock().unwrap().take();
                let result = self.block_on(async {
                    file.close().await?;
                    match times {
                        Some(times) => self.vfs.set_attrs(&path, times).await,
                        None => Ok(()),
                    }
                });
                match result {
                    Ok(()) | Err(RemoteError::Unsupported) => {}
                    Err(e) => warn!(%path, "saving failed: {e}"),
                }
            }
            return;
        }
        let result = self.block_on(async {
            if let Some(file) = &context.file {
                let _ = file.close().await;
                self.vfs.remove_file(&path).await
            } else {
                self.vfs.remove_dir(&path).await
            }
        });
        // Cleanup cannot report failure; the delete was vetted in set_delete.
        if let Err(e) = result {
            warn!(%path, "delete failed: {e}");
        }
    }

    fn close(&self, context: Handle) {
        if let Some(file) = context.file {
            // Releasing the server handle need not hold up the caller.
            self.runtime.spawn(async move {
                if let Err(e) = file.close().await {
                    debug!(path = %file.path(), "close failed: {e}");
                }
            });
        }
    }

    fn flush(&self, context: Option<&Handle>, file_info: &mut FileInfo) -> winfsp::Result<()> {
        // `None` asks to flush the whole volume; nothing is buffered here.
        let Some(context) = context else {
            return Ok(());
        };
        if let Some(file) = &context.file {
            self.block_on(file.sync()).map_err(map_err)?;
        }
        self.fill(file_info, &context.meta());
        Ok(())
    }

    fn get_file_info(&self, context: &Handle, file_info: &mut FileInfo) -> winfsp::Result<()> {
        if context.written.load(Ordering::SeqCst) {
            self.fill(file_info, &context.meta());
            return Ok(());
        }
        let meta = match self.block_on(self.vfs.stat(&context.path())) {
            Ok(meta) => {
                *context.meta.lock().unwrap() = meta.clone();
                meta
            }
            // Deleted while open: answer from what this handle last knew.
            Err(RemoteError::NotFound) => context.meta(),
            Err(e) => return Err(map_err(e)),
        };
        self.fill(file_info, &meta);
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Handle,
        _file_attributes: u32,
        _creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        _change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let attrs = SetAttrs {
            modified: from_filetime(last_write_time),
            accessed: from_filetime(last_access_time),
            ..SetAttrs::default()
        };
        if attrs.modified.is_some() || attrs.accessed.is_some() {
            *context.times.lock().unwrap() = Some(attrs);
            match self.block_on(self.vfs.set_attrs(&context.path(), attrs)) {
                Ok(()) => {
                    let mut meta = context.meta.lock().unwrap();
                    meta.modified = attrs.modified.or(meta.modified);
                    meta.accessed = attrs.accessed.or(meta.accessed);
                }
                // A server that cannot set times should not make every
                // copy fail at its last step.
                Err(RemoteError::Unsupported) => {}
                Err(e) => return Err(map_err(e)),
            }
        }
        self.fill(file_info, &context.meta());
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Handle,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let current = context.meta().size;
        // Growing the allocation reserves space, which has no remote
        // equivalent; shrinking it below the file size truncates.
        if !set_allocation_size || new_size < current {
            self.block_on(context.file()?.set_len(new_size))
                .map_err(map_err)?;
            context.resized(new_size);
        }
        self.fill(file_info, &context.meta());
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Handle,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        if !delete_file {
            return Ok(());
        }
        let path = context.path();
        if path.is_server() && path.server().is_some_and(|name| self.vfs.is_pending(name)) {
            return Ok(()); // a new folder that never became a connection
        }
        if path.is_root() || path.is_server() {
            return Err(status(STATUS_ACCESS_DENIED));
        }
        if context.is_dir {
            let entries = self.block_on(self.vfs.list(&path)).map_err(map_err)?;
            if !entries.is_empty() {
                return Err(status(STATUS_DIRECTORY_NOT_EMPTY));
            }
        }
        Ok(())
    }

    fn rename(
        &self,
        context: &Handle,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        let from = self.parse(file_name)?;
        let to = self.parse(new_file_name)?;
        self.block_on(self.vfs.rename(&from, &to, replace_if_exists))
            .map_err(map_err)?;
        if let Some(file) = &context.file {
            file.renamed(to.clone());
        }
        *context.path.write().unwrap() = to;
        Ok(())
    }

    fn read(&self, context: &Handle, buffer: &mut [u8], offset: u64) -> winfsp::Result<u32> {
        let data = self
            .block_on(context.file()?.read_at(offset, buffer.len()))
            .map_err(map_err)?;
        if data.is_empty() && !buffer.is_empty() {
            return Err(status(STATUS_END_OF_FILE));
        }
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len() as u32)
    }

    fn write(
        &self,
        context: &Handle,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let file = context.file()?;
        let mut size = context.meta().size;
        // Appends and paging writes depend on the true end of file, which
        // another handle may have moved; ask the server for those.
        if write_to_eof || constrained_io {
            size = self.block_on(file.stat()).map_err(map_err)?.size;
        }

        let offset = if write_to_eof { size } else { offset };
        let mut data = buffer;
        if constrained_io {
            // Paging I/O must not extend the file.
            if offset >= size {
                self.fill(file_info, &context.resized(size));
                return Ok(0);
            }
            let room = (size - offset).min(data.len() as u64) as usize;
            data = &data[..room];
        }

        self.block_on(file.write_at(offset, data))
            .map_err(map_err)?;
        let meta = context.resized(size.max(offset + data.len() as u64));
        self.fill(file_info, &meta);
        Ok(data.len() as u32)
    }

    fn read_directory(
        &self,
        context: &Handle,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        // No marker means a new enumeration: (re)fill the buffer. Later
        // calls continue from the marker out of the same snapshot.
        if marker.is_none() {
            let path = context.path();
            let entries: Arc<Vec<DirEntry>> =
                self.block_on(self.vfs.list(&path)).map_err(map_err)?;
            let lock = context
                .dir_buffer
                .0
                .acquire(true, Some(entries.len() as u32 + 2))?;
            if !path.is_root() {
                let this = context.meta();
                for name in [".", ".."] {
                    if let Some(mut info) = self.dir_info(name, &this) {
                        lock.write(&mut info)?;
                    }
                }
            }
            for entry in entries.iter() {
                if let Some(mut info) = self.dir_info(&entry.name, &entry.metadata) {
                    lock.write(&mut info)?;
                }
            }
        }
        Ok(context.dir_buffer.0.read(marker, buffer))
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        out_volume_info.total_size = VOLUME_SIZE;
        out_volume_info.free_size = VOLUME_SIZE;
        out_volume_info.set_volume_label(&self.label);
        Ok(())
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// WinFsp's install directory, from the registry.
fn winfsp_install_dir() -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};

    // The installer is 32-bit, so its key is under WOW6432Node on x64;
    // the native ARM64 installer writes directly under SOFTWARE.
    for key in ["SOFTWARE\\WOW6432Node\\WinFsp", "SOFTWARE\\WinFsp"] {
        let mut buffer = [0u16; 1024];
        let mut bytes = std::mem::size_of_val(&buffer) as u32;
        let result = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                wide(key).as_ptr(),
                wide("InstallDir").as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if result == 0 {
            let len = buffer.iter().position(|&c| c == 0).unwrap_or(0);
            return Some(String::from_utf16_lossy(&buffer[..len]));
        }
    }
    None
}

/// Loads the WinFsp DLL from where WinFsp is installed.
///
/// The binary is linked to delay-load the DLL, and the DLL is not on the
/// search path, so it must be loaded by full path before the first WinFsp
/// call. Once loaded, the delay-load stubs resolve against it by name.
fn load_winfsp() -> Result<(), MountError> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let dll = if cfg!(target_arch = "x86_64") {
        "winfsp-x64.dll"
    } else if cfg!(target_arch = "aarch64") {
        "winfsp-a64.dll"
    } else {
        "winfsp-x86.dll"
    };
    let dir = winfsp_install_dir()
        .ok_or_else(|| MountError::DriverMissing("no install directory in the registry".into()))?;
    let path = std::path::Path::new(&dir).join("bin").join(dll);
    let handle = unsafe { LoadLibraryW(wide(&path.to_string_lossy()).as_ptr()) };
    if handle.is_null() {
        return Err(MountError::DriverMissing(format!(
            "could not load {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// The last unused drive letter, like `net use *` picks.
fn free_drive_letter() -> Option<String> {
    // Bitmask of drive letters in use; bit 0 is `A:`.
    let used = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (b'D'..=b'Z')
        .rev()
        .find(|letter| used & (1 << (letter - b'A')) == 0)
        .map(|letter| format!("{}:", letter as char))
}

fn normalize_mount_point(requested: &str) -> Result<String, MountError> {
    let bad = || MountError::BadMountPoint(requested.to_owned());
    let trimmed = requested.trim_end_matches(['\\', '/']);
    let mut chars = trimmed.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(letter), None | Some(':'), None) if letter.is_ascii_alphabetic() => {
            if chars.next().is_some() {
                return Err(bad());
            }
            Ok(format!("{}:", letter.to_ascii_uppercase()))
        }
        _ => Err(bad()),
    }
}

pub(crate) fn mount(
    vfs: Arc<Vfs>,
    runtime: tokio::runtime::Handle,
    options: MountOptions,
) -> Result<(String, Host), MountError> {
    load_winfsp()?;
    // Finds the DLL just loaded, and checks it is usable.
    winfsp::winfsp_init().map_err(|e| MountError::DriverMissing(e.to_string()))?;

    let mount_point = match &options.mount_point {
        Some(requested) => normalize_mount_point(requested)?,
        None => free_drive_letter().ok_or(MountError::NoFreeDriveLetter)?,
    };
    fn failed<E: std::fmt::Display>(mount_point: &str) -> impl Fn(E) -> MountError + '_ {
        move |e| MountError::Mount {
            mount_point: mount_point.to_owned(),
            reason: e.to_string(),
        }
    }

    let now = to_filetime(SystemTime::now());
    let mut params = VolumeParams::new();
    params
        .filesystem_name("SFTP-Folders")
        .sector_size(ALLOCATION_UNIT as u16)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .volume_creation_time(now)
        .volume_serial_number((now / 10_000_000) as u32)
        // The VFS caches too; this only spares round trips into user mode.
        .file_info_timeout(1000)
        .irp_timeout(IRP_TIMEOUT_MS)
        // Remote servers are case-sensitive.
        .case_sensitive_search(true)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(false)
        .post_cleanup_when_modified_only(true);

    let context = DriveFs {
        vfs,
        runtime,
        label: options.volume_label,
        mounted_at: now,
    };
    let mut host = Host::new(params, context).map_err(failed(&mount_point))?;
    host.mount(&mount_point).map_err(failed(&mount_point))?;
    host.start_with_threads(THREADS)
        .map_err(failed(&mount_point))?;
    Ok((mount_point, host))
}

pub(crate) fn notify_folder_changed(folder: &str) {
    use windows_sys::Win32::UI::Shell::{SHCNE_UPDATEDIR, SHCNF_PATHW, SHChangeNotify};

    let mut path = folder.trim_end_matches('\\').to_owned();
    path.push('\\');
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the
    // call; with SHCNF_PATHW the shell copies the path before returning.
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEDIR as i32,
            SHCNF_PATHW,
            wide.as_ptr().cast(),
            std::ptr::null(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_round_trip() {
        // 2020-09-13T12:26:40Z
        let time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let ticks = to_filetime(time);
        assert_eq!(ticks, 132_444_736_000_000_000);
        assert_eq!(from_filetime(ticks), Some(time));
        assert_eq!(from_filetime(0), None);
        assert_eq!(from_filetime(u64::MAX), None);
        assert_eq!(
            from_filetime(1),
            None,
            "before 1970 is not representable remotely"
        );
    }

    #[test]
    fn mount_points() {
        assert_eq!(normalize_mount_point("s:").unwrap(), "S:");
        assert_eq!(normalize_mount_point("S").unwrap(), "S:");
        assert_eq!(normalize_mount_point("S:\\").unwrap(), "S:");
        for bad in ["", "SS:", "1:", "S:\\dir", "\\\\server\\share"] {
            assert!(normalize_mount_point(bad).is_err(), "{bad}");
        }
    }
}
