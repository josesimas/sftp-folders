//! Opening an SSH connection: host-key verification, authentication, and
//! starting the SFTP subsystem.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::{
    HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, check_known_hosts_path,
    known_hosts::learn_known_hosts_path, load_secret_key,
};
use russh::{Disconnect, MethodKind};
use russh_sftp::client::RawSftpSession;
use russh_sftp::protocol::Version;
use sf_config::{Profile, SecretKind, SftpAuth};
use tracing::{debug, warn};

use crate::secret::SecretSource;
use crate::{
    ConnectContext, HostKeyDecision, HostKeyPrompt, InteractivePrompt, InteractiveQuestion,
    Prompter, RemoteError, Result,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// Seconds to wait for the reply to one SFTP request.
const REQUEST_TIMEOUT_SECS: u64 = 30;
/// Upper bound on keyboard-interactive rounds, against servers that loop.
const MAX_INTERACTIVE_ROUNDS: u32 = 10;

/// Error type russh requires of a handler: its own errors plus ours.
#[derive(Debug)]
pub(crate) enum ConnError {
    Ssh(russh::Error),
    Remote(RemoteError),
}

impl From<russh::Error> for ConnError {
    fn from(e: russh::Error) -> Self {
        ConnError::Ssh(e)
    }
}

impl From<ConnError> for RemoteError {
    fn from(e: ConnError) -> Self {
        match e {
            ConnError::Ssh(e) => ssh_err(e),
            ConnError::Remote(e) => e,
        }
    }
}

fn ssh_err(e: russh::Error) -> RemoteError {
    RemoteError::Connect(e.to_string())
}

pub(crate) struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    prompter: Arc<dyn Prompter>,
}

impl client::Handler for ClientHandler {
    type Error = ConnError;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, ConnError> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = server_key else {
            return Err(ConnError::Remote(RemoteError::Other(
                "the server presented a host certificate, which is not supported yet".into(),
            )));
        };
        self.verify_host_key(key).await.map_err(ConnError::Remote)
    }
}

impl ClientHandler {
    async fn verify_host_key(&self, key: &PublicKey) -> Result<bool> {
        if known_in(&self.host, self.port, key, &self.known_hosts)? {
            return Ok(true);
        }
        // Hosts the user already trusts with OpenSSH need no second prompt.
        if let Some(home) = std::env::home_dir()
            && known_in(
                &self.host,
                self.port,
                key,
                &home.join(".ssh").join("known_hosts"),
            )?
        {
            return Ok(true);
        }

        let decision = self
            .prompter
            .host_key(HostKeyPrompt {
                host: self.host.clone(),
                port: self.port,
                algorithm: key.algorithm().to_string(),
                fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
            })
            .await;
        match decision {
            HostKeyDecision::Accept => {
                if let Err(e) =
                    learn_known_hosts_path(&self.host, self.port, key, &self.known_hosts)
                {
                    warn!(
                        "could not record the host key in {}: {e}",
                        self.known_hosts.display()
                    );
                }
                Ok(true)
            }
            HostKeyDecision::AcceptOnce => Ok(true),
            HostKeyDecision::Reject => Err(RemoteError::HostKeyRejected),
        }
    }
}

/// Whether `file` records exactly this key for the host. A different key of
/// the same type on record is an error, not a "no".
fn known_in(host: &str, port: u16, key: &PublicKey, file: &Path) -> Result<bool> {
    match check_known_hosts_path(host, port, key, file) {
        Ok(known) => Ok(known),
        Err(russh::keys::Error::KeyChanged { line }) => Err(RemoteError::HostKeyChanged {
            host: host.to_owned(),
            file: file.display().to_string(),
            line,
        }),
        Err(e) => {
            warn!("could not read {}: {e}", file.display());
            Ok(false)
        }
    }
}

/// Connects, authenticates and starts SFTP.
pub(crate) async fn establish(
    profile: &Profile,
    ctx: &ConnectContext,
) -> Result<(Handle<ClientHandler>, RawSftpSession, Version)> {
    let port = profile.effective_port();
    let keepalive = profile.sftp.keepalive_secs;
    let config = Arc::new(client::Config {
        keepalive_interval: (keepalive > 0).then(|| Duration::from_secs(keepalive.into())),
        nodelay: true,
        ..client::Config::default()
    });
    let handler = ClientHandler {
        host: profile.host.clone(),
        port,
        known_hosts: ctx.known_hosts.clone(),
        prompter: ctx.prompter.clone(),
    };

    // The timeout covers TCP connect and key exchange, but it must not cover
    // a host-key prompt the user is still reading. The prompt happens inside
    // `connect`, so only the TCP connect is bounded here.
    let socket = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio::net::TcpStream::connect((profile.host.as_str(), port)),
    )
    .await
    .map_err(|_| RemoteError::Connect(format!("{}:{port} did not answer", profile.host)))?
    .map_err(|e| RemoteError::Connect(format!("{}:{port}: {e}", profile.host)))?;
    let _ = socket.set_nodelay(true);

    let mut handle = client::connect_stream(config, socket, handler).await?;

    if let Err(e) = authenticate(&mut handle, profile, ctx).await {
        let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
        return Err(e);
    }

    let channel = handle.channel_open_session().await.map_err(ssh_err)?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(ssh_err)?;
    let session = RawSftpSession::new(channel.into_stream());
    session.set_timeout(REQUEST_TIMEOUT_SECS);
    let version = session.init().await.map_err(|e| {
        RemoteError::Connect(format!("the server did not start an SFTP session: {e}"))
    })?;
    Ok((handle, session, version))
}

async fn authenticate(
    handle: &mut Handle<ClientHandler>,
    profile: &Profile,
    ctx: &ConnectContext,
) -> Result<()> {
    match &profile.sftp.auth {
        SftpAuth::Password => auth_password(handle, profile, ctx).await,
        SftpAuth::PublicKey { key_path } => auth_key(handle, profile, ctx, key_path).await,
        SftpAuth::Agent => auth_agent(handle, profile).await,
        SftpAuth::KeyboardInteractive => auth_interactive(handle, profile, ctx).await,
    }
}

async fn auth_password(
    handle: &mut Handle<ClientHandler>,
    profile: &Profile,
    ctx: &ConnectContext,
) -> Result<()> {
    let mut source = SecretSource::new(profile, ctx, SecretKind::Password, None);
    loop {
        let secret = source.next().await?;
        let result = handle
            .authenticate_password(&profile.username, &secret.value)
            .await
            .map_err(ssh_err)?;
        let ok = match result {
            AuthResult::Success => true,
            // Some servers take passwords only through keyboard-interactive.
            AuthResult::Failure {
                remaining_methods, ..
            } if !remaining_methods.contains(&MethodKind::Password)
                && remaining_methods.contains(&MethodKind::KeyboardInteractive) =>
            {
                password_via_interactive(handle, &profile.username, &secret.value).await?
            }
            AuthResult::Failure { .. } => false,
        };
        if ok {
            source.accepted(&secret);
            return Ok(());
        }
    }
}

/// Answers every hidden keyboard-interactive question with the password.
async fn password_via_interactive(
    handle: &mut Handle<ClientHandler>,
    username: &str,
    password: &str,
) -> Result<bool> {
    let mut reply = handle
        .authenticate_keyboard_interactive_start(username, None)
        .await
        .map_err(ssh_err)?;
    for _ in 0..MAX_INTERACTIVE_ROUNDS {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers = prompts
                    .iter()
                    .map(|p| {
                        if p.echo {
                            String::new()
                        } else {
                            password.to_owned()
                        }
                    })
                    .collect();
                reply = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(ssh_err)?;
            }
        }
    }
    Ok(false)
}

async fn auth_interactive(
    handle: &mut Handle<ClientHandler>,
    profile: &Profile,
    ctx: &ConnectContext,
) -> Result<()> {
    let mut reply = handle
        .authenticate_keyboard_interactive_start(&profile.username, None)
        .await
        .map_err(ssh_err)?;
    for _ in 0..MAX_INTERACTIVE_ROUNDS {
        match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(()),
            KeyboardInteractiveAuthResponse::Failure { .. } => {
                return Err(RemoteError::AuthFailed(
                    "the server rejected the answers".into(),
                ));
            }
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => {
                // Servers may send rounds with nothing to ask.
                let answers = if prompts.is_empty() {
                    Vec::new()
                } else {
                    let expected = prompts.len();
                    let answers = ctx
                        .prompter
                        .interactive(InteractivePrompt {
                            profile_name: profile.name.clone(),
                            name,
                            instructions,
                            questions: prompts
                                .into_iter()
                                .map(|p| InteractiveQuestion {
                                    text: p.prompt,
                                    echo: p.echo,
                                })
                                .collect(),
                        })
                        .await
                        .ok_or(RemoteError::Cancelled)?;
                    if answers.len() != expected {
                        return Err(RemoteError::Other(format!(
                            "expected {expected} answers, got {}",
                            answers.len()
                        )));
                    }
                    answers
                };
                reply = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(ssh_err)?;
            }
        }
    }
    Err(RemoteError::AuthFailed(
        "the server kept asking questions".into(),
    ))
}

async fn auth_key(
    handle: &mut Handle<ClientHandler>,
    profile: &Profile,
    ctx: &ConnectContext,
    key_path: &Path,
) -> Result<()> {
    let unreadable = |e: russh::keys::Error| {
        RemoteError::AuthFailed(format!(
            "could not read the key {}: {e}",
            key_path.display()
        ))
    };

    let key = match load_secret_key(key_path, None) {
        Ok(key) => key,
        Err(russh::keys::Error::KeyIsEncrypted) => {
            let mut source = SecretSource::new(
                profile,
                ctx,
                SecretKind::Passphrase,
                Some(key_path.to_owned()),
            );
            loop {
                let secret = source.next().await?;
                match load_secret_key(key_path, Some(&secret.value)) {
                    Ok(key) => {
                        source.accepted(&secret);
                        break key;
                    }
                    // Most likely a wrong passphrase; ask again.
                    Err(e) => debug!("could not decrypt {}: {e}", key_path.display()),
                }
            }
        }
        Err(e) => return Err(unreadable(e)),
    };

    // RSA keys can sign with several hashes; use the best the server takes.
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(ssh_err)?
        .flatten();
    let result = handle
        .authenticate_publickey(
            &profile.username,
            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
        )
        .await
        .map_err(ssh_err)?;
    if result.success() {
        Ok(())
    } else {
        Err(RemoteError::AuthFailed(
            "the server did not accept the key".into(),
        ))
    }
}

type DynAgent = AgentClient<Box<dyn AgentStream + Send + Unpin>>;

#[cfg(windows)]
async fn connect_agent() -> Result<DynAgent> {
    // The Windows OpenSSH agent first, then PuTTY's Pageant.
    if let Ok(agent) = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
        return Ok(agent.dynamic());
    }
    AgentClient::connect_pageant()
        .await
        .map(AgentClient::dynamic)
        .map_err(|e| RemoteError::AuthFailed(format!("no SSH agent is running: {e}")))
}

#[cfg(unix)]
async fn connect_agent() -> Result<DynAgent> {
    AgentClient::connect_env()
        .await
        .map(AgentClient::dynamic)
        .map_err(|e| RemoteError::AuthFailed(format!("no SSH agent is running: {e}")))
}

async fn auth_agent(handle: &mut Handle<ClientHandler>, profile: &Profile) -> Result<()> {
    let mut agent = connect_agent().await?;
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| RemoteError::AuthFailed(format!("the SSH agent failed: {e}")))?;
    if identities.is_empty() {
        return Err(RemoteError::AuthFailed(
            "the SSH agent holds no keys".into(),
        ));
    }

    let rsa_hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(ssh_err)?
        .flatten();
    for identity in identities {
        let AgentIdentity::PublicKey { key, .. } = identity else {
            continue;
        };
        let hash = if key.algorithm().is_rsa() {
            rsa_hash
        } else {
            None
        };
        match handle
            .authenticate_publickey_with(&profile.username, key, hash, &mut agent)
            .await
        {
            Ok(result) if result.success() => return Ok(()),
            Ok(_) => {}
            Err(e) => debug!("agent key failed: {e:?}"),
        }
    }
    Err(RemoteError::AuthFailed(
        "the server accepted none of the SSH agent's keys".into(),
    ))
}
