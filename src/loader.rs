//! 背景載入器：縮圖與全圖都在工作執行緒解碼，UI 執行緒只收結果。
//!
//! 兩條佇列：
//! - 全圖佇列（優先）：目前這張加上前後幾張的預讀，每次換圖整條換掉。
//! - 縮圖堆疊（後進先出）：最後捲到的那批先做，換資料夾時靠世代號丟棄舊工作。

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use eframe::egui::{ColorImage, Context};
use image::{DynamicImage, ImageFormat, RgbaImage};

use crate::catalog::Catalog;
use crate::decode;

/// 存進目錄資料庫的大縮圖最長邊，也是縮圖格能放到的最大尺寸。
pub const THUMB_SIDE: u32 = 1024;
/// 小縮圖最長邊。一般大小的縮圖格用這一級，解碼與上傳貼圖都比大縮圖快一個量級。
pub const THUMB_SMALL: u32 = 256;

/// 縮圖級別（ACDSee 的 ThumbDefn 是 240／120／48 三級）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Small = 0,
    Large = 1,
}

impl Tier {
    pub fn side(self) -> u32 {
        match self {
            Tier::Small => THUMB_SMALL,
            Tier::Large => THUMB_SIDE,
        }
    }

    /// 螢幕上要畫成 `pixels` 個實體像素時該用哪一級。容許小縮圖放大一點點。
    pub fn for_display(pixels: f32) -> Tier {
        if pixels <= THUMB_SMALL as f32 * 1.15 {
            Tier::Small
        } else {
            Tier::Large
        }
    }
}

pub const THUMB_QUALITY: u8 = 80;

/// 動畫的每一格與顯示毫秒數；一般影像只有一格。
pub type Frames = Vec<(ColorImage, u32)>;

pub enum Loaded {
    Thumb {
        path: PathBuf,
        gen: u64,
        tier: Tier,
        /// 解碼失敗是 None
        image: Option<ColorImage>,
        /// 原圖尺寸
        orig: (u32, u32),
    },
    Full {
        path: PathBuf,
        /// 每一格與它的顯示毫秒數；一般影像只有一格
        image: Result<Frames, String>,
        orig: (u32, u32),
    },
}

#[derive(Default)]
struct Queues {
    full: VecDeque<PathBuf>,
    inflight: HashSet<PathBuf>,
    thumb: Vec<(PathBuf, Tier, u64)>,
    /// 背景編目：目前資料夾裡還沒確認過縮圖的檔案（從尾端取）
    background: Vec<(PathBuf, u64)>,
    /// 正在做背景編目的執行緒數
    indexing: usize,
    max_side: u32,
}

struct Shared {
    queues: Mutex<Queues>,
    wake: Condvar,
    gen: AtomicU64,
}

pub struct Loader {
    shared: Arc<Shared>,
    rx: Receiver<Loaded>,
}

pub fn mtime_secs(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 檔案指紋（大小, 修改時間）。壓縮檔內的檔案用壓縮檔本身的，壓縮檔一改就全部重建。
pub fn fingerprint(path: &Path) -> Result<(u64, i64)> {
    let real = crate::archive::member(path).map(|(archive, _)| archive);
    let md = std::fs::metadata(real.as_deref().unwrap_or(path))?;
    Ok((md.len(), mtime_secs(&md)))
}

/// 拍攝時間換成「當地時間的秒數」，跟修改時間放在同一條時間軸上比較用。
pub fn naive_secs(t: chrono::NaiveDateTime) -> i64 {
    t.and_utc().timestamp()
}

/// 修改時間（UTC 秒數）換成當地時間的秒數。
pub fn local_secs(utc: i64) -> i64 {
    chrono::DateTime::from_timestamp(utc, 0).map(|t| naive_secs(t.with_timezone(&chrono::Local).naive_local())).unwrap_or(utc)
}

/// 讀拍攝時間並存進目錄資料庫。
pub fn record_taken(catalog: &Catalog, path: &Path, size: u64, mtime: i64) -> Option<i64> {
    let taken = crate::meta::taken_time(path).map(naive_secs);
    let _ = catalog.put_taken(path, size, mtime, taken);
    taken
}

/// 取某一級的縮圖：先查目錄資料庫，沒有或已失效才解原圖，並一次把兩級都做好存回去。
/// 回傳（縮圖像素, 原圖尺寸, 是否來自快取）。
pub fn load_or_make_thumb(catalog: &Catalog, path: &Path, tier: Tier) -> Result<(RgbaImage, (u32, u32), bool)> {
    let (size, mtime) = fingerprint(path)?;

    if let Some(hit) = catalog.get_thumb(path, tier as u8, size, mtime) {
        if let Ok(img) = image::load_from_memory_with_format(&hit.jpeg, ImageFormat::Jpeg) {
            return Ok((img.to_rgba8(), (hit.width, hit.height), true));
        }
    }

    let (small, large, orig) = build_thumbs(catalog, path, size, mtime)?;
    let chosen = if tier == Tier::Small { small } else { large };
    Ok((chosen.into_rgba8(), orig, false))
}

/// 解原圖，把兩級縮圖都做好存進資料庫。回傳（小縮圖, 大縮圖, 原圖尺寸）。
fn build_thumbs(catalog: &Catalog, path: &Path, size: u64, mtime: i64) -> Result<(DynamicImage, DynamicImage, (u32, u32))> {
    let (img, orig) = decode::decode_for_thumb(path, Tier::Large.side())?;
    let large = DynamicImage::ImageRgb8(decode::thumbnail_rgb(&img, Tier::Large.side()));
    drop(img);
    // 小縮圖從大縮圖再縮一次，不必重解原圖
    let small = DynamicImage::ImageRgb8(decode::thumbnail_rgb(&large, Tier::Small.side()));
    // 影片先記下長度再存縮圖：別的執行緒一看到縮圖就會來查長度，晚存會查不到
    #[cfg(windows)]
    if decode::is_video(path) {
        if let Some(ms) = crate::video::duration_ms(path) {
            let _ = catalog.put_duration(path, size, mtime, ms);
        }
    }
    for (t, thumb) in [(Tier::Small, &small), (Tier::Large, &large)] {
        let rgb = thumb.as_rgb8().expect("thumbnail_rgb 一定回傳 RGB");
        let jpeg = decode::encode_jpeg(rgb, THUMB_QUALITY)?;
        catalog.put_thumb(path, t as u8, size, mtime, orig, (rgb.width(), rgb.height()), THUMB_QUALITY, &jpeg)?;
    }
    // 反正都讀過這個檔案了，順便記下拍攝時間，依拍攝日期排序時就不用再讀
    record_taken(catalog, path, size, mtime);
    Ok((small, large, orig))
}

/// 確保兩級縮圖都在資料庫裡；已經有就只花一次查詢。回傳是否新建了。
pub fn ensure_thumb(catalog: &Catalog, path: &Path) -> Result<bool> {
    let (size, mtime) = fingerprint(path)?;
    if catalog.has_thumb(path, Tier::Small as u8, size, mtime) && catalog.has_thumb(path, Tier::Large as u8, size, mtime) {
        return Ok(false);
    }
    // 缺任何一級都整組重建；走 load_or_make_thumb 的話，只缺大縮圖時會命中小縮圖的快取而什麼都沒做
    build_thumbs(catalog, path, size, mtime).map(|_| true)
}

fn to_color_image(img: RgbaImage) -> ColorImage {
    let size = [img.width() as usize, img.height() as usize];
    ColorImage::from_rgba_unmultiplied(size, img.as_raw())
}

fn fit_texture(img: DynamicImage, max_side: u32) -> DynamicImage {
    if max_side > 0 && (img.width() > max_side || img.height() > max_side) {
        img.resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        img
    }
}

/// 解全圖（動畫解出每一格）；超過顯示卡貼圖上限就先縮小，避免上傳失敗。
fn load_full(path: &Path, max_side: u32) -> Result<(Frames, (u32, u32))> {
    if let Some(frames) = decode::decode_animation(path)? {
        let orig = (frames[0].image.width(), frames[0].image.height());
        let frames = frames
            .into_iter()
            .map(|f| (to_color_image(fit_texture(DynamicImage::ImageRgba8(f.image), max_side).into_rgba8()), f.delay_ms))
            .collect();
        return Ok((frames, orig));
    }
    let img = decode::decode(path)?;
    let orig = (img.width(), img.height());
    Ok((vec![(to_color_image(fit_texture(img, max_side).into_rgba8()), 0)], orig))
}

enum Job {
    Full(PathBuf, u32),
    Thumb(PathBuf, Tier, u64),
    Index(PathBuf, u64),
}

/// 同時做背景編目的執行緒上限。
const MAX_INDEXERS: usize = 2;

fn worker(shared: Arc<Shared>, catalog: Arc<Catalog>, tx: Sender<Loaded>, ctx: Context) {
    loop {
        let job = {
            let mut q = shared.queues.lock().unwrap();
            loop {
                if let Some(path) = q.full.pop_front() {
                    q.inflight.insert(path.clone());
                    break Job::Full(path, q.max_side);
                }
                if let Some((path, tier, gen)) = q.thumb.pop() {
                    break Job::Thumb(path, tier, gen);
                }
                // 畫面上要的都做完了，才輪到背景編目
                // 而且只讓少數幾條去做：解原圖中途停不下來，全部佔滿的話開圖和新捲到的縮圖都得等
                if q.indexing < MAX_INDEXERS {
                    if let Some((path, gen)) = q.background.pop() {
                        q.indexing += 1;
                        break Job::Index(path, gen);
                    }
                }
                q = shared.wake.wait(q).unwrap();
            }
        };

        let msg = match job {
            Job::Full(path, max_side) => {
                let result = load_full(&path, max_side);
                shared.queues.lock().unwrap().inflight.remove(&path);
                match result {
                    Ok((image, orig)) => Loaded::Full { path, image: Ok(image), orig },
                    Err(e) => Loaded::Full { path, image: Err(format!("{e:#}")), orig: (0, 0) },
                }
            }
            Job::Index(path, gen) => {
                // 只確保縮圖存在資料庫裡，不解碼、不回報，之後捲到時直接命中快取
                if gen == shared.gen.load(Ordering::Relaxed) {
                    // 解碼器遇到壞檔 panic 也要走到下面的遞減，否則背景編目的名額會被永久佔住
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ensure_thumb(&catalog, &path)));
                }
                shared.queues.lock().unwrap().indexing -= 1;
                continue;
            }
            Job::Thumb(path, tier, gen) => {
                // 使用者已經換資料夾，這份工作沒人要了
                if gen != shared.gen.load(Ordering::Relaxed) {
                    continue;
                }
                match load_or_make_thumb(&catalog, &path, tier) {
                    Ok((img, orig, _)) => Loaded::Thumb { path, gen, tier, image: Some(to_color_image(img)), orig },
                    Err(_) => Loaded::Thumb { path, gen, tier, image: None, orig: (0, 0) },
                }
            }
        };

        if tx.send(msg).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

impl Loader {
    pub fn new(ctx: Context, catalog: Arc<Catalog>) -> Self {
        let shared = Arc::new(Shared {
            queues: Mutex::new(Queues::default()),
            wake: Condvar::new(),
            gen: AtomicU64::new(0),
        });
        let (tx, rx) = channel();
        // 留一顆核心給 UI
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1))
            .unwrap_or(2)
            .clamp(2, 8);
        for i in 0..threads {
            let (shared, catalog, tx, ctx) = (shared.clone(), catalog.clone(), tx.clone(), ctx.clone());
            std::thread::Builder::new()
                .name(format!("hosee-decode-{i}"))
                .spawn(move || worker(shared, catalog, tx, ctx))
                .expect("無法建立解碼執行緒");
        }
        Self { shared, rx }
    }

    pub fn generation(&self) -> u64 {
        self.shared.gen.load(Ordering::Relaxed)
    }

    /// 換資料夾：作廢所有排隊中的縮圖工作，回傳新的世代號。
    pub fn next_generation(&self) -> u64 {
        let gen = self.shared.gen.fetch_add(1, Ordering::Relaxed) + 1;
        let mut q = self.shared.queues.lock().unwrap();
        q.thumb.clear();
        q.background.clear();
        gen
    }

    /// 排入一批縮圖工作；`paths` 依畫面順序，排在前面的先做，且整批優先於更早的批次。
    pub fn request_thumbs(&self, paths: Vec<(PathBuf, Tier)>) {
        if paths.is_empty() {
            return;
        }
        let gen = self.generation();
        let mut q = self.shared.queues.lock().unwrap();
        q.thumb.extend(paths.into_iter().rev().map(|(p, tier)| (p, tier, gen)));
        drop(q);
        self.shared.wake.notify_all();
    }

    /// 只留下畫面上還看得到的縮圖工作，回傳被丟掉的路徑。
    /// 在幾千張的資料夾裡快速捲動時，捲過去的那些就不必再做了。
    pub fn keep_only_thumbs(&self, keep: &HashSet<PathBuf>) -> Vec<PathBuf> {
        let mut q = self.shared.queues.lock().unwrap();
        let mut dropped = Vec::new();
        q.thumb.retain(|(path, _, _)| {
            let wanted = keep.contains(path);
            if !wanted {
                dropped.push(path.clone());
            }
            wanted
        });
        dropped
    }

    /// 設定背景編目清單（依畫面順序）。閒置的執行緒會從頭開始把整個資料夾的縮圖建好。
    pub fn set_background(&self, paths: Vec<PathBuf>) {
        let gen = self.generation();
        let mut q = self.shared.queues.lock().unwrap();
        q.background = paths.into_iter().rev().map(|p| (p, gen)).collect();
        drop(q);
        self.shared.wake.notify_all();
    }

    /// 背景編目還剩幾個檔案沒確認。
    pub fn background_left(&self) -> usize {
        self.shared.queues.lock().unwrap().background.len()
    }

    /// 設定目前想要的全圖（依優先順序）。排隊中但不再需要的會被丟掉。
    pub fn set_full_wanted(&self, paths: Vec<PathBuf>, max_side: u32) {
        let mut q = self.shared.queues.lock().unwrap();
        q.max_side = max_side;
        q.full = paths.into_iter().filter(|p| !q.inflight.contains(p)).collect();
        drop(q);
        self.shared.wake.notify_all();
    }

    pub fn poll(&self) -> Vec<Loaded> {
        self.rx.try_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 第一次建兩級縮圖_之後兩級都命中快取_檔案改過會重建() {
        let dir = std::env::temp_dir().join(format!("hosee-loader-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let catalog = Catalog::open(&dir.join("catalog.db")).unwrap();

        // 3000x1500 的橫幅圖：大縮圖 1024x512、小縮圖 256x128
        let file = dir.join("wide.png");
        image::RgbImage::from_fn(3000, 1500, |x, _| image::Rgb([(x % 256) as u8, 80, 160])).save(&file).unwrap();

        let (thumb, orig, cached) = load_or_make_thumb(&catalog, &file, Tier::Small).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (256, 128));
        assert_eq!(orig, (3000, 1500));
        assert!(!cached);
        // 要小的時候就順便把大的做好了，所以大的第一次要就是命中
        let (thumb, orig, cached) = load_or_make_thumb(&catalog, &file, Tier::Large).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (1024, 512));
        assert_eq!(orig, (3000, 1500));
        assert!(cached);
        assert!(load_or_make_thumb(&catalog, &file, Tier::Small).unwrap().2);
        assert_eq!(catalog.stats().unwrap().thumbs, 2);

        // 內容換掉（大小不同）後，兩級舊縮圖都不能再用
        image::RgbImage::from_pixel(1500, 3000, image::Rgb([9, 9, 9])).save(&file).unwrap();
        let (thumb, orig, cached) = load_or_make_thumb(&catalog, &file, Tier::Large).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (512, 1024));
        assert_eq!(orig, (1500, 3000));
        assert!(!cached);
        let (thumb, _, cached) = load_or_make_thumb(&catalog, &file, Tier::Small).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (128, 256));
        assert!(cached);
        assert_eq!(catalog.stats().unwrap().thumbs, 2);

        // 比縮圖還小的圖不放大
        let tiny = dir.join("tiny.bmp");
        image::RgbImage::from_pixel(40, 30, image::Rgb([1, 2, 3])).save(&tiny).unwrap();
        let (thumb, ..) = load_or_make_thumb(&catalog, &tiny, Tier::Large).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (40, 30));

        // 背景編目：已經有的不重做，沒有的才建
        assert!(!ensure_thumb(&catalog, &file).unwrap());
        let fresh = dir.join("fresh.png");
        image::RgbImage::from_pixel(600, 400, image::Rgb([5, 5, 5])).save(&fresh).unwrap();
        assert!(ensure_thumb(&catalog, &fresh).unwrap());
        assert!(!ensure_thumb(&catalog, &fresh).unwrap());
        assert!(load_or_make_thumb(&catalog, &fresh, Tier::Large).unwrap().2);

        // 不是影像的檔案要回錯誤，不能當掉
        let bogus = dir.join("bogus.jpg");
        std::fs::write(&bogus, b"not an image").unwrap();
        assert!(load_or_make_thumb(&catalog, &bogus, Tier::Small).is_err());
        assert!(load_or_make_thumb(&catalog, &dir.join("missing.jpg"), Tier::Small).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 依顯示大小選縮圖級別() {
        assert_eq!(Tier::for_display(160.0), Tier::Small);
        assert_eq!(Tier::for_display(256.0), Tier::Small);
        assert_eq!(Tier::for_display(290.0), Tier::Small);
        assert_eq!(Tier::for_display(300.0), Tier::Large);
        assert_eq!(Tier::for_display(1024.0), Tier::Large);
        assert_eq!((Tier::Small.side(), Tier::Large.side()), (256, 1024));
        assert!(Tier::Small < Tier::Large);
    }
}
