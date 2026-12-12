use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ConfigError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Sftp,
    Ftp,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Protocol::Sftp => "sftp",
            Protocol::Ftp => "ftp",
        })
    }
}

/// How an SFTP connection authenticates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "kebab-case")]
pub enum SftpAuth {
    #[default]
    Password,
    /// Private key file; its passphrase, if any, is a secret.
    PublicKey {
        key_path: PathBuf,
    },
    /// ssh-agent (or Pageant / the OpenSSH agent on Windows).
    Agent,
    KeyboardInteractive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SftpSettings {
    pub auth: SftpAuth,
    /// Seconds between keepalive packets; 0 disables them.
    pub keepalive_secs: u32,
}

impl Default for SftpSettings {
    fn default() -> Self {
        Self {
            auth: SftpAuth::default(),
            keepalive_secs: 30,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FtpSecurity {
    /// Plain, unencrypted FTP.
    #[default]
    None,
    /// FTPS upgraded with AUTH TLS on the normal port.
    Explicit,
    /// FTPS with TLS from the first byte (port 990 by default).
    Implicit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FtpSettings {
    pub security: FtpSecurity,
    /// Passive mode (the client opens data connections). Active mode rarely
    /// works through NAT, so passive is the default.
    pub passive: bool,
    /// Accept TLS certificates that fail verification (self-signed servers).
    pub accept_invalid_certs: bool,
}

impl Default for FtpSettings {
    fn default() -> Self {
        Self {
            security: FtpSecurity::default(),
            passive: true,
            accept_invalid_certs: false,
        }
    }
}

/// One remote server; shown as one root folder of the drive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// Stable identifier. Secrets are keyed on it so they survive renames.
    pub id: String,
    /// Folder name shown in the drive root.
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    /// `None` means the protocol's default port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Empty means anonymous for FTP.
    #[serde(default)]
    pub username: String,
    /// Remote directory the folder opens in; `None` means the server default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_path: Option<String>,
    /// Keep the password or passphrase in the OS keychain once entered.
    #[serde(default = "default_true")]
    pub save_secret: bool,
    #[serde(default)]
    pub sftp: SftpSettings,
    #[serde(default)]
    pub ftp: FtpSettings,
}

fn default_true() -> bool {
    true
}

impl Profile {
    /// A profile with default settings and a fresh id.
    pub fn new(name: impl Into<String>, protocol: Protocol, host: impl Into<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            protocol,
            host: host.into(),
            port: None,
            username: String::new(),
            initial_path: None,
            save_secret: true,
            sftp: SftpSettings::default(),
            ftp: FtpSettings::default(),
        }
    }

    /// The port to connect to, applying the protocol default.
    pub fn effective_port(&self) -> u16 {
        self.port
            .unwrap_or(match (self.protocol, self.ftp.security) {
                (Protocol::Sftp, _) => 22,
                (Protocol::Ftp, FtpSecurity::Implicit) => 990,
                (Protocol::Ftp, _) => 21,
            })
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_folder_name(&self.name)?;
        let invalid = |msg: &str| Err(ConfigError::InvalidProfile(msg.to_owned()));

        if self.id.trim().is_empty() {
            return invalid("the id is empty");
        }
        if self.host.is_empty() {
            return invalid("the host is empty");
        }
        if self.host.chars().any(|c| c.is_whitespace() || c == '/') {
            return invalid("the host must be a bare hostname or IP address");
        }
        if self.port == Some(0) {
            return invalid("the port must be between 1 and 65535");
        }
        if self.protocol == Protocol::Sftp && self.username.is_empty() {
            return invalid("SFTP connections need a username");
        }
        if let Some(path) = &self.initial_path
            && !path.starts_with('/')
        {
            return invalid("the initial path must be absolute (start with '/')");
        }
        if self.protocol == Protocol::Sftp
            && let SftpAuth::PublicKey { key_path } = &self.sftp.auth
            && key_path.as_os_str().is_empty()
        {
            return invalid("public-key authentication needs a key file");
        }
        Ok(())
    }
}

/// Checks that `name` can be a folder name on every supported platform.
///
/// Windows has the strictest rules, so they apply everywhere: a profile
/// created on Linux must still show up when the config is used on Windows.
pub fn validate_folder_name(name: &str) -> Result<(), ConfigError> {
    let err = |reason| {
        Err(ConfigError::InvalidName {
            name: name.to_owned(),
            reason,
        })
    };

    if name.is_empty() {
        return err("it is empty");
    }
    if name.encode_utf16().count() > 255 {
        return err("it is longer than 255 characters");
    }
    if name == "." || name == ".." {
        return err("it is a reserved name");
    }
    if name
        .chars()
        .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
    {
        return err(r#"it contains one of < > : " / \ | ? * or a control character"#);
    }
    if name.ends_with(' ') || name.ends_with('.') || name.starts_with(' ') {
        return err("it starts with a space or ends with a space or dot");
    }

    // CON, NUL, COM1 ... are reserved on Windows, with or without an extension.
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0');
    if reserved {
        return err("it is a reserved device name on Windows");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_names() {
        for name in [
            "work",
            "My Server",
            "prod.example.com",
            "données",
            "a.b.c",
            "COM10",
        ] {
            assert!(validate_folder_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn rejects_bad_names() {
        for name in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "a:b",
            "what?",
            "trailing.",
            "trailing ",
            " leading",
            "CON",
            "nul",
            "com1",
            "LPT9.txt",
            "tab\there",
        ] {
            assert!(validate_folder_name(name).is_err(), "{name:?}");
        }
        assert!(validate_folder_name(&"x".repeat(256)).is_err());
    }

    #[test]
    fn default_ports() {
        let mut p = Profile::new("a", Protocol::Sftp, "h");
        assert_eq!(p.effective_port(), 22);
        p.protocol = Protocol::Ftp;
        assert_eq!(p.effective_port(), 21);
        p.ftp.security = FtpSecurity::Implicit;
        assert_eq!(p.effective_port(), 990);
        p.port = Some(2121);
        assert_eq!(p.effective_port(), 2121);
    }

    #[test]
    fn validation_rules() {
        let mut p = Profile::new("a", Protocol::Sftp, "example.com");
        assert!(p.validate().is_err(), "sftp needs a username");
        p.username = "me".into();
        assert!(p.validate().is_ok());

        p.initial_path = Some("relative".into());
        assert!(p.validate().is_err());
        p.initial_path = Some("/srv".into());
        assert!(p.validate().is_ok());

        p.host = "sftp://example.com".into();
        assert!(p.validate().is_err());
        p.host = "example.com".into();

        p.sftp.auth = SftpAuth::PublicKey {
            key_path: PathBuf::new(),
        };
        assert!(p.validate().is_err());

        let anon = Profile::new("pub", Protocol::Ftp, "ftp.example.com");
        assert!(anon.validate().is_ok(), "ftp may be anonymous");
    }
}
