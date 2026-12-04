//! Dragging items out of the GUI onto Explorer or the desktop (OA-31),
//! Windows only.
//!
//! The drag offers the paths the items will have once extracted to a temp
//! folder (`CF_HDROP`), as 7-Zip does. Nothing is extracted while the user
//! drags: when the button is released over a window that accepts the drop,
//! the drop source runs `prepare` (the extraction), and only then lets the
//! drop happen. Explorer copies the files from the temp folder with its own
//! progress window and overwrite questions.

use std::cell::{Cell, RefCell};
use std::mem::{ManuallyDrop, size_of};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;

use windows::Win32::Foundation::{
    BOOL, DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC,
    E_NOTIMPL, OLE_E_ADVISENOTSUPPORTED, POINT, S_OK,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC,
    IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{CFSTR_PREFERREDDROPEFFECT, DROPFILES, SHCreateStdEnumFmtEtc};
use windows::core::{HRESULT, implement};

/// How a drag ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Dropped: the items were prepared and the target took them.
    Dropped,
    /// Cancelled (Escape, or released where nothing accepts files).
    Cancelled,
}

/// Prepares the dragged files once the user drops them (extracts them).
pub(crate) type Prepare = Box<dyn FnMut() -> anyhow::Result<()>>;

/// Runs a drag of `paths` until the user drops or cancels it. Blocks the
/// calling (UI) thread, which must have initialised OLE (winit does).
///
/// An error from `prepare` cancels the drop and is returned.
pub(crate) fn drag_files(paths: &[PathBuf], prepare: Prepare) -> anyhow::Result<Outcome> {
    let failure = Rc::new(RefCell::new(None));
    let data: IDataObject = FileDrop::new(paths).into();
    let source: IDropSource = DropSource::new(prepare, failure.clone()).into();
    let mut effect = DROPEFFECT_NONE;
    let result = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    if let Some(err) = failure.borrow_mut().take() {
        return Err(err);
    }
    match result {
        DRAGDROP_S_DROP => Ok(Outcome::Dropped),
        DRAGDROP_S_CANCEL => Ok(Outcome::Cancelled),
        other => Err(windows::core::Error::from(other).into()),
    }
}

// ─── Data object ─────────────────────────────────────────────────────────────

/// The dragged files, as `CF_HDROP` and a "Preferred DropEffect" of copy
/// (Explorer would otherwise move files from the same drive).
#[implement(IDataObject)]
struct FileDrop {
    hdrop: Vec<u8>,
    preferred_effect: u16,
}

impl FileDrop {
    fn new(paths: &[PathBuf]) -> Self {
        let preferred_effect = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) } as u16;
        Self { hdrop: hdrop_bytes(paths), preferred_effect }
    }

    fn formats(&self) -> [FORMATETC; 2] {
        [format(CF_HDROP.0), format(self.preferred_effect)]
    }

    /// The bytes for a format we offer, if `wanted` is one.
    fn bytes_for(&self, wanted: &FORMATETC) -> Option<Vec<u8>> {
        if wanted.tymed & TYMED_HGLOBAL.0 as u32 == 0 || wanted.dwAspect != DVASPECT_CONTENT.0 {
            return None;
        }
        if wanted.cfFormat == CF_HDROP.0 {
            Some(self.hdrop.clone())
        } else if wanted.cfFormat == self.preferred_effect {
            Some(DROPEFFECT_COPY.0.to_ne_bytes().to_vec())
        } else {
            None
        }
    }
}

fn format(cf: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

/// A `DROPFILES` header followed by the paths, each NUL-terminated, and a
/// final NUL.
fn hdrop_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT::default(),
        fNC: BOOL(0),
        fWide: BOOL(1),
    };
    let mut wide: Vec<u16> = Vec::new();
    for path in paths {
        wide.extend(path.as_os_str().encode_wide());
        wide.push(0);
    }
    wide.push(0);

    // SAFETY: DROPFILES is a plain C struct; its bytes are read as is.
    let mut bytes =
        unsafe { std::slice::from_raw_parts((&header as *const DROPFILES).cast::<u8>(), size_of::<DROPFILES>()) }
            .to_vec();
    bytes.extend(wide.iter().flat_map(|unit| unit.to_ne_bytes()));
    bytes
}

/// Copies `bytes` into a new movable global memory block, which the caller
/// of `GetData` owns and releases.
fn global_copy(bytes: &[u8]) -> windows::core::Result<STGMEDIUM> {
    unsafe {
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let target = GlobalLock(global);
        if target.is_null() {
            return Err(windows::core::Error::from_win32());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(global);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: global },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}

impl IDataObject_Impl for FileDrop_Impl {
    fn GetData(&self, wanted: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        let wanted = unsafe { wanted.as_ref() }.ok_or_else(|| windows::core::Error::from(DV_E_FORMATETC))?;
        match self.bytes_for(wanted) {
            Some(bytes) => global_copy(&bytes),
            None => Err(DV_E_FORMATETC.into()),
        }
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, wanted: *const FORMATETC) -> HRESULT {
        match unsafe { wanted.as_ref() }.and_then(|wanted| self.bytes_for(wanted)) {
            Some(_) => S_OK,
            None => DV_E_FORMATETC,
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if let Some(out) = unsafe { out.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        DATA_S_SAMEFORMATETC
    }

    /// Explorer reports back through `SetData` (performed effect, drop
    /// description); nothing here needs it.
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&self.formats()) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Option<&IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

// ─── Drop source ─────────────────────────────────────────────────────────────

/// Decides when the drag ends, and prepares the files just before a drop.
#[implement(IDropSource)]
struct DropSource {
    prepare: RefCell<Prepare>,
    /// The effect the window under the pointer last accepted.
    last_effect: Cell<DROPEFFECT>,
    /// Why `prepare` failed, for [`drag_files`] to return.
    failure: Rc<RefCell<Option<anyhow::Error>>>,
}

impl DropSource {
    fn new(prepare: Prepare, failure: Rc<RefCell<Option<anyhow::Error>>>) -> Self {
        Self { prepare: RefCell::new(prepare), last_effect: Cell::new(DROPEFFECT_NONE), failure }
    }
}

impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if keys.0 & MK_LBUTTON.0 != 0 {
            return S_OK; // still dragging
        }
        // Released. Over something that refuses files, extracting is wasted.
        if self.last_effect.get() == DROPEFFECT_NONE {
            return DRAGDROP_S_CANCEL;
        }
        match (self.prepare.borrow_mut())() {
            Ok(()) => DRAGDROP_S_DROP,
            Err(err) => {
                *self.failure.borrow_mut() = Some(err);
                DRAGDROP_S_CANCEL
            }
        }
    }

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        self.last_effect.set(effect);
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    fn paths() -> Vec<PathBuf> {
        vec![PathBuf::from(r"C:\Temp\OpenArchive\drag\1\docs"), PathBuf::from(r"C:\Temp\OpenArchive\drag\1\a & b.txt")]
    }

    #[test]
    fn data_object_offers_the_paths_as_a_file_drop() {
        let data: IDataObject = FileDrop::new(&paths()).into();
        unsafe {
            assert_eq!(data.QueryGetData(&format(CF_HDROP.0)), S_OK);
            let mut medium = data.GetData(&format(CF_HDROP.0)).unwrap();
            let hdrop = HDROP(GlobalLock(medium.u.hGlobal));
            assert_eq!(DragQueryFileW(hdrop, u32::MAX, None), 2);
            let mut got = Vec::new();
            for i in 0..2 {
                let mut buffer = [0u16; 260];
                let len = DragQueryFileW(hdrop, i, Some(&mut buffer)) as usize;
                got.push(PathBuf::from(String::from_utf16_lossy(&buffer[..len])));
            }
            let _ = GlobalUnlock(medium.u.hGlobal);
            ReleaseStgMedium(&mut medium);
            assert_eq!(got, paths());
        }
    }

    #[test]
    fn data_object_asks_for_a_copy_and_refuses_other_formats() {
        let drop = FileDrop::new(&paths());
        let preferred = drop.preferred_effect;
        let data: IDataObject = drop.into();
        unsafe {
            let mut medium = data.GetData(&format(preferred)).unwrap();
            let effect = *GlobalLock(medium.u.hGlobal).cast::<u32>();
            let _ = GlobalUnlock(medium.u.hGlobal);
            ReleaseStgMedium(&mut medium);
            assert_eq!(effect, DROPEFFECT_COPY.0);

            const CF_UNICODETEXT: u16 = 13;
            assert_eq!(data.QueryGetData(&format(CF_UNICODETEXT)), DV_E_FORMATETC);
            assert!(data.GetData(&format(CF_UNICODETEXT)).is_err());

            let formats = data.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap();
            let mut listed = [FORMATETC::default(); 3];
            let mut fetched = 0;
            let _ = formats.Next(&mut listed, Some(&mut fetched));
            assert_eq!(fetched, 2);
        }
    }

    type Failure = Rc<RefCell<Option<anyhow::Error>>>;

    /// A drop source whose `prepare` counts its calls and returns `result`.
    fn source(result: fn() -> anyhow::Result<()>) -> (IDropSource, Rc<Cell<u32>>, Failure) {
        let calls = Rc::new(Cell::new(0));
        let failure = Rc::new(RefCell::new(None));
        let counter = calls.clone();
        let prepare: Prepare = Box::new(move || {
            counter.set(counter.get() + 1);
            result()
        });
        (DropSource::new(prepare, failure.clone()).into(), calls, failure)
    }

    const HELD: MODIFIERKEYS_FLAGS = MK_LBUTTON;
    const RELEASED: MODIFIERKEYS_FLAGS = MODIFIERKEYS_FLAGS(0);

    #[test]
    fn drop_source_prepares_only_when_dropped_on_a_target() {
        let (source, calls, _) = source(|| Ok(()));
        unsafe {
            assert_eq!(source.QueryContinueDrag(BOOL(0), HELD), S_OK);
            // Released over something that refuses files: cancelled, nothing extracted.
            let _ = source.GiveFeedback(DROPEFFECT_NONE);
            assert_eq!(source.QueryContinueDrag(BOOL(0), RELEASED), DRAGDROP_S_CANCEL);
            assert_eq!(calls.get(), 0);
            // Escape cancels too.
            let _ = source.GiveFeedback(DROPEFFECT_COPY);
            assert_eq!(source.QueryContinueDrag(BOOL(1), HELD), DRAGDROP_S_CANCEL);
            assert_eq!(calls.get(), 0);
            // Released over Explorer: prepared, then dropped.
            assert_eq!(source.QueryContinueDrag(BOOL(0), RELEASED), DRAGDROP_S_DROP);
            assert_eq!(calls.get(), 1);
        }
    }

    #[test]
    fn failed_preparation_cancels_the_drop_and_is_reported() {
        let (source, calls, failure) = source(|| anyhow::bail!("disk full"));
        unsafe {
            let _ = source.GiveFeedback(DROPEFFECT_COPY);
            assert_eq!(source.QueryContinueDrag(BOOL(0), RELEASED), DRAGDROP_S_CANCEL);
        }
        assert_eq!(calls.get(), 1);
        assert_eq!(failure.borrow().as_ref().unwrap().to_string(), "disk full");
    }
}
