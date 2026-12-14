//! The DLL side: COM classes Explorer creates for the menu.
//!
//! The program writes, under each class's registry key, the configuration
//! file (`Config`) and the program to run (`Exe`). Everything else is read
//! when a menu opens, so the DLL holds no state between menus.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_NOTIMPL, E_POINTER, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{
    CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl, IServiceProvider,
};
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Shell::{
    ECF_DEFAULT, ECF_HASSUBCOMMANDS, ECS_ENABLED, ECS_HIDDEN, IEnumExplorerCommand,
    IEnumExplorerCommand_Impl, IExplorerCommand, IExplorerCommand_Impl, IFolderView, IShellItem,
    IShellItemArray, SHStrDupW, SIGDN_FILESYSPATH, SVGIO_SELECTION,
};
use windows::core::{
    BOOL, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement,
};

use crate::{Entry, Place, entries, mount_point_of, sftp_connections};

/// The menu on folder icons.
pub const ITEM_CLSID: GUID = GUID::from_u128(0x5b0f2c3e_8d4a_4e61_9a7c_3f1d2e6b8a41);
/// The menu on the background of open folders.
pub const BACKGROUND_CLSID: GUID = GUID::from_u128(0x9c47e1d2_3b5f_4a08_8e6d_71a2c5f40b93);

/// Live objects, for `DllCanUnloadNow`.
static OBJECTS: AtomicUsize = AtomicUsize::new(0);

struct Alive;

impl Alive {
    fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        Alive
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Explorer asks for a class's factory.
///
/// # Safety
/// COM's contract for the pointers.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    object: *mut *mut core::ffi::c_void,
) -> HRESULT {
    if clsid.is_null() || iid.is_null() || object.is_null() {
        return E_POINTER;
    }
    // SAFETY: checked for null; COM's contract for the rest.
    unsafe {
        *object = std::ptr::null_mut();
        let place = match *clsid {
            ITEM_CLSID => Place::Item,
            BACKGROUND_CLSID => Place::Background,
            _ => return CLASS_E_CLASSNOTAVAILABLE,
        };
        let factory: IClassFactory = Factory {
            place,
            _alive: Alive::new(),
        }
        .into();
        factory.query(iid, object)
    }
}

/// Explorer asks whether the DLL may be unloaded.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[implement(IClassFactory)]
struct Factory {
    place: Place,
    _alive: Alive,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<'_, IUnknown>,
        iid: *const GUID,
        object: *mut *mut core::ffi::c_void,
    ) -> Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let menu: IExplorerCommand = Menu {
            place: self.place,
            state: Mutex::new(None),
            site: Mutex::new(None),
            _alive: Alive::new(),
        }
        .into();
        // SAFETY: COM's contract for `iid` and `object`.
        unsafe { menu.query(iid, object).ok() }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// A string value of the class's registry key.
fn class_value(clsid: &GUID, name: &str) -> Option<String> {
    let key: Vec<u16> = format!("Software\\Classes\\CLSID\\{{{clsid:?}}}\0")
        .encode_utf16()
        .collect();
    let name: Vec<u16> = format!("{name}\0").encode_utf16().collect();
    let mut buffer = vec![0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: the strings are NUL-terminated; `size` is the buffer's size
    // in bytes.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
    }
    let len = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// The folder view service of the window a menu is in.
const SID_SFOLDER_VIEW: GUID = GUID::from_u128(0xcde725b0_ccc9_4519_917e_325d72fab4ce);

/// A shell item's file-system path.
fn path_of(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: COM calls; the returned string is freed here.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const _));
        path.map(PathBuf::from)
    }
}

/// The path of the only item of `items`.
fn only_path(items: &IShellItemArray) -> Option<PathBuf> {
    // SAFETY: COM calls.
    unsafe {
        if items.GetCount().ok()? != 1 {
            return None;
        }
        path_of(&items.GetItemAt(0).ok()?)
    }
}

/// The folder a menu is for, from the window it is shown in (its site):
/// the folder the window shows for the background menu, the selected
/// folder for the one on icons.
fn folder_from_site(place: Place, site: &IUnknown) -> Option<PathBuf> {
    // SAFETY: COM calls.
    unsafe {
        let view: IFolderView = site
            .cast::<IServiceProvider>()
            .ok()?
            .QueryService(&SID_SFOLDER_VIEW)
            .ok()?;
        match place {
            Place::Background => path_of(&view.GetFolder::<IShellItem>().ok()?),
            Place::Item => only_path(&view.Items::<IShellItemArray>(SVGIO_SELECTION).ok()?),
        }
    }
}

/// The folder each kind of menu was last shown for, for menus whose window
/// cannot tell (the navigation pane).
static LAST_FOLDER: Mutex<[Option<PathBuf>; 2]> = Mutex::new([None, None]);

fn last_folders() -> std::sync::MutexGuard<'static, [Option<PathBuf>; 2]> {
    LAST_FOLDER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Remembers the folder a menu was shown for.
fn remember(place: Place, folder: &Path) {
    last_folders()[place as usize] = Some(folder.to_owned());
}

/// The folder the last menu of this kind was shown for.
fn remembered(place: Place) -> Option<PathBuf> {
    last_folders()[place as usize].clone()
}

/// A string for Explorer to free.
fn com_string(text: &str) -> Result<PWSTR> {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    unsafe { SHStrDupW(PCWSTR(wide.as_ptr())) }
}

/// What a menu needs to run its entries.
struct Found {
    config: PathBuf,
    exe: PathBuf,
    entries: Vec<Entry>,
}

/// Works out the submenu for `folder`.
fn find(place: Place, folder: &Path) -> Option<Found> {
    let clsid = match place {
        Place::Item => ITEM_CLSID,
        Place::Background => BACKGROUND_CLSID,
    };
    let config = PathBuf::from(class_value(&clsid, "Config")?);
    let exe = PathBuf::from(class_value(&clsid, "Exe")?);
    let state = std::fs::read_to_string(config.with_file_name("mount.state")).ok()?;
    let mount_point = mount_point_of(&state)?;
    // The configuration only when the folder is in the drive: the
    // background menu is asked about every folder.
    crate::locate(folder, &mount_point)?;
    let connections = sftp_connections(&std::fs::read_to_string(&config).ok()?);
    let entries = entries(place, folder, &mount_point, |name| {
        connections
            .iter()
            .find(|(connection, _)| connection == name)
            .map(|(_, sftp)| *sftp)
    });
    (!entries.is_empty()).then_some(Found {
        config,
        exe,
        entries,
    })
}

/// The top entry, "SFTP Folders", whose submenu depends on the folder.
#[implement(IExplorerCommand, IObjectWithSite)]
struct Menu {
    place: Place,
    /// Worked out in `GetState`. Explorer may ask another object of the
    /// class for the submenu, without calling its `GetState`.
    state: Mutex<Option<Found>>,
    /// Where Explorer shows the menu; leads to the open folder.
    site: Mutex<Option<IUnknown>>,
    _alive: Alive,
}

impl Menu {
    /// Works out the submenu: for the folder Explorer passes, else the one
    /// the window shows, else the last one this kind of menu was shown for.
    fn find(&self, items: Option<&IShellItemArray>) -> Option<Found> {
        let site = self.site.lock().unwrap().clone();
        let folder = items
            .and_then(only_path)
            .or_else(|| site.and_then(|site| folder_from_site(self.place, &site)))
            .or_else(|| remembered(self.place))?;
        remember(self.place, &folder);
        find(self.place, &folder)
    }
}

impl IObjectWithSite_Impl for Menu_Impl {
    fn SetSite(&self, site: Ref<'_, IUnknown>) -> Result<()> {
        *self.site.lock().unwrap() = site.cloned();
        Ok(())
    }

    fn GetSite(&self, iid: *const GUID, site: *mut *mut core::ffi::c_void) -> Result<()> {
        match &*self.site.lock().unwrap() {
            // SAFETY: COM's contract for `iid` and `site`.
            Some(current) => unsafe { current.query(iid, site).ok() },
            None => Err(E_NOTIMPL.into()),
        }
    }
}

impl IExplorerCommand_Impl for Menu_Impl {
    fn GetTitle(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        com_string("SFTP Folders")
    }

    fn GetIcon(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetToolTip(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(match self.place {
            Place::Item => ITEM_CLSID,
            Place::Background => BACKGROUND_CLSID,
        })
    }

    fn GetState(&self, items: Ref<'_, IShellItemArray>, _slow_ok: BOOL) -> Result<u32> {
        let found = self.find(items.as_ref());
        let state = if found.is_some() {
            ECS_ENABLED
        } else {
            ECS_HIDDEN
        };
        *self.state.lock().unwrap() = found;
        Ok(state.0 as u32)
    }

    fn Invoke(&self, _items: Ref<'_, IShellItemArray>, _bind: Ref<'_, IBindCtx>) -> Result<()> {
        Ok(())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_HASSUBCOMMANDS.0 as u32)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        let mut state = self.state.lock().unwrap();
        if state.is_none() {
            *state = self.find(None);
        }
        let commands: Vec<IExplorerCommand> = match &*state {
            Some(found) => found
                .entries
                .iter()
                .map(|entry| {
                    Item {
                        entry: entry.clone(),
                        config: found.config.clone(),
                        exe: found.exe.clone(),
                        _alive: Alive::new(),
                    }
                    .into()
                })
                .collect(),
            None => Vec::new(),
        };
        Ok(Commands {
            commands,
            next: Mutex::new(0),
            _alive: Alive::new(),
        }
        .into())
    }
}

/// One entry of the submenu.
#[implement(IExplorerCommand)]
struct Item {
    entry: Entry,
    config: PathBuf,
    exe: PathBuf,
    _alive: Alive,
}

impl IExplorerCommand_Impl for Item_Impl {
    fn GetTitle(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        com_string(self.entry.title)
    }

    fn GetIcon(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetToolTip(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Err(E_NOTIMPL.into())
    }

    fn GetState(&self, _items: Ref<'_, IShellItemArray>, _slow_ok: BOOL) -> Result<u32> {
        Ok(ECS_ENABLED.0 as u32)
    }

    fn Invoke(&self, _items: Ref<'_, IShellItemArray>, _bind: Ref<'_, IBindCtx>) -> Result<()> {
        // Failing to start is shown by nothing happening; Explorer has no
        // better place for it.
        let _ = std::process::Command::new(&self.exe)
            .arg("--config")
            .arg(&self.config)
            .args(&self.entry.args)
            .spawn();
        Ok(())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as u32)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IEnumExplorerCommand)]
struct Commands {
    commands: Vec<IExplorerCommand>,
    next: Mutex<usize>,
    _alive: Alive,
}

impl IEnumExplorerCommand_Impl for Commands_Impl {
    fn Next(&self, wanted: u32, out: *mut Option<IExplorerCommand>, fetched: *mut u32) -> HRESULT {
        if out.is_null() {
            return E_POINTER;
        }
        let mut next = self.next.lock().unwrap();
        let mut count = 0u32;
        while count < wanted && *next < self.commands.len() {
            // SAFETY: `out` has room for `wanted` entries.
            unsafe {
                out.add(count as usize)
                    .write(Some(self.commands[*next].clone()))
            };
            *next += 1;
            count += 1;
        }
        if !fetched.is_null() {
            // SAFETY: checked for null.
            unsafe { *fetched = count };
        }
        if count == wanted { S_OK } else { S_FALSE }
    }

    fn Skip(&self, count: u32) -> Result<()> {
        let mut next = self.next.lock().unwrap();
        *next = (*next + count as usize).min(self.commands.len());
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        *self.next.lock().unwrap() = 0;
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumExplorerCommand> {
        Ok(Commands {
            commands: self.commands.clone(),
            next: Mutex::new(*self.next.lock().unwrap()),
            _alive: Alive::new(),
        }
        .into())
    }
}
