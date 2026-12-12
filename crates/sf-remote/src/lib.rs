//! Remote filesystems behind one trait.
//!
//! [`RemoteFs`] is what the virtual drive talks to; each protocol provides an
//! implementation. Anything a backend needs from the user while connecting
//! (passwords, host-key confirmation) goes through [`Prompter`], so backends
//! never depend on a UI.

mod error;
mod fs;
pub mod ftp;
pub mod memory;
mod prompt;
mod secret;
pub mod sftp;

pub use error::RemoteError;
pub use fs::{
    DirEntry, FileKind, Metadata, OpenOptions, RemoteFile, RemoteFs, SetAttrs, Space, join_path,
};
pub use prompt::{
    HostKeyDecision, HostKeyPrompt, InteractivePrompt, InteractiveQuestion, NoPrompt, Prompter,
    SecretAnswer, SecretPrompt,
};

use std::path::PathBuf;
use std::sync::Arc;

use sf_config::{Profile, Protocol, SecretStore};

pub type Result<T> = std::result::Result<T, RemoteError>;

/// Everything a backend needs, besides the profile, to open a connection.
#[derive(Clone)]
pub struct ConnectContext {
    pub secrets: Arc<dyn SecretStore>,
    pub prompter: Arc<dyn Prompter>,
    /// Our own known-hosts file. `~/.ssh/known_hosts` is consulted too, but
    /// only this file is ever written.
    pub known_hosts: PathBuf,
}

/// Connects to the server a profile describes.
pub async fn connect(profile: &Profile, ctx: &ConnectContext) -> Result<Arc<dyn RemoteFs>> {
    match profile.protocol {
        Protocol::Sftp => Ok(Arc::new(sftp::SftpFs::connect(profile, ctx).await?)),
        Protocol::Ftp => Ok(Arc::new(ftp::FtpFs::connect(profile, ctx).await?)),
    }
}
