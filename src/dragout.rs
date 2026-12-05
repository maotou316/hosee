//! 把檔案拖出視窗：交給 Windows 的 OLE 拖放，可以放到檔案總管、桌面或其他程式（例如瀏覽器上傳、聊天軟體）。

use std::path::PathBuf;

use anyhow::Result;

/// 拖放的結果（對方決定的）。
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Copied,
    Moved,
    Linked,
    /// 取消，或放在不收檔案的地方
    None,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::{
        IDropSource, ReleaseStgMedium, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
    };
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHCreateDataObject, SHDoDragDrop};
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos};

    extern "system" {
        fn GetActiveWindow() -> HWND;
        fn ScreenToClient(hwnd: HWND, point: *mut POINT) -> i32;
    }

    /// 游標在本程式視窗工作區內的位置（實體像素）；視窗不在前景時是 None。
    /// 拖曳中滑鼠被視窗攔住，egui 看不準視窗外的位置，直接問系統。
    pub fn cursor_in_client() -> Option<(i32, i32, bool)> {
        unsafe {
            let hwnd = GetActiveWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let (mut pt, mut rect) = (POINT::default(), RECT::default());
            GetCursorPos(&mut pt).ok()?;
            // 用工作區而不是 GetWindowRect：視窗矩形含看不見的縮放邊框，最大化時還比螢幕大
            GetClientRect(hwnd, &mut rect).ok()?;
            if ScreenToClient(hwnd, &mut pt) == 0 {
                return None;
            }
            let inside = pt.x >= rect.left && pt.x < rect.right && pt.y >= rect.top && pt.y < rect.bottom;
            Some((pt.x, pt.y, inside))
        }
    }

    /// 對方實際做了什麼：檔案總管同磁碟移動走「最佳化移動」，SHDoDragDrop 會回 NONE，
    /// 真正結果寫在資料物件的「Performed DropEffect」。
    fn performed_effect(data: &IDataObject) -> DROPEFFECT {
        for name in ["Logical Performed DropEffect", "Performed DropEffect"] {
            unsafe {
                let format = RegisterClipboardFormatW(PCWSTR(HSTRING::from(name).as_ptr()));
                let fmt = FORMATETC {
                    cfFormat: format as u16,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                };
                let Ok(mut medium) = data.GetData(&fmt) else { continue };
                let hglobal = medium.u.hGlobal;
                let ptr = GlobalLock(hglobal) as *const u32;
                let effect = if ptr.is_null() { 0 } else { ptr.read_unaligned() };
                let _ = GlobalUnlock(hglobal);
                ReleaseStgMedium(&mut medium);
                if effect != 0 {
                    return DROPEFFECT(effect);
                }
            }
        }
        DROPEFFECT_NONE
    }

    /// 用跟檔案總管一樣的資料（Shell IDList、CF_HDROP…）開始拖放，放開滑鼠才會回來。
    /// 移動由對方（檔案總管）自己搬，這裡不刪來源。
    /// 前提：UI 執行緒已經 OleInitialize（winit 的 `with_drag_and_drop(true)` 會做，關掉的話這裡會回錯誤）。
    pub fn drag_files(paths: &[PathBuf]) -> Result<Outcome> {
        let mut pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(paths.len());
        let result = (|| {
            for p in paths {
                let pidl = unsafe { ILCreateFromPathW(&HSTRING::from(p.as_path())) };
                if pidl.is_null() {
                    anyhow::bail!("找不到檔案：{}", p.display());
                }
                pidls.push(pidl);
            }
            let items: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const _).collect();
            // 父資料夾給 None（桌面），項目就用完整路徑的 PIDL，不同資料夾的檔案也能一起拖
            let data: IDataObject = unsafe { SHCreateDataObject(None, Some(&items), None::<&IDataObject>)? };
            let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
            // 拖放來源給 None：由系統提供，順便有檔案總管那種拖曳縮圖
            let mut effect = unsafe { SHDoDragDrop(Some(GetActiveWindow()), &data, None::<&IDropSource>, allowed)? };
            // 放回自己的視窗不算（winit 會收下並回 COPY，其實什麼都沒做）
            if cursor_in_client().is_some_and(|(_, _, inside)| inside) {
                return Ok(Outcome::None);
            }
            if effect == DROPEFFECT_NONE {
                effect = performed_effect(&data);
            }
            Ok(if effect.contains(DROPEFFECT_MOVE) {
                Outcome::Moved
            } else if effect.contains(DROPEFFECT_COPY) {
                Outcome::Copied
            } else if effect.contains(DROPEFFECT_LINK) {
                Outcome::Linked
            } else {
                Outcome::None
            })
        })();
        for pidl in pidls {
            unsafe { ILFree(Some(pidl)) };
        }
        result
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn cursor_in_client() -> Option<(i32, i32, bool)> {
        None
    }
    pub fn drag_files(_: &[PathBuf]) -> Result<Outcome> {
        anyhow::bail!("這個平台不支援")
    }
}

pub use imp::{cursor_in_client, drag_files};
