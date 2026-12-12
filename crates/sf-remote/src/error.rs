/// Why a remote operation failed, in terms the drive can map to OS errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteError {
    #[error("no such file or directory")]
    NotFound,
    #[error("permission denied")]
    PermissionDenied,
    #[error("the file or directory already exists")]
    AlreadyExists,
    #[error("not a directory")]
    NotADirectory,
    #[error("is a directory")]
    IsADirectory,
    #[error("the directory is not empty")]
    DirectoryNotEmpty,
    /// A rename between two different servers; callers copy and delete instead.
    #[error("cannot move between different servers")]
    CrossServer,
    #[error("the server does not support this operation")]
    Unsupported,
    #[error("the server did not answer in time")]
    Timeout,
    /// The connection is gone; reconnecting may help.
    #[error("connection lost: {0}")]
    Disconnected(String),
    #[error("could not connect: {0}")]
    Connect(String),
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    /// The user dismissed a password or host-key prompt.
    #[error("cancelled")]
    Cancelled,
    /// The server presented a different key than the one on record. Never
    /// overridden automatically: this is what a man-in-the-middle looks like.
    #[error(
        "the host key of {host} differs from the one recorded in {file} (line {line}); \
         refusing to connect"
    )]
    HostKeyChanged {
        host: String,
        file: String,
        line: usize,
    },
    #[error("the host key was not accepted")]
    HostKeyRejected,
    #[error("{0}")]
    Other(String),
}

impl RemoteError {
    /// True when the session is unusable and a fresh connection is needed.
    pub fn is_disconnect(&self) -> bool {
        matches!(self, RemoteError::Disconnected(_))
    }
}
