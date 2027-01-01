//! Optional in-memory fast search index for macOS (issue #8517): names, paths, kinds, sizes,
//! and modification timestamps for user-selected folders and volumes, crawled with single-pass
//! `getattrlistbulk(2)` on an `IOPOL_UTILITY` rayon pool and kept fresh via incremental FSEvents.
//!
//! Designed for sub-millisecond queries from both HyperSearch and external launchers
//! (`RustyFiles --search "<query>" --limit 50`) even when Spotlight indexing is disabled.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Instant, UNIX_EPOCH};

use rayon::prelude::*;

use crate::diskusage::{
    AttrList, CMN_ERROR, CMN_FLAGS, CMN_MODTIME, CMN_NAME, CMN_OBJTYPE, CMN_RETURNED_ATTRS,
    DIR_MOUNTSTATUS, EINVAL, ENOTSUP, FILE_DATALENGTH, MNTSTATUS_MNTPOINT, VDIR, VREG, next_batch,
};

/// From `<sys/stat.h>`: firmlink on the APFS system volume (e.g. `/Users` -> `/System/Volumes/Data/Users`).
const SF_FIRMLINK: u32 = 0x0080_0000;

/// Folders treated as a single item (indexed themselves, never walked into).
const PACKAGES: &[&str] = &[
    "app", "appex", "bundle", "framework", "photoslibrary", "musiclibrary", "tvlibrary",
    "plugin", "prefpane", "kext", "xcarchive", "xcodeproj", "xcworkspace", "playground",
    "pkg", "rtfd", "pages", "numbers", "key", "imovielibrary", "fcpbundle",
];

/// Top-level system folders under `/` excluded from indexing (mirrors `HyperSearchMatch.systemFolders`).
const SYSTEM_TOP_DIRS: &[&str] = &[
    "System", "Library", "private", "usr", "bin", "sbin", "opt", "cores", "dev", "etc", "tmp", "var",
];

/// Generated/dependency directories skipped during crawl to keep RAM lean and results relevant.
const SKIP_DIRS: &[&str] = &[
    "node_modules", "__pycache__", ".git", ".hg", ".svn", "target", ".build", ".venv",
    "venv", ".cache", ".rewit", "DerivedData",
];

/// Hard cap on indexed entries to bound memory usage even if a user picks `/`.
const MAX_INDEX_ENTRIES: usize = 2_000_000;

/// Minimum entry count before switching query scanning to parallel rayon chunks.
const PARALLEL_QUERY_THRESHOLD: usize = 20_000;

/// One search result returned to HyperSearch or external launchers (`RustyFiles --search`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FastIndexHit {
    pub path: String,
    pub name: String,
    /// `"file"`, `"folder"`, or `"app"`.
    pub kind: String,
    pub size: u64,
    /// Modification time in Unix epoch seconds.
    pub modified: i64,
    pub score: i32,
}

/// Live health and build stats for Settings › Advanced.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FastIndexStatus {
    pub entry_count: u64,
    pub indexing: bool,
    pub roots: Vec<String>,
    pub last_build_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ItemKind {
    File = 0,
    Folder = 1,
    App = 2,
}

impl ItemKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
            Self::App => "app",
        }
    }

    fn from_filter(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "file" | "files" => Some(Self::File),
            "folder" | "folders" | "dir" | "directory" => Some(Self::Folder),
            "app" | "apps" | "application" => Some(Self::App),
            _ => None,
        }
    }
}

/// Compact in-memory record (~72 bytes + path/fold strings) for one indexed filesystem entry.
#[derive(Clone, Debug)]
struct IndexEntry {
    path: String,
    /// Byte offset of the basename inside `path`.
    name_offset: u32,
    /// Lowercased, diacritic/NFKC/T2S-folded basename for fast zero-alloc query matching.
    name_fold: String,
    /// Length of the basename stem (without extension) in `name_fold` bytes.
    stem_fold_len: u32,
    kind: ItemKind,
    size: u64,
    modified: i64,
    depth: u16,
}

impl IndexEntry {
    fn new(path: String, kind: ItemKind, size: u64, modified: i64) -> Self {
        let name_offset = path.rfind('/').map_or(0, |i| i + 1) as u32;
        let name = &path[name_offset as usize..];
        let name_fold = fold_text(name);
        let stem_fold_len = match name_fold.rfind('.') {
            Some(dot) if dot > 0 => dot as u32,
            _ => name_fold.len() as u32,
        };
        let depth = path.bytes().filter(|&b| b == b'/').count().min(u16::MAX as usize) as u16;
        Self {
            path,
            name_offset,
            name_fold,
            stem_fold_len,
            kind,
            size,
            modified,
            depth,
        }
    }

    #[inline]
    fn name(&self) -> &str {
        &self.path[self.name_offset as usize..]
    }
}

#[derive(Default)]
struct IndexStore {
    entries: Vec<IndexEntry>,
    /// Maps normalized path -> slot index in `entries` for O(1) FSEvents upsert/delete.
    by_path: HashMap<String, usize>,
}

impl IndexStore {
    fn from_entries(entries: Vec<IndexEntry>) -> Self {
        let mut by_path = HashMap::with_capacity(entries.len());
        let mut deduped = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(&idx) = by_path.get(&entry.path) {
                deduped[idx] = entry;
            } else {
                let idx = deduped.len();
                by_path.insert(entry.path.clone(), idx);
                deduped.push(entry);
            }
        }
        Self { entries: deduped, by_path }
    }

    fn upsert(&mut self, entry: IndexEntry) -> bool {
        if let Some(&idx) = self.by_path.get(&entry.path) {
            self.entries[idx] = entry;
            false
        } else if self.entries.len() < MAX_INDEX_ENTRIES {
            let idx = self.entries.len();
            self.by_path.insert(entry.path.clone(), idx);
            self.entries.push(entry);
            true
        } else {
            false
        }
    }

    fn remove_path(&mut self, path: &str) -> Option<ItemKind> {
        let idx = self.by_path.remove(path)?;
        let removed = self.entries.swap_remove(idx);
        if idx < self.entries.len() {
            let moved_path = self.entries[idx].path.clone();
            self.by_path.insert(moved_path, idx);
        }
        Some(removed.kind)
    }

    fn remove_prefix(&mut self, dir_path: &str) {
        let prefix = if dir_path.ends_with('/') {
            dir_path.to_string()
        } else {
            format!("{dir_path}/")
        };
        let to_remove: Vec<String> = self
            .entries
            .iter()
            .filter(|e| e.path == dir_path || e.path.starts_with(&prefix))
            .map(|e| e.path.clone())
            .collect();
        for p in to_remove {
            self.remove_path(&p);
        }
    }
}

/// Folds a filename or query term into a lowercase, diacritic-insensitive, NFKC + T2S string.
/// Fast path stays allocation-minimal for pure ASCII.
fn fold_text(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let nfkc = aapl_silicon::compute::unicode::normalize_nfkc(s);
    let simp = aapl_silicon::compute::unicode::traditional_to_simplified(&nfkc);
    // Strip combining marks on Latin characters (e.g. macOS NFD accented names) via ASCII Latin fold
    // only when the character is Latin; keep CJK/other scripts intact.
    let mut out = String::with_capacity(simp.len());
    for ch in simp.chars() {
        if ch.is_ascii() {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_alphabetic() && (ch as u32) < 0x0250 {
            let mut buf = [0u8; 4];
            let latin = aapl_silicon::compute::unicode::to_ascii_latin(ch.encode_utf8(&mut buf));
            for c in latin.chars() {
                out.push(c.to_ascii_lowercase());
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

fn is_package_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    PACKAGES.iter().any(|p| p.eq_ignore_ascii_case(ext))
}

fn is_app_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("app"))
}

fn normalize_root(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

/// Returns whether a directory component should be skipped during crawling or event ingestion.
fn should_skip_dir_name(name: &str, parent: &Path, home: Option<&str>) -> bool {
    if name.is_empty() || name.starts_with('.') {
        return true;
    }
    if SKIP_DIRS.contains(&name) {
        return true;
    }
    if parent == Path::new("/") && SYSTEM_TOP_DIRS.contains(&name) {
        return true;
    }
    if let Some(home_dir) = home {
        let lib = format!("{home_dir}/Library");
        let full = join_path(parent, name);
        if full == lib {
            // We do not blindly skip ~/Library here because CloudStorage & iCloud Drive live inside;
            // instead, when parent == ~/Library we allow only CloudStorage and Mobile Documents.
            return false;
        }
        if parent == Path::new(&lib) {
            return name != "CloudStorage" && name != "Mobile Documents";
        }
    }
    false
}

fn should_skip_path(path: &Path, home: Option<&str>) -> bool {
    let s = path.to_string_lossy();
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    if name.starts_with('.') {
        return true;
    }
    if let Some(home_dir) = home {
        let lib_prefix = format!("{home_dir}/Library/");
        if let Some(rest) = s.strip_prefix(&lib_prefix) {
            let mut parts = rest.split('/');
            match parts.next() {
                Some("CloudStorage") => {}
                Some("Mobile Documents") => {
                    let container = parts.next();
                    let sub = parts.next();
                    let allowed = container == Some("com~apple~CloudDocs")
                        || (container.is_some() && sub == Some("Documents"));
                    if !allowed {
                        return true;
                    }
                }
                _ => return true,
            }
        }
    }
    // Check intermediate components for hidden/code/package ancestors.
    let mut cur = path.parent();
    while let Some(p) = cur {
        if let Some(comp) = p.file_name().and_then(|n| n.to_str()) {
            if comp.starts_with('.') || SKIP_DIRS.contains(&comp) || is_package_name(comp) {
                return true;
            }
        }
        cur = p.parent();
    }
    false
}

fn join_path(parent: &Path, name: &str) -> String {
    let p = parent.to_string_lossy();
    if p == "/" {
        format!("/{name}")
    } else if p.ends_with('/') {
        format!("{p}{name}")
    } else {
        format!("{p}/{name}")
    }
}

/// Crawls a directory subtree using single-pass `getattrlistbulk(2)` (with `read_dir` fallback)
/// on the caller's rayon pool, respecting device boundaries, firmlinks, packages, and cancellation.
fn crawl_subtree(
    root: &Path,
    dev: u64,
    home: Option<&str>,
    cancelled: &AtomicBool,
    generation: &AtomicU64,
    my_gen: u64,
    parallel: bool,
) -> Vec<IndexEntry> {
    if cancelled.load(Ordering::Relaxed) || generation.load(Ordering::Relaxed) != my_gen {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut subdirs = Vec::new();
    if !scan_dir_bulk(root, dev, home, &mut entries, &mut subdirs) {
        scan_dir_fallback(root, dev, home, &mut entries, &mut subdirs);
    }
    if subdirs.is_empty() {
        return entries;
    }
    let child_entries: Vec<Vec<IndexEntry>> = if parallel && subdirs.len() > 1 {
        subdirs
            .into_par_iter()
            .map(|sub| crawl_subtree(&sub, dev, home, cancelled, generation, my_gen, true))
            .collect()
    } else {
        subdirs
            .into_iter()
            .map(|sub| crawl_subtree(&sub, dev, home, cancelled, generation, my_gen, false))
            .collect()
    };
    for batch in child_entries {
        if entries.len() >= MAX_INDEX_ENTRIES {
            break;
        }
        let room = MAX_INDEX_ENTRIES - entries.len();
        entries.extend(batch.into_iter().take(room));
    }
    entries
}

fn scan_dir_bulk(
    dir: &Path,
    dev: u64,
    home: Option<&str>,
    entries: &mut Vec<IndexEntry>,
    subdirs: &mut Vec<PathBuf>,
) -> bool {
    let Ok(folder) = std::fs::File::open(dir) else {
        return false;
    };
    let mut want = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: CMN_RETURNED_ATTRS | CMN_NAME | CMN_ERROR | CMN_OBJTYPE | CMN_MODTIME | CMN_FLAGS,
        volattr: 0,
        dirattr: DIR_MOUNTSTATUS,
        fileattr: FILE_DATALENGTH,
        forkattr: 0,
    };
    loop {
        match next_batch(&folder, &mut want, 0, |e| {
            if e.error != 0 || e.name.is_empty() {
                return;
            }
            let Ok(name) = std::str::from_utf8(e.name) else {
                return;
            };
            if name.starts_with('.') {
                return;
            }
            let full = join_path(dir, name);
            let modified = e.mtime_ms / 1000;
            if e.kind == VDIR {
                if is_package_name(name) {
                    let kind = if is_app_name(name) { ItemKind::App } else { ItemKind::Folder };
                    entries.push(IndexEntry::new(full, kind, 0, modified));
                    return;
                }
                if should_skip_dir_name(name, dir, home) {
                    return;
                }
                let path = PathBuf::from(&full);
                // Do not traverse firmlinks or other mounted volumes unless explicitly added as a root.
                if e.flags & SF_FIRMLINK != 0 {
                    return;
                }
                if e.mount_status & MNTSTATUS_MNTPOINT != 0
                    && std::fs::symlink_metadata(&path).is_ok_and(|m| m.dev() != dev)
                {
                    return;
                }
                // Don't index ~/Library itself as a search result, only walk into CloudStorage / Mobile Documents.
                let is_home_lib = home.is_some_and(|h| full == format!("{h}/Library"));
                if !is_home_lib {
                    entries.push(IndexEntry::new(full, ItemKind::Folder, 0, modified));
                }
                subdirs.push(path);
            } else {
                let size = if e.kind == VREG { e.bytes } else { 0 };
                entries.push(IndexEntry::new(full, ItemKind::File, size, modified));
            }
        }) {
            Ok(true) => {}
            Ok(false) => return true,
            Err(e) if matches!(e.raw_os_error(), Some(ENOTSUP | EINVAL)) => return false,
            Err(_) => return true,
        }
    }
}

fn scan_dir_fallback(
    dir: &Path,
    dev: u64,
    home: Option<&str>,
    entries: &mut Vec<IndexEntry>,
    subdirs: &mut Vec<PathBuf>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for item in rd.flatten() {
        let os_name = item.file_name();
        let bytes = os_name.as_bytes();
        if bytes.is_empty() || bytes[0] == b'.' {
            continue;
        }
        let Ok(name) = std::str::from_utf8(bytes) else {
            continue;
        };
        let path = item.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        let full = path.to_string_lossy().into_owned();
        if meta.is_dir() {
            if is_package_name(name) {
                let kind = if is_app_name(name) { ItemKind::App } else { ItemKind::Folder };
                entries.push(IndexEntry::new(full, kind, 0, modified));
                continue;
            }
            if should_skip_dir_name(name, dir, home) || meta.dev() != dev {
                continue;
            }
            let is_home_lib = home.is_some_and(|h| full == format!("{h}/Library"));
            if !is_home_lib {
                entries.push(IndexEntry::new(full, ItemKind::Folder, 0, modified));
            }
            subdirs.push(path);
        } else {
            entries.push(IndexEntry::new(full, ItemKind::File, meta.len(), modified));
        }
    }
}

/// Scores how well `word` matches `name_fold` (both already folded):
/// - `3`: name starts with `word`
/// - `2`: a word boundary inside `name_fold` starts with `word`
/// - `1`: substring match anywhere inside `name_fold`
/// - `0`: no match
#[inline]
fn word_match_score(name_fold: &str, word: &str) -> i32 {
    let mut best = 0i32;
    let mut start = 0usize;
    let bytes = name_fold.as_bytes();
    while let Some(rel) = name_fold[start..].find(word) {
        let pos = start + rel;
        if pos == 0 {
            return 3;
        }
        let prev = bytes[pos - 1];
        let boundary = !prev.is_ascii_alphanumeric() && prev < 0x80;
        let score = if boundary { 2 } else { 1 };
        if score > best {
            best = score;
            if best == 2 {
                // Only 3 (pos == 0) can beat 2, and pos > 0 here.
                return 2;
            }
        }
        start = pos + 1;
        while start < bytes.len() && !name_fold.is_char_boundary(start) {
            start += 1;
        }
    }
    best
}

#[derive(Clone, Debug)]
struct RankedCandidate<'a> {
    entry: &'a IndexEntry,
    match_sum: i32,
    whole_hits: i32,
    score: i32,
}

impl<'a> RankedCandidate<'a> {
    fn cmp_best(&self, other: &Self) -> std::cmp::Ordering {
        // Apps first, then match_sum desc, then shallower depth asc, then whole_hits desc,
        // then shorter name asc, then path asc.
        let a_app = self.entry.kind == ItemKind::App;
        let b_app = other.entry.kind == ItemKind::App;
        b_app
            .cmp(&a_app)
            .then_with(|| other.match_sum.cmp(&self.match_sum))
            .then_with(|| self.entry.depth.cmp(&other.entry.depth))
            .then_with(|| other.whole_hits.cmp(&self.whole_hits))
            .then_with(|| self.entry.name_fold.len().cmp(&other.entry.name_fold.len()))
            .then_with(|| self.entry.path.cmp(&other.entry.path))
    }
}

fn score_entry<'a>(
    entry: &'a IndexEntry,
    words: &[String],
    kind_filter: Option<ItemKind>,
    root_prefix: Option<&str>,
) -> Option<RankedCandidate<'a>> {
    if let Some(kf) = kind_filter
        && entry.kind != kf
    {
        return None;
    }
    if let Some(rp) = root_prefix
        && !entry.path.starts_with(rp)
    {
        return None;
    }
    let mut match_sum = 0i32;
    let mut whole_hits = 0i32;
    let stem = &entry.name_fold[..entry.stem_fold_len as usize];
    for w in words {
        let m = word_match_score(&entry.name_fold, w);
        if m == 0 {
            return None;
        }
        match_sum += m;
        if entry.name_fold == *w || stem == *w {
            whole_hits += 1;
        }
    }
    let app_bonus = if entry.kind == ItemKind::App { 1000 } else { 0 };
    let depth_penalty = (entry.depth as i32).min(20) * 5;
    let score = app_bonus + match_sum * 100 + whole_hits * 50 - depth_penalty;
    Some(RankedCandidate {
        entry,
        match_sum,
        whole_hits,
        score,
    })
}

/// Optional macOS fast search index: crawls user-selected folders/volumes with `getattrlistbulk(2)`
/// and accepts incremental FSEvents updates for sub-millisecond queries from HyperSearch and
/// `RustyFiles --search`.
#[derive(uniffi::Object)]
pub struct FastIndex {
    store: Arc<RwLock<IndexStore>>,
    roots: Arc<RwLock<Vec<String>>>,
    indexing: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    last_build_ms: Arc<AtomicU64>,
}

#[uniffi::export]
impl FastIndex {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            store: Arc::new(RwLock::new(IndexStore::default())),
            roots: Arc::new(RwLock::new(Vec::new())),
            indexing: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            last_build_ms: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Sets the indexed root folders/volumes and kicks off a background `getattrlistbulk(2)` build.
    pub fn set_roots(&self, roots: Vec<String>) {
        let mut seen = HashSet::new();
        let clean: Vec<String> = roots
            .into_iter()
            .map(|r| normalize_root(&r))
            .filter(|r| !r.is_empty() && seen.insert(r.clone()))
            .collect();
        *self.roots.write().unwrap_or_else(|e| e.into_inner()) = clean;
        self.rebuild();
    }

    /// Rebuilds the in-memory index in the background for the configured roots.
    pub fn rebuild(&self) {
        let roots = self.roots.read().unwrap_or_else(|e| e.into_inner()).clone();
        if roots.is_empty() {
            self.stop();
            return;
        }
        let my_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.cancelled.store(false, Ordering::SeqCst);
        self.indexing.store(true, Ordering::SeqCst);

        let store = self.store.clone();
        let indexing = self.indexing.clone();
        let cancelled = self.cancelled.clone();
        let generation = self.generation.clone();
        let last_build_ms = self.last_build_ms.clone();

        let _ = std::thread::Builder::new()
            .name("rf-fast-index".into())
            .spawn(move || {
                let _span = crate::xnu_ops::signpost_log().begin_interval("fast_index_build");
                crate::apply_background_io_policy();
                let started = Instant::now();
                let home = std::env::var("HOME").ok();
                let mut all_entries = Vec::new();
                for root in &roots {
                    if cancelled.load(Ordering::Relaxed) || generation.load(Ordering::Relaxed) != my_gen {
                        return;
                    }
                    let root_path = Path::new(root);
                    let Ok(meta) = std::fs::metadata(root_path) else {
                        continue;
                    };
                    let dev = meta.dev();
                    let profile = crate::xnu_ops::volume_io_profile(root_path);
                    let threads = profile.search_threads();
                    let pool = (threads > 1)
                        .then(|| {
                            rayon::ThreadPoolBuilder::new()
                                .num_threads(threads)
                                .thread_name(|i| format!("rf-fidx-{i}"))
                                .start_handler(|_| crate::apply_background_io_policy())
                                .build()
                                .ok()
                        })
                        .flatten();
                    let batch = match &pool {
                        Some(p) => p.install(|| {
                            crawl_subtree(root_path, dev, home.as_deref(), &cancelled, &generation, my_gen, true)
                        }),
                        None => crawl_subtree(root_path, dev, home.as_deref(), &cancelled, &generation, my_gen, false),
                    };
                    if all_entries.len() < MAX_INDEX_ENTRIES {
                        let room = MAX_INDEX_ENTRIES - all_entries.len();
                        all_entries.extend(batch.into_iter().take(room));
                    }
                }
                if cancelled.load(Ordering::Relaxed) || generation.load(Ordering::Relaxed) != my_gen {
                    return;
                }
                let built = IndexStore::from_entries(all_entries);
                *store.write().unwrap_or_else(|e| e.into_inner()) = built;
                last_build_ms.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                if generation.load(Ordering::Relaxed) == my_gen {
                    indexing.store(false, Ordering::SeqCst);
                }
            });
    }

    /// Cancels any in-flight build and releases all indexed entries from memory.
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.cancelled.store(true, Ordering::SeqCst);
        self.indexing.store(false, Ordering::SeqCst);
        *self.store.write().unwrap_or_else(|e| e.into_inner()) = IndexStore::default();
        self.last_build_ms.store(0, Ordering::Relaxed);
    }

    /// Applies an incremental FSEvents batch:
    /// - `rescan_dirs`: directories flagged with `MustScanSubDirs` / `RootChanged` / `EventIdsWrapped`
    /// - `changed_paths`: individual file/folder paths created, modified, renamed, or deleted
    pub fn apply_fs_events(&self, changed_paths: Vec<String>, rescan_dirs: Vec<String>) {
        if changed_paths.is_empty() && rescan_dirs.is_empty() {
            return;
        }
        let roots = self.roots.read().unwrap_or_else(|e| e.into_inner()).clone();
        if roots.is_empty() {
            return;
        }
        let home = std::env::var("HOME").ok();
        let my_gen = self.generation.load(Ordering::Relaxed);

        let is_under_roots = |p: &str| -> bool {
            roots.iter().any(|r| {
                r == "/" || p == r || p.strip_prefix(r.as_str()).is_some_and(|rest| rest.starts_with('/'))
            })
        };

        // 1. Subtree rescans (off-lock crawl, then swap into store).
        for raw_dir in rescan_dirs {
            let dir = normalize_root(&raw_dir);
            if !is_under_roots(&dir) {
                continue;
            }
            let dir_path = Path::new(&dir);
            let crawled = if let Ok(meta) = std::fs::metadata(dir_path) {
                if meta.is_dir() && !should_skip_path(dir_path, home.as_deref()) {
                    crawl_subtree(dir_path, meta.dev(), home.as_deref(), &self.cancelled, &self.generation, my_gen, false)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let mut store = self.store.write().unwrap_or_else(|e| e.into_inner());
            store.remove_prefix(&dir);
            for entry in crawled {
                store.upsert(entry);
            }
        }

        // 2. Individual file/folder events.
        if changed_paths.is_empty() {
            return;
        }
        let mut new_dirs_to_crawl: Vec<(PathBuf, u64)> = Vec::new();
        {
            let mut store = self.store.write().unwrap_or_else(|e| e.into_inner());
            for raw in changed_paths {
                let p = normalize_root(&raw);
                if p.is_empty() || !is_under_roots(&p) {
                    continue;
                }
                let path = Path::new(&p);
                if should_skip_path(path, home.as_deref()) {
                    store.remove_path(&p);
                    continue;
                }
                match std::fs::symlink_metadata(path) {
                    Ok(meta) => {
                        let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
                        let modified = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map_or(0, |d| d.as_secs() as i64);
                        let is_dir = meta.is_dir();
                        let kind = if is_dir {
                            if is_app_name(name) {
                                ItemKind::App
                            } else {
                                ItemKind::Folder
                            }
                        } else {
                            ItemKind::File
                        };
                        let size = if is_dir { 0 } else { meta.len() };
                        let was_new = store.upsert(IndexEntry::new(p.clone(), kind, size, modified));
                        if was_new && is_dir && !is_package_name(name) {
                            new_dirs_to_crawl.push((path.to_path_buf(), meta.dev()));
                        }
                    }
                    Err(_) => {
                        if let Some(prev_kind) = store.remove_path(&p)
                            && prev_kind == ItemKind::Folder
                        {
                            store.remove_prefix(&p);
                        }
                    }
                }
            }
        }
        // Crawl any newly-appeared directories (e.g. a folder moved into an indexed root) off-lock.
        if !new_dirs_to_crawl.is_empty() {
            let mut additions = Vec::new();
            for (dir_path, dev) in new_dirs_to_crawl {
                additions.extend(crawl_subtree(
                    &dir_path,
                    dev,
                    home.as_deref(),
                    &self.cancelled,
                    &self.generation,
                    my_gen,
                    false,
                ));
            }
            if !additions.is_empty() {
                let mut store = self.store.write().unwrap_or_else(|e| e.into_inner());
                for entry in additions {
                    store.upsert(entry);
                }
            }
        }
    }

    /// Queries the in-memory index, returning up to `limit` best-ranked hits.
    /// Safe to call from any thread (including the Unix socket server) with zero main-thread hops.
    pub fn query(
        &self,
        text: String,
        limit: u32,
        kind_filter: Option<String>,
        root_filter: Option<String>,
    ) -> Vec<FastIndexHit> {
        let words: Vec<String> = text
            .split_whitespace()
            .map(fold_text)
            .filter(|w| !w.is_empty())
            .collect();
        if words.is_empty() || limit == 0 {
            return Vec::new();
        }
        let max_hits = (limit as usize).min(500);
        let kf = kind_filter.as_deref().and_then(ItemKind::from_filter);
        let root_prefix = root_filter
            .as_deref()
            .map(normalize_root)
            .filter(|r| !r.is_empty())
            .map(|r| if r == "/" { r } else { format!("{r}/") });

        let store = self.store.read().unwrap_or_else(|e| e.into_inner());
        let entries = &store.entries;
        if entries.is_empty() {
            return Vec::new();
        }

        let mut ranked: Vec<RankedCandidate<'_>> = if entries.len() >= PARALLEL_QUERY_THRESHOLD {
            entries
                .par_iter()
                .filter_map(|e| score_entry(e, &words, kf, root_prefix.as_deref()))
                .collect()
        } else {
            entries
                .iter()
                .filter_map(|e| score_entry(e, &words, kf, root_prefix.as_deref()))
                .collect()
        };

        if ranked.len() > max_hits {
            ranked.select_nth_unstable_by(max_hits, RankedCandidate::cmp_best);
            ranked.truncate(max_hits);
        }
        ranked.sort_unstable_by(RankedCandidate::cmp_best);

        ranked
            .into_iter()
            .map(|r| FastIndexHit {
                path: r.entry.path.clone(),
                name: r.entry.name().to_string(),
                kind: r.entry.kind.as_str().to_string(),
                size: r.entry.size,
                modified: r.entry.modified,
                score: r.score,
            })
            .collect()
    }

    /// Returns current entry count, indexing state, roots, and last build duration.
    pub fn status(&self) -> FastIndexStatus {
        let count = self.store.read().unwrap_or_else(|e| e.into_inner()).entries.len() as u64;
        let roots = self.roots.read().unwrap_or_else(|e| e.into_inner()).clone();
        FastIndexStatus {
            entry_count: count,
            indexing: self.indexing.load(Ordering::Relaxed),
            roots,
            last_build_ms: self.last_build_ms.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    fn wait_until_ready(idx: &FastIndex) {
        for _ in 0..200 {
            if !idx.status().indexing {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("fast index did not finish building in time");
    }

    #[test]
    fn indexes_ranks_and_updates_incrementally() {
        let tmp = std::env::temp_dir().join(format!("rf-fast-index-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("Projects/Plan")).unwrap();
        fs::create_dir_all(tmp.join("node_modules/plan_parter_ignored")).unwrap();
        fs::create_dir_all(tmp.join("Demo.app/Contents/MacOS")).unwrap();
        fs::write(tmp.join("plan_parter.pdf"), b"hello pdf").unwrap();
        fs::write(tmp.join("Projects/Plan/plan_parter_v2.md"), b"nested").unwrap();
        fs::write(tmp.join("node_modules/plan_parter_ignored/index.js"), b"skip").unwrap();
        fs::write(tmp.join("Demo.app/Contents/MacOS/Demo"), b"inside app").unwrap();
        fs::write(tmp.join(".hidden_plan_parter"), b"hidden").unwrap();
        fs::write(tmp.join("繁體計畫書.txt"), b"cjk").unwrap();

        let idx = FastIndex::new();
        idx.set_roots(vec![tmp.to_string_lossy().into_owned()]);
        wait_until_ready(&idx);

        let st = idx.status();
        assert!(!st.indexing);
        assert!(st.entry_count >= 5, "expected at least 5 entries, got {}", st.entry_count);

        // Multi-word query ranks shallower exact/prefix match first and excludes node_modules & hidden.
        let hits = idx.query("plan parter".into(), 50, None, None);
        assert_eq!(hits.len(), 2, "unexpected hits: {hits:?}");
        assert!(hits[0].path.ends_with("/plan_parter.pdf"));
        assert_eq!(hits[0].kind, "file");
        assert_eq!(hits[0].size, 9);
        assert!(hits[1].path.ends_with("/plan_parter_v2.md"));

        // Package (.app) is indexed as kind="app", its internal Contents are NOT indexed.
        let app_hits = idx.query("Demo".into(), 10, None, None);
        assert_eq!(app_hits.len(), 1);
        assert_eq!(app_hits[0].kind, "app");

        // Traditional/Simplified CJK folding works (Apple ICU phrase-aware T2S maps 繁體計畫書 -> 繁体计划书).
        let cjk_hits = idx.query("繁体计划".into(), 10, None, None);
        assert_eq!(cjk_hits.len(), 1);
        assert!(cjk_hits[0].path.ends_with("/繁體計畫書.txt"));

        // Incremental create via FSEvents.
        let created = tmp.join("plan_parter_fresh.txt");
        fs::write(&created, b"fresh content").unwrap();
        idx.apply_fs_events(vec![created.to_string_lossy().into_owned()], vec![]);
        let hits_after_create = idx.query("plan parter".into(), 50, None, None);
        assert_eq!(hits_after_create.len(), 3);

        // Incremental delete via FSEvents.
        fs::remove_file(&created).unwrap();
        idx.apply_fs_events(vec![created.to_string_lossy().into_owned()], vec![]);
        let hits_after_delete = idx.query("plan parter".into(), 50, None, None);
        assert_eq!(hits_after_delete.len(), 2);

        // Stop frees all memory.
        idx.stop();
        assert_eq!(idx.status().entry_count, 0);

        let _ = fs::remove_dir_all(&tmp);
    }
}
