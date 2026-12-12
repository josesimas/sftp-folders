//! FTP and FTPS backend on top of `suppaftp`.
//!
//! FTP differs from SFTP in two ways that shape this module:
//!
//! * A control connection does one thing at a time, and is tied up for the
//!   whole of a transfer. So there is a small pool of connections, opened on
//!   demand with the credentials of the first login.
//! * There is no random access. Reading streams the file from a `REST`
//!   offset and keeps the stream open while reads stay sequential. Writing
//!   goes to a local temporary file that is uploaded whole when the file is
//!   flushed or closed.

mod tls;

use std::io::SeekFrom;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use sf_config::{FtpSecurity, Profile, SecretKind};
use suppaftp::list::{File as ListedFile, ListParser};
use suppaftp::tokio::{AsyncRustlsFtpStream as Ftp, AsyncRustlsStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Mode, Status};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, warn};

use crate::secret::SecretSource;
use crate::{
    ConnectContext, DirEntry, FileKind, Metadata, OpenOptions, RemoteError, RemoteFile, RemoteFs,
    Result, SetAttrs, Space,
};

type Transfer = suppaftp::tokio::TransferStream<AsyncRustlsStream>;

/// Connections per server. Each open file being read holds one, so this
/// bounds concurrent downloads too.
const MAX_CONNECTIONS: usize = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long to wait for a free connection before giving up.
const LEASE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the pool stays smaller after the server refused a connection.
const POOL_RECOVERY: Duration = Duration::from_secs(30);

struct Params {
    host: String,
    port: u16,
    username: String,
    password: String,
    security: FtpSecurity,
    passive: bool,
    accept_invalid_certs: bool,
}

/// Optional commands this server supports.
#[derive(Debug, Clone, Copy, Default)]
struct Caps {
    /// `MLST`/`MLSD`: machine-readable listings.
    mlsx: bool,
    /// `MFMT`: set modification time.
    mfmt: bool,
}

struct Inner {
    params: Params,
    caps: Caps,
    initial_dir: String,
    idle: Mutex<Vec<Ftp>>,
    permits: Arc<Semaphore>,
    /// Connections currently open, idle or leased.
    live: AtomicUsize,
    /// Cleared when a fresh connection cannot be made any more.
    alive: AtomicBool,
}

pub struct FtpFs {
    inner: Arc<Inner>,
}

/// A connection checked out of the pool. Returned on drop unless discarded.
struct Lease {
    inner: Arc<Inner>,
    ftp: Option<Ftp>,
    /// It sat idle in the pool, so it may have timed out server-side.
    reused: bool,
    _permit: OwnedSemaphorePermit,
}

impl Lease {
    fn ftp(&mut self) -> &mut Ftp {
        self.ftp.as_mut().expect("lease used after discard")
    }

    /// Closes the connection instead of returning it to the pool.
    fn discard(&mut self) {
        if self.ftp.take().is_some() {
            self.inner.live.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(ftp) = self.ftp.take() {
            self.inner.idle.lock().unwrap().push(ftp);
        }
    }
}

/// The control connection is gone (or about to be: 421 is "closing").
fn is_dead(e: &FtpError) -> bool {
    match e {
        FtpError::ConnectionError(_) => true,
        FtpError::UnexpectedResponse(r) => r.status == Status::NotAvailable,
        _ => false,
    }
}

fn is_bad_login(e: &FtpError) -> bool {
    matches!(e, FtpError::UnexpectedResponse(r)
        if matches!(r.status, Status::NotLoggedIn | Status::InvalidCredentials))
}

fn map_err(e: FtpError) -> RemoteError {
    match e {
        FtpError::ConnectionError(io) => RemoteError::Disconnected(io.to_string()),
        FtpError::SecureError(msg) => RemoteError::Connect(format!("TLS: {msg}")),
        FtpError::UnexpectedResponse(response) => {
            let text = String::from_utf8_lossy(&response.body).trim().to_owned();
            let lower = text.to_lowercase();
            match response.status {
                Status::NotAvailable => RemoteError::Disconnected(text),
                Status::NotLoggedIn | Status::InvalidCredentials => RemoteError::AuthFailed(text),
                // 550 covers both; servers only tell them apart in prose.
                Status::FileUnavailable | Status::BadFilename
                    if lower.contains("permission") || lower.contains("denied") =>
                {
                    RemoteError::PermissionDenied
                }
                Status::FileUnavailable => RemoteError::NotFound,
                Status::BadCommand
                | Status::NotImplemented
                | Status::NotImplementedParameter
                | Status::CommandNotImplemented => RemoteError::Unsupported,
                _ => RemoteError::Other(text),
            }
        }
        other => RemoteError::Other(other.to_string()),
    }
}

/// Opens and logs in one control connection.
async fn open_stream(params: &Params) -> std::result::Result<Ftp, FtpError> {
    let addr = (params.host.as_str(), params.port);
    let connector = || tls::connector(params.accept_invalid_certs);

    let mut ftp = match params.security {
        FtpSecurity::None => Ftp::connect(addr).await?,
        FtpSecurity::Explicit => {
            Ftp::connect(addr)
                .await?
                .into_secure(connector()?, &params.host)
                .await?
        }
        FtpSecurity::Implicit => {
            Ftp::connect_secure_implicit(addr, connector()?, &params.host).await?
        }
    };
    if params.passive {
        ftp.set_mode(Mode::Passive);
        // Servers behind NAT announce their private address; use the one
        // the control connection reached instead.
        ftp.set_passive_nat_workaround(true);
    } else {
        ftp = ftp.active_mode(CONNECT_TIMEOUT);
    }
    ftp.login(params.username.as_str(), params.password.as_str())
        .await?;
    ftp.transfer_type(FileType::Binary).await?;
    Ok(ftp)
}

async fn open_stream_timed(params: &Params) -> std::result::Result<Ftp, FtpError> {
    match tokio::time::timeout(CONNECT_TIMEOUT, open_stream(params)).await {
        Ok(result) => result,
        Err(_) => Err(FtpError::ConnectionError(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("{}:{} did not answer", params.host, params.port),
        ))),
    }
}

impl Inner {
    /// Checks a connection out. `fresh` skips (and clears) the idle ones,
    /// after one of them turned out to be dead.
    async fn lease(self: &Arc<Self>, mut fresh: bool) -> Result<Lease> {
        loop {
            let permit = tokio::time::timeout(LEASE_TIMEOUT, self.permits.clone().acquire_owned())
                .await
                .map_err(|_| RemoteError::Timeout)?
                .map_err(|_| RemoteError::Disconnected("connection pool closed".into()))?;

            let idle = {
                let mut idle = self.idle.lock().unwrap();
                if fresh {
                    self.live.fetch_sub(idle.len(), Ordering::SeqCst);
                    idle.clear();
                    None
                } else {
                    idle.pop()
                }
            };
            fresh = false;
            if let Some(ftp) = idle {
                return Ok(Lease {
                    inner: self.clone(),
                    ftp: Some(ftp),
                    reused: true,
                    _permit: permit,
                });
            }

            match open_stream_timed(&self.params).await {
                Ok(ftp) => {
                    self.live.fetch_add(1, Ordering::SeqCst);
                    return Ok(Lease {
                        inner: self.clone(),
                        ftp: Some(ftp),
                        reused: false,
                        _permit: permit,
                    });
                }
                // Other connections are open, so the server is there: it is
                // refusing an additional one (servers cap logins per user or
                // per address). Shrink the pool by this slot and wait for a
                // connection that is already open.
                Err(e) if self.live.load(Ordering::SeqCst) > 0 => {
                    debug!(
                        "server refused another connection ({e}); shrinking the pool for a while"
                    );
                    permit.forget();
                    // The refusal is often temporary (a session the server
                    // has not finished closing), so give the slot back later.
                    let permits = self.permits.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(POOL_RECOVERY).await;
                        permits.add_permits(1);
                    });
                }
                Err(e) => {
                    // The server is unreachable or no longer takes the
                    // password: the layer above must reconnect.
                    self.alive.store(false, Ordering::SeqCst);
                    return Err(RemoteError::Disconnected(map_err(e).to_string()));
                }
            }
        }
    }
}

/// Runs commands on a pooled connection. If an idle connection proves dead,
/// runs them once more on a new one. Evaluates to `FtpResult<T>`.
macro_rules! ftp_op {
    ($inner:expr, |$ftp:ident| $body:expr) => {{
        let mut lease = $inner.lease(false).await?;
        let first = {
            let $ftp = lease.ftp();
            $body
        };
        match first {
            Err(e) if is_dead(&e) && lease.reused => {
                lease.discard();
                drop(lease);
                let mut lease = $inner.lease(true).await?;
                let second = {
                    let $ftp = lease.ftp();
                    $body
                };
                if second.as_ref().is_err_and(is_dead) {
                    lease.discard();
                }
                second
            }
            Err(e) => {
                if is_dead(&e) {
                    lease.discard();
                }
                Err(e)
            }
            ok => ok,
        }
    }};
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

fn metadata(file: &ListedFile) -> Metadata {
    let kind = if file.is_directory() {
        FileKind::Dir
    } else if file.is_symlink() {
        FileKind::Symlink
    } else {
        FileKind::File
    };
    Metadata {
        kind,
        size: if kind == FileKind::Dir {
            0
        } else {
            file.size() as u64
        },
        // The parser reports a missing date as the epoch.
        modified: Some(file.modified()).filter(|t| *t != UNIX_EPOCH),
        accessed: None,
        permissions: None,
    }
}

fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("/", path),
    }
}

/// `YYYYMMDDHHMMSS` in UTC, as `MFMT` wants it.
fn mfmt_time(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

impl FtpFs {
    pub async fn connect(profile: &Profile, ctx: &ConnectContext) -> Result<Self> {
        let anonymous = profile.username.is_empty();
        let mut params = Params {
            host: profile.host.clone(),
            port: profile.effective_port(),
            username: if anonymous {
                "anonymous".to_owned()
            } else {
                profile.username.clone()
            },
            password: "anonymous@".to_owned(),
            security: profile.ftp.security,
            passive: profile.ftp.passive,
            accept_invalid_certs: profile.ftp.accept_invalid_certs,
        };

        let connect_err = |e: FtpError| match map_err(e) {
            RemoteError::Disconnected(msg) => RemoteError::Connect(msg),
            other => other,
        };
        let mut ftp = if anonymous {
            open_stream_timed(&params).await.map_err(connect_err)?
        } else {
            let mut source = SecretSource::new(profile, ctx, SecretKind::Password, None);
            loop {
                let secret = source.next().await?;
                params.password = secret.value.clone();
                match open_stream_timed(&params).await {
                    Ok(ftp) => {
                        source.accepted(&secret);
                        break ftp;
                    }
                    Err(e) if is_bad_login(&e) => {}
                    Err(e) => return Err(connect_err(e)),
                }
            }
        };

        let features = ftp.feat().await.unwrap_or_default();
        let has = |name: &str| features.keys().any(|k| k.eq_ignore_ascii_case(name));
        let caps = Caps {
            mlsx: has("MLST"),
            mfmt: has("MFMT"),
        };
        if has("UTF8") {
            let _ = ftp
                .custom_command("OPTS UTF8 ON", &[Status::CommandOk])
                .await;
        }
        let initial_dir = match &profile.initial_path {
            Some(path) => path.clone(),
            None => ftp
                .pwd()
                .await
                .ok()
                .filter(|dir| dir.starts_with('/'))
                .unwrap_or_else(|| "/".to_owned()),
        };
        debug!(?caps, %initial_dir, "ftp session ready");

        Ok(Self {
            inner: Arc::new(Inner {
                params,
                caps,
                initial_dir,
                idle: Mutex::new(vec![ftp]),
                permits: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
                live: AtomicUsize::new(1),
                alive: AtomicBool::new(true),
            }),
        })
    }
}

impl Inner {
    async fn stat(self: &Arc<Self>, path: &str) -> Result<Metadata> {
        if path == "/" {
            return Ok(dir_metadata());
        }
        if self.caps.mlsx {
            let line = ftp_op!(self, |ftp| ftp.mlst(Some(path)).await).map_err(map_err)?;
            return ListParser::parse_mlst(&line)
                .map(|file| metadata(&file))
                .map_err(|e| RemoteError::Other(format!("unreadable MLST reply: {e}")));
        }
        // Without MLST the only source of attributes is the parent's listing.
        let (parent, name) = split(path);
        self.list(parent)
            .await?
            .into_iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.metadata)
            .ok_or(RemoteError::NotFound)
    }

    async fn list(self: &Arc<Self>, path: &str) -> Result<Vec<DirEntry>> {
        let mlsx = self.caps.mlsx;
        // CWD first, then list the working directory: passing a path to
        // LIST breaks on names with spaces on some servers.
        let lines = ftp_op!(self, |ftp| async {
            ftp.cwd(path).await?;
            if mlsx {
                ftp.mlsd(None).await
            } else {
                ftp.list(None).await
            }
        }
        .await)
        .map_err(map_err)?;

        Ok(lines
            .iter()
            .filter_map(|line| {
                let parsed = if mlsx {
                    ListParser::parse_mlsd(line)
                } else {
                    ListedFile::from_str(line)
                };
                // LIST output has non-entry lines such as "total 12".
                parsed.ok()
            })
            .filter(|file| !matches!(file.name(), "." | ".."))
            .map(|file| DirEntry {
                name: file.name().to_owned(),
                metadata: metadata(&file),
            })
            .collect())
    }

    /// What a failed command on `path` most likely meant, by looking at it.
    async fn explain(self: &Arc<Self>, path: &str, error: RemoteError) -> RemoteError {
        match error {
            RemoteError::NotFound | RemoteError::Other(_) => {}
            other => return other,
        }
        match self.stat(path).await {
            Err(RemoteError::NotFound) => RemoteError::NotFound,
            _ => error,
        }
    }

    /// Creates or empties a file.
    async fn upload_empty(self: &Arc<Self>, path: &str) -> Result<()> {
        ftp_op!(self, |ftp| async {
            let stream = ftp.put_with_stream(path).await?;
            stream.finish().await
        }
        .await)
        .map_err(map_err)
    }

    /// Starts streaming `path` from `offset`, on a connection of its own.
    /// `None` when the offset is at or past the end of the file.
    async fn start_reader(self: &Arc<Self>, path: &str, offset: u64) -> Result<Option<Reader>> {
        let mut retried = false;
        loop {
            let mut lease = self.lease(retried).await?;
            let started = async {
                let ftp = lease.ftp();
                ftp.resume_transfer(offset as usize).await?;
                ftp.retr_as_stream(path).await
            }
            .await;
            match started {
                Ok(stream) => {
                    return Ok(Some(Reader {
                        lease,
                        stream,
                        position: offset,
                    }));
                }
                Err(e) if is_dead(&e) && lease.reused && !retried => {
                    lease.discard();
                    retried = true;
                }
                Err(e) => {
                    if is_dead(&e) {
                        lease.discard();
                    }
                    drop(lease);
                    let error = map_err(e);
                    // Restarting past the end is an error on some servers.
                    if offset > 0
                        && !error.is_disconnect()
                        && self.stat(path).await.is_ok_and(|meta| offset >= meta.size)
                    {
                        return Ok(None);
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Replaces the remote file with the contents of `source`.
    async fn upload(self: &Arc<Self>, path: &str, source: &mut tokio::fs::File) -> Result<()> {
        let mut retried = false;
        loop {
            let mut lease = self.lease(retried).await?;
            let mut stream = match lease.ftp().put_with_stream(path).await {
                Ok(stream) => stream,
                Err(e) if is_dead(&e) && lease.reused && !retried => {
                    lease.discard();
                    retried = true;
                    continue;
                }
                Err(e) => {
                    if is_dead(&e) {
                        lease.discard();
                    }
                    return Err(map_err(e));
                }
            };

            let copied = async {
                source.seek(SeekFrom::Start(0)).await?;
                tokio::io::copy(source, &mut stream).await
            }
            .await;
            if let Err(e) = copied {
                // The stream is in an unknown state; so is its connection.
                drop(stream);
                lease.discard();
                return Err(RemoteError::Disconnected(format!("upload failed: {e}")));
            }
            return match stream.finish().await {
                Ok(()) => Ok(()),
                Err(e) => {
                    if is_dead(&e) {
                        lease.discard();
                    }
                    Err(map_err(e))
                }
            };
        }
    }
}

#[async_trait]
impl RemoteFs for FtpFs {
    fn initial_dir(&self) -> &str {
        &self.inner.initial_dir
    }

    fn is_connected(&self) -> bool {
        self.inner.alive.load(Ordering::SeqCst)
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        self.inner.stat(path).await
    }

    async fn list(&self, path: &str) -> Result<Vec<DirEntry>> {
        self.inner.list(path).await
    }

    async fn open(&self, path: &str, options: OpenOptions) -> Result<Box<dyn RemoteFile>> {
        let inner = &self.inner;
        let existing = match inner.stat(path).await {
            Ok(meta) => Some(meta),
            Err(RemoteError::NotFound) => None,
            Err(e) => return Err(e),
        };
        let creating = options.create || options.create_new;
        match &existing {
            Some(meta) if meta.is_dir() => return Err(RemoteError::IsADirectory),
            Some(_) if options.create_new => return Err(RemoteError::AlreadyExists),
            None if !creating => return Err(RemoteError::NotFound),
            _ => {}
        }

        // "Fresh" files start empty, so there is nothing to download before
        // the first write.
        let fresh = existing.is_none() || options.truncate;
        if fresh {
            inner.upload_empty(path).await?;
        }
        let spool = if fresh && options.write {
            Some(Spool::empty().await?)
        } else {
            None
        };
        Ok(Box::new(FtpFile {
            state: Arc::new(FileState {
                inner: inner.clone(),
                path: path.to_owned(),
                reader: tokio::sync::Mutex::new(None),
                spool: tokio::sync::Mutex::new(spool),
            }),
        }))
    }

    async fn create_dir(&self, path: &str) -> Result<()> {
        let inner = &self.inner;
        match ftp_op!(inner, |ftp| ftp.mkdir(path).await) {
            Ok(()) => Ok(()),
            Err(e) => Err(match map_err(e) {
                e @ (RemoteError::NotFound | RemoteError::Other(_))
                    if inner.stat(path).await.is_ok() =>
                {
                    drop(e);
                    RemoteError::AlreadyExists
                }
                e => e,
            }),
        }
    }

    async fn remove_dir(&self, path: &str) -> Result<()> {
        let inner = &self.inner;
        match ftp_op!(inner, |ftp| ftp.rmdir(path).await) {
            Ok(()) => Ok(()),
            Err(e) => Err(match map_err(e) {
                e @ (RemoteError::NotFound | RemoteError::Other(_)) => {
                    match inner.stat(path).await {
                        Ok(meta) if meta.is_dir() => RemoteError::DirectoryNotEmpty,
                        Ok(_) => RemoteError::NotADirectory,
                        Err(RemoteError::NotFound) => RemoteError::NotFound,
                        Err(_) => e,
                    }
                }
                e => e,
            }),
        }
    }

    async fn remove_file(&self, path: &str) -> Result<()> {
        let inner = &self.inner;
        match ftp_op!(inner, |ftp| ftp.rm(path).await) {
            Ok(()) => Ok(()),
            Err(e) => Err(match map_err(e) {
                e @ (RemoteError::NotFound | RemoteError::Other(_)) => {
                    match inner.stat(path).await {
                        Ok(meta) if meta.is_dir() => RemoteError::IsADirectory,
                        Err(RemoteError::NotFound) => RemoteError::NotFound,
                        _ => e,
                    }
                }
                e => e,
            }),
        }
    }

    async fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        let inner = &self.inner;
        // RNTO silently overwrites on most servers, so check first.
        if !replace && inner.stat(to).await.is_ok() {
            return Err(RemoteError::AlreadyExists);
        }
        match ftp_op!(inner, |ftp| ftp.rename(from, to).await) {
            Ok(()) => Ok(()),
            Err(e) => Err(inner.explain(from, map_err(e)).await),
        }
    }

    async fn set_attrs(&self, path: &str, attrs: SetAttrs) -> Result<()> {
        let inner = &self.inner;
        if let Some(size) = attrs.size {
            if size == 0 {
                inner.upload_empty(path).await?;
            } else {
                // No truncate command: rewrite the file at its new length.
                let file = self.open(path, OpenOptions::read_write()).await?;
                file.set_len(size).await?;
                file.close().await?;
            }
        }
        if let Some(time) = attrs.modified {
            if !inner.caps.mfmt {
                return Err(RemoteError::Unsupported);
            }
            let command = format!("MFMT {} {path}", mfmt_time(time));
            ftp_op!(inner, |ftp| ftp
                .custom_command(&command, &[Status::File])
                .await)
            .map_err(map_err)?;
        }
        if let Some(mode) = attrs.permissions {
            // Not standard; servers without it just refuse.
            let command = format!("CHMOD {:o} {path}", mode & 0o7777);
            if let Err(e) = ftp_op!(inner, |ftp| ftp.site(&command).await) {
                debug!("SITE CHMOD refused: {e}");
            }
        }
        Ok(())
    }

    async fn space(&self, _path: &str) -> Result<Option<Space>> {
        Ok(None) // FTP has no way to ask
    }

    async fn disconnect(&self) {
        self.inner.alive.store(false, Ordering::SeqCst);
        let idle: Vec<Ftp> = std::mem::take(&mut *self.inner.idle.lock().unwrap());
        self.inner.live.fetch_sub(idle.len(), Ordering::SeqCst);
        for mut ftp in idle {
            let _ = ftp.quit().await;
        }
    }
}

/// An in-progress download, positioned for the next sequential read.
struct Reader {
    lease: Lease,
    stream: Transfer,
    position: u64,
}

/// How much of an abandoned download is read out rather than cut off.
const DRAIN_LIMIT: u64 = 1024 * 1024;
const DRAIN_TIME: Duration = Duration::from_secs(2);

impl Reader {
    /// Drops the download and its connection, after a failure.
    fn discard(mut self) {
        self.lease.discard();
    }

    /// Ends a download that is no longer wanted.
    ///
    /// Cutting a transfer off leaves the control connection unusable:
    /// servers disagree on the replies to an abort, so the next command
    /// could read a stale one. If little is left, read it out instead and
    /// finish cleanly, which keeps the connection (logging in again is
    /// slow on many servers). Otherwise close the connection.
    async fn release(mut self) {
        let drained = tokio::time::timeout(DRAIN_TIME, async {
            let mut rest = (&mut self.stream).take(DRAIN_LIMIT + 1);
            tokio::io::copy(&mut rest, &mut tokio::io::sink()).await
        })
        .await;
        match drained {
            Ok(Ok(n)) if n <= DRAIN_LIMIT => {
                if self.stream.finish().await.is_err() {
                    self.lease.discard();
                }
            }
            _ => self.lease.discard(),
        }
    }
}

/// Local copy of a file being written.
struct Spool {
    file: tokio::fs::File,
    /// Holds changes not yet uploaded.
    dirty: bool,
}

impl Spool {
    async fn empty() -> Result<Self> {
        let file = tokio::task::spawn_blocking(tempfile::tempfile)
            .await
            .map_err(|e| RemoteError::Other(e.to_string()))?
            .map_err(|e| RemoteError::Other(format!("could not create a temporary file: {e}")))?;
        Ok(Self {
            file: tokio::fs::File::from_std(file),
            dirty: false,
        })
    }
}

fn spool_err(e: std::io::Error) -> RemoteError {
    RemoteError::Other(format!("temporary file: {e}"))
}

struct FileState {
    inner: Arc<Inner>,
    path: String,
    reader: tokio::sync::Mutex<Option<Reader>>,
    spool: tokio::sync::Mutex<Option<Spool>>,
}

struct FtpFile {
    state: Arc<FileState>,
}

impl FileState {
    /// The spool, created on first use with the file's current contents.
    async fn spool<'a>(
        &self,
        slot: &'a mut Option<Spool>,
        download: bool,
    ) -> Result<&'a mut Spool> {
        if slot.is_none() {
            let mut spool = Spool::empty().await?;
            if download {
                // Stop any streaming read: from now on the spool is the file.
                if let Some(reader) = self.reader.lock().await.take() {
                    reader.release().await;
                }
                if let Some(mut reader) = self.inner.start_reader(&self.path, 0).await? {
                    let copied = tokio::io::copy(&mut reader.stream, &mut spool.file).await;
                    match copied {
                        Ok(_) => {
                            if reader.stream.finish().await.is_err() {
                                reader.lease.discard();
                            }
                        }
                        Err(e) => {
                            reader.discard();
                            return Err(RemoteError::Disconnected(format!("download failed: {e}")));
                        }
                    }
                }
            }
            *slot = Some(spool);
        }
        Ok(slot.as_mut().expect("spool was just created"))
    }

    async fn flush(&self) -> Result<()> {
        let mut slot = self.spool.lock().await;
        if let Some(spool) = slot.as_mut()
            && spool.dirty
        {
            self.inner.upload(&self.path, &mut spool.file).await?;
            spool.dirty = false;
        }
        Ok(())
    }

    async fn read_stream(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut slot = self.reader.lock().await;
        // Keep the current download only if this read continues it.
        if slot.as_ref().is_some_and(|r| r.position != offset)
            && let Some(reader) = slot.take()
        {
            reader.release().await;
        }
        if slot.is_none() {
            match self.inner.start_reader(&self.path, offset).await? {
                Some(reader) => *slot = Some(reader),
                None => return Ok(Vec::new()),
            }
        }
        let reader = slot.as_mut().expect("reader was just started");

        let mut buf = vec![0u8; len];
        let mut filled = 0;
        let mut eof = false;
        while filled < len {
            match reader.stream.read(&mut buf[filled..]).await {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => filled += n,
                Err(e) => {
                    if let Some(reader) = slot.take() {
                        reader.discard();
                    }
                    return Err(RemoteError::Disconnected(format!("download failed: {e}")));
                }
            }
        }
        reader.position += filled as u64;
        buf.truncate(filled);

        if eof && let Some(mut reader) = slot.take() {
            // A complete transfer ends cleanly and frees its connection.
            if reader.stream.finish().await.is_err() {
                reader.lease.discard();
            }
        }
        Ok(buf)
    }
}

#[async_trait]
impl RemoteFile for FtpFile {
    async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let state = &self.state;
        {
            let mut slot = state.spool.lock().await;
            if let Some(spool) = slot.as_mut() {
                spool
                    .file
                    .seek(SeekFrom::Start(offset))
                    .await
                    .map_err(spool_err)?;
                let mut buf = Vec::with_capacity(len);
                (&mut spool.file)
                    .take(len as u64)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(spool_err)?;
                return Ok(buf);
            }
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        state.read_stream(offset, len).await
    }

    async fn write_at(&self, offset: u64, data: &[u8]) -> Result<()> {
        let state = &self.state;
        let mut slot = state.spool.lock().await;
        let spool = state.spool(&mut slot, true).await?;
        spool
            .file
            .seek(SeekFrom::Start(offset))
            .await
            .map_err(spool_err)?;
        spool.file.write_all(data).await.map_err(spool_err)?;
        spool.dirty = true;
        Ok(())
    }

    async fn stat(&self) -> Result<Metadata> {
        let state = &self.state;
        {
            let mut slot = state.spool.lock().await;
            if let Some(spool) = slot.as_mut() {
                spool.file.flush().await.map_err(spool_err)?;
                let size = spool.file.metadata().await.map_err(spool_err)?.len();
                return Ok(Metadata {
                    kind: FileKind::File,
                    size,
                    modified: Some(SystemTime::now()),
                    accessed: None,
                    permissions: None,
                });
            }
        }
        state.inner.stat(&state.path).await
    }

    async fn set_len(&self, len: u64) -> Result<()> {
        let state = &self.state;
        let mut slot = state.spool.lock().await;
        // Truncating to nothing needs none of the old contents.
        let spool = state.spool(&mut slot, len > 0).await?;
        spool.file.flush().await.map_err(spool_err)?;
        spool.file.set_len(len).await.map_err(spool_err)?;
        spool.dirty = true;
        Ok(())
    }

    async fn sync(&self) -> Result<()> {
        self.state.flush().await
    }

    async fn close(&self) -> Result<()> {
        let state = &self.state;
        if let Some(reader) = state.reader.lock().await.take() {
            reader.release().await;
        }
        state.flush().await
    }
}

impl Drop for FtpFile {
    fn drop(&mut self) {
        // Dropped without close(): the spool may hold data that exists
        // nowhere else, so upload it in the background.
        let dirty = match self.state.spool.try_lock() {
            Ok(slot) => slot.as_ref().is_some_and(|spool| spool.dirty),
            Err(_) => true,
        };
        if !dirty {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let state = self.state.clone();
                runtime.spawn(async move {
                    if let Err(e) = state.flush().await {
                        warn!(path = %state.path, "upload on drop failed: {e}");
                    }
                });
            }
            Err(_) => warn!(path = %self.state.path, "unsaved changes dropped outside a runtime"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mfmt_time_formats_utc() {
        let at = |secs| mfmt_time(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(at(0), "19700101000000");
        assert_eq!(at(1_600_000_000), "20200913122640");
        assert_eq!(at(951_782_400), "20000229000000"); // leap day
        assert_eq!(at(1_709_251_199), "20240229235959");
    }

    #[test]
    fn split_paths() {
        assert_eq!(split("/a"), ("/", "a"));
        assert_eq!(split("/a/b c"), ("/a", "b c"));
        assert_eq!(split("name"), ("/", "name"));
    }
}
