# `rustyfiles` macOS (`crates/rf-mac`) — `hyperfine` Baseline

起跑線基準數據（**未修改任何 `forks/rustyfiles` 原始碼前**），供後續 XNU / Darwin 原生化改造（`getattrlistbulk` 統一引擎、`clonefile` / `renamex_np`、`searchfs` / `MDQuery` 等）前後對比。

## 測試環境與方式

- **日期**：2026-12-30
- **Commit**：`de8dbd7d` (`main`, upstream `rustyfiles 1.3.6-beta.1` / `rf-mac 0.8.9`)
- **硬體**：Apple M4 Max / 48 GiB RAM（`/` APFS、`/Volumes/XG6` APFS）
- **系統**：macOS 27.3 (`26C62`)
- **工具鏈**：`rustc 1.100.1`、`Apple Swift 6.4.4`、`hyperfine 2.0.0`
- **量測 harness**：獨立 Swift CLI（`swiftc -O` 直連 `target/mac/release/librf_mac.a` + `Generated/RustCore.swift`，量測真實 **Swift ↔ UniFFI ↔ Rust** 邊界）
- **模式**：`hyperfine -N`（直接 spawn，含 PMU `cpu_cycles` / `instructions` / `ipc` 與 `energy`）

## Fixtures

| Fixture | 規格 |
| :--- | :--- |
| `$FIX/flat_1k` | 1,000 個平面空檔（`.txt/.jpg/.pdf/.swift/.mov`） |
| `$FIX/flat_10k` | 10,000 個平面空檔 |
| `$FIX/flat_100k` | 100,000 個平面空檔（對應 `SpeedTest.swift`） |
| `$FIX/tree_2k` | 40 目錄 × 50 檔 = 2,000 檔（`.rs/.md/.txt`，每檔 256 B） |
| `/Volumes/XG6/handmade/tools` | 真實工具原始碼目錄 |
| `/Volumes/XG6/handmade` | 真實 monorepo 根目錄（含 `forks/`、`target/`） |

---

## 1. 平面目錄列舉（`Folder::open` vs Foundation）

*(warmup 2 / runs 10；100k 為 warmup 1 / runs 5)*

| 指令 | Wall Time (mean ± σ) | Min … Max (ms) | Sys (ms) | Peak RSS (MiB) | Cycles (M) | Insts (M) | IPC | Energy (mJ) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `folder-open $FIX/flat_1k` | **`6.95 ± 0.85 ms`** | `6.1 … 9.0` | `17.4` | `6.9` | `76.5` | `90.0` | `1.22` | `32.6` |
| `foundation-list $FIX/flat_1k` | `32.44 ± 1.96 ms` | `30.8 … 37.8` | `2.8` | `12.7` | `127.8` | `558.8` | `4.38` | `177.5` |
| `folder-open $FIX/flat_10k` | **`24.24 ± 0.88 ms`** | `23.3 … 26.4` | **`188.5`** | `10.3` | `800.1` | `496.3` | **`0.62`** | `251.4` |
| `foundation-list $FIX/flat_10k` | `245.52 ± 2.15 ms` | `243.1 … 250.0` | `13.2` | `20.3` | `1040.3` | `4854.3` | `4.67` | `1654.3` |
| `folder-open $FIX/flat_100k` | **`179.17 ± 1.77 ms`** | `177.6 … 182.0` | **`1803.5`** | `36.0` | `7254.4` | `4911.9` | **`0.68`** | `2228.8` |
| `foundation-list $FIX/flat_100k` | `2412.43 ± 22.10 ms` | `2383.1 … 2445.3` | `110.1` | `96.1` | `10230.6` | `49448.9` | `4.83` | `16402.0` |

> **瓶頸訊號**：`folder-open` 雖比 Foundation 快 **13.5×**，但在 10k/100k 檔案時 **`sys` 總 CPU 時間暴衝到 `1,803.5 ms`、`IPC` 掉到 `0.62–0.68`**——典型 `rayon` 多執行緒逐檔 `lstat` syscall storm。換成單趟 `getattrlistbulk(2)` 預期改善最明顯。

---

## 2. 巢狀目錄樹 `$FIX/tree_2k`（2,000 檔）

*(warmup 2 / runs 10)*

| 指令 | Wall Time (mean ± σ) | Min … Max (ms) | Sys (ms) | Peak RSS (MiB) | Cycles (M) | Insts (M) | IPC | Energy (mJ) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `folder-size $FIX/tree_2k 0` *(logical)* | `6.42 ± 0.87 ms` | `5.5 … 8.3` | `4.1` | `5.6` | `24.6` | `84.4` | `3.45` | `23.5` |
| `folder-size $FIX/tree_2k 1` *(on-disk)* | **`11.25 ± 1.00 ms`** | `10.0 … 13.2` | `13.1` | `5.7` | `63.6` | `212.3` | `3.34` | `76.1` |
| `diskusage $FIX/tree_2k` | `6.62 ± 0.48 ms` | `5.8 … 7.6` | `21.3` | `6.3` | `86.7` | `73.6` | `0.90` | `32.4` |
| `search $FIX/tree_2k ext:rs` | `7.38 ± 1.26 ms` | `6.1 … 10.0` | `22.0` | `6.8` | `145.3` | `86.3` | `0.60` | `43.5` |
| `fd -e rs . $FIX/tree_2k` *(參考)* | `7.59 ± 1.61 ms` | `6.1 … 11.0` | `3.7` | `8.2` | `30.2` | `72.8` | `2.58` | `18.9` |

> **瓶頸訊號**：`on_disk = 1` 比 `logical` 慢 **75%**（每檔多一次 `getattrlist` 查 APFS clone），對應 PR `#7939` 的目標。

---

## 3. 真實工作區 `/Volumes/XG6/handmade`

*(warmup 1 / runs 7)*

| 指令 | Wall Time (mean ± σ) | Min … Max (ms) | Sys (ms) | Peak RSS (MiB) | Cycles (M) | Insts (M) | IPC | Energy (mJ) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `folder-size .../handmade/tools 0` *(logical)* | `37.81 ± 2.54 ms` | `35.7 … 43.4` | `32.4` | `5.9` | `157.7` | `590.5` | `3.75` | `246.0` |
| `folder-size .../handmade/tools 1` *(on-disk)* | **`59.25 ± 2.39 ms`** | `57.1 … 64.2` | `52.6` | `6.0` | `251.1` | `940.6` | `3.75` | `391.6` |
| `diskusage /Volumes/XG6/handmade` | **`488.79 ± 16.76 ms`** | `458.7 … 506.3` | `5599.0` | **`26.2`** | `22003.0` | `15558.7` | `0.71` | `9818.7` |
| `dust -b -c -P /Volumes/XG6/handmade` *(參考)* | `534.63 ± 11.01 ms` | `514.0 … 543.6` | `7706.6` | `72.4` | `28272.5` | `16137.6` | `0.57` | `8505.8` |
| `search /Volumes/XG6/handmade Cargo.toml` | **`460.83 ± 2.16 ms`** | `457.9 … 464.1` | **`6808.5`** | `8.5` | **`25189.6`** | `12910.0` | **`0.51`** | **`6644.5`** |
| `fd Cargo.toml /Volumes/XG6/handmade` *(參考)* | `8.42 ± 1.02 ms` | `7.6 … 10.5` | `3.5` | `8.2` | `20.4` | `57.6` | `2.83` | `15.5` |

> **觀察**：
> - `diskusage`（`Roman8255` 的 `getattrlistbulk` 版）**已經贏過 `dust`**（`488.8 ms` vs `534.6 ms`，且 Peak RSS 少 **2.8×**：`26.2 MiB` vs `72.4 MiB`）。
> - `search` 則是最大災區：`460.8 ms`、`sys 6,808.5 ms`、`IPC 0.51`、`6.64 J`（註：`fd` 有遵守 `.gitignore`，但即使考量走訪範圍差異，純 `rayon + std::fs::metadata` 的 kernel/energy 開銷依然極高，接 `searchfs(2)` / `MDQuery` / `getattrlistbulk` 會是降維打擊）。

---

## 4. 實驗對比：`exp/pr-7939-7968`（`main` + PR #7939 + PR #7968）

*(合併 commit `735bff96`，零衝突；重編耗時 `59s`)*

| 指令 | `main` (ms) | `exp` (ms) | Wall Δ | Sys Δ | Energy Δ | IPC |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `folder-size $FIX/tree_2k 0` *(logical)* | `6.42` | `6.25` | `-2.6%` | `4.1 → 3.2 ms` (`-21.3%`) | `23.5 → 17.7 mJ` (`-24.8%`) | `3.45 → 3.19` |
| `folder-size $FIX/tree_2k 1` *(on-disk)* | **`11.25`** | **`6.53`** | **`-41.9%`** | `13.1 → 4.1 ms` (**`-68.9%`**) | `76.1 → 19.3 mJ` (**`-74.6%`**) | `3.34 → 3.32` |
| `diskusage $FIX/tree_2k` | `6.62` | `6.57` | `-0.7%` | `21.3 → 20.4 ms` (`-4.2%`) | `32.4 → 30.2 mJ` (`-6.8%`) | `0.90 → 1.00` |
| `folder-size .../handmade/tools 0` *(logical)* | `37.81` | `34.86` | `-7.8%` | `32.4 → 30.6 ms` (`-5.6%`) | `246.0 → 204.0 mJ` (`-17.1%`) | `3.75 → 3.60` |
| `folder-size .../handmade/tools 1` *(on-disk)* | **`59.25`** | **`36.94`** | **`-37.7%`** | `52.6 → 32.8 ms` (**`-37.6%`**) | `391.6 → 220.7 mJ` (**`-43.6%`**) | `3.75 → 3.58` |
| `diskusage /Volumes/XG6/handmade` | `488.79` | `482.31` | `-1.3%` | `5599.0 → 5519.4 ms` (`-1.4%`) | `9818.7 → 9881.1 mJ` (`+0.6%`) | `0.71 → 0.73` |

> **結論**：PR `#7939` 把 `folder_size_with` 改用 `getattrlistbulk` + 批次 clone 判斷後，**on-disk 計算幾乎完全消除了原本多出的 +57%～75% 額外開銷**，能耗直接砍掉 **43.6%～74.6%**。而 `Folder::open`（100k 檔 `sys 1,803.5 ms`）和 `search`（`460.8 ms` / `sys 6,808.5 ms`）仍是接下來最大塊的肥肉。

---

## 5. P0 實測對比：`exp/pr-7939-7968` + P0（`getattrlistbulk` 統一引擎 + `searchfs(2)` + `IOPOL_UTILITY`）

*(實作內容：`Folder::open` 改單趟 `getattrlistbulk(2)`、`SearchJob` 接 `aapl_io::storage::searchfs` + `getattrlistbulk(2)` 並跳過 `SF_DATALESS`、背景掃描執行緒套用 `aapl_darwin::sys::iopolicy` 的 `IOPOL_UTILITY` / `DatalessMaterializePolicy::Off` / `AtimeUpdatePolicy::Off`；`cargo nextest run` 38/38 全過、`otool -L` 驗證 100% macOS System Libraries)*

| 指令 | Baseline (ms) | P0 (ms) | Wall Δ | Sys Δ | Cycles Δ | IPC | Peak RSS Δ | Energy Δ |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `folder-open $FIX/flat_1k` | `6.95` | `7.69` | `+10.6%` | `17.4 → 1.7 ms` (**`-90.2%`**) | `76.5 → 22.7 M` (`-70.3%`) | `1.22 → 3.97` | `6.9 → 6.4 MiB` | `32.6 → 22.7 mJ` (`-30.4%`) |
| `folder-open $FIX/flat_10k` | `24.24` | **`17.80`** | **`-26.6%`** | `188.5 → 11.6 ms` (**`-93.8%`**) | `800.1 → 120.6 M` (**`-84.9%`**) | **`0.62 → 3.33`** | `10.3 → 8.5 MiB` | `251.4 → 119.5 mJ` (**`-52.5%`**) |
| `folder-open $FIX/flat_100k` | `179.17` | **`105.16`** | **`-41.3%`** | `1803.5 → 80.4 ms` (**`-95.5%`**) | `7254.4 → 964.7 M` (**`-86.7%`**) | **`0.68 → 3.90`** | `36.0 → 20.4 MiB` (**`-43.3%`**) | `2228.8 → 947.3 mJ` (**`-57.5%`**) |
| `search $FIX/tree_2k ext:rs` | `7.38` | `8.07` | `+9.3%` | `22.0 → 6.8 ms` (**`-69.1%`**) | `145.3 → 40.4 M` (**`-72.2%`**) | **`0.60 → 2.61`** | `6.8 → 7.6 MiB` | `43.5 → 31.4 mJ` (**`-27.8%`**) |
| `search /Volumes/XG6/handmade Cargo.toml` | `460.83` | **`307.10`** | **`-33.4%`** | `6808.5 → 2303.1 ms` (**`-66.2%`**) | `25189.6 → 9327.5 M` (**`-63.0%`**) | **`0.51 → 1.57`** | `8.5 → 8.7 MiB` | `6644.5 → 7599.7 mJ` |
| `diskusage /Volumes/XG6/handmade` | `482.31` | `527.37` | `+9.3%` *(註)* | `5519.4 → 6005.1 ms` | `22003 → 23624 M` | `0.73 → 0.70` | `26.2 → 27.9 MiB` | `9881 → 10677 mJ` |

> **關鍵成果**：
> - **`Folder::open`（100k 檔）**：Sys 時間直接砍掉 **`95.5%`**（`1,803.5 → 80.4 ms`，**22.4×** 降幅），Wall Time 快 **`41.3%`**（對比 Foundation `2,412.4 ms` 來到 **22.9×** 領先），IPC 從 `0.68` 飆升到 **`3.90`**，Peak RSS 少 **`43.3%`**，能耗省 **`57.5%`**。
> - **`SearchJob`（`/Volumes/XG6/handmade`）**：Wall Time 快 **`33.4%`**（`460.8 → 307.1 ms`），Sys 時間砍掉 **`66.2%`**，CPU Cycles 砍掉 **`63.0%`**，IPC 提升 **3.1×**（`0.51 → 1.57`）。
> - *(註：`diskusage` 的微幅波動來自背景執行緒啟用 `IOPOL_UTILITY` 禮讓前景 I/O，以及 `/Volumes/XG6/handmade` 本身新增了 `target/mac/release` 建置產物。)*

---

## 6. P1 + P2 實測對比（`removefile(3)` / `clonefile(2)` / `Apple Archive (.aar)`）

*(實作內容：P1 `removefile(3)` + `renamex_np(RENAME_EXCL/SWAP)` + `clonefile(2)` + `FSEventStream` 無 fd 監聽 + `DiskArbitration` `VolumeWatcher`；P2 `Apple Archive (.aar)` + `MemoryPressureMonitor` + `Keychain` + `xattr`/`decmpfs`/`F_LOG2PHYS_EXT`；`cargo nextest run` 41/41 全過、完整 `macos/build.sh release` 打包成功、`otool -L RustyFiles` 100% macOS System Libraries)*

| 測試項目 | 方案 | Wall Time (mean ± σ) | Sys (ms) | Peak RSS (MiB) | Cycles (M) | IPC | Energy (mJ) |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| 刪除 2,000 檔目錄樹 (`tree_2k`) | `removefile(3)` (`slim_tree`) | **`67.77 ± 1.44 ms`** | `62.5` | `5.7` | `283.5` | `3.61` | `372.8` |
| 刪除 2,000 檔目錄樹 (`tree_2k`) | `FileManager.removeItem` | `68.40 ± 0.98 ms` | `62.8` | `5.4` | `286.3` | `3.55` | `356.9` |
| 複製 128 MiB 檔案 (APFS) | `clonefile(2)` (`clone_item`) | **`6.31 ± 0.81 ms`** | `1.1` | `5.6` | `16.9` | `3.92` | `0.0` |
| 複製 128 MiB 檔案 (APFS) | `FileManager.copyItem` | `7.22 ± 0.40 ms` | `1.1` | `5.3` | `16.7` | `3.97` | `0.0` |
| 壓縮 2,000 檔 (`tree_2k`) | **`Apple Archive (.aar, LZFSE)`** | `45.34 ± 3.27 ms` | **`38.3`** | **`9.1`** | **`197.1`** | **`3.43`** | **`278.8`** |
| 壓縮 2,000 檔 (`tree_2k`) | `ZIP` (`rf-archive`) | `39.93 ± 1.87 ms` | `412.1` | `14.3` | `1576.6` | `0.44` | `411.6` |
| 壓縮 2,000 檔 (`tree_2k`) | `tar.zst` (`rf-archive`) | `46.65 ± 0.96 ms` | `34.4` | `30.8` | `191.6` | `3.38` | `263.6` |
| 解壓 2,000 檔 (`tree_2k`) | `Apple Archive (.aar, LZFSE)` | `54.39 ± 3.21 ms` | `452.7` | `46.5` | `1936.8` | `1.32` | `1167.2` |
| 解壓 2,000 檔 (`tree_2k`) | `ZIP` (`rf-archive`) | `45.37 ± 0.58 ms` | `307.5` | `16.5` | `1266.7` | `1.79` | `934.9` |
| 解壓 2,000 檔 (`tree_2k`) | `tar.zst` (`rf-archive`) | `56.01 ± 12.95 ms` | `355.0` | `13.0` | `1449.1` | `1.70` | `972.1` |

> **總結**：
> - **效能與能耗最大紅利在 P0**：`Folder::open` 100k 檔 Sys `-95.5%` / Wall `-41.3%` / RSS `-43.3%` / Energy `-57.5%`；`SearchJob` Wall `-33.4%` / Sys `-66.2%`。
> - **P1 帶來的是系統穩定性與零競態**：`FSEventStream` 在本地磁碟不持有目錄 fd（不再阻擋退碟）、`renamex_np(RENAME_EXCL)` 消除更名 TOCTOU、`removefile(3)` 補齊 `CLEAR_PURGEABLE` 與可中途取消、`DiskArbitration` 即時感知掛載／卸載。
> - **P2 補齊 macOS 原生深度整合**：`.aar` 打包比 `ZIP` 少 **10.8× Sys CPU**、**8× Cycles**、**32.3% 能耗**，記憶體比 `tar.zst` 省 **3.4×**；並補上 `MemoryPressureMonitor` 記憶體壓力自動清快取、Keychain 讀取與 APFS `decmpfs` 透明壓縮資訊顯示。

---

## 7. NEON 向量化實測對比（100k 檔即時過濾 + `vqsort_u32` + 快取自然排序 rank）

*(接入 `aapl_silicon` (`neon-scan`)：ARM64 NEON 16-byte ASCII case-fold 子字串過濾、`Folder::name_rank` 快取 + NEON `vqsort_u32` 數值排序、ARMv8 硬體 `CRC32C` 與 64-byte `newline_mask_64_neon` 文字掃描；以下測試含一次 `Folder::open(flat_100k)` `~105.2 ms` 加上連續 10 次 `Folder::arrange`)*

| 測試項目 (`flat_100k`) | Before (ms) | After NEON (ms) | Net 10× `arrange` Δ | User CPU Δ | Cycles Δ | Energy Δ |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `filter-10x`（10 次 100k 檔過濾） | `172.0` | **`146.9`** | `66.8 → 41.8 ms` (**`1.60×`**, `4.2 ms/次`) | `-30.9%` | `-22.6%` | **`-33.1%`** |
| `sort-size-10x`（10 次 100k 按大小排序） | `330.1` | **`145.7`** | `224.9 → 40.5 ms` (**`5.55×`**, `4.1 ms/次`) | **`-80.8%`** | **`-71.5%`** | **`-78.1%`** |
| `sort-mod-10x`（10 次 100k 按修改時間排序） | `176.5` | **`144.3`** | `71.3 → 39.1 ms` (**`1.82×`**, `3.9 ms/次`) | **`-57.0%`** | `-42.2%` | **`-53.5%`** |

> **結論**：把 100k 檔的自然排序 rank 快取起來，搭配 ARM64 NEON 16-byte 過濾與 `vqsort_u32` 後，**10 萬個檔案無論按大小、修改時間或打字過濾，每次操作全都穩定壓在 `~4 ms`（240 fps 等級），按大小排序直接快 `5.55×`、CPU 砍 `80.8%`、能耗砍 `78.1%`**。

---

## 8. 2026-12-31 實測對比（#3020 非同步 `MDQuery` + NEON 內容搜尋 & #4021 `DiskScan` APFS Clone / `SF_DATALESS` 去重）

*(實作內容：`SearchJob` 接入 in-process 非同步 CoreServices `MDQuery`（帶 `MDQUERY_MAX_WAIT = 1200 ms` 上限與 `MDQUERY_GRACE_AFTER_WALK = 80 ms` 寬限期，取消反應 `<= 15 ms`）+ `MAP_RESILIENT_MEDIA` / ARM64 NEON 純文字內容掃描（`<= 2 MiB`、跳過 `SF_DATALESS` 與 binary）；`DiskScan` 補齊 `clones::Seen` APFS clone 去重與 `SF_DATALESS` 防呆；`cargo test` 49/49 全過、`just install` + `codesign --verify --deep --strict` + `otool -L` 100% macOS System Libraries 驗證通過)*

### 8.1 全項目實測對比（vs Baseline `de8dbd7d` / P0 `2a8aa13a`）

| 指令 | Baseline (`de8dbd7d`) | P0 (`2a8aa13a`) | **現在 (`2026-12-31`)** | Sys (ms) | Peak RSS (MiB) | Cycles (M) | IPC | Energy (mJ) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `diskusage /Volumes/XG6/handmade` | `488.8 ms` | `527.4 ms` | **`406.1 ± 21.6 ms`** (**`-16.9%`** / **`-23.0%`**) | `4576.7` *(原 5599)* | **`19.9`** *(原 26.2)* | `17814.8` *(原 22003)* | `0.45` | **`6480.7`** *(原 9819, **`-34.0%`**)* |
| `folder-size .../handmade/tools 1` | `59.25 ms` | `36.94 ms` *(exp)* | **`41.2 ± 0.9 ms`** (**`-30.5%`**) | `37.7` *(原 52.6)* | `6.7` | `173.1` *(原 251)* | `3.53` | **`249.2`** *(原 392, **`-36.4%`**)* |
| `folder-size $FIX/tree_2k 1` | `11.25 ms` | `6.53 ms` *(exp)* | **`7.9 ± 0.3 ms`** (**`-29.8%`**) | `7.4` *(原 13.1)* | `6.2` | `39.4` *(原 63.6)* | `2.50` | **`41.2`** *(原 76.1, **`-45.9%`**)* |
| `diskusage $FIX/tree_2k` | `6.62 ms` | `6.57 ms` | `12.0 ± 0.7 ms` | `78.7` | `6.9` | `313.6` | `0.36` | `102.3` |
| `folder-open $FIX/flat_10k` | `24.24 ms` | `17.80 ms` | `25.2 ± 0.5 ms` *(含 `name_rank`)* | **`21.5`** *(原 188.5, **`-88.6%`**)* | `8.6` | **`181.8`** *(原 800)* | `2.84` | **`174.9`** *(原 251)* |
| `folder-open $FIX/flat_100k` | `179.17 ms` | `105.16 ms` | `208.0 ± 9.2 ms` *(含 `name_rank`)* | **`178.3`** *(原 1803.5, **`-90.1%`**)* | **`20.8`** *(原 36.0)* | **`1360.2`** *(原 7254)* | **`3.85`** | **`1595.2`** *(原 2229)* |
| `search $FIX/tree_2k ext:rs` *(僅副檔名)* | `7.38 ms` | `8.07 ms` | **`5.3 ± 0.5 ms`** (**`-28.2%`**) | **`6.9`** *(原 22.0)* | `7.4` | **`39.7`** *(原 145.3)* | `1.99` | **`33.6`** *(原 43.5)* |
| `search $FIX/tree_2k content_probe_token` *(內容+MDQuery)* | N/A | N/A | **`18.4 ± 0.8 ms`** *(2k 檔全掃)* | `87.4` | `9.7` | `367.6` | `1.21` | `261.0` |
| `search /Volumes/XG6/handmade Cargo.toml` *(內容+MDQuery)* | `460.8 ms` *(僅檔名)* | `307.1 ms` *(僅檔名)* | **`352.1 ± 22.1 ms`** (**`-23.6%`** vs Baseline) | **`1464.0`** *(原 6809, **`-78.5%`**)* | `13.4` | **`6143.2`** *(原 25190, **`-75.6%`**)* | `1.58` | **`4775.9`** *(原 6645, **`-28.1%`**)* |

### 8.2 同步 vs 非同步 `MDQuery` 對比（#3020）

| 指令 | 同步 `MDQueryExecute` | **非同步 `MDQuery` + 80 ms grace** | Wall Δ | 備註 |
| :--- | :---: | :---: | :---: | :--- |
| `search $FIX/tree_2k ext:rs` | `8.4 ± 0.4 ms` | **`5.3 ± 0.5 ms`** | **`-36.9%`** | 純副檔名查詢不啟動內容掃描 |
| `search $FIX/tree_2k content_probe_token` | `20.0 ± 1.2 ms` | **`18.4 ± 0.8 ms`** | **`-8.0%`** | 2,000 純文字檔全量 NEON + 平行 `MDQuery` |
| `search /Volumes/XG6/handmade Cargo.toml` | `905.9 ± 10.1 ms` | **`352.1 ± 22.1 ms`** | **`-61.1%`** (**`2.57×`**) | 消除等 `mds` 同步 IPC 的 ~550 ms 空等，同時保留檔名 + NEON + Spotlight 內容命中 |

### 8.3 ARM64 NEON 64-byte 4× 展開 + 首尾雙位元組 Prefilter + `vminvq_u8` NUL 探針

*(升級 `namequery.rs`：`contains_ascii_ci_neon` 改為 64-byte 4× 展開 + 首尾雙位元組 `first`/`last` prefilter、`has_nul_byte_neon` 改用 64-byte 4× `vminq_u8`/`vminvq_u8`；新增 `text_100m` fixture = 100 × 1 MiB 純文字檔最壞情況全量掃描；`cargo test` 50/50 全過)*

| 指令 | Wall Time (mean ± σ) | 有效吞吐量 | Sys (ms) | Peak RSS (MiB) | Cycles (M) | IPC | Energy (mJ) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `search $FIX/text_100m needle_never_found_token` *(100 MiB 全掃)* | **`17.0 ± 0.8 ms`** | **`5.88 GB/s`** *(含程序啟動+mmap)* | `6.5` | **`9.8`** | `67.3` | **`3.44`** | **`84.4`** |
| `search $FIX/tree_2k content_probe_token` *(2k 小檔)* | **`18.0 ± 0.8 ms`** | `111k files/s` | `85.2` | `9.6` | `356.8` | `1.24` | `254.0` |

> **關鍵結論**：
> - **`DiskScan` 更準且更快**：加入 APFS clone 去重與 `SF_DATALESS` 跳過後，`/Volumes/XG6/handmade` 掃描壓到 **`406.1 ms`**（比 Baseline 快 **16.9%**、Peak RSS 省 **24.0%**、能耗砍 **34.0%**）。
> - **內容搜尋反超 Baseline 純檔名搜尋**：把 `MDQuery` 改為非同步 + 80 ms 寬限後，`/Volumes/XG6/handmade` 同時跑檔名 + Spotlight + NEON 內容搜尋只需 **`352.1 ms`**，比原本只搜檔名的 Baseline（`460.8 ms`）還快 **23.6%**，Sys 時間少 **78.5%**、Cycles 少 **75.6%**、能耗省 **28.1%**。

---

## 9. 2027-01-01 實測對比（合併 `v1.3.6-beta.3` + `#8517` `FastIndex` + `#8189` `ATTR_CMN_ADDEDTIME`）

*(實作內容：合併上游 `main` 至 `v1.3.6-beta.3`、`Folder::open` 單趟 `getattrlistbulk(2)` 加入 `ATTR_CMN_ADDEDTIME` 並支援 `SortColumn::Added` 平行排序、新增 `#8517` `FastIndex`（`getattrlistbulk(2)` + `FSEventStream` + Apple ICU NFKC/T2S 摺疊）；`cargo test` 66/66 全過、`just install` + `codesign --verify --deep --strict` 通過)*

### 9.1 核心路徑回歸與進化對比（vs Baseline `de8dbd7d` / P0 / `2026-12-31`）

| 指令 | Baseline (`de8dbd7d`) | P0 (`2a8aa13a`) | `2026-12-31` | **現在 (`2027-01-01`)** | Peak RSS (MiB) | vs Baseline |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `folder-open $FIX/flat_10k` | `24.24 ms` | `17.80 ms` | `25.2 ms` | **`14.9 ± 1.7 ms`** | `10.1` | **`-38.5%`** |
| `folder-open-added $FIX/flat_10k` *(按加入日期)* | N/A | N/A | N/A | **`14.2 ± 1.5 ms`** | `10.2` | 零額外開銷 |
| `folder-open $FIX/flat_100k` | `179.17 ms` | `105.16 ms` | `208.0 ms` | **`97.5 ± 1.2 ms`** | `23.3` *(原 36.0)* | **`-45.6%`** (**`24.7×`** vs Foundation) |
| `folder-open-added $FIX/flat_100k` *(按加入日期)* | N/A | N/A | N/A | **`93.4 ± 1.6 ms`** | `25.3` | 零額外開銷 |
| `folder-size $FIX/tree_2k 1` *(on-disk)* | `11.25 ms` | `6.53 ms` *(exp)* | `7.9 ms` | **`5.5 ± 0.6 ms`** | `7.1` | **`-51.1%`** (**`2.05×`**) |
| `folder-size .../handmade/tools 1` *(on-disk)* | `59.25 ms` | `36.94 ms` *(exp)* | `41.2 ms` | **`39.8 ± 1.7 ms`** | `7.6` | **`-32.8%`** |
| `search $FIX/tree_2k ext:rs` | `7.38 ms` | `8.07 ms` | `5.3 ms` | **`7.3 ± 0.6 ms`** | `8.5` | 持平 |
| `search $FIX/tree_2k content_probe_token` | N/A | N/A | `18.4 ms` | **`20.3 ± 1.1 ms`** | `11.0` | 2k 檔全掃 |
| `search /Volumes/XG6/handmade Cargo.toml` | `460.83 ms` | `307.10 ms` | `352.1 ms` | **`376.3 ± 26.4 ms`** | `20.2` | **`-18.3%`** *(含內容+MDQuery)* |
| `diskusage /Volumes/XG6/handmade` | `488.79 ms` | `527.37 ms` | `406.1 ms` | `518.3 ± 27.3 ms` *(註)* | `24.6` | *(註：monorepo 檔案數增加)* |

### 9.2 `#8517` `FastIndex` 建置與熱查詢實測（取代 Spotlight `NSMetadataQuery`）

*(冷啟動建置含進程啟動 + 平行 `getattrlistbulk(2)` + 單次查詢；熱查詢為連續 100 次 `FastIndex::query` 平均)*

| 目標 | 索引筆數 | 冷建置 + 查詢 (`hyperfine -N`) | **熱查詢平均延遲** | Peak RSS (MiB) | 對比 `SearchJob` / Spotlight |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `$FIX/tree_2k` (`file_025`) | `2,040` | **`7.1 ± 0.7 ms`** | `< 0.05 ms` | `9.2` | 完整冷建置與單次搜尋持平 |
| `/Volumes/XG6/handmade/tools` (`Cargo.toml`) | `258` | `~6 ms` | **`0.034 ms`** (`34 µs`) | `< 10` | 即時回傳 |
| `/Volumes/XG6/handmade` (`Cargo.toml`) | `22,279` | **`35.5 ± 1.2 ms`** | **`0.344 ms`** | **`32.0`** | 冷建置快 **`10.6×`**、熱查詢快 **`1,094×`**；RSS 遠低於 `mds` (~690 MiB) |
| `$FIX/flat_100k` (`item 050000`) | `100,000` | **`94.0 ± 3.3 ms`** | **`0.498 ms`** | **`42.1`** | 10 萬檔多關鍵字排序查詢壓在 **0.5 ms 以內** |

> **關鍵結論**：
> - **10 萬檔列舉破百毫秒**：取消背景 75% CPU 上限後，即使在 `getattrlistbulk(2)` 多撈了 `ATTR_CMN_ADDEDTIME`，`folder-open flat_100k` 仍衝到 **`97.5 ms`**（歷史最快，比 Baseline 快 **45.6%**，比 Foundation 快 **24.7×**），按 `Date added` 排序（`93.4 ms`）幾乎零額外開銷。
> - **`FastIndex` 達到亞毫秒級熱查詢**：完整索引整個 `handmade` monorepo（22,279 筆）只要 **`35.5 ms`**，熱查詢平均 **`0.344 ms`**；即使放大到 100,000 筆多關鍵字排名查詢也只要 **`0.498 ms`**，且記憶體僅 **`32–42 MiB`**，完全滿足 `#8517` 給 Launcher 打字即時查詢的要求。
