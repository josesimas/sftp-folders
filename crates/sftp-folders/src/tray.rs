//! The notification-area icon shown while the drive is mounted without a
//! console: the only visible sign of the program, and the way to quit it.

use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

const SIZE: u32 = 32;

/// A folder with a link plug, drawn here so no image file has to ship.
fn icon() -> Result<Icon> {
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let mut put = |x: u32, y: u32, color: [u8; 4]| {
        let i = ((y * SIZE + x) * 4) as usize;
        rgba[i..i + 4].copy_from_slice(&color);
    };
    let tab = [0x2f, 0x6f, 0xc4, 0xff];
    let body = [0x4a, 0x90, 0xe2, 0xff];
    let mark = [0xff, 0xff, 0xff, 0xff];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let on_tab = (5..9).contains(&y) && (3..14).contains(&x);
            let on_body = (9..27).contains(&y) && (3..29).contains(&x);
            // Two arrows' worth of dots: a hint of "transfer".
            let on_mark = (16..20).contains(&y)
                && ((8..12).contains(&x) || (14..18).contains(&x) || (20..24).contains(&x));
            if on_mark {
                put(x, y, mark);
            } else if on_body {
                put(x, y, body);
            } else if on_tab {
                put(x, y, tab);
            }
        }
    }
    Icon::from_rgba(rgba, SIZE, SIZE).context("building the tray icon")
}

/// Shows the icon and serves its menu on this (the main) thread until
/// `stop` is set or Quit is chosen.
pub fn run(
    mount_point: &str,
    stop: &AtomicBool,
    open_drive: impl Fn(),
    new_connection: impl Fn(),
) -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
        TranslateMessage,
    };

    let menu = Menu::new();
    let open = MenuItem::new(format!("Open {mount_point}"), true, None);
    let new = MenuItem::new("New connection...", true, None);
    let quit = MenuItem::new("Unmount and quit", true, None);
    menu.append(&open)?;
    menu.append(&new)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit)?;

    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(format!("SFTP Folders ({mount_point})"))
        .with_icon(icon()?)
        .build()
        .context("creating the tray icon")?;

    while !stop.load(Ordering::SeqCst) {
        // SAFETY: a standard message pump for this thread's windows (the
        // tray icon's hidden window); MSG is plain data.
        unsafe {
            let mut message: MSG = std::mem::zeroed();
            while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == *open.id() {
                open_drive();
            } else if event.id == *new.id() {
                new_connection();
            } else if event.id == *quit.id() {
                stop.store(true, Ordering::SeqCst);
            }
        }
        // Sleep until a message arrives, but look at `stop` regularly.
        // SAFETY: no handles are passed; this only waits on the queue.
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 200, QS_ALLINPUT);
        }
    }
    Ok(())
}
