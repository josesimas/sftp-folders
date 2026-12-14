use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use sf_config::{ConfigStore, Profile};
use sf_remote::{
    ConnectContext, DirEntry, FileKind, Metadata, OpenOptions, RemoteError, RemoteFile, RemoteFs,
    Result, SetAttrs, Space,
};
use tracing::{debug, info, warn};

use crate::cache::Cache;
use crate::{VPath, VfsFile};

/// Opens connections. A seam so tests can substitute in-memory servers.
#[async_trait]
pub trait Connector: Send + Sync {
    async fn connect(&self, profile: &Profile) -> Result<Arc<dyn RemoteFs>>;
}

/// The real connector: SFTP or FTP according to the profile.
pub struct RemoteConnector(pub ConnectContext);

#[async_trait]
impl Connector for RemoteConnector {
    async fn connect(&self, profile: &Profile) -> Result<Arc<dyn RemoteFs>> {
        sf_remote::connect(profile, &self.0).await
    }
}

/// Sets up new connections interactively. Without one, folders cannot be
/// created in the drive's root.
#[async_trait]
pub trait Setup: Send + Sync {
    /// Asks the user for the settings of a new connection whose folder is
    /// currently called `name`. `taken` are the names already in use.
    /// `None` when the user gives up.
    async fn new_connection(&self, name: &str, taken: Vec<String>) -> Option<Profile>;
}

/// A folder created in the drive's root that is not a connection yet.
struct Pending {
    id: u64,
    name: String,
    created: Instant,
    /// The setup dialog for it is open.
    in_setup: bool,
}

struct ConfigSeen {
    checked: Instant,
    modified: Option<SystemTime>,
}

fn modified_time(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

#[derive(Debug, Clone, Copy)]
pub struct VfsOptions {
    /// How long listings and attributes are trusted.
    pub cache_ttl: Duration,
    /// After a failed connection, how long further attempts fail immediately.
    /// File managers retry in bursts; without this, one cancelled password
    /// prompt would be followed by several more.
    pub failure_cooldown: Duration,
    /// File managers create a folder under a placeholder name and let the
    /// user rename it straight away. Opening a new root folder starts the
    /// connection setup only after this long, so the dialog does not
    /// interrupt the renaming.
    pub rename_grace: Duration,
    /// How often the configuration file is checked for outside changes.
    pub config_check_interval: Duration,
}

impl Default for VfsOptions {
    fn default() -> Self {
        Self {
            cache_ttl: Duration::from_secs(5),
            failure_cooldown: Duration::from_secs(5),
            rename_grace: Duration::from_secs(2),
            config_check_interval: Duration::from_secs(1),
        }
    }
}

enum State {
    Idle,
    Connected(Arc<dyn RemoteFs>),
    Failed { error: RemoteError, at: Instant },
}

/// Connection state and cache of one profile.
struct Slot {
    /// Held across connecting, so concurrent callers share one attempt (and
    /// one password prompt).
    state: tokio::sync::Mutex<State>,
    cache: Mutex<Cache>,
}

/// The server directory a connection's folder shows: the configured one,
/// or else where the session started. Taken from the profile each time, so
/// changing the starting directory needs no new connection.
fn root_dir(profile: &Profile, fs: &dyn RemoteFs) -> String {
    profile
        .initial_path
        .clone()
        .unwrap_or_else(|| fs.initial_dir().to_owned())
}

/// A live connection, as handed to one operation.
#[derive(Clone)]
pub(crate) struct Conn {
    pub fs: Arc<dyn RemoteFs>,
    slot: Arc<Slot>,
    /// See [`root_dir`].
    root: String,
}

impl Conn {
    /// The server path a drive path maps to.
    pub fn remote(&self, path: &VPath) -> String {
        path.remote(&self.root)
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.slot.cache.lock().unwrap()
    }

    /// Records that this connection died, so the next caller reconnects.
    pub async fn lost(&self) {
        let mut state = self.slot.state.lock().await;
        if let State::Connected(current) = &*state
            && Arc::ptr_eq(current, &self.fs)
        {
            *state = State::Idle;
        }
    }
}

/// Runs an operation on a server's connection; if the connection turns out
/// to be dead, reconnects and runs it once more.
macro_rules! on_conn {
    ($self:expr, $path:expr, |$conn:ident| $body:expr) => {{
        let $conn = $self.connection($path).await?;
        match $body {
            Err(e) if e.is_disconnect() => {
                $conn.lost().await;
                let $conn = $self.connection($path).await?;
                $body
            }
            other => other,
        }
    }};
}

type ConnectListener = dyn Fn(&Profile, &str) + Send + Sync;

pub struct Vfs {
    store: RwLock<ConfigStore>,
    connector: Arc<dyn Connector>,
    /// Keyed by profile id, so renaming a folder keeps its connection.
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    options: VfsOptions,
    me: Weak<Vfs>,
    setup: RwLock<Option<Arc<dyn Setup>>>,
    /// Called when the set of root folders changes behind the OS's back.
    root_listener: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Called with a profile and its session's starting directory after
    /// each successful connection.
    connect_listener: RwLock<Option<Arc<ConnectListener>>>,
    pending: Mutex<Vec<Pending>>,
    next_pending_id: AtomicU64,
    config_seen: Mutex<ConfigSeen>,
}

fn dir_metadata() -> Metadata {
    Metadata {
        kind: FileKind::Dir,
        size: 0,
        modified: None,
        accessed: None,
        permissions: None,
    }
}

impl Vfs {
    pub fn new(store: ConfigStore, connector: Arc<dyn Connector>) -> Arc<Self> {
        Self::with_options(store, connector, VfsOptions::default())
    }

    pub fn with_options(
        store: ConfigStore,
        connector: Arc<dyn Connector>,
        options: VfsOptions,
    ) -> Arc<Self> {
        let config_seen = ConfigSeen {
            checked: Instant::now(),
            modified: modified_time(store.path()),
        };
        Arc::new_cyclic(|me| Self {
            store: RwLock::new(store),
            connector,
            slots: Mutex::default(),
            options,
            me: me.clone(),
            setup: RwLock::new(None),
            root_listener: RwLock::new(None),
            connect_listener: RwLock::new(None),
            pending: Mutex::default(),
            next_pending_id: AtomicU64::new(1),
            config_seen: Mutex::new(config_seen),
        })
    }

    /// Enables creating connections by creating folders in the root.
    pub fn set_setup(&self, setup: Arc<dyn Setup>) {
        *self.setup.write().unwrap() = Some(setup);
    }

    /// Registers a callback for when root folders appear, disappear or are
    /// renamed without the OS having asked for it.
    pub fn set_root_listener(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self.root_listener.write().unwrap() = Some(Arc::new(listener));
    }

    /// Registers a callback for each new connection, with the directory its
    /// session started in (the user's home, unless one was configured).
    pub fn set_connect_listener(&self, listener: impl Fn(&Profile, &str) + Send + Sync + 'static) {
        *self.connect_listener.write().unwrap() = Some(Arc::new(listener));
    }

    fn root_changed(&self) {
        let listener = self.root_listener.read().unwrap().clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    /// Picks up changes other programs made to the configuration file, such
    /// as the settings dialog saving a connection.
    fn reload_if_changed(&self) {
        let path = {
            let mut seen = self.config_seen.lock().unwrap();
            if seen.checked.elapsed() < self.options.config_check_interval {
                return;
            }
            seen.checked = Instant::now();
            let path = self.with_store(|store| store.path().to_owned());
            let modified = modified_time(&path);
            if modified.is_none() || modified == seen.modified {
                return;
            }
            seen.modified = modified;
            path
        };
        let new = match ConfigStore::load(&path) {
            Ok(new) => new,
            Err(e) => {
                warn!("ignoring the changed configuration: {e}");
                return;
            }
        };

        // Connections whose settings changed, or that are gone, must not be
        // reused. A rename or another starting directory keeps its
        // connection: neither changes how it connects.
        let stale: Vec<Arc<Slot>> = {
            let old = self.store.read().unwrap();
            let mut slots = self.slots.lock().unwrap();
            old.profiles()
                .iter()
                .filter(|before| match new.get_by_id(&before.id) {
                    Some(after) => {
                        let mut renamed = (*before).clone();
                        renamed.name = after.name.clone();
                        renamed.initial_path = after.initial_path.clone();
                        renamed != *after
                    }
                    None => true,
                })
                .filter_map(|before| slots.remove(&before.id))
                .collect()
        };
        *self.store.write().unwrap() = new;
        info!("configuration reloaded");

        if !stale.is_empty()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                for slot in stale {
                    let mut state = slot.state.lock().await;
                    if let State::Connected(fs) = std::mem::replace(&mut *state, State::Idle) {
                        fs.disconnect().await;
                    }
                }
            });
        }
        self.root_changed();
    }

    /// Remembers that the configuration file was just written by us.
    fn config_saved(&self) {
        let path = self.with_store(|store| store.path().to_owned());
        self.config_seen.lock().unwrap().modified = modified_time(&path);
    }

    /// Whether `name` is a new root folder that is not a connection yet.
    pub fn is_pending(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        self.pending
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.name.to_lowercase() == name)
    }

    /// Opens the setup dialog for a pending folder, unless it is open.
    fn start_setup(&self, name: &str) {
        let (Some(vfs), Some(setup)) = (self.me.upgrade(), self.setup.read().unwrap().clone())
        else {
            return;
        };
        let (id, name) = {
            let lower = name.to_lowercase();
            let mut pending = self.pending.lock().unwrap();
            match pending
                .iter_mut()
                .find(|p| p.name.to_lowercase() == lower && !p.in_setup)
            {
                Some(p) => {
                    p.in_setup = true;
                    (p.id, p.name.clone())
                }
                None => return,
            }
        };
        tokio::spawn(async move {
            let taken =
                vfs.with_store(|store| store.profiles().iter().map(|p| p.name.clone()).collect());
            let profile = setup.new_connection(&name, taken).await;
            // Whatever the answer, the placeholder has served its purpose.
            vfs.pending.lock().unwrap().retain(|p| p.id != id);
            if let Some(profile) = profile {
                let added = {
                    let mut store = vfs.store.write().unwrap();
                    let name = profile.name.clone();
                    store.add(profile).and_then(|()| {
                        store.save().inspect_err(|_| {
                            let _ = store.remove(&name);
                        })
                    })
                };
                match added {
                    Ok(()) => vfs.config_saved(),
                    Err(e) => warn!("could not add the new connection: {e}"),
                }
            }
            vfs.root_changed();
        });
    }

    /// Read access to the connection profiles.
    pub fn with_store<R>(&self, f: impl FnOnce(&ConfigStore) -> R) -> R {
        f(&self.store.read().unwrap())
    }

    fn profile(&self, name: &str) -> Result<Profile> {
        self.reload_if_changed();
        self.with_store(|store| store.get(name).cloned())
            .ok_or(RemoteError::NotFound)
    }

    fn slot(&self, profile_id: &str) -> Arc<Slot> {
        self.slots
            .lock()
            .unwrap()
            .entry(profile_id.to_owned())
            .or_insert_with(|| {
                Arc::new(Slot {
                    state: tokio::sync::Mutex::new(State::Idle),
                    cache: Mutex::new(Cache::new(self.options.cache_ttl)),
                })
            })
            .clone()
    }

    /// The connection for the server `path` is on, connecting if needed.
    pub(crate) async fn connection(&self, path: &VPath) -> Result<Conn> {
        let name = path.server().ok_or(RemoteError::NotFound)?;
        let profile = self.profile(name)?;
        let slot = self.slot(&profile.id);

        let mut state = slot.state.lock().await;
        match &*state {
            State::Connected(fs) if fs.is_connected() => {
                return Ok(Conn {
                    root: root_dir(&profile, fs.as_ref()),
                    fs: fs.clone(),
                    slot: slot.clone(),
                });
            }
            State::Failed { error, at } if at.elapsed() < self.options.failure_cooldown => {
                return Err(error.clone());
            }
            _ => {}
        }

        info!(server = %profile.name, "connecting");
        match self.connector.connect(&profile).await {
            Ok(fs) => {
                // Whatever was cached came from a previous connection.
                slot.cache.lock().unwrap().clear();
                *state = State::Connected(fs.clone());
                drop(state);
                let listener = self.connect_listener.read().unwrap().clone();
                if let Some(listener) = listener {
                    listener(&profile, fs.initial_dir());
                }
                Ok(Conn {
                    root: root_dir(&profile, fs.as_ref()),
                    fs,
                    slot,
                })
            }
            Err(error) => {
                warn!(server = %profile.name, %error, "connection failed");
                *state = State::Failed {
                    error: error.clone(),
                    at: Instant::now(),
                };
                Err(error)
            }
        }
    }

    /// Whether a server folder currently has a live connection.
    pub async fn is_connected(&self, server: &str) -> bool {
        let Ok(profile) = self.profile(server) else {
            return false;
        };
        let slot = self.slot(&profile.id);
        let state = slot.state.lock().await;
        matches!(&*state, State::Connected(fs) if fs.is_connected())
    }

    /// Closes every connection, e.g. before unmounting.
    pub async fn disconnect_all(&self) {
        let slots: Vec<Arc<Slot>> = self.slots.lock().unwrap().values().cloned().collect();
        for slot in slots {
            let mut state = slot.state.lock().await;
            if let State::Connected(fs) = std::mem::replace(&mut *state, State::Idle) {
                fs.disconnect().await;
            }
        }
    }

    /// Attributes of a path. Server folders answer without connecting, so
    /// merely showing the drive's root never triggers a login.
    pub async fn stat(&self, path: &VPath) -> Result<Metadata> {
        if path.is_root() {
            return Ok(dir_metadata());
        }
        if path.is_server() {
            let name = path.server().unwrap_or_default();
            if !self.is_pending(name) {
                self.profile(name)?;
            }
            return Ok(dir_metadata());
        }
        on_conn!(self, path, |conn| {
            let remote = conn.remote(path);
            let cached = conn.cache().stat(&remote);
            match cached {
                Some(Some(meta)) => Ok(meta),
                Some(None) => Err(RemoteError::NotFound),
                None => match conn.fs.stat(&remote).await {
                    Ok(meta) => {
                        conn.cache().put_stat(&remote, Some(meta.clone()));
                        Ok(meta)
                    }
                    Err(RemoteError::NotFound) => {
                        conn.cache().put_stat(&remote, None);
                        Err(RemoteError::NotFound)
                    }
                    Err(e) => Err(e),
                },
            }
        })
    }

    /// Entries of a directory. Listing a server folder is what connects it.
    pub async fn list(&self, path: &VPath) -> Result<Arc<Vec<DirEntry>>> {
        if path.is_root() {
            self.reload_if_changed();
            let mut names: Vec<String> =
                self.with_store(|store| store.profiles().iter().map(|p| p.name.clone()).collect());
            names.extend(self.pending.lock().unwrap().iter().map(|p| p.name.clone()));
            let entries = names
                .into_iter()
                .map(|name| DirEntry {
                    name,
                    metadata: dir_metadata(),
                })
                .collect();
            return Ok(Arc::new(entries));
        }
        if path.is_server() {
            // Opening a folder that is not a connection yet sets it up.
            let name = path.server().unwrap_or_default();
            let age = {
                let lower = name.to_lowercase();
                let pending = self.pending.lock().unwrap();
                pending
                    .iter()
                    .find(|p| p.name.to_lowercase() == lower)
                    .map(|p| p.created.elapsed())
            };
            if let Some(age) = age {
                if age >= self.options.rename_grace {
                    self.start_setup(name);
                }
                return Ok(Arc::new(Vec::new()));
            }
        }
        on_conn!(self, path, |conn| {
            let remote = conn.remote(path);
            let cached = conn.cache().list(&remote);
            match cached {
                Some(entries) => Ok(entries),
                None => match conn.fs.list(&remote).await {
                    Ok(entries) => {
                        let entries = Arc::new(entries);
                        conn.cache().put_list(&remote, entries.clone());
                        Ok(entries)
                    }
                    Err(e) => Err(e),
                },
            }
        })
    }

    /// Opens a file. Unless the options create or truncate, nothing is sent
    /// to the server until the first read or write: file managers open far
    /// more files than they read.
    pub async fn open(self: &Arc<Self>, path: &VPath, options: OpenOptions) -> Result<VfsFile> {
        if path.is_root() || path.is_server() {
            return Err(RemoteError::IsADirectory);
        }
        let file = VfsFile::new(self.clone(), path.clone(), options.write);
        if options.create || options.create_new || options.truncate {
            let handle = self.open_remote(path, options).await?;
            file.adopt(handle).await;
        }
        Ok(file)
    }

    pub(crate) async fn open_remote(
        &self,
        path: &VPath,
        options: OpenOptions,
    ) -> Result<Arc<dyn RemoteFile>> {
        on_conn!(self, path, |conn| {
            let remote = conn.remote(path);
            let opened = conn.fs.open(&remote, options).await;
            if options.write {
                conn.cache().invalidate(&remote);
            }
            opened.map(Arc::<dyn RemoteFile>::from)
        })
    }

    /// Drops cached attributes of a file that was just written.
    pub(crate) async fn invalidate(&self, path: &VPath) {
        // Only if connected: never connect just to forget something.
        let Some(Ok(profile)) = path.server().map(|name| self.profile(name)) else {
            return;
        };
        let slot = self.slot(&profile.id);
        let state = slot.state.lock().await;
        if let State::Connected(fs) = &*state {
            let remote = path.remote(&root_dir(&profile, fs.as_ref()));
            slot.cache.lock().unwrap().invalidate(&remote);
        }
    }

    pub async fn create_dir(&self, path: &VPath) -> Result<()> {
        if path.is_root() {
            return Err(RemoteError::AlreadyExists);
        }
        if path.is_server() {
            // A new folder in the root is a new connection. It starts as a
            // placeholder; renaming or opening it brings up the setup.
            let name = path.server().unwrap_or_default();
            if self.profile(name).is_ok() || self.is_pending(name) {
                return Err(RemoteError::AlreadyExists);
            }
            if self.setup.read().unwrap().is_none()
                || sf_config::validate_folder_name(name).is_err()
            {
                return Err(RemoteError::PermissionDenied);
            }
            self.pending.lock().unwrap().push(Pending {
                id: self.next_pending_id.fetch_add(1, Ordering::Relaxed),
                name: name.to_owned(),
                created: Instant::now(),
                in_setup: false,
            });
            return Ok(());
        }
        on_conn!(self, path, |conn| {
            let remote = conn.remote(path);
            let result = conn.fs.create_dir(&remote).await;
            conn.cache().invalidate(&remote);
            result
        })
    }

    pub async fn remove_dir(&self, path: &VPath) -> Result<()> {
        if path.is_root() || path.is_server() {
            // A placeholder that never became a connection can just go.
            if let Some(name) = path.server() {
                let lower = name.to_lowercase();
                let mut pending = self.pending.lock().unwrap();
                let before = pending.len();
                pending.retain(|p| p.name.to_lowercase() != lower);
                if pending.len() != before {
                    return Ok(());
                }
            }
            // Deleting a connection is done from its settings, not by
            // deleting the folder: too easy to do by accident.
            return Err(RemoteError::PermissionDenied);
        }
        on_conn!(self, path, |conn| {
            let remote = conn.remote(path);
            let result = conn.fs.remove_dir(&remote).await;
            conn.cache().clear();
            result
        })
    }

    pub async fn remove_file(&self, path: &VPath) -> Result<()> {
        if path.is_root() || path.is_server() {
            return Err(RemoteError::IsADirectory);
        }
        on_conn!(self, path, |conn| {
            let remote = conn.remote(path);
            let result = conn.fs.remove_file(&remote).await;
            conn.cache().invalidate(&remote);
            result
        })
    }

    /// Renames or moves within one server. Renaming a server folder renames
    /// the connection.
    pub async fn rename(&self, from: &VPath, to: &VPath, replace: bool) -> Result<()> {
        if from.is_root() || to.is_root() {
            return Err(RemoteError::PermissionDenied);
        }
        if from.is_server() && to.is_server() {
            return self.rename_server(
                from.server().unwrap_or_default(),
                to.server().unwrap_or_default(),
            );
        }
        if from.is_server() || to.is_server() {
            return Err(RemoteError::PermissionDenied);
        }

        let same_server = match (from.server(), to.server()) {
            (Some(a), Some(b)) => self.profile(a)?.id == self.profile(b)?.id,
            _ => false,
        };
        if !same_server {
            // The OS falls back to copy-then-delete on this error.
            return Err(RemoteError::CrossServer);
        }
        on_conn!(self, from, |conn| {
            let result = conn
                .fs
                .rename(&conn.remote(from), &conn.remote(to), replace)
                .await;
            conn.cache().clear();
            result
        })
    }

    fn rename_server(&self, old: &str, new: &str) -> Result<()> {
        if self.is_pending(old) {
            // Naming the new folder: the moment to ask what it connects to.
            let same = old.to_lowercase() == new.to_lowercase();
            if !same && (self.profile(new).is_ok() || self.is_pending(new)) {
                return Err(RemoteError::AlreadyExists);
            }
            if sf_config::validate_folder_name(new).is_err() {
                return Err(RemoteError::PermissionDenied);
            }
            let lower = old.to_lowercase();
            if let Some(p) = self
                .pending
                .lock()
                .unwrap()
                .iter_mut()
                .find(|p| p.name.to_lowercase() == lower)
            {
                p.name = new.to_owned();
            }
            self.start_setup(new);
            return Ok(());
        }
        self.reload_if_changed();
        let result = self.rename_profile(old, new);
        if result.is_ok() {
            self.config_saved();
        }
        result
    }

    fn rename_profile(&self, old: &str, new: &str) -> Result<()> {
        let mut store = self.store.write().unwrap();
        let config_err = |e: sf_config::ConfigError| match e {
            sf_config::ConfigError::NotFound(_) => RemoteError::NotFound,
            sf_config::ConfigError::DuplicateName(_) => RemoteError::AlreadyExists,
            other => RemoteError::Other(other.to_string()),
        };
        store.rename(old, new).map_err(config_err)?;
        if let Err(e) = store.save() {
            // Keep memory and disk in step.
            let _ = store.rename(new, old);
            return Err(config_err(e));
        }
        debug!(old, new, "renamed connection");
        Ok(())
    }

    pub async fn set_attrs(&self, path: &VPath, attrs: SetAttrs) -> Result<()> {
        if path.is_root() || path.is_server() {
            return Ok(()); // nothing to set on a synthetic folder
        }
        on_conn!(self, path, |conn| {
            let remote = conn.remote(path);
            let result = conn.fs.set_attrs(&remote, attrs).await;
            conn.cache().invalidate(&remote);
            result
        })
    }

    /// Disk capacity of the server a path is on, when known. Never connects:
    /// the OS asks for the drive's size before the user has opened anything.
    pub async fn space(&self, path: &VPath) -> Option<Space> {
        let profile = self.profile(path.server()?).ok()?;
        let fs = {
            let slot = self.slot(&profile.id);
            let state = slot.state.lock().await;
            match &*state {
                State::Connected(fs) if fs.is_connected() => fs.clone(),
                _ => return None,
            }
        };
        fs.space(&path.remote(&root_dir(&profile, fs.as_ref())))
            .await
            .ok()
            .flatten()
    }
}
