//! FTP backend against real servers from `tests/docker-compose.yml`.
//!
//! * `SF_TEST_FTP=127.0.0.1:2121`: pure-ftpd (MLSD, MFMT, explicit TLS)
//! * `SF_TEST_FTP_LIST=127.0.0.1:2122`: vsftpd (plain LIST only)
//!
//! A test whose variable is unset returns early.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use sf_config::{FtpSecurity, MemorySecretStore, Profile, Protocol, SecretKind, SecretStore};
use sf_remote::ftp::FtpFs;
use sf_remote::{
    ConnectContext, FileKind, HostKeyDecision, HostKeyPrompt, InteractivePrompt, OpenOptions,
    Prompter, RemoteError, RemoteFs, SecretAnswer, SecretPrompt, SetAttrs, join_path,
};

const USER: &str = "tester";
const PASSWORD: &str = "testpass";

fn server(var: &str) -> Option<(String, u16)> {
    let addr = std::env::var(var).ok()?;
    let (host, port) = addr.rsplit_once(':').expect("address must be host:port");
    Some((host.to_owned(), port.parse().expect("port")))
}

/// The test servers cap concurrent logins, so tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

macro_rules! require {
    ($var:literal) => {
        match server($var) {
            Some(server) => (server, TURN.lock().await),
            None => {
                eprintln!("{} not set; skipping", $var);
                return;
            }
        }
    };
}

/// Answers password prompts from a list; records how often it was asked.
struct Passwords {
    answers: Mutex<VecDeque<Option<&'static str>>>,
    retries_seen: Mutex<Vec<bool>>,
}

impl Passwords {
    fn new(answers: &[Option<&'static str>]) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.iter().copied().collect()),
            retries_seen: Mutex::default(),
        })
    }
}

#[async_trait]
impl Prompter for Passwords {
    async fn secret(&self, prompt: SecretPrompt) -> Option<SecretAnswer> {
        self.retries_seen.lock().unwrap().push(prompt.retry);
        let answer = self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected prompt");
        answer.map(|secret| SecretAnswer {
            secret: secret.to_owned(),
            remember: true,
        })
    }
    async fn host_key(&self, _: HostKeyPrompt) -> HostKeyDecision {
        panic!("FTP has no host keys");
    }
    async fn interactive(&self, _: InteractivePrompt) -> Option<Vec<String>> {
        panic!("FTP has no keyboard-interactive");
    }
}

fn profile((host, port): (String, u16)) -> Profile {
    let mut profile = Profile::new("test", Protocol::Ftp, host);
    profile.port = Some(port);
    profile.username = USER.into();
    profile
}

fn ctx(secrets: Arc<MemorySecretStore>, prompter: Arc<dyn Prompter>) -> ConnectContext {
    ConnectContext {
        secrets,
        prompter,
        known_hosts: "unused".into(),
    }
}

async fn connect(profile: &Profile) -> FtpFs {
    let secrets = Arc::new(MemorySecretStore::new());
    secrets
        .set(&profile.id, SecretKind::Password, PASSWORD)
        .unwrap();
    FtpFs::connect(profile, &ctx(secrets, Passwords::new(&[])))
        .await
        .expect("connect")
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

async fn write_new(fs: &FtpFs, path: &str, data: &[u8]) {
    let options = OpenOptions {
        write: true,
        create_new: true,
        ..Default::default()
    };
    let file = fs.open(path, options).await.unwrap();
    file.write_at(0, data).await.unwrap();
    file.close().await.unwrap();
}

async fn read_all(fs: &FtpFs, path: &str) -> Vec<u8> {
    let file = fs.open(path, OpenOptions::read_only()).await.unwrap();
    let mut out = Vec::new();
    loop {
        let chunk = file.read_at(out.len() as u64, 300_000).await.unwrap();
        if chunk.is_empty() {
            break;
        }
        out.extend_from_slice(&chunk);
    }
    file.close().await.unwrap();
    out
}

/// The behaviour every FTP server must show through the backend.
async fn exercise(fs: &FtpFs, can_set_times: bool) {
    let nanos = UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let dir = join_path(fs.initial_dir(), &format!("sf-ftp-{nanos}"));
    fs.create_dir(&dir).await.expect("create scratch dir");

    // Directories and errors.
    assert!(fs.stat(&dir).await.unwrap().is_dir());
    assert_eq!(fs.list(&dir).await.unwrap(), vec![]);
    assert_eq!(fs.create_dir(&dir).await, Err(RemoteError::AlreadyExists));
    let missing = join_path(&dir, "missing");
    assert_eq!(fs.stat(&missing).await, Err(RemoteError::NotFound));
    assert_eq!(fs.list(&missing).await, Err(RemoteError::NotFound));
    assert_eq!(fs.remove_file(&missing).await, Err(RemoteError::NotFound));
    assert!(matches!(
        fs.open(&missing, OpenOptions::read_only()).await.err(),
        Some(RemoteError::NotFound)
    ));

    // Upload: bigger than several network buffers, odd length.
    let data = pattern(2 * 1024 * 1024 + 4321);
    let big = join_path(&dir, "big file.bin");
    write_new(fs, &big, &data).await;
    assert_eq!(fs.stat(&big).await.unwrap().size, data.len() as u64);
    assert!(matches!(
        fs.open(
            &big,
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

    // Sequential download, then reads that jump around and past the end.
    assert_eq!(read_all(fs, &big).await, data);
    let file = fs.open(&big, OpenOptions::read_only()).await.unwrap();
    assert_eq!(
        file.read_at(1_000_000, 1000).await.unwrap(),
        data[1_000_000..1_001_000]
    );
    assert_eq!(
        file.read_at(1_001_000, 500).await.unwrap(),
        data[1_001_000..1_001_500]
    );
    assert_eq!(file.read_at(10, 20).await.unwrap(), data[10..30]);
    let tail = file.read_at(data.len() as u64 - 50, 4096).await.unwrap();
    assert_eq!(tail, data[data.len() - 50..]);
    assert!(
        file.read_at(data.len() as u64, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        file.read_at(data.len() as u64 + 1000, 10)
            .await
            .unwrap()
            .is_empty()
    );
    file.close().await.unwrap();

    // Several files being read at once, each on its own connection.
    let small = join_path(&dir, "small.txt");
    write_new(fs, &small, b"0123456789").await;
    let a = fs.open(&big, OpenOptions::read_only()).await.unwrap();
    let b = fs.open(&small, OpenOptions::read_only()).await.unwrap();
    assert_eq!(a.read_at(0, 100).await.unwrap(), data[..100]);
    assert_eq!(b.read_at(0, 4).await.unwrap(), b"0123");
    assert_eq!(a.read_at(100, 100).await.unwrap(), data[100..200]);
    assert_eq!(
        fs.list(&dir).await.unwrap().len(),
        2,
        "browsing works meanwhile"
    );
    assert_eq!(b.read_at(4, 100).await.unwrap(), b"456789");
    a.close().await.unwrap();
    b.close().await.unwrap();

    // Modify in place: the old contents are fetched, patched and re-uploaded.
    let file = fs.open(&small, OpenOptions::read_write()).await.unwrap();
    file.write_at(2, b"XY").await.unwrap();
    file.write_at(12, b"!").await.unwrap();
    assert_eq!(file.stat().await.unwrap().size, 13);
    assert_eq!(file.read_at(0, 100).await.unwrap(), b"01XY456789\0\0!");
    file.sync().await.unwrap();
    assert_eq!(
        read_all(fs, &small).await,
        b"01XY456789\0\0!",
        "sync uploads"
    );
    file.set_len(4).await.unwrap();
    file.close().await.unwrap();
    assert_eq!(read_all(fs, &small).await, b"01XY");

    // Truncate on open, and by path.
    let options = OpenOptions {
        write: true,
        truncate: true,
        ..Default::default()
    };
    let file = fs.open(&small, options).await.unwrap();
    file.write_at(0, b"new").await.unwrap();
    drop(file); // dropped without close: still uploaded
    let mut uploaded = false;
    for _ in 0..50 {
        if fs.stat(&small).await.unwrap().size == 3 {
            uploaded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(uploaded, "a dropped file's changes reach the server");
    fs.set_attrs(
        &big,
        SetAttrs {
            size: Some(1000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(read_all(fs, &big).await, data[..1000]);
    fs.set_attrs(
        &big,
        SetAttrs {
            size: Some(0),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(fs.stat(&big).await.unwrap().size, 0);

    // Listing.
    let sub = join_path(&dir, "sub dir");
    fs.create_dir(&sub).await.unwrap();
    let mut listing = fs.list(&dir).await.unwrap();
    listing.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<_> = listing.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["big file.bin", "small.txt", "sub dir"]);
    assert_eq!(listing[0].metadata.kind, FileKind::File);
    assert_eq!(listing[1].metadata.size, 3);
    assert!(listing[1].metadata.modified.is_some());
    assert_eq!(listing[2].metadata.kind, FileKind::Dir);

    // Times.
    let stamp = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let set = fs
        .set_attrs(
            &small,
            SetAttrs {
                modified: Some(stamp),
                ..Default::default()
            },
        )
        .await;
    if can_set_times {
        set.unwrap();
        assert_eq!(fs.stat(&small).await.unwrap().modified, Some(stamp));
    } else {
        assert_eq!(set, Err(RemoteError::Unsupported));
    }

    // Rename.
    let moved = join_path(&sub, "moved.txt");
    assert_eq!(
        fs.rename(&small, &big, false).await,
        Err(RemoteError::AlreadyExists)
    );
    fs.rename(&small, &moved, false).await.unwrap();
    assert_eq!(fs.stat(&small).await, Err(RemoteError::NotFound));
    fs.rename(&moved, &big, true).await.unwrap();
    assert_eq!(read_all(fs, &big).await, b"new");
    assert_eq!(
        fs.rename(&small, &moved, false).await,
        Err(RemoteError::NotFound)
    );

    // Removal, with the typed errors.
    assert_eq!(
        fs.remove_dir(&dir).await,
        Err(RemoteError::DirectoryNotEmpty)
    );
    assert_eq!(fs.remove_dir(&big).await, Err(RemoteError::NotADirectory));
    assert_eq!(fs.remove_file(&sub).await, Err(RemoteError::IsADirectory));
    assert!(matches!(
        fs.open(&sub, OpenOptions::read_write()).await.err(),
        Some(RemoteError::IsADirectory)
    ));
    fs.remove_file(&big).await.unwrap();
    fs.remove_dir(&sub).await.unwrap();
    fs.remove_dir(&dir).await.unwrap();
    assert_eq!(fs.stat(&dir).await, Err(RemoteError::NotFound));

    assert!(fs.is_connected());
    fs.disconnect().await;
    assert!(!fs.is_connected());
}

#[tokio::test(flavor = "multi_thread")]
async fn modern_server_plain() {
    let (addr, _turn) = require!("SF_TEST_FTP");
    let profile = profile(addr);
    exercise(&connect(&profile).await, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn modern_server_explicit_tls() {
    let (addr, _turn) = require!("SF_TEST_FTP");
    let mut profile = profile(addr);
    profile.ftp.security = FtpSecurity::Explicit;

    // The server's certificate is self-signed: refused by default.
    let secrets = Arc::new(MemorySecretStore::new());
    secrets
        .set(&profile.id, SecretKind::Password, PASSWORD)
        .unwrap();
    let refused = FtpFs::connect(&profile, &ctx(secrets, Passwords::new(&[]))).await;
    assert!(matches!(refused.err(), Some(RemoteError::Connect(_))));

    profile.ftp.accept_invalid_certs = true;
    exercise(&connect(&profile).await, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn list_only_server() {
    let (addr, _turn) = require!("SF_TEST_FTP_LIST");
    let profile = profile(addr);
    exercise(&connect(&profile).await, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn password_prompting() {
    let (addr, _turn) = require!("SF_TEST_FTP");
    let profile = profile(addr);

    // Wrong, then right: asked twice, and only the right one is kept.
    let secrets = Arc::new(MemorySecretStore::new());
    let prompter = Passwords::new(&[Some("wrong"), Some(PASSWORD)]);
    let fs = FtpFs::connect(&profile, &ctx(secrets.clone(), prompter.clone()))
        .await
        .expect("connect");
    assert_eq!(*prompter.retries_seen.lock().unwrap(), [false, true]);
    assert_eq!(
        secrets
            .get(&profile.id, SecretKind::Password)
            .unwrap()
            .as_deref(),
        Some(PASSWORD)
    );
    fs.disconnect().await;

    // Stored now: no prompt.
    FtpFs::connect(&profile, &ctx(secrets, Passwords::new(&[])))
        .await
        .expect("stored password")
        .disconnect()
        .await;

    // Cancelled.
    let fresh = Arc::new(MemorySecretStore::new());
    let cancelled = FtpFs::connect(&profile, &ctx(fresh, Passwords::new(&[None]))).await;
    assert_eq!(cancelled.err(), Some(RemoteError::Cancelled));
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_server() {
    let (_, _turn) = require!("SF_TEST_FTP");
    let profile = profile(("127.0.0.1".into(), 1));
    let secrets = Arc::new(MemorySecretStore::new());
    secrets
        .set(&profile.id, SecretKind::Password, PASSWORD)
        .unwrap();
    let result = FtpFs::connect(&profile, &ctx(secrets, Passwords::new(&[]))).await;
    assert!(matches!(result.err(), Some(RemoteError::Connect(_))));
}
