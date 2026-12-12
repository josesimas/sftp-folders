//! SFTP backend against a real OpenSSH server.
//!
//! Needs the container from `tests/docker-compose.yml` and
//! `SF_TEST_SFTP=127.0.0.1:2222`; without that variable every test here
//! returns early.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey};
use sf_config::{MemorySecretStore, Profile, Protocol, SecretKind, SecretStore, SftpAuth};
use sf_remote::sftp::SftpFs;
use sf_remote::{
    ConnectContext, FileKind, HostKeyDecision, HostKeyPrompt, InteractivePrompt, OpenOptions,
    Prompter, RemoteError, RemoteFs, SecretAnswer, SecretPrompt, SetAttrs, join_path,
};

const USER: &str = "tester";
const PASSWORD: &str = "testpass";

fn server() -> Option<(String, u16)> {
    let addr = std::env::var("SF_TEST_SFTP").ok()?;
    let (host, port) = addr
        .rsplit_once(':')
        .expect("SF_TEST_SFTP must be host:port");
    Some((host.to_owned(), port.parse().expect("port")))
}

macro_rules! require_server {
    () => {
        match server() {
            Some(server) => server,
            None => {
                eprintln!("SF_TEST_SFTP not set; skipping");
                return;
            }
        }
    };
}

/// Answers prompts from a script and records what was asked.
struct Script {
    secrets: Mutex<VecDeque<Option<SecretAnswer>>>,
    host_key: HostKeyDecision,
    secret_prompts: Mutex<Vec<SecretPrompt>>,
    host_key_prompts: Mutex<Vec<HostKeyPrompt>>,
}

impl Script {
    fn new(host_key: HostKeyDecision, secrets: &[Option<(&str, bool)>]) -> Arc<Self> {
        Arc::new(Self {
            secrets: Mutex::new(
                secrets
                    .iter()
                    .map(|s| {
                        s.map(|(secret, remember)| SecretAnswer {
                            secret: secret.to_owned(),
                            remember,
                        })
                    })
                    .collect(),
            ),
            host_key,
            secret_prompts: Mutex::default(),
            host_key_prompts: Mutex::default(),
        })
    }

    fn secret_prompts(&self) -> Vec<SecretPrompt> {
        self.secret_prompts.lock().unwrap().clone()
    }

    fn host_key_prompt_count(&self) -> usize {
        self.host_key_prompts.lock().unwrap().len()
    }
}

#[async_trait]
impl Prompter for Script {
    async fn secret(&self, prompt: SecretPrompt) -> Option<SecretAnswer> {
        self.secret_prompts.lock().unwrap().push(prompt);
        self.secrets
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected secret prompt")
    }

    async fn host_key(&self, prompt: HostKeyPrompt) -> HostKeyDecision {
        self.host_key_prompts.lock().unwrap().push(prompt);
        self.host_key
    }

    async fn interactive(&self, _: InteractivePrompt) -> Option<Vec<String>> {
        panic!("unexpected keyboard-interactive prompt");
    }
}

/// A profile plus an isolated known-hosts file and secret store.
struct Env {
    profile: Profile,
    secrets: Arc<MemorySecretStore>,
    dir: tempfile::TempDir,
}

impl Env {
    fn new((host, port): (String, u16)) -> Self {
        let mut profile = Profile::new("test", Protocol::Sftp, host);
        profile.port = Some(port);
        profile.username = USER.into();
        Self {
            profile,
            secrets: Arc::new(MemorySecretStore::new()),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn known_hosts(&self) -> PathBuf {
        self.dir.path().join("known_hosts")
    }

    fn ctx(&self, prompter: Arc<dyn Prompter>) -> ConnectContext {
        ConnectContext {
            secrets: self.secrets.clone(),
            prompter,
            known_hosts: self.known_hosts(),
        }
    }

    async fn connect_with(&self, script: &Arc<Script>) -> Result<SftpFs, RemoteError> {
        SftpFs::connect(&self.profile, &self.ctx(script.clone())).await
    }

    /// Password login that accepts the host key.
    async fn connect(&self) -> SftpFs {
        let script = Script::new(HostKeyDecision::Accept, &[Some((PASSWORD, false))]);
        self.connect_with(&script).await.expect("connect")
    }
}

/// A fresh remote directory for one test.
async fn scratch_dir(fs: &SftpFs, name: &str) -> String {
    let nanos = UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let dir = join_path(fs.initial_dir(), &format!("sf-{name}-{nanos}"));
    fs.create_dir(&dir).await.expect("create scratch dir");
    dir
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn password_login_prompts_then_remembers() {
    let env = Env::new(require_server!());

    // First connection: unknown host key and no stored password.
    let script = Script::new(HostKeyDecision::Accept, &[Some((PASSWORD, true))]);
    let fs = env.connect_with(&script).await.expect("first connect");
    assert!(fs.is_connected());
    assert!(fs.initial_dir().starts_with('/'));
    assert_eq!(script.host_key_prompt_count(), 1);
    let prompts = script.secret_prompts();
    assert_eq!(prompts.len(), 1);
    assert!(!prompts[0].retry && prompts[0].can_remember);
    assert_eq!(prompts[0].kind, SecretKind::Password);
    fs.disconnect().await;

    assert_eq!(
        env.secrets
            .get(&env.profile.id, SecretKind::Password)
            .unwrap()
            .as_deref(),
        Some(PASSWORD),
        "the password is saved once it worked"
    );
    assert!(env.known_hosts().exists(), "the host key is recorded");

    // Second connection: nothing left to ask.
    let silent = Script::new(HostKeyDecision::Reject, &[]);
    let fs = env.connect_with(&silent).await.expect("second connect");
    assert_eq!(silent.host_key_prompt_count(), 0);
    fs.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_password_is_asked_again_and_never_saved() {
    let env = Env::new(require_server!());

    let script = Script::new(
        HostKeyDecision::AcceptOnce,
        &[Some(("wrong", true)), Some((PASSWORD, false))],
    );
    env.connect_with(&script)
        .await
        .expect("connect")
        .disconnect()
        .await;
    let prompts = script.secret_prompts();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].retry);
    assert_eq!(
        env.secrets
            .get(&env.profile.id, SecretKind::Password)
            .unwrap(),
        None,
        "a rejected password is not saved, nor one the user did not ask to keep"
    );
    assert!(!env.known_hosts().exists(), "AcceptOnce records nothing");

    // A stale stored password falls back to prompting.
    env.secrets
        .set(&env.profile.id, SecretKind::Password, "stale")
        .unwrap();
    let script = Script::new(HostKeyDecision::AcceptOnce, &[Some((PASSWORD, true))]);
    env.connect_with(&script)
        .await
        .expect("connect")
        .disconnect()
        .await;
    assert_eq!(
        env.secrets
            .get(&env.profile.id, SecretKind::Password)
            .unwrap()
            .as_deref(),
        Some(PASSWORD)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_and_rejected_connections_fail_cleanly() {
    let env = Env::new(require_server!());

    let script = Script::new(HostKeyDecision::Accept, &[None]);
    assert_eq!(
        env.connect_with(&script).await.err(),
        Some(RemoteError::Cancelled)
    );

    let fresh = Env::new(require_server!());
    let script = Script::new(HostKeyDecision::Reject, &[]);
    assert_eq!(
        fresh.connect_with(&script).await.err(),
        Some(RemoteError::HostKeyRejected)
    );

    let script = Script::new(
        HostKeyDecision::Accept,
        &[Some(("a", false)), Some(("b", false)), Some(("c", false))],
    );
    assert!(matches!(
        fresh.connect_with(&script).await.err(),
        Some(RemoteError::AuthFailed(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_host_key_is_refused() {
    let env = Env::new(require_server!());
    env.connect().await.disconnect().await;

    // Swap the recorded key for a different one of the same type.
    let recorded = std::fs::read_to_string(env.known_hosts()).unwrap();
    let line = recorded.lines().find(|l| !l.trim().is_empty()).unwrap();
    let mut fields = line.split_whitespace();
    let (host, algorithm) = (fields.next().unwrap(), fields.next().unwrap());
    assert_eq!(algorithm, "ssh-ed25519", "test assumes an ed25519 host key");
    let other = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .to_openssh()
        .unwrap();
    std::fs::write(env.known_hosts(), format!("{host} {other}\n")).unwrap();

    let script = Script::new(HostKeyDecision::Accept, &[]);
    assert!(matches!(
        env.connect_with(&script).await.err(),
        Some(RemoteError::HostKeyChanged { .. })
    ));
    assert_eq!(
        script.host_key_prompt_count(),
        0,
        "no prompt can override it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_server_reports_connect_error() {
    let _ = require_server!();
    // A port nothing listens on.
    let env = Env::new(("127.0.0.1".into(), 1));
    let script = Script::new(HostKeyDecision::Accept, &[]);
    assert!(matches!(
        env.connect_with(&script).await.err(),
        Some(RemoteError::Connect(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn directories_and_metadata() {
    let env = Env::new(require_server!());
    let fs = env.connect().await;
    let dir = scratch_dir(&fs, "dirs").await;

    assert!(fs.stat(&dir).await.unwrap().is_dir());
    assert_eq!(fs.list(&dir).await.unwrap(), vec![]);
    assert_eq!(fs.create_dir(&dir).await, Err(RemoteError::AlreadyExists));
    assert_eq!(
        fs.stat(&join_path(&dir, "missing")).await,
        Err(RemoteError::NotFound)
    );
    assert_eq!(
        fs.list(&join_path(&dir, "missing")).await,
        Err(RemoteError::NotFound)
    );

    let sub = join_path(&dir, "sub dir");
    let file = join_path(&dir, "ünïcode.txt");
    fs.create_dir(&sub).await.unwrap();
    let f = fs
        .open(
            &file,
            OpenOptions {
                write: true,
                create_new: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    f.write_at(0, b"hello").await.unwrap();
    f.close().await.unwrap();

    let mut listing = fs.list(&dir).await.unwrap();
    listing.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<_> = listing.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["sub dir", "ünïcode.txt"]);
    assert_eq!(listing[0].metadata.kind, FileKind::Dir);
    assert_eq!(listing[1].metadata.kind, FileKind::File);
    assert_eq!(listing[1].metadata.size, 5);
    assert!(listing[1].metadata.modified.is_some());

    // Typed errors for the cases the protocol only calls "Failure".
    assert_eq!(
        fs.remove_dir(&dir).await,
        Err(RemoteError::DirectoryNotEmpty)
    );
    assert_eq!(fs.remove_dir(&file).await, Err(RemoteError::NotADirectory));
    assert_eq!(fs.remove_file(&sub).await, Err(RemoteError::IsADirectory));
    assert!(matches!(
        fs.open(&sub, OpenOptions::read_write()).await.err(),
        Some(RemoteError::IsADirectory)
    ));
    assert!(matches!(
        fs.open(
            &file,
            OpenOptions {
                write: true,
                create_new: true,
                ..Default::default()
            }
        )
        .await
        .err(),
        Some(RemoteError::AlreadyExists)
    ));
    assert!(matches!(
        fs.open(&join_path(&dir, "missing"), OpenOptions::read_only())
            .await
            .err(),
        Some(RemoteError::NotFound)
    ));

    // Times and permissions.
    let stamp = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    fs.set_attrs(
        &file,
        SetAttrs {
            modified: Some(stamp),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let meta = fs.stat(&file).await.unwrap();
    assert_eq!(meta.modified, Some(stamp));
    fs.set_attrs(
        &file,
        SetAttrs {
            permissions: Some(0o444),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let meta = fs.stat(&file).await.unwrap();
    assert!(meta.is_readonly());
    assert_eq!(meta.modified, Some(stamp), "chmod leaves the times alone");

    let space = fs
        .space(&dir)
        .await
        .unwrap()
        .expect("OpenSSH supports statvfs");
    assert!(space.total > 0 && space.available <= space.total);

    fs.remove_file(&file).await.unwrap();
    fs.remove_dir(&sub).await.unwrap();
    fs.remove_dir(&dir).await.unwrap();
    assert_eq!(fs.stat(&dir).await, Err(RemoteError::NotFound));
    fs.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn random_access_io() {
    let env = Env::new(require_server!());
    let fs = env.connect().await;
    let dir = scratch_dir(&fs, "io").await;
    let path = join_path(&dir, "data.bin");

    // Larger than several chunks, and not a multiple of the chunk size.
    let data = pattern(3 * 1024 * 1024 + 12_345);
    let f = fs
        .open(
            &path,
            OpenOptions {
                read: true,
                write: true,
                create: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    f.write_at(0, &data).await.unwrap();
    assert_eq!(f.stat().await.unwrap().size, data.len() as u64);

    assert_eq!(f.read_at(0, data.len()).await.unwrap(), data, "whole file");
    assert_eq!(
        f.read_at(1_000_003, 700_001).await.unwrap(),
        data[1_000_003..1_700_004]
    );
    assert_eq!(f.read_at(10, 5).await.unwrap(), data[10..15]);

    // Reads crossing or beyond the end are short, not errors.
    let tail = f.read_at(data.len() as u64 - 100, 1_000_000).await.unwrap();
    assert_eq!(tail, data[data.len() - 100..]);
    assert!(
        f.read_at(data.len() as u64 + 10, 100)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(f.read_at(0, 0).await.unwrap().is_empty());

    // Overwrite in the middle, and write past the end (leaving a hole).
    f.write_at(500, b"PATCH").await.unwrap();
    assert_eq!(
        f.read_at(498, 9).await.unwrap(),
        [&data[498..500], b"PATCH", &data[505..507]].concat()
    );
    let end = data.len() as u64;
    f.write_at(end + 10, b"far").await.unwrap();
    assert_eq!(
        f.read_at(end, 13).await.unwrap(),
        [&[0u8; 10][..], b"far"].concat()
    );

    f.set_len(1000).await.unwrap();
    assert_eq!(f.stat().await.unwrap().size, 1000);
    f.sync().await.unwrap();
    f.close().await.unwrap();
    f.close().await.unwrap(); // idempotent

    // Path-based truncate, and truncate on open.
    fs.set_attrs(
        &path,
        SetAttrs {
            size: Some(10),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(fs.stat(&path).await.unwrap().size, 10);
    let f = fs
        .open(
            &path,
            OpenOptions {
                write: true,
                truncate: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    drop(f); // dropped without close: the handle is still released
    assert_eq!(fs.stat(&path).await.unwrap().size, 0);

    fs.remove_file(&path).await.unwrap();
    fs.remove_dir(&dir).await.unwrap();
    fs.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rename_with_and_without_replace() {
    let env = Env::new(require_server!());
    let fs = env.connect().await;
    let dir = scratch_dir(&fs, "rename").await;
    let (a, b, c) = (
        join_path(&dir, "a"),
        join_path(&dir, "b"),
        join_path(&dir, "c"),
    );

    for (path, body) in [(&a, &b"AAA"[..]), (&b, &b"B"[..])] {
        let f = fs
            .open(
                path,
                OpenOptions {
                    write: true,
                    create: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        f.write_at(0, body).await.unwrap();
        f.close().await.unwrap();
    }

    assert_eq!(
        fs.rename(&a, &b, false).await,
        Err(RemoteError::AlreadyExists)
    );
    assert_eq!(
        fs.stat(&b).await.unwrap().size,
        1,
        "the target is untouched"
    );

    fs.rename(&a, &c, false).await.unwrap();
    assert_eq!(fs.stat(&a).await, Err(RemoteError::NotFound));

    fs.rename(&c, &b, true).await.unwrap();
    assert_eq!(
        fs.stat(&b).await.unwrap().size,
        3,
        "the target was replaced"
    );
    assert_eq!(fs.rename(&a, &c, true).await, Err(RemoteError::NotFound));

    // Directories move too.
    let (d1, d2) = (join_path(&dir, "d1"), join_path(&dir, "d2"));
    fs.create_dir(&d1).await.unwrap();
    fs.rename(&d1, &d2, false).await.unwrap();
    assert!(fs.stat(&d2).await.unwrap().is_dir());

    fs.remove_dir(&d2).await.unwrap();
    fs.remove_file(&b).await.unwrap();
    fs.remove_dir(&dir).await.unwrap();
    fs.disconnect().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn operations_after_disconnect_report_disconnected() {
    let env = Env::new(require_server!());
    let fs = env.connect().await;
    let home = fs.initial_dir().to_owned();
    fs.disconnect().await;

    let err = fs.stat(&home).await.unwrap_err();
    assert!(err.is_disconnect(), "got {err:?}");
    // The connection itself winds down a moment after the session.
    for _ in 0..50 {
        if !fs.is_connected() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("still reported as connected");
}

/// Installs `key`'s public half in the server's authorized_keys.
async fn authorize(fs: &SftpFs, key: &PrivateKey) {
    let ssh_dir = join_path(fs.initial_dir(), ".ssh");
    match fs.create_dir(&ssh_dir).await {
        Ok(()) | Err(RemoteError::AlreadyExists) => {}
        Err(e) => panic!("mkdir .ssh: {e}"),
    }
    let path = join_path(&ssh_dir, "authorized_keys");
    let line = format!("{}\n", key.public_key().to_openssh().unwrap());
    let f = fs
        .open(
            &path,
            OpenOptions {
                read: true,
                write: true,
                create: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Append, so tests running in parallel keep each other's keys.
    let end = f.stat().await.unwrap().size;
    f.write_at(end, line.as_bytes()).await.unwrap();
    f.close().await.unwrap();
    fs.set_attrs(
        &path,
        SetAttrs {
            permissions: Some(0o600),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

fn write_key(key: &PrivateKey, path: &Path) {
    std::fs::write(path, key.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn public_key_login_plain_and_encrypted() {
    let mut env = Env::new(require_server!());
    let mut rng = russh::keys::key::safe_rng();
    let key = PrivateKey::random(&mut rng, Algorithm::Ed25519).unwrap();

    let fs = env.connect().await;
    authorize(&fs, &key).await;
    fs.disconnect().await;

    // Unencrypted key: no prompts at all.
    let plain = env.dir.path().join("id_plain");
    write_key(&key, &plain);
    env.profile.sftp.auth = SftpAuth::PublicKey { key_path: plain };
    let script = Script::new(HostKeyDecision::Reject, &[]);
    let fs = env.connect_with(&script).await.expect("plain key login");
    assert!(fs.stat(fs.initial_dir()).await.unwrap().is_dir());
    fs.disconnect().await;

    // Encrypted key: wrong passphrase, then the right one, which is saved.
    let encrypted = env.dir.path().join("id_encrypted");
    write_key(&key.encrypt(&mut rng, "open sesame").unwrap(), &encrypted);
    env.profile.sftp.auth = SftpAuth::PublicKey {
        key_path: encrypted.clone(),
    };
    let script = Script::new(
        HostKeyDecision::Reject,
        &[Some(("nope", true)), Some(("open sesame", true))],
    );
    env.connect_with(&script)
        .await
        .expect("encrypted key login")
        .disconnect()
        .await;
    let prompts = script.secret_prompts();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0].kind, SecretKind::Passphrase);
    assert_eq!(prompts[0].key_path.as_deref(), Some(encrypted.as_path()));
    assert!(prompts[1].retry);
    assert_eq!(
        env.secrets
            .get(&env.profile.id, SecretKind::Passphrase)
            .unwrap()
            .as_deref(),
        Some("open sesame")
    );
    let silent = Script::new(HostKeyDecision::Reject, &[]);
    env.connect_with(&silent)
        .await
        .expect("stored passphrase")
        .disconnect()
        .await;

    // A key the server does not know, and a missing key file.
    let stranger = env.dir.path().join("id_stranger");
    write_key(
        &PrivateKey::random(&mut rng, Algorithm::Ed25519).unwrap(),
        &stranger,
    );
    env.profile.sftp.auth = SftpAuth::PublicKey { key_path: stranger };
    assert!(matches!(
        env.connect_with(&silent).await.err(),
        Some(RemoteError::AuthFailed(_))
    ));
    env.profile.sftp.auth = SftpAuth::PublicKey {
        key_path: env.dir.path().join("does-not-exist"),
    };
    assert!(matches!(
        env.connect_with(&silent).await.err(),
        Some(RemoteError::AuthFailed(_))
    ));
}
