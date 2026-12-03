//! Windows Imaging Component 解碼器：HEIC／HEIF／AVIF 與 RAW 的後備方案。
//!
//! 格式支援來自系統裝的編解碼器（HEIF 影像延伸模組、AV1 視訊延伸模組、RAW 影像延伸模組），
//! 沒裝的電腦會回錯誤，畫面上顯示「無法讀取」。

use std::path::Path;

use anyhow::{Context, Result};
use image::{DynamicImage, RgbaImage};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToUInt16, PROPVARIANT};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

thread_local! {
    // 每條執行緒要先初始化 COM 才能用 WIC；UI 執行緒已由視窗程式庫初始化（STA），這裡回傳失敗也沒關係
    static COM: () = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    };
}

fn factory() -> Result<IWICImagingFactory> {
    COM.with(|_| {});
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.context("無法建立 WIC")
}

/// EXIF 方向（1～8）。HEIF 解碼器給的像素沒有轉正，要自己照這個值轉。
fn orientation(frame: &IWICBitmapFrameDecode) -> Option<u8> {
    unsafe {
        let reader = frame.GetMetadataQueryReader().ok()?;
        let mut value = PROPVARIANT::default();
        reader.GetMetadataByName(w!("System.Photo.Orientation"), &mut value).ok()?;
        let result = PropVariantToUInt16(&value).ok();
        let _ = PropVariantClear(&mut value);
        result.map(|v| v as u8).filter(|v| (1..=8).contains(v))
    }
}

/// 解碼，`max_side` 有值時直接在解碼器端縮到最長邊不小於它（縮圖用，快很多）。
/// 回傳（已轉正的影像, 原圖轉正後的尺寸）。
pub fn decode(path: &Path, bytes: Option<&[u8]>, max_side: Option<u32>) -> Result<(DynamicImage, (u32, u32))> {
    let factory = factory()?;
    unsafe {
        let decoder = match bytes {
            Some(bytes) => {
                let stream = factory.CreateStream()?;
                stream.InitializeFromMemory(bytes)?;
                factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            }
            None => factory.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand),
        }
        .with_context(|| format!("系統沒有能讀取 {} 的編解碼器", path.display()))?;
        // 有些格式（例如 DNG）第一個 frame 是小預覽圖，挑像素最多的那個
        let count = decoder.GetFrameCount().unwrap_or(1).clamp(1, 8);
        let mut best = None;
        for i in 0..count {
            let Ok(frame) = decoder.GetFrame(i) else { continue };
            let (mut w, mut h) = (0u32, 0u32);
            if frame.GetSize(&mut w, &mut h).is_ok() && best.as_ref().is_none_or(|(_, bw, bh)| w as u64 * h as u64 > *bw as u64 * *bh as u64) {
                best = Some((frame, w, h));
            }
        }
        let (frame, w, h) = best.context("讀不到影像")?;
        anyhow::ensure!(w > 0 && h > 0, "影像尺寸為 0");

        let mut source: IWICBitmapSource = frame.clone().into();
        if let Some(max_side) = max_side.filter(|&m| w.max(h) > m) {
            let scale = max_side as f64 / w.max(h) as f64;
            let (sw, sh) = (((w as f64 * scale).ceil() as u32).max(1), ((h as f64 * scale).ceil() as u32).max(1));
            let scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(&source, sw, sh, WICBitmapInterpolationModeFant)?;
            source = scaler.into();
        }
        let converted = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &source)?;
        let (mut cw, mut ch) = (0u32, 0u32);
        converted.GetSize(&mut cw, &mut ch)?;
        let stride = cw * 4;
        let mut buf = vec![0u8; stride as usize * ch as usize];
        converted.CopyPixels(std::ptr::null(), stride, &mut buf)?;
        let mut img = DynamicImage::ImageRgba8(RgbaImage::from_raw(cw, ch, buf).context("WIC 像素資料長度不符")?);

        let mut orig = (w, h);
        if let Some(o) = orientation(&frame).and_then(image::metadata::Orientation::from_exif) {
            img.apply_orientation(o);
            if img.width() != cw {
                orig = (h, w);
            }
        }
        Ok((img, orig))
    }
}

#[cfg(test)]
mod tests {
    /// 手動測試：`HOSEE_WIC_SAMPLE=<檔案> cargo test wic -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn 手動解碼樣本() {
        let path = std::path::PathBuf::from(std::env::var("HOSEE_WIC_SAMPLE").unwrap());
        match super::decode(&path, None, None) {
            Ok((img, orig)) => println!("OK {}x{} orig {:?}", img.width(), img.height(), orig),
            Err(e) => println!("ERR {e:#}"),
        }
    }
}
