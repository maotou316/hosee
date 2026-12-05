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
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{IDropSource, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHCreateDataObject, SHDoDragDrop};
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};

    extern "system" {
        fn GetActiveWindow() -> HWND;
    }

    /// 游標是不是已經離開本程式的視窗（拖曳中滑鼠被視窗攔住，egui 看不準視窗外的位置，直接問系統）。
    pub fn cursor_outside_window() -> bool {
        unsafe {
            let hwnd = GetActiveWindow();
            if hwnd.0.is_null() {
                return false;
            }
            let (mut pt, mut rect) = (POINT::default(), RECT::default());
            if GetCursorPos(&mut pt).is_err() || GetWindowRect(hwnd, &mut rect).is_err() {
                return false;
            }
            pt.x < rect.left || pt.x >= rect.right || pt.y < rect.top || pt.y >= rect.bottom
        }
    }

    /// 用跟檔案總管一樣的資料（Shell IDList、CF_HDROP…）開始拖放，放開滑鼠才會回來。
    /// 移動由對方（檔案總管）自己搬，這裡不刪來源。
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
            let effect = unsafe { SHDoDragDrop(Some(GetActiveWindow()), &data, None::<&IDropSource>, allowed)? };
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
    pub fn cursor_outside_window() -> bool {
        false
    }
    pub fn drag_files(_: &[PathBuf]) -> Result<Outcome> {
        anyhow::bail!("這個平台不支援")
    }
}

pub use imp::{cursor_outside_window, drag_files};
