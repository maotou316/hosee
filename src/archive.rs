//! 壓縮檔內瀏覽（zip／cbz）。
//!
//! 壓縮檔當成一個唯讀的資料夾：裡面的圖用「壓縮檔路徑＋內部路徑」組成虛擬路徑，
//! 例如 `D:\漫畫\第1集.cbz\001.jpg`。解碼時沿著上層路徑找到真正的壓縮檔，再把那個檔案讀進記憶體。

use std::io::{BufRead, Read, Seek};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

pub const EXTENSIONS: &[&str] = &["zip", "cbz"];

fn has_archive_ext(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// 這個路徑是不是一個壓縮檔（實際存在的檔案）。
pub fn is_archive(path: &Path) -> bool {
    has_archive_ext(path) && path.is_file()
}

/// 虛擬路徑拆成（壓縮檔, 內部路徑）。不在壓縮檔裡就是 None。
pub fn member(path: &Path) -> Option<(PathBuf, String)> {
    // 先只看副檔名，免得每個一般檔案都要對每一層上層資料夾做一次檔案系統查詢
    let archive = path.ancestors().skip(1).find(|a| has_archive_ext(a))?;
    if !archive.is_file() {
        return None;
    }
    let inner: Vec<String> = path
        .strip_prefix(archive)
        .ok()?
        .components()
        .map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    (!inner.is_empty()).then(|| (archive.to_path_buf(), inner.join("/")))
}

pub struct Entry {
    /// 內部路徑（用 `/` 分隔）
    pub inner: String,
    pub size: u64,
}

/// 列出壓縮檔裡看得懂的影像，依內部路徑的自然順序排好。
pub fn list(archive: &Path) -> Result<Vec<Entry>> {
    let file = std::fs::File::open(archive).with_context(|| format!("無法開啟 {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).with_context(|| format!("{} 不是有效的 zip 檔", archive.display()))?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let Ok(entry) = zip.by_index_raw(i) else { continue };
        // 只收安全的相對路徑：拒絕絕對路徑與 `..`，避免虛擬路徑跳出壓縮檔
        if entry.is_dir() || entry.enclosed_name().is_none() {
            continue;
        }
        let Ok(name) = entry.name() else { continue };
        let inner = name.replace('\\', "/");
        if inner.split('/').any(|part| part.is_empty() || part == "." || part == "..") || inner.contains(':') {
            continue;
        }
        // 影片要從真實檔案播放，壓縮檔裡的不列
        if crate::decode::is_supported(Path::new(&inner)) && !crate::decode::is_video(Path::new(&inner)) && !inner.split('/').any(|p| p == "__MACOSX") {
            out.push(Entry { inner, size: entry.size() });
        }
    }
    out.sort_by(|a, b| crate::app::natural_cmp(&a.inner, &b.inner));
    Ok(out)
}

fn read_inner(archive: &Path, inner: &str) -> Result<Vec<u8>> {
    let file = std::fs::File::open(archive).with_context(|| format!("無法開啟 {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file))?;
    let index = match zip.index_for_name(inner) {
        Some(i) => i,
        // 有些壓縮程式用反斜線分隔，列出來時換成了斜線
        None => (0..zip.len())
            .find(|&i| zip.name_for_index(i).is_some_and(|n| n.is_ok_and(|n| n.replace('\\', "/") == inner)))
            .with_context(|| format!("壓縮檔裡沒有 {inner}"))?,
    };
    let entry = zip.by_index(index)?;
    // 壓縮炸彈防護：宣稱的大小不可信（可以謊報大或謊報小），依實際解出的量擋，
    // 預先配置的容量也設上限，免得謊報大小就先吃掉 1 GB 記憶體
    // 漫畫、相片單頁再大也不會超過 256 MB；縮圖執行緒會平行讀，上限壓低免得吃光記憶體
    const LIMIT: u64 = 256 << 20;
    anyhow::ensure!(entry.size() <= LIMIT, "{inner} 太大");
    let mut buf = Vec::with_capacity(entry.size().min(64 << 20) as usize);
    entry.take(LIMIT + 1).read_to_end(&mut buf)?;
    anyhow::ensure!(buf.len() as u64 <= LIMIT, "{inner} 太大");
    Ok(buf)
}

/// 讀出壓縮檔內一個檔案的內容；不是壓縮檔內的路徑就回 None。
pub fn read(path: &Path) -> Option<Result<Vec<u8>>> {
    let (archive, inner) = member(path)?;
    Some(read_inner(&archive, &inner))
}

pub trait ReadSeek: BufRead + Seek + Send {}
impl<T: BufRead + Seek + Send> ReadSeek for T {}

/// 打開一個影像來源：一般檔案直接讀，壓縮檔內的檔案先解到記憶體。
pub fn open(path: &Path) -> Result<Box<dyn ReadSeek>> {
    match read(path) {
        Some(bytes) => Ok(Box::new(std::io::Cursor::new(bytes?))),
        None => {
            let file = std::fs::File::open(path).with_context(|| format!("無法開啟 {}", path.display()))?;
            Ok(Box::new(std::io::BufReader::new(file)))
        }
    }
}

/// 讀出整個檔案內容（一般檔案或壓縮檔內的檔案）。
pub fn read_all(path: &Path) -> Result<Vec<u8>> {
    match read(path) {
        Some(bytes) => bytes,
        None => std::fs::read(path).with_context(|| format!("無法讀取 {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, data) in entries {
            if name.ends_with('/') {
                zip.add_directory(*name, zip::write::SimpleFileOptions::default()).unwrap();
            } else {
                zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
                zip.write_all(data).unwrap();
            }
        }
        zip.finish().unwrap();
    }

    #[test]
    fn 列出壓縮檔內的影像並讀出內容() {
        let dir = std::env::temp_dir().join(format!("hosee-archive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut png = Vec::new();
        image::RgbImage::new(3, 2).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let book = dir.join("書.cbz");
        make_zip(
            &book,
            &[("ch1/", b""), ("ch1/10.png", &png), ("ch1/9.png", &png), ("readme.txt", b"hi"), ("../evil.png", &png), ("__MACOSX/._x.png", b"")],
        );

        let names: Vec<String> = list(&book).unwrap().into_iter().map(|e| e.inner).collect();
        assert_eq!(names, ["ch1/9.png", "ch1/10.png"]);

        let virtual_path = book.join("ch1").join("9.png");
        assert_eq!(member(&virtual_path), Some((book.clone(), "ch1/9.png".to_owned())));
        assert!(member(&dir.join("plain.png")).is_none());
        assert!(member(&book).is_none());
        assert_eq!(read(&virtual_path).unwrap().unwrap(), png);
        assert!(read(&book.join("nope.png")).unwrap().is_err());
        assert!(is_archive(&book) && !is_archive(&dir));
        let img = image::ImageReader::new(open(&virtual_path).unwrap()).with_guessed_format().unwrap().decode().unwrap();
        assert_eq!((img.width(), img.height()), (3, 2));

        // 壞掉的壓縮檔回錯誤
        let bad = dir.join("bad.zip");
        std::fs::write(&bad, b"not zip").unwrap();
        assert!(list(&bad).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
