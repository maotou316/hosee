//! 影像解碼層。
//!
//! ACDSee 把每種格式做成一個 `.apl` 外掛（其實是 DLL），統一匯出
//! `IDP_GetImageInfo`／`IDP_OpenImage`／`IDP_PageDecode` 等函式。
//! 這裡用 `Decoder` trait 對應同一個概念：主程式只認介面，不認格式。

use std::path::Path;

use anyhow::{Context, Result};
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage};

/// 影像基本資訊（對應 `IDP_GetImageInfo`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
}

/// 解碼器介面（對應 ACDSee 的 IDP 外掛介面）。
pub trait Decoder: Send + Sync {
    fn name(&self) -> &'static str;
    /// 支援的副檔名（小寫、不含點）。
    fn extensions(&self) -> &'static [&'static str];
    /// 只讀檔頭取得尺寸，不解碼像素。
    fn info(&self, path: &Path) -> Result<ImageInfo>;
    /// 完整解碼，並已套用 EXIF 方向。
    fn decode(&self, path: &Path) -> Result<DynamicImage>;
}

/// 內建解碼器：包裝 `image` crate（對應 ACDSee 的 `IDE_ACDStd.apl` 標準格式外掛）。
pub struct StdDecoder;

impl Decoder for StdDecoder {
    fn name(&self) -> &'static str {
        "std"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &[
            "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "dib", "tif", "tiff", "webp", "ico",
            "tga", "pnm", "pbm", "pgm", "ppm", "qoi", "hdr", "dds",
        ]
    }

    fn info(&self, path: &Path) -> Result<ImageInfo> {
        let (width, height) = ImageReader::open(path)
            .with_context(|| format!("無法開啟 {}", path.display()))?
            .with_guessed_format()?
            .into_dimensions()?;
        Ok(ImageInfo { width, height })
    }

    fn decode(&self, path: &Path) -> Result<DynamicImage> {
        let mut reader = ImageReader::open(path)
            .with_context(|| format!("無法開啟 {}", path.display()))?
            .with_guessed_format()?;
        reader.no_limits();
        let mut decoder = reader.into_decoder()?;
        // 相機直拍的照片靠 EXIF Orientation 標記方向，不轉會躺著
        let orientation = decoder.orientation()?;
        let mut img = DynamicImage::from_decoder(decoder)?;
        img.apply_orientation(orientation);
        Ok(img)
    }
}

static DECODERS: &[&dyn Decoder] = &[&StdDecoder];

/// 依副檔名找解碼器（對應 ACDSee 啟動時掃 PlugIns 目錄建立的格式對照表）。
pub fn decoder_for(path: &Path) -> Option<&'static dyn Decoder> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    DECODERS
        .iter()
        .copied()
        .find(|d| d.extensions().contains(&ext.as_str()))
}

pub fn is_supported(path: &Path) -> bool {
    decoder_for(path).is_some()
}

pub fn decode(path: &Path) -> Result<DynamicImage> {
    decoder_for(path)
        .with_context(|| format!("不支援的格式：{}", path.display()))?
        .decode(path)
}

pub fn info(path: &Path) -> Result<ImageInfo> {
    decoder_for(path)
        .with_context(|| format!("不支援的格式：{}", path.display()))?
        .info(path)
}

fn exif_orientation(path: &Path) -> Option<image::metadata::Orientation> {
    let file = std::fs::File::open(path).ok()?;
    let exif = exif::Reader::new().read_from_container(&mut std::io::BufReader::new(file)).ok()?;
    let value = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?.value.get_uint(0)?;
    image::metadata::Orientation::from_exif(value as u8)
}

/// JPEG 專用的快速路徑：解碼時就直接縮成 1/2、1/4 或 1/8（DCT 縮放），
/// 不必先解出完整的幾千萬像素。回傳的影像最長邊不小於 `max_side`（除非原圖本來就比較小）。
fn decode_jpeg_scaled(path: &Path, max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut decoder = jpeg_decoder::Decoder::new(file);
    decoder.read_info()?;
    let info = decoder.info().context("讀不到 JPEG 檔頭")?;
    let (w, h) = (info.width as u32, info.height as u32);
    let longest = w.max(h).max(1);
    let fit = |v: u32| if longest <= max_side { v } else { (v as u64 * max_side as u64).div_ceil(longest as u64) as u32 };
    let (sw, sh) = decoder.scale(fit(w).max(1) as u16, fit(h).max(1) as u16)?;
    let pixels = decoder.decode()?;
    let (sw, sh) = (sw as u32, sh as u32);
    let format = decoder.info().context("讀不到 JPEG 檔頭")?.pixel_format;
    let mut img = match format {
        jpeg_decoder::PixelFormat::RGB24 => DynamicImage::ImageRgb8(RgbImage::from_raw(sw, sh, pixels).context("JPEG 資料長度不符")?),
        jpeg_decoder::PixelFormat::L8 => DynamicImage::ImageLuma8(image::GrayImage::from_raw(sw, sh, pixels).context("JPEG 資料長度不符")?),
        _ => anyhow::bail!("快速路徑不處理這種 JPEG 像素格式"),
    };
    let mut orig = (w, h);
    if let Some(orientation) = exif_orientation(path) {
        img.apply_orientation(orientation);
        // 轉了 90 度的照片，寬高要對調
        if img.width() == sh && img.height() == sw && sw != sh {
            orig = (h, w);
        }
    }
    Ok((img, orig))
}

/// 為了做縮圖而解碼：不需要完整解析度，只保證最長邊不小於 `max_side`。
/// 回傳（影像, 原圖尺寸）。JPEG 走縮小解碼，其他格式或快速路徑失敗時照常完整解碼。
pub fn decode_for_thumb(path: &Path, max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif") {
        if let Ok(result) = decode_jpeg_scaled(path, max_side) {
            return Ok(result);
        }
    }
    let img = decode(path)?;
    let orig = (img.width(), img.height());
    Ok((img, orig))
}

/// 把影像等比例縮到最長邊不超過 `max_side`，並把透明區域壓到深灰底，
/// 產出可直接存成 JPEG 的 RGB 縮圖。
pub fn thumbnail_rgb(img: &DynamicImage, max_side: u32) -> RgbImage {
    let small = if img.width() > max_side || img.height() > max_side {
        img.thumbnail(max_side, max_side)
    } else {
        img.clone()
    };
    if !small.color().has_alpha() {
        return small.to_rgb8();
    }
    const BG: [u32; 3] = [40, 40, 40];
    let rgba = small.to_rgba8();
    let mut out = RgbImage::new(rgba.width(), rgba.height());
    for (src, dst) in rgba.pixels().zip(out.pixels_mut()) {
        let a = src[3] as u32;
        for c in 0..3 {
            dst[c] = ((src[c] as u32 * a + BG[c] * (255 - a)) / 255) as u8;
        }
    }
    out
}

/// 把縮圖編成 JPEG（ACDSee 的 Thumb 表同樣存 JPEG）。
pub fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(16 * 1024);
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode_image(img)?;
    Ok(buf)
}

/// 找一個還沒被用掉的檔名：`照片_crop.jpg`、`照片_crop2.jpg`…
fn unique_sibling(src: &Path, suffix: &str, ext: &str) -> std::path::PathBuf {
    let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = src.parent().unwrap_or(Path::new("."));
    (1u32..)
        .map(|n| {
            let number = if n == 1 { String::new() } else { n.to_string() };
            dir.join(format!("{stem}{suffix}{number}.{ext}"))
        })
        .find(|p| !p.exists())
        .expect("檔名序號不會用完")
}

/// 裁切並另存新檔，原檔不動。
///
/// 座標是「畫面上看到的方向」：先套 EXIF 方向、再順時針轉 `quarter_turns` 個 90 度之後的像素座標。
/// 回傳新檔路徑（原檔名加 `_crop`）。不能寫回的格式改存 PNG。
pub fn crop_to_file(src: &Path, quarter_turns: u8, x: u32, y: u32, w: u32, h: u32) -> Result<std::path::PathBuf> {
    let img = decode(src)?;
    let img = match quarter_turns % 4 {
        1 => img.rotate90(),
        2 => img.rotate180(),
        3 => img.rotate270(),
        _ => img,
    };
    let inside = x.checked_add(w).is_some_and(|r| r <= img.width()) && y.checked_add(h).is_some_and(|b| b <= img.height());
    anyhow::ensure!(w > 0 && h > 0 && inside, "裁切範圍超出影像（{}x{}）", img.width(), img.height());
    let out = img.crop_imm(x, y, w, h);

    const WRITABLE: &[&str] = &["jpg", "jpeg", "png", "bmp", "tif", "tiff", "webp", "qoi", "tga"];
    let ext = src.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let ext = if WRITABLE.contains(&ext.as_str()) { ext.as_str() } else { "png" };
    let dest = unique_sibling(src, "_crop", ext);

    let result: Result<()> = (|| {
        match ext {
            "jpg" | "jpeg" => {
                let file = std::io::BufWriter::new(std::fs::File::create(&dest)?);
                image::codecs::jpeg::JpegEncoder::new_with_quality(file, 92).encode_image(&out.to_rgb8())?;
            }
            // PNG、TIFF 能存 16 位元，保留原本的位元深度
            "png" | "tif" | "tiff" => out.save(&dest)?,
            _ if out.color().has_alpha() => out.to_rgba8().save(&dest)?,
            _ => out.to_rgb8().save(&dest)?,
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&dest);
        return Err(e.context(format!("無法寫入 {}", dest.display())));
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, Rgb, RgbImage};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hosee-decode-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn jpeg縮小解碼_尺寸夠用且回報原圖尺寸() {
        let dir = temp_dir("scaled");
        let jpg = dir.join("big.jpg");
        // 左半紅、右半藍，縮小後還認得出來
        RgbImage::from_fn(4000, 3000, |x, _| if x < 2000 { Rgb([220, 20, 20]) } else { Rgb([20, 20, 220]) })
            .save_with_format(&jpg, image::ImageFormat::Jpeg)
            .unwrap();

        let (img, orig) = decode_for_thumb(&jpg, 1024).unwrap();
        assert_eq!(orig, (4000, 3000));
        // 4000 的 1/2 是 2000（夠 1024），1/4 是 1000（不夠），所以應該選 1/2
        assert_eq!(img.dimensions(), (2000, 1500));
        let left = img.get_pixel(200, 700).0;
        let right = img.get_pixel(1800, 700).0;
        assert!(left[0] > 180 && left[2] < 80, "{left:?}");
        assert!(right[2] > 180 && right[0] < 80, "{right:?}");

        // 要很小的縮圖時用到 1/8
        assert_eq!(decode_for_thumb(&jpg, 256).unwrap().0.dimensions(), (500, 375));
        // 原圖比需求小就不縮
        let small = dir.join("small.jpg");
        RgbImage::new(300, 200).save_with_format(&small, image::ImageFormat::Jpeg).unwrap();
        assert_eq!(decode_for_thumb(&small, 1024).unwrap().0.dimensions(), (300, 200));
        // 非 JPEG 走一般解碼
        let png = dir.join("p.png");
        RgbImage::new(120, 80).save(&png).unwrap();
        let (img, orig) = decode_for_thumb(&png, 64).unwrap();
        assert_eq!((img.dimensions(), orig), ((120, 80), (120, 80)));
        // 副檔名是 jpg 但內容壞掉要回錯誤
        let bad = dir.join("bad.jpg");
        std::fs::write(&bad, b"nope").unwrap();
        assert!(decode_for_thumb(&bad, 256).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 裁切另存新檔_原檔不動_檔名不重複() {
        let dir = temp_dir("crop");
        let src = dir.join("a.png");
        // 每個像素的顏色記著自己的座標，方便確認裁到的是哪一塊
        RgbImage::from_fn(100, 50, |x, y| Rgb([x as u8, y as u8, 0])).save(&src).unwrap();
        let before = std::fs::read(&src).unwrap();

        let out = crop_to_file(&src, 0, 10, 20, 30, 15).unwrap();
        assert_eq!(out, dir.join("a_crop.png"));
        let img = image::open(&out).unwrap();
        assert_eq!(img.dimensions(), (30, 15));
        assert_eq!(img.get_pixel(0, 0).0[..2], [10, 20]);
        assert_eq!(img.get_pixel(29, 14).0[..2], [39, 34]);
        assert_eq!(std::fs::read(&src).unwrap(), before);

        assert_eq!(crop_to_file(&src, 0, 0, 0, 5, 5).unwrap(), dir.join("a_crop2.png"));

        // 超出範圍、零面積都要拒絕，而且不能留下空檔
        assert!(crop_to_file(&src, 0, 90, 0, 20, 10).is_err());
        assert!(crop_to_file(&src, 0, 0, 0, 0, 10).is_err());
        assert!(crop_to_file(&src, 0, u32::MAX, 0, 2, 2).is_err());
        assert!(!dir.join("a_crop3.png").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 裁切座標跟著畫面上的旋轉方向() {
        let dir = temp_dir("rot");
        let src = dir.join("a.png");
        RgbImage::from_fn(100, 50, |x, y| Rgb([x as u8, y as u8, 0])).save(&src).unwrap();

        // 順時針轉 90 度後畫面是 50x100，左上角是原圖的左下角 (0,49)
        let out = crop_to_file(&src, 1, 0, 0, 50, 100).unwrap();
        let img = image::open(&out).unwrap();
        assert_eq!(img.dimensions(), (50, 100));
        assert_eq!(img.get_pixel(0, 0).0[..2], [0, 49]);
        assert_eq!(img.get_pixel(49, 99).0[..2], [99, 0]);
        // 轉過之後寬只有 50，x 超過就是錯的
        assert!(crop_to_file(&src, 1, 40, 0, 20, 10).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg裁切後仍是jpeg_不能寫回的格式改存png() {
        let dir = temp_dir("fmt");
        let jpg = dir.join("p.JPG");
        RgbImage::from_pixel(64, 64, Rgb([200, 30, 30])).save_with_format(&jpg, image::ImageFormat::Jpeg).unwrap();
        let out = crop_to_file(&jpg, 2, 4, 4, 32, 16).unwrap();
        assert_eq!(out, dir.join("p_crop.jpg"));
        assert_eq!(image::ImageReader::open(&out).unwrap().with_guessed_format().unwrap().format(), Some(image::ImageFormat::Jpeg));
        assert_eq!(image::open(&out).unwrap().dimensions(), (32, 16));

        let ico = dir.join("i.ico");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([0, 255, 0, 128])).save(&ico).unwrap();
        let out = crop_to_file(&ico, 0, 0, 0, 16, 16).unwrap();
        assert_eq!(out, dir.join("i_crop.png"));
        assert_eq!(image::open(&out).unwrap().get_pixel(3, 3).0, [0, 255, 0, 128]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
