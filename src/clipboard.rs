//! 剪貼簿：檔案清單（跟檔案總管互通）與影像。

use std::path::PathBuf;

use anyhow::{Context, Result};
use image::DynamicImage;

pub enum Content {
    Files(Vec<PathBuf>),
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

    pub fn set_files(paths: &[PathBuf]) -> Result<()> {
        let list: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let _clip = open()?;
        raw::set_file_list(&list).map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// 同時放 DIB（每個程式都看得懂）與 PNG（保留透明，Office、瀏覽器會優先用）。
    pub fn set_image(img: &DynamicImage) -> Result<()> {
        let mut bmp = Vec::new();
        // 點陣圖的透明度很多程式處理得不好，一律存不透明的
        DynamicImage::ImageRgb8(img.to_rgb8()).write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)?;
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
        let _clip = open()?;
        raw::set_bitmap(&bmp).map_err(|e| anyhow::anyhow!("{e}"))?;
        if let Some(format) = raw::register_format("PNG") {
            let _ = raw::set_without_clear(format.get(), &png);
        }
        Ok(())
    }

    pub fn get() -> Result<Content> {
        let _clip = open()?;
        if raw::is_format_avail(formats::CF_HDROP) {
            let mut paths = Vec::new();
            raw::get_file_list_path(&mut paths).map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(Content::Files(paths));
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
    pub fn set_files(_: &[PathBuf]) -> Result<()> {
        anyhow::bail!("這個平台不支援")
    }
    pub fn set_image(_: &DynamicImage) -> Result<()> {
        anyhow::bail!("這個平台不支援")
    }
    pub fn get() -> Result<Content> {
        Ok(Content::Empty)
    }
}

pub use imp::{get, set_files, set_image};
