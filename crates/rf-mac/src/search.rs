//! Searching a folder and every folder under it by name (the Windows app's `Location::Search`
//! when no index covers the folder: the disk is walked). On macOS, volume-root searches use
//! `searchfs(2)` when eligible; subdirectory and fallback walks use `getattrlistbulk(2)` on a
//! dedicated `IOPOL_UTILITY` rayon pool so the UI and NVMe stay responsive.

use std::ffi::{OsStr, c_char, c_int, c_void, CString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::diskusage::{
    AttrList, CMN_ERROR, CMN_FLAGS, CMN_NAME, CMN_OBJTYPE, CMN_RETURNED_ATTRS, DIR_MOUNTSTATUS,
    EINVAL, ENOTSUP, MNTSTATUS_MNTPOINT, SF_DATALESS, VDIR, next_batch,
};

/// Folders that are one item to the user: they are found, not walked into.
const PACKAGES: &[&str] = &["app", "bundle", "framework", "photoslibrary", "musiclibrary", "tvlibrary", "plugin", "kext", "xcarchive", "pkg", "rtfd", "pages", "numbers", "key", "imovielibrary", "fcpbundle"];

/// From `<sys/stat.h>`: a folder of the system disk that is one of the Data volume (/Users).
const SF_FIRMLINK: u32 = 0x0080_0000;

/// The most hits a search keeps.
const MAX_HITS: usize = 50_000;

/// Bounded worker count for directory-tree search (avoids saturating the global rayon pool).
const SEARCH_THREADS: usize = 8;

/// What a typed query asks for: see namequery (words, a * / ? pattern, ext:, kind:).
type Query = crate::namequery::NameQuery;

/// A search running in the background; dropped or cancelled, it stops.
#[derive(uniffi::Object)]
pub struct SearchJob {
    hits: Arc<Mutex<Vec<String>>>,
    done: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    folders: Arc<AtomicU64>,
}

#[uniffi::export]
impl SearchJob {
    /// Starts looking under `root` for names matching `query`. Hidden items (a leading dot)
    /// only with `include_hidden`; other disks mounted inside the folder are not walked.
    /// `extra_roots` are other disks (an external one under /Volumes) walked as well, each on its
    /// own: Settings > Files > Search external disks too, for a search from the Home folder.
    #[uniffi::constructor]
    pub fn start(root: String, query: String, include_hidden: bool, extra_roots: Vec<String>) -> Arc<Self> {
        let job = Arc::new(SearchJob {
            hits: Arc::new(Mutex::new(Vec::new())),
            done: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            folders: Arc::new(AtomicU64::new(0)),
        });
        let (hits, done, cancelled, folders) = (job.hits.clone(), job.done.clone(), job.cancelled.clone(), job.folders.clone());
        let q = Query::parse(&query);
        if std::thread::Builder::new()
            .name("rf-search".into())
            .spawn(move || {
                crate::apply_background_io_policy();
                let q = Arc::new(q);
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(SEARCH_THREADS)
                    .thread_name(|i| format!("rf-search-{i}"))
                    .start_handler(|_| crate::apply_background_io_policy())
                    .build()
                    .ok();
                for root in std::iter::once(root).chain(extra_roots) {
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    let root = Path::new(&root);
                    if try_searchfs(root, &q, include_hidden, &hits, &cancelled) {
                        folders.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let dev = std::fs::metadata(root).map(|m| m.dev()).unwrap_or(0);
                    let w = Walk { q: q.clone(), include_hidden, dev, hits: hits.clone(), cancelled: cancelled.clone(), folders: folders.clone() };
                    match &pool {
                        Some(p) => p.install(|| w.walk(root)),
                        None => w.walk(root),
                    }
                }
                done.store(true, Ordering::Release);
            })
            .is_err()
        {
            job.done.store(true, Ordering::Release);
        }
        job
    }

    /// The hits found since the last call (full paths).
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.hits.lock().unwrap())
    }

    /// Whether the walk has finished (or was cancelled).
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// How many folders were looked through so far.
    pub fn folders_seen(&self) -> u64 {
        self.folders.load(Ordering::Relaxed)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Checks via `getattrlist(ATTR_VOL_CAPABILITIES)` whether `path` resides on a
/// case-insensitive volume so `searchfs(2)` substring matching is guaranteed to
/// be case-insensitive like `NameQuery`.
fn is_case_insensitive_volume(path: &Path) -> bool {
    const ATTR_VOL_CAPABILITIES: u32 = 0x0002_0000;
    const VOL_CAP_FMT_CASE_SENSITIVE: u32 = 0x0000_0002;
    #[repr(C)]
    struct VolCapBuf {
        length: u32,
        capabilities: [u32; 4],
        valid: [u32; 4],
    }
    unsafe extern "C" {
        fn getattrlist(path: *const c_char, list: *mut c_void, buf: *mut c_void, size: usize, options: u32) -> c_int;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else { return false };
    let mut want = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: 0,
        volattr: ATTR_VOL_CAPABILITIES,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buf = VolCapBuf { length: 0, capabilities: [0; 4], valid: [0; 4] };
    // SAFETY: `c_path`, `want`, and `buf` are valid for the sizes passed to `getattrlist(2)`.
    if unsafe { getattrlist(c_path.as_ptr(), (&raw mut want).cast(), (&raw mut buf).cast(), size_of::<VolCapBuf>(), 0) } != 0 {
        return false;
    }
    buf.valid[0] & VOL_CAP_FMT_CASE_SENSITIVE != 0 && buf.capabilities[0] & VOL_CAP_FMT_CASE_SENSITIVE == 0
}

/// Returns true if `rel` (relative to the search root) passes through a hidden
/// directory or inside a macOS package bundle.
fn has_skipped_ancestor(rel: &Path) -> bool {
    let Some(parent) = rel.parent() else { return false };
    for comp in parent.components() {
        let name = comp.as_os_str().to_string_lossy();
        if name.starts_with('.') {
            return true;
        }
        if let Some((_, ext)) = name.rsplit_once('.')
            && PACKAGES.contains(&ext.to_ascii_lowercase().as_str())
        {
            return true;
        }
    }
    false
}

/// Uses kernel catalog `searchfs(2)` when `root` is a local case-insensitive
/// volume mount point and the query has a safe ASCII substring pre-filter.
/// Returns `true` if the search completed authoritatively via `searchfs(2)`.
fn try_searchfs(
    root: &Path,
    q: &Query,
    include_hidden: bool,
    hits: &Arc<Mutex<Vec<String>>>,
    cancelled: &Arc<AtomicBool>,
) -> bool {
    if include_hidden || q.is_empty() {
        return false;
    }
    let Some(needle) = q.searchfs_needle() else { return false };
    let Ok(vol) = aapl_io::storage::volume::inspect_volume(root) else { return false };
    if !vol.is_local {
        return false;
    }
    let mount_path = Path::new(&vol.mount_point);
    let Ok(canon_root) = std::fs::canonicalize(root) else { return false };
    if canon_root != mount_path || !is_case_insensitive_volume(mount_path) {
        return false;
    }
    let sf_query = aapl_io::storage::searchfs::SearchFsQuery {
        name_contains: Some(needle),
        partial_name_match: true,
        match_files: true,
        match_dirs: true,
        max_results: MAX_HITS,
        time_limit_ms: 500,
        ..Default::default()
    };
    let Ok(entries) = aapl_io::storage::searchfs::search_volume(mount_path, &sf_query) else {
        return false;
    };
    // WHY: If searchfs hit the cap, the volume may have more pre-filter matches
    // that would pass `q.matches`; fall back to directory walk for completeness.
    if entries.len() >= MAX_HITS {
        return false;
    }
    let mut found = Vec::new();
    for entry in entries {
        if cancelled.load(Ordering::Relaxed) {
            return true;
        }
        if entry.name.starts_with('.') || !q.matches(&entry.name) {
            continue;
        }
        let Some(path) = entry.path else { continue };
        let Ok(rel) = path.strip_prefix(&canon_root) else { continue };
        if has_skipped_ancestor(rel) {
            continue;
        }
        found.push(path.display().to_string());
    }
    if !found.is_empty() {
        let mut guard = hits.lock().unwrap();
        let room = MAX_HITS.saturating_sub(guard.len());
        guard.extend(found.into_iter().take(room));
    }
    true
}

struct Walk {
    q: Arc<Query>,
    include_hidden: bool,
    dev: u64,
    hits: Arc<Mutex<Vec<String>>>,
    cancelled: Arc<AtomicBool>,
    folders: Arc<AtomicU64>,
}

impl Walk {
    fn walk(&self, dir: &Path) {
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let mut found = Vec::new();
        let mut below = Vec::new();
        let bulk = self.list_bulk(dir, &mut found, &mut below);
        match bulk {
            Ok(()) => {}
            Err(e) if matches!(e.raw_os_error(), Some(ENOTSUP | EINVAL)) => {
                found.clear();
                below.clear();
                if self.list_each(dir, &mut found, &mut below).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
        self.folders.fetch_add(1, Ordering::Relaxed);
        if !found.is_empty() {
            let mut hits = self.hits.lock().unwrap();
            if hits.len() < MAX_HITS {
                let room = MAX_HITS - hits.len();
                hits.extend(found.into_iter().take(room));
                if hits.len() >= MAX_HITS {
                    self.cancelled.store(true, Ordering::Relaxed);
                }
            } else {
                self.cancelled.store(true, Ordering::Relaxed);
            }
        }
        use rayon::prelude::*;
        below.par_iter().for_each(|d| self.walk(d));
    }

    /// Single-pass `getattrlistbulk(2)` directory scan: avoids per-subdir `lstat(2)`
    /// for `dev()` checks and skips `SF_DATALESS` cloud-only directories.
    fn list_bulk(&self, dir: &Path, found: &mut Vec<String>, below: &mut Vec<PathBuf>) -> std::io::Result<()> {
        let folder = std::fs::File::open(dir)?;
        let mut want = AttrList {
            bitmapcount: 5,
            reserved: 0,
            commonattr: CMN_RETURNED_ATTRS | CMN_ERROR | CMN_NAME | CMN_OBJTYPE | CMN_FLAGS,
            volattr: 0,
            dirattr: DIR_MOUNTSTATUS,
            fileattr: 0,
            forkattr: 0,
        };
        while !self.cancelled.load(Ordering::Relaxed)
            && next_batch(&folder, &mut want, 0, |e| {
                if e.error != 0 || e.name.is_empty() {
                    return;
                }
                let os_name = OsStr::from_bytes(e.name);
                let name = os_name.to_string_lossy();
                if !self.include_hidden && name.starts_with('.') {
                    return;
                }
                let mut path: Option<PathBuf> = None;
                if !self.q.is_empty() && self.q.matches(&name) {
                    let p = dir.join(os_name);
                    found.push(p.display().to_string());
                    path = Some(p);
                }
                if e.kind == VDIR && e.flags & SF_DATALESS == 0 {
                    let ext = name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
                    if PACKAGES.contains(&ext.as_str()) {
                        return;
                    }
                    let p = path.unwrap_or_else(|| dir.join(os_name));
                    let same_disk = e.mount_status & MNTSTATUS_MNTPOINT == 0 && e.flags & SF_FIRMLINK == 0;
                    if same_disk || std::fs::symlink_metadata(&p).is_ok_and(|m| m.dev() == self.dev) {
                        below.push(p);
                    }
                }
            })?
        {}
        Ok(())
    }

    fn list_each(&self, dir: &Path, found: &mut Vec<String>, below: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for e in std::fs::read_dir(dir)?.flatten() {
            if self.cancelled.load(Ordering::Relaxed) {
                break;
            }
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !self.include_hidden && name.starts_with('.') {
                continue;
            }
            let path = e.path();
            if !self.q.is_empty() && self.q.matches(&name) {
                found.push(path.display().to_string());
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                let ext = name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
                if PACKAGES.contains(&ext.as_str()) {
                    continue;
                }
                if std::fs::symlink_metadata(&path).is_ok_and(|m| m.dev() == self.dev) {
                    below.push(path);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_by_words_and_patterns_and_skips_hidden() {
        let d = std::env::temp_dir().join(format!("rf-mac-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::create_dir_all(d.join(".secret")).unwrap();
        for p in ["a/Rapor 2024.pdf", "a/b/rapor-eski.txt", "a/b/notes.md", ".secret/rapor.pdf"] {
            std::fs::write(d.join(p), b"x").unwrap();
        }
        let run = |q: &str, hidden: bool| {
            let job = SearchJob::start(d.display().to_string(), q.into(), hidden, Vec::new());
            while !job.is_done() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let mut names: Vec<String> = job.take().iter().map(|p| Path::new(p).file_name().unwrap().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };
        assert_eq!(run("rapor", false), ["Rapor 2024.pdf", "rapor-eski.txt"]);
        assert_eq!(run("rapor 2024", false), ["Rapor 2024.pdf"]);
        assert_eq!(run("*.pdf", false), ["Rapor 2024.pdf"]);
        assert_eq!(run("*.pdf", true), ["Rapor 2024.pdf", "rapor.pdf"]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
