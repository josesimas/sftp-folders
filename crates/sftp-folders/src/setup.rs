//! Connection dialogs wired to the configuration and the keychain.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use sf_config::{ConfigStore, Profile, Protocol, SecretKind, SecretStore, SftpAuth};
use sf_ui::{Request, Response};

/// Which secret a profile logs in with, if any.
pub fn secret_kind(profile: &Profile) -> Option<SecretKind> {
    match (&profile.protocol, &profile.sftp.auth) {
        (Protocol::Ftp, _) if profile.username.is_empty() => None,
        (Protocol::Ftp, _) | (Protocol::Sftp, SftpAuth::Password) => Some(SecretKind::Password),
        (Protocol::Sftp, SftpAuth::PublicKey { .. }) => Some(SecretKind::Passphrase),
        (Protocol::Sftp, SftpAuth::Agent | SftpAuth::KeyboardInteractive) => None,
    }
}

/// Brings the keychain in line with what a connection dialog returned.
fn apply_secret(
    secrets: &dyn SecretStore,
    profile: &Profile,
    typed: Option<String>,
    forget: bool,
) -> Result<()> {
    let kind = secret_kind(profile);
    // A secret of a kind the connection no longer uses is just clutter.
    for other in [SecretKind::Password, SecretKind::Passphrase] {
        if Some(other) != kind || forget || !profile.save_secret {
            secrets.delete(&profile.id, other)?;
        }
    }
    if let (Some(kind), Some(secret), true) = (kind, typed, profile.save_secret) {
        secrets
            .set(&profile.id, kind, &secret)
            .context("saving the password in the keychain")?;
    }
    Ok(())
}

fn names(store: &ConfigStore, except_id: Option<&str>) -> Vec<String> {
    store
        .profiles()
        .iter()
        .filter(|p| Some(p.id.as_str()) != except_id)
        .map(|p| p.name.clone())
        .collect()
}

/// `sftp-folders new`: the wizard, in this process.
pub fn new_connection(store: &ConfigStore, name: Option<String>) -> Result<()> {
    let request = Request::NewConnection {
        name,
        taken: names(store, None),
    };
    let Response::Connection {
        profile, secret, ..
    } = sf_ui::show(request)
    else {
        return Ok(());
    };
    // Reload: the dialog may have been open for a long time.
    let mut store = ConfigStore::load(store.path())?;
    store.add(profile.clone())?;
    store.save()?;
    apply_secret(
        &sf_config::KeyringSecretStore::new(),
        &profile,
        secret,
        false,
    )
}

/// `sftp-folders edit`: the settings dialog, in this process.
pub fn edit_connection(store: &ConfigStore, name: &str) -> Result<()> {
    let profile = store
        .get(name)
        .with_context(|| format!("no connection named {name:?}"))?
        .clone();
    let secrets = sf_config::KeyringSecretStore::new();
    let has_secret = secret_kind(&profile)
        .and_then(|kind| secrets.get(&profile.id, kind).ok().flatten())
        .is_some();
    let request = Request::EditConnection {
        taken: names(store, Some(&profile.id)),
        profile: profile.clone(),
        has_secret,
    };
    let response = sf_ui::show(request);

    let mut store = ConfigStore::load(store.path())?;
    match response {
        Response::Connection {
            profile: edited,
            secret,
            forget_secret,
        } => {
            store.update(edited.clone())?;
            store.save()?;
            apply_secret(&secrets, &edited, secret, forget_secret)
        }
        Response::DeleteConnection => {
            // By id: the folder may have been renamed meanwhile.
            let current = store
                .get_by_id(&profile.id)
                .map(|p| p.name.clone())
                .unwrap_or(profile.name);
            store.remove(&current)?;
            store.save()?;
            secrets.delete_all(&profile.id)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The wizard for folders created in the mounted drive's root.
pub struct DialogSetup {
    pub secrets: Arc<dyn SecretStore>,
}

#[async_trait]
impl sf_core::Setup for DialogSetup {
    async fn new_connection(&self, name: &str, taken: Vec<String>) -> Option<Profile> {
        let request = Request::NewConnection {
            name: Some(name.to_owned()),
            taken,
        };
        let response = tokio::task::spawn_blocking(move || sf_ui::ask(&request))
            .await
            .ok()?
            .inspect_err(|e| tracing::warn!("could not show the connection wizard: {e}"))
            .ok()?;
        let Response::Connection {
            profile, secret, ..
        } = response
        else {
            return None;
        };
        if let Err(e) = apply_secret(self.secrets.as_ref(), &profile, secret, false) {
            tracing::warn!("{e:#}");
        }
        Some(profile)
    }
}
