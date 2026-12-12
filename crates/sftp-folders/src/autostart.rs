//! Mounting the drive when the user logs in.

use std::path::Path;

use anyhow::Result;

/// The executable to start without a console window, where there is one.
#[cfg(windows)]
fn gui_exe() -> std::io::Result<std::path::PathBuf> {
    let current = std::env::current_exe()?;
    let windowless = current.with_file_name("sftp-foldersw.exe");
    Ok(if windowless.is_file() {
        windowless
    } else {
        current
    })
}

#[cfg(windows)]
mod imp {
    use super::*;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "SFTP Folders";

    pub fn enable(config: &Path) -> Result<()> {
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY)?;
        key.set_value(
            VALUE,
            &format!(
                r#""{}" --config "{}" mount --tray"#,
                gui_exe()?.display(),
                config.display()
            ),
        )?;
        Ok(())
    }

    pub fn disable() -> Result<()> {
        let key =
            RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)?;
        match key.delete_value(VALUE) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn command() -> Option<String> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_READ)
            .ok()?
            .get_value(VALUE)
            .ok()
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use anyhow::Context;

    /// The XDG autostart entry, honoured by the common desktops.
    fn entry() -> Result<std::path::PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".config")))
            .context("neither XDG_CONFIG_HOME nor HOME is set")?;
        Ok(config.join("autostart/sftp-folders.desktop"))
    }

    /// Quotes an argument for a desktop entry's Exec line.
    fn quote(text: &str) -> String {
        let mut quoted = String::from("\"");
        for c in text.chars() {
            if matches!(c, '"' | '`' | '$' | '\\') {
                quoted.push('\\');
            }
            quoted.push(c);
        }
        quoted + "\""
    }

    pub fn enable(config: &Path) -> Result<()> {
        let path = entry()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let exe = std::env::current_exe()?;
        std::fs::write(
            &path,
            format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=SFTP Folders\n\
                 Comment=Mount FTP and SFTP servers as a drive\n\
                 Exec={} --config {} mount\n\
                 Icon=network-server\n\
                 Terminal=false\n\
                 X-GNOME-Autostart-enabled=true\n",
                quote(&exe.display().to_string()),
                quote(&config.display().to_string()),
            ),
        )
        .with_context(|| format!("writing {}", path.display()))
    }

    pub fn disable() -> Result<()> {
        match std::fs::remove_file(entry()?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    pub fn command() -> Option<String> {
        let text = std::fs::read_to_string(entry().ok()?).ok()?;
        text.lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .map(str::to_owned)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::*;

    pub fn enable(_config: &Path) -> Result<()> {
        anyhow::bail!("starting at login is not implemented on this platform yet")
    }

    pub fn disable() -> Result<()> {
        Ok(())
    }

    pub fn command() -> Option<String> {
        None
    }
}

pub use imp::{command, disable, enable};
