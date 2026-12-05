//! 剪貼簿：檔案清單（跟檔案總管互通）與影像。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use image::DynamicImage;

pub enum Content {
    /// 檔案清單；`cut` 表示是在檔案總管「剪下」的，貼上時要移動而不是複製
    Files { paths: Vec<PathBuf>, cut: bool },
    Image(DynamicImage),
    Empty,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use clipboard_win::{formats, raw, Clipboard};

    fn open() -> Result<Clipboard> {
        // 別的程式可能剛好佔著剪貼簿，多試幾次
        Clipboard::new_attempts(10).map_err(|e| anyhow::anyhow!("剪貼簿被其他程式佔用：{e}"))
    }

    /// 先清空：不清的話，檔案總管上次複製留下的「Shell IDList Array」「Preferred DropEffect」還在，
    /// 貼上時會貼成舊的檔案、甚至變成移動。
    fn clear() -> Result<()> {
        raw::empty().map_err(|e| anyhow::anyhow!("無法清空剪貼簿：{e}"))
    }

    /// `cut` 為 true 時是「剪下」：多放 Preferred DropEffect = DROPEFFECT_MOVE，檔案總管貼上時會搬走而不是複製。
    pub fn set_files(paths: &[PathBuf], cut: bool) -> Result<()> {
        let list: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let _clip = open()?;
        clear()?;
        raw::set_file_list(&list).map_err(|e| anyhow::anyhow!("{e}"))?;
        let effect: u32 = if cut { 2 } else { 1 | 4 }; // MOVE；COPY | LINK
        let format = raw::register_format("Preferred DropEffect").context("無法登記剪貼簿格式")?;
        raw::set_without_clear(format.get(), &effect.to_le_bytes()).map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// 同時放 DIB（每個程式都看得懂）與 PNG（保留透明，Office、瀏覽器會優先用）。
    pub fn set_image(img: &DynamicImage) -> Result<()> {
        let mut bmp = Vec::new();
        // 點陣圖的透明度很多程式處理得不好，一律存不透明的
        DynamicImage::ImageRgb8(img.to_rgb8()).write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)?;
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
        let _clip = open()?;
        clear()?;
        raw::set_bitmap(&bmp).map_err(|e| anyhow::anyhow!("{e}"))?;
        if let Some(format) = raw::register_format("PNG") {
            let _ = raw::set_without_clear(format.get(), &png);
        }
        Ok(())
    }

    /// 清空剪貼簿（剪下的檔案貼上後，跟檔案總管一樣清掉，免得再貼一次）。
    pub fn clear_all() -> Result<()> {
        let _clip = open()?;
        clear()
    }

    pub fn get() -> Result<Content> {
        let _clip = open()?;
        if raw::is_format_avail(formats::CF_HDROP) {
            let mut paths = Vec::new();
            raw::get_file_list_path(&mut paths).map_err(|e| anyhow::anyhow!("{e}"))?;
            // 檔案總管剪下時會放「Preferred DropEffect」= DROPEFFECT_MOVE（2）
            let cut = raw::register_format("Preferred DropEffect")
                .filter(|f| raw::is_format_avail(f.get()))
                .and_then(|f| {
                    let mut effect = Vec::new();
                    raw::get_vec(f.get(), &mut effect).ok()?;
                    Some(effect.get(..4)?.try_into().map(u32::from_le_bytes).ok()? & 2 != 0)
                })
                .unwrap_or(false);
            return Ok(Content::Files { paths, cut });
        }
        if let Some(format) = raw::register_format("PNG").filter(|f| raw::is_format_avail(f.get())) {
            let mut png = Vec::new();
            if raw::get_vec(format.get(), &mut png).is_ok() {
                if let Ok(img) = image::load_from_memory_with_format(&png, image::ImageFormat::Png) {
                    return Ok(Content::Image(img));
                }
            }
        }
        if raw::is_format_avail(formats::CF_DIB) || raw::is_format_avail(formats::CF_BITMAP) {
            let mut bmp = Vec::new();
            raw::get_bitmap(&mut bmp).map_err(|e| anyhow::anyhow!("{e}"))?;
            let img = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).context("剪貼簿的影像格式看不懂")?;
            return Ok(Content::Image(img));
        }
        Ok(Content::Empty)
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn set_files(_: &[PathBuf], _: bool) -> Result<()> {
        anyhow::bail!("這個平台不支援")
    }
    pub fn set_image(_: &DynamicImage) -> Result<()> {
        anyhow::bail!("這個平台不支援")
    }
    pub fn get() -> Result<Content> {
        Ok(Content::Empty)
    }
    pub fn clear_all() -> Result<()> {
        Ok(())
    }
}

pub use imp::{clear_all, get, set_files, set_image};

/// 偵測到 Ctrl+V（剪貼簿不是文字時 egui 收不到事件，改在 Windows 訊息迴圈攔截按鍵）。
static PASTE_KEY: AtomicBool = AtomicBool::new(false);

/// 取走「有按 Ctrl+V」的旗標，每一格呼叫一次。
pub fn take_paste_key() -> bool {
    PASTE_KEY.swap(false, Ordering::Relaxed)
}

/// 標記按了 Ctrl+V（訊息攔截與測試用）。
pub fn request_paste() {
    PASTE_KEY.store(true, Ordering::Relaxed);
}

/// winit 的訊息攔截：看到 Ctrl+V 按下（不含 Alt、不是按住重複）就立旗標，訊息照常往下送。
#[cfg(windows)]
pub fn msg_hook(msg: *const std::ffi::c_void) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{MSG, WM_KEYDOWN};
    extern "system" {
        fn GetKeyState(key: i32) -> i16;
    }
    const VK_V: usize = 0x56;
    const VK_CONTROL: i32 = 0x11;
    const VK_MENU: i32 = 0x12;
    let msg = unsafe { &*(msg as *const MSG) };
    if msg.message == WM_KEYDOWN && msg.wParam.0 == VK_V && (msg.lParam.0 >> 30) & 1 == 0 {
        let down = |vk| unsafe { GetKeyState(vk) } < 0;
        if down(VK_CONTROL) && !down(VK_MENU) {
            request_paste();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    /// 手動測試（會蓋掉剪貼簿）：`cargo test clipboard -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn 手動_放檔案再讀回() {
        let p = std::env::temp_dir().join("hosee-clip-test.txt");
        std::fs::write(&p, b"x").unwrap();
        println!("set_files: {:?}", super::set_files(std::slice::from_ref(&p), false).err());
        match super::get() {
            Ok(super::Content::Files { paths, cut }) => println!("get: files {paths:?} cut {cut}"),
            Ok(super::Content::Image(_)) => println!("get: image"),
            Ok(super::Content::Empty) => println!("get: empty"),
            Err(e) => println!("get err: {e:#}"),
        }
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::new(10, 10));
        println!("set_image: {:?}", super::set_image(&img).err());
        {
            let _c = clipboard_win::Clipboard::new_attempts(10).unwrap();
            let formats: Vec<String> = clipboard_win::raw::EnumFormats::new().map(|f| format!("{f}:{:?}", clipboard_win::raw::format_name_big(f))).collect();
            println!("formats: {formats:?}");
        }
        match super::get() {
            Ok(super::Content::Image(i)) => println!("get: image {}x{}", i.width(), i.height()),
            Ok(super::Content::Files { paths, .. }) => println!("get: files {paths:?}"),
            Ok(super::Content::Empty) => println!("get: empty"),
            Err(e) => println!("get err: {e:#}"),
        }
    }

    /// 手動（會蓋掉剪貼簿）：剪下後讀回來要是 cut
    #[test]
    #[ignore]
    fn 手動_剪下再讀回() {
        let p = std::env::temp_dir().join("hosee-clip-cut.txt");
        std::fs::write(&p, b"x").unwrap();
        super::set_files(std::slice::from_ref(&p), true).unwrap();
        assert!(matches!(super::get(), Ok(super::Content::Files { cut: true, .. })));
        super::set_files(std::slice::from_ref(&p), false).unwrap();
        assert!(matches!(super::get(), Ok(super::Content::Files { cut: false, .. })));
    }

    /// 手動：先在剪貼簿放剪下的檔案，再 `cargo test clipboard::tests::手動_讀 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn 手動_讀剪貼簿() {
        match super::get() {
            Ok(super::Content::Files { paths, cut }) => println!("get: files {paths:?} cut {cut}"),
            Ok(super::Content::Image(_)) => println!("get: image"),
            Ok(super::Content::Empty) => println!("get: empty"),
            Err(e) => println!("get err: {e:#}"),
        }
    }
}
