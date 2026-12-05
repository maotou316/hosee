//! 目錄資料庫（catalog）。
//!
//! ACDSee 的資料庫是一組 Visual FoxPro 的 DBF／CDX／FPT 檔，核心是
//! `Folder`、`Asset`、`Thumb1..3`、`Config` 幾張表，縮圖以 JPEG 存在 memo 欄位。
//! hosee 用同樣的資料模型，但改放在單一 SQLite 檔。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS config(
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS folder(
    folder_id INTEGER PRIMARY KEY,
    path      TEXT NOT NULL UNIQUE COLLATE NOCASE
);
CREATE TABLE IF NOT EXISTS asset(
    asset_id  INTEGER PRIMARY KEY,
    folder_id INTEGER NOT NULL REFERENCES folder(folder_id),
    name      TEXT NOT NULL COLLATE NOCASE,
    size      INTEGER NOT NULL DEFAULT -1,
    mtime     INTEGER NOT NULL DEFAULT 0,
    width     INTEGER NOT NULL DEFAULT 0,
    height    INTEGER NOT NULL DEFAULT 0,
    rating    INTEGER NOT NULL DEFAULT 0,
    UNIQUE(folder_id, name)
);
-- 舊版每個資產只有一張縮圖；它只是快取，直接丟掉重建
DROP TABLE IF EXISTS thumb;
-- 每個資產存多級縮圖（tier 0 小、1 大），對應 ACDSee 的 Thumb1／2／3 三張表
CREATE TABLE IF NOT EXISTS thumb_tier(
    asset_id INTEGER NOT NULL REFERENCES asset(asset_id) ON DELETE CASCADE,
    tier     INTEGER NOT NULL,
    width    INTEGER NOT NULL,
    height   INTEGER NOT NULL,
    quality  INTEGER NOT NULL,
    jpeg     BLOB NOT NULL,
    PRIMARY KEY(asset_id, tier)
);
-- 拍攝時間（EXIF，當地時間的秒數；沒有就是 NULL），檔案大小、修改時間對不上就失效
CREATE TABLE IF NOT EXISTS taken(
    asset_id INTEGER PRIMARY KEY REFERENCES asset(asset_id) ON DELETE CASCADE,
    size     INTEGER NOT NULL,
    mtime    INTEGER NOT NULL,
    taken    INTEGER
);
-- 找重複照片用的感知雜湊
CREATE TABLE IF NOT EXISTS phash(
    asset_id INTEGER PRIMARY KEY REFERENCES asset(asset_id) ON DELETE CASCADE,
    size     INTEGER NOT NULL,
    mtime    INTEGER NOT NULL,
    hash     INTEGER NOT NULL
);
-- 影片長度（毫秒），做縮圖時順便記下，縮圖格右下角顯示
CREATE TABLE IF NOT EXISTS duration(
    asset_id INTEGER PRIMARY KEY REFERENCES asset(asset_id) ON DELETE CASCADE,
    size     INTEGER NOT NULL,
    mtime    INTEGER NOT NULL,
    ms       INTEGER NOT NULL
);
";

/// 快取命中的縮圖。
pub struct CachedThumb {
    pub jpeg: Vec<u8>,
    /// 原圖尺寸
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub folders: u64,
    pub assets: u64,
    pub thumbs: u64,
    pub thumb_bytes: u64,
}

pub struct Catalog {
    conn: Mutex<Connection>,
    path: PathBuf,
}

/// 拆成（資料夾路徑, 檔名），兩者合起來是資產的鍵。
fn split(path: &Path) -> Option<(String, String)> {
    let dir = path.parent()?.to_string_lossy().into_owned();
    let name = path.file_name()?.to_string_lossy().into_owned();
    Some((dir, name))
}

fn folder_id(conn: &Connection, dir: &str) -> rusqlite::Result<i64> {
    conn.execute("INSERT OR IGNORE INTO folder(path) VALUES(?1)", [dir])?;
    conn.query_row("SELECT folder_id FROM folder WHERE path=?1", [dir], |r| r.get(0))
}

/// 取得（沒有就建立）資產編號。
fn asset_id(conn: &Connection, dir: &str, name: &str) -> rusqlite::Result<i64> {
    let fid = folder_id(conn, dir)?;
    conn.execute("INSERT OR IGNORE INTO asset(folder_id, name) VALUES(?1, ?2)", params![fid, name])?;
    conn.query_row("SELECT asset_id FROM asset WHERE folder_id=?1 AND name=?2", params![fid, name], |r| r.get(0))
}

/// 附在資產上、以檔案指紋判斷是否失效的值（拍攝時間、感知雜湊）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamped<T> {
    pub size: u64,
    pub mtime: i64,
    pub value: T,
}

impl Catalog {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("無法開啟目錄資料庫 {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn: Mutex::new(conn), path: db_path.to_path_buf() })
    }

    /// 預設位置：`%LOCALAPPDATA%\hosee\catalog.db`。
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("hosee").join("catalog.db")
    }

    /// 取快取縮圖。檔案大小或修改時間對不上就視為失效（檔案被改過）。
    pub fn get_thumb(&self, path: &Path, tier: u8, size: u64, mtime: i64) -> Option<CachedThumb> {
        let (dir, name) = split(path)?;
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT t.jpeg, a.width, a.height
               FROM asset a
               JOIN folder f ON f.folder_id = a.folder_id
               JOIN thumb_tier t ON t.asset_id = a.asset_id AND t.tier = ?5
              WHERE f.path = ?1 AND a.name = ?2 AND a.size = ?3 AND a.mtime = ?4",
            params![dir, name, size as i64, mtime, tier],
            |r| {
                Ok(CachedThumb {
                    jpeg: r.get(0)?,
                    width: r.get(1)?,
                    height: r.get(2)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    /// 只問「這個檔案的縮圖還有效嗎」，不把縮圖內容讀出來。背景編目用。
    pub fn has_thumb(&self, path: &Path, tier: u8, size: u64, mtime: i64) -> bool {
        let Some((dir, name)) = split(path) else {
            return false;
        };
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT 1
               FROM asset a
               JOIN folder f ON f.folder_id = a.folder_id
               JOIN thumb_tier t ON t.asset_id = a.asset_id AND t.tier = ?5
              WHERE f.path = ?1 AND a.name = ?2 AND a.size = ?3 AND a.mtime = ?4",
            params![dir, name, size as i64, mtime, tier],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    }

    /// 寫入（或覆寫）一張縮圖，同時更新資產的檔案指紋。評等會保留。
    #[allow(clippy::too_many_arguments)]
    pub fn put_thumb(
        &self,
        path: &Path,
        tier: u8,
        size: u64,
        mtime: i64,
        orig: (u32, u32),
        thumb: (u32, u32),
        quality: u8,
        jpeg: &[u8],
    ) -> Result<()> {
        let (dir, name) = split(path).context("路徑沒有檔名")?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let fid = folder_id(&tx, &dir)?;
        tx.execute(
            "INSERT INTO asset(folder_id, name, size, mtime, width, height)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(folder_id, name) DO UPDATE SET
                 size = excluded.size, mtime = excluded.mtime,
                 width = excluded.width, height = excluded.height",
            params![fid, name, size as i64, mtime, orig.0, orig.1],
        )?;
        let aid: i64 = tx.query_row(
            "SELECT asset_id FROM asset WHERE folder_id=?1 AND name=?2",
            params![fid, name],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO thumb_tier(asset_id, tier, width, height, quality, jpeg)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![aid, tier, thumb.0, thumb.1, quality, jpeg],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 一次取回整個資料夾的評等（鍵是小寫檔名）。
    pub fn ratings(&self, dir: &Path) -> HashMap<String, u8> {
        let dir = dir.to_string_lossy();
        let conn = self.conn.lock().unwrap();
        let mut out = HashMap::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT a.name, a.rating FROM asset a
               JOIN folder f ON f.folder_id = a.folder_id
              WHERE f.path = ?1 AND a.rating > 0",
        ) else {
            return out;
        };
        let rows = stmt.query_map([dir.as_ref()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u8>(1)?)));
        if let Ok(rows) = rows {
            for (name, rating) in rows.flatten() {
                out.insert(name.to_lowercase(), rating);
            }
        }
        out
    }

    pub fn set_rating(&self, path: &Path, rating: u8) -> Result<()> {
        let (dir, name) = split(path).context("路徑沒有檔名")?;
        let conn = self.conn.lock().unwrap();
        let fid = folder_id(&conn, &dir)?;
        conn.execute(
            "INSERT INTO asset(folder_id, name, rating) VALUES(?1, ?2, ?3)
             ON CONFLICT(folder_id, name) DO UPDATE SET rating = excluded.rating",
            params![fid, name, rating.min(5)],
        )?;
        Ok(())
    }

    /// 檔案被刪除後，把它的資產與縮圖一併移除。
    pub fn remove(&self, path: &Path) -> Result<()> {
        let (dir, name) = split(path).context("路徑沒有檔名")?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM asset WHERE name = ?2
                AND folder_id IN (SELECT folder_id FROM folder WHERE path = ?1)",
            params![dir, name],
        )?;
        Ok(())
    }

    /// 檔案改名或搬走：評等與縮圖跟著走。目的地原本有資料的話先清掉。
    pub fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let (from_dir, from_name) = split(from).context("路徑沒有檔名")?;
        let (to_dir, to_name) = split(to).context("路徑沒有檔名")?;
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let source: Option<i64> = tx
            .query_row(
                "SELECT a.asset_id FROM asset a JOIN folder f ON f.folder_id = a.folder_id WHERE f.path = ?1 AND a.name = ?2",
                params![from_dir, from_name],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(aid) = source {
            let fid = folder_id(&tx, &to_dir)?;
            // 只改大小寫時來源和目的地是同一筆，不能先刪
            tx.execute("DELETE FROM asset WHERE folder_id = ?1 AND name = ?2 AND asset_id <> ?3", params![fid, to_name, aid])?;
            tx.execute("UPDATE asset SET folder_id = ?1, name = ?2 WHERE asset_id = ?3", params![fid, to_name, aid])?;
        }
        tx.commit()?;
        Ok(())
    }

    fn stamped_map(&self, table: &str, column: &str, dir: &Path) -> HashMap<String, (u64, i64, Option<i64>)> {
        let dir = dir.to_string_lossy();
        let conn = self.conn.lock().unwrap();
        let mut out = HashMap::new();
        let sql = format!(
            "SELECT a.name, t.size, t.mtime, t.{column} FROM {table} t
               JOIN asset a ON a.asset_id = t.asset_id
               JOIN folder f ON f.folder_id = a.folder_id
              WHERE f.path = ?1"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return out;
        };
        let rows = stmt.query_map([dir.as_ref()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?)));
        if let Ok(rows) = rows {
            for (name, size, mtime, value) in rows.flatten() {
                out.insert(name.to_lowercase(), (size as u64, mtime, value));
            }
        }
        out
    }

    fn put_stamped(&self, table: &str, column: &str, path: &Path, size: u64, mtime: i64, value: Option<i64>) -> Result<()> {
        let (dir, name) = split(path).context("路徑沒有檔名")?;
        let conn = self.conn.lock().unwrap();
        let aid = asset_id(&conn, &dir, &name)?;
        conn.execute(
            &format!("INSERT OR REPLACE INTO {table}(asset_id, size, mtime, {column}) VALUES(?1, ?2, ?3, ?4)"),
            params![aid, size as i64, mtime, value],
        )?;
        Ok(())
    }

    /// 整個資料夾的拍攝時間快取（鍵是小寫檔名）。
    pub fn taken_map(&self, dir: &Path) -> HashMap<String, Stamped<Option<i64>>> {
        self.stamped_map("taken", "taken", dir).into_iter().map(|(k, (size, mtime, value))| (k, Stamped { size, mtime, value })).collect()
    }

    pub fn put_taken(&self, path: &Path, size: u64, mtime: i64, taken: Option<i64>) -> Result<()> {
        self.put_stamped("taken", "taken", path, size, mtime, taken)
    }

    /// 整個資料夾的感知雜湊快取（鍵是小寫檔名）。
    pub fn phash_map(&self, dir: &Path) -> HashMap<String, Stamped<u64>> {
        self.stamped_map("phash", "hash", dir)
            .into_iter()
            .filter_map(|(k, (size, mtime, value))| Some((k, Stamped { size, mtime, value: value? as u64 })))
            .collect()
    }

    pub fn put_phash(&self, path: &Path, size: u64, mtime: i64, hash: u64) -> Result<()> {
        self.put_stamped("phash", "hash", path, size, mtime, Some(hash as i64))
    }

    /// 影片長度（毫秒）；沒記過或檔案改過就是 None。
    pub fn get_duration(&self, path: &Path, size: u64, mtime: i64) -> Option<u64> {
        let (dir, name) = split(path)?;
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT d.ms FROM duration d
               JOIN asset a ON a.asset_id = d.asset_id
               JOIN folder f ON f.folder_id = a.folder_id
              WHERE f.path = ?1 AND a.name = ?2 AND d.size = ?3 AND d.mtime = ?4",
            params![dir, name, size as i64, mtime],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(|ms| ms.max(0) as u64)
    }

    pub fn put_duration(&self, path: &Path, size: u64, mtime: i64, ms: u64) -> Result<()> {
        self.put_stamped("duration", "ms", path, size, mtime, Some(ms as i64))
    }

    pub fn get_config(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM config WHERE key=?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_config(&self, key: &str, value: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO config(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        );
    }

    /// 資料庫檔案的位置
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 清掉所有縮圖快取（評等、拍攝時間等其他資料保留）。
    /// 不做 VACUUM：WAL 模式下它整段佔著寫鎖，背景編目與介面的寫入會卡住甚至失敗；
    /// 空出來的頁面之後重建縮圖時會重複使用。
    pub fn clear_thumbs(&self) -> Result<()> {
        self.conn.lock().unwrap().execute("DELETE FROM thumb_tier", [])?;
        Ok(())
    }

    pub fn stats(&self) -> Result<Stats> {
        let conn = self.conn.lock().unwrap();
        let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0));
        Ok(Stats {
            folders: count("SELECT COUNT(*) FROM folder")? as u64,
            assets: count("SELECT COUNT(*) FROM asset")? as u64,
            thumbs: count("SELECT COUNT(*) FROM thumb_tier")? as u64,
            thumb_bytes: count("SELECT COALESCE(SUM(LENGTH(jpeg)), 0) FROM thumb_tier")? as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hosee-cat-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("catalog.db")
    }

    #[test]
    fn 縮圖寫入後可讀回_指紋不符則失效() {
        let cat = Catalog::open(&temp_db("thumb")).unwrap();
        let p = Path::new(r"C:\photos\a.jpg");
        assert!(cat.get_thumb(p, 1, 100, 5).is_none());

        cat.put_thumb(p, 1, 100, 5, (4000, 3000), (256, 192), 80, b"jpegdata").unwrap();
        let hit = cat.get_thumb(p, 1, 100, 5).unwrap();
        assert_eq!(hit.jpeg, b"jpegdata");
        assert_eq!((hit.width, hit.height), (4000, 3000));

        // 路徑大小寫不同仍視為同一個檔案（Windows 檔案系統不分大小寫）
        assert!(cat.get_thumb(Path::new(r"c:\PHOTOS\A.JPG"), 1, 100, 5).is_some());
        // 大小或修改時間變了就是失效
        assert!(cat.get_thumb(p, 1, 101, 5).is_none());
        assert!(cat.get_thumb(p, 1, 100, 6).is_none());

        assert!(cat.has_thumb(p, 1, 100, 5));
        assert!(!cat.has_thumb(p, 0, 100, 5));
        assert!(!cat.has_thumb(p, 1, 100, 6));
        // 不同級別各存各的
        assert!(cat.get_thumb(p, 0, 100, 5).is_none());
        cat.put_thumb(p, 0, 100, 5, (4000, 3000), (64, 48), 80, b"small").unwrap();
        assert_eq!(cat.get_thumb(p, 0, 100, 5).unwrap().jpeg, b"small");
        assert_eq!(cat.get_thumb(p, 1, 100, 5).unwrap().jpeg, b"jpegdata");

        // 覆寫不會多出一筆
        cat.put_thumb(p, 1, 101, 6, (10, 10), (10, 10), 80, b"new").unwrap();
        assert_eq!(cat.get_thumb(p, 1, 101, 6).unwrap().jpeg, b"new");
        let s = cat.stats().unwrap();
        assert_eq!((s.folders, s.assets, s.thumbs, s.thumb_bytes), (1, 1, 2, 8));
    }

    #[test]
    fn 評等不會被重建縮圖洗掉_刪除會一併清縮圖() {
        let cat = Catalog::open(&temp_db("rating")).unwrap();
        let p = Path::new(r"C:\photos\b.png");
        cat.set_rating(p, 4).unwrap();
        cat.put_thumb(p, 1, 1, 1, (8, 8), (8, 8), 80, b"x").unwrap();
        assert_eq!(cat.ratings(Path::new(r"C:\photos")).get("b.png"), Some(&4));

        cat.set_rating(p, 9).unwrap(); // 超過上限會被夾到 5
        assert_eq!(cat.ratings(Path::new(r"C:\photos")).get("b.png"), Some(&5));

        cat.remove(p).unwrap();
        let s = cat.stats().unwrap();
        assert_eq!((s.assets, s.thumbs), (0, 0));
    }

    #[test]
    fn 改名帶著評等與縮圖走_拍攝時間與雜湊有指紋() {
        let cat = Catalog::open(&temp_db("rename")).unwrap();
        let (a, b) = (Path::new(r"C:\p\a.jpg"), Path::new(r"D:\q\b.jpg"));
        cat.set_rating(a, 3).unwrap();
        cat.put_thumb(a, 0, 5, 6, (8, 8), (8, 8), 80, b"x").unwrap();
        cat.put_taken(a, 5, 6, Some(1234)).unwrap();
        // 目的地原本有別的資料要被取代
        cat.set_rating(b, 1).unwrap();
        cat.rename(a, b).unwrap();
        assert_eq!(cat.ratings(Path::new(r"D:\q")).get("b.jpg"), Some(&3));
        assert!(cat.ratings(Path::new(r"C:\p")).is_empty());
        assert!(cat.get_thumb(b, 0, 5, 6).is_some());
        assert_eq!(cat.taken_map(Path::new(r"D:\q")).get("b.jpg"), Some(&Stamped { size: 5, mtime: 6, value: Some(1234) }));
        // 只改大小寫
        cat.rename(b, Path::new(r"D:\q\B.JPG")).unwrap();
        assert_eq!(cat.ratings(Path::new(r"D:\q")).get("b.jpg"), Some(&3));
        // 沒有資料的檔案改名不會出錯
        cat.rename(Path::new(r"C:\x.jpg"), Path::new(r"C:\y.jpg")).unwrap();

        cat.put_taken(a, 1, 2, None).unwrap();
        assert_eq!(cat.taken_map(Path::new(r"C:\p"))["a.jpg"].value, None);
        cat.put_phash(a, 1, 2, u64::MAX).unwrap();
        assert_eq!(cat.phash_map(Path::new(r"C:\p"))["a.jpg"], Stamped { size: 1, mtime: 2, value: u64::MAX });
        cat.remove(a).unwrap();
        assert!(cat.phash_map(Path::new(r"C:\p")).is_empty());
    }

    #[test]
    fn 設定可讀寫() {
        let cat = Catalog::open(&temp_db("config")).unwrap();
        assert_eq!(cat.get_config("last_dir"), None);
        // 清除縮圖快取：縮圖沒了，評等留著
        let p = Path::new(r"D:\q\a.jpg");
        cat.put_thumb(p, 0, 1, 1, (8, 8), (8, 8), 80, b"x").unwrap();
        cat.set_rating(p, 4).unwrap();
        assert_eq!(cat.stats().unwrap().thumbs, 1);
        cat.clear_thumbs().unwrap();
        assert_eq!(cat.stats().unwrap().thumbs, 0);
        assert!(cat.get_thumb(p, 0, 1, 1).is_none());
        assert_eq!(cat.ratings(Path::new(r"D:\q")).get("a.jpg"), Some(&4));
        cat.set_config("last_dir", "C:\\a");
        cat.set_config("last_dir", "C:\\b");
        assert_eq!(cat.get_config("last_dir").as_deref(), Some("C:\\b"));
    }
}
