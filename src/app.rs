//! 介面：管理模式（資料夾樹＋縮圖格＋屬性）與檢視模式（單張、縮放、前後翻）。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontId, Key, Rect, RichText, Sense, TextureHandle, TextureOptions, Vec2,
};

use crate::catalog::Catalog;
use crate::loader::{mtime_secs, Loaded, Loader, Tier};
use crate::{decode, meta};

/// 縮圖貼圖佔用的記憶體上限，超過就丟掉最久沒畫到的。
/// 用位元組算而不是張數：縮圖最大到 1024px，一張就可能 4 MB。
const MAX_THUMB_BYTES: usize = 768 * 1024 * 1024;
/// 預讀順序：目前這張、下一張、上一張、下下張。
const READ_AHEAD: [isize; 4] = [0, 1, -1, 2];
/// 縮圖格的顯示大小範圍（上限等於存進目錄資料庫的縮圖邊長，再大就會糊）。
const THUMB_RANGE: std::ops::RangeInclusive<f32> = 64.0..=crate::loader::THUMB_SIDE as f32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Manage,
    View,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Date,
    Size,
    Type,
}

impl SortKey {
    fn label(self) -> &'static str {
        match self {
            SortKey::Name => "名稱",
            SortKey::Date => "修改日期",
            SortKey::Size => "大小",
            SortKey::Type => "類型",
        }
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
    Ready { tex: TextureHandle, orig: (u32, u32) },
    Failed(String),
}

pub struct App {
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
    all_files: Vec<FileEntry>,
    files: Vec<FileEntry>,
    /// 縮圖格的選取位置：前 `subdirs.len()` 格是子資料夾，其後是檔案
    sel: Option<usize>,
    scroll_to_sel: bool,
    grid_cols: usize,
    grid_offset: f32,
    grid_height: f32,

    thumbs: HashMap<PathBuf, ThumbSlot>,
    frame_no: u64,
    thumb_size: f32,
    sort: SortKey,
    sort_desc: bool,
    min_rating: u8,

    drives: Vec<PathBuf>,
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
    confirm_delete: Option<PathBuf>,
    status: String,
    last_title: String,
}

// ───────────────────────── 純函式 ─────────────────────────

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

fn list_drives() -> Vec<PathBuf> {
    let drives: Vec<PathBuf> = ('A'..='Z')
        .map(|c| PathBuf::from(format!("{c}:\\")))
        .filter(|p| p.exists())
        .collect();
    if drives.is_empty() {
        vec![PathBuf::from("/")]
    } else {
        drives
    }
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

fn tree_node(
    ui: &mut egui::Ui,
    path: &Path,
    label: &str,
    current: &Path,
    cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
    nav: &mut Option<PathBuf>,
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
                tree_node(ui, &child, &name, current, cache, nav);
            }
        });
    if response.header_response.clicked() {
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
            loader: Loader::new(cc.egui_ctx.clone(), catalog.clone()),
            catalog,
            mode: Mode::Manage,
            dir: PathBuf::new(),
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            history_nav: false,
            path_edit: String::new(),
            subdirs: Vec::new(),
            all_files: Vec::new(),
            files: Vec::new(),
            sel: None,
            scroll_to_sel: false,
            grid_cols: 1,
            grid_offset: 0.0,
            grid_height: 0.0,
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
            status: String::new(),
            last_title: String::new(),
        };

        match start {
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

    fn load_dir(&mut self, dir: &Path) {
        let mut subdirs = Vec::new();
        let mut files = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                self.status = format!("無法開啟 {}：{e}", dir.display());
                self.path_edit = self.dir.to_string_lossy().into_owned();
                return;
            }
        };
        let ratings = self.catalog.ratings(dir);
        for entry in entries.flatten() {
            let Ok(md) = entry.metadata() else { continue };
            let path = entry.path();
            if md.is_dir() {
                if !is_hidden(&md) {
                    subdirs.push(path);
                }
            } else if decode::is_supported(&path) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let rating = ratings.get(&name.to_lowercase()).copied().unwrap_or(0);
                files.push(FileEntry { path, name, size: md.len(), mtime: mtime_secs(&md), rating });
            }
        }
        subdirs.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));

        // 一般的切換資料夾才記進瀏覽紀錄；上一頁／下一頁本身由 go_history 處理
        if !self.history_nav && !self.dir.as_os_str().is_empty() && self.dir != dir {
            self.back_stack.push(self.dir.clone());
            self.forward_stack.clear();
        }
        self.dir = dir.to_path_buf();
        self.path_edit = dir.to_string_lossy().into_owned();
        self.subdirs = subdirs;
        self.all_files = files;
        self.files = sort_filter(&self.all_files, self.sort, self.sort_desc, self.min_rating);
        self.sel = None;
        self.grid_offset = 0.0;
        self.scroll_to_sel = true;
        self.thumbs.clear();
        self.loader.next_generation();
        self.status.clear();
        self.catalog.set_config("last_dir", &self.path_edit);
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
            self.sel = self.subdirs.iter().position(|d| *d == from);
            return;
        }
    }

    fn resort(&mut self) {
        let keep = self.selected_file().map(|f| f.path.clone());
        self.files = sort_filter(&self.all_files, self.sort, self.sort_desc, self.min_rating);
        self.sel = keep
            .and_then(|p| self.files.iter().position(|f| f.path == p))
            .map(|i| i + self.subdirs.len());
        self.scroll_to_sel = true;
    }

    fn selected_file(&self) -> Option<&FileEntry> {
        self.files.get(self.sel?.checked_sub(self.subdirs.len())?)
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
        if let Some(parent) = path.parent() {
            if parent != self.dir {
                self.load_dir(parent);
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
        self.sel = Some(self.subdirs.len() + idx);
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

    fn leave_view(&mut self, ctx: &egui::Context) {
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
    fn view_size(&self) -> Option<(u32, u32)> {
        let file = self.files.get(self.view_idx)?;
        let Some(FullSlot::Ready { orig, .. }) = self.fulls.get(&file.path) else {
            return None;
        };
        Some(if self.rotation % 2 == 1 { (orig.1, orig.0) } else { *orig })
    }

    fn apply_crop(&mut self, ctx: &egui::Context) {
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
                let dir = self.dir.clone();
                self.load_dir(&dir);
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
        let Some(path) = self.current_file().map(|f| f.path.clone()) else {
            return;
        };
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

    fn delete_confirmed(&mut self, ctx: &egui::Context, path: PathBuf) {
        if let Err(e) = trash::delete(&path) {
            self.status = format!("刪除失敗：{e}");
            return;
        }
        let _ = self.catalog.remove(&path);
        let was_view = self.mode == Mode::View;
        let index = self.files.iter().position(|f| f.path == path).unwrap_or(0);
        self.all_files.retain(|f| f.path != path);
        self.files.retain(|f| f.path != path);
        self.thumbs.remove(&path);
        self.fulls.remove(&path);
        self.status = format!("已移到資源回收筒：{}", path.display());

        if self.files.is_empty() {
            self.sel = None;
            if was_view {
                self.leave_view(ctx);
            }
        } else if was_view {
            self.show_image(ctx, index);
        } else {
            self.sel = Some(self.subdirs.len() + index.min(self.files.len() - 1));
        }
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
                        Ok(img) => FullSlot::Ready { tex: ctx.load_texture("full", img, TextureOptions::LINEAR), orig },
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
            slots.sort_unstable_by(|a, b| b.0.cmp(&a.0));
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

    fn keys_view(&mut self, ctx: &egui::Context) {
        let pressed = |key: Key| ctx.input(|i| i.key_pressed(key));
        let ctrl = ctx.input(|i| i.modifiers.ctrl);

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
        if pressed(Key::ArrowRight) || pressed(Key::PageDown) || pressed(Key::Space) {
            self.step(ctx, 1);
        }
        if pressed(Key::ArrowLeft) || pressed(Key::PageUp) || pressed(Key::Backspace) {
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
        if pressed(Key::Delete) {
            self.confirm_delete = self.current_file().map(|f| f.path.clone());
        }
        if pressed(Key::Escape) || pressed(Key::Enter) {
            self.leave_view(ctx);
        }
    }

    fn keys_manage(&mut self, ctx: &egui::Context) {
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
        if total == 0 {
            return;
        }

        let cols = self.grid_cols.max(1) as isize;
        let rows_per_page = ((self.grid_height / (self.thumb_size + 44.0)).floor() as isize).max(1);
        let mut delta = 0isize;
        for (key, step) in [
            (Key::ArrowRight, 1),
            (Key::ArrowLeft, -1),
            (Key::ArrowDown, cols),
            (Key::ArrowUp, -cols),
            (Key::PageDown, cols * rows_per_page),
            (Key::PageUp, -cols * rows_per_page),
        ] {
            if pressed(key) {
                delta += step;
            }
        }
        let mut target = None;
        if delta != 0 {
            target = Some(match self.sel {
                Some(cur) => (cur as isize + delta).clamp(0, total as isize - 1) as usize,
                None => 0,
            });
        }
        if pressed(Key::Home) {
            target = Some(0);
        }
        if pressed(Key::End) {
            target = Some(total - 1);
        }
        if let Some(target) = target {
            self.sel = Some(target);
            self.scroll_to_sel = true;
        }

        if pressed(Key::Enter) {
            if let Some(sel) = self.sel {
                self.activate(ctx, sel);
            }
        }
        if pressed(Key::Delete) {
            self.confirm_delete = self.selected_file().map(|f| f.path.clone());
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

            let width = (ui.available_width() - 520.0).max(160.0);
            let edit = ui.add(egui::TextEdit::singleline(&mut self.path_edit).desired_width(width));
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let target = PathBuf::from(self.path_edit.trim().trim_matches('"'));
                if target.is_file() {
                    let ctx = ui.ctx().clone();
                    self.open_file(&ctx, &target);
                } else {
                    self.load_dir(&target);
                }
            }

            ui.separator();
            ui.label("排序");
            let before = (self.sort, self.sort_desc, self.min_rating);
            egui::ComboBox::from_id_salt("sort").selected_text(self.sort.label()).width(80.0).show_ui(ui, |ui| {
                for key in [SortKey::Name, SortKey::Date, SortKey::Size, SortKey::Type] {
                    ui.selectable_value(&mut self.sort, key, key.label());
                }
            });
            ui.checkbox(&mut self.sort_desc, "反向");
            let filter_text = if self.min_rating == 0 { "全部".to_owned() } else { format!("{} 以上", stars(self.min_rating)) };
            egui::ComboBox::from_id_salt("rating_filter").selected_text(filter_text).width(90.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.min_rating, 0, "全部");
                for rating in 1..=5u8 {
                    ui.selectable_value(&mut self.min_rating, rating, format!("{} 以上", stars(rating)));
                }
            });
            if before != (self.sort, self.sort_desc, self.min_rating) {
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
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            let drives = self.drives.clone();
            for drive in drives {
                let label = drive.to_string_lossy().into_owned();
                tree_node(ui, &drive, &label, &self.dir, &mut self.tree_children, &mut nav);
            }
        });
        if let Some(dir) = nav {
            if dir != self.dir {
                self.load_dir(&dir);
            }
        }
    }

    fn ui_grid(&mut self, ui: &mut egui::Ui) {
        let total = self.subdirs.len() + self.files.len();
        if total == 0 {
            ui.centered_and_justified(|ui| ui.label("這個資料夾沒有可顯示的影像"));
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
        let rows = total.div_ceil(cols);
        self.grid_cols = cols;

        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if std::mem::take(&mut self.scroll_to_sel) {
            if let Some(sel) = self.sel {
                // 只在選取格跑出可視範圍時才捲動
                let top = (sel / cols) as f32 * cell.y;
                if top < self.grid_offset {
                    area = area.vertical_scroll_offset(top);
                } else if top + cell.y > self.grid_offset + self.grid_height && self.grid_height > 0.0 {
                    area = area.vertical_scroll_offset(top + cell.y - self.grid_height);
                }
            } else {
                area = area.vertical_scroll_offset(0.0);
            }
        }

        let mut activate = None;
        let mut requests = Vec::new();
        let want_tier = Tier::for_display(self.thumb_size * ui.ctx().pixels_per_point());
        let ctx = ui.ctx().clone();
        let selection_color = ui.visuals().selection.bg_fill;

        let output = area.show_rows(ui, cell.y, rows, |ui, range| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            for row in range {
                ui.horizontal(|ui| {
                    for col in 0..cols {
                        let index = row * cols + col;
                        if index >= total {
                            break;
                        }
                        let (rect, response) = ui.allocate_exact_size(cell, Sense::click());
                        if response.clicked() {
                            self.sel = Some(index);
                        }
                        if response.double_clicked() {
                            activate = Some(index);
                        }

                        let painter = ui.painter_at(rect);
                        if self.sel == Some(index) {
                            painter.rect_filled(rect.shrink(2.0), 6.0, selection_color);
                        } else if response.hovered() {
                            painter.rect_filled(rect.shrink(2.0), 6.0, Color32::from_white_alpha(12));
                        }
                        let image_area = Rect::from_min_size(rect.min + vec2(8.0, 6.0), Vec2::splat(self.thumb_size));
                        let center = image_area.center();

                        let (name, rating) = if let Some(dir) = self.subdirs.get(index) {
                            painter.text(
                                center,
                                Align2::CENTER_CENTER,
                                "📁",
                                FontId::proportional(self.thumb_size * 0.5),
                                Color32::from_rgb(230, 190, 90),
                            );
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
                                }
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
                });
            }
        });
        self.grid_offset = output.state.offset.y;
        self.grid_height = output.inner_rect.height();

        self.loader.request_thumbs(requests);
        if let Some(index) = activate {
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
        if !ctx.wants_keyboard_input() && self.confirm_delete.is_none() {
            self.keys_manage(ctx);
        }
        if self.confirm_delete.is_none() {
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
                ui.label(format!("{} 個資料夾、{} 個影像", self.subdirs.len(), self.files.len()));
                if self.files.len() != self.all_files.len() {
                    ui.weak(format!("（已篩選，共 {}）", self.all_files.len()));
                }
                if let Some(file) = self.selected_file() {
                    ui.separator();
                    ui.label(format!("{}　{}　{}", file.name, format_size(file.size), format_time(file.mtime)));
                }
                if !self.status.is_empty() {
                    ui.separator();
                    ui.weak(&self.status);
                }
            });
        });
        egui::SidePanel::left("tree").resizable(true).default_width(240.0).show(ctx, |ui| self.ui_tree(ui));
        egui::SidePanel::right("props").resizable(true).default_width(270.0).show(ctx, |ui| self.ui_properties(ui));
        egui::CentralPanel::default().show(ctx, |ui| self.ui_grid(ui));
    }

    // ── 檢視模式介面 ──

    fn ui_view(&mut self, ctx: &egui::Context) {
        if self.confirm_delete.is_none() {
            self.keys_view(ctx);
        }
        if self.mode != Mode::View {
            return;
        }
        let Some(file) = self.files.get(self.view_idx).cloned() else {
            self.leave_view(ctx);
            return;
        };

        if !self.fullscreen {
            let (mut back, mut apply) = (false, false);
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
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.weak("拖曳 框選　Ctrl+R 裁切　右鍵拖曳 平移　滾輪 換圖　Ctrl+滾輪 縮放　0 適合視窗　1 原寸　F 全螢幕");
                    });
                });
            });
        }

        egui::CentralPanel::default().frame(egui::Frame::new().fill(Color32::from_gray(16))).show(ctx, |ui| {
            let area = ui.available_rect_before_wrap();
            let response = ui.allocate_rect(area, Sense::click_and_drag());
            let painter = ui.painter_at(area);

            // 全圖還沒解完就先拿縮圖墊著，換圖才不會閃黑
            let (tex, orig) = match self.fulls.get(&file.path) {
                Some(FullSlot::Ready { tex, orig }) => (Some(tex.clone()), *orig),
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
            };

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
                // 全圖解完才能框選：縮圖墊檔時還不知道確切像素
                let can_select = matches!(self.fulls.get(&file.path), Some(FullSlot::Ready { .. }));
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
        let Some(path) = self.confirm_delete.clone() else {
            return;
        };
        let mut decision = None;
        egui::Window::new("刪除檔案")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("要把這個檔案移到資源回收筒嗎？");
                ui.monospace(path.to_string_lossy());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("移到資源回收筒").clicked() {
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
                self.delete_confirmed(ctx, path);
            }
            Some(false) => self.confirm_delete = None,
            None => {}
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frame_no += 1;
        self.drain_loader(ctx);

        // 把檔案或資料夾拖進視窗就開啟
        if let Some(path) = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone())) {
            if path.is_dir() {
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
        if confirming {
            self.ui_confirm_delete(ctx);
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
        FileEntry { path: PathBuf::from(name), name: name.to_owned(), size, mtime, rating }
    }

    fn names(list: &[FileEntry]) -> Vec<&str> {
        list.iter().map(|f| f.name.as_str()).collect()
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
    fn 檔案大小格式() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }
}
