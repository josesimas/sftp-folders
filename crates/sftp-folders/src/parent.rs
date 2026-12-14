//! `sftp-folders parent`: "Go to parent" in a folder of the drive.
//!
//! Inside a connection it goes up one folder. In a connection's own folder,
//! where going up would leave the server, it moves the connection's
//! starting directory up one level on the server instead, so that what is
//! above the directory the connection opened in can be browsed.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sf_config::ConfigStore;

use crate::{explorer, run_state, ssh};

/// The parent of an absolute server directory; `None` for `/`.
pub fn server_parent(dir: &str) -> Option<String> {
    let dir = dir.trim_end_matches('/');
    let (head, _) = dir.rsplit_once('/')?;
    Some(if head.is_empty() { "/" } else { head }.to_owned())
}

pub fn go_to_parent(store: &ConfigStore, config_path: &Path, folder: &Path) -> Result<()> {
    let mount_point = run_state::mounted_at(config_path).context("the drive is not mounted")?;
    let (name, below) = ssh::locate(folder, &mount_point).with_context(|| {
        format!(
            "{} is not inside a connection of the drive at {mount_point}",
            folder.display()
        )
    })?;
    if !below.is_empty() {
        let parent = folder.parent().context("the folder has no parent")?;
        explorer::navigate(folder, parent);
        return Ok(());
    }

    let profile = store
        .get(&name)
        .with_context(|| format!("no connection named {name:?}"))?;
    let current = match &profile.initial_path {
        Some(dir) => dir.clone(),
        None => run_state::start_dir(config_path, &profile.id).with_context(|| {
            format!("open {name:?} first, so that its directory on the server is known")
        })?,
    };
    let Some(parent) = server_parent(&current) else {
        bail!("{name:?} already shows the top of the server (/)");
    };

    // Reload: the store was read before the menu was clicked.
    let mut store = ConfigStore::load(store.path())?;
    let mut edited = store
        .get_by_id(&profile.id)
        .context("the connection was removed")?
        .clone();
    edited.initial_path = Some(parent);
    store.update(edited)?;
    store.save()?;

    // The drive looks for configuration changes once a second; refresh the
    // window after it has seen this one.
    std::thread::sleep(Duration::from_millis(1200));
    sf_mount::notify_folder_changed(&folder.display().to_string());
    explorer::refresh(folder);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_parents() {
        assert_eq!(server_parent("/home/me").as_deref(), Some("/home"));
        assert_eq!(server_parent("/home/me/").as_deref(), Some("/home"));
        assert_eq!(server_parent("/home").as_deref(), Some("/"));
        assert_eq!(server_parent("/"), None);
    }
}
