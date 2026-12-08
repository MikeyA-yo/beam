//! The Windows "Select Folder" and "Open" dialogs (`IFileOpenDialog`), the
//! same Explorer-style windows other apps use.
//!
//! COM calls through the `windows` crate are `unsafe`, so this is one of
//! the few files allowed to use it. Each dialog runs on its own thread,
//! because the dialog needs a single-threaded COM apartment and a thread
//! that isn't shared with anything else.

#![allow(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST,
    FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindow};
use windows::core::{HRESULT, HSTRING};

use super::{Kind, PickError};

/// Shows the dialog and waits for it. An empty list means it was cancelled.
pub fn pick(kind: Kind) -> Result<Vec<PathBuf>, PickError> {
    let thread = std::thread::Builder::new()
        .name("beam-picker".into())
        .spawn(move || show(kind))
        .map_err(|e| PickError::Failed(e.to_string()))?;
    thread
        .join()
        .map_err(|_| PickError::Failed("the chooser stopped unexpectedly".into()))?
        .map_err(|e| PickError::Failed(e.message()))
}

/// The window the open dialog belongs to, or 0. While the dialog is open,
/// Windows disables that window (the browser), and only the dialog turns
/// it back on when it closes. If Beam stops first, the browser would stay
/// frozen, so [`release_owner`] turns it back on at exit.
static OWNER: AtomicUsize = AtomicUsize::new(0);

/// Re-enables the window an open dialog belongs to. Called when Beam stops.
pub fn release_owner() {
    let raw = OWNER.swap(0, Ordering::AcqRel);
    if raw == 0 {
        return;
    }
    let owner = HWND(raw as *mut _);
    // SAFETY: both take a window handle by value. `IsWindow` checks it
    // still names a window (the browser may have closed), and enabling a
    // window only undoes what the dialog did to it.
    unsafe {
        if IsWindow(Some(owner)).as_bool() {
            let _ = EnableWindow(owner, true);
        }
    }
}

/// Undoes `CoInitializeEx` when the dialog's thread is done.
struct Com;

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: only created after `CoInitializeEx` succeeded on this
        // same thread, so this balances exactly that call.
        unsafe { CoUninitialize() };
    }
}

fn show(kind: Kind) -> windows::core::Result<Vec<PathBuf>> {
    // SAFETY: no pointers are passed (the reserved argument must be None).
    // The dialog's documentation asks for an apartment-threaded thread,
    // which this fresh thread can be.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.ok()?;
    let _com = Com;

    // SAFETY: COM is initialized on this thread, `FileOpenDialog` is a valid
    // class id, and the returned interface is reference-counted by the
    // `windows` crate and released when dropped, before `_com` uninitializes.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };

    let (title, button, extra) = match kind {
        Kind::Folder => (
            "Choose a folder to share with your phone",
            "Share this folder",
            FOS_PICKFOLDERS,
        ),
        Kind::Files => (
            "Choose files to share with your phone",
            "Share",
            FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST,
        ),
    };
    // SAFETY: `dialog` is a live interface used on the thread that created
    // it. The strings are `HSTRING`s that outlive each call.
    unsafe {
        let options = dialog.GetOptions()?;
        dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | extra)?;
        dialog.SetTitle(&HSTRING::from(title))?;
        dialog.SetOkButtonLabel(&HSTRING::from(button))?;
    }

    // The person just clicked a button in the browser, so the browser is
    // the foreground window. Owning the dialog by it puts the dialog on
    // top, where they're looking, instead of behind the browser (Windows
    // doesn't let a background program bring its own window forward).
    // SAFETY: takes no arguments; a null result means no owner.
    let owner = unsafe { GetForegroundWindow() };
    let owner = (!owner.is_invalid()).then_some(owner);
    if let Some(owner) = owner {
        OWNER.store(owner.0 as usize, Ordering::Release);
    }

    // SAFETY: `owner` is either None or a window handle Windows just gave
    // us; the dialog only uses it while it's shown.
    let shown = unsafe { dialog.Show(owner) };
    // Closed normally: the dialog has re-enabled its owner itself.
    OWNER.store(0, Ordering::Release);
    match shown {
        Ok(()) => {}
        Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    }

    // SAFETY: the dialog was shown and closed with OK, so its results are
    // available; the array and items are released when dropped.
    let results = unsafe { dialog.GetResults()? };
    let count = unsafe { results.GetCount()? };
    let mut paths = Vec::new();
    for i in 0..count {
        // SAFETY: `i` is below the count the array just reported.
        let item: IShellItem = unsafe { results.GetItemAt(i)? };
        if let Some(path) = file_system_path(&item) {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// The item's path, or `None` for something that isn't a plain file or
/// folder (the dialog is set to allow only those, so this is a safeguard).
fn file_system_path(item: &IShellItem) -> Option<PathBuf> {
    // SAFETY: `item` is a live shell item. On success the returned string
    // is allocated by COM and must be freed with `CoTaskMemFree`, which we
    // do right after copying it.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const _));
        path.map(PathBuf::from)
    }
}
