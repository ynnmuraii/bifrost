//! Local OLE drag after a file was accepted and saved. Do not generate any
//! mouse event or ask the input agent to switch while a button is held.
use std::{num::NonZeroIsize, path::Path};
use windows::{
    core::{Result, HSTRING},
    Win32::{
        Foundation::HWND,
        System::{
            Com::IDataObject,
            Ole::{OleInitialize, OleUninitialize, DROPEFFECT_COPY},
        },
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
            Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName, SHDoDragDrop},
        },
    },
};

struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        // SAFETY: initializes this calling thread. S_FALSE must also be balanced.
        unsafe { OleInitialize(None) }?;
        Ok(Self)
    }
    fn data(&self, path: &Path) -> Result<IDataObject> {
        let name = HSTRING::from(path.as_os_str());
        // SAFETY: name is NUL terminated, the returned COM objects are owned,
        // and both calls run on the initialized UI thread.
        unsafe {
            let item: IShellItem = SHCreateItemFromParsingName(&name, None)?;
            item.BindToHandler(None, &BHID_DataObject)
        }
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: one successful initialization on this same thread.
        unsafe { OleUninitialize() };
    }
}

/// The Shell supplies its normal drag source, including Escape cancellation.
/// MOVE and LINK are never offered. Only a drop result is considered a copy.
pub fn copy(window: NonZeroIsize, path: &Path) -> Result<bool> {
    let apartment = Apartment::new()?;
    let data = apartment.data(path)?;
    // SAFETY: query just the primary button's high bit. The caller retains
    // its window through the drop and data lives for the full modal loop.
    unsafe {
        if GetAsyncKeyState(i32::from(VK_LBUTTON.0)) >= 0 {
            return Ok(false);
        }
        Ok(
            SHDoDragDrop(Some(HWND(window.get() as _)), &data, None, DROPEFFECT_COPY)?
                == DROPEFFECT_COPY,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};

    #[test]
    fn file_drag_shell_offer_is_a_real_hdrop_without_starting_a_desktop_drag() {
        let file =
            std::env::temp_dir().join(format!("bifrost-drag-{}-копия.txt", std::process::id()));
        let handle = std::fs::File::create_new(&file).unwrap();
        drop(handle);
        let apartment = Apartment::new().unwrap();
        let object = apartment.data(&file).unwrap();
        let format = FORMATETC {
            cfFormat: 15,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
            ..Default::default()
        };
        // SAFETY: query only the available format, never the active system clipboard.
        assert!(unsafe { object.QueryGetData(&format) }.is_ok());
        drop(object);
        std::fs::remove_file(&file).unwrap();
    }
}
