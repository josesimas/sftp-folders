//! Knowing whether the drive is mounted, and asking it to unmount.
//!
//! While mounted, a small state file sits next to the configuration. The
//! `unmount` command asks the mounting process to stop by creating a stop
//! file there, which that process watches for. Plain files work the same
//! on every platform and need no extra permissions.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

pub struct RunState {
    state: PathBuf,
    stop: PathBuf,
}

fn files(config: &Path) -> (PathBuf, PathBuf) {
    (
        config.with_file_name("mount.state"),
        config.with_file_name("mount.stop"),
    )
}

/// Process id and mount point of the running mount, if the state file is
/// there and its process is alive.
fn running(config: &Path) -> Option<(u32, String)> {
    let text = std::fs::read_to_string(files(config).0).ok()?;
    let mut lines = text.lines();
    let pid: u32 = lines.next()?.trim().parse().ok()?;
    let mount_point = lines.next()?.to_owned();
    process_alive(pid).then_some((pid, mount_point))
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: plain Win32 calls; the handle is checked and closed here.
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        // A process handle is signalled once the process has exited.
        let alive = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        CloseHandle(handle);
        alive
    }
}

#[cfg(not(windows))]
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

impl RunState {
    /// Refuses if this configuration is already mounted.
    pub fn check_free(config: &Path) -> Result<()> {
        if let Some((pid, mount_point)) = running(config) {
            bail!(
                "already mounted at {mount_point} (process {pid}); \
                 run `sftp-folders unmount` first"
            );
        }
        Ok(())
    }

    /// Records that this process has the drive mounted.
    pub fn create(config: &Path, mount_point: &str) -> Result<Self> {
        let (state, stop) = files(config);
        let _ = std::fs::remove_file(&stop); // left over from a crash
        // On a first run nothing has created the configuration folder yet.
        if let Some(dir) = state.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(&state, format!("{}\n{mount_point}\n", std::process::id()))
            .with_context(|| format!("writing {}", state.display()))?;
        Ok(Self { state, stop })
    }

    /// Whether `unmount` has asked this process to stop.
    pub fn stop_requested(&self) -> bool {
        self.stop.exists()
    }
}

impl Drop for RunState {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.stop);
        let _ = std::fs::remove_file(&self.state);
    }
}

/// `sftp-folders unmount`.
pub fn unmount(config: &Path) -> Result<()> {
    let (state, stop) = files(config);
    let Some((_, mount_point)) = running(config) else {
        let _ = std::fs::remove_file(&state);
        bail!("the drive is not mounted");
    };
    std::fs::write(&stop, "").with_context(|| format!("writing {}", stop.display()))?;

    let deadline = Instant::now() + Duration::from_secs(20);
    while state.exists() {
        if Instant::now() > deadline {
            let _ = std::fs::remove_file(&stop);
            bail!("the drive at {mount_point} did not unmount within 20 seconds");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("Unmounted {mount_point}.");
    Ok(())
}

/// Where the drive is mounted, for `sftp-folders status`.
pub fn mounted_at(config: &Path) -> Option<String> {
    running(config).map(|(_, mount_point)| mount_point)
}
