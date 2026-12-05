//! 影片：用 Windows Media Foundation 取縮圖用的畫面、播放（含聲音）。
//!
//! 能播哪些格式取決於系統裝的解碼器：H.264／AAC 內建，HEVC 要裝「HEVC 視訊延伸模組」，
//! VP9／AV1 要裝對應的延伸模組。解不了的檔案縮圖顯示「無法讀取」，播放時顯示原因。

use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use image::{DynamicImage, RgbaImage};
use windows::core::{implement, Interface, BSTR, GUID, HSTRING};
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::SetEvent;

/// 當成影片處理的副檔名（小寫、不含點）。
pub const EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "avi", "wmv", "asf", "webm", "3gp", "3g2", "mts", "m2ts", "mpg", "mpeg",
];


thread_local! {
    // 每條執行緒要先初始化 COM；UI 執行緒已由視窗程式庫初始化（STA），這裡回傳失敗也沒關係
    static COM: () = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    };
}

/// Media Foundation 整個程式只啟動一次。
fn startup() -> Result<()> {
    static STARTED: OnceLock<bool> = OnceLock::new();
    COM.with(|_| {});
    if !*STARTED.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok() }) {
        bail!("無法啟動 Windows Media Foundation");
    }
    Ok(())
}

/// 等比例縮到最長邊不超過 `max_side`（本來就比較小就不動）。
fn fit(size: (u32, u32), max_side: u32) -> (u32, u32) {
    let longest = size.0.max(size.1).max(1);
    if longest <= max_side {
        return size;
    }
    let scale = |v: u32| ((v as u64 * max_side as u64 / longest as u64) as u32).max(1);
    (scale(size.0), scale(size.1))
}

/// BGRA（或 BGRX）列資料轉成 RGBA，alpha 一律不透明。`stride` 是負的表示由下往上存。
fn bgra_to_rgba(data: &[u8], width: u32, height: u32, stride: i32) -> Result<RgbaImage> {
    let row = width as usize * 4;
    let pitch = stride.unsigned_abs() as usize;
    if pitch < row || data.len() < pitch * (height as usize - 1) + row {
        bail!("影片畫面資料長度不符");
    }
    let mut out = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let src_y = if stride < 0 { height as usize - 1 - y } else { y };
        let line = &data[src_y * pitch..src_y * pitch + row];
        for px in line.chunks_exact(4) {
            out.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    RgbaImage::from_raw(width, height, out).context("影片畫面資料長度不符")
}

/// 讀下一個有畫面的 sample；讀到檔尾還沒有就回 None。
unsafe fn read_sample(reader: &IMFSourceReader, stream: u32) -> Result<Option<IMFSample>> {
    for _ in 0..200 {
        let mut flags = 0u32;
        let mut sample = None;
        reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))?;
        if sample.is_some() {
            return Ok(sample);
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
    }
    Ok(None)
}

/// 影片的轉向（MF_MT_VIDEO_ROTATION）換成要順時針轉幾個 90 度才會正。
/// 實測 Media Foundation 給的是「要順時針轉幾度」（ffmpeg 標 90 度逆時針的檔案這裡讀到 270）。
fn turns_from_rotation(degrees: u32) -> u8 {
    (degrees % 360 / 90) as u8
}

/// 實際要顯示的範圍（x, y, 寬, 高）：H.264 會把高度補成 16 的倍數（360 變 368），補出來的列不能顯示。
unsafe fn display_area(types: &[&IMFMediaType], width: u32, height: u32) -> (u32, u32, u32, u32) {
    for t in types {
        for key in [&MF_MT_MINIMUM_DISPLAY_APERTURE, &MF_MT_GEOMETRIC_APERTURE] {
            let mut area = MFVideoArea::default();
            let buf = std::slice::from_raw_parts_mut(&mut area as *mut MFVideoArea as *mut u8, std::mem::size_of::<MFVideoArea>());
            if t.GetBlob(key, buf, None).is_err() {
                continue;
            }
            let (x, y) = (area.OffsetX.value.max(0) as u32, area.OffsetY.value.max(0) as u32);
            let (w, h) = (area.Area.cx.max(0) as u32, area.Area.cy.max(0) as u32);
            if w > 0 && h > 0 && x + w <= width && y + h <= height {
                return (x, y, w, h);
            }
        }
    }
    (0, 0, width, height)
}

/// 惡意或損毀的檔案可能宣稱超大畫面，超過這個像素數就不解（8192 × 8192，8K 影片也夠）。
const MAX_PIXELS: u64 = 8192 * 8192;

/// 像素長寬比（寬:高）；沒標或不合理就當方形像素。
fn pixel_aspect(t: &IMFMediaType) -> (u32, u32) {
    let packed = unsafe { t.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO) }.unwrap_or(0);
    let (num, den) = ((packed >> 32) as u32, packed as u32);
    if num == 0 || den == 0 || num == den || num / den > 4 || den / num > 4 {
        (1, 1)
    } else {
        (num, den)
    }
}

/// 把存的寬度換成顯示寬度（非方形像素的影片，例如 AVCHD 1440×1080 要顯示成 1920×1080）。
fn display_width(width: u32, (num, den): (u32, u32)) -> u32 {
    ((width as u64 * num as u64 / den as u64) as u32).max(1)
}

/// 取一格當縮圖：影片長度 10% 的位置（最多 30 秒處），太短就取第一格。
/// 回傳（已轉正的畫面，轉正後的影片尺寸）。`max_side` 只是上限，畫面不會放大。
pub fn frame(path: &Path, max_side: Option<u32>) -> Result<(DynamicImage, (u32, u32))> {
    startup()?;
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.context("無法建立 Media Foundation 屬性")?;
        // 讓來源讀取器自己把 YUV 轉成 RGB32
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
            .with_context(|| format!("系統無法開啟影片 {}", path.display()))?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let native = reader.GetNativeMediaType(stream, 0).ok();
        let rotation = native.as_ref().and_then(|t| t.GetUINT32(&MF_MT_VIDEO_ROTATION).ok()).unwrap_or(0);
        if let Some(packed) = native.as_ref().and_then(|t| t.GetUINT64(&MF_MT_FRAME_SIZE).ok()) {
            if (packed >> 32) * (packed & 0xffff_ffff) > MAX_PIXELS {
                bail!("影片畫面太大（{} × {}）", packed >> 32, packed as u32);
            }
        }
        let wanted = MFCreateMediaType()?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader
            .SetCurrentMediaType(stream, None, &wanted)
            .context("系統沒有這個影片的視訊解碼器（HEVC 要裝「HEVC 視訊延伸模組」）")?;
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader.SetStreamSelection(stream, true)?;

        let duration = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()
            .and_then(|v| u64::try_from(&v).ok())
            .unwrap_or(0);
        // 時間單位是 100 奈秒
        let target = (duration / 10).min(30 * 10_000_000);
        let mut sample = None;
        if target > 0 && reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(target as i64)).is_ok() {
            sample = read_sample(&reader, stream)?;
        }
        if sample.is_none() {
            // 跳不過去或跳過頭了：退回第一格
            let _ = reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(0i64));
            sample = read_sample(&reader, stream)?;
        }
        let sample = sample.context("影片裡讀不到任何畫面")?;

        let current = reader.GetCurrentMediaType(stream)?;
        let packed = current.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (width, height) = ((packed >> 32) as u32, packed as u32);
        if width == 0 || height == 0 {
            bail!("影片畫面尺寸是 0");
        }
        if width as u64 * height as u64 > MAX_PIXELS {
            bail!("影片畫面太大（{width} × {height}）");
        }
        // 沒標 stride 時照 MF 對這個格式的慣例算（RGB32 是由下往上，stride 為負）
        let stride = match current.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
            Ok(s) => s as i32,
            Err(_) => MFGetStrideForBitmapInfoHeader(MFVideoFormat_RGB32.data1, width)?,
        };
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let pixels = if ptr.is_null() || len == 0 {
            Err(anyhow::anyhow!("解碼器沒給畫面資料"))
        } else {
            bgra_to_rgba(std::slice::from_raw_parts(ptr, len as usize), width, height, stride)
        };
        let _ = buffer.Unlock();
        let mut img = DynamicImage::ImageRgba8(pixels?);
        let mut types = vec![&current];
        types.extend(native.as_ref());
        let (x, y, w, h) = display_area(&types, width, height);
        if (w, h) != (width, height) {
            img = img.crop_imm(x, y, w, h);
        }
        // 非方形像素要拉成顯示寬度；有上限就先算好最後大小，只縮放一次（不先放大再縮小）
        let aspect = native.as_ref().map(pixel_aspect).unwrap_or((1, 1));
        let shown = (display_width(w, aspect), h);
        let size = max_side.map_or(shown, |m| fit(shown, m));
        if size != (w, h) {
            img = img.resize_exact(size.0, size.1, image::imageops::FilterType::Triangle);
        }
        let turns = turns_from_rotation(rotation);
        img = match turns {
            1 => img.rotate90(),
            2 => img.rotate180(),
            3 => img.rotate270(),
            _ => img,
        };
        let orig = if turns % 2 == 1 { (shown.1, shown.0) } else { shown };
        Ok((img, orig))
    }
}

/// 影片長度（毫秒）。
pub fn duration_ms(path: &Path) -> Option<u64> {
    startup().ok()?;
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).ok()?;
        let value = reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION).ok()?;
        u64::try_from(&value).ok().map(|t| t / 10_000)
    }
}

/// 播放時要自己補的幾何資訊：轉向（MF 的度數）、檔案裡存的畫面尺寸（還沒轉正）、像素長寬比。
#[derive(Clone, Copy)]
struct Geometry {
    rotation: u32,
    stored: (u32, u32),
    aspect: (u32, u32),
}

/// 讀不到就當沒轉向、方形像素。
fn geometry_of(path: &Path) -> Geometry {
    let fallback = Geometry { rotation: 0, stored: (0, 0), aspect: (1, 1) };
    unsafe {
        let Ok(reader) = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None) else { return fallback };
        let Ok(native) = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0) else { return fallback };
        let packed = native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        Geometry {
            rotation: native.GetUINT32(&MF_MT_VIDEO_ROTATION).unwrap_or(0),
            stored: ((packed >> 32) as u32, packed as u32),
            aspect: pixel_aspect(&native),
        }
    }
}

/// 播放器回報的尺寸是不是已經寬高對調（播放器自己轉正了）；H.264 的高度可能補到 16 的倍數，容許一點差距。
fn already_turned((cx, cy): (u32, u32), stored: (u32, u32)) -> bool {
    cx != cy && cx.abs_diff(stored.1) <= 16 && cy.abs_diff(stored.0) <= 16 && cx.abs_diff(stored.0) > 16
}

// ── 播放 ──

/// 播放器目前的狀態（UI 每格讀一次）。
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// 目前位置與總長（秒）
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub ended: bool,
    /// 中繼資料讀到了（知道長度、尺寸）
    pub ready: bool,
    pub has_video: bool,
    /// 轉正後的影片尺寸
    pub size: (u32, u32),
    pub error: Option<String>,
}

enum Cmd {
    Play,
    Pause,
    Seek(f64),
    Volume(f64),
    Muted(bool),
}

struct Shared {
    status: Status,
    /// UI 送出、背景還沒處理的跳轉數；大於 0 時背景不要用播放器的舊位置蓋掉 UI 先顯示的新位置
    pending_seeks: u32,
    /// 背景執行緒解出、UI 還沒拿走的最新一格（已轉正）
    frame: Option<RgbaImage>,
}

/// 一個正在播放的影片。丟掉就停止播放、釋放解碼器。
pub struct Player {
    shared: Arc<Mutex<Shared>>,
    tx: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    /// 開始播放（自動播放）。`max_side` 是畫面貼圖最長邊的上限，大影片會在解碼端縮小。
    pub fn open(path: &Path, ctx: eframe::egui::Context, max_side: u32, volume: f64, muted: bool) -> Self {
        let shared = Arc::new(Mutex::new(Shared { status: Status::default(), pending_seeks: 0, frame: None }));
        let (tx, rx) = mpsc::channel();
        let path = path.to_path_buf();
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                let result = run(&path, &ctx, max_side, volume, muted, &thread_shared, rx);
                if let Err(e) = result {
                    thread_shared.lock().unwrap().status.error = Some(format!("{e:#}"));
                    ctx.request_repaint();
                }
            })
            .ok();
        Self { shared, tx: Some(tx), thread }
    }

    pub fn status(&self) -> Status {
        self.shared.lock().unwrap().status.clone()
    }

    /// 拿走最新解出的一格；沒有新的就回 None。
    pub fn take_frame(&self) -> Option<RgbaImage> {
        self.shared.lock().unwrap().frame.take()
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }

    pub fn play(&self) {
        self.send(Cmd::Play);
    }

    pub fn pause(&self) {
        self.send(Cmd::Pause);
    }

    /// 播放中就暫停，暫停或播完就播放（播完會從頭開始）。
    pub fn toggle(&self) {
        let status = self.status();
        if status.paused || status.ended {
            self.play();
        } else {
            self.pause();
        }
    }

    pub fn seek(&self, seconds: f64) {
        let status = self.status();
        let max = if status.duration.is_finite() && status.duration > 0.0 { status.duration } else { f64::MAX };
        let seconds = seconds.clamp(0.0, max);
        // UI 先顯示新位置，拖進度條時才不會跳回舊位置
        {
            let mut guard = self.shared.lock().unwrap();
            guard.status.position = seconds;
            guard.pending_seeks += 1;
        }
        self.send(Cmd::Seek(seconds));
    }

    pub fn set_volume(&self, volume: f64) {
        self.send(Cmd::Volume(volume.clamp(0.0, 1.0)));
    }

    pub fn set_muted(&self, muted: bool) {
        self.send(Cmd::Muted(muted));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // 關掉指令通道，背景執行緒就會關閉播放器並結束
        self.tx = None;
        // 等它放開檔案（接著可能要刪除、改名），但慢速磁碟或卡住的解碼器不能拖住畫面：最多等 1.5 秒
        if let Some(thread) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

/// Media Engine 的事件回呼：狀態一變就請 UI 重畫。
#[implement(IMFMediaEngineNotify)]
struct Notify {
    ctx: eframe::egui::Context,
}

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, _param2: u32) -> windows::core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_NOTIFYSTABLESTATE.0 as u32 {
            // 這個事件要求程式把傳來的 event 物件設成已觸發
            unsafe {
                let _ = SetEvent(HANDLE(param1 as *mut _));
            }
        }
        self.ctx.request_repaint();
        Ok(())
    }
}

fn error_text(code: u16) -> String {
    match MF_MEDIA_ENGINE_ERR(code as i32) {
        MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED => "系統沒有這個影片格式的解碼器（HEVC 要裝「HEVC 視訊延伸模組」，VP9／AV1 也要裝對應的延伸模組）".into(),
        MF_MEDIA_ENGINE_ERR_DECODE => "影片解碼失敗，檔案可能損毀".into(),
        MF_MEDIA_ENGINE_ERR_NETWORK => "讀取影片檔失敗".into(),
        _ => format!("無法播放（錯誤碼 {code}）"),
    }
}

/// 背景執行緒：擁有 Media Engine，處理指令、把新的畫面複製出來給 UI。
fn run(path: &Path, ctx: &eframe::egui::Context, max_side: u32, volume: f64, muted: bool, shared: &Mutex<Shared>, rx: Receiver<Cmd>) -> Result<()> {
    startup()?;
    let geometry = geometry_of(path);
    unsafe {
        let factory: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER).context("無法建立影片播放器")?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.context("無法建立 Media Foundation 屬性")?;
        let notify: IMFMediaEngineNotify = Notify { ctx: ctx.clone() }.into();
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        // 沒給 DXGI 裝置時是軟體模式，畫面可以直接轉到 WIC 點陣圖；87 = DXGI_FORMAT_B8G8R8A8_UNORM
        attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, 87)?;
        let engine = factory.CreateInstance(0, &attrs).context("無法建立影片播放器")?;
        let result = drive(&engine, path, ctx, max_side, volume, muted, geometry, shared, rx);
        let _ = engine.Shutdown();
        result
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn drive(
    engine: &IMFMediaEngine,
    path: &Path,
    ctx: &eframe::egui::Context,
    max_side: u32,
    volume: f64,
    muted: bool,
    geometry: Geometry,
    shared: &Mutex<Shared>,
    rx: Receiver<Cmd>,
) -> Result<()> {
    let mut turns = turns_from_rotation(geometry.rotation);
    let _ = engine.SetVolume(volume);
    let _ = engine.SetMuted(muted);
    engine.SetAutoPlay(true)?;
    // SetSource 吃的是網址，檔名有 # ? % 會被誤解；改成自己開檔交給播放器，網址只當格式提示
    let stream = MFCreateFile(MF_ACCESSMODE_READ, MF_OPENMODE_FAIL_IF_NOT_EXIST, MF_FILEFLAGS_NONE, &HSTRING::from(path.as_os_str()))
        .context("無法開啟影片")?;
    let ex: IMFMediaEngineEx = engine.cast().context("系統的影片播放器太舊")?;
    ex.SetSourceFromByteStream(&stream, &BSTR::from(path.to_string_lossy().as_ref())).context("無法開啟影片")?;

    let wic = crate::wic::factory()?;
    // 轉出畫面用的點陣圖與它的大小（解碼端縮放後的大小，還沒轉正）
    let mut target: Option<(IWICBitmap, u32, u32)> = None;
    let mut last_repaint = Instant::now();
    let mut playing_now = true;
    let mut failed = false;
    loop {
        // 播放中每 4ms 看一次有沒有新畫面；暫停、播完或出錯就放慢，指令來了還是會馬上醒
        let wait = if failed { 200 } else if playing_now || target.is_none() { 4 } else { 50 };
        match rx.recv_timeout(Duration::from_millis(wait)) {
            Ok(Cmd::Play) => {
                if engine.IsEnded().as_bool() {
                    let _ = engine.SetCurrentTime(0.0);
                }
                let _ = engine.Play();
            }
            Ok(Cmd::Pause) => {
                let _ = engine.Pause();
            }
            Ok(Cmd::Seek(t)) => {
                let _ = engine.SetCurrentTime(t);
                let mut guard = shared.lock().unwrap();
                guard.pending_seeks = guard.pending_seeks.saturating_sub(1);
            }
            Ok(Cmd::Volume(v)) => {
                let _ = engine.SetVolume(v);
            }
            Ok(Cmd::Muted(m)) => {
                let _ = engine.SetMuted(m);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }

        if let Ok(error) = engine.GetError() {
            failed = true;
            let code = error.GetErrorCode();
            let mut guard = shared.lock().unwrap();
            if guard.status.error.is_none() {
                guard.status.error = Some(error_text(code));
                ctx.request_repaint();
            }
            continue;
        }

        let ready = engine.GetReadyState() >= MF_MEDIA_ENGINE_READY_HAVE_METADATA.0 as u16;
        if ready && target.is_none() && engine.HasVideo().as_bool() {
            let (mut cx, mut cy) = (0u32, 0u32);
            if engine.GetNativeVideoSize(Some(&mut cx), Some(&mut cy)).is_ok() && cx > 0 && cy > 0 {
                // 播放器自己已經轉正的話（回報的尺寸寬高對調了），就不要再轉一次
                // 直拍又是非方形像素時，播放器回報的是拉寬後轉正的尺寸，兩種都要比
                let shown = (display_width(geometry.stored.0, geometry.aspect), geometry.stored.1);
                let turned = turns % 2 == 1 && (already_turned((cx, cy), geometry.stored) || already_turned((cx, cy), shown));
                if turned {
                    turns = 0;
                }
                // 非方形像素：播放器通常已經回報顯示尺寸；還是存的寬度的話才自己拉寬（TransferVideoFrame 會照目標大小縮放）
                if geometry.aspect != (1, 1) {
                    let raw = if turned { &mut cy } else { &mut cx };
                    if raw.abs_diff(geometry.stored.0) < raw.abs_diff(shown.0) {
                        *raw = display_width(*raw, geometry.aspect);
                    }
                }
                let (w, h) = fit((cx, cy), max_side.max(64));
                let bitmap = wic.CreateBitmap(w, h, &GUID_WICPixelFormat32bppBGRA, WICBitmapCacheOnLoad)?;
                target = Some((bitmap, w, h));
                let mut guard = shared.lock().unwrap();
                guard.status.has_video = true;
                guard.status.size = if turns % 2 == 1 { (cy, cx) } else { (cx, cy) };
            }
        }

        let mut new_frame = None;
        if let Some((bitmap, w, h)) = &target {
            let mut pts = 0i64;
            // 要分辨 S_OK（有新畫面）和 S_FALSE（沒有），所以直接呼叫 vtable 拿原始 HRESULT
            let hr = (Interface::vtable(engine).OnVideoStreamTick)(engine.as_raw(), &mut pts);
            if hr.0 == 0 {
                let rect = RECT { left: 0, top: 0, right: *w as i32, bottom: *h as i32 };
                let black = MFARGB { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbAlpha: 255 };
                if engine.TransferVideoFrame(bitmap, None, &rect, Some(&black)).is_ok() {
                    new_frame = copy_bitmap(bitmap, *w, *h).ok().map(|img| match turns {
                        1 => image::imageops::rotate90(&img),
                        2 => image::imageops::rotate180(&img),
                        3 => image::imageops::rotate270(&img),
                        _ => img,
                    });
                }
            }
        }

        let mut guard = shared.lock().unwrap();
        let guard_pending = guard.pending_seeks;
        playing_now = !guard.status.paused && !guard.status.ended;
        let status = &mut guard.status;
        let before = (status.paused, status.ended, status.ready);
        status.ready = ready;
        status.paused = engine.IsPaused().as_bool();
        status.ended = engine.IsEnded().as_bool();
        if guard_pending == 0 && !engine.IsSeeking().as_bool() {
            status.position = engine.GetCurrentTime();
        }
        status.duration = engine.GetDuration();
        let changed = before != (status.paused, status.ended, status.ready);
        let playing = !status.paused && !status.ended;
        if let Some(frame) = new_frame {
            guard.frame = Some(frame);
            ctx.request_repaint();
            last_repaint = Instant::now();
        } else if changed || (playing && last_repaint.elapsed() > Duration::from_millis(250)) {
            // 沒有畫面的時候（只有聲音、或正在跳轉）也要讓進度條走
            ctx.request_repaint();
            last_repaint = Instant::now();
        }
    }
}

unsafe fn copy_bitmap(bitmap: &IWICBitmap, w: u32, h: u32) -> Result<RgbaImage> {
    let rect = WICRect { X: 0, Y: 0, Width: w as i32, Height: h as i32 };
    let lock = bitmap.Lock(&rect, WICBitmapLockRead.0 as u32)?;
    let stride = lock.GetStride()?;
    let mut size = 0u32;
    let mut ptr = std::ptr::null_mut();
    lock.GetDataPointer(&mut size, &mut ptr)?;
    if ptr.is_null() || size == 0 {
        bail!("點陣圖沒有資料");
    }
    bgra_to_rgba(std::slice::from_raw_parts(ptr, size as usize), w, h, stride as i32)
}

/// 測試用：用系統內建的 H.264 編碼器寫一支 `seconds` 秒、30fps 的 MP4。
/// 每格上半部的顏色隨時間變（紅→藍），下半部固定綠色，看得出方向與畫面有沒有在動。
#[cfg(test)]
pub fn write_test_video(path: &Path, width: u32, height: u32, seconds: u32) -> Result<()> {
    startup()?;
    unsafe {
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, None)?;
        let set_common = |t: &IMFMediaType, subtype: &GUID| -> Result<()> {
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, (width as u64) << 32 | height as u64)?;
            t.SetUINT64(&MF_MT_FRAME_RATE, 30u64 << 32 | 1)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
            Ok(())
        };
        let output = MFCreateMediaType()?;
        set_common(&output, &MFVideoFormat_H264)?;
        output.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000)?;
        let stream = writer.AddStream(&output)?;
        let input = MFCreateMediaType()?;
        set_common(&input, &MFVideoFormat_RGB32)?;
        // 沒標 stride 的 RGB32 會被當成由下往上存
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)?;
        writer.SetInputMediaType(stream, &input, None)?;
        writer.BeginWriting()?;
        let frames = seconds * 30;
        let len = width * height * 4;
        for i in 0..frames {
            let buffer = MFCreateMemoryBuffer(len)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            let data = std::slice::from_raw_parts_mut(ptr, len as usize);
            let t = (i * 255 / frames.max(1)) as u8;
            for (n, px) in data.chunks_exact_mut(4).enumerate() {
                let top = (n as u32 / width) < height / 2;
                px.copy_from_slice(&if top { [t, 0, 255 - t, 255] } else { [0, 200, 0, 255] });
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(i as i64 * 333_333)?;
            sample.SetSampleDuration(333_333)?;
            writer.WriteSample(stream, &sample)?;
        }
        writer.Finalize()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 自己寫的影片能取縮圖() {
        let dir = std::env::temp_dir().join(format!("hosee-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mp4");
        write_test_video(&path, 320, 180, 2).unwrap();
        let (img, orig) = frame(&path, Some(256)).unwrap();
        // 180 不是 16 的倍數，解碼器補出來的列要裁掉
        assert_eq!(orig, (320, 180));
        assert_eq!((img.width(), img.height()), (256, 144));
        // 上半部是紅藍漸變（10% 處偏紅），下半部是綠色：方向沒顛倒
        let rgba = img.to_rgba8();
        let top = rgba.get_pixel(128, 20).0;
        let bottom = rgba.get_pixel(128, 124).0;
        assert!(top[0] > 150 && top[1] < 60, "上半部 {top:?}");
        assert!(bottom[1] > 150 && bottom[0] < 60, "下半部 {bottom:?}");
        let ms = duration_ms(&path).unwrap();
        assert!((1900..=2100).contains(&ms), "長度 {ms}ms");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 手動檢查：`HOSEE_VIDEO_DIR=<資料夾> cargo test --release video::tests::dump_frames -- --ignored`，
    /// 把資料夾裡每個影片取到的縮圖存成同名 .png，看方向、顏色對不對。
    #[test]
    #[ignore]
    fn dump_frames() {
        let dir = std::env::var("HOSEE_VIDEO_DIR").expect("要設定 HOSEE_VIDEO_DIR");
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if !crate::decode::is_video(&path) {
                continue;
            }
            match frame(&path, Some(256)) {
                Ok((img, orig)) => {
                    println!("{}: {:?} 縮圖 {}x{} 長度 {:?}ms", path.display(), orig, img.width(), img.height(), duration_ms(&path));
                    img.save(path.with_extension(format!("{}.png", path.extension().unwrap().to_string_lossy()))).unwrap();
                }
                Err(e) => println!("{}: 失敗 {e:#}", path.display()),
            }
        }
    }

    #[test]
    fn 播放器已轉正的判斷容許補列() {
        // 存的是 1920×1080 直拍（轉 90 度），播放器回報 1080×1920：已經轉正
        assert!(already_turned((1080, 1920), (1920, 1080)));
        // 存的尺寸補成 1088 也一樣
        assert!(already_turned((1080, 1920), (1920, 1088)));
        // 回報的還是原本方向：沒轉
        assert!(!already_turned((1920, 1080), (1920, 1080)));
        assert!(!already_turned((1920, 1088), (1920, 1080)));
        // 正方形分不出來，當成沒轉
        assert!(!already_turned((1080, 1080), (1080, 1080)));
    }

    #[test]
    fn 非方形像素換成顯示寬度() {
        assert_eq!(display_width(1440, (4, 3)), 1920);
        assert_eq!(display_width(720, (32, 27)), 853);
        assert_eq!(display_width(1920, (1, 1)), 1920);
    }

    #[test]
    fn 沒標_stride_時_rgb32_是由下往上() {
        startup().unwrap();
        let stride = unsafe { MFGetStrideForBitmapInfoHeader(MFVideoFormat_RGB32.data1, 320) }.unwrap();
        assert_eq!(stride, -1280);
    }

    #[test]
    fn rotation_turns() {
        assert_eq!(turns_from_rotation(0), 0);
        assert_eq!(turns_from_rotation(90), 1);
        assert_eq!(turns_from_rotation(180), 2);
        assert_eq!(turns_from_rotation(270), 3);
    }

    #[test]
    fn fit_keeps_small() {
        assert_eq!(fit((640, 480), 1920), (640, 480));
        assert_eq!(fit((3840, 2160), 1920), (1920, 1080));
        assert_eq!(fit((1080, 1920), 960), (540, 960));
    }

    #[test]
    fn bgra_flip_and_swap() {
        // 2×2，由下往上存（stride 負）
        let data = [1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0];
        let img = bgra_to_rgba(&data, 2, 2, -8).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [9, 8, 7, 255]);
        assert_eq!(img.get_pixel(1, 1).0, [6, 5, 4, 255]);
    }
}
