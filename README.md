# sftp-folders
An FTP/SFTP client that behaves like a hard-drive.

An SFTP/FTP client that appears in Windows Explorer as a drive where it´s root folders are ftp or sftp servers. In MacOS' finder it is a volume also with folders as remote servers. Same for Linux.

 - Creating a new folder opens a wizard to configure the new connection. The configuration can later be edited by right-click->Properties and the Mac equivalent.
 - Double clicking a folder establishes the connection asking for the password if required
 - Supports all common types of authentications and FTP/SFTP settings

## Status

| Platform | State |
| --- | --- |
| Windows 10/11 | Working: drive, wizard, password and host-key dialogs, context menu, tray icon, start at login, MSI. |
| Linux | Working: FUSE mount, dialogs, start at login, `.deb`. The file-manager menu entries (GNOME Files, Dolphin) are written but have not been tried in those file managers. |
| macOS | Not done. The FUSE code is shared with Linux and should work with macFUSE, but it has never been built or run on a Mac, and there is no Finder integration. |

## Requirements

- **Windows:** [WinFsp](https://winfsp.dev) (`winget install WinFsp.WinFsp`).
- **Linux:** FUSE 3 (`fuse3` package).

## Using it

```
sftp-folders mount            # Windows: next free drive letter. Linux: ~/SFTP Folders
sftp-folders mount --drive S: # or --mount-point /some/dir
sftp-folders unmount
sftp-folders status
sftp-folders autostart on     # mount at login (off to undo)
```

In the mounted drive:

- **New connection:** create a folder in the drive's root and give it a name. The
  connection wizard opens; cancel it and the folder disappears again.
- **Connect:** open a folder. You are asked for the password (or key passphrase,
  or one-time code) if one is needed, and can have it remembered in the system
  keychain. The first time a server is seen you are shown its key fingerprint.
- **The menu:** right-click a folder of the drive, or the empty space inside
  one, and open *SFTP Folders* (on Windows 11 under *Show more options*, or
  Shift+right-click). It holds the entries below that apply to that folder.
- **Settings:** *Connection settings...* on a root folder. The dialog also
  deletes the connection. Renaming the folder renames the connection.
- **SSH:** *SSH here* on any folder of an SFTP connection.
  A terminal window opens with an SSH session using the connection's host,
  port, user and key, in the folder's remote directory. It needs the OpenSSH
  client (`ssh`), which is part of Windows 10/11. OpenSSH asks for the
  password itself; the one in the keychain is not passed to it. From a
  terminal: `sftp-folders ssh NAME`.
- **Go to parent:** *Go to parent* on the empty space inside a connection's
  folder (Windows). In a subfolder it goes up one folder in the same window. In
  the connection's own folder it goes up on the server: the connection now
  starts in the parent directory (`/home/me` becomes `/home`), without
  reconnecting. The starting directory can be set back in *Connection
  settings...*.
- Deleting a root folder is refused on purpose: it would be too easy to lose a
  connection by accident. Files on a server are deleted normally.

Without a desktop, or for scripting, everything is also available from the
command line: `sftp-folders add`, `list`, `rename`, `remove`, `password`,
`new`, `edit` (see `--help`). `mount --console` asks for passwords in the
terminal instead of in windows.

On Windows, `sftp-foldersw.exe` is the same program without a console window;
`sftp-foldersw mount --tray` shows an icon in the notification area with a
menu to open the drive, add a connection and quit.

### What is supported

- **SFTP:** password, private key (with passphrase), SSH agent (OpenSSH agent
  and Pageant on Windows), keyboard-interactive; host keys are checked against
  the program's own `known_hosts` and `~/.ssh/known_hosts`, and a changed key
  is always refused.
- **FTP / FTPS:** plain, explicit TLS and implicit TLS; passive or active mode;
  anonymous login; servers with and without `MLSD`. Certificates are verified
  unless the connection is set to accept invalid ones.

FTP has no random access, so a file opened for writing is kept in a temporary
file and uploaded when it is saved or closed, and reading from the middle of a
large file restarts the download there.

### Where things are kept

The configuration is a TOML file (`sftp-folders --help` shows how to choose
another one):

- Windows: `%APPDATA%\sftp-folders\config\config.toml`
- Linux: `~/.config/sftp-folders/config.toml`

Passwords and passphrases are never written there; they go to the system
keychain (Windows Credential Manager, Secret Service on Linux).

## Building

```
cargo build --release
```

Needs a recent Rust toolchain. On Windows, WinFsp must be installed to run
(not to build). Installers:

- **Windows:** `packaging\windows\build.ps1` (needs the WiX command-line tool;
  WiX 5 was used, newer versions ask you to accept their licence first). It
  produces a setup program, `sftp-folders-<version>-x64-setup.exe`, which
  installs WinFsp when it is missing and then SFTP Folders, and the plain
  MSI for machines that already have WinFsp. The WinFsp installer is
  downloaded during the build and checked against a pinned hash.
- **.deb:** `cargo deb -p sftp-folders` (needs `cargo-deb`).

### Tests

`cargo test --workspace` runs the unit tests. The tests against real servers
skip themselves unless told where the servers are:

```
docker compose -f tests/docker-compose.yml up -d
$env:SF_TEST_SFTP = "127.0.0.1:2222"      # PowerShell
$env:SF_TEST_FTP = "127.0.0.1:2121"
$env:SF_TEST_FTP_LIST = "127.0.0.1:2122"
cargo test --workspace
```

### Layout

| Crate | Purpose |
| --- | --- |
| `sf-config` | Connection profiles, the config file, the keychain |
| `sf-remote` | SFTP and FTP/FTPS behind one filesystem interface |
| `sf-core` | The virtual filesystem: routing, connecting on demand, caching, reconnecting |
| `sf-mount` | The drive itself: WinFsp on Windows, FUSE elsewhere |
| `sf-ui` | The wizard, settings and login dialogs |
| `sftp-folders` | The program: command line, tray, shell integration |
