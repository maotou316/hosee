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
target\release\hosee.exe --scan D:\photos -r  # 不開視窗，預先建立縮圖快取
target\release\hosee.exe --info a.jpg       # 尺寸與 EXIF
target\release\hosee.exe --stats            # 目錄資料庫統計
```

測試：`cargo test --release`

支援格式：JPEG、PNG、GIF（第一格）、BMP、TIFF、WebP、ICO、TGA、PNM、QOI、HDR、DDS。

## 操作

管理模式：左邊資料夾樹、中間縮圖格、右邊屬性（含 EXIF）。

| 按鍵 | 動作 |
|---|---|
| 方向鍵／PageUp／PageDown／Home／End | 移動選取 |
| Enter、連按兩下 | 開圖或進入資料夾 |
| Backspace | 上層資料夾 |
| Ctrl+滾輪 | 放大／縮小縮圖 |
| Ctrl+0…5 | 設定評等 |
| Delete | 直接移到資源回收筒（不確認） |
| Shift+Delete | 永久刪除，不進資源回收筒（會先確認） |
| F5 | 重新整理 |

檢視模式：

| 按鍵 | 動作 |
|---|---|
| ←／→、PageUp／PageDown、空白鍵、滾輪 | 上一張／下一張 |
| Ctrl+滾輪、`+`／`-` | 縮放 |
| 0／1 | 適合視窗／原寸 |
| 左鍵拖曳 | 框選範圍（點一下或 Esc 取消） |
| Ctrl+R | 把框選範圍裁切並另存新檔 |
| 右鍵或中鍵拖曳 | 平移 |
| R／L | 順時針／逆時針旋轉（只影響顯示，不改檔案） |
| F、F11 | 全螢幕 |
| I | 資訊面板 |
| Esc、Enter、連按兩下 | 回管理模式（有框選時 Esc 先取消框選） |

檢視模式上方有一排圖示工具列：返回、左轉、右轉、裁切（滑鼠停在圖示上會顯示說明）。

裁切一律另存成 `原檔名_crop.副檔名`（已存在就接 `_crop2`…），原檔不動；旋轉過的圖會照畫面上的方向裁。
另存的檔案不會帶原本的 EXIF。不能寫回的格式（ICO、GIF、HDR、DDS、PNM）改存 PNG。

也可以把檔案或資料夾拖進視窗。

## 程式結構

| 檔案 | 內容 |
|---|---|
| `src/decode.rs` | `Decoder` trait 與內建解碼器、縮圖產生 |
| `src/catalog.rs` | SQLite 目錄資料庫：資料夾、資產、縮圖、評等、設定 |
| `src/loader.rs` | 背景解碼執行緒：全圖預讀佇列與縮圖堆疊 |
| `src/meta.rs` | EXIF 讀取 |
| `src/scan.rs` | 命令列編目工具 |
| `src/app.rs` | 介面（egui） |

縮圖怎麼快：每張圖存 256px、1024px 兩級 JPEG 縮圖，縮圖格不大時只讀小的；JPEG 第一次建縮圖時直接解成 1/2～1/8 大小，不解完整像素。
大量照片可以先跑 `hosee --scan <資料夾> -r` 把縮圖建好。

目錄資料庫位置：`%LOCALAPPDATA%\hosee\catalog.db`。刪掉它只會失去縮圖快取與評等，不影響圖檔。
