//! 無視窗的編目工具（對應 ACDSee 的獨立行程 `ACDSeeIndexerUltimate19.exe`）：
//! 預先把資料夾裡的縮圖建進目錄資料庫，之後瀏覽時直接命中快取。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::Result;

use crate::catalog::Catalog;
use crate::{decode, loader};

fn collect(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                if recursive {
                    collect(&path, true, out);
                }
            }
            Ok(t) if t.is_file() && decode::is_supported(&path) => out.push(path),
            _ => {}
        }
    }
}

pub fn run(catalog: &Catalog, dir: &Path, recursive: bool, tier: loader::Tier) -> Result<()> {
    let mut files = Vec::new();
    collect(dir, recursive, &mut files);
    let total = files.len();
    println!("掃描 {}：找到 {total} 個影像檔", dir.display());

    let queue = Mutex::new(files);
    let (cached, generated, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let started = Instant::now();

    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let Some(path) = queue.lock().unwrap().pop() else {
                    return;
                };
                match loader::load_or_make_thumb(catalog, &path, tier) {
                    Ok((_, _, true)) => cached.fetch_add(1, Ordering::Relaxed),
                    Ok((_, _, false)) => generated.fetch_add(1, Ordering::Relaxed),
                    Err(e) => {
                        eprintln!("  失敗 {}：{e:#}", path.display());
                        failed.fetch_add(1, Ordering::Relaxed)
                    }
                };
            });
        }
    });

    let secs = started.elapsed().as_secs_f64();
    println!(
        "完成：新建 {}、快取命中 {}、失敗 {}，耗時 {secs:.2} 秒（{threads} 執行緒，{:.0} 張/秒）",
        generated.load(Ordering::Relaxed),
        cached.load(Ordering::Relaxed),
        failed.load(Ordering::Relaxed),
        if secs > 0.0 { total as f64 / secs } else { 0.0 },
    );
    print_stats(catalog)
}

pub fn print_stats(catalog: &Catalog) -> Result<()> {
    let s = catalog.stats()?;
    println!(
        "目錄資料庫：{} 個資料夾、{} 個資產、{} 張縮圖（共 {:.1} MB）\n位置：{}",
        s.folders,
        s.assets,
        s.thumbs,
        s.thumb_bytes as f64 / 1_048_576.0,
        Catalog::default_path().display()
    );
    Ok(())
}
