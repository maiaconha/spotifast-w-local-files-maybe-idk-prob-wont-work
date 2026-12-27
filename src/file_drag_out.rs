//! Local songs dragged out of the window as files, through OLE drag and drop.
//!
//! Only copying is offered, so no key and no target can move the originals.

use std::cell::Cell;
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
    E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, OLE_E_ADVISENOTSUPPORTED, POINT, S_OK,
};
use windows_sys::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::{CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DoDragDrop};
use windows_sys::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetCapture, SetCapture};
use windows_sys::Win32::UI::Shell::{DROPFILES, SHCreateStdEnumFmtEtc};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetWindowThreadProcessId, PostMessageW, WM_LBUTTONUP, WindowFromPoint,
};
use windows_sys::core::{BOOL, GUID, HRESULT, IUnknown_Vtbl};

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_IDATA_OBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
const IID_IDROP_SOURCE: GUID = GUID::from_u128(0x00000121_0000_0000_c000_000000000046);

/// How a drag out of the window ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The files were dropped, or the drag was given up.
    Ended,
    /// The pointer came back with the button held: the songs are still dragged.
    CameBack,
}

/// Whether the pointer is over a window of Spotifast's. True when Windows
/// can't say, so that no drag leaves on a guess.
pub fn over_own_window() -> bool {
    let mut point = POINT { x: 0, y: 0 };
    let mut process = 0;
    unsafe {
        if GetCursorPos(&mut point) == 0 {
            return true;
        }
        GetWindowThreadProcessId(WindowFromPoint(point), &mut process);
        process == GetCurrentProcessId()
    }
}

/// Drags `files` for another program to copy, until they are dropped or the
/// pointer is back over the window. Files that are gone are left out.
///
/// Must run on the window's thread, where winit has initialized OLE.
pub fn copy_out(files: &[&Path]) -> Outcome {
    let Some(data) = DataObjectRef::new(files) else {
        return Outcome::Ended;
    };
    let source = DropSource {
        vtable: &DROP_SOURCE,
        came_back: Cell::new(false),
    };
    unsafe {
        // The press gave the window the capture, which the drag takes over.
        let window = GetCapture();
        let mut effect = 0;
        DoDragDrop(
            data.0,
            (&raw const source).cast_mut().cast(),
            DROPEFFECT_COPY,
            &mut effect,
        );
        if source.came_back.get() {
            if !window.is_null() {
                SetCapture(window);
            }
            return Outcome::CameBack;
        }
        // The drag swallowed the release, so the window would think the
        // button is still held. It is released off the window, on no control.
        if !window.is_null() {
            PostMessageW(window, WM_LBUTTONUP, 0, 0xffff_ffff);
        }
    }
    Outcome::Ended
}

/// The files as a data object, which hands out their paths (`CF_HDROP`). A
/// target may keep it after the drop, so it counts its references.
#[repr(C)]
struct DataObject {
    vtable: *const DataObjectVtable,
    references: AtomicU32,
    /// A `DROPFILES` and the paths after it, as the format wants them.
    paths: Vec<u8>,
}

/// One reference to a `DataObject`.
struct DataObjectRef(*mut c_void);

impl DataObjectRef {
    fn new(files: &[&Path]) -> Option<Self> {
        let files = files.iter().filter(|file| file.is_file());
        let mut names: Vec<u16> = files
            .flat_map(|file| file.as_os_str().encode_wide().chain([0]))
            .collect();
        if names.is_empty() {
            return None;
        }
        names.push(0);
        let header = DROPFILES {
            pFiles: size_of::<DROPFILES>() as u32,
            fWide: 1,
            ..DROPFILES::default()
        };
        let header: [u8; size_of::<DROPFILES>()] = unsafe { std::mem::transmute(header) };
        let mut paths = header.to_vec();
        paths.extend(names.iter().flat_map(|unit| unit.to_ne_bytes()));
        Some(Self(
            Box::into_raw(Box::new(DataObject {
                vtable: &DATA_OBJECT,
                references: AtomicU32::new(1),
                paths,
            }))
            .cast(),
        ))
    }
}

impl Drop for DataObjectRef {
    fn drop(&mut self) {
        unsafe { data_release(self.0) };
    }
}

#[repr(C)]
struct DataObjectVtable {
    base: IUnknown_Vtbl,
    get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
    get_data_here:
        unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
    query_get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC) -> HRESULT,
    get_canonical_format:
        unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut FORMATETC) -> HRESULT,
    set_data:
        unsafe extern "system" fn(*mut c_void, *const FORMATETC, *const STGMEDIUM, BOOL) -> HRESULT,
    enum_formats: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
    advise: unsafe extern "system" fn(
        *mut c_void,
        *const FORMATETC,
        u32,
        *mut c_void,
        *mut u32,
    ) -> HRESULT,
    unadvise: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    enum_advise: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
}

static DATA_OBJECT: DataObjectVtable = DataObjectVtable {
    base: IUnknown_Vtbl {
        QueryInterface: data_query_interface,
        AddRef: data_add_ref,
        Release: data_release,
    },
    get_data,
    get_data_here,
    query_get_data,
    get_canonical_format,
    set_data,
    enum_formats,
    advise,
    unadvise,
    enum_advise,
};

/// The one format the files are handed out in.
const FILES: FORMATETC = FORMATETC {
    cfFormat: CF_HDROP,
    ptd: null_mut(),
    dwAspect: DVASPECT_CONTENT,
    lindex: -1,
    tymed: TYMED_HGLOBAL as u32,
};

unsafe extern "system" fn data_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    let known = unsafe { is_one_of(iid, &[IID_IUNKNOWN, IID_IDATA_OBJECT]) };
    if known {
        unsafe { data_add_ref(this) };
    }
    unsafe { *interface = if known { this } else { null_mut() } };
    if known { S_OK } else { E_NOINTERFACE }
}

unsafe extern "system" fn data_add_ref(this: *mut c_void) -> u32 {
    let object = unsafe { &*this.cast::<DataObject>() };
    object.references.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn data_release(this: *mut c_void) -> u32 {
    let object = this.cast::<DataObject>();
    let left = unsafe { (*object).references.fetch_sub(1, Ordering::AcqRel) } - 1;
    if left == 0 {
        drop(unsafe { Box::from_raw(object) });
    }
    left
}

unsafe extern "system" fn get_data(
    this: *mut c_void,
    format: *const FORMATETC,
    medium: *mut STGMEDIUM,
) -> HRESULT {
    unsafe {
        let refused = query_get_data(this, format);
        if refused != S_OK {
            return refused;
        }
        let paths = &(*this.cast::<DataObject>()).paths;
        // The receiver frees this copy.
        let memory = GlobalAlloc(GMEM_MOVEABLE, paths.len());
        let bytes = GlobalLock(memory);
        if bytes.is_null() {
            return E_OUTOFMEMORY;
        }
        std::ptr::copy_nonoverlapping(paths.as_ptr(), bytes.cast(), paths.len());
        GlobalUnlock(memory);
        medium.write(STGMEDIUM {
            tymed: TYMED_HGLOBAL as u32,
            u: STGMEDIUM_0 { hGlobal: memory },
            pUnkForRelease: null_mut(),
        });
    }
    S_OK
}

unsafe extern "system" fn get_data_here(
    _this: *mut c_void,
    _format: *const FORMATETC,
    _medium: *mut STGMEDIUM,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn query_get_data(_this: *mut c_void, format: *const FORMATETC) -> HRESULT {
    let format = unsafe { &*format };
    let files = format.cfFormat == FILES.cfFormat
        && format.dwAspect == FILES.dwAspect
        && format.tymed & FILES.tymed != 0;
    if files { S_OK } else { DV_E_FORMATETC }
}

unsafe extern "system" fn get_canonical_format(
    _this: *mut c_void,
    _format: *const FORMATETC,
    canonical: *mut FORMATETC,
) -> HRESULT {
    unsafe { (*canonical).ptd = null_mut() };
    E_NOTIMPL
}

unsafe extern "system" fn set_data(
    _this: *mut c_void,
    _format: *const FORMATETC,
    _medium: *const STGMEDIUM,
    _release: BOOL,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn enum_formats(
    _this: *mut c_void,
    direction: u32,
    formats: *mut *mut c_void,
) -> HRESULT {
    if direction != DATADIR_GET as u32 {
        return E_NOTIMPL;
    }
    unsafe { SHCreateStdEnumFmtEtc(1, &FILES, formats) }
}

unsafe extern "system" fn advise(
    _this: *mut c_void,
    _format: *const FORMATETC,
    _flags: u32,
    _sink: *mut c_void,
    _connection: *mut u32,
) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn unadvise(_this: *mut c_void, _connection: u32) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn enum_advise(
    _this: *mut c_void,
    _connections: *mut *mut c_void,
) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

/// Whether the interface asked for is one of `known`.
unsafe fn is_one_of(iid: *const GUID, known: &[GUID]) -> bool {
    let key = |iid: &GUID| (iid.data1, iid.data2, iid.data3, iid.data4);
    let wanted = key(unsafe { &*iid });
    known.iter().any(|iid| key(iid) == wanted)
}

/// The COM object `DoDragDrop` asks whether to go on. It lives on the stack
/// of the call, which returns only when the drag is over, so it counts no
/// references.
#[repr(C)]
struct DropSource {
    vtable: *const DropSourceVtable,
    came_back: Cell<bool>,
}

#[repr(C)]
struct DropSourceVtable {
    base: IUnknown_Vtbl,
    query_continue_drag:
        unsafe extern "system" fn(*mut c_void, BOOL, MODIFIERKEYS_FLAGS) -> HRESULT,
    give_feedback: unsafe extern "system" fn(*mut c_void, DROPEFFECT) -> HRESULT,
}

static DROP_SOURCE: DropSourceVtable = DropSourceVtable {
    base: IUnknown_Vtbl {
        QueryInterface: query_interface,
        AddRef: count,
        Release: count,
    },
    query_continue_drag,
    give_feedback,
};

unsafe extern "system" fn query_interface(
    this: *mut c_void,
    iid: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    let known = unsafe { is_one_of(iid, &[IID_IUNKNOWN, IID_IDROP_SOURCE]) };
    unsafe { *interface = if known { this } else { null_mut() } };
    if known { S_OK } else { E_NOINTERFACE }
}

unsafe extern "system" fn count(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn query_continue_drag(
    this: *mut c_void,
    escape: BOOL,
    keys: MODIFIERKEYS_FLAGS,
) -> HRESULT {
    if escape != 0 {
        return DRAGDROP_S_CANCEL;
    }
    let own = over_own_window();
    if keys & MK_LBUTTON == 0 {
        // Its own window must not take the files as if they came from outside.
        return if own {
            DRAGDROP_S_CANCEL
        } else {
            DRAGDROP_S_DROP
        };
    }
    if own {
        unsafe { (*this.cast::<DropSource>()).came_back.set(true) };
        return DRAGDROP_S_CANCEL;
    }
    S_OK
}

unsafe extern "system" fn give_feedback(_this: *mut c_void, _effect: DROPEFFECT) -> HRESULT {
    DRAGDROP_S_USEDEFAULTCURSORS
}
