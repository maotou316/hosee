//! 檔案關聯：把 hoSee 登記成影像檔的開啟程式。
//!
//! 只寫目前使用者的登錄（HKCU），不必系統管理員權限：
//! - `Software\Classes\hoSee.Image`、`hoSee.Archive`：ProgID，開啟指令是 `"hosee.exe" "%1"`
//! - `Software\Classes\.jpg\OpenWithProgids\hoSee.Image`：出現在「開啟檔案」的程式清單
//! - `Software\hoSee\Capabilities` ＋ `Software\RegisteredApplications\hoSee`：出現在 Windows「預設應用程式」
//! - `Software\Classes\Applications\hosee.exe`：「開啟檔案 → 選擇其他應用程式」用
//!
//! Windows 8 之後「預設」由使用者自己選（UserChoice 有雜湊保護，程式不能代設），
//! 所以登記完要開「預設應用程式」設定頁讓使用者按一下。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub const APP_NAME: &str = "hoSee";
pub const PROGID_IMAGE: &str = "hoSee.Image";
pub const PROGID_ARCHIVE: &str = "hoSee.Archive";
pub const PROGID_VIDEO: &str = "hoSee.Video";
const DEFAULT_EXE_NAME: &str = "hosee.exe";

/// 設定頁上的一組副檔名；`default_on` 是第一次打開設定頁時預設勾選的
pub struct Group {
    pub name: &'static str,
    pub exts: &'static [&'static str],
    pub default_on: bool,
}

pub const GROUPS: &[Group] = &[
    Group {
        name: "常用影像",
        exts: &["jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "dib", "webp", "tif", "tiff", "ico"],
        default_on: true,
    },
    Group {
        name: "HEIC／AVIF",
        exts: &["heic", "heif", "hif", "avif"],
        default_on: true,
    },
    Group {
        name: "其他影像格式",
        exts: &["apng", "jxl", "tga", "pnm", "pbm", "pgm", "ppm", "qoi", "hdr", "dds"],
        default_on: true,
    },
    Group {
        name: "相機 RAW",
        exts: &[
            "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "dng", "orf", "rw2", "raf", "pef", "srw", "x3f",
            "3fr", "iiq", "rwl", "mrw", "erf", "kdc", "dcr", "mos",
        ],
        default_on: false,
    },
    Group {
        name: "漫畫壓縮檔",
        exts: &["cbz", "zip"],
        default_on: false,
    },
    // 影片多半已經有慣用的播放器，預設不勾
    Group {
        name: "影片",
        exts: &["mp4", "m4v", "mov", "mkv", "avi", "wmv", "asf", "webm", "3gp", "3g2", "mts", "m2ts", "ts", "mpg", "mpeg"],
        default_on: false,
    },
];

/// 副檔名對應的 ProgID：壓縮檔另用一個，檔案類型名稱與圖示才分得開
pub fn progid_for(ext: &str) -> &'static str {
    if crate::archive::EXTENSIONS.contains(&ext) {
        PROGID_ARCHIVE
    } else if GROUPS.iter().any(|g| g.name == "影片" && g.exts.contains(&ext)) {
        PROGID_VIDEO
    } else {
        PROGID_IMAGE
    }
}

/// 所有可關聯的副檔名
pub fn all_exts() -> impl Iterator<Item = &'static str> {
    GROUPS.iter().flat_map(|g| g.exts.iter().copied())
}

/// 單一副檔名目前的狀態
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtState {
    /// 已登記 hoSee 可以開（在「開啟檔案」清單裡）
    pub registered: bool,
    /// 使用者已把 hoSee 選成預設程式
    pub default: bool,
}

/// 登錄位置（全在 HKCU 底下）；測試時換到獨立的子機碼，不碰真正的設定
#[derive(Clone, Debug)]
pub struct Registry {
    pub classes: String,
    pub app_key: String,
    pub registered_apps: String,
    pub file_exts: String,
    /// 執行檔的檔名（`Applications\<檔名>` 用）：Release 下載的檔名帶版本號，OTA 也沿用，所以不能寫死
    pub exe_name: String,
}

impl Default for Registry {
    fn default() -> Self {
        let exe_name = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| DEFAULT_EXE_NAME.to_owned());
        Self {
            classes: r"Software\Classes".into(),
            app_key: r"Software\hoSee".into(),
            registered_apps: r"Software\RegisteredApplications".into(),
            file_exts: r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts".into(),
            exe_name,
        }
    }
}

/// 雙擊檔案時執行的指令
pub fn open_command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

pub fn current_exe() -> Result<PathBuf> {
    std::env::current_exe().context("找不到目前執行檔的位置")
}

#[cfg(windows)]
mod imp {
    use super::*;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::{RegKey, RegValue};

    fn hkcu() -> RegKey {
        RegKey::predef(HKEY_CURRENT_USER)
    }

    fn open_read(path: &str) -> Option<RegKey> {
        hkcu().open_subkey_with_flags(path, KEY_READ).ok()
    }

    fn create(path: &str) -> Result<RegKey> {
        hkcu().create_subkey(path).map(|(k, _)| k).with_context(|| format!("無法寫入登錄 HKCU\\{path}"))
    }

    fn delete_tree(path: &str) {
        let _ = hkcu().delete_subkey_all(path);
    }

    fn delete_value(path: &str, name: &str) {
        if let Ok(key) = hkcu().open_subkey_with_flags(path, KEY_READ | KEY_WRITE) {
            let _ = key.delete_value(name);
        }
    }

    /// 機碼底下已經沒有子機碼和值就刪掉（`.jpg\OpenWithProgids` 這種別的程式也可能用的，空了才清）
    fn delete_if_empty(path: &str) {
        if let Some(key) = open_read(path) {
            if key.enum_keys().next().is_none() && key.enum_values().next().is_none() {
                let _ = hkcu().delete_subkey(path);
            }
        }
    }

    /// OpenWithProgids 的值依慣例是空的 REG_NONE
    fn empty_value() -> RegValue<'static> {
        RegValue { bytes: std::borrow::Cow::Borrowed(&[]), vtype: winreg::enums::RegType::REG_NONE }
    }

    impl Registry {
        fn ext_key(&self, ext: &str) -> String {
            format!(r"{}\.{ext}", self.classes)
        }

        fn capabilities(&self) -> String {
            format!(r"{}\Capabilities", self.app_key)
        }

        fn application(&self) -> String {
            format!(r"{}\Applications\{}", self.classes, self.exe_name)
        }

        /// 各副檔名目前的狀態
        pub fn state(&self, ext: &str) -> ExtState {
            let progid = progid_for(ext);
            let registered = open_read(&format!(r"{}\OpenWithProgids", self.ext_key(ext)))
                .is_some_and(|k| k.get_raw_value(progid).is_ok());
            // Windows 11 新版寫在 UserChoiceLatest\ProgId 子機碼，舊的 UserChoice 可能留著舊值，所以新的優先
            let choice = [r"UserChoiceLatest\ProgId", "UserChoiceLatest", "UserChoice"].iter().find_map(|name| {
                open_read(&format!(r"{}\.{ext}\{name}", self.file_exts)).and_then(|k| k.get_value::<String, _>("ProgId").ok())
            });
            let default = choice.is_some_and(|id| {
                id.eq_ignore_ascii_case(progid) || id.eq_ignore_ascii_case(&format!(r"Applications\{}", self.exe_name))
            });
            ExtState { registered, default }
        }

        /// 已登記的開啟指令（沒登記過是 None）；用來看是不是指到目前這份執行檔
        pub fn registered_command(&self) -> Option<String> {
            open_read(&format!(r"{}\{PROGID_IMAGE}\shell\open\command", self.classes))
                .or_else(|| open_read(&format!(r"{}\{PROGID_ARCHIVE}\shell\open\command", self.classes)))
                .or_else(|| open_read(&format!(r"{}\{PROGID_VIDEO}\shell\open\command", self.classes)))
                .and_then(|k| k.get_value::<String, _>("").ok())
        }

        /// 讓 `exts` 剛好是登記的副檔名：清單外的取消登記，清單內的（重新）登記並指到 `exe`。
        /// 清單是空的就把 hoSee 的登錄全部清掉。
        /// 先登記、成功了才取消清單外的，寫入中途失敗時原本的關聯還在。
        pub fn apply(&self, exe: &Path, exts: &[&str]) -> Result<()> {
            if !exts.is_empty() {
                self.register_app(exe)?;
                for ext in exts {
                    self.register_ext(ext)?;
                }
            }
            for ext in all_exts().filter(|e| !exts.contains(e)) {
                self.unregister_ext(ext);
            }
            if exts.is_empty() {
                self.remove_app();
            }
            notify_shell();
            Ok(())
        }

        /// 上次登記時的執行檔檔名（`Software\hoSee` 的 ExeName）；只認單純的 `*.exe` 檔名，免得刪到別的機碼
        fn recorded_exe_name(&self) -> Option<String> {
            open_read(&self.app_key)
                .and_then(|k| k.get_value::<String, _>("ExeName").ok())
                .filter(|n| !n.is_empty() && !n.contains(['\\', '/']) && n.to_ascii_lowercase().ends_with(".exe"))
        }

        /// 執行檔改過名（例如另外下載了帶新版本號的 exe）：舊檔名的 `Applications\<舊檔名>` 清掉
        fn remove_stale_application(&self) {
            if let Some(old) = self.recorded_exe_name().filter(|old| !old.eq_ignore_ascii_case(&self.exe_name)) {
                delete_tree(&format!(r"{}\Applications\{old}", self.classes));
            }
        }

        fn register_app(&self, exe: &Path) -> Result<()> {
            let command = open_command(exe);
            let icon = format!("\"{}\",0", exe.display());
            for (progid, name) in [(PROGID_IMAGE, "hoSee 影像"), (PROGID_ARCHIVE, "hoSee 漫畫壓縮檔"), (PROGID_VIDEO, "hoSee 影片")] {
                let base = format!(r"{}\{progid}", self.classes);
                create(&base)?.set_value("", &name)?;
                create(&format!(r"{base}\DefaultIcon"))?.set_value("", &icon)?;
                create(&format!(r"{base}\shell\open\command"))?.set_value("", &command)?;
            }
            let app = self.application();
            create(&app)?.set_value("FriendlyAppName", &APP_NAME)?;
            create(&format!(r"{app}\DefaultIcon"))?.set_value("", &icon)?;
            create(&format!(r"{app}\shell\open\command"))?.set_value("", &command)?;
            let caps = create(&self.capabilities())?;
            caps.set_value("ApplicationName", &APP_NAME)?;
            caps.set_value("ApplicationDescription", &"看圖軟體：縮圖秒開、快速檢視")?;
            caps.set_value("ApplicationIcon", &icon)?;
            // 新的都寫好了才清舊檔名的，中途失敗時舊的還能用
            self.remove_stale_application();
            create(&self.app_key)?.set_value("ExeName", &self.exe_name)?;
            create(&self.registered_apps)?.set_value(APP_NAME, &self.capabilities())?;
            Ok(())
        }

        fn register_ext(&self, ext: &str) -> Result<()> {
            let progid = progid_for(ext);
            create(&format!(r"{}\OpenWithProgids", self.ext_key(ext)))?.set_raw_value(progid, &empty_value())?;
            create(&format!(r"{}\FileAssociations", self.capabilities()))?.set_value(format!(".{ext}"), &progid)?;
            create(&format!(r"{}\SupportedTypes", self.application()))?.set_value(format!(".{ext}"), &"")?;
            Ok(())
        }

        fn unregister_ext(&self, ext: &str) {
            let with = format!(r"{}\OpenWithProgids", self.ext_key(ext));
            delete_value(&with, progid_for(ext));
            delete_if_empty(&with);
            delete_if_empty(&self.ext_key(ext));
            delete_value(&format!(r"{}\FileAssociations", self.capabilities()), &format!(".{ext}"));
            delete_value(&format!(r"{}\SupportedTypes", self.application()), &format!(".{ext}"));
        }

        fn remove_app(&self) {
            self.remove_stale_application();
            for progid in [PROGID_IMAGE, PROGID_ARCHIVE, PROGID_VIDEO] {
                delete_tree(&format!(r"{}\{progid}", self.classes));
            }
            delete_tree(&self.application());
            delete_tree(&self.app_key);
            delete_value(&self.registered_apps, APP_NAME);
        }
    }

    /// 通知檔案總管關聯改了，圖示與「開啟檔案」清單才會馬上更新
    fn notify_shell() {
        use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }

    /// 打開 Windows「預設應用程式」裡 hoSee 的頁面（舊版 Windows 不認得參數時會停在總表）
    pub fn open_default_apps() -> Result<()> {
        std::process::Command::new("explorer.exe")
            .arg(format!("ms-settings:defaultapps?registeredAppUser={APP_NAME}"))
            .spawn()
            .context("無法開啟 Windows 設定")?;
        Ok(())
    }
}

#[cfg(windows)]
pub use imp::open_default_apps;

#[cfg(not(windows))]
impl Registry {
    pub fn state(&self, _ext: &str) -> ExtState {
        ExtState::default()
    }
    pub fn registered_command(&self) -> Option<String> {
        None
    }
    pub fn apply(&self, _exe: &Path, _exts: &[&str]) -> Result<()> {
        anyhow::bail!("檔案關聯只支援 Windows")
    }
}

#[cfg(not(windows))]
pub fn open_default_apps() -> Result<()> {
    anyhow::bail!("檔案關聯只支援 Windows")
}

/// 命令列 `--associate [副檔名…]`：追加登記（已登記的保留），沒給副檔名就加上預設勾選的那幾組
pub fn run_cli(args: &[String]) -> Result<()> {
    let reg = Registry::default();
    let exe = current_exe()?;
    let added = cli_exts(args)?;
    let exts: Vec<&str> = all_exts().filter(|e| added.contains(e) || reg.state(e).registered).collect();
    reg.apply(&exe, &exts)?;
    println!("已登記 {} 種副檔名：{}", exts.len(), exts.join(" "));
    println!("要設成預設程式，請到 Windows「設定 → 應用程式 → 預設應用程式 → {APP_NAME}」選擇。");
    Ok(())
}

/// 命令列給的副檔名（可帶點、不分大小寫）；沒給就是預設勾選的那幾組
fn cli_exts(args: &[String]) -> Result<Vec<&'static str>> {
    if args.is_empty() {
        return Ok(GROUPS.iter().filter(|g| g.default_on).flat_map(|g| g.exts.iter().copied()).collect());
    }
    let wanted: Vec<String> = args.iter().map(|a| a.trim_start_matches('.').to_ascii_lowercase()).collect();
    if let Some(bad) = wanted.iter().find(|w| !all_exts().any(|e| e == w.as_str())) {
        anyhow::bail!("不支援關聯 .{bad}");
    }
    Ok(all_exts().filter(|e| wanted.iter().any(|w| w == e)).collect())
}

/// 命令列 `--unassociate`：清掉 hoSee 的所有關聯
pub fn run_cli_remove() -> Result<()> {
    Registry::default().apply(&current_exe()?, &[])?;
    println!("已移除 {APP_NAME} 的檔案關聯。");
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    /// 測試用的登錄位置：獨立子機碼，測完整個刪掉
    struct TestRegistry {
        root: String,
        reg: Registry,
    }

    impl TestRegistry {
        fn new(tag: &str) -> Self {
            let root = format!(r"Software\hoSeeTest-{}-{tag}", std::process::id());
            let reg = Registry {
                classes: format!(r"{root}\Classes"),
                app_key: format!(r"{root}\hoSee"),
                registered_apps: format!(r"{root}\RegisteredApplications"),
                file_exts: format!(r"{root}\FileExts"),
                exe_name: "hosee-9.9.9-windows-x64.exe".into(),
            };
            Self { root, reg }
        }
        fn key(&self, path: &str) -> Option<RegKey> {
            RegKey::predef(HKEY_CURRENT_USER).open_subkey(format!(r"{}\{path}", self.root)).ok()
        }
    }

    impl Drop for TestRegistry {
        fn drop(&mut self) {
            let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(&self.root);
        }
    }

    #[test]
    fn 每個副檔名都是程式支援的格式() {
        for ext in all_exts() {
            let path = PathBuf::from(format!("x.{ext}"));
            assert!(crate::decode::is_supported(&path) || crate::archive::EXTENSIONS.contains(&ext), ".{ext} 不支援");
        }
        assert_eq!(progid_for("cbz"), PROGID_ARCHIVE);
        assert_eq!(progid_for("jpg"), PROGID_IMAGE);
        assert_eq!(progid_for("mp4"), PROGID_VIDEO);
    }

    #[test]
    fn 命令列副檔名() {
        assert_eq!(cli_exts(&[".JPG".into(), "cbz".into()]).unwrap(), vec!["jpg", "cbz"]);
        assert!(cli_exts(&["exe".into()]).is_err());
        assert!(cli_exts(&[r"..\x".into()]).is_err());
        let default = cli_exts(&[]).unwrap();
        assert!(default.contains(&"jpg") && !default.contains(&"cr2") && !default.contains(&"zip"));
    }

    #[test]
    fn 登記_改選_全部移除() {
        let t = TestRegistry::new("apply");
        let reg = &t.reg;
        let exe = PathBuf::from(r"C:\測試\hosee.exe");
        assert_eq!(reg.state("jpg"), ExtState::default());
        assert_eq!(reg.registered_command(), None);

        // 別的程式也登記在 .jpg 底下：不能被我們清掉
        RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(format!(r"{}\.jpg\OpenWithProgids", reg.classes))
            .unwrap()
            .0
            .set_value("Other.Viewer", &"")
            .unwrap();

        reg.apply(&exe, &["jpg", "png", "cbz"]).unwrap();
        assert!(reg.state("jpg").registered);
        assert!(reg.state("cbz").registered);
        assert!(!reg.state("gif").registered);
        assert_eq!(reg.registered_command().as_deref(), Some(r#""C:\測試\hosee.exe" "%1""#));
        let caps = t.key(r"hoSee\Capabilities\FileAssociations").unwrap();
        assert_eq!(caps.get_value::<String, _>(".cbz").unwrap(), PROGID_ARCHIVE);
        assert_eq!(caps.get_value::<String, _>(".png").unwrap(), PROGID_IMAGE);
        assert_eq!(
            t.key("RegisteredApplications").unwrap().get_value::<String, _>(APP_NAME).unwrap(),
            reg.capabilities_for_test()
        );

        // 使用者在 Windows 把 .jpg 的預設選成 hoSee
        RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey(format!(r"{}\.jpg\UserChoice", reg.file_exts))
            .unwrap()
            .0
            .set_value("ProgId", &PROGID_IMAGE)
            .unwrap();
        assert_eq!(reg.state("jpg"), ExtState { registered: true, default: true });

        // Windows 11 新版：UserChoiceLatest\ProgId 子機碼才是現況，舊的 UserChoice 留著過時的值
        let png_choice = |name: &str, progid: &str| {
            RegKey::predef(HKEY_CURRENT_USER)
                .create_subkey(format!(r"{}\.png\{name}", reg.file_exts))
                .unwrap()
                .0
                .set_value("ProgId", &progid)
                .unwrap();
        };
        png_choice("UserChoice", "Other.Viewer");
        png_choice(r"UserChoiceLatest\ProgId", r"Applications\hosee-9.9.9-windows-x64.exe");
        assert!(reg.state("png").default);
        png_choice("UserChoice", PROGID_IMAGE);
        png_choice(r"UserChoiceLatest\ProgId", "Other.Viewer");
        assert!(!reg.state("png").default);

        // 改選：拿掉 png、加 gif
        reg.apply(&exe, &["jpg", "gif", "cbz"]).unwrap();
        assert!(!reg.state("png").registered);
        assert!(reg.state("gif").registered);
        assert!(t.key(r"Classes\.png").is_none(), "空掉的 .png 機碼要清掉");
        assert!(t.key(r"hoSee\Capabilities\FileAssociations").unwrap().get_value::<String, _>(".png").is_err());

        // 執行檔換了檔名再套用：舊檔名的 Applications 清掉
        let old_app = r"Classes\Applications\hosee-9.9.9-windows-x64.exe";
        assert!(t.key(old_app).is_some());
        let renamed = Registry { exe_name: "hosee-10.0.0-windows-x64.exe".into(), ..reg.clone() };
        renamed.apply(&exe, &["jpg", "gif", "cbz"]).unwrap();
        assert!(t.key(old_app).is_none(), "舊檔名的 Applications 要清掉");
        assert!(t.key(r"Classes\Applications\hosee-10.0.0-windows-x64.exe\SupportedTypes").is_some());
        // 記錄的檔名被竄改成路徑：不照著刪
        assert!(t.key("hoSee").is_some());
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(&reg.app_key, winreg::enums::KEY_WRITE)
            .unwrap()
            .set_value("ExeName", &r"..\..\Classes")
            .unwrap();
        renamed.apply(&exe, &["jpg", "gif", "cbz"]).unwrap();
        assert!(t.key("Classes").is_some());
        let reg = &renamed;

        // 全部取消：hoSee 自己的機碼清光，別人的值留著
        reg.apply(&exe, &[]).unwrap();
        assert!(!reg.state("jpg").registered);
        assert_eq!(reg.registered_command(), None);
        assert!(t.key(r"Classes\hoSee.Image").is_none());
        assert!(t.key("hoSee").is_none());
        assert!(t.key(r"Classes\Applications\hosee-10.0.0-windows-x64.exe").is_none());
        assert!(t.key("RegisteredApplications").unwrap().get_value::<String, _>(APP_NAME).is_err());
        let other = t.key(r"Classes\.jpg\OpenWithProgids").unwrap();
        assert!(other.get_raw_value("Other.Viewer").is_ok());
    }

    impl Registry {
        fn capabilities_for_test(&self) -> String {
            format!(r"{}\Capabilities", self.app_key)
        }
    }
}
