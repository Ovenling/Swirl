//! Temporary, copy-only OLE receiver for a file wheel.
//! The selection comes from the data object, never the window under the cursor.
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
};
use windows::{
    Win32::{
        Foundation::{E_POINTER, HWND, POINTL},
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, TYMED_HGLOBAL},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget,
                IDropTarget_Impl, OleInitialize, OleUninitialize, RegisterDragDrop,
                ReleaseStgMedium, RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
    },
    core::{Ref, Result as ComResult, implement},
};
use windows_sys::Win32::{
    Storage::FileSystem::GetDriveTypeW,
    System::{
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Threading::GetCurrentThreadId,
        WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
    },
    UI::WindowsAndMessaging::{GetWindowThreadProcessId, PostMessageW, WM_NULL},
};

// Bound the untrusted UTF-16 offer before allocating. The daemon applies the
// exact encoded URI list budget and menu rules in the selection callback.
const MAX_FILES: usize = 4096;
const HEADER: usize = 20; // DROPFILES with its 32-bit offset and flags.
const MAX_BYTES: usize = HEADER + 2 * (256 * 1024 + 1);

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Enter(Vec<PathBuf>, i32, i32),
    Move(i32, i32),
    Left,
    Drop(Vec<PathBuf>, i32, i32),
}

struct Medium(STGMEDIUM);

impl Drop for Medium {
    fn drop(&mut self) {
        // SAFETY: each successful GetData transfers one release obligation.
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

fn selection(object: &IDataObject) -> Option<Vec<PathBuf>> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    // SAFETY: the FORMATETC is valid throughout this synchronous OLE call.
    let medium = Medium(unsafe { object.GetData(&format) }.ok()?);
    if medium.0.tymed != format.tymed {
        return None;
    }
    // SAFETY: TYMED_HGLOBAL selects the hGlobal union member. Copy only the
    // bounded allocation, then unlock it before validating paths or calling out.
    let bytes = unsafe {
        let handle = medium.0.u.hGlobal.0;
        let size = GlobalSize(handle);
        if !(HEADER + 4..=MAX_BYTES).contains(&size) {
            return None;
        }
        let ptr = GlobalLock(handle).cast::<u8>();
        if ptr.is_null() {
            return None;
        }
        let copy = std::slice::from_raw_parts(ptr, size).to_vec();
        GlobalUnlock(handle);
        copy
    };
    decode(&bytes)
}

// Parsing within GlobalSize keeps offset and termination checks independent
// of the drag source. Explorer and Windows file managers offer UTF-16 paths.
fn decode(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    if bytes.len() > MAX_BYTES || bytes.len() < HEADER + 4 {
        return None;
    }
    let offset = u32::from_le_bytes(bytes[..4].try_into().ok()?) as usize;
    if offset < HEADER || !offset.is_multiple_of(2) || bytes[16..20] == [0; 4] {
        return None;
    }
    let mut paths = Vec::new();
    let mut name = Vec::new();
    for pair in bytes.get(offset..)?.chunks_exact(2) {
        let unit = u16::from_le_bytes([pair[0], pair[1]]);
        if unit != 0 {
            if name.len() >= 32_767 {
                return None;
            }
            name.push(unit);
        } else if name.is_empty() {
            return (!paths.is_empty()).then_some(paths);
        } else {
            if paths.len() == MAX_FILES {
                return None;
            }
            let path = PathBuf::from(String::from_utf16(&name).ok()?);
            if !is_local_file(&path) {
                return None;
            }
            paths.push(path);
            name.clear();
        }
    }
    None
}

fn is_local_file(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let [drive, b':', b'\\' | b'/', rest @ ..] = bytes else {
        return false;
    };
    if !drive.is_ascii_alphabetic() || rest.contains(&b':') {
        return false;
    }
    let root = [u16::from(*drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: root is a complete, null-terminated drive root.
    matches!(
        unsafe { GetDriveTypeW(root.as_ptr()) },
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
    ) && path
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
}

type Events = Rc<RefCell<Vec<Event>>>;
type Check = dyn Fn(&[PathBuf]) -> bool;

#[implement(IDropTarget)]
struct Target {
    hwnd: HWND,
    events: Events,
    check: Box<Check>,
    accepted: RefCell<Option<Vec<PathBuf>>>,
}

impl Target {
    fn push(&self, event: Event) {
        let mut events = self.events.borrow_mut();
        // Retain the most recent hover position and the final drop. A burst of
        // mouse motion cannot grow the queue while the rendering loop is busy.
        if matches!(event, Event::Move(..)) && matches!(events.last(), Some(Event::Move(..))) {
            events.pop();
        }
        if matches!(event, Event::Enter(..) | Event::Left) {
            events.clear();
        }
        events.push(event);
        if !self.hwnd.is_invalid() && events.len() == 1 {
            // SAFETY: no borrowed payload is posted. Only wake the message loop.
            unsafe { PostMessageW(self.hwnd.0, WM_NULL, 0, 0) };
        }
    }

    fn enter(&self, paths: Option<Vec<PathBuf>>, point: &POINTL, effect: &mut DROPEFFECT) {
        let paths = paths.filter(|files| effect.contains(DROPEFFECT_COPY) && (self.check)(files));
        *effect = if let Some(files) = &paths {
            self.push(Event::Enter(files.clone(), point.x, point.y));
            DROPEFFECT_COPY
        } else {
            self.push(Event::Left);
            DROPEFFECT_NONE
        };
        self.accepted.replace(paths);
    }

    fn finish(&self, paths: Option<Vec<PathBuf>>, point: &POINTL, effect: &mut DROPEFFECT) {
        // The source can offer different data on Drop. Never run an action on
        // a selection different from the one that determined the visible wheel.
        let entered = self.accepted.take();
        if let Some(files) = paths
            && effect.contains(DROPEFFECT_COPY)
            && entered.as_ref() == Some(&files)
        {
            self.push(Event::Drop(files, point.x, point.y));
            *effect = DROPEFFECT_COPY;
        } else {
            self.push(Event::Left);
            *effect = DROPEFFECT_NONE;
        }
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        object: Ref<'_, IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> ComResult<()> {
        // SAFETY: OLE provides a writable in/out effect for this callback.
        let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
        let paths = object.as_ref().and_then(selection);
        self.enter(paths, point, effect);
        Ok(())
    }

    fn DragOver(
        &self,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> ComResult<()> {
        // SAFETY: the borrowed effect is not retained after this callback.
        let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
        *effect = if self.accepted.borrow().is_some() && effect.contains(DROPEFFECT_COPY) {
            self.push(Event::Move(point.x, point.y));
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        Ok(())
    }

    fn DragLeave(&self) -> ComResult<()> {
        self.accepted.take();
        self.push(Event::Left);
        Ok(())
    }

    fn Drop(
        &self,
        object: Ref<'_, IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> ComResult<()> {
        // SAFETY: OLE provides the effect storage until this callback returns.
        let effect = unsafe { effect.as_mut() }.ok_or(E_POINTER)?;
        let paths = object.as_ref().and_then(selection);
        self.finish(paths, point, effect);
        Ok(())
    }
}

/// The registration belongs to the window's STA. Drop it before destroying
/// the window. The event queue's Rc keeps this guard on the creating thread.
pub struct DropTarget {
    hwnd: HWND,
    events: Events,
}

/// Register a file-only drop target for an existing overlay.
///
/// # Errors
/// Returns an error for a foreign window, incompatible apartment or busy target.
pub fn register(
    hwnd: isize,
    check: impl Fn(&[PathBuf]) -> bool + 'static,
) -> Result<DropTarget, String> {
    let hwnd = HWND(hwnd as *mut _);
    // SAFETY: Windows checks the handle and the optional process output is null.
    if unsafe { GetWindowThreadProcessId(hwnd.0, std::ptr::null_mut()) != GetCurrentThreadId() } {
        return Err("The file wheel must register on its window thread.".into());
    }
    // SAFETY: reserved parameter is null. Every successful call (including
    // S_FALSE) is balanced below on this same apartment thread.
    unsafe { OleInitialize(None) }.map_err(|e| e.to_string())?;
    let events = Rc::new(RefCell::new(Vec::new()));
    let target: IDropTarget = Target {
        hwnd,
        events: events.clone(),
        check: Box::new(check),
        accepted: RefCell::new(None),
    }
    .into();
    // SAFETY: OLE retains its own reference until RevokeDragDrop.
    let registered = unsafe { RegisterDragDrop(hwnd, &target) };
    drop(target);
    if let Err(error) = registered {
        // SAFETY: registration failed, but this thread initialized OLE above.
        unsafe { OleUninitialize() };
        return Err(format!("Could not register the file wheel: {error}"));
    }
    Ok(DropTarget { hwnd, events })
}

impl DropTarget {
    #[must_use]
    pub fn drain(&self) -> Vec<Event> {
        self.events.take()
    }
}

impl Drop for DropTarget {
    fn drop(&mut self) {
        // SAFETY: paired with registration and successful OleInitialize on this STA.
        unsafe {
            let _ = RevokeDragDrop(self.hwnd);
            OleUninitialize();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use windows::Win32::System::Ole::DROPEFFECT_MOVE;

    fn hdrop(names: &[&Path]) -> Vec<u8> {
        let mut bytes = vec![0; HEADER];
        bytes[0] = HEADER as u8;
        bytes[16] = 1;
        for name in names {
            for word in name.to_str().unwrap().encode_utf16().chain([0]) {
                bytes.extend(word.to_le_bytes());
            }
        }
        bytes.extend([0, 0]);
        bytes
    }

    #[test]
    fn native_file_order_unicode_and_source_bytes_are_preserved() {
        let dir = std::env::temp_dir().join(format!("swirl-drop-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let first = dir.join("A # α.png");
        let second = dir.join("B % 日.jpg");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        let mut payload = hdrop(&[&second, &first]);
        let decoded = decode(&payload).unwrap();
        assert_eq!(decoded, [second.clone(), first.clone()]);
        assert!(decode(&hdrop(&[&second, &dir])).is_none());
        assert!(decode(&hdrop(&[&dir.join("missing")])).is_none());
        payload.truncate(payload.len() - 2);
        assert!(decode(&payload).is_none(), "missing list terminator");
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn malformed_device_and_remote_offers_are_rejected() {
        for name in [
            r"\\server\share\file",
            r"\\?\C:\path",
            r"\\.\NUL",
            r"C:relative",
            r"C:\file:stream",
        ] {
            assert!(decode(&hdrop(&[Path::new(name)])).is_none());
        }
        let mut bytes = hdrop(&[Path::new(r"C:\example")]);
        bytes[0] = 21;
        assert!(decode(&bytes).is_none());
        bytes[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&bytes).is_none());
        assert!(decode(&[0; 3]).is_none());
        assert!(decode(&vec![0; MAX_BYTES + 1]).is_none());
    }

    #[test]
    fn only_unchanged_copy_offers_can_drop_and_motion_is_coalesced() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let target = Target {
            hwnd: HWND::default(),
            events: events.clone(),
            accepted: RefCell::new(None),
            check: Box::new(|paths| paths.len() == 1),
        };
        let files = vec![PathBuf::from(r"C:\picture.png")];
        let entry = POINTL { x: -804, y: 61 };
        let end = POINTL { x: -810, y: -114 };
        let mut effect = DROPEFFECT_MOVE;
        target.enter(Some(files.clone()), &entry, &mut effect);
        assert_eq!(effect, DROPEFFECT_NONE);
        assert_eq!(events.take(), [Event::Left]);
        effect = DROPEFFECT_COPY;
        target.enter(Some(files.clone()), &entry, &mut effect);
        target.finish(Some(vec![PathBuf::from(r"C:\other")]), &end, &mut effect);
        assert_eq!(effect, DROPEFFECT_NONE);
        assert_eq!(events.take(), [Event::Left]);
        effect = DROPEFFECT_COPY | DROPEFFECT_MOVE;
        target.enter(Some(files.clone()), &entry, &mut effect);
        assert_eq!(effect, DROPEFFECT_COPY);
        for i in 0..1000 {
            target.push(Event::Move(i, 0));
        }
        target.finish(Some(files.clone()), &end, &mut effect);
        assert_eq!(effect, DROPEFFECT_COPY);
        assert_eq!(
            events.take(),
            [
                Event::Enter(files.clone(), -804, 61),
                Event::Move(999, 0),
                Event::Drop(files, -810, -114),
            ]
        );
    }
}
