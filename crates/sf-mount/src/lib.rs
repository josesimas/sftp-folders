//! Mounts the virtual filesystem as a drive.
//!
//! One adapter per platform translates OS filesystem callbacks into
//! [`sf_core::Vfs`] calls: WinFsp on Windows; FUSE on Linux and macOS (not
//! yet implemented).
//!
//! On Windows the final binary must call `winfsp::build::winfsp_link_delayload()`
//! from its build script, so the WinFsp DLL is located at run time.

use std::sync::Arc;

use sf_core::Vfs;

#[cfg(unix)]
mod fuse;
#[cfg(windows)]
mod windows;

#[derive(Debug, Clone)]
pub struct MountOptions {
    /// Where to mount: a drive letter such as `S:` on Windows, a directory
    /// elsewhere. `None` picks the last free drive letter, or
    /// `~/SFTP Folders`.
    pub mount_point: Option<String>,
    /// Name shown for the drive.
    pub volume_label: String,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            mount_point: None,
            volume_label: "SFTP Folders".to_owned(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MountError {
    #[cfg_attr(
        windows,
        error(
            "WinFsp is not installed or could not be loaded: {0}. \
             Install it with `winget install WinFsp.WinFsp`"
        )
    )]
    #[cfg_attr(
        not(windows),
        error("FUSE is not available: {0}. Install fuse3 (Linux) or macFUSE (macOS)")
    )]
    DriverMissing(String),
    #[error("no free drive letter is available")]
    NoFreeDriveLetter,
    #[error("{0:?} is not a usable mount point")]
    BadMountPoint(String),
    #[error("could not mount at {mount_point}: {reason}")]
    Mount { mount_point: String, reason: String },
    #[error("mounting is not supported on this platform yet")]
    Unsupported,
}

/// A mounted drive. Dropping it unmounts.
pub struct Mount {
    mount_point: String,
    #[cfg(windows)]
    _host: windows::Host,
    #[cfg(unix)]
    _host: fuse::Host,
}

impl Mount {
    /// Where the drive appeared, e.g. `S:`.
    pub fn mount_point(&self) -> &str {
        &self.mount_point
    }
}

/// Mounts `vfs`. Filesystem callbacks run on the driver's own threads and
/// block on `runtime` for the async work, so `runtime` must be a
/// multi-threaded runtime that outlives the mount.
pub fn mount(
    vfs: Arc<Vfs>,
    runtime: tokio::runtime::Handle,
    options: MountOptions,
) -> Result<Mount, MountError> {
    #[cfg(windows)]
    {
        let (mount_point, host) = windows::mount(vfs, runtime, options)?;
        Ok(Mount {
            mount_point,
            _host: host,
        })
    }
    #[cfg(unix)]
    {
        let (mount_point, host) = fuse::mount(vfs, runtime, options)?;
        Ok(Mount {
            mount_point,
            _host: host,
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (vfs, runtime, options);
        Err(MountError::Unsupported)
    }
}

/// Tells the file manager that the contents of a folder of the drive
/// changed without it having made the change, so open windows refresh.
/// `folder` is a path such as `S:` or `S:\`.
pub fn notify_folder_changed(folder: &str) {
    #[cfg(windows)]
    windows::notify_folder_changed(folder);
    #[cfg(not(windows))]
    let _ = folder;
}
