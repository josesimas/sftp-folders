//! The VFS against in-memory servers.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sf_config::{ConfigStore, Profile, Protocol};
use sf_core::{
    Connector, FileKind, OpenOptions, RemoteError, Result, SetAttrs, VPath, Vfs, VfsOptions,
};
use sf_remote::RemoteFs;
use sf_remote::memory::MemoryFs;

/// Hands out connections to one in-memory tree per host name.
#[derive(Default)]
struct Servers {
    hosts: Mutex<Vec<(String, MemoryFs)>>,
    connects: AtomicUsize,
    /// When set, connecting fails with this error.
    fail_with: Mutex<Option<RemoteError>>,
    /// Kill switch of the most recent connection.
    last: Mutex<Option<Arc<AtomicBool>>>,
}

impl Servers {
    fn data(&self, host: &str) -> MemoryFs {
        let mut hosts = self.hosts.lock().unwrap();
        if let Some((_, fs)) = hosts.iter().find(|(h, _)| h == host) {
            return fs.reconnect();
        }
        let fs = MemoryFs::new();
        hosts.push((host.to_owned(), fs.reconnect()));
        fs
    }

    fn connects(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }

    fn kill_last(&self) {
        let switch = self
            .last
            .lock()
            .unwrap()
            .clone()
            .expect("no connection yet");
        switch.store(false, Ordering::SeqCst);
    }

    fn fail_with(&self, error: Option<RemoteError>) {
        *self.fail_with.lock().unwrap() = error;
    }
}

#[async_trait]
impl Connector for Servers {
    async fn connect(&self, profile: &Profile) -> Result<Arc<dyn RemoteFs>> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.fail_with.lock().unwrap().clone() {
            return Err(error);
        }
        let fs = self.data(&profile.host);
        *self.last.lock().unwrap() = Some(fs.kill_switch());
        Ok(Arc::new(fs))
    }
}

struct Fixture {
    vfs: Arc<Vfs>,
    servers: Arc<Servers>,
    _dir: tempfile::TempDir,
}

fn fixture_with(options: VfsOptions) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let mut store = ConfigStore::load(dir.path().join("config.toml")).unwrap();
    for (name, host) in [("Work", "work.example"), ("Home", "home.example")] {
        let mut profile = Profile::new(name, Protocol::Sftp, host);
        profile.username = "me".into();
        store.add(profile).unwrap();
    }
    let servers = Arc::new(Servers::default());
    Fixture {
        vfs: Vfs::with_options(store, servers.clone(), options),
        servers,
        _dir: dir,
    }
}

fn fixture() -> Fixture {
    fixture_with(VfsOptions::default())
}

fn p(path: &str) -> VPath {
    VPath::parse(path).unwrap()
}

async fn write_file(vfs: &Arc<Vfs>, path: &str, data: &[u8]) {
    let options = OpenOptions {
        write: true,
        create: true,
        truncate: true,
        ..Default::default()
    };
    let file = vfs.open(&p(path), options).await.unwrap();
    file.write_at(0, data).await.unwrap();
    file.close().await.unwrap();
}

async fn read_file(vfs: &Arc<Vfs>, path: &str) -> Vec<u8> {
    let file = vfs.open(&p(path), OpenOptions::read_only()).await.unwrap();
    file.read_at(0, 1 << 20).await.unwrap()
}

#[tokio::test]
async fn root_lists_servers_without_connecting() {
    let f = fixture();

    let root = f.vfs.list(&p("/")).await.unwrap();
    let names: Vec<_> = root.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Work", "Home"]);
    assert!(root.iter().all(|e| e.metadata.kind == FileKind::Dir));

    assert!(f.vfs.stat(&p("/")).await.unwrap().is_dir());
    assert!(
        f.vfs.stat(&p("/work")).await.unwrap().is_dir(),
        "names ignore case"
    );
    assert_eq!(f.vfs.stat(&p("/Nope")).await, Err(RemoteError::NotFound));
    assert_eq!(
        f.vfs.stat(&p("/Nope/file")).await,
        Err(RemoteError::NotFound)
    );
    assert!(f.vfs.space(&p("/Work")).await.is_none());

    assert_eq!(f.servers.connects(), 0, "browsing the root must not log in");
    assert!(!f.vfs.is_connected("Work").await);
}

#[tokio::test]
async fn opening_a_server_folder_connects_once() {
    let f = fixture();

    assert!(f.vfs.list(&p("/Work")).await.unwrap().is_empty());
    assert_eq!(f.servers.connects(), 1);
    assert!(f.vfs.is_connected("Work").await);
    assert!(!f.vfs.is_connected("Home").await);

    f.vfs.create_dir(&p("/Work/docs")).await.unwrap();
    write_file(&f.vfs, "/Work/docs/a.txt", b"hello").await;
    assert_eq!(read_file(&f.vfs, "/Work/docs/a.txt").await, b"hello");
    assert_eq!(f.vfs.stat(&p("/Work/docs/a.txt")).await.unwrap().size, 5);
    assert_eq!(f.servers.connects(), 1, "the connection is reused");

    // Servers are separate.
    assert!(f.vfs.list(&p("/Home")).await.unwrap().is_empty());
    assert_eq!(f.servers.connects(), 2);
}

#[tokio::test]
async fn concurrent_first_access_shares_one_connection() {
    let f = fixture();
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let vfs = f.vfs.clone();
            tokio::spawn(async move { vfs.list(&p("/Work")).await.map(|_| ()) })
        })
        .collect();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert_eq!(f.servers.connects(), 1);
}

#[tokio::test]
async fn metadata_is_cached_and_invalidated_by_changes() {
    let f = fixture();
    let server = f.servers.data("work.example");
    write_file(&f.vfs, "/Work/a.txt", b"12345").await;

    // A listing answers follow-up lookups, including for absent names.
    f.vfs.list(&p("/Work")).await.unwrap();
    let before = server.requests();
    for _ in 0..5 {
        f.vfs.list(&p("/Work")).await.unwrap();
        assert_eq!(f.vfs.stat(&p("/Work/a.txt")).await.unwrap().size, 5);
        assert_eq!(
            f.vfs.stat(&p("/Work/desktop.ini")).await,
            Err(RemoteError::NotFound)
        );
    }
    assert_eq!(server.requests(), before, "all served from the cache");

    // Our own changes show up at once.
    write_file(&f.vfs, "/Work/a.txt", b"123456789").await;
    assert_eq!(f.vfs.stat(&p("/Work/a.txt")).await.unwrap().size, 9);
    write_file(&f.vfs, "/Work/desktop.ini", b"x").await;
    assert!(f.vfs.stat(&p("/Work/desktop.ini")).await.is_ok());
    assert_eq!(f.vfs.list(&p("/Work")).await.unwrap().len(), 2);

    f.vfs.remove_file(&p("/Work/a.txt")).await.unwrap();
    assert_eq!(
        f.vfs.stat(&p("/Work/a.txt")).await,
        Err(RemoteError::NotFound)
    );
    assert_eq!(f.vfs.list(&p("/Work")).await.unwrap().len(), 1);

    f.vfs.create_dir(&p("/Work/d")).await.unwrap();
    f.vfs
        .rename(&p("/Work/d"), &p("/Work/e"), false)
        .await
        .unwrap();
    assert_eq!(f.vfs.stat(&p("/Work/d")).await, Err(RemoteError::NotFound));
    assert!(f.vfs.stat(&p("/Work/e")).await.unwrap().is_dir());

    f.vfs
        .set_attrs(
            &p("/Work/desktop.ini"),
            SetAttrs {
                size: Some(100),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(f.vfs.stat(&p("/Work/desktop.ini")).await.unwrap().size, 100);
}

#[tokio::test]
async fn cache_expires_so_remote_changes_appear() {
    let f = fixture_with(VfsOptions {
        cache_ttl: Duration::from_millis(30),
        ..Default::default()
    });
    assert!(f.vfs.list(&p("/Work")).await.unwrap().is_empty());

    // Someone else creates a file on the server.
    let other = f.servers.data("work.example");
    other.create_dir("/elsewhere").await.unwrap();

    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(f.vfs.list(&p("/Work")).await.unwrap().len(), 1);
}

#[tokio::test]
async fn dropped_connection_reconnects_transparently() {
    let f = fixture();
    write_file(&f.vfs, "/Work/a.txt", b"persistent").await;
    let file = f
        .vfs
        .open(&p("/Work/a.txt"), OpenOptions::read_write())
        .await
        .unwrap();
    assert_eq!(file.read_at(0, 4).await.unwrap(), b"pers");
    assert_eq!(f.servers.connects(), 1);

    // Path operations recover.
    f.servers.kill_last();
    assert_eq!(f.vfs.list(&p("/Work")).await.unwrap().len(), 1);
    assert_eq!(f.servers.connects(), 2);

    // So does a file that was open across the drop, for reads and writes.
    f.servers.kill_last();
    // (A large read, so it is not answered from the read-ahead block.)
    assert_eq!(file.read_at(4, 1 << 20).await.unwrap(), b"istent");
    assert_eq!(f.servers.connects(), 3);
    f.servers.kill_last();
    file.write_at(0, b"PERS").await.unwrap();
    assert_eq!(f.servers.connects(), 4);
    assert_eq!(
        read_file(&f.vfs, "/Work/a.txt").await,
        b"PERSistent",
        "not truncated on reopen"
    );
}

#[tokio::test]
async fn failed_connection_cools_down_before_retrying() {
    let f = fixture_with(VfsOptions {
        failure_cooldown: Duration::from_millis(80),
        ..Default::default()
    });

    f.servers.fail_with(Some(RemoteError::Cancelled));
    for _ in 0..5 {
        assert_eq!(
            f.vfs.list(&p("/Work")).await.err(),
            Some(RemoteError::Cancelled)
        );
        assert_eq!(
            f.vfs.stat(&p("/Work/x")).await.err(),
            Some(RemoteError::Cancelled)
        );
    }
    assert_eq!(
        f.servers.connects(),
        1,
        "a burst of retries prompts only once"
    );
    assert!(
        f.vfs.stat(&p("/Work")).await.is_ok(),
        "the folder itself still shows"
    );

    // Other servers are unaffected, and the failed one retries later.
    f.servers.fail_with(None);
    assert!(f.vfs.list(&p("/Home")).await.is_ok());
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(f.vfs.list(&p("/Work")).await.is_ok());
    assert_eq!(f.servers.connects(), 3);
}

#[tokio::test]
async fn root_level_rules() {
    let f = fixture();
    let rw = OpenOptions::read_write();

    assert_eq!(
        f.vfs.create_dir(&p("/")).await,
        Err(RemoteError::AlreadyExists)
    );
    assert_eq!(
        f.vfs.create_dir(&p("/Work")).await,
        Err(RemoteError::AlreadyExists)
    );
    assert_eq!(
        f.vfs.create_dir(&p("/New")).await,
        Err(RemoteError::PermissionDenied)
    );
    assert_eq!(
        f.vfs.remove_dir(&p("/Work")).await,
        Err(RemoteError::PermissionDenied)
    );
    assert_eq!(
        f.vfs.remove_file(&p("/Work")).await,
        Err(RemoteError::IsADirectory)
    );
    assert!(matches!(
        f.vfs.open(&p("/Work"), rw).await.err(),
        Some(RemoteError::IsADirectory)
    ));
    assert!(matches!(
        f.vfs.open(&p("/"), rw).await.err(),
        Some(RemoteError::IsADirectory)
    ));
    assert_eq!(f.servers.connects(), 0);

    // Files cannot move between servers, or become server folders.
    write_file(&f.vfs, "/Work/a", b"a").await;
    assert_eq!(
        f.vfs.rename(&p("/Work/a"), &p("/Home/a"), false).await,
        Err(RemoteError::CrossServer)
    );
    assert_eq!(
        f.vfs.rename(&p("/Work/a"), &p("/Other"), false).await,
        Err(RemoteError::PermissionDenied)
    );
}

#[tokio::test]
async fn renaming_a_server_folder_renames_the_connection() {
    let f = fixture();
    write_file(&f.vfs, "/Work/a", b"a").await;

    assert_eq!(
        f.vfs.rename(&p("/Work"), &p("/Home"), false).await,
        Err(RemoteError::AlreadyExists)
    );
    assert_eq!(
        f.vfs.rename(&p("/Ghost"), &p("/X"), false).await,
        Err(RemoteError::NotFound)
    );
    assert!(
        f.vfs
            .rename(&p("/Work"), &p("/bad:name"), false)
            .await
            .is_err()
    );

    f.vfs
        .rename(&p("/Work"), &p("/Office"), false)
        .await
        .unwrap();
    assert_eq!(f.vfs.stat(&p("/Work")).await, Err(RemoteError::NotFound));
    assert_eq!(read_file(&f.vfs, "/Office/a").await, b"a");
    assert_eq!(
        f.servers.connects(),
        1,
        "the live connection moved with the name"
    );

    // And it was written to disk.
    let path = f.vfs.with_store(|s| s.path().to_owned());
    let reloaded = ConfigStore::load(path).unwrap();
    assert!(reloaded.get("Office").is_some() && reloaded.get("Work").is_none());
}

#[tokio::test]
async fn small_reads_are_served_from_read_ahead() {
    let f = fixture();
    let server = f.servers.data("work.example");
    let data: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
    write_file(&f.vfs, "/Work/big", &data).await;

    // Reading 4 KiB at a time costs a handful of round trips, not 147.
    let file = f
        .vfs
        .open(&p("/Work/big"), OpenOptions::read_write())
        .await
        .unwrap();
    let before = server.requests();
    let mut read = Vec::new();
    loop {
        let chunk = file.read_at(read.len() as u64, 4096).await.unwrap();
        if chunk.is_empty() {
            break;
        }
        read.extend_from_slice(&chunk);
    }
    assert_eq!(read, data);
    let requests = server.requests() - before;
    assert!(requests <= 6, "{requests} requests for a sequential read");

    // Backwards and beyond the end.
    assert_eq!(file.read_at(100, 10).await.unwrap(), data[100..110]);
    assert_eq!(file.read_at(599_990, 100).await.unwrap(), data[599_990..]);
    assert!(file.read_at(700_000, 10).await.unwrap().is_empty());

    // A write through the same handle is visible to the next read.
    assert_eq!(file.read_at(0, 4).await.unwrap(), data[..4]);
    file.write_at(1, b"ZZ").await.unwrap();
    assert_eq!(
        file.read_at(0, 4).await.unwrap(),
        [data[0], b'Z', b'Z', data[3]]
    );
    file.set_len(2).await.unwrap();
    assert_eq!(file.read_at(0, 4).await.unwrap(), [data[0], b'Z']);
}

#[tokio::test]
async fn disconnect_all_closes_connections() {
    let f = fixture();
    f.vfs.list(&p("/Work")).await.unwrap();
    f.vfs.disconnect_all().await;
    assert!(!f.vfs.is_connected("Work").await);
    f.vfs.list(&p("/Work")).await.unwrap();
    assert_eq!(f.servers.connects(), 2);
}

// ---- New folders in the root, and configuration changes ----

/// Answers the connection setup from a script and records what was asked.
#[derive(Default)]
struct ScriptedSetup {
    asked: Mutex<Vec<(String, Vec<String>)>>,
    /// `None` cancels; `Some(host)` creates a connection to that host,
    /// named as the folder is.
    answer: Mutex<Option<String>>,
}

#[async_trait]
impl sf_core::Setup for ScriptedSetup {
    async fn new_connection(&self, name: &str, taken: Vec<String>) -> Option<Profile> {
        self.asked.lock().unwrap().push((name.to_owned(), taken));
        let host = self.answer.lock().unwrap().clone()?;
        let mut profile = Profile::new(name, Protocol::Sftp, host);
        profile.username = "me".into();
        Some(profile)
    }
}

fn setup_fixture(answer: Option<&str>, rename_grace: Duration) -> (Fixture, Arc<ScriptedSetup>) {
    let f = fixture_with(VfsOptions {
        rename_grace,
        config_check_interval: Duration::ZERO,
        ..VfsOptions::default()
    });
    let setup = Arc::new(ScriptedSetup::default());
    *setup.answer.lock().unwrap() = answer.map(str::to_owned);
    f.vfs.set_setup(setup.clone());
    (f, setup)
}

async fn root_names(vfs: &Arc<Vfs>) -> Vec<String> {
    let mut names: Vec<String> = vfs
        .list(&VPath::root())
        .await
        .unwrap()
        .iter()
        .map(|e| e.name.clone())
        .collect();
    names.sort();
    names
}

/// Waits for background work (the setup task) to reach a state.
async fn eventually(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not reached");
}

#[tokio::test]
async fn new_root_folder_becomes_a_connection_when_named() {
    let (f, setup) = setup_fixture(Some("new.example"), Duration::from_secs(3600));
    let changes = Arc::new(AtomicUsize::new(0));
    let counter = changes.clone();
    f.vfs.set_root_listener(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });

    // The file manager creates a placeholder...
    f.vfs.create_dir(&p("/New folder")).await.unwrap();
    assert_eq!(root_names(&f.vfs).await, ["Home", "New folder", "Work"]);
    assert!(f.vfs.stat(&p("/New folder")).await.unwrap().is_dir());
    assert!(f.vfs.list(&p("/New folder")).await.unwrap().is_empty());
    assert_eq!(
        f.vfs.create_dir(&p("/new FOLDER")).await,
        Err(RemoteError::AlreadyExists)
    );
    assert_eq!(
        f.vfs.stat(&p("/New folder/x")).await,
        Err(RemoteError::NotFound)
    );
    assert!(setup.asked.lock().unwrap().is_empty(), "not while unnamed");

    // ...which may not take an existing name...
    assert_eq!(
        f.vfs.rename(&p("/New folder"), &p("/work"), false).await,
        Err(RemoteError::AlreadyExists)
    );
    // ...and naming it asks for the connection details.
    f.vfs
        .rename(&p("/New folder"), &p("/Backup"), false)
        .await
        .unwrap();
    eventually(async || f.vfs.with_store(|s| s.get("Backup").is_some())).await;
    assert_eq!(root_names(&f.vfs).await, ["Backup", "Home", "Work"]);
    let asked = setup.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, "Backup");
    assert_eq!(asked[0].1, ["Work", "Home"]);
    assert!(
        changes.load(Ordering::SeqCst) >= 1,
        "the OS is told to refresh"
    );

    // It is a real connection now: saved, and usable.
    let saved = ConfigStore::load(f.vfs.with_store(|s| s.path().to_owned())).unwrap();
    assert_eq!(saved.get("Backup").unwrap().host, "new.example");
    write_file(&f.vfs, "/Backup/a.txt", b"hi").await;
    assert_eq!(f.vfs.stat(&p("/Backup/a.txt")).await.unwrap().size, 2);
}

#[tokio::test]
async fn opening_a_new_root_folder_sets_it_up_and_cancel_removes_it() {
    let (f, setup) = setup_fixture(None, Duration::ZERO);
    f.vfs.create_dir(&p("/Fresh")).await.unwrap();
    // Opened (listed) after the grace period: setup starts; cancelled here.
    assert!(f.vfs.list(&p("/Fresh")).await.unwrap().is_empty());
    eventually(async || root_names(&f.vfs).await == ["Home", "Work"]).await;
    assert_eq!(setup.asked.lock().unwrap().len(), 1);
    assert_eq!(f.vfs.stat(&p("/Fresh")).await, Err(RemoteError::NotFound));
}

#[tokio::test]
async fn placeholder_can_be_deleted_but_connections_cannot() {
    let (f, setup) = setup_fixture(Some("x.example"), Duration::from_secs(3600));
    f.vfs.create_dir(&p("/Oops")).await.unwrap();
    f.vfs.remove_dir(&p("/oops")).await.unwrap();
    assert_eq!(root_names(&f.vfs).await, ["Home", "Work"]);
    assert_eq!(
        f.vfs.remove_dir(&p("/Work")).await,
        Err(RemoteError::PermissionDenied)
    );
    // Names that cannot be folder names everywhere are refused outright.
    assert_eq!(
        f.vfs.create_dir(&p("/CON")).await,
        Err(RemoteError::PermissionDenied)
    );
    assert!(setup.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_a_setup_new_root_folders_are_refused() {
    let f = fixture();
    assert_eq!(
        f.vfs.create_dir(&p("/New folder")).await,
        Err(RemoteError::PermissionDenied)
    );
}

#[tokio::test]
async fn outside_configuration_changes_are_picked_up() {
    let (f, _setup) = setup_fixture(None, Duration::ZERO);
    let path = f.vfs.with_store(|s| s.path().to_owned());
    f.vfs.with_store(|s| s.save()).unwrap();
    write_file(&f.vfs, "/Work/a.txt", b"one").await;
    write_file(&f.vfs, "/Home/b.txt", b"two").await;
    assert_eq!(f.servers.connects(), 2);

    // Another program (the settings dialog) points Work at another server,
    // renames Home and adds a connection.
    tokio::time::sleep(Duration::from_millis(20)).await; // a newer mtime
    let mut edited = ConfigStore::load(&path).unwrap();
    let mut work = edited.get("Work").unwrap().clone();
    work.host = "elsewhere.example".into();
    edited.update(work).unwrap();
    edited.rename("Home", "House").unwrap();
    let mut extra = Profile::new("Extra", Protocol::Ftp, "ftp.example");
    extra.username = "me".into();
    edited.add(extra).unwrap();
    edited.save().unwrap();

    assert_eq!(root_names(&f.vfs).await, ["Extra", "House", "Work"]);
    // The renamed one kept its connection; the re-pointed one reconnects
    // to the new server, where the file does not exist.
    assert_eq!(f.vfs.stat(&p("/House/b.txt")).await.unwrap().size, 3);
    assert_eq!(f.servers.connects(), 2);
    assert_eq!(
        f.vfs.stat(&p("/Work/a.txt")).await,
        Err(RemoteError::NotFound)
    );
    assert_eq!(f.servers.connects(), 3);
    assert_eq!(f.vfs.stat(&p("/Home")).await, Err(RemoteError::NotFound));
}

#[tokio::test]
async fn changing_the_starting_directory_keeps_the_connection() {
    let (f, _setup) = setup_fixture(None, Duration::ZERO);
    let seen = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = seen.clone();
        f.vfs.set_connect_listener(move |profile, dir| {
            seen.lock()
                .unwrap()
                .push((profile.name.clone(), dir.to_owned()))
        });
    }
    let path = f.vfs.with_store(|s| s.path().to_owned());
    f.vfs.with_store(|s| s.save()).unwrap();
    f.vfs.create_dir(&p("/Work/sub")).await.unwrap();
    write_file(&f.vfs, "/Work/sub/a.txt", b"one").await;
    assert_eq!(f.servers.connects(), 1);
    assert_eq!(*seen.lock().unwrap(), [("Work".to_owned(), "/".to_owned())]);

    // "Go to parent" and back down, as another program would do it.
    tokio::time::sleep(Duration::from_millis(20)).await; // a newer mtime
    let mut edited = ConfigStore::load(&path).unwrap();
    let mut work = edited.get("Work").unwrap().clone();
    work.initial_path = Some("/sub".into());
    edited.update(work).unwrap();
    edited.save().unwrap();

    assert_eq!(f.vfs.stat(&p("/Work/a.txt")).await.unwrap().size, 3);
    assert_eq!(f.servers.connects(), 1, "no new connection");
    assert_eq!(seen.lock().unwrap().len(), 1);
}
