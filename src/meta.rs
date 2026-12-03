//! EXIF 中繼資料讀取（對應 ACDSee 的 AssetExif／ExifImage／ExifGPS 表）。

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use exif::{In, Tag};

/// 回傳（欄位名稱, 顯示值）清單；沒有 EXIF 或讀不到就是空清單。
pub fn read_exif(path: &Path) -> Vec<(String, String)> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(exif) = exif::Reader::new().read_from_container(&mut BufReader::new(file)) else {
        return Vec::new();
    };

    const FIELDS: &[(Tag, &str)] = &[
        (Tag::Make, "廠牌"),
        (Tag::Model, "機型"),
        (Tag::LensModel, "鏡頭"),
        (Tag::DateTimeOriginal, "拍攝時間"),
        (Tag::ExposureTime, "快門"),
        (Tag::FNumber, "光圈"),
        (Tag::PhotographicSensitivity, "ISO"),
        (Tag::FocalLength, "焦距"),
        (Tag::ExposureBiasValue, "曝光補償"),
        (Tag::Flash, "閃光燈"),
        (Tag::Software, "軟體"),
        (Tag::GPSLatitude, "緯度"),
        (Tag::GPSLongitude, "經度"),
    ];

    FIELDS
        .iter()
        .filter_map(|(tag, label)| {
            let field = exif.get_field(*tag, In::PRIMARY)?;
            let value = field.display_value().with_unit(&exif).to_string();
            let value = value.trim().trim_matches('"').trim().to_owned();
            (!value.is_empty()).then(|| (label.to_string(), value))
        })
        .collect()
}
