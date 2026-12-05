//! 介面：管理模式（資料夾樹＋縮圖格＋屬性）與檢視模式（單張、縮放、前後翻）。

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Key, Pos2, Rect, RichText, Sense, TextureHandle, TextureOptions, Vec2,
};

use crate::catalog::Catalog;
use crate::fileops::{self, Transfer, Undo};
use crate::loader::{self, mtime_secs, Loaded, Loader, Tier};
use crate::{archive, decode, dupes, meta};

/// 縮圖貼圖佔用的記憶體上限，超過就丟掉最久沒畫到的。
/// 用位元組算而不是張數：縮圖最大到 1024px，一張就可能 4 MB。
const MAX_THUMB_BYTES: usize = 768 * 1024 * 1024;
/// 預讀順序：目前這張、下一張、上一張、下下張。
const READ_AHEAD: [isize; 4] = [0, 1, -1, 2];
/// 縮圖格的顯示大小範圍（上限等於存進目錄資料庫的縮圖邊長，再大就會糊）。
const THUMB_RANGE: std::ops::RangeInclusive<f32> = 64.0..=crate::loader::THUMB_SIDE as f32;
/// 縮圖格裡日期分組標題列的高度。
const HEADER_HEIGHT: f32 = 30.0;
/// 復原堆疊最多記幾步。
const MAX_UNDO: usize = 30;
/// 「複製／移動到」記住最近幾個目的地。
const MAX_RECENT: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Manage,
    View,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Date,
    Taken,
    Size,
    Type,
}

impl SortKey {
    const ALL: [SortKey; 5] = [SortKey::Name, SortKey::Date, SortKey::Taken, SortKey::Size, SortKey::Type];

    fn label(self) -> &'static str {
        match self {
            SortKey::Name => "名稱",
            SortKey::Date => "修改日期",
            SortKey::Taken => "拍攝日期",
            SortKey::Size => "大小",
            SortKey::Type => "類型",
        }
    }

    fn config(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Date => "date",
            SortKey::Taken => "taken",
            SortKey::Size => "size",
            SortKey::Type => "type",
        }
    }

    /// 可以依日期分組的排序方式
    fn is_date(self) -> bool {
        matches!(self, SortKey::Date | SortKey::Taken)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Zoom {
    Fit,
    Scale(f32),
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub mtime: i64,
    pub rating: u8,
    /// 拍攝時間（當地時間秒數）；None 是還沒讀或沒有 EXIF
    pub taken: Option<i64>,
    /// 拍攝時間讀過了（`taken` 是 None 就表示沒有 EXIF），不必再讀
    pub taken_known: bool,
}

impl FileEntry {
    /// 依日期排序、分組用的時間（當地時間秒數）：依拍攝日期時沒有 EXIF 就用修改時間。
    pub fn date_key(&self, key: SortKey) -> i64 {
        match (key, self.taken) {
            (SortKey::Taken, Some(t)) => t,
            _ => loader::local_secs(self.mtime),
        }
    }
}

struct ThumbSlot {
    tex: Option<TextureHandle>,
    /// 目前貼圖是哪一級
    tier: Tier,
    /// 已經排入佇列的最高級別，避免同一張重複要求
    requested: Tier,
    failed: bool,
    orig: (u32, u32),
    last_used: u64,
}

/// 裁切選取狀態，座標是畫面方向下的影像像素。
#[derive(Default)]
struct CropState {
    anchor: Option<egui::Pos2>,
    sel: Option<Rect>,
}

/// 把選取框換成整數像素的（x, y, 寬, 高），並夾在影像範圍內。
pub fn crop_pixels(sel: Rect, size: (u32, u32)) -> (u32, u32, u32, u32) {
    let edge = |v: f32, max: u32| (v.round().max(0.0) as u32).min(max);
    let (x0, x1) = (edge(sel.min.x, size.0), edge(sel.max.x, size.0));
    let (y0, y1) = (edge(sel.min.y, size.1), edge(sel.max.y, size.1));
    (x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
}

enum FullSlot {
    /// `frames` 是動畫的每一格與顯示毫秒數，一般影像只有一格
    Ready { frames: Vec<(TextureHandle, u32)>, orig: (u32, u32), started: Instant },
    Failed(String),
}

impl FullSlot {
    /// 現在該顯示哪一格，以及離換下一格還有多久（不是動畫就是 None）。
    fn current(frames: &[(TextureHandle, u32)], started: Instant) -> (&TextureHandle, Option<Duration>) {
        let total: u64 = frames.iter().map(|f| f.1 as u64).sum();
        if frames.len() < 2 || total == 0 {
            return (&frames[0].0, None);
        }
        let mut t = started.elapsed().as_millis() as u64 % total;
        for (tex, delay) in frames {
            if t < *delay as u64 {
                return (tex, Some(Duration::from_millis(*delay as u64 - t)));
            }
            t -= *delay as u64;
        }
        (&frames[0].0, Some(Duration::from_millis(frames[0].1 as u64)))
    }
}

/// 改名對話框。
struct RenameDialog {
    paths: Vec<PathBuf>,
    /// 單一檔案：完整新檔名；多個檔案：範本
    text: String,
    start: u32,
    digits: usize,
    focus: bool,
    /// 每個檔案的拍攝時間（沒有 EXIF 用修改時間），開對話框時讀一次
    times: Vec<chrono::NaiveDateTime>,
}

/// 重複照片視窗。
struct DupesWindow {
    scan: Option<dupes::Scan>,
    hashes: Vec<(PathBuf, u64)>,
    max_distance: u32,
    groups: Vec<Vec<usize>>,
    /// 勾選要刪除的
    marked: HashSet<PathBuf>,
    textures: HashMap<PathBuf, Option<TextureHandle>>,
}

impl DupesWindow {
    fn regroup(&mut self) {
        let hashes: Vec<u64> = self.hashes.iter().map(|h| h.1).collect();
        self.groups = dupes::group(&hashes, self.max_distance);
        let alive: HashSet<&PathBuf> = self.groups.iter().flatten().map(|&i| &self.hashes[i].0).collect();
        self.marked.retain(|p| alive.contains(p));
    }
}

// ───────────────────────── 縮圖格版面 ─────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum RowKind {
    Header(String),
    /// 這一列的格子：從 `start` 開始 `len` 格
    Cells { start: usize, len: usize },
}

/// 設定視窗的分頁
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Assoc,
    Cache,
}

/// 設定視窗：開著時才存在；檔案關聯的勾選先記在這裡，按「套用」才寫進登錄
struct SettingsWindow {
    tab: SettingsTab,
    /// 每個可關聯副檔名的勾選
    picked: BTreeSet<&'static str>,
    /// 登錄裡的現況（開視窗、套用後重讀）
    states: HashMap<&'static str, crate::assoc::ExtState>,
    /// 已登記的開啟指令；和目前執行檔不同時提示重新套用
    registered_command: Option<String>,
    stats: Option<crate::catalog::Stats>,
    /// 最近一次操作的結果：（是不是錯誤，訊息）
    message: Option<(bool, String)>,
}

impl SettingsWindow {
    fn new(catalog: &Catalog, tab: SettingsTab) -> Self {
        let mut window = Self {
            tab,
            picked: BTreeSet::new(),
            states: HashMap::new(),
            registered_command: None,
            stats: None,
            message: None,
        };
        window.reload_assoc();
        // 還沒登記過任何副檔名：先勾常用的，按套用就好
        window.picked = if window.states.values().any(|s| s.registered) {
            window.states.iter().filter(|(_, s)| s.registered).map(|(e, _)| *e).collect()
        } else {
            crate::assoc::GROUPS.iter().filter(|g| g.default_on).flat_map(|g| g.exts.iter().copied()).collect()
        };
        window.stats = catalog.stats().ok();
        window
    }

    fn reload_assoc(&mut self) {
        let reg = crate::assoc::Registry::default();
        self.states = crate::assoc::all_exts().map(|e| (e, reg.state(e))).collect();
        self.registered_command = reg.registered_command();
    }

    /// 勾選和登錄現況不一樣：要按套用
    fn assoc_dirty(&self) -> bool {
        self.states.iter().any(|(e, s)| s.registered != self.picked.contains(e))
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    y: f32,
    height: f32,
    /// 這一列（標題列則是它那一組）的第一格；依格子編號找列時用
    first: usize,
    kind: RowKind,
}

/// 縮圖格的版面：一般是固定大小的格子一列列排；依日期分組時每組前面多一列標題，每組從新的一列開始。
/// 座標都是捲動內容的座標（左上角是 0,0）。
#[derive(Clone, Debug, Default)]
pub struct GridLayout {
    cell: Vec2,
    rows: Vec<Row>,
    total: usize,
}

impl GridLayout {
    /// `blocks` 是（起始格, 標題）；第一組之前的格子（子資料夾）不加標題。
    pub fn new(total: usize, cols: usize, cell: Vec2, blocks: &[(usize, String)]) -> Self {
        let cols = cols.max(1);
        let mut rows = Vec::new();
        let mut y = 0.0;
        let mut starts: Vec<(usize, Option<&str>)> = Vec::new();
        if blocks.first().is_none_or(|b| b.0 > 0) {
            starts.push((0, None));
        }
        starts.extend(blocks.iter().map(|(i, label)| (*i, Some(label.as_str()))));
        for (n, &(start, label)) in starts.iter().enumerate() {
            let end = starts.get(n + 1).map_or(total, |s| s.0).min(total);
            if let Some(label) = label {
                rows.push(Row { y, height: HEADER_HEIGHT, first: start, kind: RowKind::Header(label.to_owned()) });
                y += HEADER_HEIGHT;
            }
            let mut i = start;
            while i < end {
                let len = cols.min(end - i);
                rows.push(Row { y, height: cell.y, first: i, kind: RowKind::Cells { start: i, len } });
                y += cell.y;
                i += len;
            }
        }
        Self { cell, rows, total }
    }

    pub fn height(&self) -> f32 {
        self.rows.last().map_or(0.0, |r| r.y + r.height)
    }

    /// 格子所在的列號。
    fn row_of(&self, index: usize) -> Option<usize> {
        // 最後一個 first <= index 的列；標題列的 first 和它下面第一列相同，所以會落在格子列上
        let pos = self.rows.partition_point(|r| r.first <= index).checked_sub(1)?;
        match self.rows[pos].kind {
            RowKind::Cells { start, len } if (start..start + len).contains(&index) => Some(pos),
            _ => None,
        }
    }

    pub fn cell_rect(&self, index: usize) -> Option<Rect> {
        let row = &self.rows[self.row_of(index)?];
        let RowKind::Cells { start, .. } = row.kind else { return None };
        Some(Rect::from_min_size(pos2((index - start) as f32 * self.cell.x, row.y), self.cell))
    }

    /// 和 [y0, y1] 重疊的列。
    fn rows_between(&self, y0: f32, y1: f32) -> std::ops::Range<usize> {
        let first = self.rows.partition_point(|r| r.y + r.height <= y0);
        let last = self.rows.partition_point(|r| r.y < y1);
        first..last.max(first)
    }

    pub fn hit(&self, p: Pos2) -> Option<usize> {
        let row = self.rows.get(self.rows_between(p.y, p.y + 0.001).start)?;
        let RowKind::Cells { start, len } = row.kind else { return None };
        if p.x < 0.0 || p.y < row.y {
            return None;
        }
        let col = (p.x / self.cell.x) as usize;
        (col < len).then_some(start + col)
    }

    /// 框選矩形（兩個對角點）碰到哪些格子。
    pub fn marquee(&self, a: Pos2, b: Pos2) -> BTreeSet<usize> {
        let rect = Rect::from_two_pos(a, b);
        let mut hits = BTreeSet::new();
        if rect.max.x < 0.0 || rect.max.y < 0.0 {
            return hits;
        }
        let col0 = (rect.min.x.max(0.0) / self.cell.x).floor() as usize;
        let col1 = (rect.max.x / self.cell.x).floor() as usize;
        for row in &self.rows[self.rows_between(rect.min.y.max(0.0), rect.max.y.max(0.0) + 0.001)] {
            if let RowKind::Cells { start, len } = row.kind {
                for col in col0..=col1.min(len - 1) {
                    hits.insert(start + col);
                }
            }
        }
        hits
    }

    /// 上下移動 `rows` 列（負的往上），盡量保持在同一欄。
    pub fn step_rows(&self, index: usize, rows: isize) -> usize {
        let Some(mut r) = self.row_of(index) else { return index };
        let RowKind::Cells { start, .. } = self.rows[r].kind else { return index };
        let col = index - start;
        let mut left = rows.unsigned_abs();
        while left > 0 {
            let next = if rows < 0 { r.checked_sub(1) } else { Some(r + 1).filter(|&n| n < self.rows.len()) };
            let Some(next) = next else { break };
            r = next;
            if matches!(self.rows[r].kind, RowKind::Cells { .. }) {
                left -= 1;
            }
        }
        match self.rows[r].kind {
            RowKind::Cells { start, len } => start + col.min(len - 1),
            // 停在最上面的標題列，就到第一格
            RowKind::Header(_) => (0..self.rows.len())
                .find_map(|i| match self.rows[i].kind {
                    RowKind::Cells { start, .. } => Some(start),
                    _ => None,
                })
                .unwrap_or(index),
        }
        .min(self.total.saturating_sub(1))
    }
}

/// 依日期把排好的檔案切成組：（起始格, 標題）。
fn date_blocks(files: &[FileEntry], key: SortKey, base: usize) -> Vec<(usize, String)> {
    const WEEKDAYS: [&str; 7] = ["一", "二", "三", "四", "五", "六", "日"];
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut last_day = None;
    for (i, f) in files.iter().enumerate() {
        let day = f.date_key(key).div_euclid(86_400);
        if last_day != Some(day) {
            last_day = Some(day);
            out.push((base + i, String::new()));
        }
    }
    // 補上每組的日期與張數
    for n in 0..out.len() {
        let start = out[n].0 - base;
        let end = out.get(n + 1).map_or(files.len(), |b| b.0 - base);
        let label = chrono::DateTime::from_timestamp(files[start].date_key(key), 0)
            .map(|t| {
                let date = t.naive_utc().date();
                use chrono::Datelike;
                format!("{}（星期{}）", date.format("%Y-%m-%d"), WEEKDAYS[date.weekday().num_days_from_monday() as usize])
            })
            .unwrap_or_default();
        out[n].1 = format!("{label}　{} 張", end - start);
    }
    out
}

pub struct App {
    ctx: egui::Context,
    catalog: Arc<Catalog>,
    loader: Loader,
    mode: Mode,

    dir: PathBuf,
    /// 瀏覽紀錄：滑鼠側鍵「上一頁／下一頁」用
    back_stack: Vec<PathBuf>,
    forward_stack: Vec<PathBuf>,
    history_nav: bool,
    path_edit: String,
    subdirs: Vec<PathBuf>,
    /// 完全沒有內容的子資料夾：縮圖格用不同顏色標示，按 Delete 免確認直接刪
    empty_dirs: HashSet<PathBuf>,
    all_files: Vec<FileEntry>,
    files: Vec<FileEntry>,
    /// 不是影像也不是影片的檔案（文件、音樂等）：數量與總大小。不顯示在縮圖格，但要讓人知道資料夾不是空的
    other_files: (usize, u64),
    /// 隱藏的子資料夾數：不顯示，但資料夾不能因此被說成是空的
    hidden_dirs: usize,
    /// 縮圖格的選取位置：前 `subdirs.len()` 格是子資料夾，其後是檔案
    sel: Option<usize>,
    /// 多選的格子索引；`sel` 是其中的焦點格（屬性面板、Shift 點選的起點）
    picked: BTreeSet<usize>,
    /// 拖曳框選中：起點（縮圖格內容座標）與拖曳前要保留的選取（按著 Ctrl／Shift 拖曳時）
    marquee: Option<(Pos2, BTreeSet<usize>)>,
    scroll_to_sel: bool,
    grid_cols: usize,
    grid_offset: f32,
    grid_height: f32,
    /// 上一格縮圖區在畫面上的可視範圍
    grid_rect: Rect,

    thumbs: HashMap<PathBuf, ThumbSlot>,
    frame_no: u64,
    thumb_size: f32,
    sort: SortKey,
    sort_desc: bool,
    min_rating: u8,

    drives: Vec<(PathBuf, String)>,
    tree_children: HashMap<PathBuf, Vec<PathBuf>>,

    view_idx: usize,
    wanted: Vec<PathBuf>,
    fulls: HashMap<PathBuf, FullSlot>,
    zoom: Zoom,
    last_scale: f32,
    pan: Vec2,
    rotation: u8,
    crop: CropState,
    wheel_acc: f32,
    fullscreen: bool,
    show_info: bool,

    info_cache: Option<(PathBuf, Vec<(String, String)>)>,
    /// 等待確認的永久刪除（Shift+Delete）：目標與它是不是資料夾（開確認框當下記下，之後切目錄也不會判斷錯）。
    /// 一般 Delete 直接進資源回收筒，不必確認
    confirm_delete: Option<Vec<(PathBuf, bool)>>,
    /// 刪除鍵按下後還沒放開：按住時的鍵盤連發不再刪下一張
    delete_held: bool,
    /// 最後點的是左側樹狀列：這時 Delete 刪的是目前所在的資料夾，而不是縮圖區選取的項目
    tree_focus: bool,
    status: String,
    last_title: String,
    /// OTA 更新：背景檢查／下載，`update_window` 是更新視窗開著沒
    updater: crate::update::Updater,
    update_window: bool,
    /// 啟動時的自動檢查：沒有新版就安靜結束，不開視窗
    update_silent: bool,

    /// 依日期分組顯示（排序是修改日期或拍攝日期時才有作用）
    group_by_date: bool,
    layout: GridLayout,
    /// 可復原的操作，最後一個是最新的；附帶當時的評等，還原刪除時補回去
    undo: Vec<(Undo, Vec<(PathBuf, u8)>)>,
    /// 「複製／移動到」對話框
    transfer: Option<(Transfer, Vec<PathBuf>, String)>,
    recent_dests: Vec<PathBuf>,
    rename: Option<RenameDialog>,
    dupes: Option<DupesWindow>,
    settings: Option<SettingsWindow>,
    /// 背景清除縮圖快取中：完成時送回結果。放在 App 上，清除途中關掉設定視窗也收得到
    thumb_clearing: Option<Receiver<Result<(), String>>>,
    /// 從縮圖格拖出來、準備丟到資料夾的檔案
    drag_files: Option<Vec<PathBuf>>,
    /// 拖出視窗的拖放結束後，下一格補送「左鍵放開」給 egui（放開的訊息被系統的拖放迴圈吃掉了）
    release_pointer: Option<Pos2>,
    /// 拖出去又放回自己視窗的檔案：winit 接著會補送「拖進來」，收到這些路徑時略過一次，不開啟
    own_drop: Option<Vec<PathBuf>>,
    drop_target: Option<PathBuf>,
    /// 監看目前資料夾：外部新增、刪除、修改檔案時自動重新整理
    watcher: Option<notify::RecommendedWatcher>,
    watch_rx: Option<Receiver<()>>,
    watch_dirty: Option<Instant>,
    /// 上一格 V 鍵是不是按著（偵測 Ctrl+V 剛按下的那一格）
    /// 這一格有沒有按 Ctrl+V（訊息攔截來的，每格開頭取一次）
    paste_key: bool,
    /// 復原堆疊最上面那筆剛才復原失敗過（記堆疊深度）；同一筆再失敗一次就略過它
    undo_failed_at: Option<usize>,

    /// 檢視模式正在播放的影片（離開檢視或換到別的檔案就丟掉，播放隨之停止）
    player: Option<(PathBuf, crate::video::Player)>,
    /// 影片目前這一格的貼圖
    video_tex: Option<TextureHandle>,
    video_volume: f32,
    video_muted: bool,
    /// 縮圖格顯示的影片長度（毫秒）；None 是查過但資料庫還沒有
    durations: HashMap<PathBuf, Option<u64>>,
}

/// 設定視窗的「檔案關聯」分頁
fn settings_assoc(ui: &mut egui::Ui, window: &mut SettingsWindow) {
    use crate::assoc::{self, GROUPS};
    if !cfg!(windows) {
        ui.label("檔案關聯只支援 Windows。");
        return;
    }
    ui.label("勾選要用 hoSee 開啟的檔案類型，按「套用」登記（只影響目前的使用者，不需要系統管理員權限）。");
    ui.add_space(4.0);
    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
        for group in GROUPS {
            let on = group.exts.iter().filter(|e| window.picked.contains(*e)).count();
            let mut all = on == group.exts.len();
            ui.horizontal(|ui| {
                let response = ui.add(egui::Checkbox::new(&mut all, RichText::new(group.name).strong()).indeterminate(on > 0 && on < group.exts.len()));
                if response.changed() {
                    for ext in group.exts {
                        if all {
                            window.picked.insert(ext);
                        } else {
                            window.picked.remove(ext);
                        }
                    }
                }
                ui.weak(format!("{on}／{}", group.exts.len()));
            });
            ui.indent(group.name, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for ext in group.exts {
                        let mut checked = window.picked.contains(ext);
                        let state = window.states.get(ext).copied().unwrap_or_default();
                        let mut text = RichText::new(format!(".{ext}"));
                        if state.default {
                            text = text.color(Color32::from_rgb(140, 210, 140));
                        }
                        let response = ui.checkbox(&mut checked, text).on_hover_text(match (state.registered, state.default) {
                            (_, true) => "已設成預設程式",
                            (true, false) => "已登記，但預設程式還不是 hoSee",
                            _ => "還沒登記",
                        });
                        if response.changed() {
                            if checked {
                                window.picked.insert(ext);
                            } else {
                                window.picked.remove(ext);
                            }
                        }
                    }
                });
            });
            ui.add_space(2.0);
        }
    });
    ui.weak("綠色的副檔名表示 hoSee 已經是預設程式。");

    let exe = assoc::current_exe().ok();
    let stale = match (&window.registered_command, &exe) {
        (Some(cmd), Some(exe)) => !cmd.eq_ignore_ascii_case(&assoc::open_command(exe)),
        _ => false,
    };
    if stale {
        ui.colored_label(Color32::from_rgb(255, 200, 90), "目前的關聯指向另一份 hoSee，按「套用」改成這一份。");
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui.add_enabled(window.assoc_dirty() || stale, egui::Button::new("套用")).clicked() {
            let exts: Vec<&str> = window.picked.iter().copied().collect();
            let result = exe
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("找不到目前執行檔的位置"))
                .and_then(|exe| assoc::Registry::default().apply(exe, &exts));
            window.message = Some(match result {
                Ok(()) if exts.is_empty() => (false, "已移除 hoSee 的檔案關聯。".to_owned()),
                Ok(()) => (false, format!("已登記 {} 種副檔名。要設成預設程式，請按「設為預設程式…」在 Windows 設定裡選擇 hoSee。", exts.len())),
                Err(e) => (true, format!("套用失敗：{e:#}")),
            });
            window.reload_assoc();
        }
        let registered = window.states.values().any(|s| s.registered);
        if ui
            .add_enabled(registered, egui::Button::new("設為預設程式…"))
            .on_hover_text("開啟 Windows「預設應用程式」設定（Windows 不允許程式自己把自己設成預設）")
            .on_disabled_hover_text("先按「套用」登記")
            .clicked()
        {
            if let Err(e) = assoc::open_default_apps() {
                window.message = Some((true, format!("{e:#}")));
            }
        }
        if ui.button("重新讀取").on_hover_text("在 Windows 設定改完預設程式後，按這裡更新顯示").clicked() {
            window.reload_assoc();
            window.message = None;
        }
    });
}

// ───────────────────────── 純函式 ─────────────────────────

/// 刪除方式
#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    /// 送進資源回收筒
    Trash,
    /// 直接從磁碟移除，資料夾連同內容
    Permanent,
}

fn remove_paths(paths: &[PathBuf], how: Removal) -> Result<(), String> {
    if how == Removal::Trash {
        return trash::delete_all(paths).map_err(|e| e.to_string());
    }
    for path in paths {
        let result = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
        result.map_err(|e| format!("{}：{e}", path.display()))?;
    }
    Ok(())
}

/// 資料夾內容：子資料夾（含壓縮檔）、影像，以及沒顯示出來的東西。
#[derive(Default)]
struct Listing {
    subdirs: Vec<PathBuf>,
    files: Vec<FileEntry>,
    /// 其他檔案（文件、音樂…）的個數與總大小
    other_files: (usize, u64),
    hidden_dirs: usize,
}

/// 影片時間：未滿一小時是 m:ss，否則 h:mm:ss。
pub fn format_duration(seconds: f64) -> String {
    let total = if seconds.is_finite() { seconds.max(0.0) as u64 } else { 0 };
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// 縮圖格右下角的影片標記：▶ 加長度（還不知道長度就只畫 ▶）。
fn paint_video_badge(painter: &egui::Painter, image_area: Rect, ms: Option<u64>) {
    let text = match ms {
        Some(ms) => format!("▶ {}", format_duration(ms as f64 / 1000.0)),
        None => "▶".to_owned(),
    };
    let galley = painter.layout_no_wrap(text, FontId::proportional(12.0), Color32::WHITE);
    let pad = vec2(4.0, 1.0);
    let rect = Rect::from_min_size(image_area.right_bottom() - galley.size() - pad * 2.0 - vec2(3.0, 3.0), galley.size() + pad * 2.0);
    painter.rect_filled(rect, 3.0, Color32::from_black_alpha(170));
    painter.galley(rect.min + pad, galley, Color32::WHITE);
}

/// 進資源回收筒的可以復原，狀態列順便提示。
fn undo_hint(how: Removal) -> &'static str {
    if how == Removal::Trash { "（Ctrl+Z 可以復原）" } else { "" }
}

fn removed_word(how: Removal) -> &'static str {
    if how == Removal::Trash { "移到資源回收筒" } else { "永久刪除" }
}

/// 自然排序：數字段照數值比（`2.jpg` 排在 `10.jpg` 前面），其餘不分大小寫。
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut digits = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(c);
                        it.next();
                    }
                    digits
                };
                let (da, db) = (take(&mut ai), take(&mut bi));
                let (ta, tb) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(ca), Some(cb)) => {
                let ord = ca.to_lowercase().cmp(cb.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

fn extension_lower(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// 依評等篩選後排序。
pub fn sort_filter(all: &[FileEntry], key: SortKey, desc: bool, min_rating: u8) -> Vec<FileEntry> {
    let mut out: Vec<FileEntry> = all.iter().filter(|f| f.rating >= min_rating).cloned().collect();
    out.sort_by(|a, b| {
        let by_name = || natural_cmp(&a.name, &b.name);
        match key {
            SortKey::Name => by_name(),
            SortKey::Date => a.mtime.cmp(&b.mtime).then_with(by_name),
            SortKey::Taken => a.date_key(key).cmp(&b.date_key(key)).then_with(by_name),
            SortKey::Size => a.size.cmp(&b.size).then_with(by_name),
            SortKey::Type => extension_lower(&a.path).cmp(&extension_lower(&b.path)).then_with(by_name),
        }
    });
    if desc {
        out.reverse();
    }
    out
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_time(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn stars(rating: u8) -> String {
    "★".repeat(rating as usize)
}

fn is_hidden(md: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const HIDDEN: u32 = 0x2;
        const SYSTEM: u32 = 0x4;
        md.file_attributes() & (HIDDEN | SYSTEM) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = md;
        false
    }
}

/// 資料夾裡完全沒有東西（連隱藏檔都沒有）；讀不到的當成非空，以免誤刪不經確認。
fn is_empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).map(|mut it| it.next().is_none()).unwrap_or(false)
}

fn list_subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.metadata().map(|m| m.is_dir() && !is_hidden(&m)).unwrap_or(false))
        .map(|e| e.path())
        .collect();
    out.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    out
}

/// 列出磁碟機與樹狀列要顯示的文字（仿檔案總管：「磁碟名稱 (D:)」）。
fn list_drives() -> Vec<(PathBuf, String)> {
    let drives: Vec<(PathBuf, String)> = ('A'..='Z')
        .map(|c| PathBuf::from(format!("{c}:\\")))
        .filter(|p| p.exists())
        .map(|p| {
            let label = drive_label(&p);
            (p, label)
        })
        .collect();
    if drives.is_empty() {
        vec![(PathBuf::from("/"), "/".to_owned())]
    } else {
        drives
    }
}

/// 磁碟機的顯示文字：有磁碟名稱就是「名稱 (D:)」；沒設名稱的本機硬碟顯示「本機磁碟 (D:)」，其餘只顯示代號。
#[cfg(windows)]
fn drive_label(root: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn GetVolumeInformationW(
            root_path_name: *const u16,
            volume_name_buffer: *mut u16,
            volume_name_size: u32,
            volume_serial_number: *mut u32,
            maximum_component_length: *mut u32,
            file_system_flags: *mut u32,
            file_system_name_buffer: *mut u16,
            file_system_name_size: u32,
        ) -> i32;
        fn GetDriveTypeW(root_path_name: *const u16) -> u32;
    }
    const DRIVE_FIXED: u32 = 3;

    let fallback = root.to_string_lossy().into_owned();
    let letter = fallback.trim_end_matches('\\').to_owned();
    let wide: Vec<u16> = root.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut buf = [0u16; 261];
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    let name = if ok != 0 {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    } else {
        String::new()
    };
    if !name.trim().is_empty() {
        format!("{name} ({letter})")
    } else if unsafe { GetDriveTypeW(wide.as_ptr()) } == DRIVE_FIXED {
        format!("本機磁碟 ({letter})")
    } else {
        fallback
    }
}

#[cfg(not(windows))]
fn drive_label(root: &Path) -> String {
    root.to_string_lossy().into_owned()
}

fn default_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join("Pictures"))
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 內建字型沒有中文字，掛上系統的微軟正黑體當後備。
fn install_cjk_font(ctx: &egui::Context) {
    let candidates = [r"C:\Windows\Fonts\msjh.ttc", r"C:\Windows\Fonts\msjh.ttf", r"C:\Windows\Fonts\mingliu.ttc"];
    let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("cjk".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// 把貼圖畫進 `rect`，`quarter_turns` 是順時針轉幾個 90 度。
fn paint_rotated(painter: &egui::Painter, tex: &TextureHandle, rect: Rect, quarter_turns: u8) {
    let corners = [rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom()];
    let uvs = [pos2(0.0, 0.0), pos2(1.0, 0.0), pos2(1.0, 1.0), pos2(0.0, 1.0)];
    let mut mesh = egui::Mesh::with_texture(tex.id());
    for (i, pos) in corners.into_iter().enumerate() {
        let uv = uvs[(i + 4 - quarter_turns as usize % 4) % 4];
        mesh.vertices.push(egui::epaint::Vertex { pos, uv, color: Color32::WHITE });
    }
    mesh.indices = vec![0, 1, 2, 0, 2, 3];
    painter.add(egui::Shape::mesh(mesh));
}

/// 在 `area` 裡等比例置中放一個 `size` 大小的東西（不放大）。
fn fit_rect(area: Rect, size: Vec2) -> Rect {
    if size.x <= 0.0 || size.y <= 0.0 {
        return area;
    }
    let scale = (area.width() / size.x).min(area.height() / size.y).min(1.0);
    Rect::from_center_size(area.center(), size * scale)
}

/// 資料夾樹上的拖放狀態：拖著檔案經過哪個資料夾，那個資料夾就是放下的目標。
struct TreeDrop<'a> {
    active: bool,
    pointer: Option<Pos2>,
    target: &'a mut Option<PathBuf>,
}

fn tree_node(
    ui: &mut egui::Ui,
    path: &Path,
    label: &str,
    current: &Path,
    cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
    nav: &mut Option<PathBuf>,
    drop: &mut TreeDrop<'_>,
) {
    let text = if current == path {
        RichText::new(label).strong().color(Color32::from_rgb(120, 190, 255))
    } else {
        RichText::new(label)
    };
    let response = egui::CollapsingHeader::new(text)
        .id_salt(path)
        .default_open(current != path && current.starts_with(path))
        .show(ui, |ui| {
            // 展開時才讀子資料夾
            let children = cache.entry(path.to_path_buf()).or_insert_with(|| list_subdirs(path)).clone();
            for child in children {
                let name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                tree_node(ui, &child, &name, current, cache, nav, drop);
            }
        });
    let header = &response.header_response;
    if drop.active && drop.pointer.is_some_and(|p| header.rect.contains(p)) {
        *drop.target = Some(path.to_path_buf());
        ui.painter().rect_stroke(header.rect.expand(1.0), 3.0, egui::Stroke::new(2.0_f32, Color32::from_rgb(90, 200, 120)), egui::StrokeKind::Outside);
    }
    if header.clicked() {
        *nav = Some(path.to_path_buf());
    }
}

// ───────────────────────── App ─────────────────────────

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, catalog: Arc<Catalog>, start: Option<PathBuf>) -> Self {
        install_cjk_font(&cc.egui_ctx);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let thumb_size = catalog
            .get_config("thumb_size")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(160.0)
            .clamp(*THUMB_RANGE.start(), *THUMB_RANGE.end());

        let mut app = Self {
            ctx: cc.egui_ctx.clone(),
            loader: Loader::new(cc.egui_ctx.clone(), catalog.clone()),
            catalog,
            mode: Mode::Manage,
            dir: PathBuf::new(),
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            history_nav: false,
            path_edit: String::new(),
            subdirs: Vec::new(),
            empty_dirs: HashSet::new(),
            other_files: (0, 0),
            hidden_dirs: 0,
            all_files: Vec::new(),
            files: Vec::new(),
            sel: None,
            picked: BTreeSet::new(),
            marquee: None,
            scroll_to_sel: false,
            grid_cols: 1,
            grid_offset: 0.0,
            grid_height: 0.0,
            grid_rect: Rect::NOTHING,
            thumbs: HashMap::new(),
            frame_no: 0,
            thumb_size,
            sort: SortKey::Name,
            sort_desc: false,
            min_rating: 0,
            drives: list_drives(),
            tree_children: HashMap::new(),
            view_idx: 0,
            wanted: Vec::new(),
            fulls: HashMap::new(),
            zoom: Zoom::Fit,
            last_scale: 1.0,
            pan: Vec2::ZERO,
            rotation: 0,
            crop: CropState::default(),
            wheel_acc: 0.0,
            fullscreen: false,
            show_info: false,
            info_cache: None,
            confirm_delete: None,
            delete_held: false,
            tree_focus: false,
            status: String::new(),
            last_title: String::new(),
            updater: crate::update::Updater::new(cc.egui_ctx.clone()),
            update_window: false,
            update_silent: false,
            group_by_date: false,
            layout: GridLayout::default(),
            undo: Vec::new(),
            transfer: None,
            recent_dests: Vec::new(),
            rename: None,
            dupes: None,
            settings: None,
            thumb_clearing: None,
            drag_files: None,
            release_pointer: None,
            own_drop: None,
            drop_target: None,
            watcher: None,
            watch_rx: None,
            watch_dirty: None,
            paste_key: false,
            undo_failed_at: None,
            player: None,
            video_tex: None,
            video_volume: 1.0,
            video_muted: false,
            durations: HashMap::new(),
        };
        app.sort = SortKey::ALL.into_iter().find(|k| app.catalog.get_config("sort").as_deref() == Some(k.config())).unwrap_or(SortKey::Name);
        app.sort_desc = app.catalog.get_config("sort_desc").as_deref() == Some("1");
        app.group_by_date = app.catalog.get_config("group_by_date").as_deref() == Some("1");
        app.video_volume = app.catalog.get_config("video_volume").and_then(|v| v.parse().ok()).unwrap_or(1.0f32).clamp(0.0, 1.0);
        app.video_muted = app.catalog.get_config("video_muted").as_deref() == Some("1");
        app.recent_dests = app
            .catalog
            .get_config("recent_dests")
            .map(|v| v.lines().map(PathBuf::from).filter(|p| p.is_dir()).collect())
            .unwrap_or_default();
        // 上次留下的復原備份已經用不到了
        fileops::clean_stale_backups();
        // 只有發佈版才在啟動時自動檢查，開發與測試時不連網
        if !cfg!(debug_assertions) && app.auto_update_enabled() && std::env::var_os("HOSEE_NO_UPDATE").is_none() {
            app.update_silent = true;
            app.updater.check();
        }

        match start {
            Some(path) if archive::is_archive(&path) => app.load_dir(&path),
            Some(path) if path.is_file() => app.open_file(&cc.egui_ctx, &path),
            Some(path) if path.is_dir() => app.load_dir(&path),
            _ => {
                let last = app.catalog.get_config("last_dir").map(PathBuf::from).filter(|p| p.is_dir());
                app.load_dir(&last.unwrap_or_else(default_dir));
            }
        }
        app
    }

    // ── 資料夾 ──

    /// 讀資料夾（或壓縮檔）內容。
    fn read_listing(&self, dir: &Path) -> Result<Listing, String> {
        let mut listing = Listing::default();
        if archive::is_archive(dir) {
            let entries = archive::list(dir).map_err(|e| format!("{e:#}"))?;
            let mtime = std::fs::metadata(dir).map(|m| mtime_secs(&m)).unwrap_or(0);
            for entry in entries {
                let path = entry.inner.split('/').fold(dir.to_path_buf(), |p, part| p.join(part));
                // 壓縮檔內的圖不讀 EXIF（每次都要整個解出來），依拍攝日期排序時用修改時間
                listing.files.push(FileEntry { path, name: entry.inner, size: entry.size, mtime, rating: 0, taken: None, taken_known: true });
            }
            return Ok(listing);
        }
        let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
        let ratings = self.catalog.ratings(dir);
        let taken = self.catalog.taken_map(dir);
        for entry in entries.flatten() {
            let Ok(md) = entry.metadata() else { continue };
            let path = entry.path();
            if md.is_dir() {
                if is_hidden(&md) {
                    listing.hidden_dirs += 1;
                } else {
                    listing.subdirs.push(path);
                }
            } else if archive::EXTENSIONS.contains(&extension_lower(&path).as_str()) {
                listing.subdirs.push(path);
            } else if decode::is_supported(&path) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let key = name.to_lowercase();
                let rating = ratings.get(&key).copied().unwrap_or(0);
                let (size, mtime) = (md.len(), mtime_secs(&md));
                let cached = taken.get(&key).filter(|t| t.size == size && t.mtime == mtime);
                let taken_known = cached.is_some();
                let taken = cached.and_then(|t| t.value);
                listing.files.push(FileEntry { path, name, size, mtime, rating, taken, taken_known });
            } else {
                listing.other_files.0 += 1;
                listing.other_files.1 += md.len();
            }
        }
        listing.subdirs.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
        Ok(listing)
    }

    /// 目前看的是不是壓縮檔裡面（唯讀）。
    fn in_archive(&self) -> bool {
        archive::is_archive(&self.dir)
    }

    /// 壓縮檔內不能改檔案；是的話在狀態列說明並回傳 true。
    fn refuse_in_archive(&mut self) -> bool {
        let inside = self.in_archive();
        if inside {
            self.status = "壓縮檔內的檔案是唯讀的，只能檢視、複製出來".to_owned();
        }
        inside
    }

    fn load_dir(&mut self, dir: &Path) {
        let Listing { subdirs, files, other_files, hidden_dirs } = match self.read_listing(dir) {
            Ok(listing) => listing,
            Err(e) => {
                self.status = format!("無法開啟 {}：{e}", dir.display());
                self.path_edit = self.dir.to_string_lossy().into_owned();
                return;
            }
        };

        // 一般的切換資料夾才記進瀏覽紀錄；上一頁／下一頁本身由 go_history 處理
        if !self.history_nav && !self.dir.as_os_str().is_empty() && self.dir != dir {
            self.back_stack.push(self.dir.clone());
            self.forward_stack.clear();
        }
        self.dir = dir.to_path_buf();
        self.path_edit = dir.to_string_lossy().into_owned();
        self.empty_dirs = subdirs.iter().filter(|d| is_empty_dir(d)).cloned().collect();
        self.subdirs = subdirs;
        self.all_files = files;
        self.other_files = other_files;
        self.hidden_dirs = hidden_dirs;
        self.fill_taken();
        self.files = sort_filter(&self.all_files, self.sort, self.sort_desc, self.min_rating);
        self.select_one(None);
        self.marquee = None;
        self.grid_offset = 0.0;
        self.scroll_to_sel = true;
        self.thumbs.clear();
        self.durations.clear();
        self.loader.next_generation();
        // 畫面上的縮圖優先，其餘整個資料夾在背景慢慢建好
        // 不管評等篩選，全部都建，之後取消篩選才不必現解
        self.loader.set_background(sort_filter(&self.all_files, self.sort, self.sort_desc, 0).into_iter().map(|f| f.path).collect());
        self.status.clear();
        self.watch_current();
        if !self.in_archive() {
            self.catalog.set_config("last_dir", &self.path_edit);
        }
    }

    /// 依拍攝日期排序或分組時，補讀還沒有快取的拍攝時間（多執行緒一起讀，只讀檔頭）。
    fn fill_taken(&mut self) {
        if self.sort != SortKey::Taken {
            return;
        }
        let missing: Vec<usize> = (0..self.all_files.len()).filter(|&i| !self.all_files[i].taken_known).collect();
        if missing.is_empty() {
            return;
        }
        let catalog = &self.catalog;
        let files = &self.all_files;
        let found = std::sync::Mutex::new(Vec::new());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| loop {
                    let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&i) = missing.get(n) else { return };
                    let f = &files[i];
                    let taken = match loader::fingerprint(&f.path) {
                        Ok((size, mtime)) => loader::record_taken(catalog, &f.path, size, mtime),
                        Err(_) => None,
                    };
                    found.lock().unwrap().push((i, taken));
                });
            }
        });
        for (i, taken) in found.into_inner().unwrap() {
            self.all_files[i].taken = taken;
            self.all_files[i].taken_known = true;
        }
    }

    /// 重新讀目前的資料夾，但保留選取、捲動位置、檢視中的那張與還能用的縮圖（自動更新、檔案操作之後用）。
    fn refresh_dir(&mut self, ctx: &egui::Context) {
        let listing = self.read_listing(&self.dir.clone());
        let Ok(Listing { subdirs, files, other_files, hidden_dirs }) = listing else {
            // 只是暫時讀不到（例如網路磁碟斷線）：留在原地，下次重新整理再試
            if self.dir.exists() {
                if let Err(e) = listing {
                    self.status = format!("無法重新讀取資料夾：{e}");
                }
                return;
            }
            // 資料夾本身不見了：退回上一層還在的資料夾
            if let Some(parent) = self.dir.ancestors().skip(1).find(|p| p.is_dir()).map(Path::to_path_buf) {
                if self.mode == Mode::View {
                    self.leave_view(ctx);
                }
                self.load_dir(&parent);
            }
            return;
        };
        let keep_sel = self.sel.and_then(|i| self.path_at(i));
        let keep_picked: Vec<PathBuf> = self.picked.iter().filter_map(|&i| self.path_at(i)).collect();
        let viewing = (self.mode == Mode::View).then(|| self.files.get(self.view_idx).map(|f| f.path.clone())).flatten();
        let old: HashMap<PathBuf, (u64, i64)> = self.all_files.iter().map(|f| (f.path.clone(), (f.size, f.mtime))).collect();

        self.empty_dirs = subdirs.iter().filter(|d| is_empty_dir(d)).cloned().collect();
        self.subdirs = subdirs;
        self.all_files = files;
        self.other_files = other_files;
        self.hidden_dirs = hidden_dirs;
        self.fill_taken();
        self.files = sort_filter(&self.all_files, self.sort, self.sort_desc, self.min_rating);
        let changed: HashSet<PathBuf> = old
            .iter()
            .filter(|(path, fp)| !self.all_files.iter().any(|f| &f.path == *path && (f.size, f.mtime) == **fp))
            .map(|(p, _)| p.clone())
            .collect();
        // 內容變了或沒了的縮圖丟掉；還在排隊的佔位也丟掉，等一下會重新排入
        self.thumbs.retain(|path, slot| !changed.contains(path) && slot.tex.is_some());
        self.durations.retain(|path, _| !changed.contains(path));
        self.fulls.retain(|path, _| !changed.contains(path));
        self.info_cache = None;
        self.loader.next_generation();
        self.loader.set_background(sort_filter(&self.all_files, self.sort, self.sort_desc, 0).into_iter().map(|f| f.path).collect());

        let index_of = |app: &Self, p: &Path| -> Option<usize> {
            app.subdirs.iter().position(|d| d == p).or_else(|| app.files.iter().position(|f| f.path == p).map(|i| i + app.subdirs.len()))
        };
        self.picked = keep_picked.iter().filter_map(|p| index_of(self, p)).collect();
        self.sel = keep_sel.as_deref().and_then(|p| index_of(self, p)).or_else(|| self.picked.first().copied());

        if self.mode == Mode::View {
            match viewing.and_then(|p| self.files.iter().position(|f| f.path == p)) {
                Some(idx) => {
                    self.view_idx = idx;
                    self.refresh_read_ahead(ctx);
                }
                // 正在看的那張被刪掉或改名了：停在原本的位置
                None if !self.files.is_empty() => self.show_image(ctx, self.view_idx),
                None => self.leave_view(ctx),
            }
        }
    }

    /// 格子索引對應的路徑（子資料夾或檔案）。
    fn path_at(&self, index: usize) -> Option<PathBuf> {
        match self.subdirs.get(index) {
            Some(dir) => Some(dir.clone()),
            None => self.files.get(index - self.subdirs.len()).map(|f| f.path.clone()),
        }
    }

    /// 開始監看目前的資料夾（壓縮檔內不監看）。
    fn watch_current(&mut self) {
        self.watcher = None;
        self.watch_rx = None;
        self.watch_dirty = None;
        if self.in_archive() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            // 只是讀取檔案（例如我們自己在解碼）不算變動
            if event.is_ok_and(|e| !matches!(e.kind, notify::EventKind::Access(_))) {
                let _ = tx.send(());
                ctx.request_repaint();
            }
        });
        if let Ok(mut watcher) = watcher {
            use notify::Watcher;
            if watcher.watch(&self.dir, notify::RecursiveMode::NonRecursive).is_ok() {
                self.watcher = Some(watcher);
                self.watch_rx = Some(rx);
            }
        }
    }

    /// 收監看事件；連續的變動等安靜下來 400ms 才重新整理一次。
    fn poll_watcher(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.watch_rx {
            if rx.try_iter().count() > 0 {
                self.watch_dirty = Some(Instant::now());
            }
        }
        let Some(since) = self.watch_dirty else { return };
        // 對話框開著、正在拖曳時先不動，免得選取的東西換位置
        let busy = self.modal_open() || self.marquee.is_some() || self.drag_files.is_some();
        let quiet = Duration::from_millis(400);
        if since.elapsed() >= quiet && !busy {
            self.watch_dirty = None;
            self.tree_children.clear();
            self.refresh_dir(ctx);
        } else {
            ctx.request_repaint_after(quiet);
        }
    }

    /// 上一頁（back = true）或下一頁。已不存在的資料夾會略過，繼續往更早的紀錄找。
    fn go_history(&mut self, back: bool) {
        loop {
            let target = if back { self.back_stack.pop() } else { self.forward_stack.pop() };
            let Some(target) = target else { return };
            let from = self.dir.clone();
            self.history_nav = true;
            self.load_dir(&target);
            self.history_nav = false;
            if self.dir != target {
                continue;
            }
            if back {
                self.forward_stack.push(from.clone());
            } else {
                self.back_stack.push(from.clone());
            }
            // 回到上一頁時，順手選取剛剛離開的那個子資料夾
            self.select_one(self.subdirs.iter().position(|d| *d == from));
            return;
        }
    }

    fn resort(&mut self) {
        self.fill_taken();
        let base = self.subdirs.len();
        let keep = self.selected_file().map(|f| f.path.clone());
        let keep_picked = self.picked_files();
        self.files = sort_filter(&self.all_files, self.sort, self.sort_desc, self.min_rating);
        let index_of = |files: &[FileEntry], p: &Path| files.iter().position(|f| f.path == p).map(|i| i + base);
        // 子資料夾的位置不受排序影響，檔案則依路徑找回新位置
        self.picked.retain(|&i| i < base);
        self.picked.extend(keep_picked.iter().filter_map(|p| index_of(&self.files, p)));
        self.sel = match keep {
            Some(p) => index_of(&self.files, &p),
            None => self.sel.filter(|&i| i < base),
        };
        // 焦點那張被篩掉了，但還有別張選著：焦點移到剩下的第一張
        if self.sel.is_none() {
            self.sel = self.picked.first().copied();
        }
        self.scroll_to_sel = true;
    }

    fn selected_file(&self) -> Option<&FileEntry> {
        self.files.get(self.sel?.checked_sub(self.subdirs.len())?)
    }

    /// 只選一格（或全部取消）。
    fn select_one(&mut self, index: Option<usize>) {
        self.sel = index;
        self.picked = index.into_iter().collect();
    }

    /// 多選裡的檔案（不含子資料夾），依格子順序。
    fn picked_files(&self) -> Vec<PathBuf> {
        let base = self.subdirs.len();
        self.picked
            .iter()
            .filter_map(|i| self.files.get(i.checked_sub(base)?))
            .map(|f| f.path.clone())
            .collect()
    }

    /// 多選的全部項目（子資料夾與檔案），依格子順序。
    fn picked_paths(&self) -> Vec<PathBuf> {
        let base = self.subdirs.len();
        self.picked
            .iter()
            .filter_map(|&i| match i.checked_sub(base) {
                None => self.subdirs.get(i).cloned(),
                Some(f) => self.files.get(f).map(|f| f.path.clone()),
            })
            .collect()
    }

    /// 目前操作對象：檢視模式是正在看的那張，管理模式是選取的那張。
    fn current_file(&self) -> Option<&FileEntry> {
        match self.mode {
            Mode::View => self.files.get(self.view_idx),
            Mode::Manage => self.selected_file(),
        }
    }

    // ── 檢視 ──

    fn open_file(&mut self, ctx: &egui::Context, path: &Path) {
        // 壓縮檔內的圖：資料夾是壓縮檔本身
        let parent = archive::member(path).map(|(a, _)| a).or_else(|| path.parent().map(Path::to_path_buf));
        if let Some(parent) = parent {
            if parent != self.dir {
                self.load_dir(&parent);
            }
        }
        // 開檔時不受評等篩選影響
        if !self.files.iter().any(|f| f.path == path) && self.min_rating > 0 {
            self.min_rating = 0;
            self.resort();
        }
        match self.files.iter().position(|f| f.path == path) {
            Some(idx) => self.show_image(ctx, idx),
            None => self.status = format!("不支援的檔案：{}", path.display()),
        }
    }

    fn show_image(&mut self, ctx: &egui::Context, idx: usize) {
        if self.files.is_empty() {
            self.mode = Mode::Manage;
            return;
        }
        let idx = idx.min(self.files.len() - 1);
        self.mode = Mode::View;
        self.view_idx = idx;
        self.select_one(Some(self.subdirs.len() + idx));
        self.scroll_to_sel = true;
        self.zoom = Zoom::Fit;
        self.pan = Vec2::ZERO;
        self.rotation = 0;
        self.crop = CropState::default();
        self.refresh_read_ahead(ctx);
    }

    /// 更新預讀清單：留下還要的全圖，其餘釋放，缺的丟給背景解碼。
    fn refresh_read_ahead(&mut self, ctx: &egui::Context) {
        let len = self.files.len() as isize;
        self.wanted = READ_AHEAD
            .iter()
            .map(|d| self.view_idx as isize + d)
            .filter(|i| (0..len).contains(i))
            .map(|i| self.files[i as usize].path.clone())
            .collect();
        let wanted = &self.wanted;
        self.fulls.retain(|path, _| wanted.contains(path));
        let missing: Vec<PathBuf> = wanted.iter().filter(|p| !self.fulls.contains_key(*p)).cloned().collect();
        let max_side = ctx.input(|i| i.max_texture_side) as u32;
        self.loader.set_full_wanted(missing, max_side);
    }

    fn step(&mut self, ctx: &egui::Context, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        let target = (self.view_idx as isize + delta).clamp(0, self.files.len() as isize - 1) as usize;
        if target != self.view_idx {
            self.status.clear();
            self.show_image(ctx, target);
        }
    }

    // ── 影片 ──

    /// 檢視中的是不是影片。
    fn viewing_video(&self) -> bool {
        self.mode == Mode::View && self.files.get(self.view_idx).is_some_and(|f| decode::is_video(&f.path))
    }

    /// 檢視中的檔案是影片就確保有播放器在播它（換到別支影片就換掉），不是影片就停掉。
    fn sync_player(&mut self, ctx: &egui::Context, path: &Path) {
        if !decode::is_video(path) {
            self.stop_video();
            return;
        }
        if self.player.as_ref().is_some_and(|(p, _)| p == path) {
            return;
        }
        self.stop_video();
        // 4K 影片每格都整張複製太吃 CPU，在解碼端縮到 2560 以內
        let max_side = (ctx.input(|i| i.max_texture_side) as u32).min(2560);
        let player = crate::video::Player::open(path, ctx.clone(), max_side, self.video_volume as f64, self.video_muted);
        self.player = Some((path.to_path_buf(), player));
    }

    fn stop_video(&mut self) {
        self.player = None;
        self.video_tex = None;
    }

    /// 要刪除、改名、搬移的檔案正在播放的話先停掉，播放器開著檔案時這些操作會因為共用違規失敗。
    fn release_video<'a>(&mut self, paths: impl IntoIterator<Item = &'a Path>) {
        if let Some((playing, _)) = &self.player {
            if paths.into_iter().any(|p| p == playing.as_path()) {
                self.stop_video();
            }
        }
    }

    fn video_player(&self) -> Option<&crate::video::Player> {
        self.player.as_ref().map(|(_, p)| p)
    }

    /// 播放器解出新的一格就換掉貼圖內容。
    fn upload_video_frame(&mut self, ctx: &egui::Context) {
        let Some(frame) = self.video_player().and_then(|p| p.take_frame()) else { return };
        let image = egui::ColorImage::from_rgba_unmultiplied([frame.width() as usize, frame.height() as usize], frame.as_raw());
        match &mut self.video_tex {
            Some(tex) => tex.set(image, TextureOptions::LINEAR),
            None => self.video_tex = Some(ctx.load_texture("video", image, TextureOptions::LINEAR)),
        }
    }

    fn toggle_video(&self) {
        if let Some(player) = self.video_player() {
            player.toggle();
        }
    }

    fn seek_video_by(&self, seconds: f64) {
        if let Some(player) = self.video_player() {
            player.seek(player.status().position + seconds);
        }
    }

    fn set_video_volume(&mut self, volume: f32) {
        self.apply_video_volume(volume, true);
    }

    /// `persist` 為 false 時只調播放器不存設定（拖音量滑桿途中，放開才存）。
    fn apply_video_volume(&mut self, volume: f32, persist: bool) {
        self.video_volume = volume.clamp(0.0, 1.0);
        if persist {
            self.catalog.set_config("video_volume", &format!("{:.2}", self.video_volume));
        }
        // 調音量就是想聽到聲音，順便取消靜音
        if self.video_muted && self.video_volume > 0.0 {
            self.set_video_muted(false);
        }
        if let Some(player) = self.video_player() {
            player.set_volume(self.video_volume as f64);
        }
    }

    fn set_video_muted(&mut self, muted: bool) {
        self.video_muted = muted;
        self.catalog.set_config("video_muted", if muted { "1" } else { "0" });
        if let Some(player) = self.video_player() {
            player.set_muted(muted);
        }
    }

    /// 影片的控制列：播放／暫停、時間、進度條、音量。全螢幕時滑鼠移到下緣（或暫停中）才顯示。
    fn ui_video_controls(&mut self, ctx: &egui::Context) {
        let Some(status) = self.video_player().map(|p| p.status()) else { return };
        let playing = !status.paused && !status.ended;
        if self.fullscreen {
            let near_bottom = ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| p.y > i.screen_rect().bottom() - 90.0));
            if playing && !near_bottom {
                return;
            }
        }
        let (mut toggle, mut seek, mut volume, mut mute) = (false, None, None, None);
        let (current_volume, muted) = (self.video_volume, self.video_muted);
        let duration = if status.duration.is_finite() { status.duration.max(0.0) } else { 0.0 };
        egui::TopBottomPanel::bottom("video_controls").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let (icon, tip) = if playing { ("⏸", "暫停（空白鍵）") } else { ("▶", "播放（空白鍵）") };
                toggle = ui
                    .add_enabled(status.ready && status.error.is_none(), egui::Button::new(RichText::new(icon).size(18.0)))
                    .on_hover_text(tip)
                    .clicked();
                ui.monospace(format!("{} / {}", format_duration(status.position.min(duration.max(status.position))), format_duration(duration)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (icon, tip) = if muted { ("🔇", "取消靜音（M）") } else { ("🔊", "靜音（M）") };
                    if ui.button(RichText::new(icon).size(16.0)).on_hover_text(tip).clicked() {
                        mute = Some(!muted);
                    }
                    let mut v = current_volume;
                    ui.spacing_mut().slider_width = 90.0;
                    let r = ui.add(egui::Slider::new(&mut v, 0.0..=1.0).show_value(false)).on_hover_text("音量（↑／↓）");
                    if r.changed() || r.drag_stopped() {
                        volume = Some((v, !r.dragged()));
                    }
                    ui.separator();
                    let mut pos = status.position.min(duration);
                    ui.spacing_mut().slider_width = (ui.available_width() - 12.0).max(60.0);
                    let response = ui
                        .add_enabled(duration > 0.0, egui::Slider::new(&mut pos, 0.0..=duration.max(0.001)).show_value(false))
                        .on_hover_text("拖曳跳到指定位置（Shift+←／→ 倒退／快轉 5 秒）");
                    if response.changed() {
                        seek = Some(pos);
                    }
                });
            });
            ui.add_space(2.0);
        });
        if toggle {
            self.toggle_video();
        }
        if let (Some(pos), Some(player)) = (seek, self.video_player()) {
            player.seek(pos);
        }
        if let Some((v, persist)) = volume {
            self.apply_video_volume(v, persist);
        }
        if let Some(m) = mute {
            self.set_video_muted(m);
        }
    }

    fn leave_view(&mut self, ctx: &egui::Context) {
        self.stop_video();
        self.mode = Mode::Manage;
        self.scroll_to_sel = true;
        self.wanted.clear();
        self.fulls.clear();
        self.loader.set_full_wanted(Vec::new(), 0);
        self.set_fullscreen(ctx, false);
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.fullscreen != on {
            self.fullscreen = on;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        }
    }

    /// 順時針轉 `turns` 個 90 度。方向變了，選取框的座標就不對了，所以一併清掉。
    fn rotate(&mut self, turns: u8) {
        self.rotation = (self.rotation + turns) % 4;
        self.crop = CropState::default();
    }

    /// 目前這張在畫面方向下的像素尺寸（全圖解完才有）。
    /// 把畫面上的旋轉存回檔案（JPEG 只改 EXIF 方向，無失真）。
    fn save_rotation(&mut self, ctx: &egui::Context) {
        if self.refuse_in_archive() {
            return;
        }
        let Some(file) = self.files.get(self.view_idx).cloned() else { return };
        if decode::is_video(&file.path) {
            self.status = "影片的旋轉只套用在畫面上，不能存回檔案".to_owned();
            return;
        }
        if self.rotation == 0 {
            self.status = "還沒有旋轉，先按 R 或 L 轉到想要的方向".to_owned();
            return;
        }
        let backup = match fileops::make_backup(&file.path) {
            Ok(b) => b,
            Err(e) => {
                self.status = format!("{e:#}");
                return;
            }
        };
        let before = loader::fingerprint(&file.path).ok();
        match decode::rotate_file(&file.path, self.rotation) {
            Ok(()) => {
                if let Some(before) = before {
                    fileops::bump_stamp_if_same(&file.path, before);
                }
                self.push_undo(Undo::Replaced { path: file.path.clone(), backup });
                self.rotation = 0;
                self.crop = CropState::default();
                self.thumbs.remove(&file.path);
                self.refresh_dir(ctx);
                self.fulls.remove(&file.path);
                self.refresh_read_ahead(ctx);
                let how = if !decode::can_reencode(&file.path) || matches!(extension_lower(&file.path).as_str(), "jpg" | "jpeg" | "jpe" | "jfif") {
                    "（只改方向欄位，畫質不變）"
                } else {
                    ""
                };
                self.status = format!("已把旋轉存回 {}{how}，Ctrl+Z 可以復原", file.name);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&backup);
                self.status = format!("存回失敗：{e:#}");
            }
        }
    }

    fn view_size(&self) -> Option<(u32, u32)> {
        let file = self.files.get(self.view_idx)?;
        let Some(FullSlot::Ready { orig, .. }) = self.fulls.get(&file.path) else {
            return None;
        };
        Some(if self.rotation % 2 == 1 { (orig.1, orig.0) } else { *orig })
    }

    fn apply_crop(&mut self, ctx: &egui::Context) {
        if self.refuse_in_archive() {
            return;
        }
        let (Some(file), Some(size)) = (self.files.get(self.view_idx).cloned(), self.view_size()) else {
            return;
        };
        let pixels = self.crop.sel.map(|sel| crop_pixels(sel, size));
        let Some((x, y, w, h)) = pixels.filter(|p| p.2 >= 2 && p.3 >= 2) else {
            self.status = "請先在圖上拖曳框選要保留的範圍，再按 Ctrl+R".to_owned();
            return;
        };
        match decode::crop_to_file(&file.path, self.rotation, x, y, w, h) {
            Ok(new_path) => {
                self.crop = CropState::default();
                self.push_undo(Undo::Created(vec![new_path.clone()]));
                self.refresh_dir(ctx);
                self.open_file(ctx, &new_path);
                let name = new_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.status = format!("已另存為 {name}（{w} × {h}），原檔未更動");
            }
            Err(e) => self.status = format!("裁切失敗：{e:#}"),
        }
    }

    fn set_zoom(&mut self, scale: f32) {
        let scale = scale.clamp(0.02, 32.0);
        if self.last_scale > 0.0 {
            // 以畫面中心為基準縮放
            self.pan *= scale / self.last_scale;
        }
        self.zoom = Zoom::Scale(scale);
    }

    // ── 操作 ──

    fn set_rating(&mut self, rating: u8) {
        if self.refuse_in_archive() {
            return;
        }
        // 管理模式下多選的檔案一起改
        let paths = match self.mode {
            Mode::View => self.current_file().map(|f| f.path.clone()).into_iter().collect(),
            Mode::Manage => self.picked_files(),
        };
        for path in paths {
            if let Err(e) = self.catalog.set_rating(&path, rating) {
                self.status = format!("評等儲存失敗：{e:#}");
                return;
            }
            for list in [&mut self.files, &mut self.all_files] {
                if let Some(entry) = list.iter_mut().find(|f| f.path == path) {
                    entry.rating = rating;
                }
            }
        }
    }

    /// 管理模式的刪除（檔案與子資料夾都可以）：一次刪完，清單也只整理一次。
    /// 進資源回收筒的可以 Ctrl+Z 復原。
    fn delete_many(&mut self, paths: Vec<PathBuf>, how: Removal) {
        if self.refuse_in_archive() {
            return;
        }
        let ratings = self.ratings_of(&paths);
        if let Err(e) = remove_paths(&paths, how) {
            // 可能只刪了一部分：已經進回收筒的那些照樣能復原，重讀資料夾才知道還剩哪些
            let gone: Vec<PathBuf> = paths.iter().filter(|p| !p.exists()).cloned().collect();
            let dir = self.dir.clone();
            self.tree_children.remove(&dir);
            self.load_dir(&dir);
            self.status = format!("刪除失敗：{e}");
            if !gone.is_empty() {
                self.status += &format!("；其中 {} 個已經{}{}", gone.len(), removed_word(how), undo_hint(how));
                self.after_removed(&gone, how, ratings);
            }
            return;
        }
        self.status = format!("已將 {} 個項目{}{}", paths.len(), removed_word(how), undo_hint(how));
        self.after_removed(&paths, how, ratings);
        self.forget_deleted(&paths);
    }

    /// 刪除之後的復原紀錄：進回收筒的記下來可以還原；永久刪除的把會寫回這些路徑的舊紀錄丟掉，
    /// 免得 Ctrl+Z 把永久刪除的檔案又變回來。
    fn after_removed(&mut self, paths: &[PathBuf], how: Removal, ratings: Vec<(PathBuf, u8)>) {
        match how {
            Removal::Trash => self.undo_push_with(Undo::Trashed(paths.to_vec()), ratings),
            Removal::Permanent => {
                let (stale, keep): (Vec<_>, Vec<_>) =
                    std::mem::take(&mut self.undo).into_iter().partition(|(op, _)| paths.iter().any(|p| op.touches(p)));
                self.undo = keep;
                for (op, _) in stale {
                    op.discard();
                }
            }
        }
    }

    /// 免確認刪空資料夾：用 `remove_dir`，資料夾在這之間被放進東西就會失敗，不會連內容一起刪。
    /// 刪不掉的（已不是空的、讀不到）改走確認框。
    fn delete_empty_dirs(&mut self, paths: Vec<PathBuf>) {
        let (done, failed): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| std::fs::remove_dir(p).is_ok());
        if !done.is_empty() {
            self.status = format!("已刪除 {} 個空資料夾", done.len());
            self.after_removed(&done, Removal::Permanent, Vec::new());
            self.forget_deleted(&done);
        }
        if !failed.is_empty() {
            self.empty_dirs.retain(|d| !failed.contains(d));
            self.confirm_delete = Some(failed.into_iter().map(|p| (p, true)).collect());
        }
    }

    /// 已刪掉的項目從清單、快取移除，並選取補上來的那格。
    fn forget_deleted(&mut self, paths: &[PathBuf]) {
        // 左側樹狀列下次展開時重讀：被刪項目的上層，以及被刪資料夾（含底下各層）的快取
        for path in paths {
            if let Some(parent) = path.parent() {
                self.tree_children.remove(parent);
            }
        }
        self.tree_children.retain(|k, _| !paths.iter().any(|g| k.starts_with(g)));
        // 確認框開著時切進了要刪的資料夾：退到還在的上層
        if let Some(deleted) = paths.iter().find(|g| self.dir.starts_with(g)) {
            if let Some(parent) = deleted.parent().map(Path::to_path_buf) {
                // load_dir 會清掉狀態列，保留剛寫好的刪除結果
                let status = std::mem::take(&mut self.status);
                self.load_dir(&parent);
                self.status = status;
                return;
            }
        }
        let gone: HashSet<&PathBuf> = paths.iter().collect();
        // 刪掉的第一格位置，刪完後選它後面補上來的那格
        let first = self
            .subdirs
            .iter()
            .chain(self.files.iter().map(|f| &f.path))
            .position(|p| gone.contains(p))
            .unwrap_or(0);
        self.subdirs.retain(|d| !gone.contains(d));
        self.empty_dirs.retain(|d| !gone.contains(d));
        self.all_files.retain(|f| !gone.contains(&f.path));
        self.files.retain(|f| !gone.contains(&f.path));
        for path in paths {
            let _ = self.catalog.remove(path);
            self.thumbs.remove(path);
            self.fulls.remove(path);
        }
        let total = self.subdirs.len() + self.files.len();
        self.select_one(total.checked_sub(1).map(|last| first.min(last)));
        self.scroll_to_sel = true;
    }

    fn delete_file(&mut self, ctx: &egui::Context, path: PathBuf, how: Removal) {
        if self.refuse_in_archive() {
            return;
        }
        let ratings = self.ratings_of(std::slice::from_ref(&path));
        self.release_video([path.as_path()]);
        if let Err(e) = remove_paths(std::slice::from_ref(&path), how) {
            self.status = format!("刪除失敗：{e}");
            return;
        }
        self.after_removed(std::slice::from_ref(&path), how, ratings);
        let _ = self.catalog.remove(&path);
        let was_view = self.mode == Mode::View;
        let index = self.files.iter().position(|f| f.path == path).unwrap_or(0);
        self.all_files.retain(|f| f.path != path);
        self.files.retain(|f| f.path != path);
        self.thumbs.remove(&path);
        self.fulls.remove(&path);
        self.status = format!("已{}：{}{}", removed_word(how), path.display(), undo_hint(how));

        if self.files.is_empty() {
            self.select_one(None);
            if was_view {
                self.leave_view(ctx);
            }
        } else if was_view {
            self.show_image(ctx, index);
        } else {
            self.select_one(Some(self.subdirs.len() + index.min(self.files.len() - 1)));
        }
    }

    // ── 檔案操作與復原 ──

    fn ratings_of(&self, paths: &[PathBuf]) -> Vec<(PathBuf, u8)> {
        self.all_files.iter().filter(|f| f.rating > 0 && paths.contains(&f.path)).map(|f| (f.path.clone(), f.rating)).collect()
    }

    fn push_undo(&mut self, op: Undo) {
        self.undo_push_with(op, Vec::new());
    }

    fn undo_push_with(&mut self, op: Undo, ratings: Vec<(PathBuf, u8)>) {
        self.undo_failed_at = None;
        self.undo.push((op, ratings));
        if self.undo.len() > MAX_UNDO {
            let (old, _) = self.undo.remove(0);
            old.discard();
        }
    }

    /// Ctrl+Z：復原上一個檔案操作。
    fn undo_last(&mut self, ctx: &egui::Context) {
        let Some((op, ratings)) = self.undo.pop() else {
            self.status = "沒有可以復原的操作".to_owned();
            return;
        };
        let what = op.describe();
        let moved = if let Undo::Moved(list) = &op { list.clone() } else { Vec::new() };
        // 失敗時照順序處理：第一次失敗留在最上面，再按一次就重試；同一筆連續第二次失敗才略過，
        // 不會先復原更早的操作再回頭寫這一筆（會亂序）。略過時不刪備份（可能是原檔唯一的一份），
        // 備份留到視窗關閉才清
        let depth = self.undo.len();
        let failed_before = self.undo_failed_at == Some(depth);
        self.undo_failed_at = None;
        let retry = (op.clone(), ratings.clone());
        match op.revert() {
            Ok(_) => {
                // 評等與縮圖跟著搬回去；刪除前的評等補回來
                for (from, to) in &moved {
                    let _ = self.catalog.rename(to, from);
                }
                for (path, rating) in &ratings {
                    let _ = self.catalog.set_rating(path, *rating);
                }
                self.status = format!("已復原：{what}");
            }
            Err(e) => {
                if failed_before {
                    self.status = format!("還是無法復原「{what}」，已略過這一筆，再按 Ctrl+Z 會復原更早的操作：{e:#}");
                } else {
                    self.status = format!("無法復原「{what}」：{e:#}（排除原因後再按一次 Ctrl+Z 重試；再失敗就略過這一筆）");
                    self.undo.push(retry);
                    self.undo_failed_at = Some(depth);
                }
            }
        }
        self.tree_children.clear();
        self.refresh_dir(ctx);
    }

    /// 管理模式是選取的檔案，檢視模式是正在看的那張。
    fn target_files(&self) -> Vec<PathBuf> {
        match self.mode {
            Mode::View => self.files.get(self.view_idx).map(|f| f.path.clone()).into_iter().collect(),
            Mode::Manage => self.picked_files(),
        }
    }

    fn open_transfer(&mut self, mode: Transfer) {
        let paths = self.target_files();
        if paths.is_empty() {
            self.status = "請先選取檔案".to_owned();
            return;
        }
        if mode == Transfer::Move && self.refuse_in_archive() {
            return;
        }
        self.transfer = Some((mode, paths, String::new()));
    }

    /// 把檔案複製或移動到 `dest`。
    fn run_transfer(&mut self, ctx: &egui::Context, mode: Transfer, paths: Vec<PathBuf>, dest: PathBuf) {
        if !dest.is_dir() {
            self.status = format!("找不到資料夾 {}", dest.display());
            return;
        }
        if mode == Transfer::Move && self.refuse_in_archive() {
            return;
        }
        if mode == Transfer::Move {
            self.release_video(paths.iter().map(PathBuf::as_path));
        }
        let (done, errors) = fileops::transfer(&paths, &dest, mode, &archive::read);
        for (from, to) in &done {
            match mode {
                Transfer::Move => {
                    let _ = self.catalog.rename(from, to);
                }
                Transfer::Copy => {
                    if let Some(f) = self.all_files.iter().find(|f| &f.path == from && f.rating > 0) {
                        let _ = self.catalog.set_rating(to, f.rating);
                    }
                }
            }
        }
        // 最近用過的目的地排到最前面
        self.recent_dests.retain(|d| !fileops::same_path(d, &dest));
        self.recent_dests.insert(0, dest.clone());
        self.recent_dests.truncate(MAX_RECENT);
        let joined: Vec<String> = self.recent_dests.iter().map(|d| d.to_string_lossy().into_owned()).collect();
        self.catalog.set_config("recent_dests", &joined.join("\n"));

        let count = done.len();
        if !done.is_empty() {
            self.push_undo(match mode {
                Transfer::Move => Undo::Moved(done),
                Transfer::Copy => Undo::Created(done.into_iter().map(|(_, to)| to).collect()),
            });
        }
        self.status = if errors.is_empty() {
            format!("已{} {count} 個檔案到 {}", mode.verb(), dest.display())
        } else {
            format!("{}了 {count} 個，{} 個沒有{}：{}", mode.verb(), errors.len(), mode.verb(), errors.join("；"))
        };
        if mode == Transfer::Move && self.mode == Mode::View && count > 0 {
            // 正在看的那張搬走了，留在檢視模式看下一張
            self.refresh_dir(ctx);
        } else {
            self.tree_children.clear();
            self.refresh_dir(ctx);
        }
    }

    fn open_rename(&mut self) {
        if self.refuse_in_archive() {
            return;
        }
        let paths = self.target_files();
        let text = match paths.as_slice() {
            [] => {
                self.status = "請先選取檔案".to_owned();
                return;
            }
            [one] => fileops::file_name(one),
            _ => self.catalog.get_config("rename_template").unwrap_or_else(|| "{name}_{n}".to_owned()),
        };
        let times = if paths.len() > 1 {
            paths
                .iter()
                .map(|path| {
                    let entry = self.all_files.iter().find(|f| &f.path == path);
                    let secs = entry
                        .and_then(|f| f.taken)
                        .or_else(|| meta::taken_time(path).map(loader::naive_secs))
                        .unwrap_or_else(|| entry.map_or(0, |f| loader::local_secs(f.mtime)));
                    chrono::DateTime::from_timestamp(secs, 0).map(|t| t.naive_utc()).unwrap_or_default()
                })
                .collect()
        } else {
            Vec::new()
        };
        self.rename = Some(RenameDialog { paths, text, start: 1, digits: 3, focus: true, times });
    }

    /// 依改名對話框的內容算出計畫（單一檔案就是直接改成輸入的檔名）。
    fn rename_plan(&self, dialog: &RenameDialog) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
        if let [one] = dialog.paths.as_slice() {
            let name = dialog.text.trim();
            fileops::check_name(name)?;
            let dest = one.with_file_name(name);
            if dest == *one {
                return Ok(Vec::new());
            }
            anyhow::ensure!(!dest.exists() || fileops::same_path(&dest, one), "「{name}」已經存在");
            return Ok(vec![(one.clone(), dest)]);
        }
        let inputs: Vec<fileops::RenameInput> =
            dialog.paths.iter().zip(&dialog.times).map(|(path, time)| fileops::RenameInput { path: path.clone(), time: *time }).collect();
        fileops::plan_rename(&inputs, &dialog.text, dialog.start, dialog.digits)
    }

    fn run_rename(&mut self, ctx: &egui::Context, plan: Vec<(PathBuf, PathBuf)>) {
        if plan.is_empty() {
            return;
        }
        self.release_video(plan.iter().map(|(from, _)| from.as_path()));
        match fileops::apply_moves(&plan) {
            Ok(()) => {
                for (from, to) in &plan {
                    let _ = self.catalog.rename(from, to);
                }
                self.status = format!("已改名 {} 個檔案，Ctrl+Z 可以復原", plan.len());
                let renamed: HashMap<PathBuf, PathBuf> = plan.iter().cloned().collect();
                // 選取跟著新檔名走
                let picked: Vec<PathBuf> = self.picked.iter().filter_map(|&i| self.path_at(i)).map(|p| renamed.get(&p).cloned().unwrap_or(p)).collect();
                let viewing = self.files.get(self.view_idx).map(|f| renamed.get(&f.path).cloned().unwrap_or_else(|| f.path.clone()));
                self.push_undo(Undo::Moved(plan));
                self.refresh_dir(ctx);
                let index_of = |app: &Self, p: &PathBuf| app.files.iter().position(|f| &f.path == p);
                self.picked = picked.iter().filter_map(|p| index_of(self, p)).map(|i| i + self.subdirs.len()).collect();
                self.sel = self.picked.first().copied();
                if self.mode == Mode::View {
                    if let Some(idx) = viewing.and_then(|p| index_of(self, &p)) {
                        self.show_image(ctx, idx);
                    }
                }
                self.scroll_to_sel = true;
            }
            Err(e) => {
                self.status = format!("改名失敗：{e:#}");
                self.refresh_dir(ctx);
            }
        }
    }

    // ── 剪貼簿 ──

    /// Ctrl+C：管理模式複製選取的檔案（可以貼到檔案總管）；檢視模式複製影像本身（照畫面上的方向）。
    /// Ctrl+X（`cut`）：只在管理模式，貼上時會搬走檔案。
    fn copy_to_clipboard(&mut self, cut: bool) {
        if cut && self.mode != Mode::Manage {
            return;
        }
        let result = match self.mode {
            Mode::Manage => {
                let paths = self.picked_files();
                if paths.is_empty() {
                    return;
                }
                if self.in_archive() {
                    self.status = "壓縮檔內的檔案請用「複製到…」解出來".to_owned();
                    return;
                }
                let verb = if cut { "剪下" } else { "複製" };
                crate::clipboard::set_files(&paths, cut).map(|_| format!("已{verb} {} 個檔案，可以到檔案總管或其他資料夾貼上", paths.len()))
            }
            Mode::View => {
                let Some(file) = self.files.get(self.view_idx).cloned() else { return };
                if decode::is_video(&file.path) {
                    // 影片複製檔案本身，貼到檔案總管或聊天軟體才有用
                    crate::clipboard::set_files(std::slice::from_ref(&file.path), false).map(|_| "已複製影片檔".to_owned())
                } else { decode::decode(&file.path).and_then(|img| {
                    let img = match self.rotation % 4 {
                        1 => img.rotate90(),
                        2 => img.rotate180(),
                        3 => img.rotate270(),
                        _ => img,
                    };
                    crate::clipboard::set_image(&img).map(|_| format!("已複製影像（{} × {}）", img.width(), img.height()))
                }) }
            }
        };
        self.status = match result {
            Ok(msg) => msg,
            Err(e) => format!("{}失敗：{e:#}", if cut { "剪下" } else { "複製" }),
        };
    }

    /// Ctrl+V：剪貼簿裡是檔案就複製進目前的資料夾；是影像（例如截圖）就存成 PNG。
    fn paste_from_clipboard(&mut self, ctx: &egui::Context) {
        if self.refuse_in_archive() {
            return;
        }
        match crate::clipboard::get() {
            Ok(crate::clipboard::Content::Files { paths, cut }) => {
                // 檔案總管「剪下」的要搬過來，不是多複製一份
                let mode = if cut { Transfer::Move } else { Transfer::Copy };
                let dir = self.dir.clone();
                let (done, errors) = fileops::transfer(&paths, &dir, mode, &|_| None);
                let created: Vec<PathBuf> = done.iter().map(|(_, to)| to.clone()).collect();
                self.status = if errors.is_empty() {
                    format!("已貼上 {} 個檔案", created.len())
                } else {
                    format!("貼上 {} 個，{} 個沒有貼上：{}", created.len(), errors.len(), errors.join("；"))
                };
                if !done.is_empty() {
                    if cut {
                        for (from, to) in &done {
                            let _ = self.catalog.rename(from, to);
                        }
                        // 跟檔案總管一樣，剪下的貼過一次就清掉
                        let _ = crate::clipboard::clear_all();
                        self.push_undo(Undo::Moved(done));
                    } else {
                        self.push_undo(Undo::Created(created.clone()));
                    }
                }
                self.refresh_dir(ctx);
                self.select_paths(&created);
            }
            Ok(crate::clipboard::Content::Image(img)) => {
                let name = format!("貼上_{}.png", chrono::Local::now().format("%Y%m%d_%H%M%S"));
                let dest = fileops::unique_dest(&self.dir, &name, &HashSet::new());
                match img.save(&dest) {
                    Ok(()) => {
                        self.push_undo(Undo::Created(vec![dest.clone()]));
                        self.status = format!("已把剪貼簿的影像存成 {}", fileops::file_name(&dest));
                        self.refresh_dir(ctx);
                        self.select_paths(std::slice::from_ref(&dest));
                    }
                    Err(e) => self.status = format!("無法存檔：{e}"),
                }
            }
            Ok(crate::clipboard::Content::Empty) => self.status = "剪貼簿裡沒有檔案或影像".to_owned(),
            Err(e) => self.status = format!("讀不到剪貼簿：{e:#}"),
        }
    }

    /// 選取這些檔案（例如剛貼上的），焦點放在第一個。
    fn select_paths(&mut self, paths: &[PathBuf]) {
        let base = self.subdirs.len();
        self.picked = paths.iter().filter_map(|p| self.files.iter().position(|f| &f.path == p)).map(|i| i + base).collect();
        self.sel = self.picked.first().copied();
        self.scroll_to_sel = true;
    }

    fn open_dupes(&mut self) {
        // 影片不比對：縮圖只是其中一格，比出來沒有意義
        let paths: Vec<PathBuf> = self.all_files.iter().filter(|f| !decode::is_video(&f.path)).map(|f| f.path.clone()).collect();
        if paths.len() < 2 {
            self.status = "這個資料夾的影像不到兩張".to_owned();
            return;
        }
        let scan = dupes::Scan::start(self.catalog.clone(), self.dir.clone(), paths, self.ctx.clone());
        self.dupes = Some(DupesWindow {
            scan: Some(scan),
            hashes: Vec::new(),
            max_distance: 4,
            groups: Vec::new(),
            marked: HashSet::new(),
            textures: HashMap::new(),
        });
    }

    /// 有對話框開著：鍵盤與縮圖格的操作要讓給它。
    fn modal_open(&self) -> bool {
        self.confirm_delete.is_some() || self.transfer.is_some() || self.rename.is_some() || self.dupes.is_some() || self.settings.is_some()
    }

    // ── 背景結果 ──

    fn drain_loader(&mut self, ctx: &egui::Context) {
        let gen = self.loader.generation();
        for msg in self.loader.poll() {
            match msg {
                Loaded::Thumb { path, gen: job_gen, tier, image, orig } => {
                    if job_gen != gen {
                        continue;
                    }
                    let previous = self.thumbs.get(&path);
                    // 已經有更大的縮圖就不要被晚到的小縮圖蓋掉
                    if previous.is_some_and(|slot| slot.tex.is_some() && slot.tier > tier) {
                        continue;
                    }
                    let requested = previous.map_or(tier, |slot| slot.requested.max(tier));
                    let tex = image.map(|img| ctx.load_texture("thumb", img, TextureOptions::LINEAR));
                    let failed = tex.is_none();
                    self.thumbs.insert(path, ThumbSlot { tex, tier, requested, failed, orig, last_used: self.frame_no });
                }
                Loaded::Full { path, image, orig } => {
                    if !self.wanted.contains(&path) {
                        continue;
                    }
                    let slot = match image {
                        Ok(frames) => FullSlot::Ready {
                            frames: frames.into_iter().map(|(img, delay)| (ctx.load_texture("full", img, TextureOptions::LINEAR), delay)).collect(),
                            orig,
                            started: Instant::now(),
                        },
                        Err(e) => FullSlot::Failed(e),
                    };
                    self.fulls.insert(path, slot);
                }
            }
        }

        let bytes = |slot: &ThumbSlot| slot.tex.as_ref().map_or(0, |t| t.size()[0] * t.size()[1] * 4);
        let total: usize = self.thumbs.values().map(bytes).sum();
        if total > MAX_THUMB_BYTES {
            // 從最近用過的開始留，留到預算的三分之二為止
            let mut slots: Vec<(u64, usize)> = self.thumbs.values().map(|s| (s.last_used, bytes(s))).collect();
            slots.sort_unstable_by_key(|slot| std::cmp::Reverse(slot.0));
            let (mut kept, mut cutoff) = (0usize, u64::MAX);
            for (used, size) in slots {
                kept += size;
                if kept > MAX_THUMB_BYTES * 2 / 3 {
                    break;
                }
                cutoff = used;
            }
            // 畫面上正在顯示的一定留著，不然會丟了又馬上重載
            let visible_since = self.frame_no.saturating_sub(2);
            self.thumbs.retain(|_, slot| slot.last_used >= cutoff || slot.last_used >= visible_since);
        }
    }

    fn dims_of(&self, path: &Path) -> Option<(u32, u32)> {
        if let Some(FullSlot::Ready { orig, .. }) = self.fulls.get(path) {
            return Some(*orig);
        }
        self.thumbs.get(path).map(|s| s.orig).filter(|o| o.0 > 0)
    }

    // ── 鍵盤 ──

    fn rating_key(ctx: &egui::Context) -> Option<u8> {
        const KEYS: [Key; 6] = [Key::Num0, Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5];
        ctx.input(|i| {
            if !i.modifiers.ctrl {
                return None;
            }
            KEYS.iter().position(|k| i.key_pressed(*k)).map(|n| n as u8)
        })
    }

    /// 兩種模式共用的快速鍵。回傳 true 表示這一格已經處理掉了。
    fn keys_common(&mut self, ctx: &egui::Context) -> bool {
        let pressed = |key: Key| ctx.input(|i| i.key_pressed(key));
        let (ctrl, alt) = ctx.input(|i| (i.modifiers.ctrl, i.modifiers.alt));
        // Ctrl+V：剪貼簿不是文字時 egui 不會送任何事件，Windows 上改用訊息攔截（main.rs）立的旗標
        let paste = if cfg!(windows) {
            self.paste_key
        } else {
            ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))))
        };

        if ctrl && pressed(Key::Z) {
            self.undo_last(ctx);
        } else if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy))) {
            self.copy_to_clipboard(false);
        } else if ctx.input(|i| i.modifiers.command && !i.modifiers.shift && i.events.iter().any(|e| matches!(e, egui::Event::Cut))) {
            // Ctrl+X（Shift+Delete、Ctrl+Shift+Delete 也會送 Event::Cut，有 Shift 的不當剪下）
            self.copy_to_clipboard(true);
        } else if paste {
            self.paste_from_clipboard(ctx);
        } else if ctrl && pressed(Key::Comma) {
            self.open_settings(SettingsTab::General);
        } else if pressed(Key::F2) {
            self.open_rename();
        } else if alt && pressed(Key::C) {
            self.open_transfer(Transfer::Copy);
        } else if alt && pressed(Key::M) {
            self.open_transfer(Transfer::Move);
        } else {
            return false;
        }
        true

    }

    /// 這一格按的刪除鍵：`Some(false)` 是 Delete（進資源回收筒），`Some(true)` 是 Shift+Delete（永久刪除）。
    /// 按住不放的連發只算第一下，放開才能再刪（放開在 `update` 每一格檢查）。
    fn delete_key(&mut self, ctx: &egui::Context) -> Option<bool> {
        let request = ctx.input(|i| {
            // Windows 上 egui-winit 把 Shift+Delete 當成「剪下」，只送出 Event::Cut、不送 Delete 按下（放開仍會送）；
            // Ctrl+X 也是 Event::Cut，靠「有 Shift、沒有 Ctrl」分辨
            let shift_delete_as_cut =
                i.modifiers.shift && !i.modifiers.command && i.events.iter().any(|e| matches!(e, egui::Event::Cut));
            if shift_delete_as_cut || (i.modifiers.shift && i.key_pressed(Key::Delete)) {
                Some(true)
            } else if i.key_pressed(Key::Delete) {
                Some(false)
            } else {
                None
            }
        });
        let request = request.filter(|_| !self.delete_held);
        if request.is_some() {
            self.delete_held = true;
        }
        request
    }

    fn keys_view(&mut self, ctx: &egui::Context) {
        if self.keys_common(ctx) {
            return;
        }
        let pressed = |key: Key| ctx.input(|i| i.key_pressed(key));
        let ctrl = ctx.input(|i| i.modifiers.ctrl);

        if ctrl && pressed(Key::S) {
            self.save_rotation(ctx);
            return;
        }
        if ctrl && pressed(Key::R) {
            self.apply_crop(ctx);
            return;
        }
        // 有框選時 Esc 先取消框選，再按一次才離開檢視
        if self.crop.sel.is_some() && pressed(Key::Escape) {
            self.crop = CropState::default();
            return;
        }

        if let Some(rating) = Self::rating_key(ctx) {
            self.set_rating(rating);
        } else if !ctrl {
            if pressed(Key::Num0) {
                self.zoom = Zoom::Fit;
                self.pan = Vec2::ZERO;
            }
            if pressed(Key::Num1) {
                self.set_zoom(1.0);
            }
        }
        // 影片：空白鍵播放／暫停，Shift+←／→ 倒退／快轉，↑／↓ 音量，M 靜音；←／→ 照樣換上一個／下一個檔案
        let video = self.viewing_video();
        let shift = ctx.input(|i| i.modifiers.shift);
        if video {
            if pressed(Key::Space) {
                self.toggle_video();
            }
            if shift && pressed(Key::ArrowRight) {
                self.seek_video_by(5.0);
            }
            if shift && pressed(Key::ArrowLeft) {
                self.seek_video_by(-5.0);
            }
            if pressed(Key::ArrowUp) {
                self.set_video_volume(self.video_volume + 0.1);
            }
            if pressed(Key::ArrowDown) {
                self.set_video_volume(self.video_volume - 0.1);
            }
            if pressed(Key::M) && !ctrl {
                self.set_video_muted(!self.video_muted);
            }
        }
        let seeking = video && shift;
        if !seeking && (pressed(Key::ArrowRight) || pressed(Key::PageDown) || (pressed(Key::Space) && !video)) {
            self.step(ctx, 1);
        }
        if !seeking && (pressed(Key::ArrowLeft) || pressed(Key::PageUp) || pressed(Key::Backspace)) {
            self.step(ctx, -1);
        }
        if pressed(Key::Home) {
            self.show_image(ctx, 0);
        }
        if pressed(Key::End) {
            self.show_image(ctx, usize::MAX);
        }
        if pressed(Key::Plus) || pressed(Key::Equals) {
            self.set_zoom(self.last_scale * 1.25);
        }
        if pressed(Key::Minus) {
            self.set_zoom(self.last_scale / 1.25);
        }
        if pressed(Key::R) && !ctrl {
            self.rotate(1);
        }
        if pressed(Key::L) {
            self.rotate(3);
        }
        if pressed(Key::I) {
            self.show_info = !self.show_info;
        }
        if pressed(Key::F) || pressed(Key::F11) {
            self.set_fullscreen(ctx, !self.fullscreen);
        }
        match self.delete_key(ctx) {
            Some(_) if self.refuse_in_archive() => {}
            Some(false) => {
                if let Some(path) = self.current_file().map(|f| f.path.clone()) {
                    self.delete_file(ctx, path, Removal::Trash);
                }
            }
            Some(true) => self.confirm_delete = self.current_file().map(|f| vec![(f.path.clone(), false)]),
            None => {}
        }
        if pressed(Key::Escape) || pressed(Key::Enter) {
            self.leave_view(ctx);
        }
    }

    fn keys_manage(&mut self, ctx: &egui::Context) {
        if self.keys_common(ctx) {
            return;
        }
        let pressed = |key: Key| ctx.input(|i| i.key_pressed(key));
        let total = self.subdirs.len() + self.files.len();

        if let Some(rating) = Self::rating_key(ctx) {
            self.set_rating(rating);
        }
        if pressed(Key::F5) {
            let dir = self.dir.clone();
            self.tree_children.clear();
            self.load_dir(&dir);
            return;
        }
        if pressed(Key::Backspace) {
            if let Some(parent) = self.dir.parent().map(Path::to_path_buf) {
                self.load_dir(&parent);
            }
            return;
        }
        if self.tree_focus {
            if let Some(permanent) = self.delete_key(ctx) {
                self.delete_current_dir(permanent);
                return;
            }
        }
        if total == 0 {
            return;
        }

        let rows_per_page = ((self.grid_height / (self.thumb_size + 44.0)).floor() as isize).max(1);
        let mut target = None;
        let cur = self.sel;
        for (key, rows) in [(Key::ArrowDown, 1), (Key::ArrowUp, -1), (Key::PageDown, rows_per_page), (Key::PageUp, -rows_per_page)] {
            if pressed(key) {
                target = Some(cur.map_or(0, |c| self.layout.step_rows(c, rows)));
            }
        }
        if pressed(Key::ArrowRight) {
            target = Some(cur.map_or(0, |c| (c + 1).min(total - 1)));
        }
        if pressed(Key::ArrowLeft) {
            target = Some(cur.map_or(0, |c| c.saturating_sub(1)));
        }
        if pressed(Key::Home) {
            target = Some(0);
        }
        if pressed(Key::End) {
            target = Some(total - 1);
        }
        if let Some(target) = target {
            // 在縮圖區移動選取：Delete 回到作用在縮圖區
            self.tree_focus = false;
            self.select_one(Some(target.min(total - 1)));
            self.scroll_to_sel = true;
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(Key::A)) {
            self.tree_focus = false;
            self.picked = (0..total).collect();
            // 焦點放在第一個檔案上（沒有檔案才落在子資料夾），屬性面板才看得到東西
            self.sel = self.sel.or(Some(self.subdirs.len().min(total - 1)));
        }

        if pressed(Key::Enter) {
            if let Some(sel) = self.sel {
                self.activate(ctx, sel);
            }
        }
        if let Some(permanent) = self.delete_key(ctx) {
            if self.refuse_in_archive() {
                return;
            }
            let paths = self.picked_paths();
            if paths.is_empty() {
                return;
            }
            if !permanent {
                // Delete 進資源回收筒救得回來，不必確認
                self.delete_many(paths, Removal::Trash);
            } else if paths.iter().all(|p| self.empty_dirs.contains(p)) {
                // 只選了空資料夾：沒東西會丟，永久刪除也免確認；期間被放進東西的會改走確認框
                self.delete_empty_dirs(paths);
            } else {
                let targets = paths
                    .into_iter()
                    .map(|p| {
                        let is_dir = self.subdirs.contains(&p);
                        (p, is_dir)
                    })
                    .collect();
                self.confirm_delete = Some(targets);
            }
        }
    }

    /// 在左側樹狀列按刪除鍵：刪掉目前所在的資料夾（磁碟根目錄不刪），刪完退到上層。
    fn delete_current_dir(&mut self, permanent: bool) {
        if self.refuse_in_archive() {
            return;
        }
        let dir = self.dir.clone();
        if dir.parent().is_none() {
            self.status = "磁碟根目錄不能刪除".to_owned();
            return;
        }
        // 刪完會退到上層；焦點交回縮圖區，免得再按一次 Delete 連上層也刪掉
        self.tree_focus = false;
        if !permanent {
            self.delete_many(vec![dir], Removal::Trash);
        } else if self.subdirs.is_empty() && self.all_files.is_empty() {
            // 看起來是空的：先試 remove_dir，裡面其實有東西（隱藏檔、非影像檔）就改走確認框
            self.delete_empty_dirs(vec![dir]);
        } else {
            self.confirm_delete = Some(vec![(dir, true)]);
        }
    }

    /// 對縮圖格的某一格按 Enter 或連按兩下。
    fn activate(&mut self, ctx: &egui::Context, index: usize) {
        if let Some(dir) = self.subdirs.get(index).cloned() {
            self.load_dir(&dir);
        } else {
            self.show_image(ctx, index - self.subdirs.len());
        }
    }

    // ── 管理模式介面 ──

    /// 「檔案」選單：管理與檢視模式的工具列共用。
    fn file_menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let has_target = !self.target_files().is_empty();
        let writable = !self.in_archive();
        let item = |ui: &mut egui::Ui, enabled: bool, text: &str, shortcut: &str| {
            ui.add_enabled(enabled, egui::Button::new(text).shortcut_text(shortcut)).clicked()
        };
        if item(ui, has_target, "複製到資料夾…", "Alt+C") {
            self.open_transfer(Transfer::Copy);
            ui.close_menu();
        }
        if item(ui, has_target && writable, "移動到資料夾…", "Alt+M") {
            self.open_transfer(Transfer::Move);
            ui.close_menu();
        }
        if item(ui, has_target && writable, "重新命名…", "F2") {
            self.open_rename();
            ui.close_menu();
        }
        ui.separator();
        if item(ui, has_target && writable, "剪下", "Ctrl+X") {
            self.copy_to_clipboard(true);
            ui.close_menu();
        }
        if item(ui, has_target, "複製", "Ctrl+C") {
            self.copy_to_clipboard(false);
            ui.close_menu();
        }
        if item(ui, writable, "貼上", "Ctrl+V") {
            self.paste_from_clipboard(&ctx);
            ui.close_menu();
        }
        ui.separator();
        let undo_text = match self.undo.last() {
            Some((op, _)) => format!("復原：{}", op.describe()),
            None => "復原".to_owned(),
        };
        if item(ui, !self.undo.is_empty(), &undo_text, "Ctrl+Z") {
            self.undo_last(&ctx);
            ui.close_menu();
        }
        if self.mode == Mode::Manage {
            ui.separator();
            if item(ui, self.files.len() > 1, "尋找重複照片…", "") {
                self.open_dupes();
                ui.close_menu();
            }
        }
        if crate::update::ASSET_SUFFIX.is_some() {
            ui.separator();
            let (label, recheck) = match self.updater.state() {
                // 正在檢查／下載或已裝好等重新啟動：只把視窗叫出來看，不重查（重查會蓋掉「已裝好」又下載一次）
                crate::update::State::Checking => ("正在檢查更新…", false),
                crate::update::State::Downloading { .. } => ("正在下載更新…", false),
                crate::update::State::Installed(_) => ("更新已裝好，重新啟動…", false),
                _ => ("檢查更新…", true),
            };
            if item(ui, true, label, "") {
                self.update_silent = false;
                self.update_window = true;
                if recheck {
                    self.updater.check();
                }
                ui.close_menu();
            }
        }
        ui.separator();
        // 其他對話框開著時不開，免得一個 Esc 關掉兩個
        if item(ui, !self.modal_open(), "設定…", "Ctrl+,") {
            self.open_settings(SettingsTab::General);
            ui.close_menu();
        }
    }

    fn open_settings(&mut self, tab: SettingsTab) {
        self.settings = Some(SettingsWindow::new(&self.catalog, tab));
    }

    /// 設定視窗：一般、檔案關聯、快取三個分頁
    fn ui_settings(&mut self, ctx: &egui::Context) {
        let Some(mut window) = self.settings.take() else {
            return;
        };
        let mut open = true;
        // 下拉選單開著時，Esc 只關選單
        let mut close = ctx.input(|i| i.key_pressed(Key::Escape)) && !ctx.memory(|m| m.any_popup_open());
        egui::Window::new("設定")
            .collapsible(false)
            .resizable(false)
            .default_width(560.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(540.0);
                ui.horizontal(|ui| {
                    for (tab, label) in [(SettingsTab::General, "一般"), (SettingsTab::Assoc, "檔案關聯"), (SettingsTab::Cache, "快取")] {
                        if ui.selectable_label(window.tab == tab, label).clicked() {
                            window.tab = tab;
                            window.message = None;
                        }
                    }
                });
                ui.separator();
                match window.tab {
                    SettingsTab::General => self.settings_general(ui),
                    SettingsTab::Assoc => settings_assoc(ui, &mut window),
                    SettingsTab::Cache => self.settings_cache(ui, &mut window),
                }
                if let Some((error, text)) = &window.message {
                    ui.add_space(4.0);
                    if *error {
                        ui.colored_label(Color32::from_rgb(255, 120, 100), text);
                    } else {
                        ui.colored_label(Color32::from_rgb(140, 210, 140), text);
                    }
                }
                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("關閉").clicked() {
                        close = true;
                    }
                });
            });
        if open && !close {
            self.settings = Some(window);
        }
    }

    fn settings_general(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("settings_general").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
            ui.label("版本");
            ui.label(crate::APP_TITLE);
            ui.end_row();

            ui.label("縮圖大小");
            let slider = ui.add(egui::Slider::new(&mut self.thumb_size, THUMB_RANGE).suffix(" px").integer());
            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                self.catalog.set_config("thumb_size", &format!("{:.0}", self.thumb_size));
            }
            ui.end_row();

            ui.label("排序");
            ui.horizontal(|ui| {
                let before = (self.sort, self.sort_desc, self.group_by_date);
                egui::ComboBox::from_id_salt("settings_sort").selected_text(self.sort.label()).width(90.0).show_ui(ui, |ui| {
                    for key in SortKey::ALL {
                        ui.selectable_value(&mut self.sort, key, key.label());
                    }
                });
                ui.checkbox(&mut self.sort_desc, "反向");
                ui.add_enabled(self.sort.is_date(), egui::Checkbox::new(&mut self.group_by_date, "依日期分組"));
                if before != (self.sort, self.sort_desc, self.group_by_date) {
                    self.catalog.set_config("sort", self.sort.config());
                    self.catalog.set_config("sort_desc", if self.sort_desc { "1" } else { "0" });
                    self.catalog.set_config("group_by_date", if self.group_by_date { "1" } else { "0" });
                    self.resort();
                }
            });
            ui.end_row();

            if crate::update::ASSET_SUFFIX.is_some() {
                ui.label("線上更新");
                let mut auto = self.auto_update_enabled();
                if ui.checkbox(&mut auto, "啟動時自動檢查更新").changed() {
                    self.catalog.set_config("auto_update", if auto { "1" } else { "0" });
                }
                ui.end_row();
            }
        });
    }

    fn settings_cache(&mut self, ui: &mut egui::Ui, window: &mut SettingsWindow) {
        let db = self.catalog.path().to_path_buf();
        egui::Grid::new("settings_cache").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            ui.label("目錄資料庫");
            ui.horizontal(|ui| {
                ui.label(db.display().to_string());
                if ui.small_button("開啟資料夾").clicked() {
                    if let Some(parent) = db.parent() {
                        let _ = std::process::Command::new("explorer.exe").arg(parent).spawn();
                    }
                }
            });
            ui.end_row();
            if let Some(stats) = &window.stats {
                ui.label("資料夾");
                ui.label(stats.folders.to_string());
                ui.end_row();
                ui.label("影像");
                ui.label(stats.assets.to_string());
                ui.end_row();
                ui.label("縮圖");
                ui.label(format!("{} 張，{}", stats.thumbs, format_size(stats.thumb_bytes)));
                ui.end_row();
            }
        });
        ui.add_space(6.0);
        ui.weak("清除縮圖快取不會影響評等；之後進資料夾會重新建縮圖。資料庫檔案不會馬上變小，空出來的空間留給之後的縮圖使用。");
        // 快取很大時要好幾秒，放到背景做，介面不卡住（結果由 poll_clearing 收）
        let busy = self.thumb_clearing.is_some();
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("清除縮圖快取")).clicked() {
                let (tx, rx) = std::sync::mpsc::channel();
                let catalog = self.catalog.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(catalog.clear_thumbs().map_err(|e| format!("{e:#}")));
                });
                self.thumb_clearing = Some(rx);
                window.message = None;
            }
            if busy {
                ui.spinner();
                ui.label("正在清除…");
            }
        });
    }

    /// 收背景清除縮圖快取的結果：設定視窗開著就顯示在裡面，關掉了就顯示在狀態列
    fn poll_clearing(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.thumb_clearing else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("背景作業意外中斷".to_owned()),
        };
        self.thumb_clearing = None;
        let message = match result {
            Ok(()) => (false, "已清除縮圖快取。".to_owned()),
            Err(e) => (true, format!("清除縮圖快取失敗：{e}")),
        };
        self.reload_thumbs();
        match &mut self.settings {
            Some(window) => {
                window.stats = self.catalog.stats().ok();
                window.message = Some(message);
            }
            None => self.status = message.1,
        }
    }

    /// 縮圖快取被清掉後重建畫面上的縮圖：選取與捲動位置不動，背景編目從頭排
    fn reload_thumbs(&mut self) {
        self.thumbs.clear();
        self.durations.clear();
        self.loader.next_generation();
        self.loader.set_background(sort_filter(&self.all_files, self.sort, self.sort_desc, 0).into_iter().map(|f| f.path).collect());
    }

    fn auto_update_enabled(&self) -> bool {
        self.catalog.get_config("auto_update").as_deref() != Some("0")
    }

    /// 更新視窗：檢查結果、下載進度、裝好後重新啟動
    fn ui_update(&mut self, ctx: &egui::Context) {
        use crate::update::{State, CURRENT_VERSION};
        let state = self.updater.state();
        if self.update_silent {
            match &state {
                State::Checking | State::Idle => return,
                // 使用者選過「略過這個版本」的就不再自動跳出來
                State::Available(release) if self.catalog.get_config("update_skip").as_deref() != Some(release.version.as_str()) => {
                    self.update_silent = false;
                    self.update_window = true;
                }
                _ => {
                    self.update_silent = false;
                    self.updater.reset();
                    return;
                }
            }
        }
        if !self.update_window {
            return;
        }
        let mut open = true;
        let mut close = false;
        egui::Window::new("軟體更新")
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_min_width(380.0);
                match state {
                    State::Idle | State::Checking => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("正在檢查更新…");
                        });
                    }
                    State::UpToDate => {
                        ui.label(format!("目前的 v{CURRENT_VERSION} 已是最新版本。"));
                        ui.add_space(6.0);
                        if ui.button("關閉").clicked() {
                            close = true;
                        }
                    }
                    State::Available(release) => {
                        ui.label(RichText::new(format!("發現新版 v{}", release.version)).strong().size(16.0));
                        ui.label(format!("目前版本 v{CURRENT_VERSION}，下載大小 {}", format_size(release.size)));
                        if !release.notes.is_empty() {
                            ui.add_space(4.0);
                            egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                                ui.label(&release.notes);
                            });
                        }
                        if !release.page_url.is_empty() {
                            ui.hyperlink_to("在 GitHub 查看版本說明", &release.page_url);
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("下載並更新").clicked() {
                                self.updater.apply(release.clone());
                            }
                            if ui.button("略過這個版本").clicked() {
                                self.catalog.set_config("update_skip", &release.version);
                                close = true;
                            }
                            if ui.button("稍後").clicked() {
                                close = true;
                            }
                        });
                    }
                    State::Downloading { done, total } => {
                        ui.label("正在下載新版…");
                        let fraction = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                        ui.add(egui::ProgressBar::new(fraction).show_percentage());
                        ui.weak(format!("{} / {}", format_size(done), format_size(total)));
                    }
                    State::Installed(version) => {
                        ui.label(format!("已更新到 v{version}，重新啟動後生效。"));
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("立即重新啟動").clicked() {
                                match crate::update::restart() {
                                    Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                                    Err(e) => self.status = format!("{e:#}"),
                                }
                            }
                            if ui.button("稍後").clicked() {
                                close = true;
                            }
                        });
                    }
                    State::Failed(error) => {
                        ui.colored_label(Color32::from_rgb(255, 120, 100), format!("更新失敗：{error}"));
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("重試").clicked() {
                                self.updater.check();
                            }
                            if ui.button("關閉").clicked() {
                                close = true;
                            }
                        });
                    }
                }
            });
        // 下載中不能關掉視窗，免得不知道進度；裝好還沒重新啟動的狀態要留著，再打開還看得到
        if (!open || close) && !self.updater.busy() {
            self.update_window = false;
            if !matches!(self.updater.state(), State::Installed(_)) {
                self.updater.reset();
            }
        }
    }

    fn ui_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("⬆ 上層").clicked() {
                if let Some(parent) = self.dir.parent().map(Path::to_path_buf) {
                    self.load_dir(&parent);
                }
            }
            if ui.button("⟳").on_hover_text("重新整理（F5）").clicked() {
                let dir = self.dir.clone();
                self.tree_children.clear();
                self.load_dir(&dir);
            }
            ui.menu_button("檔案 ⏷", |ui| self.file_menu(ui));

            let width = (ui.available_width() - 640.0).max(160.0);
            let edit = ui.add(egui::TextEdit::singleline(&mut self.path_edit).desired_width(width));
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let target = PathBuf::from(self.path_edit.trim().trim_matches('"'));
                if target.is_file() && !archive::is_archive(&target) {
                    let ctx = ui.ctx().clone();
                    self.open_file(&ctx, &target);
                } else {
                    self.load_dir(&target);
                }
            }

            ui.separator();
            ui.label("排序");
            let before = (self.sort, self.sort_desc, self.min_rating, self.group_by_date);
            egui::ComboBox::from_id_salt("sort").selected_text(self.sort.label()).width(80.0).show_ui(ui, |ui| {
                for key in SortKey::ALL {
                    ui.selectable_value(&mut self.sort, key, key.label());
                }
            });
            ui.checkbox(&mut self.sort_desc, "反向");
            ui.add_enabled(self.sort.is_date(), egui::Checkbox::new(&mut self.group_by_date, "依日期分組"))
                .on_disabled_hover_text("排序選「修改日期」或「拍攝日期」才能分組");
            let filter_text = if self.min_rating == 0 { "全部".to_owned() } else { format!("{} 以上", stars(self.min_rating)) };
            egui::ComboBox::from_id_salt("rating_filter").selected_text(filter_text).width(90.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.min_rating, 0, "全部");
                for rating in 1..=5u8 {
                    ui.selectable_value(&mut self.min_rating, rating, format!("{} 以上", stars(rating)));
                }
            });
            if before != (self.sort, self.sort_desc, self.min_rating, self.group_by_date) {
                self.catalog.set_config("sort", self.sort.config());
                self.catalog.set_config("sort_desc", if self.sort_desc { "1" } else { "0" });
                self.catalog.set_config("group_by_date", if self.group_by_date { "1" } else { "0" });
                self.resort();
            }

            ui.separator();
            ui.label("縮圖");
            let slider = ui.add(egui::Slider::new(&mut self.thumb_size, THUMB_RANGE).show_value(false)).on_hover_text("也可以在縮圖區按住 Ctrl 滾動滾輪");
            if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
                self.catalog.set_config("thumb_size", &format!("{:.0}", self.thumb_size));
            }
        });
    }

    fn ui_tree(&mut self, ui: &mut egui::Ui) {
        let mut nav = None;
        let pointer = ui.input(|i| i.pointer.hover_pos());
        let dragging = self.drag_files.is_some();
        let mut drop_target = None;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            let drives = self.drives.clone();
            let mut drop = TreeDrop { active: dragging, pointer, target: &mut drop_target };
            for (drive, label) in drives {
                tree_node(ui, &drive, &label, &self.dir, &mut self.tree_children, &mut nav, &mut drop);
            }
        });
        if drop_target.is_some() {
            self.drop_target = drop_target;
        }
        if let Some(dir) = nav {
            if dir != self.dir && !dragging {
                self.load_dir(&dir);
            }
        }
    }

    fn ui_grid(&mut self, ui: &mut egui::Ui) {
        let total = self.subdirs.len() + self.files.len();
        if total == 0 {
            self.layout = GridLayout::default();
            let (others, other_bytes) = self.other_files;
            let filtered = self.all_files.len();
            let hidden_dirs = self.hidden_dirs;
            ui.centered_and_justified(|ui| {
                if others == 0 && filtered == 0 && hidden_dirs == 0 {
                    ui.label("這個資料夾是空的");
                } else {
                    // 有東西只是沒顯示：用醒目的顏色，免得誤以為是空資料夾而刪掉
                    let mut lines = vec!["這個資料夾沒有可顯示的影像，但不是空的".to_owned()];
                    if filtered > 0 {
                        lines.push(format!("{filtered} 個影像被評等篩選隱藏"));
                    }
                    if others > 0 {
                        lines.push(format!("另有 {others} 個其他檔案（共 {}），例如影片或文件", format_size(other_bytes)));
                    }
                    if hidden_dirs > 0 {
                        lines.push(format!("另有 {hidden_dirs} 個隱藏資料夾"));
                    }
                    ui.colored_label(Color32::from_rgb(230, 170, 80), lines.join("\n"));
                }
            });
            return;
        }

        // Ctrl+滾輪縮放縮圖（egui 會把 Ctrl+滾輪轉成 zoom_delta，捲動區不會跟著捲）
        let zoom = ui.input(|i| i.zoom_delta());
        if zoom != 1.0 && ui.rect_contains_pointer(ui.max_rect()) {
            let resized = (self.thumb_size * zoom).clamp(*THUMB_RANGE.start(), *THUMB_RANGE.end());
            if resized != self.thumb_size {
                self.thumb_size = resized;
                self.scroll_to_sel = true;
                self.catalog.set_config("thumb_size", &format!("{resized:.0}"));
            }
        }

        let cell = vec2(self.thumb_size + 16.0, self.thumb_size + 44.0);
        let cols = ((ui.available_width() / cell.x).floor() as usize).max(1);
        self.grid_cols = cols;
        let blocks = if self.group_by_date && self.sort.is_date() { date_blocks(&self.files, self.sort, self.subdirs.len()) } else { Vec::new() };
        let layout = GridLayout::new(total, cols, cell, &blocks);
        let content_height = layout.height();

        // ── 拖曳：從選取的檔案開始拖是要搬到資料夾；從其他地方開始拖是框選 ──
        let view = self.grid_rect;
        let (press, pointer, down, dragging, mods) = ui.input(|i| {
            (i.pointer.press_origin(), i.pointer.interact_pos(), i.pointer.primary_down(), i.pointer.is_decidedly_dragging(), i.modifiers)
        });
        let bar = ui.spacing().scroll.bar_width + 4.0;
        // 游標在縮圖區內（扣掉捲軸），而且上面沒有蓋著其他視窗或下拉選單
        let (grid_ctx, grid_layer) = (ui.ctx().clone(), ui.layer_id());
        let on_grid = move |p: Pos2| {
            view.contains(p) && p.x < view.right() - bar && grid_ctx.layer_id_at(p).is_none_or(|layer| layer == grid_layer)
        };
        let to_content = |p: Pos2, offset: f32| pos2(p.x - view.left(), p.y - view.top() + offset);
        if !down {
            self.marquee = None;
        } else if self.marquee.is_none() && self.drag_files.is_none() && dragging && !self.modal_open() && ui.ctx().dragged_id().is_none() {
            if let Some(press) = press.filter(|p| on_grid(*p)) {
                let start = to_content(press, self.grid_offset);
                let on_picked_file = layout.hit(start).is_some_and(|i| i >= self.subdirs.len() && self.picked.contains(&i));
                if on_picked_file {
                    self.drag_files = Some(self.picked_files());
                } else {
                    // 按著 Ctrl／Shift 拖曳是加選，否則重新選
                    let keep = if mods.command || mods.shift { self.picked.clone() } else { BTreeSet::new() };
                    self.marquee = Some((start, keep));
                }
            }
        }
        let mut marquee_scroll = None;
        if let (Some((start, keep)), Some(pointer)) = (&self.marquee, pointer) {
            // 拖出上下緣就自動捲動，離得越遠捲越快
            let over = if pointer.y < view.top() {
                pointer.y - view.top()
            } else if pointer.y > view.bottom() {
                pointer.y - view.bottom()
            } else {
                0.0
            };
            let mut offset = self.grid_offset;
            if over != 0.0 {
                let max = (content_height - view.height()).max(0.0);
                offset = (offset + (over * 0.25).clamp(-40.0, 40.0)).clamp(0.0, max);
                marquee_scroll = Some(offset);
                ui.ctx().request_repaint();
            }
            let end = to_content(pointer.clamp(view.min, view.max), offset);
            let mut picked = keep.clone();
            picked.extend(layout.marquee(*start, end));
            if !self.sel.is_some_and(|sel| picked.contains(&sel)) {
                self.sel = picked.first().copied();
            }
            self.picked = picked;
        }

        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]).drag_to_scroll(false);
        if let Some(offset) = marquee_scroll {
            area = area.vertical_scroll_offset(offset);
        }
        if std::mem::take(&mut self.scroll_to_sel) {
            match self.sel.and_then(|sel| layout.cell_rect(sel)) {
                Some(rect) => {
                    // 只在選取格跑出可視範圍時才捲動；分組的第一列連標題一起捲進來
                    let top = if rect.top() >= HEADER_HEIGHT && layout.hit(pos2(1.0, rect.top() - 1.0)).is_none() {
                        rect.top() - HEADER_HEIGHT
                    } else {
                        rect.top()
                    };
                    if top < self.grid_offset {
                        area = area.vertical_scroll_offset(top);
                    } else if rect.bottom() > self.grid_offset + self.grid_height && self.grid_height > 0.0 {
                        area = area.vertical_scroll_offset(rect.bottom() - self.grid_height);
                    }
                }
                None => area = area.vertical_scroll_offset(0.0),
            }
        }

        let mut activate = None;
        let mut clicked_cell = false;
        let mut requests = Vec::new();
        // 這一格畫面上還在等縮圖的檔案
        let mut pending = HashSet::new();
        let want_tier = Tier::for_display(self.thumb_size * ui.ctx().pixels_per_point());
        let ctx = ui.ctx().clone();
        let selection_color = ui.visuals().selection.bg_fill;
        let drag_pointer = self.drag_files.as_ref().and(pointer);
        let mut drop_target = None;

        let output = area.show_viewport(ui, |ui, viewport| {
            let origin = ui.max_rect().min;
            ui.set_height(content_height);
            ui.set_width(ui.available_width());
            for r in layout.rows_between(viewport.min.y, viewport.max.y) {
                let row = &layout.rows[r];
                let (start, len) = match &row.kind {
                    RowKind::Header(label) => {
                        let painter = ui.painter();
                        let y = origin.y + row.y;
                        painter.text(pos2(origin.x + 10.0, y + row.height / 2.0 + 2.0), Align2::LEFT_CENTER, label, FontId::proportional(15.0), Color32::from_rgb(200, 210, 225));
                        painter.hline(origin.x + 6.0..=origin.x + cols as f32 * cell.x - 6.0, y + row.height - 3.0, egui::Stroke::new(1.0_f32, Color32::from_gray(70)));
                        continue;
                    }
                    RowKind::Cells { start, len } => (*start, *len),
                };
                for index in start..start + len {
                    let rect = Rect::from_min_size(origin + vec2((index - start) as f32 * cell.x, row.y), cell);
                    let response = ui.interact(rect, ui.id().with(("cell", index)), Sense::click());
                    if response.clicked() {
                        clicked_cell = true;
                        if mods.shift {
                            // Shift：從焦點格選到這一格
                            let anchor = self.sel.unwrap_or(index);
                            self.sel = Some(anchor);
                            self.picked = (anchor.min(index)..=anchor.max(index)).collect();
                        } else if mods.command {
                            // Ctrl：切換這一格
                            if self.picked.remove(&index) {
                                // 焦點移到離這一格最近、還選著的那格
                                self.sel = self.picked.iter().copied().min_by_key(|i| i.abs_diff(index));
                            } else {
                                self.picked.insert(index);
                                self.sel = Some(index);
                            }
                        } else {
                            self.select_one(Some(index));
                        }
                    }
                    if response.double_clicked() {
                        activate = Some(index);
                    }

                    let painter = ui.painter_at(rect);
                    // 拖著檔案經過資料夾：這格是放下的目標
                    let is_drop = drag_pointer.is_some_and(|p| rect.contains(p)) && self.subdirs.get(index).is_some_and(|d| d.is_dir());
                    if is_drop {
                        drop_target = self.subdirs.get(index).cloned();
                        painter.rect_filled(rect.shrink(2.0), 6.0, Color32::from_rgb(40, 90, 60));
                    } else if self.picked.contains(&index) {
                        painter.rect_filled(rect.shrink(2.0), 6.0, selection_color);
                    } else if response.hovered() {
                        painter.rect_filled(rect.shrink(2.0), 6.0, Color32::from_white_alpha(12));
                    }
                    let image_area = Rect::from_min_size(rect.min + vec2(8.0, 6.0), Vec2::splat(self.thumb_size));
                    let center = image_area.center();

                    let (name, rating) = if let Some(dir) = self.subdirs.get(index) {
                        let (icon, color) = if !dir.is_dir() {
                            ("📦", Color32::from_rgb(190, 160, 120))
                        } else if self.empty_dirs.contains(dir) {
                            // 空資料夾畫成灰色，一眼看得出可以直接刪
                            ("📁", Color32::from_rgb(120, 120, 120))
                        } else {
                            ("📁", Color32::from_rgb(230, 190, 90))
                        };
                        painter.text(center, Align2::CENTER_CENTER, icon, FontId::proportional(self.thumb_size * 0.5), color);
                        (dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), 0)
                    } else {
                        let file = &self.files[index - self.subdirs.len()];
                        match self.thumbs.get_mut(&file.path) {
                            Some(slot) => {
                                slot.last_used = self.frame_no;
                                // 縮圖格放大到小縮圖不夠用時，補要大的；在那之前先畫小的
                                if slot.requested < want_tier && !slot.failed {
                                    slot.requested = want_tier;
                                    requests.push((file.path.clone(), want_tier));
                                }
                                if !slot.failed && (slot.tex.is_none() || slot.requested > slot.tier) {
                                    pending.insert(file.path.clone());
                                }
                                if let Some(tex) = &slot.tex {
                                    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                                    painter.image(tex.id(), fit_rect(image_area, tex.size_vec2()), uv, Color32::WHITE);
                                } else if slot.failed {
                                    painter.text(center, Align2::CENTER_CENTER, "無法讀取", FontId::proportional(13.0), Color32::GRAY);
                                }
                            }
                            None => {
                                // 佔位，避免同一張重複排入佇列
                                self.thumbs.insert(
                                    file.path.clone(),
                                    ThumbSlot { tex: None, tier: want_tier, requested: want_tier, failed: false, orig: (0, 0), last_used: self.frame_no },
                                );
                                requests.push((file.path.clone(), want_tier));
                                pending.insert(file.path.clone());
                            }
                        }
                        if decode::is_video(&file.path) {
                            // 長度在建縮圖時才記進資料庫，所以縮圖到了才查，查過就記著
                            let loaded = self.thumbs.get(&file.path).is_some_and(|s| s.tex.is_some());
                            let ms = match self.durations.get(&file.path) {
                                Some(ms) => *ms,
                                None if loaded => {
                                    let ms = self.catalog.get_duration(&file.path, file.size, file.mtime);
                                    self.durations.insert(file.path.clone(), ms);
                                    ms
                                }
                                None => None,
                            };
                            paint_video_badge(&painter, image_area, ms);
                        }
                        (file.name.clone(), file.rating)
                    };

                    if rating > 0 {
                        painter.text(
                            image_area.left_bottom() + vec2(2.0, -2.0),
                            Align2::LEFT_BOTTOM,
                            stars(rating),
                            FontId::proportional(13.0),
                            Color32::from_rgb(255, 200, 60),
                        );
                    }
                    let mut job = egui::text::LayoutJob::simple_singleline(name, FontId::proportional(12.5), Color32::LIGHT_GRAY);
                    job.wrap = egui::text::TextWrapping::truncate_at_width(cell.x - 12.0);
                    let galley = ctx.fonts(|f| f.layout_job(job));
                    let text_pos = pos2(center.x - galley.size().x / 2.0, image_area.bottom() + 8.0);
                    painter.galley(text_pos, galley, Color32::LIGHT_GRAY);
                }
            }
        });
        self.grid_offset = output.state.offset.y;
        self.grid_height = output.inner_rect.height();
        self.grid_rect = output.inner_rect;
        self.layout = layout;
        if drop_target.is_some() {
            self.drop_target = drop_target;
        }

        if let (Some((start, _)), Some(pointer)) = (&self.marquee, pointer) {
            // 畫框選矩形；起點是內容座標，捲動後要換回畫面座標
            let view = output.inner_rect;
            let from = pos2(view.left() + start.x, view.top() + start.y - self.grid_offset);
            let rect = Rect::from_two_pos(from, pointer.clamp(view.min, view.max));
            let painter = ui.painter().with_clip_rect(view);
            painter.rect_filled(rect, 0.0, selection_color.gamma_multiply(0.3));
            painter.rect_stroke(rect, 0.0, egui::Stroke::new(1.0_f32, Color32::from_rgb(120, 190, 255)), egui::StrokeKind::Inside);
        } else if !clicked_cell && !mods.command && !mods.shift && ui.input(|i| i.pointer.primary_clicked()) && pointer.is_some_and(on_grid) {
            // 點空白處取消選取（按著 Ctrl／Shift 是要加選，點歪了不清掉）
            self.select_one(None);
        }

        self.loader.request_thumbs(requests);
        // 已經捲出畫面的就不做了；把佔位拿掉，之後捲回來才會重新排入
        for path in self.loader.keep_only_thumbs(&pending) {
            match self.thumbs.get_mut(&path) {
                Some(slot) if slot.tex.is_some() => slot.requested = slot.tier,
                Some(_) => {
                    self.thumbs.remove(&path);
                }
                None => {}
            }
        }
        // 對話框開著時不開圖、不換資料夾，免得操作的對象跟畫面對不上
        if let Some(index) = activate.filter(|_| !self.modal_open()) {
            self.activate(&ctx, index);
        }
    }

    fn ui_properties(&mut self, ui: &mut egui::Ui) {
        let Some(file) = self.current_file().cloned() else {
            ui.weak("未選取檔案");
            return;
        };

        ui.add(egui::Label::new(RichText::new(&file.name).strong()).wrap());
        ui.horizontal(|ui| {
            for rating in 1..=5u8 {
                let lit = rating <= file.rating;
                let star = RichText::new("★").size(18.0).color(if lit { Color32::from_rgb(255, 200, 60) } else { Color32::DARK_GRAY });
                if ui.add(egui::Button::new(star).frame(false)).on_hover_text(format!("Ctrl+{rating}")).clicked() {
                    // 再點一次同一顆星就清除
                    self.set_rating(if file.rating == rating { 0 } else { rating });
                }
            }
        });
        ui.separator();

        if self.info_cache.as_ref().map(|(p, _)| p != &file.path).unwrap_or(true) {
            self.info_cache = Some((file.path.clone(), meta::read_exif(&file.path)));
        }
        let dims = self.dims_of(&file.path);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("props").num_columns(2).striped(true).show(ui, |ui| {
                let mut row = |key: &str, value: String| {
                    ui.weak(key);
                    ui.add(egui::Label::new(value).wrap());
                    ui.end_row();
                };
                if let Some((w, h)) = dims {
                    row("尺寸", format!("{w} × {h}"));
                }
                row("大小", format_size(file.size));
                row("修改時間", format_time(file.mtime));
                if let Some((_, exif)) = &self.info_cache {
                    for (key, value) in exif {
                        row(key, value.clone());
                    }
                }
            });
        });
    }

    fn ui_manage(&mut self, ctx: &egui::Context) {
        if !ctx.wants_keyboard_input() && !self.modal_open() {
            self.keys_manage(ctx);
        }
        if !self.modal_open() {
            // 滑鼠側鍵：上一頁／下一頁
            let (back, forward) = ctx.input(|i| {
                (i.pointer.button_pressed(egui::PointerButton::Extra1), i.pointer.button_pressed(egui::PointerButton::Extra2))
            });
            if back {
                self.go_history(true);
            } else if forward {
                self.go_history(false);
            }
        }

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.add_space(3.0);
            self.ui_toolbar(ui);
            ui.add_space(3.0);
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let videos = self.files.iter().filter(|f| decode::is_video(&f.path)).count();
                let mut counts = format!("{} 個資料夾、{} 個影像", self.subdirs.len(), self.files.len() - videos);
                if videos > 0 {
                    counts += &format!("、{videos} 個影片");
                }
                ui.label(counts);
                if self.other_files.0 > 0 {
                    ui.label(format!("、{} 個其他檔案（{}）", self.other_files.0, format_size(self.other_files.1)));
                }
                if self.files.len() != self.all_files.len() {
                    ui.weak(format!("（已篩選，共 {}）", self.all_files.len()));
                }
                if self.picked.len() > 1 {
                    ui.separator();
                    ui.label(format!("已選取 {} 個", self.picked.len()));
                } else if let Some(file) = self.selected_file() {
                    ui.separator();
                    ui.label(format!("{}　{}　{}", file.name, format_size(file.size), format_time(file.mtime)));
                }
                let indexing = self.loader.background_left();
                if indexing > 0 {
                    ui.separator();
                    ui.weak(format!("背景建立縮圖中，剩 {indexing} 張"));
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(400));
                }
                if !self.status.is_empty() {
                    ui.separator();
                    ui.weak(&self.status);
                }
            });
        });
        let tree = egui::SidePanel::left("tree").resizable(true).default_width(240.0).show(ctx, |ui| self.ui_tree(ui)).response.rect;
        egui::SidePanel::right("props").resizable(true).default_width(270.0).show(ctx, |ui| self.ui_properties(ui));
        let grid = egui::CentralPanel::default().show(ctx, |ui| self.ui_grid(ui)).response.rect;
        // 最後點哪一區，Delete 就作用在哪一區（縮圖區的方向鍵、Ctrl+A 在 keys_manage 交回焦點）
        if self.confirm_delete.is_none() {
            let press = ctx.input(|i| i.pointer.primary_pressed().then(|| i.pointer.interact_pos()).flatten());
            if let Some(p) = press {
                if tree.contains(p) {
                    self.tree_focus = true;
                } else if grid.contains(p) {
                    self.tree_focus = false;
                }
            }
        }
    }

    // ── 檢視模式介面 ──

    fn ui_view(&mut self, ctx: &egui::Context) {
        if !self.modal_open() && !ctx.wants_keyboard_input() {
            self.keys_view(ctx);
        }
        if self.mode != Mode::View {
            return;
        }
        let Some(file) = self.files.get(self.view_idx).cloned() else {
            self.leave_view(ctx);
            return;
        };
        self.sync_player(ctx, &file.path);
        self.upload_video_frame(ctx);
        let video = decode::is_video(&file.path);

        if !self.fullscreen {
            let (mut back, mut apply, mut save) = (false, false, false);
            egui::TopBottomPanel::top("view_tools").show(ctx, |ui| {
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    // 工具列只放圖示，說明放在滑鼠停留的提示裡
                    let icon = |glyph: &str| RichText::new(glyph).size(20.0);
                    back = ui.button(icon("⬅")).on_hover_text("返回（Esc）").clicked();
                    ui.separator();
                    if ui.button(icon("⟲")).on_hover_text("逆時針旋轉 90°（L）").clicked() {
                        self.rotate(3);
                    }
                    if ui.button(icon("⟳")).on_hover_text("順時針旋轉 90°（R）").clicked() {
                        self.rotate(1);
                    }
                    save = ui
                        .add_enabled(self.rotation != 0 && !self.in_archive() && !video, egui::Button::new(icon("💾")))
                        .on_hover_text("把旋轉存回檔案（Ctrl+S）：JPEG 只改 EXIF 方向，畫質不變")
                        .on_disabled_hover_text(if video { "影片的旋轉只套用在畫面上，不能存回檔案" } else { "先用 R／L 旋轉，再按這裡存回檔案" })
                        .clicked();
                    ui.separator();
                    let pixels = self.crop.sel.zip(self.view_size()).map(|(s, size)| crop_pixels(s, size));
                    apply = ui
                        .add_enabled(pixels.is_some(), egui::Button::new(icon("✂")))
                        .on_hover_text("裁切框選範圍並另存新檔（Ctrl+R）")
                        .on_disabled_hover_text("先在圖上拖曳框選範圍，再按這裡或 Ctrl+R")
                        .clicked();
                    if let Some((_, _, w, h)) = pixels {
                        ui.label(format!("{w} × {h}"));
                        if ui.button(icon("✖")).on_hover_text("取消框選（Esc）").clicked() {
                            self.crop = CropState::default();
                        }
                    }
                    ui.separator();
                    ui.menu_button(RichText::new("☰").size(20.0), |ui| self.file_menu(ui)).response.on_hover_text("檔案操作");
                });
                ui.add_space(3.0);
            });
            if back {
                self.leave_view(ctx);
                return;
            }
            if apply {
                self.apply_crop(ctx);
                return;
            }
            if save {
                self.save_rotation(ctx);
                return;
            }
        }

        if self.show_info {
            egui::SidePanel::right("view_info").resizable(true).default_width(270.0).show(ctx, |ui| self.ui_properties(ui));
        }
        if !self.fullscreen {
            egui::TopBottomPanel::bottom("view_status").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("{} / {}", self.view_idx + 1, self.files.len()));
                    ui.separator();
                    ui.label(&file.name);
                    if let Some((w, h)) = self.dims_of(&file.path) {
                        ui.separator();
                        ui.label(format!("{w} × {h}"));
                    }
                    ui.separator();
                    ui.label(format!("{:.0}%", self.last_scale * 100.0));
                    ui.separator();
                    ui.label(format_size(file.size));
                    if file.rating > 0 {
                        ui.separator();
                        ui.colored_label(Color32::from_rgb(255, 200, 60), stars(file.rating));
                    }
                    if !self.status.is_empty() {
                        ui.separator();
                        ui.label(&self.status);
                    }
                    // 有訊息時把操作提示讓出來，免得兩段字疊在一起
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.status.is_empty() {
                            return;
                        }
                        if video {
                            ui.weak("空白鍵／點畫面 播放暫停　Shift+←／→ 倒退快轉 5 秒　↑／↓ 音量　M 靜音　←／→ 上一個／下一個　F 全螢幕");
                            return;
                        }
                        ui.weak("拖曳 框選　Ctrl+R 裁切　R／L 旋轉　Ctrl+S 存回　右鍵拖曳 平移　滾輪 換圖　Ctrl+滾輪 縮放　0 適合視窗　1 原寸　F 全螢幕");
                    });
                });
            });
        }

        if video {
            self.ui_video_controls(ctx);
        }
        let video_status = self.video_player().map(|p| p.status());

        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::from_gray(16))).show(ctx, |ui| {
            let area = ui.available_rect_before_wrap();
            let response = ui.allocate_rect(area, Sense::click_and_drag());
            let painter = ui.painter_at(area);

            // 影片播出第一格之前，先用解好的那一格（或縮圖）墊著
            let video_frame = self.video_tex.clone().zip(video_status.as_ref().filter(|s| s.has_video).map(|s| s.size));
            // 全圖還沒解完就先拿縮圖墊著，換圖才不會閃黑
            let (tex, orig) = if let Some((tex, size)) = video_frame { (Some(tex), size) } else { match self.fulls.get(&file.path) {
                Some(FullSlot::Ready { frames, orig, started }) => {
                    // 動畫：到下一格的時間再重畫
                    let (tex, next) = FullSlot::current(frames, *started);
                    if let Some(next) = next {
                        ctx.request_repaint_after(next);
                    }
                    (Some(tex.clone()), *orig)
                }
                Some(FullSlot::Failed(error)) => {
                    painter.text(area.center(), Align2::CENTER_CENTER, format!("無法顯示：{error}"), FontId::proportional(16.0), Color32::LIGHT_RED);
                    (None, (0, 0))
                }
                None => match self.thumbs.get(&file.path) {
                    Some(ThumbSlot { tex: Some(tex), orig, .. }) => (Some(tex.clone()), *orig),
                    _ => {
                        painter.text(area.center(), Align2::CENTER_CENTER, "載入中…", FontId::proportional(16.0), Color32::GRAY);
                        (None, (0, 0))
                    }
                },
            } };

            if let Some(tex) = tex {
                let mut size = if orig.0 > 0 { vec2(orig.0 as f32, orig.1 as f32) } else { tex.size_vec2() };
                if self.rotation % 2 == 1 {
                    size = vec2(size.y, size.x);
                }
                let scale = match self.zoom {
                    Zoom::Fit => (area.width() / size.x).min(area.height() / size.y).min(1.0),
                    Zoom::Scale(scale) => scale,
                };
                self.last_scale = scale;
                let shown = size * scale;

                // 左鍵拖曳是框選，平移改用右鍵或中鍵拖曳
                if response.dragged_by(egui::PointerButton::Secondary) || response.dragged_by(egui::PointerButton::Middle) {
                    self.pan += response.drag_delta();
                }
                // 全圖解完才能框選：縮圖墊檔時還不知道確切像素；影片不能裁切
                let can_select = !video && matches!(self.fulls.get(&file.path), Some(FullSlot::Ready { .. }));
                // 圖比視窗小的那個方向不給拖，大的方向不讓它拖出邊界
                let limit = ((shown - area.size()) / 2.0).max(Vec2::ZERO);
                self.pan = self.pan.clamp(-limit, limit);
                let image_rect = Rect::from_center_size(area.center() + self.pan, shown);
                paint_rotated(&painter, &tex, image_rect, self.rotation);

                if can_select {
                    let crop = &mut self.crop;
                    let primary = egui::PointerButton::Primary;
                    if response.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                    }
                    let to_image = |p: egui::Pos2| {
                        let v = (p - image_rect.min) / scale;
                        pos2(v.x.clamp(0.0, size.x), v.y.clamp(0.0, size.y))
                    };
                    if response.clicked() {
                        // 點一下空白處取消框選
                        *crop = CropState::default();
                    }
                    if response.drag_started_by(primary) {
                        // 用按下的位置當起點，不是超過拖曳門檻後的位置
                        crop.anchor = ctx.input(|i| i.pointer.press_origin()).map(to_image);
                        crop.sel = None;
                    }
                    if response.dragged_by(primary) {
                        if let (Some(anchor), Some(pointer)) = (crop.anchor, response.interact_pointer_pos()) {
                            crop.sel = Some(Rect::from_two_pos(anchor, to_image(pointer)));
                        }
                    }
                    if response.drag_stopped() {
                        // 手滑拖出來的一兩個像素不算框選
                        let (_, _, w, h) = crop.sel.map_or((0, 0, 0, 0), |sel| crop_pixels(sel, (size.x as u32, size.y as u32)));
                        if w < 2 || h < 2 {
                            *crop = CropState::default();
                        }
                    }
                    if let Some(sel) = crop.sel {
                        let s = Rect::from_min_max(image_rect.min + sel.min.to_vec2() * scale, image_rect.min + sel.max.to_vec2() * scale);
                        // 選取框以外壓暗
                        let dim = Color32::from_black_alpha(160);
                        for outside in [
                            Rect::from_min_max(area.min, pos2(area.max.x, s.min.y)),
                            Rect::from_min_max(pos2(area.min.x, s.max.y), area.max),
                            Rect::from_min_max(pos2(area.min.x, s.min.y), pos2(s.min.x, s.max.y)),
                            Rect::from_min_max(pos2(s.max.x, s.min.y), pos2(area.max.x, s.max.y)),
                        ] {
                            painter.rect_filled(outside, 0.0, dim);
                        }
                        let stroke = egui::Stroke::new(1.5_f32, Color32::WHITE);
                        let corners = [s.left_top(), s.right_top(), s.right_bottom(), s.left_bottom()];
                        for i in 0..4 {
                            painter.line_segment([corners[i], corners[(i + 1) % 4]], stroke);
                        }
                    }
                }
            }

            if let Some(status) = &video_status {
                if let Some(error) = &status.error {
                    let galley = painter.layout(format!("無法播放：{error}"), FontId::proportional(16.0), Color32::LIGHT_RED, area.width() - 40.0);
                    let rect = Rect::from_center_size(area.center(), galley.size() + vec2(24.0, 16.0));
                    painter.rect_filled(rect, 6.0, Color32::from_black_alpha(200));
                    painter.galley(rect.min + vec2(12.0, 8.0), galley, Color32::LIGHT_RED);
                } else if status.ready && (status.paused || status.ended) {
                    // 暫停中：畫面中央畫個播放鈕
                    painter.circle_filled(area.center(), 34.0, Color32::from_black_alpha(140));
                    painter.text(area.center() + vec2(3.0, 0.0), Align2::CENTER_CENTER, "▶", FontId::proportional(34.0), Color32::WHITE);
                }
                if response.clicked() {
                    self.toggle_video();
                }
            }

            if response.double_clicked() {
                self.leave_view(ctx);
                return;
            }
            if response.hovered() {
                let (scroll, ctrl, zoom_delta) = ctx.input(|i| (i.raw_scroll_delta.y, i.modifiers.ctrl, i.zoom_delta()));
                if zoom_delta != 1.0 {
                    self.set_zoom(self.last_scale * zoom_delta);
                } else if !ctrl && scroll != 0.0 {
                    // 累積到一格才換圖，觸控板的細碎捲動才不會一次跳好幾張
                    self.wheel_acc += scroll;
                    if self.wheel_acc.abs() >= 30.0 {
                        let delta = if self.wheel_acc < 0.0 { 1 } else { -1 };
                        self.wheel_acc = 0.0;
                        self.step(ctx, delta);
                    }
                }
            }
        });
    }

    fn ui_confirm_delete(&mut self, ctx: &egui::Context) {
        let Some(targets) = self.confirm_delete.clone() else {
            return;
        };
        let dir_count = targets.iter().filter(|(_, is_dir)| *is_dir).count();
        let paths: Vec<PathBuf> = targets.into_iter().map(|(p, _)| p).collect();
        let mut decision = None;
        egui::Window::new("刪除")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let file_count = paths.len() - dir_count;
                if let [path] = paths.as_slice() {
                    let what = if dir_count == 1 { "資料夾（含裡面所有內容）" } else { "檔案" };
                    ui.label(format!("要永久刪除這個{what}嗎？"));
                    ui.monospace(path.to_string_lossy());
                } else {
                    let parts: Vec<String> = [(dir_count, "個資料夾"), (file_count, "個檔案")]
                        .into_iter()
                        .filter(|(n, _)| *n > 0)
                        .map(|(n, unit)| format!("{n} {unit}"))
                        .collect();
                    ui.label(format!("要永久刪除選取的 {} 嗎？", parts.join("、")));
                    if dir_count > 0 {
                        ui.label("資料夾裡的所有內容也會一起刪除。");
                    }
                }
                ui.colored_label(Color32::from_rgb(230, 110, 90), "不會進資源回收筒，刪除後無法復原。");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("永久刪除").clicked() {
                        decision = Some(true);
                    }
                    if ui.button("取消").clicked() {
                        decision = Some(false);
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Enter)) {
            decision = Some(true);
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                self.confirm_delete = None;
                match <[PathBuf; 1]>::try_from(paths) {
                    Ok([path]) if dir_count == 0 => self.delete_file(ctx, path, Removal::Permanent),
                    Ok([path]) => {
                        if self.mode == Mode::View {
                            self.leave_view(ctx);
                        }
                        self.delete_many(vec![path], Removal::Permanent);
                    }
                    Err(paths) => {
                        // 多選刪除只屬於管理模式；確認框開著時若被拖放等操作帶進檢視模式，先退回來
                        if self.mode == Mode::View {
                            self.leave_view(ctx);
                        }
                        self.delete_many(paths, Removal::Permanent);
                    }
                }
            }
            Some(false) => self.confirm_delete = None,
            None => {}
        }
    }
    fn ui_transfer(&mut self, ctx: &egui::Context) {
        let Some((mode, paths, typed)) = self.transfer.as_mut() else { return };
        let (mode, count) = (*mode, paths.len());
        let mut chosen: Option<PathBuf> = None;
        let mut cancel = false;
        egui::Window::new(format!("{}到資料夾", mode.verb()))
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!("要{}的檔案：{count} 個", mode.verb()));
                if mode == Transfer::Copy && archive::member(&paths[0]).is_some() {
                    ui.weak("（從壓縮檔解出來）");
                }
                ui.add_space(6.0);
                if !self.recent_dests.is_empty() {
                    ui.weak("最近用過的資料夾");
                    for dest in &self.recent_dests {
                        if ui.button(dest.to_string_lossy()).clicked() {
                            chosen = Some(dest.clone());
                        }
                    }
                    ui.add_space(6.0);
                }
                ui.weak("其他資料夾");
                ui.horizontal(|ui| {
                    let edit = ui.add(egui::TextEdit::singleline(typed).desired_width(360.0).hint_text("貼上或輸入資料夾路徑"));
                    if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !typed.trim().is_empty() {
                        chosen = Some(PathBuf::from(typed.trim().trim_matches('"')));
                    }
                    if ui.button("瀏覽…").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().set_directory(&self.dir).pick_folder() {
                            chosen = Some(dir);
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!typed.trim().is_empty(), egui::Button::new(mode.verb())).clicked() {
                        chosen = Some(PathBuf::from(typed.trim().trim_matches('"')));
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            cancel = true;
        }
        if cancel {
            self.transfer = None;
        } else if let Some(dest) = chosen {
            let (mode, paths, _) = self.transfer.take().unwrap();
            self.run_transfer(ctx, mode, paths, dest);
        }
    }

    fn ui_rename(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.rename.take() else { return };
        let plan = self.rename_plan(&dialog);
        let single = dialog.paths.len() == 1;
        let (mut ok, mut cancel) = (false, false);
        egui::Window::new(if single { "重新命名" } else { "批次重新命名" })
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                if single {
                    ui.label("新檔名");
                } else {
                    ui.label(format!("{} 個檔案，依目前的排序編號", dialog.paths.len()));
                    ui.weak("範本可用：{name} 原檔名、{n} 流水號、{date} 拍攝日期、{time} 拍攝時間；副檔名不變");
                }
                let output = egui::TextEdit::singleline(&mut dialog.text).desired_width(420.0).show(ui);
                if dialog.focus {
                    // 一打開就選取主檔名（不含副檔名），直接打字就能取代
                    output.response.request_focus();
                    let stem = if single { Path::new(&dialog.text).file_stem().map_or(0, |s| s.to_string_lossy().chars().count()) } else { dialog.text.chars().count() };
                    let mut state = output.state;
                    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(stem))));
                    state.store(ui.ctx(), output.response.id);
                    dialog.focus = false;
                }
                if output.response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    ok = true;
                }
                if !single {
                    ui.horizontal(|ui| {
                        ui.label("起始號碼");
                        ui.add(egui::DragValue::new(&mut dialog.start).range(0..=999_999));
                        ui.label("位數");
                        ui.add(egui::DragValue::new(&mut dialog.digits).range(1..=6));
                    });
                }
                ui.add_space(6.0);
                match &plan {
                    Ok(plan) if plan.is_empty() => {
                        ui.weak("檔名沒有變");
                    }
                    Ok(plan) => {
                        if !single {
                            egui::Grid::new("rename_preview").num_columns(3).striped(true).show(ui, |ui| {
                                for (from, to) in plan.iter().take(8) {
                                    ui.label(fileops::file_name(from));
                                    ui.label("→");
                                    ui.label(fileops::file_name(to));
                                    ui.end_row();
                                }
                            });
                            if plan.len() > 8 {
                                ui.weak(format!("…還有 {} 個", plan.len() - 8));
                            }
                        }
                    }
                    Err(e) => {
                        ui.colored_label(Color32::LIGHT_RED, format!("{e:#}"));
                    }
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(plan.as_ref().is_ok_and(|p| !p.is_empty()), egui::Button::new("改名")).clicked() {
                        ok = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            cancel = true;
        }
        if cancel {
            return;
        }
        match plan {
            Ok(plan) if ok && !plan.is_empty() => {
                if !single {
                    self.catalog.set_config("rename_template", &dialog.text);
                }
                self.run_rename(ctx, plan);
            }
            _ => self.rename = Some(dialog),
        }
    }

    fn ui_dupes(&mut self, ctx: &egui::Context) {
        let Some(mut win) = self.dupes.take() else { return };
        if let Some(result) = win.scan.as_ref().and_then(|s| s.take()) {
            win.hashes = result;
            win.scan = None;
            win.regroup();
        }
        // 已經刪掉（或被外部搬走）的檔案從結果拿掉
        if win.scan.is_none() {
            let alive: HashSet<&PathBuf> = self.all_files.iter().map(|f| &f.path).collect();
            if win.hashes.iter().any(|(p, _)| !alive.contains(p)) {
                win.hashes.retain(|(p, _)| alive.contains(p));
                win.regroup();
            }
        }
        let mut open = true;
        let mut delete = None;
        let mut select = None;
        egui::Window::new("尋找重複照片").open(&mut open).default_size([760.0, 520.0]).resizable(true).show(ctx, |ui| {
            if let Some(scan) = &win.scan {
                let done = scan.done.load(std::sync::atomic::Ordering::Relaxed);
                ui.label(format!("比對中：{done} / {}", scan.total));
                ui.add(egui::ProgressBar::new(done as f32 / scan.total.max(1) as f32).show_percentage());
                return;
            }
            ui.horizontal(|ui| {
                ui.label("相似程度");
                if ui.add(egui::Slider::new(&mut win.max_distance, 0..=12).show_value(false)).on_hover_text("越往左越嚴格（0 是幾乎一模一樣），越往右連很像的也算").changed() {
                    win.regroup();
                }
                ui.weak(match win.max_distance {
                    0..=2 => "幾乎相同",
                    3..=6 => "很像",
                    _ => "有點像",
                });
            });
            let members: usize = win.groups.iter().map(Vec::len).sum();
            ui.label(format!("找到 {} 組、共 {members} 張", win.groups.len()));
            ui.horizontal(|ui| {
                if ui.button("每組只留解析度最高的一張").on_hover_text("解析度一樣時留檔案最大的").clicked() {
                    win.marked.clear();
                    for group in &win.groups {
                        let score = |i: &usize| {
                            let path = &win.hashes[*i].0;
                            let (w, h) = loader::load_or_make_thumb(&self.catalog, path, Tier::Small).map(|t| t.1).unwrap_or((0, 0));
                            let size = self.all_files.iter().find(|f| &f.path == path).map_or(0, |f| f.size);
                            (w as u64 * h as u64, size)
                        };
                        let keep = group.iter().max_by_key(|i| score(i)).copied();
                        win.marked.extend(group.iter().filter(|&&i| Some(i) != keep).map(|&i| win.hashes[i].0.clone()));
                    }
                }
                if ui.button("全部取消勾選").clicked() {
                    win.marked.clear();
                }
                let count = win.marked.len();
                if ui.add_enabled(count > 0 && !self.in_archive(), egui::Button::new(format!("把勾選的 {count} 張移到資源回收筒"))).clicked() {
                    delete = Some(win.marked.iter().cloned().collect::<Vec<_>>());
                }
            });
            ui.separator();
            let mut budget = 6;
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for (n, group) in win.groups.iter().enumerate() {
                    ui.weak(format!("第 {} 組", n + 1));
                    ui.horizontal_wrapped(|ui| {
                        for &i in group {
                            let path = win.hashes[i].0.clone();
                            ui.vertical(|ui| {
                                ui.set_width(150.0);
                                let (rect, response) = ui.allocate_exact_size(vec2(150.0, 120.0), Sense::click());
                                // 看得到才載入縮圖，一格最多載幾張，捲動才不會卡
                                if ui.is_rect_visible(rect) && !win.textures.contains_key(&path) && budget > 0 {
                                    budget -= 1;
                                    let tex = loader::load_or_make_thumb(&self.catalog, &path, Tier::Small).ok().map(|(img, ..)| {
                                        let size = [img.width() as usize, img.height() as usize];
                                        ctx.load_texture("dupe", egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()), TextureOptions::LINEAR)
                                    });
                                    win.textures.insert(path.clone(), tex);
                                }
                                match win.textures.get(&path) {
                                    Some(Some(tex)) => {
                                        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                                        ui.painter().image(tex.id(), fit_rect(rect, tex.size_vec2()), uv, Color32::WHITE);
                                    }
                                    Some(None) => {
                                        ui.painter().text(rect.center(), Align2::CENTER_CENTER, "無法讀取", FontId::proportional(13.0), Color32::GRAY);
                                    }
                                    None => {
                                        ui.ctx().request_repaint();
                                    }
                                }
                                if response.on_hover_text("點一下在縮圖格裡選取這張").clicked() {
                                    select = Some(path.clone());
                                }
                                let mut checked = win.marked.contains(&path);
                                let name = fileops::file_name(&path);
                                if ui.checkbox(&mut checked, name).changed() {
                                    if checked {
                                        win.marked.insert(path.clone());
                                    } else {
                                        win.marked.remove(&path);
                                    }
                                }
                                if let Some(f) = self.all_files.iter().find(|f| f.path == path) {
                                    ui.weak(format_size(f.size));
                                }
                            });
                        }
                    });
                    ui.separator();
                }
            });
        });
        if let Some(path) = select {
            if self.min_rating > 0 && !self.files.iter().any(|f| f.path == path) {
                self.min_rating = 0;
                self.resort();
            }
            self.select_paths(std::slice::from_ref(&path));
        }
        if let Some(paths) = delete {
            self.delete_many(paths, Removal::Trash);
        }
        if open && !ctx.input(|i| i.key_pressed(Key::Escape) && self.confirm_delete.is_none()) {
            self.dupes = Some(win);
        }
    }

    /// 放開拖曳中的檔案：放在資料夾上就移動過去（按住 Ctrl 是複製）。
    fn finish_drag(&mut self, ctx: &egui::Context) {
        let Some(files) = self.drag_files.as_ref() else { return };
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.drag_files = None;
            return;
        }
        // 拖出視窗：交給系統拖放，放到檔案總管、桌面或其他程式（壓縮檔內的檔案沒有實體路徑，不能拖出去）
        if !cfg!(test) && !self.in_archive() && ctx.input(|i| i.pointer.primary_down()) && !crate::dragout::cursor_over_own_window() {
            let files = self.drag_files.take().unwrap_or_default();
            let result = crate::dragout::drag_files(&files);
            // 放開的位置換成 egui 座標，補送放開事件時用
            let ppp = ctx.pixels_per_point();
            self.release_pointer = Some(crate::dragout::cursor_in_client().map_or(Pos2::ZERO, |(x, y)| pos2(x as f32 / ppp, y as f32 / ppp)));
            self.own_drop = matches!(result, Ok(crate::dragout::Outcome::Own)).then(|| files.clone());
            self.status = match result {
                Ok(crate::dragout::Outcome::Copied) => format!("已把 {} 個檔案拖放複製出去", files.len()),
                Ok(crate::dragout::Outcome::Moved) => format!("已把 {} 個檔案拖放移動出去", files.len()),
                Ok(crate::dragout::Outcome::Linked) => format!("已為 {} 個檔案建立捷徑", files.len()),
                Ok(crate::dragout::Outcome::Own) => "放回原視窗，已取消拖放".to_owned(),
                // 也可能是對方在背景處理，檔案稍後才出現
                Ok(crate::dragout::Outcome::None) => "拖放結束".to_owned(),
                Err(e) => format!("無法拖出檔案：{e:#}"),
            };
            // 移走的檔案由資料夾監看更新；這裡再重新整理一次，免得監看漏掉
            self.refresh_dir(ctx);
            ctx.request_repaint();
            return;
        }
        let copy = ctx.input(|i| i.modifiers.ctrl) || self.in_archive();
        let mode = if copy { Transfer::Copy } else { Transfer::Move };
        if let Some(pointer) = ctx.input(|i| i.pointer.hover_pos()) {
            let text = match &self.drop_target {
                Some(target) => format!("{} {} 個檔案到「{}」", mode.verb(), files.len(), fileops::file_name(target)),
                None => format!("{} {} 個檔案：拖到資料夾上放開（按住 Ctrl 是複製，拖出視窗可放到檔案總管，Esc 取消）", mode.verb(), files.len()),
            };
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("drag_files")));
            let galley = painter.layout_no_wrap(text, FontId::proportional(14.0), Color32::WHITE);
            let rect = Rect::from_min_size(pointer + vec2(16.0, 12.0), galley.size()).expand(6.0);
            painter.rect_filled(rect, 4.0, Color32::from_black_alpha(220));
            painter.galley(rect.min + vec2(6.0, 6.0), galley, Color32::WHITE);
            ctx.set_cursor_icon(if self.drop_target.is_some() { egui::CursorIcon::Copy } else { egui::CursorIcon::NoDrop });
        }
        if !ctx.input(|i| i.pointer.primary_down()) {
            let files = self.drag_files.take().unwrap_or_default();
            if let Some(target) = self.drop_target.take() {
                if fileops::same_path(&target, &self.dir) && mode == Transfer::Move {
                    return;
                }
                self.run_transfer(ctx, mode, files, target);
            }
        }
    }

}

impl Drop for App {
    fn drop(&mut self) {
        // 視窗關了就用不到復原了，清掉這個視窗的備份。
        // 測試時同一個行程平行跑好幾個 App、共用這個資料夾，先結束的會刪掉別人的備份，所以不刪
        if !cfg!(test) {
            let _ = std::fs::remove_dir_all(fileops::backup_dir());
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(pos) = self.release_pointer.take() {
            raw_input.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: raw_input.modifiers,
            });
            raw_input.events.push(egui::Event::PointerGone);
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frame_no += 1;
        self.paste_key = crate::clipboard::take_paste_key();
        self.drain_loader(ctx);
        self.poll_clearing(ctx);
        self.poll_watcher(ctx);
        self.drop_target = None;

        // 把檔案或資料夾拖進視窗就開啟
        let dropped = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
        let own = dropped.as_ref().is_some_and(|p| self.own_drop.as_ref().is_some_and(|own| own.iter().any(|o| fileops::same_path(o, p))));
        if dropped.is_some() {
            self.own_drop = None;
        }
        if let Some(path) = dropped.filter(|_| !own) {
            if path.is_dir() || archive::is_archive(&path) {
                if self.mode == Mode::View {
                    self.leave_view(ctx);
                }
                self.load_dir(&path);
            } else {
                self.open_file(ctx, &path);
            }
        }

        // 刪除確認框開著時，這一格的 Enter／Esc 只給確認框用
        let confirming = self.confirm_delete.is_some();
        match self.mode {
            Mode::Manage => self.ui_manage(ctx),
            Mode::View => self.ui_view(ctx),
        }
        // 不管從哪條路離開檢視模式，都不能讓影片在背景繼續出聲
        if self.mode != Mode::View && self.player.is_some() {
            self.stop_video();
        }
        // 重複照片視窗要排在刪除確認框前面：確認框按 Esc 時，視窗還看得到確認框開著，不會跟著關掉
        self.ui_dupes(ctx);
        if confirming {
            self.ui_confirm_delete(ctx);
        }
        self.ui_transfer(ctx);
        self.ui_rename(ctx);
        self.ui_settings(ctx);
        self.ui_update(ctx);
        self.finish_drag(ctx);
        // 放開刪除鍵（或視窗失焦）才解除連發鎖；放在按鍵處理之後，同一格按下又放開也不會卡住，
        // 確認框開著、沒處理按鍵時放開也照樣解除
        if ctx.input(|i| {
            i.events.iter().any(|e| {
                matches!(e, egui::Event::Key { key: Key::Delete, pressed: false, .. } | egui::Event::WindowFocused(false))
            })
        }) {
            self.delete_held = false;
        }

        let title = match self.mode {
            Mode::View => match self.files.get(self.view_idx) {
                Some(file) => format!("{} - {}", file.name, crate::APP_TITLE),
                None => crate::APP_TITLE.to_owned(),
            },
            Mode::Manage => format!("{} - {}", self.dir.display(), crate::APP_TITLE),
        };
        if title != self.last_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.last_title = title;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, size: u64, mtime: i64, rating: u8) -> FileEntry {
        FileEntry { path: PathBuf::from(name), name: name.to_owned(), size, mtime, rating, taken: None, taken_known: false }
    }

    fn names(list: &[FileEntry]) -> Vec<&str> {
        list.iter().map(|f| f.name.as_str()).collect()
    }

    #[test]
    fn 永久刪除直接移除檔案與整個資料夾() {
        let root = std::env::temp_dir().join(format!("hosee_rm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("子資料夾");
        std::fs::create_dir_all(dir.join("更深")).unwrap();
        std::fs::write(dir.join("更深").join("a.jpg"), b"x").unwrap();
        let file = root.join("b.jpg");
        std::fs::write(&file, b"y").unwrap();
        remove_paths(&[file.clone(), dir.clone()], Removal::Permanent).unwrap();
        assert!(!file.exists() && !dir.exists());
        // 已經不存在的路徑要回報失敗，不能默默當成功
        assert!(remove_paths(&[file], Removal::Permanent).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 自然排序把數字當數值比() {
        let mut v = vec!["img10.jpg", "img2.jpg", "IMG1.jpg", "img02.jpg", "a.png", "img.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a.png", "img.jpg", "IMG1.jpg", "img02.jpg", "img2.jpg", "img10.jpg"]);
        assert_eq!(natural_cmp("照片9", "照片10"), Ordering::Less);
        assert_eq!(natural_cmp("a", "a"), Ordering::Equal);
    }

    #[test]
    fn 排序與評等篩選() {
        let all = vec![entry("b.png", 30, 100, 0), entry("a.jpg", 10, 300, 5), entry("c.jpg", 20, 200, 3)];
        assert_eq!(names(&sort_filter(&all, SortKey::Name, false, 0)), ["a.jpg", "b.png", "c.jpg"]);
        assert_eq!(names(&sort_filter(&all, SortKey::Name, true, 0)), ["c.jpg", "b.png", "a.jpg"]);
        assert_eq!(names(&sort_filter(&all, SortKey::Size, false, 0)), ["a.jpg", "c.jpg", "b.png"]);
        assert_eq!(names(&sort_filter(&all, SortKey::Date, false, 0)), ["b.png", "c.jpg", "a.jpg"]);
        assert_eq!(names(&sort_filter(&all, SortKey::Type, false, 0)), ["a.jpg", "c.jpg", "b.png"]);
        assert_eq!(names(&sort_filter(&all, SortKey::Name, false, 3)), ["a.jpg", "c.jpg"]);
        assert!(sort_filter(&all, SortKey::Name, false, 6).is_empty());
    }

    #[test]
    fn 選取框換成像素時四捨五入並夾在影像內() {
        let rect = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
        assert_eq!(crop_pixels(rect(10.4, 20.6, 50.5, 40.2), (100, 50)), (10, 21, 41, 19));
        // 拖出影像外的部分不算
        assert_eq!(crop_pixels(rect(-30.0, -5.0, 500.0, 80.0), (100, 50)), (0, 0, 100, 50));
        // 沒有面積的選取寬高是 0，由呼叫端擋掉
        assert_eq!(crop_pixels(rect(7.0, 7.0, 7.2, 30.0), (100, 50)), (7, 7, 0, 23));
    }

    #[test]
    fn 框選碰到的格子都算_超出範圍的不算() {
        let layout = GridLayout::new(7, 3, vec2(100.0, 100.0), &[]);
        let hits = |a: (f32, f32), b: (f32, f32)| layout.marquee(pos2(a.0, a.1), pos2(b.0, b.1)).into_iter().collect::<Vec<_>>();
        assert_eq!(hits((50.0, 50.0), (150.0, 150.0)), [0, 1, 3, 4]);
        // 反方向拖結果一樣
        assert_eq!(hits((150.0, 150.0), (50.0, 50.0)), [0, 1, 3, 4]);
        // 最後一列沒填滿的空位、右邊的留白都不算
        assert_eq!(hits((110.0, 210.0), (290.0, 290.0)), Vec::<usize>::new());
        assert_eq!(hits((350.0, 10.0), (400.0, 20.0)), Vec::<usize>::new());
        // 拖到內容外面只算到邊界
        assert_eq!(hits((-50.0, 120.0), (900.0, 9000.0)), [3, 4, 5, 6]);
    }

    #[test]
    fn 分組版面_每組從新的一列開始_有標題列() {
        // 2 個資料夾＋兩組檔案（3 張、2 張），每列 2 格
        let blocks = vec![(2, "A".to_owned()), (5, "B".to_owned())];
        let layout = GridLayout::new(7, 2, vec2(100.0, 100.0), &blocks);
        let kinds: Vec<String> = layout
            .rows
            .iter()
            .map(|r| match &r.kind {
                RowKind::Header(l) => l.clone(),
                RowKind::Cells { start, len } => format!("{start}+{len}"),
            })
            .collect();
        assert_eq!(kinds, ["0+2", "A", "2+2", "4+1", "B", "5+2"]);
        assert_eq!(layout.height(), 4.0 * 100.0 + 2.0 * HEADER_HEIGHT);
        assert_eq!(layout.cell_rect(4).unwrap().min, pos2(0.0, 200.0 + HEADER_HEIGHT));
        assert_eq!(layout.cell_rect(6).unwrap().min, pos2(100.0, 300.0 + 2.0 * HEADER_HEIGHT));
        assert_eq!(layout.cell_rect(7), None);
        // 點到標題列不算任何一格
        assert_eq!(layout.hit(pos2(50.0, 110.0)), None);
        assert_eq!(layout.hit(pos2(150.0, 100.0 + HEADER_HEIGHT + 5.0)), Some(3));
        // 第二組只有 1 格的那列，右半邊是空的
        assert_eq!(layout.hit(pos2(150.0, 200.0 + HEADER_HEIGHT + 5.0)), None);
        // 上下移動跳過標題、盡量留在同一欄
        assert_eq!(layout.step_rows(1, 1), 3);
        assert_eq!(layout.step_rows(3, 1), 4);
        assert_eq!(layout.step_rows(4, 1), 5);
        assert_eq!(layout.step_rows(6, -1), 4);
        assert_eq!(layout.step_rows(6, -10), 1);
        assert_eq!(layout.step_rows(0, 10), 5);
        // 框選跨過標題
        let picked: Vec<usize> = layout.marquee(pos2(10.0, 50.0), pos2(10.0, 250.0)).into_iter().collect();
        assert_eq!(picked, [0, 2, 4]);
        let picked: Vec<usize> = layout.marquee(pos2(10.0, 50.0), pos2(10.0, 120.0)).into_iter().collect();
        assert_eq!(picked, [0]);
    }

    #[test]
    fn 依日期分組的標題() {
        let day = 86_400;
        let mut files = vec![entry("a", 1, 0, 0), entry("b", 1, 0, 0), entry("c", 1, 0, 0)];
        files[0].taken = Some(19_000 * day + 10);
        files[1].taken = Some(19_000 * day + 500);
        files[2].taken = Some(19_001 * day);
        let blocks = date_blocks(&files, SortKey::Taken, 4);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].0, 4);
        assert_eq!(blocks[1].0, 6);
        assert!(blocks[0].1.starts_with("2022-01-08（星期六）"), "{}", blocks[0].1);
        assert!(blocks[0].1.ends_with("2 張"));
        assert!(blocks[1].1.ends_with("1 張"));
    }

    #[test]
    fn 依拍攝日期排序_沒有exif的用修改時間() {
        let mut all = vec![entry("x", 1, 5_000, 0), entry("y", 1, 0, 0), entry("z", 1, 0, 0)];
        all[1].taken = Some(loader::local_secs(9_000));
        all[2].taken = Some(loader::local_secs(1_000));
        assert_eq!(names(&sort_filter(&all, SortKey::Taken, false, 0)), ["z", "x", "y"]);
    }

    #[test]
    fn 檔案大小格式() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }
}

/// 介面測試：用 egui_kittest 在背景跑整個 App，以虛擬的滑鼠、鍵盤操作。
/// 設定 `HOSEE_GUI_SHOTS=<資料夾>` 會把每個步驟的畫面存成 PNG，方便人工檢查。
#[cfg(test)]
mod gui_tests {
    use super::*;
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;

    fn sample_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hosee-gui-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("子資料夾")).unwrap();
        // 三張不同拍攝日期的 JPEG（帶 EXIF），其中第三張是第一張的縮小版
        let make = |name: &str, seed: u32, taken: &str, scale: u32| {
            let (w, h) = (480 / scale, 320 / scale);
            let img = image::RgbImage::from_fn(w, h, |x, y| {
                let (x, y) = (x * scale, y * scale);
                image::Rgb([((x * (2 + seed)) % 256) as u8, ((y * (3 + seed * 7)) % 256) as u8, ((x + y) % 256) as u8])
            });
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90).encode_image(&img).unwrap();
            let tiff = exif_with_date(taken);
            std::fs::write(dir.join(name), crate::exifedit::jpeg_set_exif(&jpeg, &tiff).unwrap()).unwrap();
        };
        make("a.jpg", 1, "2024:05:01 10:00:00", 1);
        make("b.jpg", 5, "2024:05:03 09:00:00", 1);
        make("a_small.jpg", 1, "2024:05:01 10:00:05", 2);
        // 動畫
        {
            let mut enc = image::codecs::gif::GifEncoder::new(std::fs::File::create(dir.join("anim.gif")).unwrap());
            for i in 0..4u8 {
                let frame = image::RgbaImage::from_pixel(64, 48, image::Rgba([i * 60, 120, 200, 255]));
                enc.encode_frame(image::Frame::from_parts(frame, 0, 0, image::Delay::from_numer_denom_ms(100, 1))).unwrap();
            }
        }
        // 壓縮檔
        {
            use std::io::Write;
            let mut zip = zip::ZipWriter::new(std::fs::File::create(dir.join("book.cbz")).unwrap());
            for n in 1..=2 {
                let mut png = Vec::new();
                image::RgbImage::from_pixel(100, 140, image::Rgb([n * 90, 40, 40])).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
                zip.start_file(format!("{n}.png"), zip::write::SimpleFileOptions::default()).unwrap();
                zip.write_all(&png).unwrap();
            }
            zip.finish().unwrap();
        }
        dir
    }

    /// 只有拍攝時間（DateTimeOriginal 放在 Exif IFD）的 EXIF。
    fn exif_with_date(taken: &str) -> Vec<u8> {
        let mut t = b"II*\0".to_vec();
        t.extend_from_slice(&8u32.to_le_bytes());
        // IFD0：一個項目，ExifIFDPointer → 26
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&0x8769u16.to_le_bytes());
        t.extend_from_slice(&4u16.to_le_bytes());
        t.extend_from_slice(&1u32.to_le_bytes());
        t.extend_from_slice(&26u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        // Exif IFD：DateTimeOriginal ASCII 20 個字，資料在 44
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&0x9003u16.to_le_bytes());
        t.extend_from_slice(&2u16.to_le_bytes());
        t.extend_from_slice(&20u32.to_le_bytes());
        t.extend_from_slice(&44u32.to_le_bytes());
        t.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(t.len(), 44);
        t.extend_from_slice(taken.as_bytes());
        t.push(0);
        t
    }

    fn harness(dir: &Path, tag: &str) -> Harness<'static, App> {
        let db = std::env::temp_dir().join(format!("hosee-gui-db-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db);
        let catalog = Arc::new(Catalog::open(&db.join("catalog.db")).unwrap());
        let start = dir.to_path_buf();
        Harness::builder().with_size(vec2(1360.0, 860.0)).build_eframe(move |cc| App::new(cc, catalog, Some(start)))
    }

    fn wait(h: &mut Harness<'_, App>, what: &str, cond: impl Fn(&App) -> bool) {
        for _ in 0..600 {
            h.step();
            if cond(h.state()) {
                h.step();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("等不到：{what}");
    }

    fn shot(h: &mut Harness<'_, App>, name: &str) {
        let Some(dir) = std::env::var_os("HOSEE_GUI_SHOTS") else { return };
        h.step();
        let img = h.render().expect("畫面輸出失敗");
        std::fs::create_dir_all(&dir).unwrap();
        img.save(PathBuf::from(dir).join(format!("{name}.png"))).unwrap();
    }

    fn thumbs_ready(app: &App) -> bool {
        app.files.iter().all(|f| app.thumbs.get(&f.path).is_some_and(|s| s.tex.is_some() || s.failed))
    }

    fn index_of(app: &App, name: &str) -> usize {
        app.subdirs.len() + app.files.iter().position(|f| f.name == name).unwrap_or_else(|| panic!("找不到 {name}"))
    }

    /// 格子中心的畫面座標。
    fn cell_center(app: &App, index: usize) -> Pos2 {
        let r = app.layout.cell_rect(index).unwrap();
        app.grid_rect.min + r.center().to_vec2() - vec2(0.0, app.grid_offset)
    }

    fn pointer(h: &mut Harness<'_, App>, events: Vec<egui::Event>) {
        for e in events {
            h.input_mut().events.push(e);
            h.step();
        }
    }

    fn button(pos: Pos2, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers }
    }

    fn click(h: &mut Harness<'_, App>, pos: Pos2) {
        pointer(h, vec![egui::Event::PointerMoved(pos), button(pos, true, Default::default()), button(pos, false, Default::default())]);
    }

    #[test]
    fn 更新視窗() {
        use crate::update::{Release, State};
        let dir = sample_dir("update");
        let mut h = harness(&dir, "update");
        h.step();
        let release = Release {
            version: "9.9.9".into(),
            notes: "測試用的版本說明".into(),
            page_url: String::new(),
            asset_name: "hosee-9.9.9-windows-x64.exe".into(),
            download_url: String::new(),
            size: 1024,
            sha256: String::new(),
        };

        // 啟動時自動檢查到新版：跳出視窗
        h.state_mut().update_silent = true;
        h.state().updater.set_for_test(State::Available(release.clone()));
        h.run_steps(3);
        assert!(h.state().update_window);
        h.get_by_label("發現新版 v9.9.9");
        h.get_by_label("測試用的版本說明");
        shot(&mut h, "20_發現新版");

        // 略過這個版本：記下來、關掉視窗
        h.get_by_label("略過這個版本").click();
        h.run_steps(3);
        assert!(!h.state().update_window);
        assert_eq!(h.state().catalog.get_config("update_skip").as_deref(), Some("9.9.9"));
        assert_eq!(h.state().updater.state(), State::Idle);

        // 再次自動檢查到同一版：不再跳出來
        h.state_mut().update_silent = true;
        h.state().updater.set_for_test(State::Available(release));
        h.run_steps(3);
        assert!(!h.state().update_window);
        assert!(!h.state().update_silent);

        // 自動檢查失敗或已是最新：安靜結束
        h.state_mut().update_silent = true;
        h.state().updater.set_for_test(State::Failed("連不上".into()));
        h.run_steps(3);
        assert!(!h.state().update_window);

        // 手動檢查已是最新：要告訴使用者
        h.state_mut().update_window = true;
        h.state().updater.set_for_test(State::UpToDate);
        h.run_steps(3);
        h.get_by_label(&format!("目前的 v{} 已是最新版本。", crate::update::CURRENT_VERSION));
        h.get_by_label("關閉").click();
        h.run_steps(3);
        assert!(!h.state().update_window);
    }

    #[cfg(windows)]
    #[test]
    fn 播放影片() {
        let dir = sample_dir("video");
        // 檔名故意帶 # 和 %：播放器吃網址，這些字元不能被誤解
        let clip = dir.join("clip #1 50%.mp4");
        crate::video::write_test_video(&clip, 320, 180, 2).unwrap();
        let mut h = harness(&dir, "video");
        wait(&mut h, "縮圖", thumbs_ready);
        assert!(h.state().files.iter().any(|f| f.path == clip), "影片要列在縮圖格");
        assert!(h.state().thumbs.get(&clip).is_some_and(|s| s.tex.is_some()), "影片要有縮圖");
        // 縮圖畫出來之後會查長度，顯示在右下角
        wait(&mut h, "影片長度", |app| app.durations.get(&clip).is_some_and(|d| d.is_some()));
        shot(&mut h, "30_影片縮圖");

        // 開檢視：自動播放，畫面換成播放器解出的那一格
        let idx = h.state().files.iter().position(|f| f.path == clip).unwrap();
        let ctx = h.ctx.clone();
        h.state_mut().show_image(&ctx, idx);
        wait(&mut h, "開始播放", |app| {
            app.video_tex.is_some() && app.video_player().is_some_and(|p| { let s = p.status(); s.has_video && !s.paused })
        });
        assert_eq!(h.state().video_player().unwrap().status().size, (320, 180));
        h.get_by_label("⏸");
        shot(&mut h, "31_影片播放中");

        // 空白鍵暫停（不是換下一張）
        h.press_key(Key::Space);
        wait(&mut h, "暫停", |app| app.video_player().is_some_and(|p| p.status().paused));
        assert_eq!(h.state().files[h.state().view_idx].path, clip);
        h.get_by_label("▶");

        // 跳到 1 秒處
        h.state().video_player().unwrap().seek(1.0);
        wait(&mut h, "跳到 1 秒", |app| app.video_player().is_some_and(|p| (p.status().position - 1.0).abs() < 0.2));
        shot(&mut h, "32_影片暫停");

        // 音量與靜音記在設定裡
        h.press_key(Key::ArrowDown);
        h.press_key(Key::M);
        h.run_steps(2);
        assert_eq!(h.state().catalog.get_config("video_volume").as_deref(), Some("0.90"));
        assert_eq!(h.state().catalog.get_config("video_muted").as_deref(), Some("1"));

        // 影片不能存回旋轉
        h.press_key(Key::R);
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::S);
        h.run_steps(2);
        assert!(h.state().status.contains("不能存回"), "{}", h.state().status);

        // ← 換到上一張：播放器跟著關掉
        h.press_key(Key::ArrowLeft);
        h.run_steps(2);
        assert_ne!(h.state().files[h.state().view_idx].path, clip);
        assert!(h.state().player.is_none() && h.state().video_tex.is_none());

        // 回到影片再按 Esc 離開檢視：同樣要停止播放
        h.press_key(Key::ArrowRight);
        wait(&mut h, "重新播放", |app| app.player.is_some());
        h.press_key(Key::Escape);
        h.run_steps(2);
        assert!(h.state().mode == Mode::Manage && h.state().player.is_none());

        // 播放中直接刪除：要先放開檔案，不能因為共用違規刪不掉
        let idx = h.state().files.iter().position(|f| f.path == clip).unwrap();
        h.state_mut().show_image(&ctx, idx);
        wait(&mut h, "再次播放", |app| app.video_player().is_some_and(|p| p.status().has_video));
        h.state_mut().delete_file(&ctx, clip.clone(), Removal::Permanent);
        h.run_steps(2);
        assert!(!clip.exists(), "播放中的影片要刪得掉：{}", h.state().status);
    }

    /// 手動檢查：`HOSEE_VIDEO_DIR=<影片資料夾> HOSEE_GUI_SHOTS=<截圖資料夾> cargo test --release 手動播放 -- --ignored`，
    /// 逐一播放資料夾裡的影片，各存一張播放中的畫面（看方向、顏色、錯誤訊息）。
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn 手動播放() {
        let dir = PathBuf::from(std::env::var_os("HOSEE_VIDEO_DIR").expect("要設定 HOSEE_VIDEO_DIR"));
        let mut h = harness(&dir, "manual-video");
        h.run_steps(3);
        let videos: Vec<(usize, String)> =
            h.state().files.iter().enumerate().filter(|(_, f)| decode::is_video(&f.path)).map(|(i, f)| (i, f.name.clone())).collect();
        for (idx, name) in videos {
            let ctx = h.ctx.clone();
            h.state_mut().show_image(&ctx, idx);
            wait(&mut h, &name, |app| {
                app.video_player().is_some_and(|p| { let s = p.status(); s.error.is_some() || (app.video_tex.is_some() && s.position > 0.5) })
            });
            let status = h.state().video_player().unwrap().status();
            println!("{name}: 尺寸 {:?} 長度 {:.1}s 錯誤 {:?}", status.size, status.duration, status.error);
            shot(&mut h, &format!("manual_{name}"));
        }
    }

    #[test]
    fn 設定視窗() {
        let dir = sample_dir("settings");
        let mut h = harness(&dir, "settings");
        h.step();

        // Ctrl+, 打開設定，預設在「一般」分頁
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Comma);
        h.run_steps(3);
        assert!(h.state().settings.is_some());
        h.get_by_label("啟動時自動檢查更新").click();
        h.run_steps(2);
        assert_eq!(h.state().catalog.get_config("auto_update").as_deref(), Some("0"));
        shot(&mut h, "30_設定_一般");

        // 檔案關聯分頁：列出各組副檔名（只看畫面，不按套用，免得動到真正的登錄）
        h.get_by_label("檔案關聯").click();
        h.run_steps(3);
        h.get_by_label("常用影像");
        h.get_by_label(".heic");
        h.get_by_label("設為預設程式…");
        shot(&mut h, "31_設定_檔案關聯");

        // 快取分頁：清除縮圖快取
        wait(&mut h, "縮圖建好", thumbs_ready);
        h.get_by_label("快取").click();
        h.run_steps(3);
        h.state_mut().select_one(Some(2));
        h.get_by_label("清除縮圖快取").click();
        wait(&mut h, "清除完成", |app| app.thumb_clearing.is_none() && app.settings.as_ref().is_some_and(|w| w.message.is_some()));
        h.run_steps(2);
        // 清完縮圖馬上重建，選取不動
        h.get_by_label("已清除縮圖快取。");
        assert_eq!(h.state().sel, Some(2));
        wait(&mut h, "縮圖重建", thumbs_ready);
        shot(&mut h, "32_設定_快取");

        // 清除途中關掉設定視窗：結果照樣收到，顯示在狀態列
        h.get_by_label("清除縮圖快取").click();
        h.run_steps(1);
        assert!(h.state().thumb_clearing.is_some());
        h.press_key(Key::Escape);
        h.run_steps(1);
        assert!(h.state().settings.is_none());
        wait(&mut h, "清除完成", |app| app.thumb_clearing.is_none());
        assert_eq!(h.state().status, "已清除縮圖快取。");
        wait(&mut h, "縮圖重建", thumbs_ready);

        // 其他對話框開著時，選單的「設定…」不能按
        h.press_key(Key::F2);
        h.run_steps(3);
        assert!(h.state().rename.is_some());
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Comma);
        h.run_steps(3);
        assert!(h.state().settings.is_none(), "改名框開著時快捷鍵不開設定");
        h.press_key(Key::Escape);
        h.run_steps(3);

        // 一般分頁打開排序下拉選單，Esc 只關選單
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Comma);
        h.run_steps(3);
        let ctx = h.ctx.clone();
        ctx.memory_mut(|m| m.open_popup(egui::Id::new("測試用的下拉選單")));
        h.press_key(Key::Escape);
        h.step();
        assert!(h.state().settings.is_some(), "Esc 關下拉選單時設定視窗要留著");
        ctx.memory_mut(|m| m.close_popup());

        // Esc 關閉
        h.press_key(Key::Escape);
        h.run_steps(3);
        assert!(h.state().settings.is_none());
    }

    #[test]
    fn 介面操作整套流程() {
        let dir = sample_dir("flow");
        let mut h = harness(&dir, "flow");
        wait(&mut h, "縮圖", thumbs_ready);
        assert_eq!(h.state().subdirs.len(), 2, "子資料夾和壓縮檔都算資料夾格");
        assert_eq!(h.state().files.len(), 4);
        shot(&mut h, "01_管理模式");

        // ── 依拍攝日期分組 ──
        h.state_mut().sort = SortKey::Taken;
        h.state_mut().group_by_date = true;
        h.state_mut().resort();
        h.step();
        let names: Vec<&str> = h.state().files.iter().map(|f| f.name.as_str()).collect();
        // 沒有 EXIF 的 GIF 用修改時間（今天），排在最後
        assert_eq!(names, ["a.jpg", "a_small.jpg", "b.jpg", "anim.gif"]);
        let headers = h.state().layout.rows.iter().filter(|r| matches!(r.kind, RowKind::Header(_))).count();
        assert_eq!(headers, 3);
        shot(&mut h, "02_依日期分組");

        // ── 點選、F2 改名、Ctrl+Z 復原 ──
        let a = index_of(h.state(), "a.jpg");
        let pos = cell_center(h.state(), a);
        click(&mut h, pos);
        assert_eq!(h.state().sel, Some(a));
        h.press_key(Key::F2);
        h.step();
        assert!(h.state().rename.is_some());
        shot(&mut h, "03_改名對話框");
        // 一打開就選取主檔名，直接打字取代
        h.input_mut().events.push(egui::Event::Text("改過".to_owned()));
        h.step();
        assert_eq!(h.state().rename.as_ref().unwrap().text, "改過.jpg");
        h.press_key(Key::Enter);
        h.step();
        assert!(h.state().rename.is_none());
        assert!(dir.join("改過.jpg").exists() && !dir.join("a.jpg").exists());
        assert_eq!(h.state().selected_file().map(|f| f.name.as_str()), Some("改過.jpg"), "選取跟著新檔名");
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        assert!(dir.join("a.jpg").exists() && !dir.join("改過.jpg").exists(), "{}", h.state().status);

        // ── 多選後批次改名 ──
        h.press_key_modifiers(egui::Modifiers::COMMAND, Key::A);
        h.step();
        h.press_key(Key::F2);
        h.step();
        h.state_mut().rename.as_mut().unwrap().text = "旅行_{n}".to_owned();
        h.step();
        shot(&mut h, "04_批次改名");
        h.press_key(Key::Escape);
        h.step();
        assert!(h.state().rename.is_none(), "Esc 取消");
        assert!(dir.join("a.jpg").exists());

        // ── 拖曳選取的檔案到「子資料夾」格：移動；Ctrl+Z 搬回來 ──
        let b = index_of(h.state(), "b.jpg");
        let pos = cell_center(h.state(), b);
        click(&mut h, pos);
        let folder = h.state().subdirs.iter().position(|d| d.ends_with("子資料夾")).unwrap();
        let target = cell_center(h.state(), folder);
        let none = egui::Modifiers::default();
        let mut events = vec![egui::Event::PointerMoved(pos), button(pos, true, none)];
        for i in 1..=12 {
            events.push(egui::Event::PointerMoved(pos + (target - pos) * (i as f32 / 12.0)));
        }
        pointer(&mut h, events);
        assert!(h.state().drag_files.is_some(), "從選取的檔案開始拖是搬檔案，不是框選");
        assert_eq!(h.state().drop_target.as_deref(), Some(dir.join("子資料夾").as_path()));
        shot(&mut h, "05_拖到資料夾");
        pointer(&mut h, vec![button(target, false, none)]);
        assert!(dir.join("子資料夾").join("b.jpg").exists() && !dir.join("b.jpg").exists(), "{}", h.state().status);
        assert!(!h.state().files.iter().any(|f| f.name == "b.jpg"));
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        assert!(dir.join("b.jpg").exists(), "{}", h.state().status);

        // ── 外部新增檔案：自動重新整理 ──
        std::fs::copy(dir.join("a.jpg"), dir.join("外部新增.jpg")).unwrap();
        wait(&mut h, "自動重新整理", |app| app.files.iter().any(|f| f.name == "外部新增.jpg"));
        // 沒變的檔案縮圖要留著，不能整片重新載入
        let missing: Vec<&str> = h.state().files.iter().filter(|f| f.name != "外部新增.jpg" && h.state().thumbs.get(&f.path).is_none_or(|s| s.tex.is_none())).map(|f| f.name.as_str()).collect();
        assert!(missing.is_empty(), "自動更新後縮圖不見了：{missing:?}");

        // ── Alt+C 複製到資料夾 ──
        let a = index_of(h.state(), "a.jpg");
        let pos = cell_center(h.state(), a);
        click(&mut h, pos);
        h.press_key_modifiers(egui::Modifiers::ALT, Key::C);
        h.step();
        assert!(h.state().transfer.is_some());
        h.state_mut().transfer.as_mut().unwrap().2 = dir.join("子資料夾").to_string_lossy().into_owned();
        h.step();
        shot(&mut h, "06_複製到資料夾");
        h.get_by_label("複製").click();
        h.step();
        h.step();
        assert!(h.state().transfer.is_none());
        assert!(dir.join("子資料夾").join("a.jpg").exists() && dir.join("a.jpg").exists());
        assert_eq!(h.state().recent_dests.first().map(PathBuf::as_path), Some(dir.join("子資料夾").as_path()));

        // ── 檢視模式：動畫、旋轉存回 ──
        let gif = index_of(h.state(), "anim.gif");
        let ctx = h.ctx.clone();
        h.state_mut().show_image(&ctx, gif - 2);
        wait(&mut h, "動畫解碼", |app| matches!(app.fulls.get(&app.files[app.view_idx].path), Some(FullSlot::Ready { frames, .. }) if frames.len() == 4));
        shot(&mut h, "07_動畫");
        let a = index_of(h.state(), "a.jpg") - 2;
        h.state_mut().show_image(&ctx, a);
        wait(&mut h, "全圖", |app| matches!(app.fulls.get(&app.files[app.view_idx].path), Some(FullSlot::Ready { .. })));
        h.press_key(Key::R);
        h.step();
        shot(&mut h, "08_旋轉後");
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::S);
        h.step();
        assert_eq!(h.state().rotation, 0, "{}", h.state().status);
        let bytes = std::fs::read(dir.join("a.jpg")).unwrap();
        assert_eq!(crate::exifedit::jpeg_exif(&bytes).and_then(crate::exifedit::orientation), Some(6));
        wait(&mut h, "重新解碼", |app| matches!(app.fulls.get(&app.files[app.view_idx].path), Some(FullSlot::Ready { orig: (320, 480), .. })));
        shot(&mut h, "09_存回之後");
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        let bytes = std::fs::read(dir.join("a.jpg")).unwrap();
        assert_eq!(crate::exifedit::jpeg_exif(&bytes).and_then(crate::exifedit::orientation), None, "復原成原檔");
        h.press_key(Key::Escape);
        h.step();

        // ── Delete 後 Ctrl+Z 從資源回收筒還原 ──
        let extra = index_of(h.state(), "外部新增.jpg");
        let pos = cell_center(h.state(), extra);
        click(&mut h, pos);
        h.press_key(Key::Delete);
        h.step();
        assert!(h.state().confirm_delete.is_none(), "Delete 直接進資源回收筒，不確認");
        assert!(!dir.join("外部新增.jpg").exists());
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        assert!(dir.join("外部新增.jpg").exists(), "{}", h.state().status);

        // ── 刪資料夾進資源回收筒，Ctrl+Z 連內容一起還原 ──
        std::fs::create_dir(dir.join("待刪資料夾")).unwrap();
        std::fs::write(dir.join("待刪資料夾").join("x.txt"), b"x").unwrap();
        wait(&mut h, "看到新資料夾", |app| app.subdirs.iter().any(|d| d.ends_with("待刪資料夾")));
        let folder = h.state().subdirs.iter().position(|d| d.ends_with("待刪資料夾")).unwrap();
        let pos = cell_center(h.state(), folder);
        click(&mut h, pos);
        h.press_key(Key::Delete);
        h.step();
        assert!(!dir.join("待刪資料夾").exists(), "{}", h.state().status);
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        assert!(dir.join("待刪資料夾").join("x.txt").exists(), "{}", h.state().status);

        // ── Shift+Delete 永久刪除：確認後刪掉，不留復原紀錄 ──
        wait(&mut h, "資料夾回來", |app| app.subdirs.iter().any(|d| d.ends_with("待刪資料夾")));
        let undo_before = h.state().undo.len();
        let folder = h.state().subdirs.iter().position(|d| d.ends_with("待刪資料夾")).unwrap();
        let pos = cell_center(h.state(), folder);
        click(&mut h, pos);
        h.press_key_modifiers(egui::Modifiers::SHIFT, Key::Delete);
        h.step();
        assert!(h.state().confirm_delete.is_some(), "Shift+Delete 要確認");
        h.press_key(Key::Enter);
        h.step();
        assert!(!dir.join("待刪資料夾").exists(), "{}", h.state().status);
        assert_eq!(h.state().undo.len(), undo_before, "永久刪除不能復原，不留紀錄");

        // ── 找重複照片 ──
        h.state_mut().open_dupes();
        wait(&mut h, "比對完成", |app| app.dupes.as_ref().is_some_and(|d| d.scan.is_none()));
        let groups = h.state().dupes.as_ref().unwrap().groups.clone();
        let names: Vec<Vec<String>> = groups
            .iter()
            .map(|g| g.iter().map(|&i| fileops::file_name(&h.state().dupes.as_ref().unwrap().hashes[i].0)).collect())
            .collect();
        assert!(names.iter().any(|g| g.contains(&"a_small.jpg".to_owned()) && g.contains(&"外部新增.jpg".to_owned())), "{names:?}");
        assert!(!names.iter().flatten().any(|n| n == "b.jpg"), "{names:?}");
        for _ in 0..10 {
            h.step();
        }
        shot(&mut h, "10_重複照片");
        h.press_key(Key::Escape);
        h.step();
        assert!(h.state().dupes.is_none());

        // ── 進入壓縮檔 ──
        let book = h.state().subdirs.iter().position(|d| d.ends_with("book.cbz")).unwrap();
        let ctx = h.ctx.clone();
        h.state_mut().activate(&ctx, book);
        wait(&mut h, "壓縮檔縮圖", |app| app.files.len() == 2 && thumbs_ready(app));
        assert!(h.state().in_archive());
        shot(&mut h, "11_壓縮檔內");
        h.press_key(Key::F2);
        h.step();
        assert!(h.state().rename.is_none(), "壓縮檔內不能改名");
        h.press_key(Key::Backspace);
        h.step();
        assert_eq!(h.state().dir, dir);

        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn 復原失敗_第一次保留_第二次略過_不亂序() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = sample_dir("undofail");
        let mut h = harness(&dir, "undofail");
        wait(&mut h, "縮圖", thumbs_ready);
        // 先改名 a.jpg → c.jpg，再旋轉存回 c.jpg
        let a = index_of(h.state(), "a.jpg");
        let pos = cell_center(h.state(), a);
        click(&mut h, pos);
        h.press_key(Key::F2);
        h.step();
        h.state_mut().rename.as_mut().unwrap().text = "c.jpg".to_owned();
        h.press_key(Key::Enter);
        h.step();
        assert!(dir.join("c.jpg").exists());
        let c = index_of(h.state(), "c.jpg") - h.state().subdirs.len();
        let ctx = h.ctx.clone();
        h.state_mut().show_image(&ctx, c);
        wait(&mut h, "全圖", |app| matches!(app.fulls.get(&app.files[app.view_idx].path), Some(FullSlot::Ready { .. })));
        h.press_key(Key::R);
        h.step();
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::S);
        h.step();
        assert_eq!(h.state().undo.len(), 2, "{}", h.state().status);
        // 鎖住 c.jpg（不讓別人寫），復原旋轉會失敗
        // 存回後背景還在重建縮圖、開著這個檔案，等它讀完再鎖
        let lock = (0..300)
            .find_map(|_| {
                h.step();
                std::thread::sleep(Duration::from_millis(20));
                std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join("c.jpg")).ok()
            })
            .expect("鎖不到 c.jpg");
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        assert_eq!(h.state().undo.len(), 2, "第一次失敗留在最上面：{}", h.state().status);
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        assert_eq!(h.state().undo.len(), 1, "第二次失敗就略過：{}", h.state().status);
        assert!(dir.join("c.jpg").exists() && !dir.join("a.jpg").exists(), "略過時不能順便動到更早的操作");
        drop(lock);
        // 再按一次才復原改名
        h.press_key_modifiers(egui::Modifiers::CTRL, Key::Z);
        h.step();
        assert!(dir.join("a.jpg").exists() && !dir.join("c.jpg").exists(), "{}", h.state().status);
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 手動（會蓋掉剪貼簿）：`cargo test gui_tests::手動 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn 手動_ctrl_c_複製檔案() {
        let dir = sample_dir("clip");
        let mut h = harness(&dir, "clip");
        wait(&mut h, "縮圖", thumbs_ready);
        let a = index_of(h.state(), "a.jpg");
        let pos = cell_center(h.state(), a);
        click(&mut h, pos);
        h.input_mut().modifiers = egui::Modifiers::CTRL;
        h.input_mut().events.push(egui::Event::Copy);
        h.step();
        println!("status: {}", h.state().status);
        match crate::clipboard::get() {
            Ok(crate::clipboard::Content::Files { paths, .. }) => println!("clipboard files {paths:?}"),
            Ok(_) => println!("clipboard: other"),
            Err(e) => println!("err {e:#}"),
        }
        // Ctrl+V 貼上檔案：複製出一份 a (2).jpg
        crate::clipboard::request_paste();
        h.step();
        h.step();
        println!("paste files: {} / exists {}", h.state().status, dir.join("a (2).jpg").exists());
        // 檢視模式 Ctrl+C 複製影像，再回管理模式 Ctrl+V 存成 PNG
        let idx = index_of(h.state(), "b.jpg") - h.state().subdirs.len();
        let ctx = h.ctx.clone();
        h.state_mut().show_image(&ctx, idx);
        h.step();
        h.input_mut().events.push(egui::Event::Copy);
        h.step();
        println!("copy image: {}", h.state().status);
        h.press_key(Key::Escape);
        h.step();
        crate::clipboard::request_paste();
        h.step();
        h.step();
        let pasted: Vec<String> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("貼上_")).collect();
        println!("paste image: {} / {pasted:?}", h.state().status);
    }
}
