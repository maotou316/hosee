# hosee

用 Rust 寫的看圖軟體，架構參考 ACDSee：縮圖存進目錄資料庫、背景執行緒解碼、
檢視時預讀前後幾張、可以直接開單一檔案的快速檢視。

ACDSee 的分析與證據在 [docs/acdsee-analysis.md](docs/acdsee-analysis.md)。

## 建置與執行

```
cargo build --release
target\release\hosee.exe                    # 管理模式，開上次的資料夾
target\release\hosee.exe D:\photos          # 管理模式，開指定資料夾
target\release\hosee.exe D:\photos\a.jpg    # 快速檢視
target\release\hosee.exe D:\漫畫\第1集.cbz  # 直接瀏覽壓縮檔
target\release\hosee.exe --scan D:\photos -r  # 不開視窗，預先建立縮圖快取
target\release\hosee.exe --info a.jpg       # 尺寸與 EXIF
target\release\hosee.exe --stats            # 目錄資料庫統計
```

測試：`cargo test --release`（介面測試用 egui_kittest 在背景操作整個程式；
設定 `HOSEE_GUI_SHOTS=<資料夾>` 會把每個步驟的畫面存成 PNG）

支援格式：

- JPEG、PNG、GIF、BMP、TIFF、WebP、ICO、TGA、PNM、QOI、HDR、DDS
- GIF、動態 WebP、APNG 會播放動畫
- JPEG XL
- HEIC／HEIF／AVIF：透過 Windows 的編解碼器，需要裝「HEIF 影像延伸模組」「AV1 視訊延伸模組」（Windows 11 多半已內建）
- 相機 RAW（CR2、CR3、NEF、ARW、DNG、ORF、RW2、RAF 等）：讀檔案內嵌的 JPEG 預覽圖，很快；
  內嵌預覽太小時改用 Windows 的「RAW 影像延伸模組」。少數 DNG（例如部分手機拍的）只有小預覽圖，系統也只解得出那張，檢視時會比較糊
- zip／cbz 壓縮檔：當成唯讀資料夾瀏覽，連按兩下進入

## 操作

管理模式：左邊資料夾樹、中間縮圖格、右邊屬性（含 EXIF）。

| 按鍵 | 動作 |
|---|---|
| 方向鍵／PageUp／PageDown／Home／End | 移動選取 |
| Enter、連按兩下 | 開圖或進入資料夾 |
| Backspace | 上層資料夾 |
| Ctrl+滾輪 | 放大／縮小縮圖 |
| 點選、Ctrl／Shift+點選、拖曳框選、Ctrl+A | 選取（可多選） |
| 拖曳選取的檔案到資料夾（左邊樹狀或縮圖格裡的資料夾） | 移動；按住 Ctrl 放開是複製 |
| Alt+C／Alt+M | 複製／移動到資料夾（記得最近用過的資料夾） |
| F2 | 重新命名；多選時是批次改名 |
| Ctrl+C／Ctrl+V | 複製檔案（可貼到檔案總管）／貼上檔案或剪貼簿裡的影像（截圖會存成 PNG） |
| Ctrl+Z | 復原上一個檔案操作（刪除、移動、改名、複製、貼上、裁切、旋轉存回） |
| Ctrl+0…5 | 設定評等 |
| Delete | 移到資源回收筒（會先確認） |
| F5 | 重新整理（資料夾裡的檔案有變動時也會自動更新） |

工具列的「檔案」選單有上面這些操作，還有「尋找重複照片」：比對目前資料夾裡的照片，
縮放過、重新存檔、稍微調色過的也找得到；可以調整相似程度，一鍵勾選「每組只留解析度最高的一張」再一起刪除。

排序可以選「拍攝日期」（EXIF 的拍攝時間，沒有就用修改時間）；排序是修改日期或拍攝日期時，
勾「依日期分組」會一天一組、每組有標題。

批次改名的範本可以用 `{name}`（原檔名）、`{n}`（流水號，可設起始號碼與位數）、
`{date}`（拍攝日期 YYYYMMDD）、`{time}`（拍攝時間 HHMMSS），副檔名不變，改之前會先列出預覽並檢查撞名。

檢視模式：

| 按鍵 | 動作 |
|---|---|
| ←／→、PageUp／PageDown、空白鍵、滾輪 | 上一張／下一張 |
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

檢視模式上方有一排圖示工具列：返回、左轉、右轉、存回、裁切、檔案選單（滑鼠停在圖示上會顯示說明）。

裁切一律另存成 `原檔名_crop.副檔名`（已存在就接 `_crop2`…），原檔不動；旋轉過的圖會照畫面上的方向裁。
另存成 JPEG 或 PNG 時會帶上原檔的 EXIF（相機、拍攝時間、GPS…），方向欄位改回正常、拿掉舊的內嵌縮圖。
不能寫回的格式（ICO、GIF、HDR、DDS、PNM、RAW、HEIC 等）改存 PNG。

壓縮檔內的檔案是唯讀的：可以檢視、用「複製到資料夾」解出來，不能刪除、改名、移動或存回。

也可以把檔案或資料夾拖進視窗。

## 程式結構

| 檔案 | 內容 |
|---|---|
| `src/decode.rs` | `Decoder` trait 與各解碼器（標準格式、JPEG XL、RAW 預覽、WIC）、縮圖產生、動畫、裁切與旋轉存回 |
| `src/wic.rs` | Windows Imaging Component 解碼（HEIC／AVIF／RAW 後備） |
| `src/archive.rs` | zip／cbz 壓縮檔內瀏覽 |
| `src/exifedit.rs` | EXIF 編輯：方向欄位、拿掉內嵌縮圖、塞進 JPEG／PNG |
| `src/fileops.rs` | 複製、移動、改名與復原紀錄 |
| `src/clipboard.rs` | 剪貼簿（檔案清單、影像） |
| `src/dupes.rs` | 重複照片偵測（dHash） |
| `src/catalog.rs` | SQLite 目錄資料庫：資料夾、資產、縮圖、評等、拍攝時間、相似度雜湊、設定 |
| `src/loader.rs` | 背景解碼執行緒：全圖預讀佇列與縮圖堆疊 |
| `src/meta.rs` | EXIF 讀取 |
| `src/scan.rs` | 命令列編目工具 |
| `src/app.rs` | 介面（egui） |

縮圖怎麼快：每張圖存 256px、1024px 兩級 JPEG 縮圖，縮圖格不大時只讀小的；JPEG 第一次建縮圖時直接解成 1/2～1/8 大小，不解完整像素。
大量照片可以先跑 `hosee --scan <資料夾> -r` 把縮圖建好。

目錄資料庫位置：`%LOCALAPPDATA%\hosee\catalog.db`。刪掉它只會失去縮圖快取與評等，不影響圖檔。
