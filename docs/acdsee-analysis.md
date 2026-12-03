# ACDSee 運作方式分析與證據

分析對象：本機安裝的「ACDSee 圖影工坊 2026 旗艦版」19.0.0.4366，
安裝於 `C:\Program Files\ACD Systems\ACDSee Ultimate\19.0`。

方法只有靜態檢視：安裝目錄清單、PE 匯入／匯出表、執行檔內字串、使用者資料目錄的檔案格式。
沒有執行、偵錯或反組譯 ACDSee，也沒有複製它的任何程式碼。
下面每一節先寫結論，再列出看到的證據；「推論」是由證據推得、沒有直接觀察到的部分。

> 本分析只取下列檔案當證據：`ACDSeeQVUltimate19.exe`（快速檢視器）、`PlugIns\*.apl`、目錄資料庫。

## 1. 多行程分工，不是單一大程式

| 執行檔 | 大小 | 角色 |
|---|---|---|
| `ACDSeeUltimate2026.exe` | 58 MB | 主程式（管理／檢視／編輯） |
| `ACDSeeQVUltimate19.exe` | 7.8 MB | 快速檢視器：連按兩下圖檔時啟動的輕量看圖視窗 |
| `ACDSeeIndexerUltimate19.exe` | 16 MB | 編目器：背景掃描資料夾、建縮圖與中繼資料 |
| `ACDSeeCommanderUltimate19.exe` | 8 MB | 常駐行程（分析時正在執行，PID 41436，無命令列參數） |
| `D3DBaseSlideShow.exe` | 5.7 MB | 幻燈片播放 |

快速檢視器內含字串 `/si "%s"`、`/develop "%s"`、`/edit "%s"`：
它要進入編輯或沖印時，是帶著檔案路徑去啟動主程式。

**推論**：把「看一張圖」做成獨立小程式，是它開圖快的主因——不必載入 58 MB 的主程式與資料庫。

**hosee 對應**：`hosee <影像檔>` 直接進檢視模式；`hosee --scan` 是不開視窗的編目工具。

## 2. 格式支援靠外掛（`.apl` 就是 DLL）

`PlugIns\` 有 37 個 `.apl`，檔名前綴分類：

- `ID_*`／`IDE_*`／`IE_*`：影像解碼（D）與編碼（E），如 `IDE_WEBP`、`IDE_JXL`、`IDE_AVIF`、`ID_HEIC`、`ID_DCRaw`（RAW）、`ID_PS`
- `AM_*`／`AX_*`：壓縮檔（`AM_ZIP`、`AX_RAR`、`am_cab`），可以直接瀏覽壓縮檔內的圖
- `CX_*`：指令擴充（上傳 Flickr、FTP、寄信）

`IDE_WEBP.apl` 的匯出表（REA Evidence `ev_4dc97f49…`，35 個匯出、完整）顯示統一介面：

```
IDP_Init  IDP_GetPlugInInfo  IDP_GetImageInfo  IDP_OpenImage(W)  IDP_GetPageInfo
IDP_PageDecode  IDP_PageDecodeStart  IDP_PageDecodeStep  IDP_PageDecodeStop
IDP_GetMetadataList  IDP_GetColorProfile(W)  IDP_CloseImage
IEP_Init  IEP_GetValidPixelFormats  IEP_ImageEncode(W)  IEP_ImageEncodeStart/Page/Finish  IEP_SetMetadataList(W)
```

`AM_ZIP.apl`（`ev_12ca8b44…`）則是 `AMP_OpenArchive`、`AMP_GetArchiveInfo`、`AMP_FileDecodeStart/Step/Stop`。

重點是 `PageDecodeStart／Step／Stop` 這組：解碼可以分段進行、隨時中止。
**推論**：使用者快速翻圖時，上一張還沒解完就能取消，這是翻圖不卡的關鍵。

快速檢視器的字串裡有 `Software\ACD Systems\PlugIns\V2`、`...\V2\Quarantine2`、`InfoCache\General`。
**推論**：外掛資訊快取在登錄檔，啟動時不必逐一載入所有 DLL；載入時當掉的外掛會被隔離。

**hosee 對應**：`src/decode.rs` 的 `Decoder` trait（`info`／`decode`）加上依副檔名查表；
翻圖時用「整條全圖佇列換掉」取代分段取消。

## 3. 目錄資料庫：一組 FoxPro 表格，縮圖是存在裡面的 JPEG

位置：`%LOCALAPPDATA%\ACD Systems\Catalogs\190Ult\ZH\Default\`，每張表是 `.dbf`＋`.cdx`（索引）＋`.fpt`（memo）。
檔頭版本位元組 `0x31`（Visual FoxPro）。直接讀檔頭得到 58 張表，核心如下：

| 表 | 筆數 | 主要欄位 |
|---|---|---|
| `FolderRoot` | 1 | `DISC_ID`、`VOL_NAME`、`FS_TYPE`、`PNP_ID`（以磁碟識別碼認磁碟，不靠磁碟機代號） |
| `Folder` | 490 | `NAME`、`PRNT_ID`、`FOLD_RT_ID`、`LASTSCANDT`、`SORT` |
| `Asset` | 19,627 | `NAME`、`FOLDER_ID`、`SIZE`、`WIDTH`、`HEIGHT`、`BPP`、`RATING`、`CAPTION`、`FTMODIFIED`、`CRC`、`LMTSCNCMPL`、`LMTFACESCN` |
| `Thumb1`／`2`／`3` | 各 19,134 | `ASSET_ID`、`THUMBNAIL`(memo)、`SIZE`、`WIDTH`、`HEIGHT`、`QUALITY`、`IS_EMBED` |
| `ThumbDefn` | 3 | 240×240、120×120、48×48，品質 70 |
| `AssetExif`／`ExifImage`／`ExifGPS`／`AssetIPTC` | 77／44／17／6 | 中繼資料 |
| `Keyword`、`Category`、`Collection`、`Face`、`Person` | 0 | 關鍵字、分類、收藏、人臉 |
| `Config` | 1 | 資料庫版本 |

縮圖 memo 的前 16 個位元組：

```
Thumb1  asset=6  264x132  size=9092  head=FF D8 FF E1 00 DD 45 78 69 66 00 00 49 49 2A 00
Thumb3  asset=6   80x40   size=2559  head=FF D8 FF E1 00 DD 45 78 69 66 00 00 49 49 2A 00
```

`FF D8 FF E1 … Exif` 是帶 EXIF 段的 JPEG。三張縮圖表的 `.fpt` 分別是 284 MB、530 MB、61 MB。

**結論**：第二次進同一個資料夾會瞬間出圖，是因為縮圖早就以 JPEG 存在資料庫裡，
以 `ASSET_ID` 查得到；資產記著檔案大小與修改時間，用來判斷縮圖是否過期。

**hosee 對應**：`src/catalog.rs` 用同樣的 `folder`／`asset`／`thumb`／`config` 模型，
改放單一 SQLite 檔（`%LOCALAPPDATA%\hosee\catalog.db`），縮圖存 256px、1024px 兩級 JPEG（對應 ACDSee 的多張 Thumb 表），
以（資料夾, 檔名, 大小, 修改時間）判斷是否命中。

## 4. 繪圖與色彩管理

快速檢視器的匯入表（`ev_795c1237…`，37 個 DLL）：

- `GDI32`（53 個函式，含 `CreateDIBSection`、`SetDIBitsToDevice`、`StretchBlt`）＋ `gdiplus`
- `d2d1`、`d3d11`、`dxgi`、`DWrite`：Direct2D／Direct3D 11 硬體加速；`D2DCustomEffects\` 有 30 個 `.cso` 著色器（曝光、色階、HSL、銳利化…）
- `mscms`：`OpenColorProfileW`、`CreateMultiProfileTransform`、`TranslateBitmapBits`——ICC 色彩管理；`%LOCALAPPDATA%\ACD Systems\ICMCache\` 有大量 `.icm` 快取，轉換表算過就存起來
- `VCOMP140`（OpenMP）、`CONCRT140`、`VCAMP140`（C++ AMP）：多執行緒與 GPU 平行運算
- `mfc140u`：介面框架是 MFC

**hosee 對應**：解碼放背景執行緒（留一顆核心給介面），影像上傳成 GPU 貼圖後由 egui 繪製。未做 ICC 色彩管理。

## 5. AI 功能

`onnxruntime.dll`＋`DirectML.dll`＋`opencv_world4110.dll`，`Models\` 有加密的模型檔：
`Face_Detection_v1.enc`、`Face_Recognition_v1.enc`（21 MB）、`Image_Tagging_v1.enc`（217 MB）。
對應資料庫的 `Face`、`FaceDescriptor`、`KEKeyword1` 表。hosee 沒有做這部分。

## hosee 沒有做的

RAW／HEIC／AVIF／JXL／PSD 解碼、壓縮檔內瀏覽、影像編輯與沖印、ICC 色彩管理、
關鍵字／分類／收藏、人臉辨識與 AI 標籤、GIF 動畫播放（只顯示第一格）、多選與批次作業。
