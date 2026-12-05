# hoSee

用 Rust 寫的 Windows 看圖軟體，架構參考 ACDSee：縮圖存進目錄資料庫、背景執行緒解碼、檢視時預讀前後幾張，也能直接開單一檔案做快速檢視。

> ACDSee 的架構分析與證據見 [docs/acdsee-analysis.md](docs/acdsee-analysis.md)。

## 特色

- **縮圖秒開**：每張圖存 256px、1024px 兩級 JPEG 縮圖到 SQLite 目錄資料庫，第二次進資料夾直接讀快取。
- **JPEG 縮小解碼**：第一次建縮圖時直接解成 1/2～1/8 大小，不解完整像素。
- **背景編目**：進入資料夾後，背景執行緒自動把整個資料夾的縮圖建好（狀態列顯示剩餘張數），不受評等篩選影響。
- **預讀快取**：檢視模式會先解好前後幾張，翻頁不等待。
- **看影片**：影片和照片一起列在縮圖格（取影片 10% 處的畫面當縮圖，右下角標長度），連按兩下就播放，有聲音。
  控制列有播放／暫停、進度條、音量與靜音；空白鍵或點畫面播放暫停，Shift+←／→ 倒退／快轉 5 秒，↑／↓ 音量，M 靜音，←／→ 照樣換上一個／下一個檔案。
  手機直拍的影片會自動轉正。
- **管理功能**：排序（含拍攝日期、依日期分組）、評等（0～5 星）與篩選、框選多選、刪除到資源回收筒或永久刪除、裁切另存。
- **檔案操作**：複製／移動到資料夾（可拖曳，也能拖出視窗放到檔案總管、桌面或其他程式）、改名與批次改名、剪貼簿剪下／複製／貼上（跟檔案總管互通），都能用 Ctrl+Z 復原（含從資源回收筒還原）。
- **自動重新整理**：資料夾裡的檔案被其他程式改動時自動重新整理。
- **線上更新（OTA）**：啟動時背景檢查 GitHub Releases 有沒有新版，下載後驗證 SHA-256、替換執行檔並重新啟動；檔案選單可手動「檢查更新…」，自動檢查可在「設定…」關掉。
- **設定頁面**：檔案選單「設定…」（Ctrl+,）：縮圖大小、排序、自動檢查更新、檔案關聯、縮圖快取（看大小、清除）。
- **檔案關聯**：在設定頁勾選要用 hoSee 開啟的副檔名（常用影像、HEIC／AVIF、RAW、cbz、影片等；影片預設不勾），只寫目前使用者的登錄，不需要系統管理員權限；Windows 不允許程式自己設成預設，按「設為預設程式…」會打開 Windows 的預設應用程式頁面讓你選 hoSee。
- **尋找重複照片**：縮放過、重新存檔過的也認得出來。
- **EXIF**：屬性面板與檢視模式的資訊面板都會顯示。
- **命令列工具**：不開視窗也能預建縮圖快取、查 EXIF、看資料庫統計。

支援格式：

- JPEG、PNG、GIF、BMP、TIFF、WebP、ICO、TGA、PNM、QOI、HDR、DDS
- GIF、動態 WebP、APNG 會播放動畫
- JPEG XL
- HEIC／HEIF／AVIF：透過 Windows 的編解碼器，需要裝「HEIF 影像延伸模組」「AV1 視訊延伸模組」（Windows 11 多半已內建）
- 相機 RAW（CR2、CR3、NEF、ARW、DNG、ORF、RW2、RAF 等）：讀檔案內嵌的 JPEG 預覽圖，很快；
  內嵌預覽太小時改用 Windows 的「RAW 影像延伸模組」。少數 DNG（例如部分手機拍的）只有小預覽圖，系統也只解得出那張，檢視時會比較糊
- zip／cbz 壓縮檔：當成唯讀資料夾瀏覽，連按兩下進入
- 影片（MP4、MOV、M4V、MKV、AVI、WMV、WebM、3GP、MTS／M2TS、MPG 等）：透過 Windows 的 Media Foundation 播放，
  能播哪些編碼取決於系統裝的解碼器：H.264、AAC 內建；HEVC（新款手機常用）要裝「HEVC 視訊延伸模組」，
  VP9、AV1 要裝對應的延伸模組。壓縮檔裡的影片不支援

## 建置

需要 Rust 1.79 以上（stable 即可）。SQLite 已內建（`rusqlite` 的 `bundled`），不必另外安裝。

```powershell
git clone https://github.com/maotou316/hosee.git
cd hosee
cargo build --release
```

產出的執行檔在 `target\release\hosee.exe`。

程式圖示在 `assets/`：`hosee.ico` 由 build.rs 嵌進 exe（需要 Windows SDK 的 rc.exe，裝 Visual Studio 的 C++ 工具時會一起裝），`icon.png` 是視窗圖示；要改圖示就改 `assets/make_icon.py` 後執行 `python assets/make_icon.py`。release 版不會跳出主控台視窗；用命令列選項時會接回原本的主控台輸出。

> dev 版的相依套件也開了 O3，因為影像解碼沒最佳化時慢到無法使用。

測試：

```powershell
cargo test --release
```

介面測試用 egui_kittest 在背景操作整個程式；設定 `HOSEE_GUI_SHOTS=<資料夾>` 會把每個步驟的畫面存成 PNG。

## 使用方式

以下範例的 `hosee` 指的是 `.\target\release\hosee.exe`（或把該資料夾加進 `PATH`）。

```powershell
hosee                          # 管理模式，開上次的資料夾
hosee D:\photos                # 管理模式，開指定資料夾
hosee D:\photos\a.jpg          # 快速檢視：直接全視窗顯示，可前後翻同資料夾的圖
hosee D:\photos\clip.mp4       # 直接播放影片
hosee D:\漫畫\第1集.cbz         # 直接瀏覽壓縮檔
hosee --scan D:\photos -r      # 不開視窗，預先建立縮圖快取（-r 含子資料夾）
hosee --info a.jpg             # 顯示尺寸與 EXIF
hosee --stats                  # 顯示目錄資料庫統計
hosee --update                 # 檢查並下載安裝新版
hosee --associate              # 追加登記成影像檔的開啟程式（已登記的保留；沒給副檔名就加常用格式，也可指定：--associate cr2 nef）
hosee --unassociate            # 移除檔案關聯
hosee --version                # 顯示版本
hosee --help                   # 顯示用法
```

也可以把檔案或資料夾直接拖進視窗。照片很多時，建議先跑一次 `hosee --scan <資料夾> -r`，之後瀏覽就不必等縮圖。

## 操作

### 管理模式

左邊資料夾樹、中間縮圖格、右邊屬性（含 EXIF）。上方工具列有上層、重新整理、「檔案」選單、路徑輸入框（可貼資料夾或檔案路徑後按 Enter）、排序、依日期分組、評等篩選、縮圖大小滑桿。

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
| 拖曳選取的檔案到資料夾（左邊樹狀或縮圖格裡的資料夾） | 移動；按住 Ctrl 放開是複製 |
| 拖曳選取的檔案出視窗 | 放到檔案總管、桌面或其他程式，跟從檔案總管拖一樣（同磁碟是移動、跨磁碟是複製，按住 Ctrl／Shift 可切換） |
| Alt+C／Alt+M | 複製／移動到資料夾（記得最近用過的資料夾） |
| F2 | 重新命名；多選時是批次改名 |
| Ctrl+X／Ctrl+C／Ctrl+V | 剪下／複製檔案（可貼到檔案總管）／貼上檔案或剪貼簿裡的影像（截圖會存成 PNG） |
| Ctrl+Z | 復原上一個檔案操作（移到資源回收筒、移動、改名、複製、貼上、裁切、旋轉存回） |
| Delete | 直接移到資源回收筒（不確認，Ctrl+Z 可以還原） |
| Shift+Delete | 永久刪除（會先確認；只選了空資料夾則免確認；無法復原） |
| F5 | 重新整理（資料夾裡的檔案有變動時也會自動更新） |

- 空資料夾在縮圖格以灰色標示，zip／cbz 壓縮檔以 📦 標示。
- 排序可以選「拍攝日期」（EXIF 的拍攝時間，沒有就用修改時間）；排序是修改日期或拍攝日期時，勾「依日期分組」會一天一組、每組有標題。
- 批次改名的範本可以用 `{name}`（原檔名）、`{n}`（流水號，可設起始號碼與位數）、`{date}`（拍攝日期 YYYYMMDD）、`{time}`（拍攝時間 HHMMSS），副檔名不變，改之前會先列出預覽並檢查撞名。
- 「檔案」選單有上面這些操作，還有「尋找重複照片」：比對目前資料夾裡的照片，可以調整相似程度，一鍵勾選「每組只留解析度最高的一張」再一起移到資源回收筒。
- 壓縮檔內的檔案是唯讀的：可以檢視、用「複製到資料夾」解出來，不能刪除、改名、移動或存回。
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
| R／L | 順時針／逆時針旋轉 |
| Ctrl+S | 把旋轉存回檔案：JPEG 只改 EXIF 方向欄位，畫質完全不變；HEIC、AVIF 等交給 Windows 改方向欄位，也不重新編碼；PNG、BMP、TIFF、WebP 等重新存檔（無失真） |
| Ctrl+C | 複製影像（照畫面上的方向） |
| F、F11 | 全螢幕 |
| I | 資訊面板 |
| Esc、Enter、連按兩下 | 回管理模式（有框選時 Esc 先取消框選） |

上方有一排圖示工具列：返回、左轉、右轉、存回、裁切、檔案選單（滑鼠停在圖示上會顯示說明）。

### 裁切

- 一律另存成 `原檔名_crop.副檔名`（已存在就接 `_crop2`…），**原檔不動**。
- 旋轉過的圖會照畫面上的方向裁。
- 另存成 JPEG 或 PNG 時會帶上原檔的 EXIF（相機、拍攝時間、GPS…），方向欄位改回正常、拿掉舊的內嵌縮圖。
- 不能寫回的格式（ICO、GIF、HDR、DDS、PNM、RAW、HEIC 等）改存 PNG。

## 資料存放位置

目錄資料庫：`%LOCALAPPDATA%\hosee\catalog.db`，存放縮圖快取、評等、拍攝時間、相似度雜湊與設定（上次開的資料夾、縮圖大小等）。
裁切、旋轉存回之前的原檔備份放在 `%LOCALAPPDATA%\hosee\undo\`，供 Ctrl+Z 使用，下次啟動時清掉。

刪掉它只會失去縮圖快取、評等與設定，**不影響任何圖檔**。

## 程式結構

| 檔案 | 內容 |
|---|---|
| `src/main.rs` | 進入點、命令列選項解析 |
| `src/app.rs` | 介面（egui）：管理模式、檢視模式、刪除與裁切、各種對話框 |
| `src/decode.rs` | `Decoder` trait 與各解碼器（標準格式、JPEG XL、RAW 預覽、WIC）、縮圖產生、動畫、裁切與旋轉存回 |
| `src/wic.rs` | Windows Imaging Component 解碼（HEIC／AVIF／RAW 後備）與方向欄位寫回 |
| `src/archive.rs` | zip／cbz 壓縮檔內瀏覽 |
| `src/exifedit.rs` | EXIF 編輯：方向欄位、拿掉內嵌縮圖、塞進 JPEG／PNG |
| `src/fileops.rs` | 複製、移動、改名與復原紀錄 |
| `src/clipboard.rs` | 剪貼簿（檔案清單、影像） |
| `src/dupes.rs` | 重複照片偵測（dHash） |
| `src/loader.rs` | 背景解碼執行緒：全圖預讀佇列、縮圖堆疊、背景編目 |
| `src/catalog.rs` | SQLite 目錄資料庫：資料夾、資產、縮圖、評等、拍攝時間、相似度雜湊、設定 |
| `src/meta.rs` | EXIF 讀取 |
| `src/scan.rs` | 命令列編目與統計 |
| `src/update.rs` | OTA 線上更新：查 GitHub Releases、下載驗證、替換執行檔 |

主要相依套件：[eframe/egui](https://github.com/emilk/egui)（介面）、[image](https://github.com/image-rs/image)（解碼）、[jpeg-decoder](https://github.com/image-rs/jpeg-decoder)（JPEG 縮小解碼）、[rusqlite](https://github.com/rusqlite/rusqlite)（目錄資料庫）、[kamadak-exif](https://github.com/kamadak/exif-rs)（EXIF）、[trash](https://github.com/Byron/trash-rs)（資源回收筒）。
