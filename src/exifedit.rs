//! EXIF 的最小編輯：讀寫 Orientation、拿掉內嵌縮圖（IFD1），以及把 EXIF 塞進 JPEG／PNG。
//!
//! EXIF 本體是一段 TIFF 結構：檔頭（位元組順序＋第一個 IFD 的位移）、一串 IFD，
//! 每個 IFD 是「項目數＋12 位元組的項目＋下一個 IFD 的位移」。這裡只動 IFD0，
//! 其他資料原封不動，所以相機寫的欄位不會遺失。

use anyhow::{bail, ensure, Context, Result};

const TAG_ORIENTATION: u16 = 0x0112;
const TYPE_SHORT: u16 = 3;

#[derive(Clone, Copy)]
struct Endian {
    little: bool,
}

impl Endian {
    fn u16(self, b: &[u8], at: usize) -> Option<u16> {
        let s: [u8; 2] = b.get(at..at + 2)?.try_into().ok()?;
        Some(if self.little { u16::from_le_bytes(s) } else { u16::from_be_bytes(s) })
    }
    fn u32(self, b: &[u8], at: usize) -> Option<u32> {
        let s: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
        Some(if self.little { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
    }
    fn put_u16(self, v: u16) -> [u8; 2] {
        if self.little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    }
    fn put_u32(self, v: u32) -> [u8; 4] {
        if self.little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    }
}

/// 解析檔頭，回傳（位元組順序, IFD0 位移）。
fn header(tiff: &[u8]) -> Result<(Endian, usize)> {
    let e = match tiff.get(..2) {
        Some(b"II") => Endian { little: true },
        Some(b"MM") => Endian { little: false },
        _ => bail!("不是 TIFF／EXIF 資料"),
    };
    ensure!(e.u16(tiff, 2) == Some(42), "TIFF 檔頭錯誤");
    let ifd0 = e.u32(tiff, 4).context("TIFF 檔頭太短")? as usize;
    ensure!(ifd0 >= 8 && e.u16(tiff, ifd0).is_some(), "IFD0 位移超出範圍");
    Ok((e, ifd0))
}

/// IFD0 的（項目數, 下一個 IFD 位移欄位的位置）。
fn ifd0_layout(tiff: &[u8], e: Endian, ifd0: usize) -> Result<(usize, usize)> {
    let count = e.u16(tiff, ifd0).context("IFD0 讀不到")? as usize;
    let next_at = ifd0 + 2 + count * 12;
    ensure!(next_at + 4 <= tiff.len(), "IFD0 超出範圍");
    Ok((count, next_at))
}

/// 讀 IFD0 的 Orientation（1～8），沒有就是 None。
pub fn orientation(tiff: &[u8]) -> Option<u8> {
    let (e, ifd0) = header(tiff).ok()?;
    let (count, _) = ifd0_layout(tiff, e, ifd0).ok()?;
    (0..count).map(|i| ifd0 + 2 + i * 12).find(|&at| e.u16(tiff, at) == Some(TAG_ORIENTATION)).and_then(|at| {
        let v = e.u16(tiff, at + 8)? as u8;
        (1..=8).contains(&v).then_some(v)
    })
}

/// 設定 IFD0 的 Orientation。已有這個欄位就原地改；沒有就在尾端放一份多一個項目的 IFD0，
/// 再把檔頭指過去（其他項目的資料位移都是相對 TIFF 開頭，搬 IFD 不影響它們）。
pub fn set_orientation(tiff: &[u8], value: u8) -> Result<Vec<u8>> {
    ensure!((1..=8).contains(&value), "Orientation 只能是 1～8");
    let (e, ifd0) = header(tiff)?;
    let (count, next_at) = ifd0_layout(tiff, e, ifd0)?;
    let mut out = tiff.to_vec();
    let entries: Vec<usize> = (0..count).map(|i| ifd0 + 2 + i * 12).collect();
    if let Some(&at) = entries.iter().find(|&&at| e.u16(tiff, at) == Some(TAG_ORIENTATION)) {
        // 型別、數量也一併改成標準的 SHORT×1，值放在項目內
        out[at + 2..at + 4].copy_from_slice(&e.put_u16(TYPE_SHORT));
        out[at + 4..at + 8].copy_from_slice(&e.put_u32(1));
        out[at + 8..at + 12].copy_from_slice(&[0; 4]);
        out[at + 8..at + 10].copy_from_slice(&e.put_u16(value as u16));
        return Ok(out);
    }

    let mut new_entry = [0u8; 12];
    new_entry[0..2].copy_from_slice(&e.put_u16(TAG_ORIENTATION));
    new_entry[2..4].copy_from_slice(&e.put_u16(TYPE_SHORT));
    new_entry[4..8].copy_from_slice(&e.put_u32(1));
    new_entry[8..10].copy_from_slice(&e.put_u16(value as u16));
    // 項目必須依標籤排序
    let mut items: Vec<[u8; 12]> = entries.iter().map(|&at| tiff[at..at + 12].try_into().unwrap()).collect();
    let pos = items.iter().position(|it| e.u16(it, 0).unwrap_or(0) > TAG_ORIENTATION).unwrap_or(items.len());
    items.insert(pos, new_entry);

    if out.len() % 2 == 1 {
        out.push(0);
    }
    let new_ifd = out.len();
    ensure!(new_ifd <= u32::MAX as usize, "EXIF 太大");
    out.extend_from_slice(&e.put_u16(items.len() as u16));
    for item in &items {
        out.extend_from_slice(item);
    }
    out.extend_from_slice(&tiff[next_at..next_at + 4]);
    out[4..8].copy_from_slice(&e.put_u32(new_ifd as u32));
    Ok(out)
}

/// 拿掉 IFD1（EXIF 內嵌的小縮圖）。裁切後原本的內嵌縮圖已經不是這張圖了，留著會讓其他看圖軟體顯示錯的預覽。
pub fn strip_thumbnail(tiff: &[u8]) -> Result<Vec<u8>> {
    let (e, ifd0) = header(tiff)?;
    let (_, next_at) = ifd0_layout(tiff, e, ifd0)?;
    let mut out = tiff.to_vec();
    out[next_at..next_at + 4].copy_from_slice(&[0; 4]);
    Ok(out)
}

/// 只有 Orientation 一個欄位的 EXIF（原檔沒有 EXIF、又要記方向時用）。
pub fn minimal(orientation: u8) -> Vec<u8> {
    let mut out = b"II*\0".to_vec();
    out.extend_from_slice(&8u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&TAG_ORIENTATION.to_le_bytes());
    out.extend_from_slice(&TYPE_SHORT.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(orientation as u16).to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

/// 原本的 EXIF 方向再順時針轉 `turns` 個 90 度之後，該寫成哪個 Orientation 值。
/// 直接拿一張不對稱的小圖兩邊都轉一次比對，不必背 8 種方向的換算表。
pub fn compose_orientation(current: u8, turns: u8) -> u8 {
    use image::metadata::Orientation;
    use image::{DynamicImage, RgbImage};
    let probe = DynamicImage::ImageRgb8(RgbImage::from_fn(3, 2, |x, y| image::Rgb([(x * 2 + y) as u8 * 30, 0, 0])));
    let orient = |v: u8| Orientation::from_exif(v).unwrap_or(Orientation::NoTransforms);
    let mut want = probe.clone();
    want.apply_orientation(orient(current));
    let want = match turns % 4 {
        1 => want.rotate90(),
        2 => want.rotate180(),
        3 => want.rotate270(),
        _ => want,
    };
    (1..=8u8)
        .find(|&v| {
            let mut got = probe.clone();
            got.apply_orientation(orient(v));
            got.as_bytes() == want.as_bytes() && got.width() == want.width()
        })
        .unwrap_or(1)
}

// ───────────────────────── JPEG ─────────────────────────

const EXIF_ID: &[u8] = b"Exif\0\0";

/// JPEG 在影像資料（SOS）之前的區段：（標記, 區段開頭, 區段結尾）。區段開頭指向 0xFF。
fn jpeg_segments(jpeg: &[u8]) -> Result<Vec<(u8, usize, usize)>> {
    ensure!(jpeg.starts_with(&[0xFF, 0xD8]), "不是 JPEG");
    let mut out = Vec::new();
    let mut at = 2;
    loop {
        // 標記前可以有多個 0xFF 填充
        while jpeg.get(at) == Some(&0xFF) && jpeg.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        ensure!(jpeg.get(at) == Some(&0xFF), "JPEG 區段格式錯誤");
        let marker = *jpeg.get(at + 1).context("JPEG 被截斷")?;
        if marker == 0xDA || marker == 0xD9 {
            return Ok(out);
        }
        let len = u16::from_be_bytes([*jpeg.get(at + 2).context("JPEG 被截斷")?, *jpeg.get(at + 3).context("JPEG 被截斷")?]) as usize;
        ensure!(len >= 2 && at + 2 + len <= jpeg.len(), "JPEG 區段長度錯誤");
        out.push((marker, at, at + 2 + len));
        at += 2 + len;
    }
}

/// 取出 JPEG 的 EXIF（不含 `Exif\0\0` 識別字，就是 TIFF 本體）。
pub fn jpeg_exif(jpeg: &[u8]) -> Option<&[u8]> {
    jpeg_segments(jpeg)
        .ok()?
        .into_iter()
        .find(|&(m, s, e)| m == 0xE1 && jpeg[s + 4..e].starts_with(EXIF_ID))
        .map(|(_, s, e)| &jpeg[s + 4 + EXIF_ID.len()..e])
}

/// 把 JPEG 的 EXIF 換成 `tiff`（原本沒有就加上）。影像資料一個位元組都不動，所以不會失真。
pub fn jpeg_set_exif(jpeg: &[u8], tiff: &[u8]) -> Result<Vec<u8>> {
    let segments = jpeg_segments(jpeg)?;
    let payload = EXIF_ID.len() + tiff.len();
    ensure!(payload + 2 <= u16::MAX as usize, "EXIF 太大，放不進 JPEG 的 APP1 區段");
    // 放在 SOI 之後；有 JFIF（APP0）的話放在它後面，比較合規範
    let insert_at = segments.first().filter(|&&(m, ..)| m == 0xE0).map_or(2, |&(.., end)| end);
    let mut out = Vec::with_capacity(jpeg.len() + payload + 4);
    out.extend_from_slice(&jpeg[..insert_at]);
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((payload + 2) as u16).to_be_bytes());
    out.extend_from_slice(EXIF_ID);
    out.extend_from_slice(tiff);
    // 其餘區段照抄，舊的 EXIF 拿掉
    let mut copied = insert_at;
    for &(m, s, e) in &segments {
        if e <= insert_at {
            continue;
        }
        if m == 0xE1 && jpeg[s + 4..e].starts_with(EXIF_ID) {
            out.extend_from_slice(&jpeg[copied..s]);
            copied = e;
        }
    }
    out.extend_from_slice(&jpeg[copied..]);
    Ok(out)
}

// ───────────────────────── PNG ─────────────────────────

const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";

fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for part in parts {
        for &b in *part {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
    }
    !crc
}

/// 把 PNG 的 eXIf 區塊換成 `tiff`，放在第一個 IDAT 前面（規範要求）。
pub fn png_set_exif(png: &[u8], tiff: &[u8]) -> Result<Vec<u8>> {
    ensure!(png.starts_with(PNG_SIG), "不是 PNG");
    let mut out = PNG_SIG.to_vec();
    let mut at = PNG_SIG.len();
    let mut inserted = false;
    while at + 8 <= png.len() {
        let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        let kind = &png[at + 4..at + 8];
        let end = at + 12 + len;
        ensure!(end <= png.len(), "PNG 區塊長度錯誤");
        if kind == b"IDAT" && !inserted {
            out.extend_from_slice(&(tiff.len() as u32).to_be_bytes());
            out.extend_from_slice(b"eXIf");
            out.extend_from_slice(tiff);
            out.extend_from_slice(&crc32(&[b"eXIf", tiff]).to_be_bytes());
            inserted = true;
        }
        if kind != b"eXIf" {
            out.extend_from_slice(&png[at..end]);
        }
        at = end;
    }
    ensure!(inserted, "PNG 沒有影像資料");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 大端序、IFD0 有兩個項目（Make 指向字串、Software），還有一個 IFD1。
    fn sample_tiff() -> Vec<u8> {
        let mut t = b"MM\0*".to_vec();
        t.extend_from_slice(&8u32.to_be_bytes());
        t.extend_from_slice(&2u16.to_be_bytes());
        // Make (0x010F) ASCII 6 個字，資料在位移 56
        t.extend_from_slice(&[0x01, 0x0F, 0, 2, 0, 0, 0, 6, 0, 0, 0, 56]);
        // Software (0x0131) ASCII 4 個字，直接放在項目裡
        t.extend_from_slice(&[0x01, 0x31, 0, 2, 0, 0, 0, 4, b'a', b'b', b'c', 0]);
        // 下一個 IFD 在 38
        t.extend_from_slice(&38u32.to_be_bytes());
        // IFD1：一個項目
        t.extend_from_slice(&1u16.to_be_bytes());
        t.extend_from_slice(&[0x01, 0x03, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0]);
        t.extend_from_slice(&0u32.to_be_bytes());
        t.extend_from_slice(b"Canon\0");
        assert_eq!(t.len(), 62);
        t
    }

    fn make_field(tiff: &[u8]) -> Option<String> {
        let exif = exif::Reader::new().read_raw(tiff.to_vec()).ok()?;
        let f = exif.get_field(exif::Tag::Make, exif::In::PRIMARY)?;
        Some(f.display_value().to_string())
    }

    #[test]
    fn 沒有方向欄位時補上_其他欄位照舊() {
        let t = sample_tiff();
        assert_eq!(orientation(&t), None);
        let out = set_orientation(&t, 6).unwrap();
        assert_eq!(orientation(&out), Some(6));
        assert_eq!(make_field(&out).as_deref(), Some("\"Canon\""));
        // 再改一次是原地改，不會一直長大
        let again = set_orientation(&out, 3).unwrap();
        assert_eq!(again.len(), out.len());
        assert_eq!(orientation(&again), Some(3));
        let exif = exif::Reader::new().read_raw(again).unwrap();
        assert!(exif.get_field(exif::Tag::Software, exif::In::PRIMARY).is_some());
        // IFD1 還在
        assert!(exif.fields().any(|f| f.ifd_num == exif::In::THUMBNAIL));
    }

    #[test]
    fn 拿掉內嵌縮圖() {
        let out = strip_thumbnail(&sample_tiff()).unwrap();
        let exif = exif::Reader::new().read_raw(out).unwrap();
        assert!(!exif.fields().any(|f| f.ifd_num == exif::In::THUMBNAIL));
        assert!(exif.get_field(exif::Tag::Make, exif::In::PRIMARY).is_some());
    }

    #[test]
    fn 最小exif只有方向() {
        let t = minimal(8);
        assert_eq!(orientation(&t), Some(8));
        assert!(set_orientation(&t, 0).is_err());
        assert!(orientation(b"junk").is_none());
    }

    #[test]
    fn 方向合成() {
        // 本來正的，順時針轉一次就是 6；再轉三次回到 1
        assert_eq!(compose_orientation(1, 1), 6);
        assert_eq!(compose_orientation(6, 3), 1);
        assert_eq!(compose_orientation(6, 1), 3);
        assert_eq!(compose_orientation(3, 1), 8);
        assert_eq!(compose_orientation(8, 1), 1);
        // 鏡像的方向轉四次回到自己
        for v in 1..=8 {
            assert_eq!(compose_orientation(v, 4), v);
            assert_eq!(compose_orientation(compose_orientation(v, 1), 3), v);
        }
    }

    #[test]
    fn jpeg的exif可以換掉_影像資料不變() {
        let img = image::RgbImage::from_fn(16, 8, |x, _| image::Rgb([x as u8 * 10, 0, 0]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode_image(&img).unwrap();
        assert!(jpeg_exif(&jpeg).is_none());

        let with = jpeg_set_exif(&jpeg, &minimal(6)).unwrap();
        assert_eq!(jpeg_exif(&with).and_then(orientation), Some(6));
        // image crate 讀得到方向
        use image::ImageDecoder;
        let mut dec = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&with)).unwrap();
        assert_eq!(dec.orientation().unwrap(), image::metadata::Orientation::Rotate90);

        let replaced = jpeg_set_exif(&with, &sample_tiff()).unwrap();
        assert_eq!(replaced.len(), jpeg.len() + 4 + 6 + sample_tiff().len());
        assert_eq!(jpeg_exif(&replaced), Some(sample_tiff().as_slice()));
        let a = image::load_from_memory(&jpeg).unwrap();
        let b = image::load_from_memory(&replaced).unwrap();
        assert_eq!(a.as_bytes(), b.as_bytes());
        assert!(jpeg_set_exif(b"nope", &minimal(1)).is_err());
    }

    #[test]
    fn png可以加exif() {
        let mut png = Vec::new();
        image::RgbImage::new(4, 4).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let out = png_set_exif(&png, &sample_tiff()).unwrap();
        let out = png_set_exif(&out, &sample_tiff()).unwrap();
        // 換掉而不是加兩份
        assert_eq!(out.len(), png.len() + 12 + sample_tiff().len());
        let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(&out)).unwrap();
        assert!(exif.get_field(exif::Tag::Make, exif::In::PRIMARY).is_some());
        assert!(image::load_from_memory(&out).is_ok());
    }
}
