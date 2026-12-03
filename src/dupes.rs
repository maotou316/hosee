//! 重複／相似照片偵測：每張圖從小縮圖算一個 64 位元的差異雜湊（dHash），
//! 雜湊相差幾個位元以內就當成同一張（縮放、重新存檔、輕微調色都還認得出來）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use image::DynamicImage;

use crate::catalog::Catalog;
use crate::loader::{self, Tier};

/// dHash：縮成 9×8 灰階，每列比較相鄰兩點誰比較亮。
pub fn dhash(img: &DynamicImage) -> u64 {
    let small = img.resize_exact(9, 8, image::imageops::FilterType::Triangle).to_luma8();
    let mut hash = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            hash <<= 1;
            if small.get_pixel(x, y)[0] < small.get_pixel(x + 1, y)[0] {
                hash |= 1;
            }
        }
    }
    hash
}

pub fn distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// 把雜湊相近的分成同一組（只回傳兩張以上的組），組內與組間都照原本順序。
pub fn group(hashes: &[u64], max_distance: u32) -> Vec<Vec<usize>> {
    let n = hashes.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..n {
        for j in i + 1..n {
            if distance(hashes[i], hashes[j]) <= max_distance {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                if a != b {
                    parent[a.max(b)] = a.min(b);
                }
            }
        }
    }
    let mut groups: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
    for i in 0..n {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(i);
    }
    groups.into_values().filter(|g| g.len() > 1).collect()
}

/// （檔案, 雜湊）清單。
pub type Hashes = Vec<(PathBuf, u64)>;

/// 背景計算一批檔案的雜湊。
pub struct Scan {
    pub total: usize,
    pub done: Arc<AtomicUsize>,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Hashes>>>,
}

impl Scan {
    pub fn start(catalog: Arc<Catalog>, dir: PathBuf, paths: Vec<PathBuf>, ctx: eframe::egui::Context) -> Self {
        let total = paths.len();
        let done = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let (d, c, r) = (done.clone(), cancel.clone(), result.clone());
        std::thread::spawn(move || {
            let cached = catalog.phash_map(&dir);
            let queue = Mutex::new(paths.into_iter().enumerate().collect::<Vec<_>>());
            let found = Mutex::new(Vec::new());
            let threads = std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(2).clamp(1, 4);
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| loop {
                        if c.load(Ordering::Relaxed) {
                            return;
                        }
                        let Some((index, path)) = queue.lock().unwrap().pop() else { return };
                        if let Some(hash) = hash_of(&catalog, &cached, &path) {
                            found.lock().unwrap().push((index, path, hash));
                        }
                        d.fetch_add(1, Ordering::Relaxed);
                        ctx.request_repaint_after(std::time::Duration::from_millis(200));
                    });
                }
            });
            let mut found = found.into_inner().unwrap();
            found.sort_by_key(|(index, ..)| *index);
            *r.lock().unwrap() = Some(found.into_iter().map(|(_, p, h)| (p, h)).collect());
            ctx.request_repaint();
        });
        Self { total, done, cancel, result }
    }

    /// 算完了就取走結果（只會成功一次）。
    pub fn take(&self) -> Option<Hashes> {
        self.result.lock().unwrap().take()
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn hash_of(catalog: &Catalog, cached: &std::collections::HashMap<String, crate::catalog::Stamped<u64>>, path: &std::path::Path) -> Option<u64> {
    let (size, mtime) = loader::fingerprint(path).ok()?;
    let key = path.file_name()?.to_string_lossy().to_lowercase();
    if let Some(hit) = cached.get(&key).filter(|s| s.size == size && s.mtime == mtime) {
        return Some(hit.value);
    }
    // 小縮圖多半已經在目錄資料庫裡，不必重解原圖
    let (thumb, _, _) = loader::load_or_make_thumb(catalog, path, Tier::Small).ok()?;
    let hash = dhash(&DynamicImage::ImageRgba8(thumb));
    let _ = catalog.put_phash(path, size, mtime, hash);
    Some(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn picture(seed: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(200, 150, |x, y| {
            let v = ((x * (3 + seed) + y * (7 + seed * 5)) % 256) as u8;
            Rgb([v, v / 2, 255 - v])
        }))
    }

    #[test]
    fn 縮放或重新壓縮後雜湊幾乎不變_不同圖差很多() {
        let a = picture(0);
        let resized = a.resize_exact(97, 61, image::imageops::FilterType::Lanczos3);
        let mut jpeg = Vec::new();
        a.write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let recompressed = image::load_from_memory(&jpeg).unwrap();
        let h = dhash(&a);
        assert!(distance(h, dhash(&resized)) <= 6, "{}", distance(h, dhash(&resized)));
        assert!(distance(h, dhash(&recompressed)) <= 4);
        assert!(distance(h, dhash(&picture(3))) > 12, "{}", distance(h, dhash(&picture(3))));
    }

    #[test]
    fn 相近的分成一組_會串連() {
        // 0 和 1 差 1 位元、1 和 2 差 2 位元、3 自己一組
        let hashes = [0b0000u64, 0b0001, 0b0111, u64::MAX];
        assert_eq!(group(&hashes, 2), vec![vec![0, 1, 2]]);
        assert_eq!(group(&hashes, 1), vec![vec![0, 1]]);
        assert!(group(&hashes, 0).is_empty());
        assert!(group(&[], 5).is_empty());
    }
}
