//! 檔案操作：複製／移動到資料夾、單張與批次改名，以及每個操作的復原紀錄。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transfer {
    Copy,
    Move,
}

impl Transfer {
    pub fn verb(self) -> &'static str {
        match self {
            Transfer::Copy => "複製",
            Transfer::Move => "移動",
        }
    }
}

/// 一個可以復原的操作。
#[derive(Clone, Debug)]
pub enum Undo {
    /// 移動或改名：（原路徑, 新路徑），復原時搬回去
    Moved(Vec<(PathBuf, PathBuf)>),
    /// 新產生的檔案（複製、貼上、裁切），復原時移到資源回收筒
    Created(Vec<PathBuf>),
    /// 移到資源回收筒的檔案，復原時從回收筒還原
    Trashed(Vec<PathBuf>),
    /// 檔案內容被覆寫（旋轉存回），`backup` 是覆寫前的備份
    Replaced { path: PathBuf, backup: PathBuf },
}

impl Undo {
    pub fn describe(&self) -> String {
        match self {
            Undo::Moved(list) => format!("移動／改名 {} 個檔案", list.len()),
            Undo::Created(list) => format!("新增 {} 個檔案", list.len()),
            Undo::Trashed(list) => format!("刪除 {} 個檔案", list.len()),
            Undo::Replaced { path, .. } => format!("修改 {}", file_name(path)),
        }
    }

    /// 執行復原，回傳受影響的路徑（之後要從畫面、目錄資料庫裡更新的）。
    pub fn revert(self) -> Result<Vec<PathBuf>> {
        match self {
            Undo::Moved(list) => {
                // 反過來做：先把新路徑搬回原處。用改名計畫的兩階段搬法，處理互換名稱的情形
                let back: Vec<(PathBuf, PathBuf)> = list.iter().map(|(from, to)| (to.clone(), from.clone())).collect();
                for (_, to) in &back {
                    ensure!(!to.exists() || back.iter().any(|(f, _)| same_path(f, to)), "{} 已經有同名檔案，無法搬回", to.display());
                }
                apply_moves(&back)?;
                Ok(list.into_iter().flat_map(|(a, b)| [a, b]).collect())
            }
            Undo::Created(list) => {
                let existing: Vec<PathBuf> = list.into_iter().filter(|p| p.exists()).collect();
                if !existing.is_empty() {
                    trash::delete_all(&existing).context("無法移到資源回收筒")?;
                }
                Ok(existing)
            }
            Undo::Trashed(list) => {
                restore_from_trash(&list)?;
                Ok(list)
            }
            Undo::Replaced { path, backup } => {
                std::fs::copy(&backup, &path).with_context(|| format!("無法還原 {}", path.display()))?;
                let _ = std::fs::remove_file(&backup);
                Ok(vec![path])
            }
        }
    }

    /// 這筆紀錄復原時會寫到 `gone`（或它底下）的路徑嗎？永久刪除後要把這種紀錄丟掉，
    /// 免得復原時把已經永久刪除的檔案又變回來。
    pub fn touches(&self, gone: &Path) -> bool {
        match self {
            Undo::Moved(list) => list.iter().any(|(from, to)| from.starts_with(gone) || to.starts_with(gone)),
            Undo::Created(list) => list.iter().any(|p| p.starts_with(gone)),
            Undo::Trashed(_) => false,
            Undo::Replaced { path, .. } => path.starts_with(gone),
        }
    }

    /// 這筆紀錄不再需要時（被擠出復原堆疊），清掉它留下的備份檔。
    pub fn discard(&self) {
        if let Undo::Replaced { backup, .. } = self {
            let _ = std::fs::remove_file(backup);
        }
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Windows 的路徑不分大小寫。
pub fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
}

/// 找一個不衝突的檔名：`a.jpg` 已存在就用 `a (2).jpg`、`a (3).jpg`…（跟檔案總管一樣）。
pub fn unique_dest(dir: &Path, name: &str, taken: &HashSet<String>) -> PathBuf {
    let path = Path::new(name);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1u32..)
        .map(|n| if n == 1 { name.to_owned() } else { format!("{stem} ({n}){ext}") })
        .map(|candidate| dir.join(candidate))
        .find(|p| !p.exists() && !taken.contains(&p.to_string_lossy().to_lowercase()))
        .expect("檔名序號不會用完")
}

/// 搬一個檔案；跨磁碟機時 rename 會失敗，改成複製再刪除。
fn move_one(from: &Path, to: &Path) -> Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to).with_context(|| format!("無法複製到 {}", to.display()))?;
    if let Err(e) = std::fs::remove_file(from) {
        // 刪不掉原檔就把剛複製的拿掉，免得變成兩份
        let _ = std::fs::remove_file(to);
        bail!("無法移除原檔 {}：{e}", from.display());
    }
    Ok(())
}

/// 把檔案複製或移動到 `dest_dir`。同名檔案自動改成 `名稱 (2)`，不會覆蓋。
/// `read_member` 用來取得壓縮檔內的檔案內容（壓縮檔內只能複製，等於解壓縮出來）。
/// 回傳（成功的（原路徑, 新路徑））與失敗訊息。
pub fn transfer(
    paths: &[PathBuf],
    dest_dir: &Path,
    mode: Transfer,
    read_member: &dyn Fn(&Path) -> Option<Result<Vec<u8>>>,
) -> (Vec<(PathBuf, PathBuf)>, Vec<String>) {
    let mut done = Vec::new();
    let mut errors = Vec::new();
    let mut taken = HashSet::new();
    for src in paths {
        if mode == Transfer::Move && src.parent().is_some_and(|p| same_path(p, dest_dir)) {
            errors.push(format!("{}：已經在這個資料夾裡", file_name(src)));
            continue;
        }
        let dest = unique_dest(dest_dir, &file_name(src), &taken);
        taken.insert(dest.to_string_lossy().to_lowercase());
        let result = match (read_member(src), mode) {
            (Some(bytes), Transfer::Copy) => bytes.and_then(|b| std::fs::write(&dest, b).map_err(Into::into)),
            (Some(_), Transfer::Move) => Err(anyhow::anyhow!("壓縮檔內的檔案不能移動，只能複製")),
            (None, Transfer::Copy) => std::fs::copy(src, &dest).map(|_| ()).map_err(Into::into),
            (None, Transfer::Move) => move_one(src, &dest),
        };
        match result {
            Ok(()) => done.push((src.clone(), dest)),
            Err(e) => errors.push(format!("{}：{e:#}", file_name(src))),
        }
    }
    (done, errors)
}

// ───────────────────────── 改名 ─────────────────────────

/// Windows 檔名不能用的字元。
const BAD_CHARS: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

pub fn check_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    ensure!(!trimmed.is_empty(), "檔名不能空白");
    if let Some(c) = name.chars().find(|c| BAD_CHARS.contains(c) || c.is_control()) {
        bail!("檔名不能有「{c}」");
    }
    ensure!(!name.ends_with('.') && !name.ends_with(' '), "檔名結尾不能是句點或空白");
    Ok(())
}

/// 批次改名的一個檔案。
pub struct RenameInput {
    pub path: PathBuf,
    /// 拍攝時間（沒有 EXIF 就用修改時間），給 `{date}`／`{time}` 用
    pub time: chrono::NaiveDateTime,
}

/// 依範本算出新檔名（不含副檔名，副檔名維持原樣）。
/// 範本可用：`{name}` 原檔名、`{n}` 流水號、`{date}` 日期 YYYYMMDD、`{time}` 時間 HHMMSS。
pub fn render_template(template: &str, input: &RenameInput, seq: u32, digits: usize) -> String {
    let stem = input.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    template
        .replace("{name}", &stem)
        .replace("{n}", &format!("{seq:0digits$}"))
        .replace("{date}", &input.time.format("%Y%m%d").to_string())
        .replace("{time}", &input.time.format("%H%M%S").to_string())
}

/// 算出整批改名計畫，並先檢查：檔名合法、彼此不重複、不會撞到這批以外的既有檔案。
/// 沒有變的檔案不列入計畫。
pub fn plan_rename(inputs: &[RenameInput], template: &str, start: u32, digits: usize) -> Result<Vec<(PathBuf, PathBuf)>> {
    ensure!(template.contains("{n}") || template.contains("{name}") || inputs.len() <= 1, "多個檔案一起改名時，範本要有 {{n}} 或 {{name}}，否則會撞名");
    let sources: HashSet<String> = inputs.iter().map(|i| i.path.to_string_lossy().to_lowercase()).collect();
    let mut seen = HashSet::new();
    let mut plan = Vec::new();
    for (i, input) in inputs.iter().enumerate() {
        let ext = input.path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        let name = format!("{}{ext}", render_template(template, input, start + i as u32, digits));
        check_name(&name).with_context(|| format!("「{name}」"))?;
        let dest = input.path.with_file_name(&name);
        let key = dest.to_string_lossy().to_lowercase();
        ensure!(seen.insert(key.clone()), "改名後有兩個檔案都叫「{name}」");
        if dest == input.path {
            continue;
        }
        // 大小寫不同的同一個檔案（a.jpg → A.jpg）不算撞名
        ensure!(!dest.exists() || sources.contains(&key), "「{name}」已經存在");
        plan.push((input.path.clone(), dest));
    }
    Ok(plan)
}

/// 執行一批搬移／改名。先全部改成暫時檔名再改成目標名稱，
/// 這樣 a→b、b→a 這種互換也能成功；中途失敗會盡量還原。
pub fn apply_moves(plan: &[(PathBuf, PathBuf)]) -> Result<()> {
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    // 還原也要分兩段：先把已經改好的搬回暫時檔名，再全部搬回原名；
    // 否則 a↔b 互換到一半時，搬回 b 會蓋掉還沒搬走的那個檔案。目標已經有檔案就不動，寧可留著暫時檔
    let rollback = |staged: &[(PathBuf, PathBuf, PathBuf)], finished: usize| {
        let safe_move = |from: &Path, to: &Path| {
            if !to.exists() {
                let _ = move_one(from, to);
            }
        };
        for (_, tmp, to) in staged[..finished].iter().rev() {
            safe_move(to, tmp);
        }
        for (from, tmp, _) in staged.iter().rev() {
            safe_move(tmp, from);
        }
    };
    for (n, (from, to)) in plan.iter().enumerate() {
        let tmp = from.with_file_name(format!(".hosee-rename-{}-{n}.tmp", std::process::id()));
        if let Err(e) = move_one(from, &tmp) {
            rollback(&staged, 0);
            return Err(e.context(format!("無法改名 {}", from.display())));
        }
        staged.push((from.clone(), tmp, to.clone()));
    }
    for i in 0..staged.len() {
        let (_, tmp, to) = &staged[i];
        if let Err(e) = move_one(tmp, to) {
            rollback(&staged, i);
            return Err(e.context(format!("無法改名成 {}", to.display())));
        }
    }
    Ok(())
}

/// 是不是過一下再試就可能成功的錯誤（檔案被鎖住、權限不足）。
pub fn is_transient(e: &anyhow::Error) -> bool {
    // 32：檔案被其他程式使用中；33：檔案的一部分被鎖住
    e.chain().filter_map(|c| c.downcast_ref::<std::io::Error>()).any(|io| {
        io.kind() == std::io::ErrorKind::PermissionDenied || matches!(io.raw_os_error(), Some(32 | 33))
    })
}

/// 從資源回收筒把這些檔案還原到原處（同一路徑刪過好幾次的話取最後刪的那個）。
pub fn restore_from_trash(paths: &[PathBuf]) -> Result<()> {
    let items = trash::os_limited::list().context("讀不到資源回收筒")?;
    let mut chosen: Vec<trash::TrashItem> = Vec::new();
    for path in paths {
        let best = items
            .iter()
            .filter(|item| same_path(&item.original_path(), path))
            .max_by_key(|item| item.time_deleted)
            .with_context(|| format!("資源回收筒裡找不到 {}", path.display()))?;
        chosen.push(best.clone());
    }
    trash::os_limited::restore_all(chosen).map_err(|e| anyhow::anyhow!("還原失敗：{e}"))
}

/// 覆寫前的備份放這裡，給復原用。每個執行中的視窗各用一個子資料夾（以行程編號命名），
/// 開新視窗不會清到別的視窗還要用的備份；視窗關掉時清掉自己的。
pub fn backup_dir() -> PathBuf {
    backup_root().join(std::process::id().to_string())
}

fn backup_root() -> PathBuf {
    crate::catalog::Catalog::default_path().with_file_name("undo")
}

/// 清掉當掉或強制結束的視窗留下、超過一週沒動的備份。
pub fn clean_stale_backups() {
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    let own = backup_dir();
    for entry in std::fs::read_dir(backup_root()).into_iter().flatten().flatten() {
        let path = entry.path();
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > week);
        if old && path != own {
            let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        }
    }
}

/// 改寫檔案後（大小沒變、又在同一秒內）把修改時間往後推一秒，
/// 讓以（大小, 修改秒數）比對的縮圖快取看得出檔案換了內容。
pub fn bump_stamp_if_same(path: &Path, before: (u64, i64)) {
    let Ok(md) = std::fs::metadata(path) else { return };
    let secs = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
    if (md.len(), secs) != before {
        return;
    }
    let later = std::time::UNIX_EPOCH + std::time::Duration::from_secs((before.1 + 1).max(0) as u64);
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(later);
    }
}

pub fn make_backup(path: &Path) -> Result<PathBuf> {
    let dir = backup_dir();
    std::fs::create_dir_all(&dir)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let backup = dir.join(format!("{stamp}-{}", file_name(path)));
    std::fs::copy(path, &backup).with_context(|| format!("無法備份 {}", path.display()))?;
    Ok(backup)
}

/// 先寫到同資料夾的暫存檔再換掉原檔，寫到一半失敗也不會把原檔弄壞。
pub fn write_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(".hosee-{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).with_context(|| format!("無法寫入 {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        bail!("無法覆寫 {}：{e}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hosee-fileops-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn input(path: PathBuf) -> RenameInput {
        RenameInput { path, time: chrono::NaiveDate::from_ymd_opt(2024, 5, 6).unwrap().and_hms_opt(7, 8, 9).unwrap() }
    }

    #[test]
    fn 同名檔案自動加序號() {
        let dir = temp_dir("unique");
        std::fs::write(dir.join("a.jpg"), b"1").unwrap();
        std::fs::write(dir.join("a (2).jpg"), b"1").unwrap();
        assert_eq!(unique_dest(&dir, "b.jpg", &HashSet::new()), dir.join("b.jpg"));
        assert_eq!(unique_dest(&dir, "a.jpg", &HashSet::new()), dir.join("a (3).jpg"));
        let taken = HashSet::from([dir.join("a (3).jpg").to_string_lossy().to_lowercase()]);
        assert_eq!(unique_dest(&dir, "a.jpg", &taken), dir.join("a (4).jpg"));
        assert_eq!(unique_dest(&dir, "noext", &HashSet::new()), dir.join("noext"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 複製與移動_同名不覆蓋_可以復原() {
        let dir = temp_dir("transfer");
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.jpg"), b"A").unwrap();
        std::fs::write(src.join("b.jpg"), b"B").unwrap();
        std::fs::write(dst.join("a.jpg"), b"old").unwrap();
        let none = |_: &Path| None;

        let (done, errors) = transfer(&[src.join("a.jpg")], &dst, Transfer::Copy, &none);
        assert!(errors.is_empty());
        assert_eq!(done, [(src.join("a.jpg"), dst.join("a (2).jpg"))]);
        assert_eq!(std::fs::read(dst.join("a.jpg")).unwrap(), b"old");
        assert_eq!(std::fs::read(dst.join("a (2).jpg")).unwrap(), b"A");
        assert!(src.join("a.jpg").exists());

        let (done, _) = transfer(&[src.join("b.jpg")], &dst, Transfer::Move, &none);
        assert!(!src.join("b.jpg").exists());
        assert_eq!(std::fs::read(dst.join("b.jpg")).unwrap(), b"B");
        Undo::Moved(done).revert().unwrap();
        assert!(src.join("b.jpg").exists() && !dst.join("b.jpg").exists());

        // 移到原本的資料夾什麼都不做，但要說明原因
        let (done, errors) = transfer(&[src.join("b.jpg")], &src, Transfer::Move, &none);
        assert!(done.is_empty() && errors.len() == 1 && errors[0].contains("已經在"));
        // 來源不存在要回錯誤，不能當掉
        let (_, errors) = transfer(&[src.join("zzz.jpg")], &dst, Transfer::Copy, &none);
        assert_eq!(errors.len(), 1);
        // 壓縮檔內的檔案：複製是寫出內容，移動要拒絕
        let member = |_: &Path| Some(Ok(b"Z".to_vec()));
        let (done, _) = transfer(&[dir.join("x.zip").join("in.png")], &dst, Transfer::Copy, &member);
        assert_eq!(std::fs::read(&done[0].1).unwrap(), b"Z");
        let (_, errors) = transfer(&[dir.join("x.zip").join("in.png")], &dst, Transfer::Move, &member);
        assert_eq!(errors.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 批次改名範本() {
        let i = input(PathBuf::from(r"C:\p\IMG_0001.JPG"));
        assert_eq!(render_template("旅行_{n}", &i, 7, 3), "旅行_007");
        assert_eq!(render_template("{date}_{time}_{name}", &i, 1, 1), "20240506_070809_IMG_0001");
        assert_eq!(render_template("x{n}", &i, 12345, 3), "x12345");
    }

    #[test]
    fn 批次改名_檢查撞名與非法字元_互換也能成功() {
        let dir = temp_dir("rename");
        for n in ["a.jpg", "b.jpg", "c.png", "keep.jpg"] {
            std::fs::write(dir.join(n), n).unwrap();
        }
        let inputs: Vec<RenameInput> = ["a.jpg", "b.jpg", "c.png"].iter().map(|n| input(dir.join(n))).collect();

        let plan = plan_rename(&inputs, "p{n}", 1, 2).unwrap();
        assert_eq!(plan.iter().map(|(_, to)| file_name(to)).collect::<Vec<_>>(), ["p01.jpg", "p02.jpg", "p03.png"]);
        // 撞到這批以外的檔案
        assert!(plan_rename(&inputs[..1], "keep", 1, 1).is_err());
        // 沒有序號會互撞
        assert!(plan_rename(&inputs, "same", 1, 1).is_err());
        assert!(plan_rename(&inputs, "a{n}?", 1, 1).is_err());
        assert!(check_name("ok.jpg").is_ok() && check_name("bad.").is_err() && check_name("  ").is_err());

        // a↔b 互換
        let swap = vec![(dir.join("a.jpg"), dir.join("b.jpg")), (dir.join("b.jpg"), dir.join("a.jpg"))];
        apply_moves(&swap).unwrap();
        assert_eq!(std::fs::read(dir.join("a.jpg")).unwrap(), b"b.jpg");
        assert_eq!(std::fs::read(dir.join("b.jpg")).unwrap(), b"a.jpg");
        Undo::Moved(swap).revert().unwrap();
        assert_eq!(std::fs::read(dir.join("a.jpg")).unwrap(), b"a.jpg");

        // 只改大小寫不算撞名
        let plan = plan_rename(&[input(dir.join("c.png"))], "C", 1, 1).unwrap();
        apply_moves(&plan).unwrap();
        assert!(std::fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name() == "C.png"));

        // 目標被佔住時中途失敗要還原
        std::fs::create_dir(dir.join("blocked.jpg")).unwrap();
        let bad = vec![(dir.join("a.jpg"), dir.join("x.jpg")), (dir.join("b.jpg"), dir.join("blocked.jpg"))];
        assert!(apply_moves(&bad).is_err());
        assert!(dir.join("a.jpg").exists() && dir.join("b.jpg").exists() && !dir.join("x.jpg").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 覆寫與備份還原() {
        let dir = temp_dir("replace");
        let f = dir.join("r.jpg");
        std::fs::write(&f, b"before").unwrap();
        let backup = make_backup(&f).unwrap();
        write_replace(&f, b"after").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"after");
        Undo::Replaced { path: f.clone(), backup: backup.clone() }.revert().unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"before");
        assert!(!backup.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 互換改名做到一半失敗_還原後兩個檔案都在() {
        let dir = temp_dir("swapfail");
        std::fs::write(dir.join("a.jpg"), "A").unwrap();
        std::fs::write(dir.join("b.jpg"), "B").unwrap();
        std::fs::write(dir.join("c.jpg"), "C").unwrap();
        // a↔b 互換做完後，c 要搬到不存在的資料夾而失敗
        let plan = vec![
            (dir.join("a.jpg"), dir.join("b.jpg")),
            (dir.join("b.jpg"), dir.join("a.jpg")),
            (dir.join("c.jpg"), dir.join("沒有這個資料夾").join("c.jpg")),
        ];
        assert!(apply_moves(&plan).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("a.jpg")).unwrap(), "A");
        assert_eq!(std::fs::read_to_string(dir.join("b.jpg")).unwrap(), "B");
        assert_eq!(std::fs::read_to_string(dir.join("c.jpg")).unwrap(), "C");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3, "不留暫時檔");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 同一秒內改寫_修改時間往後推() {
        let dir = temp_dir("stamp");
        let f = dir.join("x.jpg");
        std::fs::write(&f, "1234").unwrap();
        let stamp = |p: &Path| {
            let md = std::fs::metadata(p).unwrap();
            (md.len(), md.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64)
        };
        let before = stamp(&f);
        std::fs::write(&f, "5678").unwrap();
        bump_stamp_if_same(&f, before);
        assert_ne!(stamp(&f), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 永久刪除會用到的路徑判斷() {
        let r = Undo::Replaced { path: PathBuf::from("C:/p/a.jpg"), backup: PathBuf::from("C:/b") };
        assert!(r.touches(Path::new("C:/p/a.jpg")) && r.touches(Path::new("C:/p")));
        assert!(!r.touches(Path::new("C:/q")));
        assert!(!Undo::Trashed(vec![PathBuf::from("C:/p/a.jpg")]).touches(Path::new("C:/p/a.jpg")));
    }

    #[test]
    fn 暫時性錯誤才重試() {
        let locked = anyhow::Error::from(std::io::Error::from_raw_os_error(32)).context("無法還原");
        assert!(is_transient(&locked));
        assert!(!is_transient(&anyhow::anyhow!("資源回收筒裡找不到 a.jpg")));
        let missing = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(!is_transient(&missing));
    }
}
