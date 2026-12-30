//! Native XNU / Darwin file, volume, memory-pressure, Keychain, and APFS
//! metadata operations backed by `aapl_darwin` and `aapl_io` (100% macOS
//! system libraries, zero third-party dylibs).

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::FsError;

// ---------------------------------------------------------------------------
// P1-1: removefile(3) — low-memory DFS recursive delete + cooperative cancel
// ---------------------------------------------------------------------------

/// Recursively removes `path` using Darwin `removefile(3)` with
/// `REMOVEFILE_RECURSIVE_SLIM | REMOVEFILE_CLEAR_PURGEABLE`.
/// Returns the number of entries removed.
#[uniffi::export]
pub fn remove_path_slim(path: String) -> Result<u64, FsError> {
    let p = Path::new(&path);
    let report = aapl_io::storage::removefile::remove_path(
        p,
        aapl_io::storage::removefile::RemoveOptions::slim_tree(),
    )
    .map_err(|e| FsError::from_io(p, e))?;
    Ok(report.removed_entries)
}

/// Overwrites regular file `path` with a single pass of zeroes before unlinking
/// (`REMOVEFILE_SECURE_1_PASS_ZERO`).
#[uniffi::export]
pub fn remove_path_secure_zero(path: String) -> Result<u64, FsError> {
    let p = Path::new(&path);
    let report = aapl_io::storage::removefile::remove_path(
        p,
        aapl_io::storage::removefile::RemoveOptions::secure_zero_file(),
    )
    .map_err(|e| FsError::from_io(p, e))?;
    Ok(report.removed_entries)
}

/// Cancellation handle for an in-flight `removefile(3)` operation.
#[derive(uniffi::Object)]
pub struct RemoveHandle {
    cancelled: AtomicBool,
}

#[uniffi::export]
impl RemoveHandle {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self { cancelled: AtomicBool::new(false) })
    }

    /// Requests cooperative cancellation of `remove_slim` via `removefile_cancel()`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Runs `removefile(3)` (`slim_tree`) with cooperative cancellation.
    /// Returns the number of entries removed before completion or cancellation.
    pub fn remove_slim(&self, path: String) -> Result<u64, FsError> {
        let p = Path::new(&path);
        let report = aapl_io::storage::removefile::remove_path_cancellable(
            p,
            aapl_io::storage::removefile::RemoveOptions::slim_tree(),
            &self.cancelled,
        )
        .map_err(|e| FsError::from_io(p, e))?;
        Ok(report.removed_entries)
    }
}

// ---------------------------------------------------------------------------
// P1-2: renamex_np(RENAME_EXCL / RENAME_SWAP) + APFS clonefile(2)
// ---------------------------------------------------------------------------

/// Atomically renames `from` to `to`, failing with an error if `to` already
/// exists (`renamex_np(RENAME_EXCL)` — zero TOCTOU race).
#[uniffi::export]
pub fn atomic_rename_excl(from: String, to: String) -> Result<(), FsError> {
    let src = Path::new(&from);
    let dst = Path::new(&to);
    aapl_io::storage::file_ops::rename_exclusive(src, dst).map_err(|e| FsError::from_io(dst, e))
}

/// Atomically swaps `a` and `b` in place (`renamex_np(RENAME_SWAP)`).
#[uniffi::export]
pub fn atomic_swap(a: String, b: String) -> Result<(), FsError> {
    let pa = Path::new(&a);
    let pb = Path::new(&b);
    aapl_io::storage::file_ops::atomic_swap(pa, pb).map_err(|e| FsError::from_io(pa, e))
}

/// Clones `src` to `dst` using APFS copy-on-write (`clonefile(2)`), falling back
/// to `copyfile(COPYFILE_CLONE | COPYFILE_ALL)` if cross-volume.
#[uniffi::export]
pub fn clone_item(src: String, dst: String) -> Result<(), FsError> {
    let s = Path::new(&src);
    let d = Path::new(&dst);
    match aapl_io::storage::apfs::clone_file(s, d) {
        Ok(()) => Ok(()),
        Err(_) => aapl_io::storage::apfs::copy_file_clone_all(s, d)
            .map_err(|e| FsError::from_io(d, e)),
    }
}

// ---------------------------------------------------------------------------
// P1-4: DiskArbitration watcher + non-blocking statfs/APFS volume probing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct VolumeInfo {
    pub fs_type: String,
    pub mount_point: String,
    pub is_local: bool,
    pub is_removable: bool,
    pub supports_clone: bool,
    pub supports_sparse: bool,
    pub available_bytes: u64,
    pub total_bytes: u64,
    pub important_available_bytes: Option<u64>,
    pub opportunistic_available_bytes: Option<u64>,
}

/// Probes volume capabilities and APFS purgeable-aware space for `path` via
/// `statfs` + `getattrlist(ATTR_VOL_CAPABILITIES)`.
#[uniffi::export]
pub fn probe_volume(path: String) -> Option<VolumeInfo> {
    let p = Path::new(&path);
    let cap = aapl_io::storage::volume::inspect_volume(p).ok()?;
    let space = if cap.is_local {
        aapl_io::storage::volume::inspect_volume_space(p).ok()
    } else {
        None
    };
    Some(VolumeInfo {
        fs_type: cap.fs_type,
        mount_point: cap.mount_point,
        is_local: cap.is_local,
        is_removable: cap.is_removable,
        supports_clone: cap.supports_clone,
        supports_sparse: cap.supports_sparse_files,
        available_bytes: space.as_ref().map_or(cap.available_bytes, |s| s.available_bytes),
        total_bytes: space.as_ref().map_or(cap.total_bytes, |s| s.total_bytes),
        important_available_bytes: space.as_ref().and_then(|s| s.important_available_bytes),
        opportunistic_available_bytes: space.as_ref().and_then(|s| s.opportunistic_available_bytes),
    })
}

/// Callback invoked from `DiskArbitration` (`DASession`) when volumes appear or disappear.
#[uniffi::export(with_foreign)]
pub trait VolumeWatchListener: Send + Sync {
    fn volume_changed(&self, appeared: bool, mount_point: String, bsd_name: String);
}

/// Background `DiskArbitration` (`DASession`) volume watcher bound to a `DispatchWorkloop`.
#[derive(uniffi::Object)]
pub struct VolumeWatcher {
    _inner: aapl_io::storage::disk_arb::DiskWatcher,
}

#[uniffi::export]
impl VolumeWatcher {
    #[uniffi::constructor]
    pub fn start(listener: Arc<dyn VolumeWatchListener>) -> Result<Arc<Self>, FsError> {
        let inner = aapl_io::storage::disk_arb::DiskWatcher::start(move |ev| {
            let (appeared, info) = match ev {
                aapl_io::storage::disk_arb::DiskEvent::Appeared(i) => (true, i),
                aapl_io::storage::disk_arb::DiskEvent::Disappeared(i) => (false, i),
            };
            let mount = info
                .mount_path
                .map(|p| p.display().to_string())
                .or(info.volume_path)
                .unwrap_or_default();
            let bsd = info.bsd_name.unwrap_or_default();
            listener.volume_changed(appeared, mount, bsd);
        })
        .map_err(|message| FsError::Other { path: String::new(), message })?;
        Ok(Arc::new(Self { _inner: inner }))
    }
}

// ---------------------------------------------------------------------------
// P2-1: Kernel memory pressure monitor (DISPATCH_SOURCE_TYPE_MEMORYPRESSURE)
//       + VM_PURGEABLE byte cache (aapl_darwin::mem::purgeable_cache)
// ---------------------------------------------------------------------------

/// Receives macOS kernel memory-pressure transitions: `0` = Normal, `1` = Warn, `2` = Critical.
#[uniffi::export(with_foreign)]
pub trait MemoryPressureListener: Send + Sync {
    fn on_pressure(&self, level: u8);
}

#[derive(uniffi::Object)]
pub struct PressureGuard {
    _inner: aapl_darwin::mem::memory_pressure::MemoryPressureMonitor,
}

#[uniffi::export]
impl PressureGuard {
    #[uniffi::constructor]
    pub fn start(listener: Arc<dyn MemoryPressureListener>) -> Result<Arc<Self>, FsError> {
        let inner = aapl_darwin::mem::memory_pressure::MemoryPressureMonitor::start(move |lvl| {
            let code = match lvl {
                aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Normal => 0,
                aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Warning => 1,
                aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Critical => 2,
            };
            listener.on_pressure(code);
        })
        .ok_or_else(|| FsError::Other { path: String::new(), message: "MemoryPressureMonitor unavailable".into() })?;
        Ok(Arc::new(Self { _inner: inner }))
    }
}

/// Kernel-reclaimable `VM_PURGEABLE` byte cache wired to `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`.
#[derive(uniffi::Object)]
pub struct PurgeableByteCache {
    inner: aapl_darwin::mem::purgeable_cache::PurgeableCache,
}

#[uniffi::export]
impl PurgeableByteCache {
    #[uniffi::constructor]
    pub fn new(max_bytes: u64) -> Arc<Self> {
        let cfg = aapl_darwin::mem::purgeable_cache::PurgeableCacheConfig {
            max_bytes: max_bytes as usize,
            ..Default::default()
        };
        Arc::new(Self {
            inner: aapl_darwin::mem::purgeable_cache::PurgeableCache::with_pressure_monitor(cfg),
        })
    }

    pub fn store(&self, key: String, data: Vec<u8>) -> bool {
        self.inner.store_bytes(key, &data).is_ok()
    }

    pub fn get(&self, key: String) -> Option<Vec<u8>> {
        self.inner.get_bytes(&key)
    }

    pub fn remove(&self, key: String) -> bool {
        self.inner.remove(&key)
    }

    pub fn clear(&self) -> u64 {
        self.inner.clear() as u64
    }

    pub fn demote_cold(&self) -> u64 {
        self.inner.demote_cold_volatile().unwrap_or(0) as u64
    }

    pub fn total_bytes(&self) -> u64 {
        self.inner.total_bytes() as u64
    }

    pub fn len(&self) -> u64 {
        self.inner.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Current kernel memory pressure level: `0` = Normal, `1` = Warn, `2` = Critical.
    pub fn pressure_level(&self) -> u8 {
        match self.inner.pressure_level() {
            aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Normal => 0,
            aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Warning => 1,
            aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Critical => 2,
        }
    }
}

// ---------------------------------------------------------------------------
// P2-2: Apple `libcompression` streaming (LZFSE / LZ4 / ZLIB / LZMA)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AppleCompression {
    Lzfse,
    Lz4,
    Zlib,
    Lzma,
}

impl From<AppleCompression> for aapl_io::storage::compression::CompressionAlgorithm {
    fn from(a: AppleCompression) -> Self {
        match a {
            AppleCompression::Lzfse => Self::Lzfse,
            AppleCompression::Lz4 => Self::Lz4,
            AppleCompression::Zlib => Self::Zlib,
            AppleCompression::Lzma => Self::Lzma,
        }
    }
}

/// Compresses `src` into `dst` using Apple's system `libcompression` streaming API.
#[uniffi::export]
pub fn compress_file_native(src: String, dst: String, algorithm: AppleCompression) -> Result<u64, FsError> {
    let sp = Path::new(&src);
    let dp = Path::new(&dst);
    let mut reader = std::fs::File::open(sp).map_err(|e| FsError::from_io(sp, e))?;
    let mut writer = std::fs::File::create(dp).map_err(|e| FsError::from_io(dp, e))?;
    aapl_io::storage::compression::compress_stream(&mut reader, &mut writer, algorithm.into())
        .map_err(|e| FsError::from_io(dp, e))
}

/// Decompresses `src` into `dst` using Apple's system `libcompression` streaming API.
#[uniffi::export]
pub fn decompress_file_native(src: String, dst: String, algorithm: AppleCompression) -> Result<u64, FsError> {
    let sp = Path::new(&src);
    let dp = Path::new(&dst);
    let mut reader = std::fs::File::open(sp).map_err(|e| FsError::from_io(sp, e))?;
    let mut writer = std::fs::File::create(dp).map_err(|e| FsError::from_io(dp, e))?;
    aapl_io::storage::compression::decompress_stream(&mut reader, &mut writer, algorithm.into())
        .map_err(|e| FsError::from_io(dp, e))
}

// ---------------------------------------------------------------------------
// P2-3: macOS Keychain secret lookup
// ---------------------------------------------------------------------------

/// Reads a generic password secret from the macOS Keychain for `service`.
#[uniffi::export]
pub fn keychain_read_secret(service: String) -> Option<String> {
    aapl_io::security::keychain::read_generic_password(&service)
}

// ---------------------------------------------------------------------------
// P2-4: Extended attributes (xattr) + APFS transparent compression (decmpfs)
//       + physical extent inspection (F_LOG2PHYS_EXT)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct ApfsFileInfo {
    pub is_compressed: bool,
    pub compression_type: String,
    pub uncompressed_size: u64,
    pub allocated_size: u64,
    pub extent_physical_offset: Option<u64>,
    pub xattr_names: Vec<String>,
}

/// Inspects APFS transparent compression (`decmpfs`), physical extent mapping
/// (`F_LOG2PHYS_EXT`), and extended attributes (`listxattr`) for `path`.
#[uniffi::export]
pub fn inspect_apfs_file(path: String) -> Option<ApfsFileInfo> {
    let p = Path::new(&path);
    let meta = std::fs::symlink_metadata(p).ok()?;
    let allocated_size = meta.blocks() * 512;
    let is_compressed = aapl_io::storage::decmpfs::is_transparently_compressed(p).unwrap_or(false);
    let decmp = if is_compressed {
        aapl_io::storage::decmpfs::inspect_decmpfs(p).ok().flatten()
    } else {
        None
    };
    let (compression_type, uncompressed_size) = match decmp {
        Some(hdr) => (format!("{:?}", hdr.compression_type), hdr.uncompressed_size),
        None => (String::new(), meta.len()),
    };
    let extent_physical_offset = if meta.is_file() && meta.len() > 0 {
        std::fs::File::open(p)
            .ok()
            .and_then(|f| aapl_io::storage::apfs_ext::logical_to_physical(&f, 0, meta.len().min(4096)).ok())
            .map(|e| e.device_offset)
    } else {
        None
    };
    let xattr_names = aapl_io::storage::xattr::list_xattrs(p).unwrap_or_default();
    Some(ApfsFileInfo {
        is_compressed,
        compression_type,
        uncompressed_size,
        allocated_size,
        extent_physical_offset,
        xattr_names,
    })
}

#[uniffi::export]
pub fn has_xattr(path: String, name: String) -> bool {
    matches!(aapl_io::storage::xattr::get_xattr(Path::new(&path), &name), Ok(Some(_)))
}

#[uniffi::export]
pub fn get_xattr_bytes(path: String, name: String) -> Option<Vec<u8>> {
    aapl_io::storage::xattr::get_xattr(Path::new(&path), &name).ok().flatten()
}

#[uniffi::export]
pub fn set_xattr_bytes(path: String, name: String, value: Vec<u8>) -> Result<(), FsError> {
    let p = Path::new(&path);
    aapl_io::storage::xattr::set_xattr(p, &name, &value).map_err(|e| FsError::from_io(p, e))
}

#[uniffi::export]
pub fn get_xattr_utf8(path: String, name: String) -> Option<String> {
    let bytes = aapl_io::storage::xattr::get_xattr(Path::new(&path), &name).ok()??;
    String::from_utf8(bytes).ok()
}

#[uniffi::export]
pub fn set_xattr_utf8(path: String, name: String, value: String) -> Result<(), FsError> {
    let p = Path::new(&path);
    aapl_io::storage::xattr::set_xattr(p, &name, value.as_bytes()).map_err(|e| FsError::from_io(p, e))
}

#[uniffi::export]
pub fn remove_xattr_named(path: String, name: String) -> Result<bool, FsError> {
    let p = Path::new(&path);
    aapl_io::storage::xattr::remove_xattr(p, &name).map_err(|e| FsError::from_io(p, e))
}

// ---------------------------------------------------------------------------
// NEON / ARMv8 hardware-accelerated file checksum & text inspection
// ---------------------------------------------------------------------------

/// Summary returned by [`inspect_text_file_neon`] for fast `PreviewPane` loading.
#[derive(Debug, Clone, uniffi::Record)]
pub struct TextFileStats {
    pub bytes_scanned: u64,
    pub line_count: u64,
    pub ascii_alnum: u64,
    pub whitespace: u64,
    pub utf8_multibyte: u64,
    pub is_likely_binary: bool,
}

/// Computes hardware-accelerated ARMv8 `CRC32C` over `path` in 256 KiB chunks
/// (`aapl_silicon::neon_scan::crc32c`, >20 GB/s single-core on Apple Silicon).
#[uniffi::export]
pub fn fast_crc32c_file(path: String) -> Result<u32, FsError> {
    use std::io::Read;
    let p = Path::new(&path);
    let mut f = std::fs::File::open(p).map_err(|e| FsError::from_io(p, e))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut crc = 0u32;
    loop {
        let n = f.read(&mut buf).map_err(|e| FsError::from_io(p, e))?;
        if n == 0 {
            break;
        }
        crc = aapl_silicon::neon_scan::crc32c(crc, &buf[..n]);
    }
    Ok(crc)
}

/// Scans up to `max_bytes` of `path` using ARM64 NEON 64-byte vector classifiers
/// (`newline_mask_64_neon` + `count_byte_classes`) for instant line counting and
/// binary detection in `PreviewPane`.
#[uniffi::export]
pub fn inspect_text_file_neon(path: String, max_bytes: u64) -> Result<TextFileStats, FsError> {
    use std::io::Read;
    let p = Path::new(&path);
    let mut f = std::fs::File::open(p).map_err(|e| FsError::from_io(p, e))?;
    let cap = (max_bytes as usize).min(64 * 1024 * 1024);
    let mut buf = vec![0u8; cap.min(256 * 1024).max(4096)];
    let mut total = 0usize;
    let mut lines = 0u64;
    let mut stats = aapl_silicon::neon_scan::ByteClassStats::default();
    let mut saw_nul = false;

    while total < cap {
        let want = (cap - total).min(buf.len());
        let n = f.read(&mut buf[..want]).map_err(|e| FsError::from_io(p, e))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if !saw_nul && chunk.contains(&0) {
            saw_nul = true;
        }
        stats.add_assign(aapl_silicon::neon_scan::count_byte_classes(chunk));
        #[cfg(target_arch = "aarch64")]
        {
            let mut off = 0;
            while off + 64 <= n {
                let block: &[u8; 64] = chunk[off..off + 64].try_into().unwrap();
                lines += u64::from(aapl_silicon::neon_scan::newline_mask_64_neon(block).count_ones());
                off += 64;
            }
            lines += chunk[off..].iter().filter(|&&b| b == b'\n').count() as u64;
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            lines += chunk.iter().filter(|&&b| b == b'\n').count() as u64;
        }
        total += n;
    }

    Ok(TextFileStats {
        bytes_scanned: total as u64,
        line_count: if total > 0 { lines + 1 } else { 0 },
        ascii_alnum: stats.ascii_alnum as u64,
        whitespace: stats.whitespace as u64,
        utf8_multibyte: stats.utf8_leading as u64,
        is_likely_binary: saw_nul,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rf-mac-xnu-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn remove_slim_deletes_nested_tree() {
        let d = scratch("remove");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("a/b/file.bin"), vec![7u8; 4096]).unwrap();
        let _ = remove_path_slim(d.display().to_string()).unwrap();
        assert!(!d.exists());
    }

    #[test]
    fn atomic_rename_excl_and_swap_and_clone() {
        let d = scratch("rename-clone");
        let a = d.join("a.txt");
        let b = d.join("b.txt");
        let c = d.join("c.txt");
        std::fs::write(&a, b"alpha").unwrap();
        std::fs::write(&b, b"beta").unwrap();

        // RENAME_EXCL refuses overwrite
        assert!(atomic_rename_excl(a.display().to_string(), b.display().to_string()).is_err());
        // RENAME_SWAP exchanges contents atomically
        atomic_swap(a.display().to_string(), b.display().to_string()).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), b"beta");
        assert_eq!(std::fs::read(&b).unwrap(), b"alpha");
        // CoW clone
        clone_item(a.display().to_string(), c.display().to_string()).unwrap();
        assert_eq!(std::fs::read(&c).unwrap(), b"beta");

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn volume_probe_xattr_and_apfs_inspect() {
        let d = scratch("apfs");
        let f = d.join("sample.txt");
        std::fs::write(&f, vec![b'z'; 8192]).unwrap();

        let vol = probe_volume(d.display().to_string()).unwrap();
        assert!(vol.is_local);
        assert!(vol.total_bytes > 0);

        set_xattr_utf8(f.display().to_string(), "user.rf.note".into(), "hello".into()).unwrap();
        assert_eq!(get_xattr_utf8(f.display().to_string(), "user.rf.note".into()).as_deref(), Some("hello"));

        let info = inspect_apfs_file(f.display().to_string()).unwrap();
        assert!(info.xattr_names.iter().any(|n| n == "user.rf.note"));
        assert!(info.extent_physical_offset.is_some());

        assert!(remove_xattr_named(f.display().to_string(), "user.rf.note".into()).unwrap());
        assert_eq!(get_xattr_utf8(f.display().to_string(), "user.rf.note".into()), None);

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn purgeable_cache_and_libcompression_stream_round_trip() {
        let cache = PurgeableByteCache::new(1024 * 1024);
        assert!(cache.store("thumb:1".into(), vec![42u8; 4096]));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get("thumb:1".into()).unwrap().len(), 4096);
        let _ = cache.demote_cold();
        assert_eq!(cache.clear(), 1);
        assert!(cache.is_empty());

        let d = scratch("libcomp");
        let src = d.join("in.txt");
        let raw: Vec<u8> = b"rustyfiles libcompression streaming test\n".repeat(256);
        std::fs::write(&src, &raw).unwrap();
        for algo in [AppleCompression::Lzfse, AppleCompression::Lz4] {
            let enc = d.join(format!("out.{algo:?}"));
            let dec = d.join(format!("dec.{algo:?}"));
            let written = compress_file_native(src.display().to_string(), enc.display().to_string(), algo).unwrap();
            assert!(written > 0 && (written as usize) < raw.len());
            let restored = decompress_file_native(enc.display().to_string(), dec.display().to_string(), algo).unwrap();
            assert_eq!(restored as usize, raw.len());
            assert_eq!(std::fs::read(&dec).unwrap(), raw);
        }
        let _ = remove_path_slim(d.display().to_string());
    }
}
