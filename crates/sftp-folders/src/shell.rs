//! File-manager integration: the "Connection settings..." entry in the
//! context menu of the drive's root folders.
//!
//! On Windows this is a per-user registry verb for directories, limited by
//! an `AppliesTo` filter to folders directly inside the mounted drive. On
//! Linux it is a Nautilus script and a Dolphin service menu. Either way it
//! exists only while the drive is mounted.

use std::path::Path;

#[cfg(windows)]
const VERB_KEY: &str = r"Software\Classes\Directory\shell\SftpFolders.Settings";

/// The executable the file manager should start: the windowless one when
/// it is installed next to this one.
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

/// Adds the menu entry for folders in the root of `mount_point` (`S:`).
#[cfg(windows)]
pub fn register(mount_point: &str, config: &Path) -> std::io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (verb, _) = hkcu.create_subkey(VERB_KEY)?;
    verb.set_value("", &"Connection settings...")?;
    // Only for items whose parent folder is the drive's root.
    verb.set_value(
        "AppliesTo",
        &format!(r#"System.ItemFolderPathDisplay:="{mount_point}\""#),
    )?;
    let (command, _) = verb.create_subkey("command")?;
    command.set_value(
        "",
        &format!(
            r#""{}" --config "{}" edit --path "%1""#,
            gui_exe()?.display(),
            config.display()
        ),
    )
}

#[cfg(windows)]
pub fn unregister() -> std::io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    match RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(VERB_KEY) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ---- Linux: GNOME Files (Nautilus) and KDE Dolphin ----
//
// Neither can limit an entry to one folder declaratively, so the entry is
// offered for every folder while the drive is mounted, and does nothing
// unless the folder is directly inside the drive.

#[cfg(target_os = "linux")]
fn data_home() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))
}

#[cfg(target_os = "linux")]
fn menu_files() -> Option<[std::path::PathBuf; 2]> {
    let data = data_home()?;
    Some([
        data.join("nautilus/scripts/SFTP Folders - Connection settings"),
        data.join("kio/servicemenus/sftp-folders-settings.desktop"),
    ])
}

/// Quotes a string for a POSIX shell.
#[cfg(target_os = "linux")]
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A script that opens the settings of `$1` if it is a root folder of the
/// drive, and is silent otherwise.
#[cfg(target_os = "linux")]
fn settings_script(mount_point: &str, config: &Path) -> std::io::Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!(
        "#!/bin/sh\n\
         # Written by sftp-folders while its drive is mounted; removed at unmount.\n\
         target=\"${{1:-$PWD}}\"\n\
         [ \"$(dirname -- \"$target\")\" = {mount} ] || exit 0\n\
         exec {exe} --config {config} edit --path \"$target\"\n",
        mount = sh_quote(mount_point.trim_end_matches('/')),
        exe = sh_quote(&exe.display().to_string()),
        config = sh_quote(&config.display().to_string()),
    ))
}

#[cfg(target_os = "linux")]
pub fn register(mount_point: &str, config: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let Some([nautilus, dolphin]) = menu_files() else {
        return Ok(());
    };
    let script = settings_script(mount_point, config)?;
    let write = |path: &Path, contents: &str| -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, contents)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    };

    // Nautilus runs the script with the selected paths as arguments.
    write(&nautilus, &script)?;
    // Dolphin wants a service menu; it calls the same script.
    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Service\n\
         MimeType=inode/directory;\n\
         Actions=settings\n\
         \n\
         [Desktop Action settings]\n\
         Name=SFTP Folders: Connection settings...\n\
         Icon=network-server\n\
         Exec={} %f\n",
        // Desktop-entry quoting: double quotes, with the specials escaped.
        format_args!(
            "\"{}\"",
            nautilus
                .display()
                .to_string()
                .replace('\\', r"\\")
                .replace('"', "\\\"")
                .replace('$', r"\$")
                .replace('`', r"\`")
        ),
    );
    write(&dolphin, &desktop)
}

#[cfg(target_os = "linux")]
pub fn unregister() -> std::io::Result<()> {
    for path in menu_files().into_iter().flatten() {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

// ---- Elsewhere (macOS): not implemented; use `sftp-folders edit NAME`. ----

#[cfg(not(any(windows, target_os = "linux")))]
pub fn register(_mount_point: &str, _config: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn unregister() -> std::io::Result<()> {
    Ok(())
}
