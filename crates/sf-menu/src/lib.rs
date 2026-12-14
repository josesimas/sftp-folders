//! The "SFTP Folders" submenu of the file manager, on the folders of the
//! drive and in the background menu of open folders.
//!
//! On Windows this crate is also the DLL Explorer loads for the menu (see
//! `com`): registry verbs alone cannot be limited to the drive in the
//! background menu, whose `AppliesTo` filters never match, and Explorer
//! only uses menu handlers that run inside it. The program registers the
//! DLL while the drive is mounted.
//!
//! The DLL lives in Explorer's process, so it stays small: it reads the two
//! things it needs from the files the program keeps (the mount point and
//! each connection's protocol) and starts the program for the actual work.

use std::path::Path;

#[cfg(windows)]
mod com;

#[cfg(windows)]
pub use com::{BACKGROUND_CLSID, ITEM_CLSID};

/// Where the menu was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// On a folder's icon.
    Item,
    /// On the empty space of an open folder.
    Background,
}

/// One entry of the submenu: its title and the arguments to run the
/// program with (after `--config FILE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub title: &'static str,
    pub args: Vec<String>,
}

/// The connection a folder of the mounted drive belongs to, and the folder's
/// path below the connection's root: `S:\Work\a\b` gives `("Work", ["a", "b"])`.
pub fn locate(path: &Path, mount_point: &str) -> Option<(String, Vec<String>)> {
    let sep = std::path::MAIN_SEPARATOR;
    let path = path.to_str()?;
    #[cfg(windows)]
    let path = path.replace('/', "\\");
    let mount = mount_point.trim_end_matches(sep);
    let head = path.get(..mount.len())?;
    let same = if cfg!(windows) {
        head.eq_ignore_ascii_case(mount)
    } else {
        head == mount
    };
    let rest = path[mount.len()..].strip_prefix(sep)?;
    if !same {
        return None;
    }
    let mut parts = rest
        .split(sep)
        .filter(|part| !part.is_empty())
        .map(str::to_owned);
    let name = parts.next()?;
    Some((name, parts.collect()))
}

/// The submenu for `folder`; empty when the menu should not be shown.
/// `is_sftp` tells, from a connection's folder name, whether it is an SFTP
/// connection, or `None` when there is no such connection.
pub fn entries(
    place: Place,
    folder: &Path,
    mount_point: &str,
    is_sftp: impl Fn(&str) -> Option<bool>,
) -> Vec<Entry> {
    let Some((name, below)) = locate(folder, mount_point) else {
        return Vec::new();
    };
    let Some(sftp) = is_sftp(&name) else {
        // A folder being set up as a new connection.
        return Vec::new();
    };
    let path = folder.display().to_string();
    let entry = |title, args: &[&str]| Entry {
        title,
        args: args
            .iter()
            .map(|arg| arg.to_string())
            .chain(["--path".to_owned(), path.clone()])
            .collect(),
    };
    let mut entries = Vec::new();
    if sftp {
        entries.push(entry("SSH here", &["ssh", "--window"]));
    }
    if place == Place::Background {
        entries.push(entry("Go to parent", &["parent"]));
    }
    if below.is_empty() {
        entries.push(entry("Connection settings...", &["edit"]));
    }
    entries
}

/// Which connections are SFTP, read from the configuration file: just the
/// two fields the menu needs.
pub fn sftp_connections(config_text: &str) -> Vec<(String, bool)> {
    #[derive(serde::Deserialize)]
    struct Config {
        #[serde(default)]
        profile: Vec<Profile>,
    }
    #[derive(serde::Deserialize)]
    struct Profile {
        name: String,
        protocol: String,
    }
    toml::from_str::<Config>(config_text)
        .map(|config| {
            config
                .profile
                .into_iter()
                .map(|p| (p.name, p.protocol == "sftp"))
                .collect()
        })
        .unwrap_or_default()
}

/// The mount point recorded in the program's `mount.state` file.
pub fn mount_point_of(state_text: &str) -> Option<String> {
    let mount = state_text.lines().nth(1)?.trim();
    (!mount.is_empty()).then(|| mount.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(place: Place, folder: &str, sftp: bool) -> Vec<&'static str> {
        entries(place, Path::new(folder), MOUNT, |name| {
            (name == "Work").then_some(sftp)
        })
        .into_iter()
        .map(|entry| entry.title)
        .collect()
    }

    #[cfg(windows)]
    const MOUNT: &str = "S:";
    #[cfg(windows)]
    const ROOT: &str = r"S:\Work";
    #[cfg(windows)]
    const SUB: &str = r"S:\Work\www";
    #[cfg(windows)]
    const OUTSIDE: &str = r"C:\Users";
    #[cfg(windows)]
    const DRIVE: &str = r"S:\";

    #[cfg(not(windows))]
    const MOUNT: &str = "/m";
    #[cfg(not(windows))]
    const ROOT: &str = "/m/Work";
    #[cfg(not(windows))]
    const SUB: &str = "/m/Work/www";
    #[cfg(not(windows))]
    const OUTSIDE: &str = "/home";
    #[cfg(not(windows))]
    const DRIVE: &str = "/m";

    #[test]
    fn menu_for_each_place() {
        use Place::*;
        assert_eq!(
            titles(Item, ROOT, true),
            ["SSH here", "Connection settings..."]
        );
        assert_eq!(titles(Item, SUB, true), ["SSH here"]);
        assert_eq!(
            titles(Background, ROOT, true),
            ["SSH here", "Go to parent", "Connection settings..."]
        );
        assert_eq!(titles(Background, SUB, true), ["SSH here", "Go to parent"]);
        assert_eq!(titles(Background, SUB, false), ["Go to parent"]);
        assert!(titles(Item, SUB, false).is_empty());
        assert!(titles(Background, OUTSIDE, true).is_empty());
        assert!(titles(Background, DRIVE, true).is_empty());
        // A folder that is not a connection (yet).
        assert!(titles(Item, &ROOT.replace("Work", "New folder"), true).is_empty());
    }

    #[test]
    fn entries_carry_the_folder() {
        let found = entries(Place::Background, Path::new(SUB), MOUNT, |_| Some(true));
        assert_eq!(found[0].args, ["ssh", "--window", "--path", SUB]);
        assert_eq!(found[1].args, ["parent", "--path", SUB]);
    }

    #[cfg(windows)]
    #[test]
    fn locates_folders_in_the_drive() {
        assert_eq!(
            locate(Path::new(r"S:\Work"), "S:"),
            Some(("Work".into(), vec![]))
        );
        assert_eq!(
            locate(Path::new(r"s:\Work\a b\c\"), "S:"),
            Some(("Work".into(), vec!["a b".into(), "c".into()]))
        );
        assert_eq!(locate(Path::new(r"S:\"), "S:"), None);
        assert_eq!(locate(Path::new(r"T:\Work"), "S:"), None);
        assert_eq!(locate(Path::new(r"C:\Users"), "S:"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn locates_folders_in_the_drive() {
        let mount = "/home/me/SFTP Folders";
        assert_eq!(
            locate(Path::new("/home/me/SFTP Folders/Work/a"), mount),
            Some(("Work".into(), vec!["a".into()]))
        );
        assert_eq!(locate(Path::new("/home/me/SFTP Folders"), mount), None);
        assert_eq!(
            locate(Path::new("/home/me/SFTP FoldersX/Work"), mount),
            None
        );
    }

    #[test]
    fn reads_the_files() {
        let config = r#"
            [[profile]]
            id = "1"
            name = "Work"
            protocol = "sftp"
            host = "h"
            [profile.sftp.auth]
            method = "password"

            [[profile]]
            id = "2"
            name = "Pub"
            protocol = "ftp"
            host = "f"
        "#;
        assert_eq!(
            sftp_connections(config),
            [("Work".to_owned(), true), ("Pub".to_owned(), false)]
        );
        assert!(sftp_connections("not toml [").is_empty());
        assert_eq!(mount_point_of("1234\nZ:\n").as_deref(), Some("Z:"));
        assert_eq!(mount_point_of("1234\n"), None);
    }
}
