//! 影像解碼層。
//!
//! ACDSee 把每種格式做成一個 `.apl` 外掛（其實是 DLL），統一匯出
//! `IDP_GetImageInfo`／`IDP_OpenImage`／`IDP_PageDecode` 等函式。
//! 這裡用 `Decoder` trait 對應同一個概念：主程式只認介面，不認格式。

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageReader, RgbImage, RgbaImage};

use crate::{archive, exifedit};

/// 影像基本資訊（對應 `IDP_GetImageInfo`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
}

/// 解碼器介面（對應 ACDSee 的 IDP 外掛介面）。來源可能是一般檔案，也可能是壓縮檔內的檔案。
pub trait Decoder: Send + Sync {
    fn name(&self) -> &'static str;
    /// 支援的副檔名（小寫、不含點）。
    fn extensions(&self) -> &'static [&'static str];
    /// 完整解碼，並已套用 EXIF 方向。
    fn decode(&self, path: &Path) -> Result<DynamicImage>;
    /// 為了做縮圖而解碼：只保證最長邊不小於 `max_side`。回傳（影像, 原圖尺寸）。
    fn decode_for_thumb(&self, path: &Path, _max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
        let img = self.decode(path)?;
        let orig = (img.width(), img.height());
        Ok((img, orig))
    }
}

fn ext_of(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn is_jpeg_ext(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "jpe" | "jfif")
}

/// 內建解碼器：包裝 `image` crate（對應 ACDSee 的 `IDE_ACDStd.apl` 標準格式外掛）。
pub struct StdDecoder;

impl Decoder for StdDecoder {
    fn name(&self) -> &'static str {
        "std"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &[
            "jpg", "jpeg", "jpe", "jfif", "png", "apng", "gif", "bmp", "dib", "tif", "tiff", "webp", "ico",
            "tga", "pnm", "pbm", "pgm", "ppm", "qoi", "hdr", "dds",
        ]
    }

    fn decode(&self, path: &Path) -> Result<DynamicImage> {
        let mut reader = ImageReader::new(archive::open(path)?).with_guessed_format()?;
        reader.no_limits();
        let mut decoder = reader.into_decoder()?;
        // 相機直拍的照片靠 EXIF Orientation 標記方向，不轉會躺著
        let orientation = decoder.orientation()?;
        let mut img = DynamicImage::from_decoder(decoder)?;
        img.apply_orientation(orientation);
        Ok(img)
    }

    fn decode_for_thumb(&self, path: &Path, max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
        if is_jpeg_ext(&ext_of(path)) {
            if let Ok(result) = decode_jpeg_scaled(archive::open(path)?, max_side, exif_orientation(path)) {
                return Ok(result);
            }
        }
        let img = self.decode(path)?;
        let orig = (img.width(), img.height());
        Ok((img, orig))
    }
}

/// JPEG XL（純 Rust 的 jxl-oxide）。
pub struct JxlDecoder;

impl Decoder for JxlDecoder {
    fn name(&self) -> &'static str {
        "jxl"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["jxl"]
    }

    fn decode(&self, path: &Path) -> Result<DynamicImage> {
        let decoder = jxl_oxide::integration::JxlDecoder::new(archive::open(path)?).context("JPEG XL 檔頭錯誤")?;
        Ok(DynamicImage::from_decoder(decoder)?)
    }
}

/// 相機 RAW：讀檔案裡內嵌的 JPEG 預覽圖，比真的解 RAW 快上百倍；
/// 找不到預覽圖時交給 Windows 的 RAW 影像延伸模組。
pub struct RawDecoder;

/// 在 RAW 檔裡找最大的一張內嵌 JPEG（不含無失真 JPEG，那是感光元件的原始資料）。
/// 回傳（開頭位移, 尺寸）。
pub fn raw_preview(bytes: &[u8]) -> Option<(usize, (u32, u32))> {
    let mut best: Option<(usize, (u32, u32))> = None;
    let mut at = 0;
    let mut tried = 0;
    while let Some(found) = bytes[at..].windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) {
        let start = at + found;
        at = start + 3;
        tried += 1;
        if tried > 256 {
            break;
        }
        let mut decoder = jpeg_decoder::Decoder::new(&bytes[start..]);
        if decoder.read_info().is_err() {
            continue;
        }
        let Some(info) = decoder.info() else { continue };
        if info.coding_process == jpeg_decoder::CodingProcess::Lossless || info.width < 16 || info.height < 16 {
            continue;
        }
        let size = (info.width as u32, info.height as u32);
        if best.is_none_or(|(_, b)| size.0 as u64 * size.1 as u64 > b.0 as u64 * b.1 as u64) {
            best = Some((start, size));
        }
    }
    best
}

fn exif_orientation_of(bytes: &[u8]) -> Option<image::metadata::Orientation> {
    let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(bytes)).ok()?;
    let value = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?.value.get_uint(0)?;
    image::metadata::Orientation::from_exif(value as u8)
}

impl RawDecoder {
    fn preview(&self, path: &Path, max_side: Option<u32>) -> Result<(DynamicImage, (u32, u32))> {
        let bytes = archive::read_all(path)?;
        let found = raw_preview(&bytes);
        let from_preview = |start: usize| {
            decode_jpeg_scaled(std::io::Cursor::new(&bytes[start..]), max_side.unwrap_or(u32::MAX), exif_orientation_of(&bytes))
        };
        // 有些相機（尤其手機的 DNG）只放很小的預覽圖，檢視時太糊；這種情況改請系統真的解 RAW
        let enough = match max_side {
            Some(m) => m / 2,
            None => 1600,
        };
        if let Some((start, _)) = found.filter(|(_, s)| s.0.max(s.1) >= enough) {
            if let Ok(result) = from_preview(start) {
                return Ok(result);
            }
        }
        #[cfg(windows)]
        {
            let in_archive = archive::member(path).is_some();
            let wic = crate::wic::decode(path, in_archive.then_some(bytes.as_slice()), max_side);
            if wic.is_ok() {
                return wic;
            }
        }
        match found {
            Some((start, _)) => from_preview(start),
            None => anyhow::bail!("{} 沒有內嵌預覽圖，系統也無法解碼", path.display()),
        }
    }
}

impl Decoder for RawDecoder {
    fn name(&self) -> &'static str {
        "raw"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &[
            "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "dng", "orf", "rw2", "raf", "pef", "srw", "x3f",
            "3fr", "iiq", "rwl", "mrw", "erf", "kdc", "dcr", "mos",
        ]
    }

    fn decode(&self, path: &Path) -> Result<DynamicImage> {
        self.preview(path, None).map(|(img, _)| img)
    }

    fn decode_for_thumb(&self, path: &Path, max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
        self.preview(path, Some(max_side))
    }
}

/// HEIC／HEIF／AVIF：交給 Windows 的 WIC（需要系統裝了對應的延伸模組）。
#[cfg(windows)]
pub struct WicDecoder;

#[cfg(windows)]
impl WicDecoder {
    fn run(&self, path: &Path, max_side: Option<u32>) -> Result<(DynamicImage, (u32, u32))> {
        match archive::read(path) {
            Some(bytes) => crate::wic::decode(path, Some(&bytes?), max_side),
            None => crate::wic::decode(path, None, max_side),
        }
    }
}

#[cfg(windows)]
impl Decoder for WicDecoder {
    fn name(&self) -> &'static str {
        "wic"
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["heic", "heif", "hif", "avif"]
    }

    fn decode(&self, path: &Path) -> Result<DynamicImage> {
        self.run(path, None).map(|(img, _)| img)
    }

    fn decode_for_thumb(&self, path: &Path, max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
        self.run(path, Some(max_side))
    }
}

/// 影片：取一格當縮圖、檢視時的底圖（播放在 `video::Player`）。壓縮檔裡的影片不支援。
#[cfg(windows)]
pub struct VideoDecoder;

#[cfg(windows)]
impl Decoder for VideoDecoder {
    fn name(&self) -> &'static str {
        "video"
    }

    fn extensions(&self) -> &'static [&'static str] {
        crate::video::EXTENSIONS
    }

    fn decode(&self, path: &Path) -> Result<DynamicImage> {
        crate::video::frame(path, None).map(|(img, _)| img)
    }

    fn decode_for_thumb(&self, path: &Path, max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
        crate::video::frame(path, Some(max_side))
    }
}

#[cfg(windows)]
static DECODERS: &[&dyn Decoder] = &[&StdDecoder, &JxlDecoder, &RawDecoder, &WicDecoder, &VideoDecoder];
#[cfg(not(windows))]
static DECODERS: &[&dyn Decoder] = &[&StdDecoder, &JxlDecoder, &RawDecoder];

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

/// 是不是影片（檢視時要播放，不能旋轉存檔、裁切）。
pub fn is_video(path: &Path) -> bool {
    decoder_for(path).is_some_and(|d| d.name() == "video")
}

pub fn decode(path: &Path) -> Result<DynamicImage> {
    decoder_for(path)
        .with_context(|| format!("不支援的格式：{}", path.display()))?
        .decode(path)
}

pub fn info(path: &Path) -> Result<ImageInfo> {
    let decoder = decoder_for(path).with_context(|| format!("不支援的格式：{}", path.display()))?;
    if decoder.name() == "std" {
        let (width, height) = ImageReader::new(archive::open(path)?).with_guessed_format()?.into_dimensions()?;
        return Ok(ImageInfo { width, height });
    }
    let (_, (width, height)) = decoder.decode_for_thumb(path, 1)?;
    Ok(ImageInfo { width, height })
}

fn exif_orientation(path: &Path) -> Option<image::metadata::Orientation> {
    let mut reader = archive::open(path).ok()?;
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let value = exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?.value.get_uint(0)?;
    image::metadata::Orientation::from_exif(value as u8)
}

/// JPEG 專用的快速路徑：解碼時就直接縮成 1/2、1/4 或 1/8（DCT 縮放），
/// 不必先解出完整的幾千萬像素。回傳的影像最長邊不小於 `max_side`（除非原圖本來就比較小）。
fn decode_jpeg_scaled(reader: impl Read, max_side: u32, orientation: Option<image::metadata::Orientation>) -> Result<(DynamicImage, (u32, u32))> {
    let mut decoder = jpeg_decoder::Decoder::new(reader);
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
    if let Some(orientation) = orientation {
        img.apply_orientation(orientation);
        // 轉了 90 度的照片，寬高要對調
        if img.width() == sh && img.height() == sw && sw != sh {
            orig = (h, w);
        }
    }
    Ok((img, orig))
}

/// 為了做縮圖而解碼：不需要完整解析度，只保證最長邊不小於 `max_side`。
/// 回傳（影像, 原圖尺寸）。
pub fn decode_for_thumb(path: &Path, max_side: u32) -> Result<(DynamicImage, (u32, u32))> {
    decoder_for(path)
        .with_context(|| format!("不支援的格式：{}", path.display()))?
        .decode_for_thumb(path, max_side)
}

/// 動畫的一格。
pub struct Frame {
    pub image: RgbaImage,
    pub delay_ms: u32,
}

/// 所有格子加起來最多佔這麼多記憶體，超過的部分就不播了。
const MAX_ANIMATION_BYTES: usize = 1 << 30;

fn collect_frames(frames: image::Frames<'_>) -> Result<Vec<Frame>> {
    let mut out = Vec::new();
    let mut bytes = 0usize;
    for frame in frames {
        let frame = frame?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let ms = numer.checked_div(denom).unwrap_or(0);
        // 瀏覽器的慣例：太短（0 或 10ms）的延遲當成 100ms，不然會快得不像話
        let delay_ms = if ms < 20 { 100 } else { ms };
        let image = frame.into_buffer();
        bytes += image.as_raw().len();
        out.push(Frame { image, delay_ms });
        if bytes > MAX_ANIMATION_BYTES {
            break;
        }
    }
    Ok(out)
}

fn webp_frames(reader: Box<dyn archive::ReadSeek>) -> Result<Option<Vec<Frame>>> {
    let decoder = image::codecs::webp::WebPDecoder::new(reader)?;
    if !decoder.has_animation() {
        return Ok(None);
    }
    collect_frames(decoder.into_frames()).map(Some)
}

fn png_frames(reader: Box<dyn archive::ReadSeek>) -> Result<Option<Vec<Frame>>> {
    let decoder = image::codecs::png::PngDecoder::new(reader)?;
    if !decoder.is_apng()? {
        return Ok(None);
    }
    collect_frames(decoder.apng()?.into_frames()).map(Some)
}

/// 動畫（GIF、動態 WebP、APNG）解出每一格；不是動畫或只有一格就回 None，照一般影像處理。
pub fn decode_animation(path: &Path) -> Result<Option<Vec<Frame>>> {
    let reader = || archive::open(path);
    let frames = match ext_of(path).as_str() {
        "gif" => collect_frames(image::codecs::gif::GifDecoder::new(reader()?)?.into_frames()).map(Some)?,
        "webp" => webp_frames(reader()?)?,
        "png" | "apng" => png_frames(reader()?)?,
        _ => None,
    };
    Ok(frames.filter(|f| f.len() > 1))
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

    let ext = writable_ext(src);
    let dest = unique_sibling(src, "_crop", ext);
    let bytes = encode_as(&out, ext)?;
    // 原檔的 EXIF（相機、拍攝時間、GPS…）帶過去；像素已經轉正，方向改回 1，內嵌的舊縮圖拿掉
    let exif = source_exif(src).and_then(|t| exifedit::set_orientation(&t, 1).ok()).and_then(|t| exifedit::strip_thumbnail(&t).ok());
    let bytes = match (ext, exif) {
        ("jpg" | "jpeg", Some(tiff)) => exifedit::jpeg_set_exif(&bytes, &tiff).unwrap_or(bytes),
        ("png", Some(tiff)) => exifedit::png_set_exif(&bytes, &tiff).unwrap_or(bytes),
        _ => bytes,
    };
    if let Err(e) = std::fs::write(&dest, &bytes) {
        let _ = std::fs::remove_file(&dest);
        return Err(anyhow::Error::from(e).context(format!("無法寫入 {}", dest.display())));
    }
    Ok(dest)
}

/// 能寫回的格式（小寫副檔名）；其他格式另存時改存 PNG。
const WRITABLE: &[&str] = &["jpg", "jpeg", "png", "bmp", "tif", "tiff", "webp", "qoi", "tga"];

/// 這個格式能不能自己重新編碼存回（不能的話旋轉存回要交給系統改方向欄位）。
pub fn can_reencode(path: &Path) -> bool {
    WRITABLE.contains(&ext_of(path).as_str())
}

fn writable_ext(path: &Path) -> &'static str {
    let ext = ext_of(path);
    WRITABLE.iter().copied().find(|w| *w == ext).unwrap_or("png")
}

/// 依副檔名編碼成檔案內容。
fn encode_as(img: &DynamicImage, ext: &str) -> Result<Vec<u8>> {
    let mut buf = std::io::Cursor::new(Vec::new());
    match ext {
        "jpg" | "jpeg" => image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 92).encode_image(&img.to_rgb8())?,
        // PNG、TIFF 能存 16 位元，保留原本的位元深度
        "png" => img.write_to(&mut buf, image::ImageFormat::Png)?,
        "tif" | "tiff" => img.write_to(&mut buf, image::ImageFormat::Tiff)?,
        other => {
            let format = image::ImageFormat::from_extension(other).context("不支援寫入這種格式")?;
            if img.color().has_alpha() {
                DynamicImage::ImageRgba8(img.to_rgba8()).write_to(&mut buf, format)?
            } else {
                DynamicImage::ImageRgb8(img.to_rgb8()).write_to(&mut buf, format)?
            }
        }
    }
    Ok(buf.into_inner())
}

/// 原檔的 EXIF（TIFF 本體）。TIFF／RAW 整個檔案就是 TIFF 結構，太大放不進 JPEG，略過。
fn source_exif(src: &Path) -> Option<Vec<u8>> {
    let mut reader = archive::open(src).ok()?;
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let buf = exif.buf();
    (buf.len() < 60_000).then(|| buf.to_vec())
}

/// 把畫面上的旋轉存回檔案。
/// JPEG 只改 EXIF 的方向欄位，影像資料一個位元組都不動（無失真）；
/// 其他能寫回的格式把像素轉好重新存檔（這些格式的編碼器都是無失真的）。
pub fn rotate_file(path: &Path, quarter_turns: u8) -> Result<()> {
    let turns = quarter_turns % 4;
    anyhow::ensure!(turns != 0, "沒有旋轉");
    let ext = ext_of(path);
    if is_jpeg_ext(&ext) {
        let bytes = std::fs::read(path)?;
        let tiff = exifedit::jpeg_exif(&bytes).map(<[u8]>::to_vec).unwrap_or_else(|| exifedit::minimal(1));
        let current = exifedit::orientation(&tiff).unwrap_or(1);
        let tiff = exifedit::set_orientation(&tiff, exifedit::compose_orientation(current, turns))?;
        crate::fileops::write_replace(path, &exifedit::jpeg_set_exif(&bytes, &tiff)?)?;
        return Ok(());
    }
    // TIFF、HEIC、AVIF、RAW 等：交給 Windows 屬性系統改方向欄位，不重新編碼，其他中繼資料都留著
    #[cfg(windows)]
    if !WRITABLE.contains(&ext.as_str()) || matches!(ext.as_str(), "tif" | "tiff") {
        crate::wic::rewrite_orientation(path, |current| exifedit::compose_orientation(current, turns))?;
        return Ok(());
    }
    anyhow::ensure!(WRITABLE.contains(&ext.as_str()), "{} 格式不能存回，請用裁切另存新檔", ext.to_uppercase());
    // 其餘重新存檔：先確認不會丟掉東西
    let bytes = std::fs::read(path)?;
    let animated = match ext.as_str() {
        "png" => png_has_chunk(&bytes, b"acTL"),
        "webp" => webp_chunks(&bytes).iter().any(|c| c == b"ANIM"),
        _ => false,
    };
    anyhow::ensure!(!animated, "動畫存回會只剩第一格，請用裁切另存新檔");
    if ext == "webp" {
        let chunks = webp_chunks(&bytes);
        anyhow::ensure!(!chunks.iter().any(|c| c == b"VP8 "), "有失真壓縮的 WebP 重新存檔會變大好幾倍，請用裁切另存新檔");
        anyhow::ensure!(
            !chunks.iter().any(|c| c == b"EXIF" || c == b"ICCP" || c == b"XMP "),
            "這個 WebP 帶有 EXIF 或色彩描述檔，重新存檔會遺失，請用裁切另存新檔"
        );
    }
    let img = decode(path)?;
    let img = match turns {
        1 => img.rotate90(),
        2 => img.rotate180(),
        _ => img.rotate270(),
    };
    let out = if ext == "png" {
        // PNG 帶回色彩描述檔與 EXIF（方向改回正常，像素已經轉好了）
        let mut buf = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut buf);
        if let Some(icc) = png_icc(&bytes) {
            let _ = image::ImageEncoder::set_icc_profile(&mut encoder, icc);
        }
        let icc = png_icc(&bytes).is_some();
        img.write_with_encoder(encoder)?;
        // 色彩與解析度、文字說明區塊照抄（有色彩描述檔時 sRGB 不能並存）
        let mut kinds: Vec<&[u8; 4]> = vec![b"gAMA", b"cHRM", b"pHYs", b"tEXt", b"iTXt", b"zTXt"];
        if !icc {
            kinds.push(b"sRGB");
        }
        let buf = png_copy_chunks(&bytes, buf, &kinds);
        match source_exif(path).and_then(|t| exifedit::set_orientation(&t, 1).ok()).and_then(|t| exifedit::strip_thumbnail(&t).ok()) {
            Some(tiff) => exifedit::png_set_exif(&buf, &tiff)?,
            None => buf,
        }
    } else {
        encode_as(&img, &ext)?
    };
    crate::fileops::write_replace(path, &out)
}

/// PNG 裡有沒有某種區塊。
fn png_has_chunk(png: &[u8], kind: &[u8; 4]) -> bool {
    let mut at = 8;
    while at + 8 <= png.len() {
        let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        if &png[at + 4..at + 8] == kind {
            return true;
        }
        at = at.saturating_add(12).saturating_add(len);
    }
    false
}

/// 把 `src` 裡這幾種區塊照抄到 `out` 的第一個 IDAT 之前（`out` 已有的同種區塊不重複放）。
fn png_copy_chunks(src: &[u8], out: Vec<u8>, kinds: &[&[u8; 4]]) -> Vec<u8> {
    let chunks = |png: &[u8]| -> Vec<(usize, usize, [u8; 4])> {
        let mut list = Vec::new();
        let mut at = 8;
        while at + 12 <= png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let end = at.saturating_add(12).saturating_add(len);
            if end > png.len() {
                break;
            }
            list.push((at, end, png[at + 4..at + 8].try_into().unwrap()));
            at = end;
        }
        list
    };
    let have: Vec<[u8; 4]> = chunks(&out).iter().map(|c| c.2).collect();
    let extra: Vec<u8> = chunks(src)
        .into_iter()
        .filter(|(_, _, kind)| kinds.contains(&kind) && (kind.starts_with(b"t") || kind.starts_with(b"i") || kind.starts_with(b"z") || !have.contains(kind)))
        .flat_map(|(start, end, _)| src[start..end].to_vec())
        .collect();
    match chunks(&out).iter().find(|c| &c.2 == b"IDAT") {
        Some(&(idat, _, _)) if !extra.is_empty() => [&out[..idat], &extra[..], &out[idat..]].concat(),
        _ => out,
    }
}

/// PNG 的色彩描述檔。
fn png_icc(png: &[u8]) -> Option<Vec<u8>> {
    use image::ImageDecoder;
    let mut decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(png)).ok()?;
    decoder.icc_profile().ok().flatten()
}

/// WebP（RIFF）裡各區塊的代號。
fn webp_chunks(webp: &[u8]) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    if webp.len() < 12 || &webp[..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
        return out;
    }
    let mut at = 12;
    while at + 8 <= webp.len() {
        out.push(webp[at..at + 4].try_into().unwrap());
        let len = u32::from_le_bytes(webp[at + 4..at + 8].try_into().unwrap()) as usize;
        at = at.saturating_add(8).saturating_add(len).saturating_add(len & 1);
    }
    out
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

    fn jpeg_with_exif(path: &std::path::Path, w: u32, h: u32, tiff: &[u8]) {
        let img = RgbImage::from_fn(w, h, |x, _| if x < w / 2 { Rgb([250, 0, 0]) } else { Rgb([0, 0, 250]) });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95).encode_image(&img).unwrap();
        std::fs::write(path, crate::exifedit::jpeg_set_exif(&jpeg, tiff).unwrap()).unwrap();
    }

    #[test]
    fn jpeg旋轉存回只改exif方向_影像資料不變() {
        let dir = temp_dir("rotate");
        let jpg = dir.join("r.jpg");
        jpeg_with_exif(&jpg, 40, 20, &crate::exifedit::minimal(1));
        let pixels_before = image::load_from_memory(&std::fs::read(&jpg).unwrap()).unwrap();

        rotate_file(&jpg, 1).unwrap();
        let img = decode(&jpg).unwrap();
        assert_eq!(img.dimensions(), (20, 40));
        // 左上角原本是紅色那半邊的頂端，順時針轉 90 度後到了右上角
        assert!(img.get_pixel(19, 0).0[0] > 200);
        // 原始像素一模一樣（只動了 EXIF）
        let raw = image::load_from_memory_with_format(&std::fs::read(&jpg).unwrap(), image::ImageFormat::Jpeg).unwrap();
        assert_eq!(raw.as_bytes(), pixels_before.as_bytes());

        rotate_file(&jpg, 3).unwrap();
        assert_eq!(decode(&jpg).unwrap().dimensions(), (40, 20));
        // 沒有 EXIF 的 JPEG 也行
        let bare = dir.join("bare.jpg");
        RgbImage::new(8, 4).save(&bare).unwrap();
        rotate_file(&bare, 2).unwrap();
        assert_eq!(decode(&bare).unwrap().dimensions(), (8, 4));
        // PNG 重新存檔
        let png = dir.join("p.png");
        RgbImage::from_fn(6, 3, |x, y| Rgb([x as u8, y as u8, 0])).save(&png).unwrap();
        rotate_file(&png, 1).unwrap();
        let img = decode(&png).unwrap();
        assert_eq!(img.dimensions(), (3, 6));
        assert_eq!(img.get_pixel(2, 0).0[..2], [0, 0]);
        // 不能寫回的格式要拒絕
        let ico = dir.join("i.ico");
        image::RgbaImage::new(16, 16).save(&ico).unwrap();
        assert!(rotate_file(&ico, 1).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 裁切另存保留exif_方向改回1() {
        let dir = temp_dir("cropexif");
        let src = dir.join("c.jpg");
        // 原檔方向是 6（要順時針轉 90 度）
        let tiff = crate::exifedit::set_orientation(&crate::exifedit::minimal(6), 6).unwrap();
        jpeg_with_exif(&src, 40, 20, &tiff);
        assert_eq!(decode(&src).unwrap().dimensions(), (20, 40));
        let out = crop_to_file(&src, 0, 0, 0, 10, 30).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let exif = crate::exifedit::jpeg_exif(&bytes).expect("要帶著 EXIF");
        assert_eq!(crate::exifedit::orientation(exif), Some(1));
        assert_eq!(decode(&out).unwrap().dimensions(), (10, 30));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gif動畫解出每一格_單格不算動畫() {
        let dir = temp_dir("gif");
        let gif = dir.join("a.gif");
        {
            let mut enc = image::codecs::gif::GifEncoder::new(std::fs::File::create(&gif).unwrap());
            for (i, ms) in [(0u8, 50u32), (100, 5), (200, 300)] {
                let frame = image::Frame::from_parts(
                    image::RgbaImage::from_pixel(5, 4, image::Rgba([i, 0, 0, 255])),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(ms, 1),
                );
                enc.encode_frame(frame).unwrap();
            }
        }
        let frames = decode_animation(&gif).unwrap().unwrap();
        assert_eq!(frames.len(), 3);
        // GIF 的延遲以 10ms 為單位；太短的當成 100ms
        assert_eq!(frames.iter().map(|f| f.delay_ms).collect::<Vec<_>>(), [50, 100, 300]);
        assert_eq!(frames[2].image.dimensions(), (5, 4));

        let still = dir.join("s.png");
        RgbImage::new(3, 3).save(&still).unwrap();
        assert!(decode_animation(&still).unwrap().is_none());
        assert!(decode_animation(&dir.join("x.jpg")).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw檔挑最大的內嵌預覽圖() {
        let jpeg = |w: u32, h: u32| {
            let mut buf = Vec::new();
            image::codecs::jpeg::JpegEncoder::new(&mut buf).encode_image(&RgbImage::new(w, h)).unwrap();
            buf
        };
        // 假的 RAW：檔頭、小預覽、雜訊、大預覽、更多雜訊
        let mut raw = b"II*\0\x08\0\0\0".to_vec();
        raw.extend(vec![7u8; 100]);
        let small_at = raw.len();
        raw.extend(jpeg(160, 120));
        raw.extend([0xFF, 0xD8, 0xFF, 0x00, 1, 2, 3]);
        let big_at = raw.len();
        raw.extend(jpeg(640, 480));
        raw.extend(vec![9u8; 50]);
        assert_eq!(raw_preview(&raw), Some((big_at, (640, 480))));
        assert_eq!(raw_preview(&raw[..big_at]), Some((small_at, (160, 120))));
        assert_eq!(raw_preview(b"no jpeg here"), None);

        let dir = temp_dir("raw");
        let nef = dir.join("x.NEF");
        std::fs::write(&nef, &raw).unwrap();
        assert!(is_supported(&nef));
        let (img, orig) = decode_for_thumb(&nef, 256).unwrap();
        assert_eq!(orig, (640, 480));
        assert!(img.width() >= 256 && img.width() < 640);
        assert_eq!(decode(&nef).unwrap().dimensions(), (640, 480));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 壓縮檔內的圖可以解碼與做縮圖() {
        use std::io::Write;
        let dir = temp_dir("zipdecode");
        let mut jpg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpg).encode_image(&RgbImage::new(600, 300)).unwrap();
        let book = dir.join("b.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&book).unwrap());
        zip.start_file("p/1.jpg", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(&jpg).unwrap();
        zip.finish().unwrap();
        let inner = book.join("p").join("1.jpg");
        assert_eq!(decode(&inner).unwrap().dimensions(), (600, 300));
        let (thumb, orig) = decode_for_thumb(&inner, 256).unwrap();
        assert_eq!(orig, (600, 300));
        assert_eq!(thumb.width(), 300);
        assert_eq!(info(&inner).unwrap(), ImageInfo { width: 600, height: 300 });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 旋轉存回_png保留exif_有失真webp與動畫拒絕() {
        let dir = temp_dir("rotmeta");
        // PNG：帶 EXIF（方向 1）
        let png = dir.join("a.png");
        let mut buf = Vec::new();
        DynamicImage::ImageRgb8(RgbImage::from_pixel(40, 20, Rgb([10, 200, 30]))).write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png).unwrap();
        let tiff = crate::exifedit::minimal(1);
        let with_exif = crate::exifedit::png_set_exif(&buf, &tiff).unwrap();
        // 加一個文字區塊（tEXt：Comment hi）
        let text = b"Comment hi";
        let chunk = [&(text.len() as u32).to_be_bytes()[..], b"tEXt", text, &0u32.to_be_bytes()].concat();
        let at = with_exif.windows(4).position(|w| w == b"IDAT").unwrap() - 4;
        let src = [&with_exif[..at], &chunk[..], &with_exif[at..]].concat();
        std::fs::write(&png, &src).unwrap();
        rotate_file(&png, 1).unwrap();
        let img = decode(&png).unwrap();
        assert_eq!((img.width(), img.height()), (20, 40));
        let saved = std::fs::read(&png).unwrap();
        assert!(png_has_chunk(&saved, b"eXIf"), "EXIF 要留著");
        assert!(png_has_chunk(&saved, b"tEXt"), "文字區塊要留著");
        // 動畫 PNG
        let mut apng = buf.clone();
        let idat = apng.windows(4).position(|w| w == b"IDAT").unwrap() - 4;
        let chunk = [&0u32.to_be_bytes()[..], b"acTL", &[0, 0, 0, 0]].concat();
        apng.splice(idat..idat, chunk);
        std::fs::write(dir.join("anim.png"), &apng).unwrap();
        assert!(rotate_file(&dir.join("anim.png"), 1).is_err());
        // 有失真 WebP（只看區塊代號）
        let mut webp = b"RIFF    WEBPVP8 ".to_vec();
        webp.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(dir.join("lossy.webp"), &webp).unwrap();
        let err = rotate_file(&dir.join("lossy.webp"), 1).unwrap_err().to_string();
        assert!(err.contains("失真"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn 旋轉存回_tiff交給系統改方向() {
        let dir = temp_dir("rottiff");
        let tif = dir.join("a.tif");
        RgbImage::from_fn(60, 30, |x, _| Rgb([(x * 4) as u8, 0, 0])).save(&tif).unwrap();
        rotate_file(&tif, 1).unwrap();
        let img = decode(&tif).unwrap();
        assert_eq!((img.width(), img.height()), (30, 60));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
