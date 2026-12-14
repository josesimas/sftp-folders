//! The `sftp-folders` program: command line, dialogs and the mounted drive.
//! Shared by the console executable and the windowless one.

mod autostart;
mod console;
mod explorer;
mod parent;
mod run_state;
mod setup;
mod shell;
mod ssh;
#[cfg(windows)]
mod tray;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use sf_config::{ConfigStore, FtpSecurity, Profile, Protocol, SftpAuth};

/// An FTP/SFTP client that behaves like a hard drive.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Use this configuration file instead of the per-user default.
    #[arg(long, global = true, env = "SFTP_FOLDERS_CONFIG", value_name = "FILE")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add a connection; it becomes a folder in the drive root.
    Add(AddArgs),
    /// List the configured connections.
    List,
    /// Remove a connection.
    Remove {
        /// Folder name of the connection.
        name: String,
    },
    /// Rename a connection.
    Rename { old: String, new: String },
    /// Store a connection's password (or key passphrase) in the OS keychain.
    Password {
        /// Folder name of the connection.
        name: String,
        /// Read the secret from standard input instead of prompting.
        #[arg(long)]
        stdin: bool,
        /// Remove the stored secret instead of setting one.
        #[arg(long, conflicts_with = "stdin")]
        forget: bool,
    },
    /// Set up a new connection in a window.
    New {
        /// Folder name to start from.
        name: Option<String>,
    },
    /// Change a connection's settings in a window.
    Edit {
        /// Folder name of the connection.
        #[arg(required_unless_present = "path")]
        name: Option<String>,
        /// The connection's folder in the mounted drive, e.g. `S:\Work`.
        /// This is how the file manager's context menu calls it.
        #[arg(long, conflicts_with = "name")]
        path: Option<PathBuf>,
    },
    /// Open an SSH session with an SFTP connection's settings.
    Ssh {
        /// Folder name of the connection.
        #[arg(required_unless_present = "path")]
        name: Option<String>,
        /// A folder in the mounted drive, e.g. `S:\Work\www`: the session
        /// starts in the matching remote directory. This is how the file
        /// manager's "SSH here" calls it.
        #[arg(long, conflicts_with = "name")]
        path: Option<PathBuf>,
        /// Open the session in a new terminal window.
        #[arg(long)]
        window: bool,
        /// Wait for Enter before ending when the session could not start,
        /// so that a window opened for it shows the error.
        #[arg(long, hide = true)]
        keep_open: bool,
    },
    /// Go up from a folder of the mounted drive. In a connection's own
    /// folder this moves its starting directory up one level on the server.
    /// This is how the file manager's "Go to parent" calls it.
    Parent {
        /// The folder, e.g. `S:\Work\www`.
        #[arg(long)]
        path: PathBuf,
    },
    /// Mount the drive and serve it until Ctrl-C or `unmount`.
    Mount(MountArgs),
    /// Unmount the drive mounted by another `sftp-folders mount`.
    Unmount,
    /// Show whether the drive is mounted and whether it starts at login.
    Status,
    /// Mount the drive automatically when you log in.
    Autostart {
        #[arg(value_enum)]
        switch: Switch,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Args)]
struct MountArgs {
    /// Where to mount. On Windows a drive letter such as S: (default: the
    /// last free letter); elsewhere a directory (default: ~/SFTP Folders).
    #[arg(long, visible_alias = "mount-point", value_name = "WHERE")]
    drive: Option<String>,

    /// Name shown for the drive.
    #[arg(long, default_value = "SFTP Folders")]
    label: String,

    /// Ask for passwords in this console instead of in windows. Folders
    /// created in the drive's root are then refused: there is nothing to
    /// ask the connection details with.
    #[arg(long)]
    console: bool,

    /// Show an icon in the notification area, with a menu to open the
    /// drive, add a connection, and quit. Windows only for now.
    #[arg(long, conflicts_with = "console")]
    tray: bool,

    /// Log every filesystem and connection event.
    #[arg(long, short)]
    verbose: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum ProtocolArg {
    Sftp,
    Ftp,
}

#[derive(Clone, Copy, ValueEnum)]
enum AuthArg {
    Password,
    Key,
    Agent,
    Interactive,
}

#[derive(Clone, Copy, ValueEnum)]
enum FtpSecurityArg {
    None,
    Explicit,
    Implicit,
}

#[derive(Args)]
struct AddArgs {
    /// Folder name shown in the drive root.
    name: String,

    #[arg(long, value_enum, default_value = "sftp")]
    protocol: ProtocolArg,

    /// Hostname or IP address of the server.
    #[arg(long)]
    host: String,

    /// Port; defaults to 22 for SFTP, 21 for FTP and 990 for implicit FTPS.
    #[arg(long)]
    port: Option<u16>,

    /// Login name. May be omitted for anonymous FTP.
    #[arg(long, short, default_value = "")]
    user: String,

    /// Remote directory the folder opens in.
    #[arg(long, value_name = "PATH")]
    initial_path: Option<String>,

    /// SFTP authentication method.
    #[arg(long, value_enum, default_value = "password")]
    auth: AuthArg,

    /// Private key file for `--auth key`.
    #[arg(long, value_name = "FILE", required_if_eq("auth", "key"))]
    key: Option<PathBuf>,

    /// FTP transport security.
    #[arg(long, value_enum, default_value = "none")]
    ftp_security: FtpSecurityArg,

    /// Use active instead of passive mode for FTP data connections.
    #[arg(long)]
    ftp_active: bool,

    /// Accept FTPS certificates that fail verification.
    #[arg(long)]
    accept_invalid_certs: bool,

    /// Ask for the password every time instead of saving it in the keychain.
    #[arg(long)]
    no_save_secret: bool,
}

impl AddArgs {
    fn into_profile(self) -> Profile {
        let protocol = match self.protocol {
            ProtocolArg::Sftp => Protocol::Sftp,
            ProtocolArg::Ftp => Protocol::Ftp,
        };
        let mut profile = Profile::new(self.name, protocol, self.host);
        profile.port = self.port;
        profile.username = self.user;
        profile.initial_path = self.initial_path;
        profile.save_secret = !self.no_save_secret;
        profile.sftp.auth = match self.auth {
            AuthArg::Password => SftpAuth::Password,
            AuthArg::Key => SftpAuth::PublicKey {
                key_path: self.key.unwrap_or_default(),
            },
            AuthArg::Agent => SftpAuth::Agent,
            AuthArg::Interactive => SftpAuth::KeyboardInteractive,
        };
        profile.ftp.security = match self.ftp_security {
            FtpSecurityArg::None => FtpSecurity::None,
            FtpSecurityArg::Explicit => FtpSecurity::Explicit,
            FtpSecurityArg::Implicit => FtpSecurity::Implicit,
        };
        profile.ftp.passive = !self.ftp_active;
        profile.ftp.accept_invalid_certs = self.accept_invalid_certs;
        profile
    }
}

pub fn run() -> Result<()> {
    // A dialog child process: see `sf_ui`.
    if std::env::args().nth(1).as_deref() == Some(sf_ui::DIALOG_ARG) {
        return sf_ui::serve().context("showing a dialog");
    }

    let cli = Cli::parse();
    let path = match cli.config {
        Some(path) => path,
        None => ConfigStore::default_path()?,
    };
    let mut store = ConfigStore::load(&path)
        .with_context(|| format!("loading configuration from {}", path.display()))?;

    match cli.command {
        Command::Add(args) => {
            let profile = args.into_profile();
            let name = profile.name.clone();
            store.add(profile)?;
            store.save()?;
            println!("Added {name:?}.");
        }
        Command::List => list(&store),
        Command::Remove { name } => {
            let removed = store.remove(&name)?;
            store.save()?;
            // Leave nothing behind in the keychain.
            {
                use sf_config::SecretStore;
                let _ = sf_config::KeyringSecretStore::new().delete_all(&removed.id);
            }
            println!("Removed {:?}.", removed.name);
        }
        Command::Rename { old, new } => {
            if old == new {
                bail!("the new name is the same as the old one");
            }
            store.rename(&old, &new)?;
            store.save()?;
            println!("Renamed {old:?} to {new:?}.");
        }
        Command::Password {
            name,
            stdin,
            forget,
        } => {
            let profile = store
                .get(&name)
                .with_context(|| format!("no connection named {name:?}"))?;
            set_password(profile, stdin, forget)?;
        }
        Command::New { name } => setup::new_connection(&store, name)?,
        Command::Edit { name, path } => {
            // From a path, the connection is the folder's name.
            let name = match (&name, &path) {
                (Some(name), _) => name.clone(),
                (None, Some(path)) => path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .with_context(|| format!("{} is not a connection folder", path.display()))?
                    .to_owned(),
                (None, None) => unreachable!("clap requires one of them"),
            };
            setup::edit_connection(&store, &name)?;
            // Renamed or deleted: have the file manager look again.
            if let Some(root) = path.as_deref().and_then(Path::parent) {
                sf_mount::notify_folder_changed(&root.display().to_string());
            }
        }
        Command::Ssh {
            name,
            path: folder,
            window,
            keep_open,
        } => ssh_session(&store, &path, name, folder, window, keep_open)?,
        Command::Parent { path: folder } => parent::go_to_parent(&store, &path, &folder)?,
        Command::Mount(args) => mount(store, &path, args)?,
        Command::Unmount => run_state::unmount(&path)?,
        Command::Status => {
            match run_state::mounted_at(&path) {
                Some(mount_point) => println!("Mounted at {mount_point}."),
                None => println!("Not mounted."),
            }
            match autostart::command() {
                Some(command) => println!("Starts at login: {command}"),
                None => println!("Does not start at login."),
            }
        }
        Command::Autostart { switch } => match switch {
            Switch::On => {
                autostart::enable(&path)?;
                println!("The drive will be mounted when you log in.");
            }
            Switch::Off => {
                autostart::disable()?;
                println!("The drive will no longer be mounted when you log in.");
            }
        },
    }
    Ok(())
}

/// `sftp-folders ssh`.
fn ssh_session(
    store: &ConfigStore,
    config_path: &Path,
    name: Option<String>,
    folder: Option<PathBuf>,
    window: bool,
    keep_open: bool,
) -> Result<()> {
    let resolve = || -> Result<(Profile, Option<String>)> {
        let (name, below) = match (&name, &folder) {
            (Some(name), _) => (name.clone(), Vec::new()),
            (None, Some(folder)) => {
                let mount_point =
                    run_state::mounted_at(config_path).context("the drive is not mounted")?;
                ssh::locate(folder, &mount_point).with_context(|| {
                    format!(
                        "{} is not a folder of the drive at {mount_point}",
                        folder.display()
                    )
                })?
            }
            (None, None) => unreachable!("clap requires one of them"),
        };
        let profile = store
            .get(&name)
            .with_context(|| format!("no connection named {name:?}"))?
            .clone();
        ssh::check(&profile)?;
        let dir = ssh::remote_dir(&profile, &below);
        Ok((profile, dir))
    };

    if window {
        // Checked here so that a mistake is shown at once, not in a terminal.
        resolve()?;
        let mut args = vec!["ssh".to_owned()];
        match (name, folder) {
            (Some(name), _) => args.push(name),
            (None, Some(folder)) => {
                args.extend(["--path".to_owned(), folder.display().to_string()])
            }
            (None, None) => unreachable!("clap requires one of them"),
        }
        args.push("--keep-open".to_owned());
        return ssh::open_window(config_path, &args);
    }

    if keep_open {
        ssh::use_own_console();
    }
    let wait_for_enter = || {
        eprintln!("Press Enter to close this window.");
        let _ = std::io::stdin().read_line(&mut String::new());
    };
    let known_hosts = config_path.with_file_name("known_hosts");
    let code = match resolve()
        .and_then(|(profile, dir)| ssh::run_here(&profile, dir.as_deref(), &known_hosts))
    {
        Ok(code) => code,
        Err(e) if keep_open => {
            eprintln!("Error: {e:#}");
            wait_for_enter();
            std::process::exit(1);
        }
        Err(e) => return Err(e),
    };
    if keep_open && ssh::failed(code) {
        wait_for_enter();
    }
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn set_password(profile: &Profile, stdin: bool, forget: bool) -> Result<()> {
    use sf_config::SecretStore;

    let secrets = sf_config::KeyringSecretStore::new();
    let Some(kind) = setup::secret_kind(profile) else {
        bail!(
            "{:?} does not sign in with a password or passphrase",
            profile.name
        );
    };
    if forget {
        secrets.delete(&profile.id, kind)?;
        println!("Forgot the {} of {:?}.", kind.as_str(), profile.name);
        return Ok(());
    }
    let secret = if stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        rpassword::prompt_password(format!("{} for {:?}: ", kind.as_str(), profile.name))?
    };
    if secret.is_empty() {
        bail!("nothing entered; the stored {} is unchanged", kind.as_str());
    }
    secrets.set(&profile.id, kind, &secret)?;
    println!(
        "Saved the {} of {:?} in the keychain.",
        kind.as_str(),
        profile.name
    );
    Ok(())
}

fn mount(store: ConfigStore, config_path: &Path, args: MountArgs) -> Result<()> {
    if args.tray && !cfg!(windows) {
        bail!("--tray is only available on Windows for now");
    }
    run_state::RunState::check_free(config_path)?;
    let level = if args.verbose { "debug" } else { "info" };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("SFTP_FOLDERS_LOG").unwrap_or_else(|_| {
                format!("warn,suppaftp=error,fuser=error,sf_core={level},sf_remote={level},sf_mount={level}")
                    .into()
            }),
        )
        .init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;

    let secrets: Arc<dyn sf_config::SecretStore> = Arc::new(sf_config::KeyringSecretStore::new());
    let prompter: Arc<dyn sf_remote::Prompter> = if args.console {
        Arc::new(console::ConsolePrompter::default())
    } else {
        Arc::new(sf_ui::DialogPrompter)
    };
    let connector = sf_core::RemoteConnector(sf_remote::ConnectContext {
        secrets: secrets.clone(),
        prompter,
        known_hosts: config_path.with_file_name("known_hosts"),
    });
    let vfs = sf_core::Vfs::new(store, Arc::new(connector));
    if !args.console {
        vfs.set_setup(Arc::new(setup::DialogSetup { secrets }));
    }

    let mounted = sf_mount::mount(
        vfs.clone(),
        runtime.handle().clone(),
        sf_mount::MountOptions {
            mount_point: args.drive,
            volume_label: args.label,
        },
    )?;
    let mount_point = mounted.mount_point().to_owned();
    {
        let mount_point = mount_point.clone();
        vfs.set_root_listener(move || sf_mount::notify_folder_changed(&mount_point));
    }
    if let Err(e) = shell::register(&mount_point, config_path) {
        tracing::warn!("could not add the context menu entry: {e}");
    }
    let state = run_state::RunState::create(config_path, &mount_point)?;
    {
        // Where each connection started, for "Go to parent".
        let config_path = config_path.to_owned();
        let dirs = std::sync::Mutex::new(std::collections::BTreeMap::new());
        vfs.set_connect_listener(move |profile, dir| {
            let mut dirs = dirs.lock().unwrap();
            dirs.insert(profile.id.clone(), dir.to_owned());
            if let Err(e) = run_state::write_start_dirs(&config_path, dirs.iter()) {
                tracing::warn!("could not record the connection's directory: {e}");
            }
        });
    }
    println!("Mounted at {mount_point}  (Ctrl-C to unmount)");

    // Three ways to stop: Ctrl-C, `sftp-folders unmount`, the tray menu.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = stop.clone();
        runtime.spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                stop.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
    }
    let stopping = || stop.load(std::sync::atomic::Ordering::SeqCst) || state.stop_requested();
    if args.tray {
        #[cfg(windows)]
        {
            // The tray loop owns this thread; watch for `unmount` on another.
            let watcher = {
                let stop = stop.clone();
                let stop_file = config_path.with_file_name("mount.stop");
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                        if stop_file.exists() {
                            stop.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                })
            };
            let open_drive = || {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(format!("{mount_point}\\"))
                    .spawn();
            };
            let new_connection = || {
                let spawned = std::env::current_exe().and_then(|exe| {
                    std::process::Command::new(exe)
                        .arg("--config")
                        .arg(config_path)
                        .arg("new")
                        .spawn()
                });
                if let Err(e) = spawned {
                    tracing::warn!("could not open the connection wizard: {e}");
                }
            };
            if let Err(e) = tray::run(&mount_point, &stop, open_drive, new_connection) {
                // No icon (the shell may not be up yet at login): keep the
                // drive mounted anyway; `unmount` still works.
                tracing::warn!("{e:#}");
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
            let _ = watcher.join();
        }
    } else {
        while !stopping() {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
    println!("Unmounting...");
    let _ = shell::unregister();
    drop(mounted);
    runtime.block_on(vfs.disconnect_all());
    drop(state); // only now may `unmount` report success
    Ok(())
}

fn list(store: &ConfigStore) {
    if store.profiles().is_empty() {
        println!("No connections configured. Add one with `sftp-folders add`.");
        return;
    }
    let width = store
        .profiles()
        .iter()
        .map(|p| p.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(4);
    println!("{:<width$}  URL", "NAME");
    for p in store.profiles() {
        let user = if p.username.is_empty() {
            String::new()
        } else {
            format!("{}@", p.username)
        };
        let path = p.initial_path.as_deref().unwrap_or("");
        println!(
            "{:<width$}  {}://{user}{}:{}{path}",
            p.name,
            p.protocol,
            p.host,
            p.effective_port(),
        );
    }
}
