// release 版不要跳出主控台視窗
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod assoc;
mod clipboard;
mod dragout;
mod dupes;
mod archive;
mod exifedit;
mod fileops;
mod catalog;
mod decode;
mod loader;
mod meta;
mod scan;
mod update;
#[cfg(windows)]
mod video;
#[cfg(not(windows))]
#[path = "video_stub.rs"]
mod video;
#[cfg(windows)]
mod wic;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Result};
use eframe::egui;

use catalog::Catalog;

/// 視窗標題用的程式名稱，版本取自 Cargo.toml
pub const APP_TITLE: &str = concat!("hoSee v", env!("CARGO_PKG_VERSION"));

const USAGE: &str = "\
hosee — 看圖軟體

用法：
  hosee                     開啟管理模式（上次的資料夾）
  hosee <資料夾>            以管理模式開啟該資料夾
  hosee <影像檔>            快速檢視：直接全視窗顯示該檔，可前後翻同資料夾的圖
  hosee <壓縮檔.zip|.cbz>   瀏覽壓縮檔裡的圖
  hosee --scan <資料夾> [-r]  不開視窗，預先建立縮圖快取（-r 含子資料夾）
  hosee --info <影像檔>     顯示尺寸與 EXIF
  hosee --stats             顯示目錄資料庫統計
  hosee --update            檢查並下載安裝新版
  hosee --associate [副檔名…]  追加登記成影像檔的開啟程式（沒給副檔名就加常用格式）
  hosee --unassociate       移除檔案關聯
  hosee --version           顯示版本
";

/// GUI 子系統的程式預設沒有主控台，命令列模式要接回父行程的主控台才看得到輸出。
#[cfg(windows)]
fn attach_console() {
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console() {}

fn absolute(arg: &str) -> PathBuf {
    std::path::absolute(arg).unwrap_or_else(|_| PathBuf::from(arg))
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if let Some(first) = args.first().filter(|a| a.starts_with('-')) {
        attach_console();
        match first.as_str() {
            "--scan" => {
                let Some(dir) = args.iter().skip(1).find(|a| !a.starts_with('-')) else {
                    bail!("--scan 需要資料夾路徑");
                };
                let recursive = args.iter().any(|a| a == "-r" || a == "--recursive");
                let catalog = Catalog::open(&Catalog::default_path())?;
                // --small 只是量測用：改讀小縮圖那一級（建立時兩級一律都會做）
                let tier = if args.iter().any(|a| a == "--small") { loader::Tier::Small } else { loader::Tier::Large };
                return scan::run(&catalog, &absolute(dir), recursive, tier);
            }
            "--info" => {
                let Some(file) = args.get(1) else {
                    bail!("--info 需要影像檔路徑");
                };
                let path = absolute(file);
                let info = decode::info(&path)?;
                let decoder = decode::decoder_for(&path).map(|d| d.name()).unwrap_or("?");
                println!("{}\n尺寸：{} x {}（解碼器：{decoder}）", path.display(), info.width, info.height);
                for (key, value) in meta::read_exif(&path) {
                    println!("{key}：{value}");
                }
                return Ok(());
            }
            // 除錯用（不列在說明裡）：把解碼結果存成 PNG，`--thumb` 改走縮圖路徑
            "--render" | "--thumb" => {
                let (Some(file), Some(out)) = (args.get(1), args.get(2)) else {
                    bail!("{first} <影像檔> <輸出.png>");
                };
                let started = std::time::Instant::now();
                let (img, orig) = if first == "--thumb" {
                    decode::decode_for_thumb(&absolute(file), loader::THUMB_SIDE)?
                } else {
                    let img = decode::decode(&absolute(file))?;
                    let orig = (img.width(), img.height());
                    (img, orig)
                };
                println!("原圖 {} x {}，輸出 {} x {}，{:?}", orig.0, orig.1, img.width(), img.height(), started.elapsed());
                img.to_rgba8().save(out)?;
                return Ok(());
            }
            "--stats" => {
                let catalog = Catalog::open(&Catalog::default_path())?;
                return scan::print_stats(&catalog);
            }
            "--update" => return update::run_cli(),
            "--associate" => return assoc::run_cli(&args[1..]),
            "--unassociate" => return assoc::run_cli_remove(),
            "-V" | "--version" => {
                println!("{APP_TITLE}");
                return Ok(());
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => bail!("不認得的選項 {other}\n\n{USAGE}"),
        }
    }

    update::wait_for_previous();
    let start = args.first().map(|a| absolute(a));
    let catalog = Arc::new(Catalog::open(&Catalog::default_path())?);

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_TITLE)
        .with_inner_size([1360.0, 860.0])
        .with_min_inner_size([640.0, 400.0])
        .with_drag_and_drop(true);
    // 視窗與工作列的圖示；解不開就沿用預設圖示，不傳空圖示給系統
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        #[cfg(windows)]
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::windows::EventLoopBuilderExtWindows;
            builder.with_msg_hook(clipboard::msg_hook);
        })),
        ..Default::default()
    };
    eframe::run_native(
        "hosee",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, catalog, start)))),
    )
    .map_err(|e| anyhow::anyhow!("視窗啟動失敗：{e}"))
}
