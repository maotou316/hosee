//! OTA 自動更新：查 GitHub Releases 最新版，下載對應平台的執行檔、驗證 SHA-256，
//! 換掉正在執行的自己，再重新啟動。
//!
//! 發佈端的約定（`.github/workflows/release.yml` 會照這個產生）：
//! - tag 叫 `v<版本>`，跟 Cargo.toml 的版本一致
//! - 附件叫 `hosee-<版本>-windows-x64.exe`，GitHub 會自動算附件的 `digest`（sha256）

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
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

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(Duration::from_secs(300)))
        .build()
        .into()
}

fn user_agent() -> String {
    format!("hosee/{CURRENT_VERSION}")
}

/// 查最新版；已是最新（或這個平台不支援）回傳 Ok(None)
pub fn check() -> Result<Option<Release>> {
    let Some(suffix) = ASSET_SUFFIX else {
        return Ok(None);
    };
    let mut response = agent()
        .get(LATEST_URL)
        .header("User-Agent", &user_agent())
        .header("Accept", "application/vnd.github+json")
        .call()
        .context("連不上 GitHub")?;
    let json = response.body_mut().read_to_string().context("讀取版本資料失敗")?;
    pick_release(&json, CURRENT_VERSION, suffix)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 下載到暫存檔並驗證大小與 SHA-256；`progress(已下載, 總共)`
pub fn download(release: &Release, progress: &dyn Fn(u64, u64)) -> Result<PathBuf> {
    let mut response = agent()
        .get(&release.download_url)
        .header("User-Agent", &user_agent())
        .call()
        .context("下載失敗")?;
    let path = std::env::temp_dir().join(format!("hosee-update-{}.exe", release.version));
    let result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&path).with_context(|| format!("無法建立 {}", path.display()))?;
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
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// 用下載好的檔案換掉正在執行的自己（Windows 會先把舊檔改名，結束後清掉）
pub fn install(downloaded: &Path) -> Result<()> {
    let result = self_replace::self_replace(downloaded).context("替換執行檔失敗（可能沒有寫入權限）");
    let _ = std::fs::remove_file(downloaded);
    result
}

/// 用同樣的參數重新啟動新版
pub fn restart() -> Result<()> {
    let exe = std::env::current_exe().context("找不到執行檔位置")?;
    std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .spawn()
        .context("重新啟動失敗")?;
    Ok(())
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
            .and_then(|path| install(&path));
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
    let path = download(&release, &|_, _| {})?;
    install(&path)?;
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
    fn hex_encoding() {
        assert_eq!(hex(&[0x00, 0xab, 0x0f]), "00ab0f");
        assert_eq!(hex(&Sha256::digest(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
