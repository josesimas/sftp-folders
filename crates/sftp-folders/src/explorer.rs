//! Moving an open file-manager window to another folder.
//!
//! On Windows, the Explorer windows (and tabs) are found through the
//! shell's `ShellWindows` collection, which also lets them be navigated in
//! place. Elsewhere, the folder is opened in a new window.

use std::path::Path;

/// Shows `to` in the window that shows `from` (preferring the active
/// window when several do), or in a new window if there is none.
pub fn navigate(from: &Path, to: &Path) {
    #[cfg(windows)]
    {
        match windows_impl::with_window(from, |browser| windows_impl::go(browser, to)) {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => tracing::warn!("could not move the Explorer window: {e}"),
        }
    }
    open_new(to);
}

/// Reloads the window that shows `folder`, if there is one.
pub fn refresh(folder: &Path) {
    #[cfg(windows)]
    {
        let _ = windows_impl::with_window(folder, |browser| unsafe { browser.Refresh() });
    }
    #[cfg(not(windows))]
    let _ = folder;
}

fn open_new(folder: &Path) {
    let program = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(program).arg(folder).spawn() {
        tracing::warn!("could not open {}: {e}", folder.display());
    }
}

#[cfg(windows)]
mod windows_impl {
    use std::path::Path;

    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Shell::{
        Folder2, IShellFolderViewDual, IShellWindows, IWebBrowser2, ShellWindows,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    use windows::core::{BSTR, Interface, Result};

    fn same_folder(a: &str, b: &str) -> bool {
        a.trim_end_matches('\\')
            .eq_ignore_ascii_case(b.trim_end_matches('\\'))
    }

    /// The folder an Explorer window or tab shows.
    unsafe fn folder_of(browser: &IWebBrowser2) -> Result<String> {
        unsafe {
            let view: IShellFolderViewDual = browser.Document()?.cast()?;
            let folder: Folder2 = view.Folder()?.cast()?;
            Ok(folder.Self_()?.Path()?.to_string())
        }
    }

    /// Runs `action` on the Explorer window showing `folder`; `Ok(false)`
    /// if there is none.
    pub fn with_window(
        folder: &Path,
        action: impl FnOnce(&IWebBrowser2) -> Result<()>,
    ) -> Result<bool> {
        let folder = folder.display().to_string();
        // SAFETY: COM calls on this thread, after initialising COM for it.
        unsafe {
            // Already initialised (S_FALSE) is fine too.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
            let active = GetForegroundWindow().0 as isize;
            let mut found: Option<IWebBrowser2> = None;
            for index in 0..windows.Count()? {
                let Ok(item) = windows.Item(&VARIANT::from(index)) else {
                    continue;
                };
                let Ok(browser) = item.cast::<IWebBrowser2>() else {
                    continue;
                };
                if !folder_of(&browser).is_ok_and(|shown| same_folder(&shown, &folder)) {
                    continue;
                }
                let is_active = browser.HWND().is_ok_and(|hwnd| hwnd.0 == active);
                if is_active || found.is_none() {
                    found = Some(browser);
                }
                if is_active {
                    break;
                }
            }
            match found {
                Some(browser) => action(&browser).map(|()| true),
                None => Ok(false),
            }
        }
    }

    pub fn go(browser: &IWebBrowser2, to: &Path) -> Result<()> {
        let target = VARIANT::from(BSTR::from(to.display().to_string()));
        // Explorer is another process, and the call cannot carry null
        // pointers there: the unused arguments are empty instead.
        let empty = VARIANT::default();
        let none = Some(&empty as *const VARIANT);
        // SAFETY: both VARIANTs outlive the call.
        unsafe { browser.Navigate2(&target, none, none, none, none) }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Opens a real Explorer window: `cargo test -- --ignored explorer`.
    #[test]
    #[ignore]
    fn moves_an_open_window_up() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();
        open_new(&child);
        let found = || windows_impl::with_window(&child, |_| Ok(())).unwrap();
        for _ in 0..50 {
            if found() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(found(), "the window did not open");

        navigate(&child, dir.path());
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(!found(), "still showing the child folder");
        let closed = windows_impl::with_window(dir.path(), |browser| unsafe { browser.Quit() });
        assert!(closed.unwrap(), "no window showing the parent folder");
    }
}
