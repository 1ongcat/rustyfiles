//! Searching a folder and every folder under it by name (the Windows app's `Location::Search`
//! when no index covers the folder: the disk is walked). On macOS, volume-root searches use
//! `searchfs(2)` when eligible; subdirectory and fallback walks use `getattrlistbulk(2)` on a
//! dedicated `IOPOL_UTILITY` rayon pool so the UI and NVMe stay responsive.

use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_void};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::diskusage::{
    AttrList, CMN_ERROR, CMN_FLAGS, CMN_NAME, CMN_OBJTYPE, CMN_RETURNED_ATTRS, DIR_MOUNTSTATUS,
    EINVAL, ENOTSUP, FILE_DATALENGTH, MNTSTATUS_MNTPOINT, SF_DATALESS, VDIR, VREG, next_batch,
};

/// Folders that are one item to the user: they are found, not walked into.
const PACKAGES: &[&str] = &["app", "bundle", "framework", "photoslibrary", "musiclibrary", "tvlibrary", "plugin", "kext", "xcarchive", "pkg", "rtfd", "pages", "numbers", "key", "imovielibrary", "fcpbundle"];

/// From `<sys/stat.h>`: a folder of the system disk that is one of the Data volume (/Users).
const SF_FIRMLINK: u32 = 0x0080_0000;

/// The most hits a search keeps.
const MAX_HITS: usize = 50_000;

/// Maximum file size (2 MiB) eligible for the ARM64 NEON fallback content scan when
/// Spotlight has not indexed a directory (e.g. unindexed volumes, `/tmp`, freshly written files).
const MAX_CONTENT_SCAN_BYTES: u64 = 2 * 1024 * 1024;

/// Hard upper bound for async CoreServices `MDQuery` gathering before harvesting partial hits.
const MDQUERY_MAX_WAIT: Duration = Duration::from_millis(1200);

/// Grace period given to Spotlight `MDQuery` after the parallel filesystem walk finishes.
const MDQUERY_GRACE_AFTER_WALK: Duration = Duration::from_millis(80);

/// Plain-text / code / config extensions eligible for the NEON fallback content scan.
const TEXT_SCAN_EXTS: &[&str] = &[
    "txt", "md", "markdown", "log", "text", "nfo", "rst", "org", "tex", "csv", "tsv", "json",
    "jsonc", "jsonl", "toml", "yaml", "yml", "xml", "plist", "html", "htm", "xhtml", "css",
    "scss", "sass", "less", "svg", "ini", "cfg", "conf", "config", "env", "properties", "rs",
    "swift", "c", "h", "cpp", "hpp", "cc", "cxx", "m", "mm", "js", "mjs", "cjs", "ts", "tsx",
    "jsx", "py", "pyi", "rb", "go", "java", "kt", "kts", "cs", "php", "sql", "lua", "dart",
    "zig", "sh", "bash", "zsh", "fish", "ps1", "bat", "cmd", "vim", "el", "clj", "ex", "exs",
    "erl", "hs", "ml", "r", "pl", "pm", "diff", "patch", "rtf", "vtt", "srt", "ics", "vcf",
];

/// Extensionless filenames commonly storing plain text.
const TEXT_SCAN_NAMES: &[&str] = &[
    "readme", "license", "licence", "makefile", "justfile", "dockerfile", "cmakelists",
    "gemfile", "podfile", "rakefile", "procfile", "brewfile", "vagrantfile", "authors",
    "changelog", "changes", "todo", "notes",
];

/// Deduplicating sink shared between name walk, `searchfs(2)`, and Spotlight `MDQuery`.
struct HitSink {
    hits: Arc<Mutex<Vec<String>>>,
    seen: Mutex<HashSet<String>>,
    cancelled: Arc<AtomicBool>,
}

impl HitSink {
    fn new(hits: Arc<Mutex<Vec<String>>>, cancelled: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self { hits, seen: Mutex::new(HashSet::new()), cancelled })
    }

    fn push_batch(&self, paths: Vec<String>) {
        if paths.is_empty() || self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let mut seen = self.seen.lock().unwrap();
        if seen.len() >= MAX_HITS {
            self.cancelled.store(true, Ordering::Relaxed);
            return;
        }
        let mut fresh = Vec::new();
        for p in paths {
            if seen.len() >= MAX_HITS {
                self.cancelled.store(true, Ordering::Relaxed);
                break;
            }
            if seen.insert(p.clone()) {
                fresh.push(p);
            }
        }
        drop(seen);
        if !fresh.is_empty() {
            self.hits.lock().unwrap().extend(fresh);
        }
    }
}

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
                let _span = crate::xnu_ops::signpost_log().begin_interval("search_job");
                crate::apply_background_io_policy();
                let q = Arc::new(q);
                let content_terms = q.content_terms();
                let sink = HitSink::new(hits, cancelled.clone());
                for root in std::iter::once(root).chain(extra_roots) {
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    let root_path = Path::new(&root);
                    let profile = crate::xnu_ops::volume_io_profile(root_path);
                    let threads = profile.search_threads();
                    let dev = std::fs::metadata(root_path).map(|m| m.dev()).unwrap_or(0);
                    // Run in-process async CoreServices MDQuery in parallel with the filesystem
                    // search so Spotlight-indexed documents (PDF, DOCX, text) stream in
                    // without blocking the directory walk or hanging on slow `mds` IPC (#3020).
                    let walk_done = Arc::new(AtomicBool::new(false));
                    std::thread::scope(|scope| {
                        if let Some(terms) = content_terms.as_deref() {
                            // Fold local Vision OCR FTS5 hits (screenshots & photos) into results.
                            let ocr_query = terms.join(" ");
                            let ocr_hits = crate::xnu_ops::ocr_search_paths_under(root_path, &ocr_query, 200);
                            if !ocr_hits.is_empty() {
                                sink.push_batch(ocr_hits);
                            }
                            let sink_md = sink.clone();
                            let q_md = q.clone();
                            let cancelled_md = cancelled.clone();
                            let walk_done_md = walk_done.clone();
                            let _ = std::thread::Builder::new()
                                .name("rf-spotlight".into())
                                .spawn_scoped(scope, move || {
                                    crate::apply_background_io_policy();
                                    run_spotlight_content_search(
                                        root_path,
                                        dev,
                                        terms,
                                        &q_md,
                                        include_hidden,
                                        &sink_md,
                                        &cancelled_md,
                                        &walk_done_md,
                                    );
                                });
                        }
                        if try_searchfs(root_path, &q, include_hidden, &sink, &cancelled) {
                            folders.fetch_add(1, Ordering::Relaxed);
                            walk_done.store(true, Ordering::Release);
                            return;
                        }
                        let pool = (threads > 1)
                            .then(|| {
                                rayon::ThreadPoolBuilder::new()
                                    .num_threads(threads)
                                    .thread_name(|i| format!("rf-search-{i}"))
                                    .start_handler(|_| crate::apply_background_io_policy())
                                    .build()
                                    .ok()
                            })
                            .flatten();
                        let w = Walk {
                            q: q.clone(),
                            include_hidden,
                            scan_content: content_terms.is_some(),
                            parallel: pool.is_some(),
                            dev,
                            sink: sink.clone(),
                            cancelled: cancelled.clone(),
                            folders: folders.clone(),
                        };
                        match &pool {
                            Some(p) => p.install(|| w.walk(root_path)),
                            None => w.walk(root_path),
                        }
                        walk_done.store(true, Ordering::Release);
                    });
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
/// directory (when `!include_hidden`) or inside a macOS package bundle.
fn has_skipped_ancestor(rel: &Path, include_hidden: bool) -> bool {
    let Some(parent) = rel.parent() else { return false };
    for comp in parent.components() {
        let name = comp.as_os_str().to_string_lossy();
        if !include_hidden && name.starts_with('.') {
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

/// Escapes a plain-word term for safe inclusion inside a Spotlight `MDQuery` double-quoted literal.
fn escape_mdquery_term(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for ch in term.chars() {
        match ch {
            '\\' | '"' | '\'' | '*' | '?' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Builds a Spotlight predicate matching files whose `kMDItemTextContent` contains every term.
fn build_spotlight_content_predicate(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("kMDItemTextContent == \"*{}*\"cd", escape_mdquery_term(t)))
        .collect::<Vec<_>>()
        .join(" && ")
}

/// Queries the macOS Spotlight index directly in-process via async CoreServices `MDQuery`
/// (zero subprocess overhead, bounded wait) and pushes filtered, deduplicated matches into `sink`.
#[allow(clippy::too_many_arguments)]
fn run_spotlight_content_search(
    root: &Path,
    dev: u64,
    terms: &[String],
    q: &Query,
    include_hidden: bool,
    sink: &HitSink,
    cancelled: &AtomicBool,
    walk_done: &AtomicBool,
) {
    if terms.is_empty() || cancelled.load(Ordering::Relaxed) {
        return;
    }
    let predicate = build_spotlight_content_predicate(terms);
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let paths = spotlight_mdquery_paths(&predicate, &canon_root, MAX_HITS, cancelled, walk_done);
    if paths.is_empty() || cancelled.load(Ordering::Relaxed) {
        return;
    }
    let mut matched = Vec::new();
    for path in paths {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else { continue };
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        if !q.ext_ok(&name) {
            continue;
        }
        let rel = match path.strip_prefix(&canon_root).or_else(|_| path.strip_prefix(root)) {
            Ok(r) => r,
            Err(_) => continue,
        };
        if has_skipped_ancestor(rel, include_hidden) {
            continue;
        }
        if dev != 0 && !std::fs::symlink_metadata(&path).is_ok_and(|m| m.dev() == dev) {
            continue;
        }
        // Preserve caller's root prefix when `root` was a symlink (e.g. `/var` -> `/private/var`).
        let display_path = if root != canon_root { root.join(rel) } else { path };
        matched.push(display_path.display().to_string());
    }
    sink.push_batch(matched);
}

/// Direct CoreFoundation + CoreServices async `MDQuery` FFI returning matching `kMDItemPath`
/// entries, bounded by `MDQUERY_MAX_WAIT` and `MDQUERY_GRACE_AFTER_WALK` after `walk_done`.
fn spotlight_mdquery_paths(
    predicate: &str,
    scope_dir: &Path,
    max_results: usize,
    cancelled: &AtomicBool,
    walk_done: &AtomicBool,
) -> Vec<PathBuf> {
    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFArrayRef = *const c_void;
    type MDQueryRef = *mut c_void;
    type MDItemRef = *const c_void;
    type CFIndex = isize;
    type CFOptionFlags = usize;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    // Asynchronous one-shot query (neither kMDQuerySynchronous nor kMDQueryWantsUpdates).
    const K_MD_QUERY_ASYNC_ONESHOT: CFOptionFlags = 0;

    // SAFETY: CoreFoundation and CoreServices are macOS system frameworks with stable C ABIs.
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: c_void;
        static kCFRunLoopDefaultMode: CFStringRef;
        fn CFRelease(cf: CFTypeRef);
        fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source_handled: u8) -> i32;
        fn CFStringCreateWithBytes(
            alloc: CFTypeRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
        fn CFStringGetCStringPtr(the_string: CFStringRef, encoding: u32) -> *const c_char;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: u32,
        ) -> u8;
        fn CFArrayCreate(
            allocator: CFTypeRef,
            values: *const CFTypeRef,
            num_values: CFIndex,
            call_backs: *const c_void,
        ) -> CFArrayRef;
    }

    // SAFETY: CoreServices Metadata (`MDQuery*` / `MDItem*`) is a standard macOS system framework API.
    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn MDQueryCreate(
            allocator: CFTypeRef,
            query_string: CFStringRef,
            value_list_attrs: CFArrayRef,
            sorting_attrs: CFArrayRef,
        ) -> MDQueryRef;
        fn MDQuerySetSearchScope(query: MDQueryRef, scope_directories: CFArrayRef, scope_options: u32);
        fn MDQuerySetMaxCount(query: MDQueryRef, size: CFIndex);
        fn MDQueryExecute(query: MDQueryRef, option_flags: CFOptionFlags) -> u8;
        fn MDQueryIsGatheringComplete(query: MDQueryRef) -> u8;
        fn MDQueryDisableUpdates(query: MDQueryRef);
        fn MDQueryStop(query: MDQueryRef);
        fn MDQueryGetResultCount(query: MDQueryRef) -> CFIndex;
        fn MDQueryGetResultAtIndex(query: MDQueryRef, idx: CFIndex) -> MDItemRef;
        fn MDItemCopyAttribute(item: MDItemRef, name: CFStringRef) -> CFTypeRef;
    }

    struct CfGuard(CFTypeRef);
    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `CfGuard` exclusively owns a +1 retained CF object.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    struct QueryGuard(MDQueryRef);
    impl Drop for QueryGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `QueryGuard` exclusively owns a +1 retained `MDQueryRef`.
                unsafe {
                    MDQueryStop(self.0);
                    CFRelease(self.0.cast());
                }
            }
        }
    }

    let make_cf_string = |s: &str| -> Option<CfGuard> {
        let len = CFIndex::try_from(s.len()).ok()?;
        // SAFETY: `s.as_ptr()` is valid for `len` UTF-8 bytes.
        let raw = unsafe {
            CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), len, K_CF_STRING_ENCODING_UTF8, 0)
        };
        (!raw.is_null()).then_some(CfGuard(raw))
    };

    let cf_string_to_rust = |cf: CFStringRef| -> Option<String> {
        if cf.is_null() {
            return None;
        }
        // SAFETY: `cf` is a non-null `CFStringRef`.
        let fast = unsafe { CFStringGetCStringPtr(cf, K_CF_STRING_ENCODING_UTF8) };
        if !fast.is_null() {
            // SAFETY: `fast` is a NUL-terminated UTF-8 C string owned by `cf`.
            return Some(unsafe { CStr::from_ptr(fast) }.to_string_lossy().into_owned());
        }
        // SAFETY: `cf` is a valid `CFStringRef`; allocate the worst-case UTF-8 buffer (+1 NUL).
        let max_len = unsafe {
            let len = CFStringGetLength(cf);
            CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1
        };
        let cap = usize::try_from(max_len).ok()?;
        let mut buf = vec![0u8; cap];
        // SAFETY: `buf` has `max_len` writable bytes.
        let ok = unsafe {
            CFStringGetCString(cf, buf.as_mut_ptr().cast::<c_char>(), max_len, K_CF_STRING_ENCODING_UTF8)
        };
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        Some(String::from_utf8_lossy(&buf[..nul]).into_owned())
    };

    let Some(cf_pred) = make_cf_string(predicate) else { return Vec::new() };
    // SAFETY: `cf_pred.0` is a valid `CFStringRef`; NULL allocator and attrs use defaults.
    let query_ref = unsafe { MDQueryCreate(std::ptr::null(), cf_pred.0, std::ptr::null(), std::ptr::null()) };
    if query_ref.is_null() {
        return Vec::new();
    }
    let _query_guard = QueryGuard(query_ref);

    if let Some(cf_scope) = make_cf_string(&scope_dir.to_string_lossy()) {
        let items = [cf_scope.0];
        // SAFETY: `items` holds 1 valid `CFStringRef` and `kCFTypeArrayCallBacks` is a valid CF static.
        let arr = unsafe {
            CFArrayCreate(std::ptr::null(), items.as_ptr(), 1, &raw const kCFTypeArrayCallBacks)
        };
        if !arr.is_null() {
            let _arr_guard = CfGuard(arr);
            // SAFETY: `query_ref` and `arr` are valid non-null CF objects.
            unsafe { MDQuerySetSearchScope(query_ref, arr, 0) };
        }
    }

    if max_results > 0 {
        let max_cf = CFIndex::try_from(max_results).unwrap_or(CFIndex::MAX);
        // SAFETY: `query_ref` is a valid `MDQueryRef`.
        unsafe { MDQuerySetMaxCount(query_ref, max_cf) };
    }

    if cancelled.load(Ordering::Relaxed) {
        return Vec::new();
    }
    // SAFETY: `query_ref` is a valid `MDQueryRef`; async mode pumps replies on this thread's runloop.
    if unsafe { MDQueryExecute(query_ref, K_MD_QUERY_ASYNC_ONESHOT) } == 0 {
        return Vec::new();
    }

    let hard_deadline = Instant::now() + MDQUERY_MAX_WAIT;
    let mut grace_deadline: Option<Instant> = None;
    loop {
        // SAFETY: `query_ref` is an active `MDQueryRef`.
        if unsafe { MDQueryIsGatheringComplete(query_ref) } != 0 {
            break;
        }
        if cancelled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let now = Instant::now();
        if now >= hard_deadline {
            break;
        }
        if walk_done.load(Ordering::Acquire) {
            let gd = *grace_deadline.get_or_insert_with(|| now + MDQUERY_GRACE_AFTER_WALK);
            if now >= gd {
                break;
            }
        }
        // SAFETY: `kCFRunLoopDefaultMode` is a valid CoreFoundation runloop mode constant.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.015, 1) };
    }

    // Freeze result list before iterating so partial or completed results can be read safely.
    // SAFETY: `query_ref` is a valid `MDQueryRef`.
    unsafe {
        MDQueryDisableUpdates(query_ref);
        MDQueryStop(query_ref);
    }

    // SAFETY: `query_ref` is stopped and updates are disabled.
    let count = unsafe { MDQueryGetResultCount(query_ref) }.max(0) as usize;
    let cap = if max_results > 0 { count.min(max_results) } else { count };
    let Some(attr_path) = make_cf_string("kMDItemPath") else { return Vec::new() };

    let mut out = Vec::with_capacity(cap.min(4096));
    for idx in 0..cap {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        // SAFETY: `idx < count` on a completed synchronous `MDQueryRef`.
        let item = unsafe { MDQueryGetResultAtIndex(query_ref, idx as CFIndex) };
        if item.is_null() {
            continue;
        }
        // SAFETY: `item` and `attr_path.0` are valid; `MDItemCopyAttribute` follows the Create Rule.
        let raw_path = unsafe { MDItemCopyAttribute(item, attr_path.0) };
        if raw_path.is_null() {
            continue;
        }
        let path_guard = CfGuard(raw_path);
        if let Some(p) = cf_string_to_rust(path_guard.0) {
            out.push(PathBuf::from(p));
        }
    }
    out
}

/// Returns whether `name` is a plain-text / source / config filename eligible for
/// the NEON fallback content scan.
fn is_text_scannable(name: &str) -> bool {
    if let Some((_, ext)) = name.rsplit_once('.') {
        let lower = ext.to_ascii_lowercase();
        TEXT_SCAN_EXTS.contains(&lower.as_str())
    } else {
        let lower = name.to_ascii_lowercase();
        TEXT_SCAN_NAMES.contains(&lower.as_str())
    }
}

/// Scans `path`'s contents with ARM64 NEON SIMD over a `MAP_RESILIENT_MEDIA` mapping
/// (falling back to buffered read if mmap is unavailable) so unindexed directories
/// and external drives still find text content safely without `SIGBUS`.
fn file_content_matches(path: &Path, size_hint: u64, q: &Query) -> bool {
    if size_hint == 0 || size_hint > MAX_CONTENT_SCAN_BYTES {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    if let Ok(mapped) = aapl_darwin::mem::vm_buffer::ResilientMediaMap::map_file(&file, false) {
        let len = mapped.len().min(MAX_CONTENT_SCAN_BYTES as usize);
        return q.matches_content_bytes(&mapped.as_slice()[..len]);
    }
    let mut buf = Vec::with_capacity((size_hint as usize).min(64 * 1024));
    let mut limited = file.by_ref().take(MAX_CONTENT_SCAN_BYTES);
    if limited.read_to_end(&mut buf).is_err() {
        return false;
    }
    q.matches_content_bytes(&buf)
}

/// Uses kernel catalog `searchfs(2)` when `root` is a local case-insensitive
/// volume mount point and the query has a safe ASCII substring pre-filter.
/// Returns `true` if the search completed authoritatively via `searchfs(2)`.
fn try_searchfs(
    root: &Path,
    q: &Query,
    include_hidden: bool,
    sink: &HitSink,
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
        if has_skipped_ancestor(rel, false) {
            continue;
        }
        found.push(path.display().to_string());
    }
    sink.push_batch(found);
    true
}

struct Walk {
    q: Arc<Query>,
    include_hidden: bool,
    scan_content: bool,
    parallel: bool,
    dev: u64,
    sink: Arc<HitSink>,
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
        self.sink.push_batch(found);
        if self.parallel && below.len() > 1 {
            use rayon::prelude::*;
            below.par_iter().for_each(|d| self.walk(d));
        } else {
            for d in &below {
                self.walk(d);
            }
        }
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
            fileattr: if self.scan_content { FILE_DATALENGTH } else { 0 },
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
                let mut matched = false;
                if !self.q.is_empty() && self.q.matches(&name) {
                    let p = dir.join(os_name);
                    found.push(p.display().to_string());
                    path = Some(p);
                    matched = true;
                }
                if !matched
                    && self.scan_content
                    && e.kind == VREG
                    && e.flags & SF_DATALESS == 0
                    && e.bytes > 0
                    && e.bytes <= MAX_CONTENT_SCAN_BYTES
                    && self.q.ext_ok(&name)
                    && is_text_scannable(&name)
                {
                    let p = dir.join(os_name);
                    if file_content_matches(&p, e.bytes, &self.q) {
                        found.push(p.display().to_string());
                    }
                }
                if e.kind == VDIR && e.flags & SF_DATALESS == 0 {
                    if is_package_name(&name) {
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
            // Build `PathBuf` lazily only for matching hits, content-scanned files, or
            // non-package subdirectories (avoids per-item path allocation during name search).
            let mut path: Option<PathBuf> = None;
            let mut matched = false;
            if !self.q.is_empty() && self.q.matches(&name) {
                let p = e.path();
                found.push(p.display().to_string());
                path = Some(p);
                matched = true;
            }
            let Ok(ft) = e.file_type() else { continue };
            if !matched && self.scan_content && ft.is_file() && self.q.ext_ok(&name) && is_text_scannable(&name)
                && let Ok(meta) = e.metadata()
            {
                let p = path.get_or_insert_with(|| e.path());
                if file_content_matches(p, meta.len(), &self.q) {
                    found.push(p.display().to_string());
                }
            }
            if ft.is_dir() {
                if is_package_name(&name) {
                    continue;
                }
                let p = path.unwrap_or_else(|| e.path());
                if std::fs::symlink_metadata(&p).is_ok_and(|m| m.dev() == self.dev) {
                    below.push(p);
                }
            }
        }
        Ok(())
    }
}

/// Zero-allocation check for macOS bundle/package directory extensions.
fn is_package_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| PACKAGES.iter().any(|p| ext.eq_ignore_ascii_case(p)))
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

    #[test]
    fn finds_file_contents_with_neon_fallback_filters_and_dedups() {
        let d = std::env::temp_dir().join(format!("rf-mac-content-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::create_dir_all(d.join("Demo.app/Contents")).unwrap();
        std::fs::write(d.join("meeting-notes.txt"), b"Quarterly invoice contains XylophoneToken99 and budget").unwrap();
        std::fs::write(d.join("xylophonetoken99-summary.txt"), b"Summary with XylophoneToken99 in both name and body").unwrap();
        std::fs::write(d.join("sub/notes.md"), "這份文件包含繁中秘密關鍵字和 XylophoneToken99".as_bytes()).unwrap();
        std::fs::write(d.join(".hidden-content.txt"), b"XylophoneToken99 hidden").unwrap();
        std::fs::write(d.join("Demo.app/Contents/inside.txt"), b"XylophoneToken99 inside package").unwrap();
        std::fs::write(d.join("binary-fake.txt"), b"\x00\x01\x02XylophoneToken99").unwrap();

        let run = |q: &str, hidden: bool| {
            let job = SearchJob::start(d.display().to_string(), q.into(), hidden, Vec::new());
            while !job.is_done() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let mut names: Vec<String> = job
                .take()
                .iter()
                .map(|p| Path::new(p).file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        // Matches both content-only and name+content files once (deduped), skipping hidden, package, and NUL-binary.
        assert_eq!(
            run("xylophonetoken99", false),
            ["meeting-notes.txt", "notes.md", "xylophonetoken99-summary.txt"]
        );
        // Multi-word AND + ext filter.
        assert_eq!(run("ext:txt invoice xylophonetoken99", false), ["meeting-notes.txt"]);
        assert_eq!(run("-ext:md xylophonetoken99", false), ["meeting-notes.txt", "xylophonetoken99-summary.txt"]);
        // CJK / Unicode content match (issue #3020).
        assert_eq!(run("繁中秘密關鍵字", false), ["notes.md"]);
        // Hidden files included only when requested; package contents remain excluded.
        assert_eq!(
            run("xylophonetoken99", true),
            [".hidden-content.txt", "meeting-notes.txt", "notes.md", "xylophonetoken99-summary.txt"]
        );
        // Globs match names only, not contents.
        assert_eq!(run("*invoice*", false), Vec::<String>::new());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn escapes_spotlight_mdquery_predicate_terms() {
        let terms = vec![r#"foo"bar"#.to_string(), r"a*b?c\d".to_string()];
        let pred = build_spotlight_content_predicate(&terms);
        assert_eq!(
            pred,
            r#"kMDItemTextContent == "*foo\"bar*"cd && kMDItemTextContent == "*a\*b\?c\\d*"cd"#
        );
    }
}
