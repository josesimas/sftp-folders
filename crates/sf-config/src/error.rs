use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid connection name {name:?}: {reason}")]
    InvalidName { name: String, reason: &'static str },

    #[error("invalid connection settings: {0}")]
    InvalidProfile(String),

    #[error("a connection named {0:?} already exists")]
    DuplicateName(String),

    #[error("no connection named {0:?}")]
    NotFound(String),

    #[error("could not determine the configuration directory for this user")]
    NoConfigDir,

    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("could not write {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("{path} is not a valid configuration file: {source}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },

    #[error("could not serialize the configuration: {0}")]
    Serialize(#[from] toml::ser::Error),

    #[error("secret storage error: {0}")]
    Secret(String),
}
