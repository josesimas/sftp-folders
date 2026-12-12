//! The virtual filesystem behind the drive, independent of any OS.
//!
//! The drive's root lists the configured connections as folders; everything
//! below a folder lives on that folder's server. [`Vfs`] routes paths,
//! connects on demand, caches metadata briefly, and reconnects after a drop.
//! Platform adapters (WinFsp, FUSE) translate OS callbacks into calls here.

mod cache;
mod file;
mod path;
mod vfs;

pub use file::VfsFile;
pub use path::VPath;
pub use vfs::{Connector, RemoteConnector, Setup, Vfs, VfsOptions};

pub use sf_remote::{
    DirEntry, FileKind, Metadata, OpenOptions, RemoteError, Result, SetAttrs, Space,
};
