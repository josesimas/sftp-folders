//! Obtaining a password or passphrase: keychain first, then the user.

use std::path::PathBuf;

use sf_config::{Profile, SecretKind};
use tracing::warn;

use crate::{ConnectContext, RemoteError, Result, SecretPrompt};

/// How often the user may retype a rejected password or passphrase.
const MAX_PROMPTS: u32 = 3;

/// Hands out a password or passphrase: the stored one first, then whatever
/// the user types, a limited number of times.
pub(crate) struct SecretSource<'a> {
    profile: &'a Profile,
    ctx: &'a ConnectContext,
    kind: SecretKind,
    key_path: Option<PathBuf>,
    tried_store: bool,
    prompts: u32,
}

pub(crate) struct Secret {
    pub value: String,
    /// The user asked for it to be saved once proven correct.
    remember: bool,
}

impl<'a> SecretSource<'a> {
    pub fn new(
        profile: &'a Profile,
        ctx: &'a ConnectContext,
        kind: SecretKind,
        key_path: Option<PathBuf>,
    ) -> Self {
        Self {
            profile,
            ctx,
            kind,
            key_path,
            tried_store: false,
            prompts: 0,
        }
    }

    pub async fn next(&mut self) -> Result<Secret> {
        if !self.tried_store {
            self.tried_store = true;
            if self.profile.save_secret {
                match self.ctx.secrets.get(&self.profile.id, self.kind) {
                    Ok(Some(value)) => {
                        return Ok(Secret {
                            value,
                            remember: false,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => warn!("could not read the keychain: {e}"),
                }
            }
        }

        if self.prompts >= MAX_PROMPTS {
            return Err(RemoteError::AuthFailed(format!(
                "the {} was rejected {MAX_PROMPTS} times",
                self.kind.as_str()
            )));
        }
        let answer = self
            .ctx
            .prompter
            .secret(SecretPrompt {
                profile_name: self.profile.name.clone(),
                kind: self.kind,
                username: self.profile.username.clone(),
                host: self.profile.host.clone(),
                key_path: self.key_path.clone(),
                retry: self.prompts > 0,
                can_remember: self.profile.save_secret,
            })
            .await
            .ok_or(RemoteError::Cancelled)?;
        self.prompts += 1;
        Ok(Secret {
            value: answer.secret,
            remember: answer.remember,
        })
    }

    /// Call once a secret has been proven correct.
    pub fn accepted(&self, secret: &Secret) {
        if secret.remember
            && self.profile.save_secret
            && let Err(e) = self
                .ctx
                .secrets
                .set(&self.profile.id, self.kind, &secret.value)
        {
            warn!("could not save to the keychain: {e}");
        }
    }
}
