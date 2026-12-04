//! OTA 自動更新：查 GitHub Releases 最新版，下載對應平台的執行檔、驗證 SHA-256，
//! 換掉正在執行的自己，再重新啟動。
//!
//! 發佈端的約定（手動發版，流程見 `.claude/rules/發版流程.md`）：
//! - tag 叫 `v<版本>`，跟 Cargo.toml 的版本一致
//! - 附件叫 `hosee-<版本>-windows-x64.exe`，GitHub 會自動算附件的 `digest`（sha256）

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const LATEST_URL: &str = "https://api.github.com/repos/maotou316/hosee/releases/latest";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 這個平台要找的附件結尾；不支援的平台是 None，整個更新功能就關掉
pub const ASSET_SUFFIX: Option<&str> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some("-windows-x64.exe")
} else {
    None
};

/// 執行檔上限：避免來源出錯時把磁碟塞滿（目前約 15 MB）
const MAX_ASSET_SIZE: u64 = 256 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Debug, Deserialize)]
struct ApiAsset {
    name: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

/// 可以更新的新版本
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub page_url: String,
    pub asset_name: String,
    pub download_url: String,
    pub size: u64,
    /// 小寫十六進位的 SHA-256
    pub sha256: String,
}

/// 把 `v1.2.3`／`1.2.3` 解析成可比較的數字；預覽版（帶 `-`）與格式不對的一律不認
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.trim().trim_start_matches(['v', 'V']);
    if text.contains('-') || text.contains('+') {
        return None;
    }
    let mut parts = text.split('.').map(|p| p.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

/// 從 API 回應挑出比目前新、且有本平台附件的版本；沒有就是 Ok(None)
fn pick_release(json: &str, current: &str, suffix: &str) -> Result<Option<Release>> {
    let release: ApiRelease = serde_json::from_str(json).context("看不懂 GitHub 回傳的版本資料")?;
    let Some(version) = parse_version(&release.tag_name) else {
        return Ok(None);
    };
    let version = format!("{}.{}.{}", version.0, version.1, version.2);
    if !is_newer(&version, current) {
        return Ok(None);
    }
    let expected = format!("hosee-{version}{suffix}");
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected))
        .ok_or_else(|| anyhow!("v{version} 沒有附上 {expected}，暫時無法自動更新"))?;
    // 沒有雜湊就無法確認下載內容完整，寧可不更新
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow!("{expected} 沒有 SHA-256 雜湊，無法驗證，暫不更新"))?
        .to_ascii_lowercase();
    if asset.size == 0 || asset.size > MAX_ASSET_SIZE {
        bail!("{expected} 的大小不合理（{} bytes）", asset.size);
    }
    Ok(Some(Release {
        version,
        notes: release.body.unwrap_or_default().trim().to_owned(),
        page_url: release.html_url,
        asset_name: asset.name.clone(),
        download_url: asset.browser_download_url.clone(),
        size: asset.size,
        sha256,
    }))
}

/// `total_secs`：整個請求（DNS、連線、等回應、讀內容）的總時限；ureq 沒有閒置逾時，只能給總時間
fn agent(total_secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(total_secs)))
        .timeout_connect(Some(Duration::from_secs(10)))
        // 連上了卻不回應（需要先登入的公共網路、卡住的代理）也要結束，不能讓介面一直轉
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .build()
        .into()
}

/// 下載時限：以每秒 16 KB 的慢速網路估算，至少 5 分鐘
fn download_secs(size: u64) -> u64 {
    (size / (16 * 1024)).max(300)
}

/// 把 HTTP 錯誤翻成看得懂的原因，403／404 不要誤報成連不上。
/// `checking`：是查詢最新版（API）還是下載附件，兩者 403／404 的意思不同
fn http_error(e: ureq::Error, what: &str, checking: bool) -> anyhow::Error {
    match e {
        ureq::Error::StatusCode(403 | 429) if checking => anyhow!("GitHub 暫時拒絕查詢（可能是查詢次數超過上限），請稍後再試"),
        ureq::Error::StatusCode(404) if checking => anyhow!("還沒有發佈任何版本"),
        ureq::Error::StatusCode(404) => anyhow!("{what}失敗：找不到檔案（附件可能已被移除），請稍後再檢查更新"),
        ureq::Error::StatusCode(code) => anyhow!("{what}失敗：伺服器回應 HTTP {code}"),
        ureq::Error::Timeout(_) => anyhow!("{what}逾時，請確認網路後再試"),
        other => anyhow!("{what}失敗：{other}"),
    }
}

fn user_agent() -> String {
    format!("hosee/{CURRENT_VERSION}")
}

/// 查最新版；已是最新（或這個平台不支援）回傳 Ok(None)
pub fn check() -> Result<Option<Release>> {
    let Some(suffix) = ASSET_SUFFIX else {
        return Ok(None);
    };
    clean_stale_temp();
    let mut response = agent(30)
        .get(LATEST_URL)
        .header("User-Agent", &user_agent())
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| http_error(e, "查詢新版", true))?;
    let json = response.body_mut().read_to_string().context("讀取版本資料失敗")?;
    pick_release(&json, CURRENT_VERSION, suffix)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 下載好、驗證過的新版執行檔。持有期間檔案開著且不允許別的程式寫入或刪除，
/// 驗證完到換檔之間內容不會被調包；丟掉時刪除暫存檔。
pub struct Downloaded {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl Drop for Downloaded {
    fn drop(&mut self) {
        // 先關檔：自己開著沒有開放刪除，不關就刪不掉
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

const TEMP_PREFIX: &str = "hosee-update-";

/// 清掉之前下載到一半就當掉留下的暫存檔；別的視窗正在用的檔案鎖著刪不掉，會自動跳過
fn clean_stale_temp() {
    let mine = format!("-{}-", std::process::id());
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(TEMP_PREFIX) && name.ends_with(".exe") && !name.contains(&mine) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 開檔時只允許別的程式讀取，不能寫入、改名或刪除
fn locked_options() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    options
}

/// 建立新的暫存檔：檔名帶行程編號與時間，已存在就失敗（不沿用別人預先放的檔案）
fn create_temp(version: &str) -> Result<(PathBuf, std::fs::File)> {
    let mut options = locked_options();
    options.write(true).create_new(true);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = std::env::temp_dir().join(format!("{TEMP_PREFIX}{version}-{}-{stamp}.exe", std::process::id()));
    let file = options.open(&path).with_context(|| format!("無法建立 {}", path.display()))?;
    Ok((path, file))
}

/// 下載到暫存檔並驗證大小與 SHA-256；`progress(已下載, 總共)`
pub fn download(release: &Release, progress: &dyn Fn(u64, u64)) -> Result<Downloaded> {
    let mut response = agent(download_secs(release.size))
        .get(&release.download_url)
        .header("User-Agent", &user_agent())
        .call()
        .map_err(|e| http_error(e, "下載", false))?;
    let (path, file) = create_temp(&release.version)?;
    // 先包起來：中途失敗時 Drop 會關檔並刪掉暫存檔
    let mut downloaded = Downloaded { path, file: Some(file) };
    let result = (|| -> Result<()> {
        let file = downloaded.file.as_mut().expect("剛建立的暫存檔");
        let mut reader = response.body_mut().as_reader();
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut done = 0u64;
        loop {
            let n = reader.read(&mut buf).context("下載中斷")?;
            if n == 0 {
                break;
            }
            done += n as u64;
            if done > release.size {
                bail!("下載的內容比預期大，已停止");
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n]).context("寫入暫存檔失敗")?;
            progress(done, release.size);
        }
        file.sync_all().ok();
        if done != release.size {
            bail!("下載不完整（{done} / {} bytes）", release.size);
        }
        let actual = hex(&hasher.finalize());
        if actual != release.sha256 {
            bail!("檔案雜湊不符，可能下載損毀或被竄改，已取消更新");
        }
        // 換成唯讀重開並一直鎖著：換檔時複製新檔不必跟寫入用的代號共用。
        // 關檔到重開之間檔案可能被動過，所以從重開的代號再算一次雜湊
        downloaded.file = None;
        let mut reopened = locked_options().read(true).open(&downloaded.path).context("重新開啟暫存檔失敗")?;
        let mut hasher = Sha256::new();
        loop {
            let n = reopened.read(&mut buf).context("讀取暫存檔失敗")?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        if hex(&hasher.finalize()) != release.sha256 {
            bail!("暫存檔在驗證後被改動，已取消更新");
        }
        downloaded.file = Some(reopened);
        Ok(())
    })();
    result.map(|()| downloaded)
}

/// 用下載好的檔案換掉正在執行的自己（Windows 會先把舊檔改名，結束後清掉）
pub fn install(downloaded: Downloaded) -> Result<()> {
    // self_replace 只用讀取的方式複製新檔，暫存檔以唯讀鎖著也不影響
    self_replace::self_replace(&downloaded.path).context("替換執行檔失敗（可能沒有寫入權限）")
}

/// 重新啟動時，新行程要等舊行程結束才開資料庫、清備份，免得兩邊同時寫
const WAIT_PID_ENV: &str = "HOSEE_WAIT_PID";

/// 用同樣的參數啟動新版；呼叫端接著要關掉自己
pub fn restart() -> Result<()> {
    let exe = std::env::current_exe().context("找不到執行檔位置")?;
    std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env(WAIT_PID_ENV, std::process::id().to_string())
        .spawn()
        .context("重新啟動失敗")?;
    Ok(())
}

/// 程式一開始呼叫：如果是更新後重新啟動的，先等舊版行程結束（最多 15 秒）
pub fn wait_for_previous() {
    let Some(pid) = std::env::var(WAIT_PID_ENV).ok().and_then(|v| v.parse::<u32>().ok()) else {
        return;
    };
    std::env::remove_var(WAIT_PID_ENV);
    #[cfg(windows)]
    unsafe {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(handle, 15_000);
            let _ = CloseHandle(handle);
        }
    }
    #[cfg(not(windows))]
    let _ = pid;
}

/// 介面用的更新狀態
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading { done: u64, total: u64 },
    /// 新版已裝好，等重新啟動
    Installed(String),
    Failed(String),
}

/// 背景執行的更新流程，介面每格讀 `state()` 畫出來
#[derive(Clone)]
pub struct Updater {
    state: Arc<Mutex<State>>,
    ctx: eframe::egui::Context,
}

impl Updater {
    pub fn new(ctx: eframe::egui::Context) -> Self {
        Self { state: Arc::new(Mutex::new(State::Idle)), ctx }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn set(&self, state: State) {
        *self.state.lock().unwrap() = state;
        self.ctx.request_repaint();
    }

    #[cfg(test)]
    pub fn set_for_test(&self, state: State) {
        self.set(state);
    }

    pub fn busy(&self) -> bool {
        matches!(self.state(), State::Checking | State::Downloading { .. })
    }

    pub fn reset(&self) {
        if !self.busy() {
            self.set(State::Idle);
        }
    }

    pub fn check(&self) {
        if self.busy() {
            return;
        }
        self.set(State::Checking);
        let this = self.clone();
        std::thread::spawn(move || {
            let state = match check() {
                Ok(Some(release)) => State::Available(release),
                Ok(None) => State::UpToDate,
                Err(e) => State::Failed(format!("{e:#}")),
            };
            this.set(state);
        });
    }

    pub fn apply(&self, release: Release) {
        if self.busy() {
            return;
        }
        self.set(State::Downloading { done: 0, total: release.size });
        let this = self.clone();
        std::thread::spawn(move || {
            let result = download(&release, &|done, total| {
                *this.state.lock().unwrap() = State::Downloading { done, total };
                this.ctx.request_repaint_after(Duration::from_millis(100));
            })
            .and_then(install);
            this.set(match result {
                Ok(()) => State::Installed(release.version),
                Err(e) => State::Failed(format!("{e:#}")),
            });
        });
    }
}

/// 命令列 `hosee --update`
pub fn run_cli() -> Result<()> {
    if ASSET_SUFFIX.is_none() {
        bail!("這個平台不支援自動更新");
    }
    println!("目前版本 v{CURRENT_VERSION}，正在檢查更新…");
    let Some(release) = check()? else {
        println!("已是最新版本");
        return Ok(());
    };
    println!("發現新版 v{}，下載 {}（{:.1} MB）…", release.version, release.asset_name, release.size as f64 / 1048576.0);
    install(download(&release, &|_, _| {})?)?;
    println!("已更新到 v{}，下次啟動就是新版", release.version);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "76264490118676811c7d4948e9d037fb808fa62de25202a7a509456f8152406a";

    fn json(tag: &str, asset: &str, digest: Option<&str>) -> String {
        let digest = digest.map(|d| format!(r#","digest":"{d}""#)).unwrap_or_default();
        format!(
            r#"{{"tag_name":"{tag}","body":" 新功能 ","html_url":"https://example/r","assets":[
                {{"name":"other.zip","size":1,"browser_download_url":"https://example/o"}},
                {{"name":"{asset}","size":1234,"browser_download_url":"https://example/a"{digest}}}]}}"#
        )
    }

    #[test]
    fn version_parse_and_compare() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.10.0"), Some((0, 10, 0)));
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("v1.2.3.4"), None);
        assert_eq!(parse_version("v1.2.3-beta"), None);
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }

    #[test]
    fn picks_matching_asset_with_digest() {
        let sha = format!("sha256:{}", HASH.to_uppercase());
        let release = pick_release(&json("v0.2.0", "hosee-0.2.0-windows-x64.exe", Some(&sha)), "0.1.0", "-windows-x64.exe")
            .unwrap()
            .unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(release.download_url, "https://example/a");
        assert_eq!(release.size, 1234);
        assert_eq!(release.sha256, HASH);
        assert_eq!(release.notes, "新功能");
    }

    #[test]
    fn same_or_older_is_up_to_date() {
        let sha = format!("sha256:{HASH}");
        let j = json("v0.1.0", "hosee-0.1.0-windows-x64.exe", Some(&sha));
        assert_eq!(pick_release(&j, "0.1.0", "-windows-x64.exe").unwrap(), None);
        assert_eq!(pick_release(&j, "0.2.0", "-windows-x64.exe").unwrap(), None);
        // 預覽版 tag 不更新
        let j = json("v0.3.0-rc1", "hosee-0.3.0-rc1-windows-x64.exe", Some(&sha));
        assert_eq!(pick_release(&j, "0.1.0", "-windows-x64.exe").unwrap(), None);
    }

    #[test]
    fn refuses_without_asset_or_digest() {
        let sha = format!("sha256:{HASH}");
        assert!(pick_release(&json("v0.2.0", "hosee-0.2.0-linux.tar.gz", Some(&sha)), "0.1.0", "-windows-x64.exe").is_err());
        assert!(pick_release(&json("v0.2.0", "hosee-0.2.0-windows-x64.exe", None), "0.1.0", "-windows-x64.exe").is_err());
        assert!(pick_release(&json("v0.2.0", "hosee-0.2.0-windows-x64.exe", Some("sha256:abc")), "0.1.0", "-windows-x64.exe").is_err());
    }

    #[test]
    fn download_timeout_scales_with_size() {
        assert_eq!(download_secs(1024), 300);
        assert_eq!(download_secs(15 * 1024 * 1024), 960);
    }

    #[test]
    fn temp_files_are_unique_and_new() {
        let (a, fa) = create_temp("0.0.0-test").unwrap();
        let (b, fb) = create_temp("0.0.0-test").unwrap();
        assert_ne!(a, b);
        drop(Downloaded { path: a.clone(), file: Some(fa) });
        drop(Downloaded { path: b.clone(), file: Some(fb) });
        assert!(!a.exists() && !b.exists());
    }

    #[test]
    fn hex_encoding() {
        assert_eq!(hex(&[0x00, 0xab, 0x0f]), "00ab0f");
        assert_eq!(hex(&Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
