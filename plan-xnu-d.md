# `rustyfiles` macOS XNU / Darwin 原生化改造計畫 (`plan-xnu-d.md`)

> **目標**：以現有的 `/Volumes/XG6/aapl_kit`（`aapl_darwin` / `aapl_io` / `aapl_silicon`）與 `/Volumes/XG6/agy-pcp/crates/agy-pcp-macos` XNU / Darwin 模組，系統性改造 `crates/rf-mac` 與 `macos/Sources/RustyFiles` 的關鍵熱路徑，降低 syscall storm、能耗與 I/O 卡頓，同時維持 **100% macOS System Libraries**（無第三方 dylib）。
>
> **基線**：`exp/pr-7939-7968`（`main` + PR `#7939` + PR `#7968`），量測數據見 [`BENCHMARKS_MACOS.md`](BENCHMARKS_MACOS.md)。

---

## 0. 現況基線與關鍵瓶頸

| 項目 | 基線數據 (`BENCHMARKS_MACOS.md`) | 瓶頸根因 |
| :--- | :--- | :--- |
| `Folder::open` (`flat_100k`) | Wall `179.17 ms` / **Sys `1,803.5 ms`** / **IPC `0.68`** / Energy `2.23 J` | `fs::read_dir` + `rayon::par_iter` 逐檔 `lstat()` syscall storm |
| `SearchJob` (`/Volumes/XG6/handmade`) | Wall **`460.83 ms`** / **Sys `6,808.5 ms`** / **IPC `0.51`** / Energy **`6.64 J`** | `rayon` + `read_dir` + 逐目錄 `symlink_metadata().dev()` |
| `folder_size_with` (`on_disk=1`, PR `#7939`) | `tree_2k`: `11.25 → 6.53 ms`（`-41.9%`，能耗 `-74.6%`） | 已改 `getattrlistbulk(2)`，驗證路線正確 |
| `DiskScan` (`/Volumes/XG6/handmade`) | Wall `488.79 ms` / Sys `5,519.4 ms` / RSS `26.2 MiB` | 已用 `getattrlistbulk(2)`，但無 `IOPOL_UTILITY` 節流且 FFI 與 `clones.rs` 分散 |

---

## 1. 優先順序總覽

### P0｜降維打擊（立竿見影的效能、能耗與卡頓紅利）

#### P0-1：`Folder::open` 平面目錄列舉 → `getattrlistbulk(2)`
- **目標檔案**：`crates/rf-mac/src/lib.rs`（`list()`、`listed_entry()`、`make_entry()`）
- **複用模組**：`aapl_io::storage::bulk_scan`（並與 `crates/rf-mac/src/diskusage.rs` 的 `next_batch` 整併為單一共用 bulk 層）
- **改寫內容**：
  - 單趟 `getattrlistbulk(2)` 一次取得：`ATTR_CMN_RETURNED_ATTRS`、`ATTR_CMN_ERROR`、`ATTR_CMN_NAME`、`ATTR_CMN_OBJTYPE`、`ATTR_CMN_CRTIME`、`ATTR_CMN_MODTIME`、`ATTR_CMN_FLAGS`（`UF_HIDDEN` / `SF_DATALESS`）、`ATTR_CMN_ACCESSMASK`（`readonly`）、`ATTR_FILE_DATALENGTH`。
  - 僅對 `VLNK`（symlink）補做一次 `stat` 判斷目標是否為資料夾（保持與 Finder 行為一致；壞連結維持檔案）。
  - 對不支援 `getattrlistbulk`（回傳 `ENOTSUP` / `EINVAL`）的掛載卷自動 fallback 至原 `read_dir` 路徑。
  - 若 `CMN_ERROR != 0`，沿用 `unread_entry` 語意不遺漏項目。
- **預期效益**：10k / 100k 平面目錄的 `sys` 時間與能耗下降一個數量級，IPC 從 `0.62–0.68` 回升至 `> 2.0`。

#### P0-2：`SearchJob` 目錄樹搜尋 → `searchfs(2)` + `getattrlistbulk(2)` 雙引擎
- **目標檔案**：`crates/rf-mac/src/search.rs`（`SearchJob::start`、`Walk::walk`）
- **複用模組**：
  - `aapl_io::storage::searchfs`（本地 APFS / HFS+ 磁碟區 kernel catalog B-tree 搜尋）
  - `aapl_io::storage::bulk_scan`（子目錄走訪與非 `searchfs` 磁碟 fallback）
- **改寫內容**：
  - **快路徑（APFS / HFS+ 全卷或大型子樹）**：對簡單檔名／子字串／副檔名查詢優先嘗試 `searchfs(2)`（`SRCHFS_MATCHPARTIALNAMES`、`SRCHFS_SKIPINVISIBLE`），於使用者態再以 `root` prefix、package 邊界（`PACKAGES`）與 `NameQuery` 精確過濾。
  - **通用路徑（子目錄／SMB／exFAT／複雜 query）**：將 `Walk::walk` 從 `read_dir` + 逐目錄 `symlink_metadata().dev()` 改為 `getattrlistbulk(2)`，單趟取得 `CMN_NAME`、`CMN_OBJTYPE`、`CMN_FLAGS`（跳過 `SF_DATALESS` 雲端目錄避免觸發下載）、`DIR_MOUNTSTATUS`（僅對掛載點補查 `dev()`，不再每個子目錄都 `lstat`）。
- **預期效益**：`/Volumes/XG6/handmade` 搜尋 wall time、sys time 與能耗大幅壓低，並避免觸發 iCloud / File Provider 意外下載。

#### P0-3：背景掃描的 I/O 與排程節流（`IOPOLICY` / QoS）
- **目標檔案**：`crates/rf-mac/src/diskusage.rs`、`crates/rf-mac/src/search.rs`、`crates/rf-mac/src/lib.rs`（`folder_size_with`）
- **複用模組**：`aapl_darwin::sys::iopolicy`（`setiopolicy_np`）、`aapl_darwin::sys::bg_scheduler`
- **改寫內容**：
  - 背景掃描執行緒池（`rf-diskusage-*`、`rf-size-*`、`rf-search`）於執行緒啟動時套用 `IOPOL_TYPE_DISK` + `IOPOL_UTILITY`（或高負載下 `IOPOL_THROTTLE`）與對應 pthread QoS class。
  - 前景 `Folder::open` 維持 `IOPOL_IMPORTANT` / `USER_INTERACTIVE`，確保背景大樹掃描不拖慢前景切換資料夾。

---

### P1｜檔案操作、監聽與掛載穩定性（防卡死／零競態／低記憶體）

#### P1-1：永久刪除與協作取消 → `removefile(3)`
- **目標檔案**：`macos/Sources/RustyFiles/Transfers.swift`、`macos/Sources/RustyFiles/FileOps.swift`（透過 `rf-mac` UniFFI 暴露）
- **複用模組**：`aapl_io::storage::removefile`
- **改寫內容**：
  - 將跨卷搬移後清來源、失敗殘檔清理與無垃圾桶磁碟（`trashKeepingNoTrash`）的 `FileManager.default.removeItem` 改接 `removefile(3)`：
    - `REMOVEFILE_RECURSIVE_SLIM`（低記憶體 DFS）
    - `REMOVEFILE_CLEAR_PURGEABLE`（清除 APFS purgeable 旗標避免刪不掉）
    - `removefile_cancel()` 接上 UI 的 Stop 按鈕
  - 可選擇性在進階刪除選單提供 `REMOVEFILE_SECURE_1_PASS_ZERO`。

#### P1-2：原子更名／交換與 CoW 複製 → `renamex_np` + `clonefile`
- **目標檔案**：`macos/Sources/RustyFiles/FileOps.swift`（`rename()`、`paste()`）、`macos/Sources/RustyFiles/Transfers.swift`
- **複用模組**：`aapl_io::storage::file_ops`、`aapl_io::storage::apfs`
- **改寫內容**：
  - 以 `renamex_np(..., RENAME_EXCL)` 取代 `fileExists` + `moveItem`，消除 TOCTOU 競態；批次更名換位（A↔B）可直接用 `RENAME_SWAP` 免除中繼暫存檔。
  - `FileOps.paste()` 的同卷複製補上 `clonefile(2)` / `fclonefileat`（與 `Transfers.swift` 的 `COPYFILE_CLONE` 行為對齊）。

#### P1-3：資料夾監聽升級（解除退碟阻擋與 SMB 斷線卡頓）
- **目標檔案**：`macos/Sources/RustyFiles/FileOps.swift`（`DirectoryWatcher`）、`macos/Sources/RustyFiles/BrowserWindowController.swift`
- **複用模組**：
  - `agy-pcp-macos::storage::fswatch`（`FSEvents`）
  - `aapl_io::storage::vnode_watch` + `aapl_io::storage::guarded_fd`
- **改寫內容**：
  - **本地磁碟區**：以 `FSEvents` 取代每視窗一個 `open(O_EVTONLY)` + `DispatchSourceFileSystemObject`——**不持有目錄 fd、不阻擋退碟**，且能監聽子目錄與搜尋結果的即時變更。
  - **非本地 / 不支援 FSEvents 的卷**：保留 kqueue vnode 監聽，但收斂至 `vnode_watch` + `guarded_fd`，並與 P1-4 的卸載事件聯動釋放。

#### P1-4：磁碟區掛載／退碟主動協調 → `DiskArbitration` + `volume`
- **目標檔案**：`macos/Sources/RustyFiles/Sidebar.swift`、`macos/Sources/RustyFiles/BrowserWindowController.swift`
- **複用模組**：`aapl_io::storage::disk_arb`、`aapl_io::storage::volume`
- **改寫內容**：
  - 透過 `DASession`（`disk_arb::watcher`）即時接收掛載／卸載與退碟通知，在退碟前自動釋放該卷的所有 watcher 與背景掃描任務。
  - 用 `volume`（`statfs` / `getattrlist`）統一判斷 `MNT_LOCAL`、APFS 容器可用空間與 purgeable 空間，避免在 SMB 斷線時呼叫阻塞的 Foundation `URL.resourceValues`。

---

### P2｜進階功能與系統融合（去依賴／省記憶體／原生加值）

#### P2-1：大目錄與縮圖快取的記憶體壓力治理
- **目標檔案**：`crates/rf-mac/src/lib.rs`（`Folder`）、`macos/Sources/RustyFiles/PreviewPane.swift` / `Tiles.swift`
- **複用模組**：`aapl_darwin::mem::purgeable_cache`（`VM_PURGEABLE`）、`aapl_darwin::mem::memory_pressure`
- **改寫內容**：縮圖與大型暫存緩衝改放 purgeable 頁，監聽系統 memory pressure 事件主動釋放非當前分頁快取。

#### P2-2：原生 Apple Archive（`.aar` / `.aea`）與硬體壓縮
- **目標檔案**：`crates/rf-mac/src/archive.rs`、`crates/rf-archive`
- **複用模組**：`aapl_io::storage::apple_archive`、`aapl_io::storage::compression`（`libcompression`）
- **改寫內容**：在 macOS 端新增 `.aar` / `.aea` 瀏覽與解壓支援，並評估對大型壓縮流接上 `libcompression`（LZFSE / LZ4 / ZLIB / LZMA）。

#### P2-3：Ferry (`rf-nearby`) 區網發現與金鑰保存
- **目標檔案**：`crates/rf-nearby/src/discovery.rs`、`crates/rf-nearby/src/identity.rs`、`crates/rf-nearby/src/trust.rs`
- **複用模組**：`agy-pcp-macos::net::dns_sd`（直連系統 `mDNSResponder` Bonjour）、`aapl_io::security::keychain`
- **改寫內容**：macOS 端以系統 Bonjour 取代 `mdns-sd` 自建 UDP 5353 socket；配對金鑰改存 Keychain 而非明文檔案。

#### P2-4：進階檔案屬性（xattr / APFS 透明壓縮 / clone extents）
- **目標檔案**：`macos/Sources/RustyFiles/Properties.swift`、`crates/rf-mac/src/clones.rs`
- **複用模組**：`aapl_io::storage::xattr`、`aapl_io::storage::decmpfs`、`aapl_io::storage::apfs_ext`
- **改寫內容**：收斂手寫 `getxattr`/`setxattr`/`removexattr`；在檔案資訊頁補上 APFS 透明壓縮率（`UF_COMPRESSED`）與 clone 共享區塊資訊。

---

## 2. Why-NOT（已原生化，不必重複改寫）

| 模組／功能 | 現況 | 不改寫理由 |
| :--- | :--- | :--- |
| `Transfers.swift` 檔案複製 | 已直接用 `copyfile(3)` + `COPYFILE_CLONE` + status callback | 已走 Darwin 原生最佳路徑；僅需補齊 `FileOps.paste` 簡易路徑 |
| `ConnectServer.swift` 掛載 | 已用 `NetFSMountURLAsync` | 已是 macOS 原生非同步掛載 API |
| `HyperSearch.swift` 全域快搜 | 已用 `NSMetadataQuery`（Spotlight） | 已直連 Spotlight 索引，僅需與 `SearchJob`（資料夾內即時搜尋）互補 |
| `Properties.swift` 單檔雜湊 | 已用 Swift `CryptoKit` | 已走 Apple Silicon 硬體加速；除非日後將重複檔批次掃描搬進 Rust |
| `diskusage.rs` & `folder_size_with` | 已用 `getattrlistbulk(2)` + `CMNEXT_CLONEID`（PR `#7939`） | 核心方向正確，僅需與 P0-1 / P0-2 抽成共用 `bulk` 模組並加 P0-3 節流 |

---

## 3. 實作與驗證閘門

1. **分階段推進**：每個項目獨立分支／commit，維持與上游 `rustyfiles` 合併時的最小 diff（macOS 專屬改造集中於 `crates/rf-mac` 與 `macos/`）。
2. **安全與規範**：
   - 所有新增 `unsafe` / `extern "C"` 必須緊鄰 `// SAFETY:` 註解；反直覺相容處理加註 `// WHY:`。
   - 依賴連結後驗證 `otool -L` 僅連結 `/usr/lib/` 與 `/System/Library/Frameworks/`。
3. **驗收指標**：
   - 單元測試：`cargo test --manifest-path crates/rf-mac/Cargo.toml` 全數通過（含 symlink、`UF_HIDDEN`、`SF_DATALESS`、硬連結、APFS clone、跨卷邊界測試）。
   - 效能對比：每次完成 P0 項目後重跑 `hyperfine`（同 `BENCHMARKS_MACOS.md` fixtures），將 Wall / Sys / IPC / Energy / Peak RSS 增量紀錄追加至 `BENCHMARKS_MACOS.md`。
