//! File-manager integration: the context menu of the drive's folders.
//!
//! On Windows it is one "SFTP Folders" entry, on folder icons and in the
//! background menu of open folders, whose submenu comes from a DLL Explorer
//! loads (the `sf-menu` crate): registry verbs with `AppliesTo` filters
//! cannot be limited to the drive in the background menu. On Linux the
//! entries are Nautilus scripts and a Dolphin service menu. Either way they
//! exist only while the drive is mounted.

use std::path::Path;

/// The menu on folder icons, and in the background menu of open folders.
#[cfg(windows)]
const ITEM_VERB_KEY: &str = r"Software\Classes\Directory\shell\SftpFolders";
#[cfg(windows)]
const BACKGROUND_VERB_KEY: &str = r"Software\Classes\Directory\Background\shell\SftpFolders";

/// Separate entries of version 0.2.0, removed when found.
#[cfg(windows)]
const OLD_VERB_KEYS: [&str; 4] = [
    r"Software\Classes\Directory\shell\SftpFolders.Settings",
    r"Software\Classes\Directory\shell\SftpFolders.Ssh",
    r"Software\Classes\Directory\Background\shell\SftpFolders.Ssh",
    r"Software\Classes\Directory\Background\shell\SftpFolders.Parent",
];

#[cfg(windows)]
fn clsid_key(clsid: &windows::core::GUID) -> String {
    format!(r"Software\Classes\CLSID\{{{clsid:?}}}")
}

/// The executable the menu entries start: the windowless one when it is
/// installed next to this one.
#[cfg(windows)]
pub fn gui_exe() -> std::io::Result<std::path::PathBuf> {
    let current = std::env::current_exe()?;
    let windowless = current.with_file_name("sftp-foldersw.exe");
    Ok(if windowless.is_file() {
        windowless
    } else {
        current
    })
}

/// Adds the menu entries for folders in `mount_point` (`S:`).
#[cfg(windows)]
pub fn register(mount_point: &str, config: &Path) -> std::io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    use sf_menu::{BACKGROUND_CLSID, ITEM_CLSID};

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    remove_keys(&hkcu, &OLD_VERB_KEYS)?;
    let exe = gui_exe()?;
    let dll = std::env::current_exe()?.with_file_name("sf_menu.dll");
    if !dll.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} is missing", dll.display()),
        ));
    }
    for (clsid, name) in [
        (ITEM_CLSID, "SFTP Folders menu"),
        (BACKGROUND_CLSID, "SFTP Folders folder menu"),
    ] {
        let (class, _) = hkcu.create_subkey(clsid_key(&clsid))?;
        class.set_value("", &name)?;
        // Read by the DLL.
        class.set_value("Config", &config.display().to_string())?;
        class.set_value("Exe", &exe.display().to_string())?;
        let (server, _) = class.create_subkey("InprocServer32")?;
        server.set_value("", &dll.display().to_string())?;
        server.set_value("ThreadingModel", &"Apartment")?;
    }
    let add = |key: &str, clsid: &windows::core::GUID| -> std::io::Result<winreg::RegKey> {
        let (verb, _) = hkcu.create_subkey(key)?;
        verb.set_value("MUIVerb", &"SFTP Folders")?;
        verb.set_value("ExplorerCommandHandler", &format!("{{{clsid:?}}}"))?;
        Ok(verb)
    };
    // On icons the filter works, and spares loading the DLL for every
    // folder elsewhere. In the background menu the DLL decides.
    add(ITEM_VERB_KEY, &ITEM_CLSID)?.set_value(
        "AppliesTo",
        &format!(r#"System.ItemPathDisplay:~<"{mount_point}\""#),
    )?;
    add(BACKGROUND_VERB_KEY, &BACKGROUND_CLSID)?;
    Ok(())
}

#[cfg(windows)]
fn remove_keys(hkcu: &winreg::RegKey, keys: &[&str]) -> std::io::Result<()> {
    for key in keys {
        match hkcu.delete_subkey_all(key) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn unregister() -> std::io::Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    use sf_menu::{BACKGROUND_CLSID, ITEM_CLSID};

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    remove_keys(&hkcu, &[ITEM_VERB_KEY, BACKGROUND_VERB_KEY])?;
    remove_keys(&hkcu, &OLD_VERB_KEYS)?;
    remove_keys(
        &hkcu,
        &[&clsid_key(&ITEM_CLSID), &clsid_key(&BACKGROUND_CLSID)],
    )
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
fn menu_files() -> Option<[std::path::PathBuf; 3]> {
    let data = data_home()?;
    Some([
        data.join("nautilus/scripts/SFTP Folders - Connection settings"),
        data.join("nautilus/scripts/SFTP Folders - SSH here"),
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

/// A script that opens an SSH session in `$1` (or the current folder) if it
/// is inside the drive, and is silent otherwise.
#[cfg(target_os = "linux")]
fn ssh_script(mount_point: &str, config: &Path) -> std::io::Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!(
        "#!/bin/sh\n\
         # Written by sftp-folders while its drive is mounted; removed at unmount.\n\
         target=\"${{1:-$PWD}}\"\n\
         case \"$target\" in {mount}/?*) ;; *) exit 0 ;; esac\n\
         exec {exe} --config {config} ssh --window --path \"$target\"\n",
        mount = sh_quote(mount_point.trim_end_matches('/')),
        exe = sh_quote(&exe.display().to_string()),
        config = sh_quote(&config.display().to_string()),
    ))
}

#[cfg(target_os = "linux")]
pub fn register(mount_point: &str, config: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let Some([nautilus, nautilus_ssh, dolphin]) = menu_files() else {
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

    // Nautilus runs the scripts with the selected paths as arguments.
    write(&nautilus, &script)?;
    write(&nautilus_ssh, &ssh_script(mount_point, config)?)?;
    // Desktop-entry quoting: double quotes, with the specials escaped.
    let quoted = |path: &Path| {
        format!(
            "\"{}\"",
            path.display()
                .to_string()
                .replace('\\', r"\\")
                .replace('"', "\\\"")
                .replace('$', r"\$")
                .replace('`', r"\`")
        )
    };
    // Dolphin wants a service menu; it calls the same scripts.
    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Service\n\
         MimeType=inode/directory;\n\
         Actions=settings;ssh\n\
         \n\
         [Desktop Action settings]\n\
         Name=SFTP Folders: Connection settings...\n\
         Icon=network-server\n\
         Exec={} %f\n\
         \n\
         [Desktop Action ssh]\n\
         Name=SFTP Folders: SSH here\n\
         Icon=utilities-terminal\n\
         Exec={} %f\n",
        quoted(&nautilus),
        quoted(&nautilus_ssh),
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
