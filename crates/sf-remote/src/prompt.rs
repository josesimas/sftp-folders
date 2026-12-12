use std::path::PathBuf;

use async_trait::async_trait;
use sf_config::SecretKind;

/// A request for a password or key passphrase.
#[derive(Debug, Clone)]
pub struct SecretPrompt {
    /// Folder name of the connection, for the dialog title.
    pub profile_name: String,
    pub kind: SecretKind,
    pub username: String,
    pub host: String,
    /// The key file a passphrase is for.
    pub key_path: Option<PathBuf>,
    /// The previous answer was rejected.
    pub retry: bool,
    /// Whether "remember" may be offered at all.
    pub can_remember: bool,
}

#[derive(Clone)]
pub struct SecretAnswer {
    pub secret: String,
    /// Save it in the keychain once it has been proven correct.
    pub remember: bool,
}

/// A host key seen for the first time.
#[derive(Debug, Clone)]
pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    /// Key algorithm, e.g. `ssh-ed25519`.
    pub algorithm: String,
    /// `SHA256:...` fingerprint, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyDecision {
    /// Trust the key and record it.
    Accept,
    /// Trust it for this connection only.
    AcceptOnce,
    Reject,
}

/// One round of keyboard-interactive authentication.
#[derive(Debug, Clone)]
pub struct InteractivePrompt {
    pub profile_name: String,
    pub name: String,
    pub instructions: String,
    pub questions: Vec<InteractiveQuestion>,
}

#[derive(Debug, Clone)]
pub struct InteractiveQuestion {
    pub text: String,
    /// False for secrets, which must not be shown while typed.
    pub echo: bool,
}

/// Asks the user things while a connection is being set up.
///
/// Returning `None` means the user cancelled; the connection attempt then
/// fails with [`crate::RemoteError::Cancelled`].
#[async_trait]
pub trait Prompter: Send + Sync {
    async fn secret(&self, prompt: SecretPrompt) -> Option<SecretAnswer>;
    async fn host_key(&self, prompt: HostKeyPrompt) -> HostKeyDecision;
    /// One answer per question, in order.
    async fn interactive(&self, prompt: InteractivePrompt) -> Option<Vec<String>>;
}

/// A prompter for unattended use: cancels every secret prompt and rejects
/// unknown host keys.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoPrompt;

#[async_trait]
impl Prompter for NoPrompt {
    async fn secret(&self, _: SecretPrompt) -> Option<SecretAnswer> {
        None
    }
    async fn host_key(&self, _: HostKeyPrompt) -> HostKeyDecision {
        HostKeyDecision::Reject
    }
    async fn interactive(&self, _: InteractivePrompt) -> Option<Vec<String>> {
        None
    }
}
