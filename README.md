# hosee

用 Rust 寫的 Windows 看圖軟體，架構參考 ACDSee：縮圖存進目錄資料庫、背景執行緒解碼、檢視時預讀前後幾張，也能直接開單一檔案做快速檢視。

> ACDSee 的架構分析與證據見 [docs/acdsee-analysis.md](docs/acdsee-analysis.md)。

## 特色

- **縮圖秒開**：每張圖存 256px、1024px 兩級 JPEG 縮圖到 SQLite 目錄資料庫，第二次進資料夾直接讀快取。
- **JPEG 縮小解碼**：第一次建縮圖時直接解成 1/2～1/8 大小，不解完整像素。
- **背景編目**：進入資料夾後，背景執行緒自動把整個資料夾的縮圖建好（狀態列顯示剩餘張數），不受評等篩選影響。
- **預讀快取**：檢視模式會先解好前後幾張，翻頁不等待。
- **管理功能**：排序、評等（0～5 星）與篩選、框選多選、刪除到資源回收筒或永久刪除、裁切另存。
- **EXIF**：屬性面板與檢視模式的資訊面板都會顯示。
- **命令列工具**：不開視窗也能預建縮圖快取、查 EXIF、看資料庫統計。

支援格式：JPEG、PNG、GIF（第一格）、BMP、TIFF、WebP、ICO、TGA、PNM、QOI、HDR、DDS。

## 建置

需要 Rust 1.79 以上（stable 即可）。SQLite 已內建（`rusqlite` 的 `bundled`），不必另外安裝。

```powershell
git clone https://github.com/maotou316/hosee.git
cd hosee
cargo build --release
```

產出的執行檔在 `target\release\hosee.exe`。release 版不會跳出主控台視窗；用命令列選項時會接回原本的主控台輸出。

> dev 版的相依套件也開了 O3，因為影像解碼沒最佳化時慢到無法使用。

測試：

```powershell
cargo test --release
```

## 使用方式

以下範例的 `hosee` 指的是 `.\target\release\hosee.exe`（或把該資料夾加進 `PATH`）。

```powershell
hosee                          # 管理模式，開上次的資料夾
hosee D:\photos                # 管理模式，開指定資料夾
hosee D:\photos\a.jpg          # 快速檢視：直接全視窗顯示，可前後翻同資料夾的圖
hosee --scan D:\photos -r      # 不開視窗，預先建立縮圖快取（-r 含子資料夾）
hosee --info a.jpg             # 顯示尺寸與 EXIF
hosee --stats                  # 顯示目錄資料庫統計
hosee --help                   # 顯示用法
```

也可以把檔案或資料夾直接拖進視窗。照片很多時，建議先跑一次 `hosee --scan <資料夾> -r`，之後瀏覽就不必等縮圖。

## 操作

### 管理模式

左邊資料夾樹、中間縮圖格、右邊屬性（含 EXIF）。上方工具列有上層、重新整理、路徑輸入框（可貼資料夾或檔案路徑後按 Enter）、排序、評等篩選、縮圖大小滑桿。

| 按鍵／滑鼠 | 動作 |
|---|---|
| 方向鍵、PageUp／PageDown、Home／End | 移動選取 |
| Enter、連按兩下 | 開圖或進入資料夾 |
| Backspace | 上層資料夾 |
| 滑鼠側鍵（上一頁／下一頁） | 回到上一個／下一個瀏覽過的資料夾 |
| Ctrl+點選 | 加選或取消選取單格 |
| Shift+點選 | 從焦點格連續選到這一格 |
| 在縮圖區拖曳左鍵 | 框選多格（按住 Ctrl／Shift 拖曳是加選） |
| Ctrl+A | 全選 |
| Ctrl+滾輪 | 放大／縮小縮圖 |
| Ctrl+0…5 | 設定評等 |
| Delete | 直接移到資源回收筒（不確認） |
| Shift+Delete | 永久刪除（會先確認；只選了空資料夾則免確認） |
| F5 | 重新整理 |

- 空資料夾在縮圖格以灰色標示。
- Delete 作用在最後點的那一區：點過左邊資料夾樹後按 Delete，刪的是**目前所在的資料夾**（刪完退回上層，磁碟根目錄不能刪）；點過縮圖格則刪除選取的項目。

### 檢視模式

| 按鍵／滑鼠 | 動作 |
|---|---|
| ←／→、PageUp／PageDown、空白鍵、滾輪 | 上一張／下一張 |
| Home／End | 第一張／最後一張 |
| Ctrl+滾輪、`+`／`-` | 縮放 |
| 0／1 | 適合視窗／原寸 |
| 左鍵拖曳 | 框選範圍（點一下或 Esc 取消） |
| Ctrl+R | 把框選範圍裁切並另存新檔 |
| 右鍵或中鍵拖曳 | 平移 |
| R／L | 順時針／逆時針旋轉（只影響顯示，不改檔案） |
| F、F11 | 全螢幕 |
| I | 資訊面板 |
| Esc、Enter、連按兩下 | 回管理模式（有框選時 Esc 先取消框選） |

上方有一排圖示工具列：返回、左轉、右轉、裁切（滑鼠停在圖示上會顯示說明）。

### 裁切

- 一律另存成 `原檔名_crop.副檔名`（已存在就接 `_crop2`…），**原檔不動**。
- 旋轉過的圖會照畫面上的方向裁。
- 另存的檔案不帶原本的 EXIF。
- 不能寫回的格式（ICO、GIF、HDR、DDS、PNM）改存 PNG。

## 資料存放位置

目錄資料庫：`%LOCALAPPDATA%\hosee\catalog.db`，存放縮圖快取、評等與設定（上次開的資料夾、縮圖大小等）。

刪掉它只會失去縮圖快取、評等與設定，**不影響任何圖檔**。

## 程式結構

| 檔案 | 內容 |
|---|---|
| `src/main.rs` | 進入點、命令列選項解析 |
| `src/app.rs` | 介面（egui）：管理模式、檢視模式、刪除與裁切 |
| `src/decode.rs` | `Decoder` trait 與內建解碼器、縮圖產生 |
| `src/loader.rs` | 背景解碼執行緒：全圖預讀佇列、縮圖堆疊、背景編目 |
| `src/catalog.rs` | SQLite 目錄資料庫：資料夾、資產、縮圖、評等、設定 |
| `src/meta.rs` | EXIF 讀取 |
| `src/scan.rs` | 命令列編目與統計 |

主要相依套件：[eframe/egui](https://github.com/emilk/egui)（介面）、[image](https://github.com/image-rs/image)（解碼）、[jpeg-decoder](https://github.com/image-rs/jpeg-decoder)（JPEG 縮小解碼）、[rusqlite](https://github.com/rusqlite/rusqlite)（目錄資料庫）、[kamadak-exif](https://github.com/kamadak/exif-rs)（EXIF）、[trash](https://github.com/Byron/trash-rs)（資源回收筒）。
