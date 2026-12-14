//! `sftp-folders ssh`: an interactive SSH session with the settings of an
//! SFTP connection, through the system's OpenSSH client.
//!
//! Started from the file manager ("SSH here"), it opens a terminal window
//! that runs this same command again in the terminal; the session starts in
//! the remote directory of the folder that was clicked.
//!
//! OpenSSH asks for the password itself: the one in the keychain is not
//! handed over, as OpenSSH has no safe way to take it.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use sf_config::{Profile, Protocol, SftpAuth};

/// OpenSSH's exit status for its own errors (as opposed to the remote
/// shell's status).
const SSH_FAILED: i32 = 255;

/// The connection a folder of the mounted drive belongs to, and the folder's
/// path below the connection's root: `S:\Work\a\b` gives `("Work", ["a", "b"])`.
pub fn locate(path: &Path, mount_point: &str) -> Option<(String, Vec<String>)> {
    let sep = std::path::MAIN_SEPARATOR;
    let path = path.to_str()?;
    #[cfg(windows)]
    let path = path.replace('/', "\\");
    let mount = mount_point.trim_end_matches(sep);
    let head = path.get(..mount.len())?;
    let same = if cfg!(windows) {
        head.eq_ignore_ascii_case(mount)
    } else {
        head == mount
    };
    let rest = path[mount.len()..].strip_prefix(sep)?;
    if !same {
        return None;
    }
    let mut parts = rest
        .split(sep)
        .filter(|part| !part.is_empty())
        .map(str::to_owned);
    let name = parts.next()?;
    Some((name, parts.collect()))
}

/// The remote directory for `below` (folders under the connection's root),
/// or `None` for the server's default directory.
pub fn remote_dir(profile: &Profile, below: &[String]) -> Option<String> {
    let base = profile.initial_path.as_deref();
    if below.is_empty() {
        return base.map(str::to_owned);
    }
    let rest = below.join("/");
    Some(match base {
        Some(base) => format!("{}/{rest}", base.trim_end_matches('/')),
        // Relative to the login directory, which is where the folder opens.
        None => rest,
    })
}

/// Quotes a string for a POSIX shell.
fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Quotes a path for an OpenSSH option value, which splits on spaces and
/// treats backslashes as escapes.
fn ssh_option_path(path: &Path) -> String {
    let text = path.display().to_string();
    #[cfg(windows)]
    let text = text.replace('\\', "/");
    format!("\"{}\"", text.replace('"', "\\\""))
}

/// The OpenSSH client: on Windows the one that comes with the system, not
/// whatever `ssh` is first on the PATH (Git's, for example, wants Unix paths).
fn ssh_program() -> PathBuf {
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        let system = Path::new(&root).join(r"System32\OpenSSH\ssh.exe");
        if system.is_file() {
            return system;
        }
    }
    PathBuf::from("ssh")
}

/// The arguments for `ssh`, without the program.
pub fn ssh_args(profile: &Profile, dir: Option<&str>, known_hosts: &Path) -> Vec<String> {
    let mut args = vec![
        "-p".to_owned(),
        profile.effective_port().to_string(),
        "-l".to_owned(),
        profile.username.clone(),
    ];
    if let SftpAuth::PublicKey { key_path } = &profile.sftp.auth {
        args.extend(["-i".to_owned(), key_path.display().to_string()]);
    }
    // Hosts already trusted in the drive are trusted here too. New ones go
    // to the first file, the user's own, as OpenSSH would do by itself.
    let mut files = vec!["\"~/.ssh/known_hosts\"".to_owned()];
    if known_hosts.is_file() {
        files.push(ssh_option_path(known_hosts));
    }
    args.extend([
        "-o".to_owned(),
        format!("UserKnownHostsFile={}", files.join(" ")),
    ]);
    if let Some(dir) = dir {
        // A terminal is needed for a remote command to be interactive. If
        // the directory is gone, say so and stay in the login directory.
        args.push("-t".to_owned());
        args.push("--".to_owned());
        args.push(profile.host.clone());
        args.push(format!(
            "cd {} || echo 'Staying in the login directory.'; exec \"${{SHELL:-/bin/sh}}\" -l",
            sh_quote(dir)
        ));
    } else {
        args.push("--".to_owned());
        args.push(profile.host.clone());
    }
    args
}

pub fn check(profile: &Profile) -> Result<()> {
    if profile.protocol != Protocol::Sftp {
        bail!(
            "{:?} is an FTP connection; SSH is only available for SFTP connections",
            profile.name
        );
    }
    Ok(())
}

/// Runs the session in this terminal and returns OpenSSH's exit status.
pub fn run_here(profile: &Profile, dir: Option<&str>, known_hosts: &Path) -> Result<i32> {
    check(profile)?;
    let program = ssh_program();
    let status = Command::new(&program)
        .args(ssh_args(profile, dir, known_hosts))
        .status()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!(
                    "the OpenSSH client (ssh) was not found; {}",
                    if cfg!(windows) {
                        "add it in Settings > System > Optional features > OpenSSH Client"
                    } else {
                        "install the openssh-client package"
                    }
                )
            } else {
                anyhow::Error::new(e).context(format!("starting {}", program.display()))
            }
        })?;
    Ok(status.code().unwrap_or(SSH_FAILED))
}

/// Whether an exit status means the session failed to start, so that a
/// window opened for it should stay open for the error to be read.
pub fn failed(code: i32) -> bool {
    code == SSH_FAILED
}

/// The executable with a console: the terminal window runs it.
fn console_exe() -> std::io::Result<PathBuf> {
    let current = std::env::current_exe()?;
    let name = if cfg!(windows) {
        "sftp-folders.exe"
    } else {
        "sftp-folders"
    };
    let console = current.with_file_name(name);
    Ok(if console.is_file() { console } else { current })
}

/// Opens a terminal window that runs `sftp-folders <args>`.
pub fn open_window(config: &Path, args: &[String]) -> Result<()> {
    check_window_support()?;
    let exe = console_exe()?;
    let mut command_line = vec![
        exe.display().to_string(),
        "--config".to_owned(),
        config.display().to_string(),
    ];
    command_line.extend(args.iter().cloned());
    spawn_terminal(&command_line)
}

fn check_window_support() -> Result<()> {
    if cfg!(any(windows, target_os = "linux")) {
        Ok(())
    } else {
        bail!(
            "opening a terminal window is not supported here; run `sftp-folders ssh NAME` in a terminal"
        )
    }
}

/// In the window opened by [`open_window`], makes standard input and output
/// this process's own console. Started from a windowless process, the
/// standard handles are that process's, which lead nowhere.
#[cfg(windows)]
pub fn use_own_console() {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{
        STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let open = |name: &str| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .ok()
            .map(IntoRawHandle::into_raw_handle)
    };
    // SAFETY: the handles are freshly opened and deliberately never closed.
    unsafe {
        if let Some(input) = open("CONIN$") {
            SetStdHandle(STD_INPUT_HANDLE, input);
        }
        if let Some(output) = open("CONOUT$") {
            SetStdHandle(STD_OUTPUT_HANDLE, output);
            SetStdHandle(STD_ERROR_HANDLE, output);
        }
    }
}

#[cfg(not(windows))]
pub fn use_own_console() {}

#[cfg(windows)]
fn spawn_terminal(command_line: &[String]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    // A new console; Windows opens it in the default terminal application.
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    Command::new(&command_line[0])
        .args(&command_line[1..])
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .context("opening a terminal window")?;
    Ok(())
}

#[cfg(not(windows))]
fn spawn_terminal(command_line: &[String]) -> Result<()> {
    // The user's choice first, then the Debian alternative, then the
    // terminals of the common desktops.
    let mut candidates: Vec<(String, Vec<&str>)> = Vec::new();
    if let Ok(terminal) = std::env::var("TERMINAL")
        && !terminal.is_empty()
    {
        candidates.push((terminal, vec!["-e"]));
    }
    for (program, before) in [
        ("x-terminal-emulator", vec!["-e"]),
        ("gnome-terminal", vec!["--"]),
        ("konsole", vec!["-e"]),
        ("xfce4-terminal", vec!["-x"]),
        ("kitty", vec![]),
        ("alacritty", vec!["-e"]),
        ("xterm", vec!["-e"]),
    ] {
        candidates.push((program.to_owned(), before));
    }
    for (program, before) in candidates {
        match Command::new(&program)
            .args(before)
            .args(command_line)
            .spawn()
        {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("starting {program}")),
        }
    }
    bail!("no terminal program was found; set the TERMINAL environment variable to one")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> Profile {
        let mut p = Profile::new("Work", Protocol::Sftp, "example.com");
        p.username = "me".into();
        p
    }

    #[cfg(windows)]
    #[test]
    fn locates_folders_in_the_drive() {
        assert_eq!(
            locate(Path::new(r"S:\Work"), "S:"),
            Some(("Work".into(), vec![]))
        );
        assert_eq!(
            locate(Path::new(r"s:\Work\a b\c\"), "S:"),
            Some(("Work".into(), vec!["a b".into(), "c".into()]))
        );
        assert_eq!(locate(Path::new(r"S:\"), "S:"), None);
        assert_eq!(locate(Path::new(r"T:\Work"), "S:"), None);
        assert_eq!(locate(Path::new(r"C:\Users"), "S:"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn locates_folders_in_the_drive() {
        let mount = "/home/me/SFTP Folders";
        assert_eq!(
            locate(Path::new("/home/me/SFTP Folders/Work/a"), mount),
            Some(("Work".into(), vec!["a".into()]))
        );
        assert_eq!(locate(Path::new("/home/me/SFTP Folders"), mount), None);
        assert_eq!(
            locate(Path::new("/home/me/SFTP FoldersX/Work"), mount),
            None
        );
    }

    #[test]
    fn remote_directories() {
        let mut p = profile();
        assert_eq!(remote_dir(&p, &[]), None);
        assert_eq!(
            remote_dir(&p, &["a".into(), "b".into()]).as_deref(),
            Some("a/b")
        );
        p.initial_path = Some("/srv/".into());
        assert_eq!(remote_dir(&p, &[]).as_deref(), Some("/srv/"));
        assert_eq!(remote_dir(&p, &["a".into()]).as_deref(), Some("/srv/a"));
    }

    #[test]
    fn ssh_arguments() {
        let mut p = profile();
        p.port = Some(2222);
        p.sftp.auth = SftpAuth::PublicKey {
            key_path: "id_ed25519".into(),
        };
        let args = ssh_args(&p, Some("/srv/it's"), Path::new("/nonexistent/known_hosts"));
        assert_eq!(&args[..6], ["-p", "2222", "-l", "me", "-i", "id_ed25519"]);
        assert_eq!(
            args[6..8],
            ["-o", "UserKnownHostsFile=\"~/.ssh/known_hosts\""]
        );
        assert_eq!(args[8..11], ["-t", "--", "example.com"]);
        assert!(
            args[11].starts_with(r"cd '/srv/it'\''s' ||"),
            "{}",
            args[11]
        );

        let plain = ssh_args(&profile(), None, Path::new("/nonexistent"));
        assert_eq!(plain[plain.len() - 2..], ["--", "example.com"]);
    }

    #[test]
    fn ftp_is_refused() {
        let p = Profile::new("Pub", Protocol::Ftp, "ftp.example.com");
        assert!(check(&p).is_err());
    }
}
