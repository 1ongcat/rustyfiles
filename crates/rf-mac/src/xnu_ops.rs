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
/// to `copyfile(COPYFILE_CLONE | COPYFILE_DATA_SPARSE | COPYFILE_ALL)` if cross-volume.
#[uniffi::export]
pub fn clone_item(src: String, dst: String) -> Result<(), FsError> {
    let s = Path::new(&src);
    let d = Path::new(&dst);
    match aapl_io::storage::apfs::clone_file(s, d) {
        Ok(()) => Ok(()),
        Err(_) => aapl_io::storage::apfs_ext::copy_file_clone_or_sparse(s, d)
            .map(|_| ())
            .map_err(|e| FsError::from_io(d, e)),
    }
}

/// Clones `src` into `dst_dir/dst_name` via `fclonefileat(2)` (no full path lookup).
#[uniffi::export]
pub fn clone_file_at_beneath(src: String, dst_dir: String, dst_name: String) -> Result<(), FsError> {
    let sp = Path::new(&src);
    let dp = Path::new(&dst_dir);
    let src_file = std::fs::File::open(sp).map_err(|e| FsError::from_io(sp, e))?;
    let dir_file = std::fs::File::open(dp).map_err(|e| FsError::from_io(dp, e))?;
    aapl_io::storage::file_ops::clone_file_at_fd(&src_file, &dir_file, &dst_name)
        .map_err(|e| FsError::from_io(&dp.join(&dst_name), e))
}

/// Issues an APFS/NVMe write barrier (`fcntl(F_BARRIERFSYNC)`) on `path`.
#[uniffi::export]
pub fn barrier_fsync_file(path: String) -> Result<(), FsError> {
    let p = Path::new(&path);
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(p)
        .map_err(|e| FsError::from_io(p, e))?;
    aapl_io::storage::apfs::barrier_fsync(&f).map_err(|e| FsError::from_io(p, e))
}

/// Preallocates contiguous APFS extents (`fcntl(F_PREALLOCATE)`) for `path`.
#[uniffi::export]
pub fn preallocate_file_contiguous(path: String, bytes: u64) -> Result<u64, FsError> {
    let p = Path::new(&path);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(p)
        .map_err(|e| FsError::from_io(p, e))?;
    aapl_io::storage::file_ops::preallocate_contiguous(&f, bytes).map_err(|e| FsError::from_io(p, e))
}

/// Zero-copy APFS extent transfer (`fcntl(F_TRANSFEREXTENTS)`) from `from` to `to`.
#[uniffi::export]
pub fn transfer_file_extents(from: String, to: String) -> Result<(), FsError> {
    let fp = Path::new(&from);
    let tp = Path::new(&to);
    let src = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fp)
        .map_err(|e| FsError::from_io(fp, e))?;
    let dst = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(tp)
        .map_err(|e| FsError::from_io(tp, e))?;
    aapl_io::storage::apfs_ext::transfer_extents(&src, &dst).map_err(|e| FsError::from_io(tp, e))
}

/// Enables process-wide `IOPOL_TYPE_VFS_NOCACHE_WRITE_FS_BLKSIZE` (`ON`) so
/// block-aligned `F_NOCACHE` streaming copies avoid RMW amplification.
#[uniffi::export]
pub fn enable_nocache_write_blksize() -> bool {
    aapl_darwin::sys::iopolicy::set_nocache_write_fs_blksize(
        aapl_darwin::sys::iopolicy::IoPolicyScope::Process,
        true,
    )
    .is_ok()
}

/// Atomically writes `data` to `rel_path` strictly beneath `root_dir` via
/// `openat(O_RESOLVE_BENEATH | O_NOFOLLOW_ANY | O_CLOEXEC)` (zero TOCTOU),
/// followed by `F_BARRIERFSYNC`.
#[uniffi::export]
pub fn safe_write_file_beneath(root_dir: String, rel_path: String, data: Vec<u8>) -> Result<(), FsError> {
    use std::io::Write;
    let rp = Path::new(&root_dir);
    let dir = std::fs::File::open(rp).map_err(|e| FsError::from_io(rp, e))?;
    let mut f = aapl_io::storage::file_ops::open_at_nofollow_any(
        &dir,
        &rel_path,
        aapl_io::storage::file_ops::NoFollowOpenMode::ReadWrite { create: true, mode: 0o644 },
    )
    .map_err(|e| FsError::from_io(&rp.join(&rel_path), e))?;
    f.set_len(0).map_err(|e| FsError::from_io(&rp.join(&rel_path), e))?;
    if data.len() >= 64 * 1024 {
        let _ = aapl_io::storage::file_ops::preallocate_contiguous(&f, data.len() as u64);
    }
    f.write_all(&data).map_err(|e| FsError::from_io(&rp.join(&rel_path), e))?;
    let _ = aapl_io::storage::apfs::barrier_fsync(&f);
    Ok(())
}

// ---------------------------------------------------------------------------
// P1-4: DiskArbitration watcher + non-blocking statfs/APFS/IOKit volume probing
// ---------------------------------------------------------------------------

/// Adaptive I/O concurrency and prefetch profile for a mounted volume.
/// Mirrors `rf-win`'s `seek_penalty`/`DiskKind` and `rf-linux`'s `slow_to_read`
/// so spinning HDDs, network shares, and slow removable flash media are never
/// thrashed by NVMe-scale parallelism or speculative `F_RDADVISE` seeks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VolumeIoProfile {
    /// Local solid-state media (NVMe, Apple Fabric, SATA SSD, virtual disk image).
    SolidState,
    /// Local spinning hard drive (`Device Characteristics -> Medium Type == "Rotational"`).
    Rotational,
    /// Non-local mount (`(statfs.f_flags & MNT_LOCAL) == 0`: SMB, NFS, AFP, WebDAV, FUSE).
    Network,
    /// Local removable USB / SD / FireWire flash media without explicit `Solid State`.
    RemovableSlow,
}

impl VolumeIoProfile {
    pub(crate) fn is_rotational(self) -> bool {
        matches!(self, Self::Rotational)
    }

    pub(crate) fn is_slow(self) -> bool {
        !matches!(self, Self::SolidState)
    }

    /// Bounded worker threads for `DiskScan` tree walks.
    pub(crate) fn diskusage_threads(self) -> usize {
        match self {
            Self::SolidState => 12,
            Self::Network => 4,
            Self::RemovableSlow => 2,
            Self::Rotational => 1,
        }
    }

    /// Bounded worker threads for `SearchJob` directory walks.
    pub(crate) fn search_threads(self) -> usize {
        match self {
            Self::SolidState => 8,
            Self::Network => 4,
            Self::RemovableSlow => 2,
            Self::Rotational => 1,
        }
    }

    /// Bounded worker threads per `folder_size_with` walk.
    pub(crate) fn folder_size_threads(self) -> usize {
        match self {
            Self::SolidState => 2,
            Self::Network => 4,
            Self::Rotational | Self::RemovableSlow => 1,
        }
    }

    /// Max simultaneous `folder_size_with` walks on the same volume.
    pub(crate) fn folder_size_slots(self) -> usize {
        match self {
            Self::SolidState | Self::Network => 2,
            Self::Rotational | Self::RemovableSlow => 1,
        }
    }

    /// Whether speculative `F_RDADVISE` viewport prefetching is worthwhile.
    pub(crate) fn allow_prefetch(self) -> bool {
        matches!(self, Self::SolidState)
    }

    /// Adaptive thumbnail decode concurrency & scrubbing policy for Swift UI.
    pub(crate) fn thumbnail_budget(self) -> VolumeThumbnailBudget {
        match self {
            Self::SolidState => VolumeThumbnailBudget {
                max_concurrent_decodes: 8,
                prefer_embedded_only: false,
                allow_video_scrub: true,
            },
            Self::Network => VolumeThumbnailBudget {
                max_concurrent_decodes: 2,
                prefer_embedded_only: true,
                allow_video_scrub: false,
            },
            Self::RemovableSlow => VolumeThumbnailBudget {
                max_concurrent_decodes: 2,
                prefer_embedded_only: true,
                allow_video_scrub: false,
            },
            Self::Rotational => VolumeThumbnailBudget {
                max_concurrent_decodes: 1,
                prefer_embedded_only: true,
                allow_video_scrub: false,
            },
        }
    }

    /// Pure classification helper from `statfs` locality and IOKit properties.
    pub(crate) fn classify(
        is_local: bool,
        medium_type: Option<&str>,
        interconnect: Option<&str>,
    ) -> Self {
        if !is_local {
            return Self::Network;
        }
        if let Some(m) = medium_type {
            if m.eq_ignore_ascii_case("Rotational") {
                return Self::Rotational;
            }
            if m.eq_ignore_ascii_case("Solid State") {
                return Self::SolidState;
            }
        }
        if let Some(bus) = interconnect
            && (bus.eq_ignore_ascii_case("USB")
                || bus.eq_ignore_ascii_case("Secure Digital")
                || bus.eq_ignore_ascii_case("FireWire"))
        {
            return Self::RemovableSlow;
        }
        Self::SolidState
    }
}

/// Returns the cached [`VolumeIoProfile`] for the volume containing `path`.
/// Uses a fast `statfs(2)` lookup keyed by `f_fsid` (unique per mount instance
/// on XNU) so IOKit is queried at most once per mounted volume.
pub(crate) fn volume_io_profile(path: &Path) -> VolumeIoProfile {
    use std::collections::HashMap;
    use std::ffi::{CStr, CString, c_char};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{Mutex, OnceLock};

    const MFSTYPENAMELEN: usize = 16;
    const MAXPATHLEN: usize = 1024;
    const MNT_LOCAL: u32 = 0x0000_1000;

    #[repr(C)]
    struct RawStatfs {
        f_bsize: u32,
        f_iosize: i32,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        f_files: u64,
        f_ffree: u64,
        f_fsid: [i32; 2],
        f_owner: u32,
        f_type: u32,
        f_flags: u32,
        f_fssubtype: u32,
        f_fstypename: [c_char; MFSTYPENAMELEN],
        f_mntonname: [c_char; MAXPATHLEN],
        f_mntfromname: [c_char; MAXPATHLEN],
        f_flags_ext: u32,
        f_reserved: [u32; 7],
    }

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return VolumeIoProfile::SolidState;
    };
    let mut st = std::mem::MaybeUninit::<RawStatfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated path and `st` points to a
    // properly sized `struct statfs` buffer for Darwin arm64.
    let rc = unsafe { aapl_darwin::darwin_ffi::statfs(c_path.as_ptr(), st.as_mut_ptr().cast()) };
    if rc != 0 {
        return VolumeIoProfile::SolidState;
    }
    // SAFETY: `statfs` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    let fsid = st.f_fsid;

    static CACHE: OnceLock<Mutex<HashMap<[i32; 2], VolumeIoProfile>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&fsid) {
        return cached;
    }

    let is_local = (st.f_flags & MNT_LOCAL) != 0;
    let profile = if !is_local {
        VolumeIoProfile::Network
    } else {
        // SAFETY: `f_mntfromname` is NUL-terminated by the kernel.
        let mnt_from = unsafe { CStr::from_ptr(st.f_mntfromname.as_ptr()) }.to_string_lossy();
        if let Some(bsd_name) = mnt_from.strip_prefix("/dev/") {
            let (medium, interconnect) = iokit_probe_disk_characteristics(bsd_name);
            VolumeIoProfile::classify(true, medium.as_deref(), interconnect.as_deref())
        } else {
            VolumeIoProfile::SolidState
        }
    };

    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(fsid, profile);
    profile
}

/// Walks parent entries in the IOKit `IOService` plane from `bsd_name` (e.g.
/// `"disk5s1"`, including APFS synthesized volumes and sealed snapshots) to
/// read `Device Characteristics -> Medium Type` and
/// `Protocol Characteristics -> Physical Interconnect`.
fn iokit_probe_disk_characteristics(bsd_name: &str) -> (Option<String>, Option<String>) {
    use std::ffi::{CStr, CString, c_char, c_void};

    const K_IO_MAIN_PORT_DEFAULT: u32 = 0;
    const K_IO_REGISTRY_ITERATE_RECURSIVELY: u32 = 0x0000_0001;
    const K_IO_REGISTRY_ITERATE_PARENTS: u32 = 0x0000_0002;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    // SAFETY: Standard public macOS IOKit C ABI symbols.
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOBSDNameMatching(main_port: u32, options: u32, bsd_name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
        fn IORegistryEntrySearchCFProperty(
            entry: u32,
            plane: *const c_char,
            key: *const c_void,
            allocator: *const c_void,
            options: u32,
        ) -> *const c_void;
        fn IOObjectRelease(object: u32) -> i32;
    }

    // SAFETY: Standard public macOS CoreFoundation C ABI symbols.
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFDictionaryGetTypeID() -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    struct IoObject(u32);
    impl Drop for IoObject {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` is an owned IOKit service handle.
                unsafe { IOObjectRelease(self.0) };
            }
        }
    }

    struct CfOwned(*const c_void);
    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned CoreFoundation object (+1 retain).
                unsafe { CFRelease(self.0) };
            }
        }
    }

    let make_cf_str = |s: &str| -> Option<CfOwned> {
        // SAFETY: `s.as_ptr()` is valid UTF-8 for `s.len()` bytes.
        let p = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                s.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        (!p.is_null()).then_some(CfOwned(p))
    };

    let search_dict_string = |service: u32, dict_key: &str, field_key: &str| -> Option<String> {
        let cf_dict_key = make_cf_str(dict_key)?;
        let cf_field_key = make_cf_str(field_key)?;
        // SAFETY: `service` is a valid IOKit registry entry, `"IOService\0"` is a
        // valid plane name, and `cf_dict_key.0` is a valid `CFStringRef`.
        let raw_dict = unsafe {
            IORegistryEntrySearchCFProperty(
                service,
                c"IOService".as_ptr(),
                cf_dict_key.0,
                std::ptr::null(),
                K_IO_REGISTRY_ITERATE_RECURSIVELY | K_IO_REGISTRY_ITERATE_PARENTS,
            )
        };
        if raw_dict.is_null() {
            return None;
        }
        let dict = CfOwned(raw_dict);
        // SAFETY: `dict.0` is a non-null `CFTypeRef`.
        if unsafe { CFGetTypeID(dict.0) != CFDictionaryGetTypeID() } {
            return None;
        }
        // SAFETY: `dict.0` is verified to be a `CFDictionaryRef` and `cf_field_key.0`
        // is a valid `CFStringRef`. Returned pointer is borrowed (Get Rule).
        let val = unsafe { CFDictionaryGetValue(dict.0, cf_field_key.0) };
        if val.is_null() {
            return None;
        }
        // SAFETY: `val` is a non-null `CFTypeRef`.
        if unsafe { CFGetTypeID(val) != CFStringGetTypeID() } {
            return None;
        }
        let mut buf = [0 as c_char; 128];
        // SAFETY: `val` is verified to be a `CFStringRef` and `buf` has 128 bytes.
        let ok = unsafe {
            CFStringGetCString(val, buf.as_mut_ptr(), buf.len() as isize, K_CF_STRING_ENCODING_UTF8)
        };
        if ok == 0 {
            return None;
        }
        // SAFETY: `CFStringGetCString` NUL-terminated `buf` on success.
        Some(unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned())
    };

    let Ok(c_bsd) = CString::new(bsd_name) else {
        return (None, None);
    };
    // SAFETY: `c_bsd` is a valid NUL-terminated BSD disk name (e.g. "disk5s1").
    let matching = unsafe { IOBSDNameMatching(K_IO_MAIN_PORT_DEFAULT, 0, c_bsd.as_ptr()) };
    if matching.is_null() {
        return (None, None);
    }
    // SAFETY: `IOServiceGetMatchingService` consumes one reference to `matching`.
    let raw_service = unsafe { IOServiceGetMatchingService(K_IO_MAIN_PORT_DEFAULT, matching) };
    if raw_service == 0 {
        return (None, None);
    }
    let service = IoObject(raw_service);
    let medium = search_dict_string(service.0, "Device Characteristics", "Medium Type");
    let interconnect =
        search_dict_string(service.0, "Protocol Characteristics", "Physical Interconnect");
    (medium, interconnect)
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct VolumeThumbnailBudget {
    pub max_concurrent_decodes: u32,
    pub prefer_embedded_only: bool,
    pub allow_video_scrub: bool,
}

/// Returns the cached adaptive thumbnail decode & video-scrubbing budget for `path`.
#[uniffi::export]
pub fn volume_thumbnail_budget(path: String) -> VolumeThumbnailBudget {
    volume_io_profile(Path::new(&path)).thumbnail_budget()
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct VolumeInfo {
    pub fs_type: String,
    pub mount_point: String,
    pub is_local: bool,
    pub is_removable: bool,
    pub is_rotational: bool,
    pub is_slow_volume: bool,
    pub supports_clone: bool,
    pub supports_sparse: bool,
    pub available_bytes: u64,
    pub total_bytes: u64,
    pub important_available_bytes: Option<u64>,
    pub opportunistic_available_bytes: Option<u64>,
}

/// Probes volume capabilities, IOKit rotational/slow media profile, and APFS
/// purgeable-aware space for `path` via `statfs` + `getattrlist(ATTR_VOL_CAPABILITIES)`.
#[uniffi::export]
pub fn probe_volume(path: String) -> Option<VolumeInfo> {
    let p = Path::new(&path);
    let cap = aapl_io::storage::volume::inspect_volume(p).ok()?;
    let profile = volume_io_profile(p);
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
        is_rotational: profile.is_rotational(),
        is_slow_volume: profile.is_slow(),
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

/// Callback invoked from `kqueue(EVFILT_FS)` when volumes mount/unmount or run low on disk.
#[uniffi::export(with_foreign)]
pub trait FsWatchListener: Send + Sync {
    fn on_fs_event(&self, mounted: bool, unmounted: bool, low_disk: bool);
}

/// Lightweight `kqueue(EVFILT_FS)` filesystem mount/unmount/low-disk watcher.
#[derive(uniffi::Object)]
pub struct FsEventWatcher {
    _inner: aapl_io::storage::fs_kqueue::FsKqueueWatcher,
}

#[uniffi::export]
impl FsEventWatcher {
    #[uniffi::constructor]
    pub fn start(listener: Arc<dyn FsWatchListener>) -> Result<Arc<Self>, FsError> {
        let inner = aapl_io::storage::fs_kqueue::FsKqueueWatcher::watch(move |ev| {
            listener.on_fs_event(ev.mounted, ev.unmounted, ev.low_disk || ev.very_low_disk);
        })
        .map_err(|e| FsError::Other { path: String::new(), message: e.to_string() })?;
        Ok(Arc::new(Self { _inner: inner }))
    }
}

/// Releases idle malloc zone pages back to XNU via `malloc_zone_pressure_relief(NULL, goal)`.
#[uniffi::export]
pub fn relieve_memory_pressure(goal_bytes: u64) -> u64 {
    aapl_darwin::mem::memory_pressure::relieve_malloc_pressure(goal_bytes as usize) as u64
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
                aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Warning => {
                    let _ = aapl_darwin::mem::memory_pressure::relieve_malloc_pressure(0);
                    1
                }
                aapl_darwin::mem::memory_pressure::MemoryPressureLevel::Critical => {
                    let _ = aapl_darwin::mem::memory_pressure::relieve_malloc_pressure(0);
                    2
                }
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
// P2-2: Apple `libcompression` (LZFSE / LZ4 / LZ4_RAW / ZLIB / LZMA / BROTLI / LZRAVEN / LZBITMAP)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AppleCompression {
    Lzfse,
    Lz4,
    Lz4Raw,
    Zlib,
    Lzma,
    Brotli,
    Lzraven,
    Lzbitmap,
}

impl From<AppleCompression> for aapl_io::storage::compression::CompressionAlgorithm {
    fn from(a: AppleCompression) -> Self {
        match a {
            AppleCompression::Lzfse => Self::Lzfse,
            AppleCompression::Lz4 => Self::Lz4,
            AppleCompression::Lz4Raw => Self::Lz4Raw,
            AppleCompression::Zlib => Self::Zlib,
            AppleCompression::Lzma => Self::Lzma,
            AppleCompression::Brotli => Self::Brotli,
            AppleCompression::Lzraven => Self::Lzraven,
            AppleCompression::Lzbitmap => Self::Lzbitmap,
        }
    }
}

/// Compresses `src` into `dst` using Apple's system `libcompression` streaming API
/// (`Lzfse`, `Lz4`, `Zlib`, `Lzma`, `Brotli`). Buffer-only codecs (`Lzraven`,
/// `Lzbitmap`, `Lz4Raw`) must use [`compress_bytes_native`].
#[uniffi::export]
pub fn compress_file_native(src: String, dst: String, algorithm: AppleCompression) -> Result<u64, FsError> {
    let alg: aapl_io::storage::compression::CompressionAlgorithm = algorithm.into();
    if alg.is_buffer_only() {
        return Err(FsError::Other {
            path: src,
            message: format!("{} is buffer-only in libcompression; use compress_bytes_native", alg.name()),
        });
    }
    let sp = Path::new(&src);
    let dp = Path::new(&dst);
    let mut reader = std::fs::File::open(sp).map_err(|e| FsError::from_io(sp, e))?;
    if let Ok(meta) = reader.metadata()
        && meta.len() >= 64 * 1024
    {
        let _ = aapl_io::storage::file_ops::advise_read_ahead_vec(
            &reader,
            &[aapl_io::storage::file_ops::ReadAheadRange {
                offset: 0,
                count: (meta.len() as usize).min(4 * 1024 * 1024),
            }],
            aapl_io::storage::file_ops::ReadAheadAging::KeepActive,
        );
    }
    let mut writer = std::fs::File::create(dp).map_err(|e| FsError::from_io(dp, e))?;
    let written = aapl_io::storage::compression::compress_stream(&mut reader, &mut writer, alg)
        .map_err(|e| FsError::from_io(dp, e))?;
    let _ = aapl_io::storage::apfs::barrier_fsync(&writer);
    Ok(written)
}

/// Decompresses `src` into `dst` using Apple's system `libcompression` streaming API.
#[uniffi::export]
pub fn decompress_file_native(src: String, dst: String, algorithm: AppleCompression) -> Result<u64, FsError> {
    let alg: aapl_io::storage::compression::CompressionAlgorithm = algorithm.into();
    if alg.is_buffer_only() {
        return Err(FsError::Other {
            path: src,
            message: format!("{} is buffer-only in libcompression; use decompress_bytes_native", alg.name()),
        });
    }
    let sp = Path::new(&src);
    let dp = Path::new(&dst);
    let mut reader = std::fs::File::open(sp).map_err(|e| FsError::from_io(sp, e))?;
    let mut writer = std::fs::File::create(dp).map_err(|e| FsError::from_io(dp, e))?;
    aapl_io::storage::compression::decompress_stream(&mut reader, &mut writer, alg)
        .map_err(|e| FsError::from_io(dp, e))
}

/// One-shot buffer compression via Apple `libcompression` (supports all codecs
/// including buffer-only `Lzraven`, `Lzbitmap`, `Lz4Raw`, and `Brotli`).
#[uniffi::export]
pub fn compress_bytes_native(data: Vec<u8>, algorithm: AppleCompression) -> Result<Vec<u8>, FsError> {
    aapl_io::storage::compression::compress_buffer(&data, algorithm.into()).ok_or_else(|| FsError::Other {
        path: String::new(),
        message: format!("libcompression buffer encode failed for {algorithm:?}"),
    })
}

/// One-shot buffer decompression via Apple `libcompression`.
#[uniffi::export]
pub fn decompress_bytes_native(
    data: Vec<u8>,
    expected_len: u64,
    algorithm: AppleCompression,
) -> Result<Vec<u8>, FsError> {
    aapl_io::storage::compression::decompress_buffer(&data, expected_len as usize, algorithm.into())
        .ok_or_else(|| FsError::Other {
            path: String::new(),
            message: format!("libcompression buffer decode failed for {algorithm:?}"),
        })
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
/// Uses `F_RDADVISEV_NOAGE` for medium files and `F_NOCACHE` for files > 4 MiB
/// so large checksums never evict hot UBC pages.
#[uniffi::export]
pub fn fast_crc32c_file(path: String) -> Result<u32, FsError> {
    use std::io::Read;
    let p = Path::new(&path);
    let mut f = std::fs::File::open(p).map_err(|e| FsError::from_io(p, e))?;
    if let Ok(meta) = f.metadata() {
        let len = meta.len();
        if len > 4 * 1024 * 1024 {
            aapl_io::storage::apfs::set_nocache(&f);
        } else if len >= 64 * 1024 {
            let _ = aapl_io::storage::file_ops::advise_read_ahead_vec(
                &f,
                &[aapl_io::storage::file_ops::ReadAheadRange {
                    offset: 0,
                    count: len as usize,
                }],
                aapl_io::storage::file_ops::ReadAheadAging::KeepActive,
            );
        }
    }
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
/// (`newline_mask_64_neon` + `count_byte_classes`) over a `MAP_RESILIENT_MEDIA`
/// mapping (when regular file `<= 64 MiB`) so external disk ejects never raise `SIGBUS`.
#[uniffi::export]
pub fn inspect_text_file_neon(path: String, max_bytes: u64) -> Result<TextFileStats, FsError> {
    use std::io::Read;
    let p = Path::new(&path);
    let mut f = std::fs::File::open(p).map_err(|e| FsError::from_io(p, e))?;
    let cap = (max_bytes as usize).min(64 * 1024 * 1024);

    let scan_slice = |chunk: &[u8],
                      lines: &mut u64,
                      stats: &mut aapl_silicon::neon_scan::ByteClassStats,
                      saw_nul: &mut bool| {
        if !*saw_nul && chunk.contains(&0) {
            *saw_nul = true;
        }
        stats.add_assign(aapl_silicon::neon_scan::count_byte_classes(chunk));
        #[cfg(target_arch = "aarch64")]
        {
            let mut off = 0;
            while off + 64 <= chunk.len() {
                let block: &[u8; 64] = chunk[off..off + 64].try_into().unwrap();
                *lines += u64::from(aapl_silicon::neon_scan::newline_mask_64_neon(block).count_ones());
                off += 64;
            }
            *lines += chunk[off..].iter().filter(|&&b| b == b'\n').count() as u64;
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            *lines += chunk.iter().filter(|&&b| b == b'\n').count() as u64;
        }
    };

    let mut total = 0usize;
    let mut lines = 0u64;
    let mut stats = aapl_silicon::neon_scan::ByteClassStats::default();
    let mut saw_nul = false;

    if let Ok(meta) = f.metadata()
        && meta.is_file()
        && meta.len() > 0
        && meta.len() <= 64 * 1024 * 1024
        && let Ok(mapped) = aapl_darwin::mem::vm_buffer::ResilientMediaMap::map_file(&f, false)
    {
        let slice = &mapped.as_slice()[..mapped.len().min(cap)];
        scan_slice(slice, &mut lines, &mut stats, &mut saw_nul);
        total = slice.len();
    } else {
        let mut buf = vec![0u8; cap.min(256 * 1024).max(4096)];
        while total < cap {
            let want = (cap - total).min(buf.len());
            let n = f.read(&mut buf[..want]).map_err(|e| FsError::from_io(p, e))?;
            if n == 0 {
                break;
            }
            scan_slice(&buf[..n], &mut lines, &mut stats, &mut saw_nul);
            total += n;
        }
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

// ---------------------------------------------------------------------------
// Wave 5-1: APFS O(1) dir_stats + IOKit NVMe SMART & APFS Topology
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct ApfsDirStats {
    pub total_size_bytes: u64,
    pub descendants: u64,
}

/// Queries O(1) APFS directory statistics via `APFSIOC_GET_DIR_STATS_EXT` (`fast_only = true`).
/// Returns `None` if the directory does not have APFS dir-stats maintained.
#[uniffi::export]
pub fn apfs_fast_dir_stats(path: String) -> Option<ApfsDirStats> {
    let st = aapl_io::storage::apfs_fsctl::dir_stats(Path::new(&path), true).ok()?;
    Some(ApfsDirStats {
        total_size_bytes: st.total_size_bytes,
        descendants: st.descendants,
    })
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct NvmeHealthInfo {
    pub model: String,
    pub interconnect: String,
    pub is_internal: bool,
    pub temperature_celsius: Option<f64>,
    pub available_spare_pct: u8,
    pub percentage_used: u8,
    pub tbw: f64,
    pub power_on_hours: u64,
    pub media_errors: u64,
}

/// Samples NVMe SMART health across all attached NVMe SSDs via pure IOKit (no root required).
#[uniffi::export]
pub fn sample_nvme_health() -> Vec<NvmeHealthInfo> {
    aapl_io::storage::nvme_smart::sample_nvme_smart()
        .unwrap_or_default()
        .into_iter()
        .map(|h| NvmeHealthInfo {
            model: h.model.unwrap_or_else(|| "NVMe SSD".to_string()),
            interconnect: h.interconnect.unwrap_or_default(),
            is_internal: h.is_internal,
            temperature_celsius: h.temperature_celsius,
            available_spare_pct: h.available_spare_pct,
            percentage_used: h.percentage_used,
            tbw: h.tbw,
            power_on_hours: h.power_on_hours.min(u64::MAX as u128) as u64,
            media_errors: h.media_errors.min(u64::MAX as u128) as u64,
        })
        .collect()
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ApfsTopologySummary {
    pub container_count: u32,
    pub volume_count: u32,
    pub encrypted_volumes: u32,
    pub filevault_volumes: u32,
    pub total_bytes_read: u64,
    pub total_bytes_written: u64,
}

/// Samples AppleAPFSContainer + AppleAPFSVolume topology telemetry via pure IOKit.
#[uniffi::export]
pub fn sample_apfs_topology_summary() -> Option<ApfsTopologySummary> {
    let snap = aapl_io::storage::nvme_smart::sample_apfs_topology().ok()?;
    let encrypted_volumes =
        snap.volumes.iter().filter(|v| v.encrypted == Some(true)).count() as u32;
    let filevault_volumes =
        snap.volumes.iter().filter(|v| v.filevault == Some(true)).count() as u32;
    let total_bytes_read =
        snap.containers.iter().filter_map(|c| c.bytes_read).fold(0u64, u64::saturating_add);
    let total_bytes_written =
        snap.containers.iter().filter_map(|c| c.bytes_written).fold(0u64, u64::saturating_add);
    Some(ApfsTopologySummary {
        container_count: snap.containers.len() as u32,
        volume_count: snap.volumes.len() as u32,
        encrypted_volumes,
        filevault_volumes,
        total_bytes_read,
        total_bytes_written,
    })
}

// ---------------------------------------------------------------------------
// Wave 5-2: APFS CoW Clone Deduplication (shares_physical_extent + CRC32C + clonefile)
// ---------------------------------------------------------------------------

/// Returns `true` if `path_a` and `path_b` already share physical APFS extents
/// (i.e. are CoW clones that occupy no extra disk blocks).
#[uniffi::export]
pub fn files_share_apfs_extents(path_a: String, path_b: String) -> bool {
    let Ok(fa) = std::fs::File::open(&path_a) else { return false };
    let Ok(fb) = std::fs::File::open(&path_b) else { return false };
    aapl_io::storage::apfs_ext::shares_physical_extent(&fa, &fb).unwrap_or(false)
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ApfsDedupReport {
    pub scanned_files: u64,
    pub duplicate_groups: u64,
    pub cloned_files: u64,
    pub already_shared_clones: u64,
    pub bytes_saved: u64,
}

/// Scans `root` on a single APFS volume for identical regular files `>= min_bytes`
/// and atomically converts non-shared duplicates into CoW clones via `clonefile(2)`
/// + `renamex_np(RENAME_SWAP)` so all file paths remain intact while freeing disk blocks.
#[uniffi::export]
pub fn deduplicate_apfs_clones(root: String, min_bytes: u64) -> Result<ApfsDedupReport, FsError> {
    use std::collections::HashMap;
    use std::io::Read;
    use std::os::macos::fs::MetadataExt as _;

    let _nap_guard = aapl_darwin::sys::power::AppNapGuard::acquire_with_timeout(
        "RustyFiles APFS CoW deduplication",
        std::time::Duration::from_secs(1800),
    )
    .ok();

    const SF_DATALESS: u32 = 0x4000_0000;
    let root_path = Path::new(&root);
    let root_meta = std::fs::metadata(root_path).map_err(|e| FsError::from_io(root_path, e))?;
    let dev = root_meta.dev();
    let min_len = min_bytes.max(4096);

    let mut by_size: HashMap<u64, Vec<std::path::PathBuf>> = HashMap::new();
    let mut stack = vec![root_path.to_path_buf()];
    let mut scanned_files = 0u64;

    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
            if m.dev() != dev || (m.st_flags() & SF_DATALESS) != 0 {
                continue;
            }
            if m.is_dir() {
                if let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && !name.starts_with('.')
                {
                    stack.push(p);
                }
            } else if m.is_file() {
                scanned_files += 1;
                if m.len() >= min_len {
                    by_size.entry(m.len()).or_default().push(p);
                }
            }
        }
    }

    let bytes_equal = |a: &Path, b: &Path| -> bool {
        let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
            return false;
        };
        let mut ba = [0u8; 64 * 1024];
        let mut bb = [0u8; 64 * 1024];
        loop {
            let Ok(na) = fa.read(&mut ba) else { return false };
            let Ok(nb) = fb.read(&mut bb) else { return false };
            if na != nb {
                return false;
            }
            if na == 0 {
                return true;
            }
            if ba[..na] != bb[..nb] {
                return false;
            }
        }
    };

    let mut duplicate_groups = 0u64;
    let mut cloned_files = 0u64;
    let mut already_shared_clones = 0u64;
    let mut bytes_saved = 0u64;

    for (size, paths) in by_size {
        if paths.len() < 2 {
            continue;
        }
        let mut by_crc: HashMap<u32, Vec<std::path::PathBuf>> = HashMap::new();
        for p in paths {
            if let Ok(crc) = fast_crc32c_file(p.display().to_string()) {
                by_crc.entry(crc).or_default().push(p);
            }
        }
        for group in by_crc.into_values() {
            if group.len() < 2 {
                continue;
            }
            let canonical = &group[0];
            let mut group_had_dup = false;
            for dup in &group[1..] {
                let (Ok(fa), Ok(fb)) = (std::fs::File::open(canonical), std::fs::File::open(dup))
                else {
                    continue;
                };
                if aapl_io::storage::apfs_ext::shares_physical_extent(&fa, &fb).unwrap_or(false) {
                    already_shared_clones += 1;
                    group_had_dup = true;
                    continue;
                }
                drop(fa);
                drop(fb);
                if !bytes_equal(canonical, dup) {
                    continue;
                }
                group_had_dup = true;
                let Some(parent) = dup.parent() else { continue };
                let tmp = parent.join(format!(
                    ".rf-dedup-{}-{}.tmp",
                    std::process::id(),
                    cloned_files
                ));
                let _ = std::fs::remove_file(&tmp);
                if aapl_io::storage::apfs::clone_file(canonical, &tmp).is_ok() {
                    if aapl_io::storage::file_ops::atomic_swap(&tmp, dup).is_ok() {
                        let _ = std::fs::remove_file(&tmp);
                        cloned_files += 1;
                        bytes_saved = bytes_saved.saturating_add(size);
                    } else {
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            }
            if group_had_dup {
                duplicate_groups += 1;
            }
        }
    }

    Ok(ApfsDedupReport {
        scanned_files,
        duplicate_groups,
        cloned_files,
        already_shared_clones,
        bytes_saved,
    })
}

// ---------------------------------------------------------------------------
// Wave 5-4: Ferry Zero-Copy sendfile(2) + Network.framework nw_path_eval
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct PeerNetworkPath {
    pub is_satisfied: bool,
    pub is_local: bool,
    pub is_direct: bool,
    pub uses_wired: bool,
    pub uses_wifi: bool,
    pub uses_loopback: bool,
    pub mtu: i32,
    pub recommended_mss: u32,
    pub interface_label: String,
}

/// Evaluates the macOS `Network.framework` route to `(host, port)` without opening
/// a socket, identifying wired/Thunderbolt vs Wi-Fi vs loopback and path MTU.
#[uniffi::export]
pub fn evaluate_peer_network_path(host: String, port: u16) -> Option<PeerNetworkPath> {
    let snap = aapl_io::net::nw_path_eval::evaluate_endpoint_path(&host, port)?;
    let interface_label = if snap.uses_loopback {
        "Loopback".to_string()
    } else if snap.uses_wired {
        "Wired / Thunderbolt".to_string()
    } else if snap.uses_wifi {
        "Wi-Fi".to_string()
    } else if snap.uses_cellular {
        "Cellular".to_string()
    } else {
        "Other".to_string()
    };
    Some(PeerNetworkPath {
        is_satisfied: snap.is_satisfied,
        is_local: snap.is_local,
        is_direct: snap.is_direct,
        uses_wired: snap.uses_wired,
        uses_wifi: snap.uses_wifi,
        uses_loopback: snap.uses_loopback,
        mtu: snap.mtu,
        recommended_mss: snap.recommended_mss,
        interface_label,
    })
}

/// Streams up to `len` bytes (`0` = until EOF) of `file_path` starting at `offset`
/// directly from XNU page cache to a TCP peer via zero-copy `sendfile(2)`.
#[uniffi::export]
pub fn sendfile_to_peer_tcp(
    file_path: String,
    host: String,
    port: u16,
    offset: u64,
    len: u64,
) -> Result<u64, FsError> {
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;

    let p = Path::new(&file_path);
    let file = std::fs::File::open(p).map_err(|e| FsError::from_io(p, e))?;
    let stream = TcpStream::connect((host.as_str(), port)).map_err(|e| FsError::from_io(p, e))?;
    let _ = stream.set_nodelay(true);
    aapl_io::net::sendfile::sendfile_zero_copy(file.as_raw_fd(), stream.as_raw_fd(), offset, len)
        .map_err(|e| FsError::from_io(p, e))
}

// ---------------------------------------------------------------------------
// Wave 5-5: Offline Vision OCR SQLite FTS5 Search Index
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct OcrSearchHit {
    pub path: String,
    pub title: String,
    pub rank: f64,
}

fn ocr_fts_db_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = std::path::PathBuf::from(home).join("Library/Caches/rustyfiles");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir.join("ocr_fts5.sqlite"))
}

fn with_ocr_fts<R>(f: impl FnOnce(&mut aapl_io::storage::sqlite_fts::FtsIndex) -> R) -> Option<R> {
    use std::sync::{Mutex, OnceLock};

    static DB: OnceLock<Mutex<Option<aapl_io::storage::sqlite_fts::FtsIndex>>> = OnceLock::new();
    let lock = DB.get_or_init(|| {
        let idx = ocr_fts_db_path().and_then(|p| aapl_io::storage::sqlite_fts::open_fts_index(&p).ok());
        Mutex::new(idx)
    });
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().map(f)
}

/// Upserts offline Vision OCR text for `path` into the local SQLite FTS5 index
/// so screenshots and photos become searchable by their text content.
#[uniffi::export]
pub fn ocr_index_upsert(path: String, text: String) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let title = Path::new(&path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    with_ocr_fts(|db| db.upsert(&path, &title, trimmed).is_ok()).unwrap_or(false)
}

/// Searches the local Vision OCR FTS5 index, optionally restricted to paths under `root_prefix`.
#[uniffi::export]
pub fn ocr_index_search(
    query: String,
    root_prefix: Option<String>,
    limit: u32,
) -> Vec<OcrSearchHit> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let lim = (limit as usize).clamp(1, 500);
    let prefix = root_prefix.map(|r| {
        if r.ends_with('/') {
            r
        } else {
            format!("{r}/")
        }
    });
    with_ocr_fts(|db| {
        db.search(q, lim.saturating_mul(2))
            .unwrap_or_default()
            .into_iter()
            .filter(|h| {
                prefix
                    .as_deref()
                    .is_none_or(|p| h.doc_id.starts_with(p) || h.doc_id == p.trim_end_matches('/'))
            })
            .take(lim)
            .map(|h| OcrSearchHit { path: h.doc_id, title: h.title, rank: h.rank })
            .collect()
    })
    .unwrap_or_default()
}

/// Internal helper used by `SearchJob` to fold OCR-indexed screenshot hits into content searches.
pub(crate) fn ocr_search_paths_under(root: &Path, query: &str, limit: usize) -> Vec<String> {
    ocr_index_search(query.to_string(), Some(root.display().to_string()), limit as u32)
        .into_iter()
        .filter(|h| Path::new(&h.path).exists())
        .map(|h| h.path)
        .collect()
}

// ---------------------------------------------------------------------------
// Wave 6-1: In-place APFS Transparent LZFSE Compression (decmpfs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct DecmpfsCompressResult {
    pub uncompressed_bytes: u64,
    pub stored_bytes: u64,
    pub transparently_compressed: bool,
}

/// Atomically applies APFS transparent LZFSE compression (`com.apple.decmpfs` + `UF_COMPRESSED`)
/// to `path` in-place via sibling temp file + `RENAME_SWAP`. The filename and readability by
/// all apps remain unchanged; XNU transparently decompresses on read.
#[uniffi::export]
pub fn compress_file_transparent_apfs(path: String) -> Result<DecmpfsCompressResult, FsError> {
    let _nap_guard = aapl_darwin::sys::power::AppNapGuard::acquire_with_timeout(
        "RustyFiles APFS transparent compression",
        std::time::Duration::from_secs(300),
    )
    .ok();
    let p = Path::new(&path);
    let meta = std::fs::metadata(p).map_err(|e| FsError::from_io(p, e))?;
    if !meta.is_file() {
        return Err(FsError::from_io(
            p,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"),
        ));
    }
    if meta.len() > 64 * 1024 * 1024 {
        return Err(FsError::from_io(
            p,
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "file exceeds 64 MiB limit for inline APFS transparent compression",
            ),
        ));
    }
    let data = std::fs::read(p).map_err(|e| FsError::from_io(p, e))?;
    let parent = p.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".rf-decmpfs-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let report = aapl_io::storage::decmpfs::write_transparent_compressed_lzfse(&tmp, &data)
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            FsError::from_io(p, e)
        })?;
    if report.transparently_compressed {
        if let Err(e) = aapl_io::storage::file_ops::atomic_swap(&tmp, p) {
            let _ = std::fs::remove_file(&tmp);
            return Err(FsError::from_io(p, e));
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Ok(DecmpfsCompressResult {
        uncompressed_bytes: report.uncompressed_bytes as u64,
        stored_bytes: report.stored_bytes as u64,
        transparently_compressed: report.transparently_compressed,
    })
}

// ---------------------------------------------------------------------------
// Wave 6-2: APFS Local Snapshots, Volume Watermark & Purgeable Marking
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct ApfsSnapshotInfo {
    pub name: String,
    pub obj_id: u64,
}

/// Lists local APFS snapshots (Time Machine / system) mounted on `volume_path`.
#[uniffi::export]
pub fn list_volume_apfs_snapshots(volume_path: String) -> Vec<ApfsSnapshotInfo> {
    aapl_io::storage::snapshot::list_apfs_snapshots(Path::new(&volume_path))
        .unwrap_or_default()
        .into_iter()
        .map(|s| ApfsSnapshotInfo { name: s.name, obj_id: s.obj_id })
        .collect()
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct VolumeWatermarkInfo {
    pub level: String,
    pub available_bytes: u64,
    pub total_bytes: u64,
    pub free_pct: f64,
}

/// Evaluates APFS purgeable-aware disk headroom against standard warning/critical thresholds.
#[uniffi::export]
pub fn query_volume_disk_watermark(path: String) -> Option<VolumeWatermarkInfo> {
    use aapl_io::storage::watermark::{DiskWatermarkLevel, DiskWatermarkPolicy, query_volume_watermark};
    let (level, avail, total) =
        query_volume_watermark(Path::new(&path), &DiskWatermarkPolicy::default()).ok()?;
    let label = match level {
        DiskWatermarkLevel::Full => "Healthy",
        DiskWatermarkLevel::AccelerateRetention => "Low Space (<10%)",
        DiskWatermarkLevel::EventOnly => "Critical (<5%)",
        DiskWatermarkLevel::Halted => "Full (<1%)",
    };
    let free_pct = if total > 0 { (avail as f64 / total as f64) * 100.0 } else { 100.0 };
    Some(VolumeWatermarkInfo {
        level: label.to_string(),
        available_bytes: avail,
        total_bytes: total,
        free_pct,
    })
}

/// Marks `path` as APFS purgeable (`PurgeableUrgency::Medium`) so macOS can reclaim it under low space.
#[uniffi::export]
pub fn mark_path_apfs_purgeable(path: String) -> Result<bool, FsError> {
    let p = Path::new(&path);
    let flags = aapl_io::storage::apfs_fsctl::mark_purgeable(
        p,
        aapl_io::storage::apfs_fsctl::PurgeableUrgency::Medium,
    )
    .map_err(|e| FsError::from_io(p, e))?;
    Ok(flags.is_purgeable())
}

/// Returns `true` if `path` currently has APFS purgeable flags set.
#[uniffi::export]
pub fn is_path_apfs_purgeable(path: String) -> bool {
    aapl_io::storage::apfs_fsctl::get_purgeable_file_flags(Path::new(&path))
        .map(|f| f.is_purgeable())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Wave 6-3: Network Volume Remount URL (NetFS)
// ---------------------------------------------------------------------------

/// Resolves the original `smb://` / `nfs://` / `afp://` remount URL for a mounted network volume.
#[uniffi::export]
pub fn network_volume_remount_url(path: String) -> Option<String> {
    aapl_io::storage::netfs::remount_url_for_volume(Path::new(&path)).ok().flatten()
}

// ---------------------------------------------------------------------------
// Wave 6-4: Large-File Content-Defined Chunking (CDC) Delta Diff
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct CdcDeltaReport {
    pub old_size: u64,
    pub new_size: u64,
    pub total_chunks: u64,
    pub reused_chunks: u64,
    pub changed_chunks: u64,
    pub reused_bytes: u64,
    pub changed_bytes: u64,
    pub changed_pct: f64,
    pub old_merkle_root: u64,
    pub new_merkle_root: u64,
}

/// Compares `old_path` and `new_path` using APFS-hole-aware Content-Defined Chunking (CDC)
/// to compute exact reused vs changed chunk percentages without a full byte-by-byte diff.
#[uniffi::export]
pub fn compare_files_cdc_delta(
    old_path: String,
    new_path: String,
) -> Result<CdcDeltaReport, FsError> {
    use aapl_io::storage::cdc_snapshot::{build_chunk_manifest_with, default_vram_cut};
    let old_p = Path::new(&old_path);
    let new_p = Path::new(&new_path);
    let cut = |data: &[u8]| default_vram_cut(data, 16 * 1024, 64 * 1024, 256 * 1024);
    let old_m =
        build_chunk_manifest_with(old_p, 256 * 1024, cut).map_err(|e| FsError::from_io(old_p, e))?;
    let new_m =
        build_chunk_manifest_with(new_p, 256 * 1024, cut).map_err(|e| FsError::from_io(new_p, e))?;
    let delta = new_m.diff_from(&old_m);
    let total_bytes = delta.reused_bytes.saturating_add(delta.changed_bytes);
    let changed_pct = if total_bytes > 0 {
        (delta.changed_bytes as f64 / total_bytes as f64) * 100.0
    } else {
        0.0
    };
    Ok(CdcDeltaReport {
        old_size: old_m.file_size,
        new_size: new_m.file_size,
        total_chunks: new_m.chunks.len() as u64,
        reused_chunks: delta.reused_chunks as u64,
        changed_chunks: delta.changed_chunks.len() as u64,
        reused_bytes: delta.reused_bytes,
        changed_bytes: delta.changed_bytes,
        changed_pct,
        old_merkle_root: old_m.merkle_root,
        new_merkle_root: new_m.merkle_root,
    })
}

// ---------------------------------------------------------------------------
// Wave 6-5: XNU Low-Latency Process Policy + os_signpost Pipeline Telemetry
// ---------------------------------------------------------------------------

/// Configures the running app process for low-latency foreground UI scheduling on XNU.
#[uniffi::export]
pub fn enable_low_latency_ui_process() -> bool {
    aapl_darwin::sys::task_policy::set_process_low_latency().is_ok()
}

/// Shared `os_signpost` log handle (`com.rustyfiles.mac` / `pipeline`) for Instruments profiling.
pub(crate) fn signpost_log() -> &'static aapl_darwin::sys::signpost::OsSignpostLog {
    use std::sync::OnceLock;
    static LOG: OnceLock<aapl_darwin::sys::signpost::OsSignpostLog> = OnceLock::new();
    LOG.get_or_init(|| {
        aapl_darwin::sys::signpost::OsSignpostLog::new("com.rustyfiles.mac", "pipeline")
            .unwrap_or_else(aapl_darwin::sys::signpost::OsSignpostLog::default_pipeline)
    })
}

// ---------------------------------------------------------------------------
// Wave 7-2: Native X.509 Certificate & Binary/XML Plist Inspect / Convert
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct CertSummary {
    pub subject: String,
    pub common_name: Option<String>,
    pub serial_hex: Option<String>,
    pub public_key_sha256: Option<String>,
    pub not_after_epoch_secs: Option<f64>,
    pub is_expired: bool,
}

/// Inspects a `.pem` / `.crt` / `.cer` / `.der` X.509 certificate using native macOS
/// `Security.framework` without spawning `openssl`.
#[uniffi::export]
pub fn inspect_certificate_file(path: String) -> Option<CertSummary> {
    let p = Path::new(&path);
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let (info, fp) = if let Ok(text) = std::str::from_utf8(&bytes)
        && text.contains("-----BEGIN CERTIFICATE-----")
    {
        let info = aapl_io::security::cert_inspect::inspect_pem_certificate(text).ok()?;
        let fp = aapl_io::security::cert_inspect::inspect_pem_fingerprint(text).ok();
        (info, fp)
    } else {
        let info = aapl_io::security::cert_inspect::inspect_der_certificate(&bytes).ok()?;
        let fp = aapl_io::security::cert_inspect::inspect_cert_fingerprint(&bytes).ok();
        (info, fp)
    };
    let is_expired = info.is_expired_at(now).unwrap_or(false);
    Some(CertSummary {
        subject: info.subject_summary,
        common_name: fp.as_ref().and_then(|f| f.common_name.clone()),
        serial_hex: fp.as_ref().and_then(|f| f.serial_hex.clone()),
        public_key_sha256: fp.and_then(|f| f.public_key_sha256),
        not_after_epoch_secs: info.not_after_epoch_secs,
        is_expired,
    })
}

/// Validates a `.plist` file via `CoreFoundation` and returns `"XML"` or `"Binary"`.
#[uniffi::export]
pub fn inspect_plist_format(path: String) -> Option<String> {
    let p = Path::new(&path);
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 32 * 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    let fmt = aapl_io::security::plist::validate_plist(&bytes).ok()?;
    Some(match fmt {
        aapl_io::security::plist::PlistFormat::Xml => "XML".to_string(),
        aapl_io::security::plist::PlistFormat::Binary => "Binary".to_string(),
    })
}

/// Atomically converts a `.plist` file between XML and Binary (`bplist00`) in-place
/// via `CFPropertyList` + `RENAME_SWAP` (no `plutil` subprocess).
#[uniffi::export]
pub fn convert_plist_file(path: String, to_xml: bool) -> Result<String, FsError> {
    use aapl_io::security::plist::{PlistFormat, convert_plist};
    let p = Path::new(&path);
    let bytes = std::fs::read(p).map_err(|e| FsError::from_io(p, e))?;
    let target = if to_xml { PlistFormat::Xml } else { PlistFormat::Binary };
    let converted = convert_plist(&bytes, target)
        .map_err(|msg| FsError::from_io(p, std::io::Error::new(std::io::ErrorKind::InvalidData, msg)))?;
    let parent = p.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".rf-plist-{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(&tmp, &converted).map_err(|e| FsError::from_io(p, e))?;
    if let Err(e) = aapl_io::storage::file_ops::atomic_swap(&tmp, p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(FsError::from_io(p, e));
    }
    let _ = std::fs::remove_file(&tmp);
    Ok(if to_xml { "XML".to_string() } else { "Binary".to_string() })
}

// ---------------------------------------------------------------------------
// Wave 7-3: Single-Pass Hardware File Checksums (ARMv8 CC_SHA256 + NEON CRC32C)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct FileChecksums {
    pub sha256_hex: String,
    pub crc32c_hex: String,
    pub bytes_hashed: u64,
}

/// Computes SHA-256 (Apple `CommonCrypto` ARMv8 SHA2 instructions) and CRC32C (ARM64 NEON)
/// in a single streaming pass over `path`.
#[uniffi::export]
pub fn compute_file_checksums(path: String) -> Result<FileChecksums, FsError> {
    use std::io::Read;

    #[repr(C)]
    struct CcSha256Ctx {
        count: [u32; 2],
        hash: [u32; 8],
        wbuf: [u32; 16],
    }

    // SAFETY: Standard public macOS `CommonCrypto` SHA-256 streaming C ABI in libSystem.
    unsafe extern "C" {
        fn CC_SHA256_Init(c: *mut CcSha256Ctx) -> std::ffi::c_int;
        fn CC_SHA256_Update(
            c: *mut CcSha256Ctx,
            data: *const std::ffi::c_void,
            len: u32,
        ) -> std::ffi::c_int;
        fn CC_SHA256_Final(md: *mut u8, c: *mut CcSha256Ctx) -> std::ffi::c_int;
    }

    let p = Path::new(&path);
    let mut f = std::fs::File::open(p).map_err(|e| FsError::from_io(p, e))?;
    let meta = f.metadata().map_err(|e| FsError::from_io(p, e))?;
    let len = meta.len();

    let mut ctx = CcSha256Ctx { count: [0; 2], hash: [0; 8], wbuf: [0; 16] };
    // SAFETY: `ctx` is a properly aligned `CC_SHA256_CTX`.
    unsafe { CC_SHA256_Init(&raw mut ctx) };
    let mut crc = 0u32;
    let mut total = 0u64;

    if len > 0
        && len <= 64 * 1024 * 1024
        && let Ok(mapped) = aapl_darwin::mem::vm_buffer::ResilientMediaMap::map_file(&f, false)
    {
        let slice = mapped.as_slice();
        for chunk in slice.chunks(16 * 1024 * 1024) {
            // SAFETY: `chunk` is a valid readable byte slice of length <= 16 MiB.
            unsafe { CC_SHA256_Update(&raw mut ctx, chunk.as_ptr().cast(), chunk.len() as u32) };
            crc = aapl_silicon::neon_scan::crc32c(crc, chunk);
            total = total.saturating_add(chunk.len() as u64);
        }
    } else {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| FsError::from_io(p, e))?;
            if n == 0 {
                break;
            }
            // SAFETY: `buf[..n]` is initialized and `n <= 256 KiB`.
            unsafe { CC_SHA256_Update(&raw mut ctx, buf.as_ptr().cast(), n as u32) };
            crc = aapl_silicon::neon_scan::crc32c(crc, &buf[..n]);
            total = total.saturating_add(n as u64);
        }
    }

    let mut digest = [0u8; 32];
    // SAFETY: `digest` has 32 writable bytes and `ctx` was initialized above.
    unsafe { CC_SHA256_Final(digest.as_mut_ptr(), &raw mut ctx) };

    let mut sha256_hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut sha256_hex, "{b:02x}");
    }
    Ok(FileChecksums {
        sha256_hex,
        crc32c_hex: format!("{crc:08x}"),
        bytes_hashed: total,
    })
}

// ---------------------------------------------------------------------------
// Wave 7-4: APFS Extent Fragmentation & Document Generation Anatomy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct ApfsExtentAnatomy {
    pub extent_count: u32,
    pub sparse_hole_count: u32,
    pub sparse_hole_bytes: u64,
    pub gen_count: u32,
    pub document_id: u32,
    pub file_id: u64,
}

/// Probes APFS physical extent layout (`F_LOG2PHYS_EXT`) and O(1) document generation
/// (`ATTR_CMN_GEN_COUNT` / `ATTR_CMN_DOCUMENT_ID`) for a regular file.
#[uniffi::export]
pub fn inspect_apfs_extents(path: String) -> Option<ApfsExtentAnatomy> {
    let p = Path::new(&path);
    let f = std::fs::File::open(p).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = meta.len();
    let doc = aapl_io::storage::apfs_ext::query_doc_gen(p).unwrap_or_default();

    let mut offset = 0u64;
    let mut extent_count = 0u32;
    let mut sparse_hole_count = 0u32;
    let mut sparse_hole_bytes = 0u64;
    let max_probes = 512u32;
    let mut probes = 0u32;

    while offset < size && probes < max_probes {
        let remaining = size - offset;
        let Ok(ext) = aapl_io::storage::apfs_ext::logical_to_physical(&f, offset, remaining) else {
            break;
        };
        let step = ext.contiguous_bytes.max(4096).min(remaining);
        if ext.device_offset == 0 {
            sparse_hole_count = sparse_hole_count.saturating_add(1);
            sparse_hole_bytes = sparse_hole_bytes.saturating_add(step);
        } else {
            extent_count = extent_count.saturating_add(1);
        }
        offset = offset.saturating_add(step);
        probes += 1;
    }

    Some(ApfsExtentAnatomy {
        extent_count,
        sparse_hole_count,
        sparse_hole_bytes,
        gen_count: doc.gen_count,
        document_id: doc.document_id,
        file_id: doc.file_id,
    })
}

// ---------------------------------------------------------------------------
// Wave 7-5: Apple Silicon Thermal / Fan / GPU Telemetry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct SiliconThermalSummary {
    pub soc_max_temp_c: Option<f64>,
    pub max_temp_c: Option<f64>,
    pub fan_rpm: Option<u32>,
    pub gpu_model: Option<String>,
    pub gpu_util_pct: Option<u64>,
    pub is_hot: bool,
}

/// Samples rootless Apple Silicon SMC temperature/fan sensors and `IOAccelerator` GPU telemetry.
#[uniffi::export]
pub fn sample_silicon_thermal() -> SiliconThermalSummary {
    let sensors = aapl_darwin::sys::silicon_sensors::sample_silicon_sensors().ok();
    let gpu = aapl_darwin::sys::gpu_telemetry::primary_gpu_telemetry().ok();
    let soc_max_temp_c = sensors.as_ref().and_then(|s| s.soc_die_max_temp_c());
    let max_temp_c = sensors.as_ref().and_then(|s| s.max_temp_c());
    let fan_rpm = sensors
        .as_ref()
        .and_then(|s| s.fans.iter().map(|f| f.actual_rpm).fold(None, |a: Option<f64>, b| Some(a.map_or(b, |x| x.max(b)))))
        .map(|rpm| rpm.round().max(0.0) as u32);
    let is_hot = soc_max_temp_c.or(max_temp_c).is_some_and(|t| t >= 85.0);
    SiliconThermalSummary {
        soc_max_temp_c,
        max_temp_c,
        fan_rpm,
        gpu_model: gpu.as_ref().and_then(|g| g.model.clone()),
        gpu_util_pct: gpu.and_then(|g| g.stats.device_utilization_pct),
        is_hot,
    }
}

// ---------------------------------------------------------------------------
// Wave 8-1: App Nap / Idle Sleep Prevention Guard (IOPMAssertion)
// ---------------------------------------------------------------------------

/// RAII handle holding a macOS `PreventUserIdleSystemSleep` IOKit assertion
/// with a kernel-enforced safety timeout so long transfers/scans never stall.
#[derive(uniffi::Object)]
pub struct AppNapActivityGuard {
    _guard: Option<aapl_darwin::sys::power::AppNapGuard>,
}

#[uniffi::export]
impl AppNapActivityGuard {
    /// Acquires an idle-sleep prevention assertion for up to `timeout_secs` seconds.
    #[uniffi::constructor]
    pub fn acquire(reason: String, timeout_secs: u64) -> Self {
        let secs = timeout_secs.clamp(5, 7200);
        let guard = aapl_darwin::sys::power::AppNapGuard::acquire_with_timeout(
            &reason,
            std::time::Duration::from_secs(secs),
        )
        .ok();
        Self { _guard: guard }
    }

    pub fn is_active(&self) -> bool {
        self._guard.is_some()
    }
}

// ---------------------------------------------------------------------------
// Wave 8-2: File Security Anatomy (Quarantine, APFS Protection Class, BSD Flags)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct FileSecurityInfo {
    pub is_quarantined: bool,
    pub quarantine_agent: Option<String>,
    pub quarantine_timestamp_secs: Option<u64>,
    pub protection_class: Option<String>,
    pub is_immutable: bool,
    pub is_hidden: bool,
    pub is_platform_binary: Option<bool>,
}

/// Inspects native macOS security attributes for a file or bundle:
/// `com.apple.quarantine`, APFS `F_GETPROTECTIONCLASS`, BSD `UF_IMMUTABLE`/`UF_HIDDEN`,
/// and Mach-O `F_GETSIGSINFO` platform binary status.
#[uniffi::export]
pub fn inspect_file_security(path: String) -> Option<FileSecurityInfo> {
    use std::os::macos::fs::MetadataExt as _;

    const UF_IMMUTABLE: u32 = 0x0000_0002;
    const UF_HIDDEN: u32 = 0x0000_8000;

    let p = Path::new(&path);
    let meta = std::fs::symlink_metadata(p).ok()?;
    let flags = meta.st_flags();
    let is_immutable = (flags & UF_IMMUTABLE) != 0;
    let is_hidden = (flags & UF_HIDDEN) != 0;

    let quarantine_raw = aapl_io::storage::xattr::get_xattr(p, "com.apple.quarantine")
        .ok()
        .flatten()
        .and_then(|b| String::from_utf8(b).ok());
    let is_quarantined = quarantine_raw.is_some();
    let (quarantine_agent, quarantine_timestamp_secs) = match quarantine_raw.as_deref() {
        Some(raw) => {
            // Format: "<flags>;<hex_timestamp>;<agent_name>;<uuid>"
            let mut parts = raw.split(';');
            let _qflags = parts.next();
            let ts = parts
                .next()
                .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok());
            let agent = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            (agent, ts)
        }
        None => (None, None),
    };

    let (protection_class, is_platform_binary) = if meta.is_file() {
        if let Ok(f) = std::fs::File::open(p) {
            let pc = aapl_io::storage::apfs_ext::get_protection_class(&f).ok().map(|c| {
                match c {
                    aapl_io::storage::apfs_ext::ProtectionClass::Complete => "Class A (Complete)".to_string(),
                    aapl_io::storage::apfs_ext::ProtectionClass::CompleteUnlessOpen => "Class B (Unless Open)".to_string(),
                    aapl_io::storage::apfs_ext::ProtectionClass::CompleteUntilFirstUserAuth => "Class C (Until First Auth)".to_string(),
                    aapl_io::storage::apfs_ext::ProtectionClass::None => "Class D (None)".to_string(),
                    aapl_io::storage::apfs_ext::ProtectionClass::Other(v) => format!("Class {v}"),
                }
            });
            let pb = aapl_io::storage::apfs_ext::query_fd_platform_binary(&f, 0).ok();
            (pc, pb)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    Some(FileSecurityInfo {
        is_quarantined,
        quarantine_agent,
        quarantine_timestamp_secs,
        protection_class,
        is_immutable,
        is_hidden,
        is_platform_binary,
    })
}

/// Removes `com.apple.quarantine` from `path` (and optionally recursively for `.app` bundles).
/// Returns the number of items whose quarantine attribute was removed.
#[uniffi::export]
pub fn clear_quarantine_flag(path: String, recursive: bool) -> Result<u64, FsError> {
    let root = Path::new(&path);
    if !root.exists() {
        return Err(FsError::NotFound { path });
    }
    let mut cleared = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        match aapl_io::storage::xattr::remove_xattr(&p, "com.apple.quarantine") {
            Ok(true) => cleared = cleared.saturating_add(1),
            Ok(false) => {}
            Err(e) if p == root => return Err(FsError::from_io(&p, e)),
            Err(_) => {}
        }
        if recursive
            && let Ok(meta) = std::fs::symlink_metadata(&p)
            && meta.is_dir()
            && let Ok(rd) = std::fs::read_dir(&p)
        {
            for entry in rd.flatten() {
                stack.push(entry.path());
            }
        }
    }
    Ok(cleared)
}

/// Atomically toggles `UF_IMMUTABLE` (Finder "Locked" flag) on `path` via APFS `FSIOC_CAS_BSDFLAGS`.
#[uniffi::export]
pub fn set_file_immutable(path: String, immutable: bool) -> Result<(), FsError> {
    use std::os::macos::fs::MetadataExt as _;

    const UF_IMMUTABLE: u32 = 0x0000_0002;
    let p = Path::new(&path);
    let f = std::fs::File::open(p).map_err(|e| FsError::from_io(p, e))?;
    let cur = f.metadata().map_err(|e| FsError::from_io(p, e))?.st_flags();
    let target = if immutable { cur | UF_IMMUTABLE } else { cur & !UF_IMMUTABLE };
    if cur == target {
        return Ok(());
    }
    aapl_io::storage::apfs_ext::cas_bsd_flags(&f, cur, target)
        .map(|_| ())
        .map_err(|e| FsError::from_io(p, e))
}

// ---------------------------------------------------------------------------
// Wave 8-3: Touch ID / LocalAuthentication Biometric Gate
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct BiometryStatus {
    pub available: bool,
    pub biometry_kind: String,
    pub secure_enclave_supported: bool,
}

/// Non-interactively probes macOS `LocalAuthentication` biometry capabilities.
#[uniffi::export]
pub fn probe_biometry_status() -> BiometryStatus {
    let res = aapl_io::security::local_auth::probe(
        &aapl_io::security::local_auth::LocalAuthProbeOptions::default(),
    );
    match res {
        Ok(r) => {
            let biometry_kind = match r.biometry_type.as_str() {
                "touchID" => "Touch ID".to_string(),
                "faceID" => "Face ID".to_string(),
                "opticID" => "Optic ID".to_string(),
                _ => "Passcode".to_string(),
            };
            BiometryStatus {
                available: r.can_evaluate,
                biometry_kind,
                secure_enclave_supported: r.is_secure_enclave_supported,
            }
        }
        Err(_) => BiometryStatus {
            available: false,
            biometry_kind: "Unavailable".to_string(),
            secure_enclave_supported: false,
        },
    }
}

/// Prompts the user for Touch ID / macOS login password via `LAContext`.
#[uniffi::export]
pub fn authenticate_device_owner(reason: String) -> Result<(), FsError> {
    aapl_io::security::local_auth::authenticate(
        aapl_io::security::local_auth::AuthPolicy::DeviceOwnerAuthentication,
        &reason,
    )
    .map_err(|e| FsError::Other {
        path: String::new(),
        message: e.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Wave 8-4: Block Storage I/O Telemetry & AppleSmartBattery Power Telemetry
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct BlockStorageSummary {
    pub driver_count: u32,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub reads: u64,
    pub writes: u64,
    pub avg_read_latency_us: u64,
    pub avg_write_latency_us: u64,
    pub io_errors: u64,
}

/// Samples aggregated physical block storage I/O & latency counters via `IOBlockStorageDriver`.
#[uniffi::export]
pub fn sample_block_storage_summary() -> Option<BlockStorageSummary> {
    let totals = aapl_io::storage::block_stats::sample_block_storage_totals().ok()?;
    if totals.driver_count == 0 {
        return None;
    }
    let avg_read_latency_us = if totals.reads > 0 {
        (totals.total_read_time_ns / totals.reads) / 1000
    } else {
        0
    };
    let avg_write_latency_us = if totals.writes > 0 {
        (totals.total_write_time_ns / totals.writes) / 1000
    } else {
        0
    };
    Some(BlockStorageSummary {
        driver_count: totals.driver_count as u32,
        bytes_read: totals.bytes_read,
        bytes_written: totals.bytes_written,
        reads: totals.reads,
        writes: totals.writes,
        avg_read_latency_us,
        avg_write_latency_us,
        io_errors: totals.errors_read.saturating_add(totals.errors_write),
    })
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PowerBatterySummary {
    pub external_connected: bool,
    pub is_charging: bool,
    pub current_capacity_pct: Option<u32>,
    pub health_pct: Option<f64>,
    pub cycle_count: Option<u32>,
    pub temperature_c: Option<f64>,
    pub system_load_watts: Option<f64>,
    pub adapter_watts: Option<u32>,
}

/// Samples rootless `AppleSmartBattery` health, cycle count, adapter wattage, and system load.
/// Returns `None` on desktop Macs without a battery service.
#[uniffi::export]
pub fn sample_power_battery() -> Option<PowerBatterySummary> {
    let tel = aapl_darwin::sys::power::read_smart_battery_telemetry().ok()?;
    Some(PowerBatterySummary {
        external_connected: tel.battery.external_connected.unwrap_or(false),
        is_charging: tel.battery.is_charging.unwrap_or(false),
        current_capacity_pct: tel.battery.current_capacity_pct.and_then(|v| u32::try_from(v).ok()),
        health_pct: tel.battery.health_pct,
        cycle_count: tel.battery.cycle_count.and_then(|v| u32::try_from(v).ok()),
        temperature_c: tel.battery.temperature_c,
        system_load_watts: tel.power_telemetry.system_load_mw.map(|mw| mw as f64 / 1000.0),
        adapter_watts: tel.adapter.and_then(|a| a.watts).and_then(|w| u32::try_from(w).ok()),
    })
}

// ---------------------------------------------------------------------------
// Wave 8-5: Offline Text Intelligence (NaturalLanguage + NSDataDetector)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct TextIntelligenceSummary {
    pub language: Option<String>,
    pub url_count: u32,
    pub email_count: u32,
    pub phone_count: u32,
    pub date_count: u32,
    pub sample_links: Vec<String>,
    pub entities: Vec<String>,
}

/// Offline Apple `NaturalLanguage` + `NSDataDetector` analysis on a UTF-8 text file
/// (bounded to `max_bytes`, capped at 64 KiB for instant preview/properties latency).
#[uniffi::export]
pub fn analyze_text_file_intelligence(path: String, max_bytes: u64) -> Option<TextIntelligenceSummary> {
    use aapl_silicon::compute::data_detector::{CheckingTypes, DetectedKind, detect};
    use aapl_silicon::compute::nl_tagger::{detect_language, extract_named_entities};
    use std::io::Read;

    let p = Path::new(&path);
    let mut f = std::fs::File::open(p).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let cap = (max_bytes.min(64 * 1024) as usize).max(1024);
    let mut buf = vec![0u8; cap.min(meta.len() as usize)];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    if buf.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(&buf).ok()?;
    if text.trim().is_empty() {
        return None;
    }

    let language = detect_language(text);
    let matches = detect(text, CheckingTypes::ALL);
    let mut url_count = 0u32;
    let mut email_count = 0u32;
    let mut phone_count = 0u32;
    let mut date_count = 0u32;
    let mut sample_links = Vec::new();

    for m in matches {
        match m.kind {
            DetectedKind::Link => {
                url_count = url_count.saturating_add(1);
                if sample_links.len() < 5 && !sample_links.contains(&m.text) {
                    sample_links.push(m.text);
                }
            }
            DetectedKind::Email => {
                email_count = email_count.saturating_add(1);
                if sample_links.len() < 5 && !sample_links.contains(&m.text) {
                    sample_links.push(m.text);
                }
            }
            DetectedKind::PhoneNumber => phone_count = phone_count.saturating_add(1),
            DetectedKind::Date => date_count = date_count.saturating_add(1),
            _ => {}
        }
    }

    let mut entities = Vec::new();
    for ent in extract_named_entities(text) {
        let t = ent.text.trim();
        if t.len() >= 2 && !entities.iter().any(|e: &String| e == t) {
            entities.push(t.to_string());
            if entities.len() >= 8 {
                break;
            }
        }
    }

    Some(TextIntelligenceSummary {
        language,
        url_count,
        email_count,
        phone_count,
        date_count,
        sample_links,
        entities,
    })
}

// ---------------------------------------------------------------------------
// Wave 8-6: Zero-Prompt TCC Preflight Health Check
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct TccPermissionSummary {
    pub has_app_bundle: bool,
    pub accessibility_authorized: bool,
    pub screen_capture_authorized: bool,
    pub notifications_authorized: bool,
}

/// Zero-prompt macOS TCC permission status probe (never triggers system dialogs).
#[uniffi::export]
pub fn probe_tcc_summary() -> Option<TccPermissionSummary> {
    let opts = aapl_io::security::tcc_preflight::TccPreflightOptions {
        include_notifications: Some(false),
        timeout_secs: Some(2.0),
        accessibility_target_bundle_id: None,
    };
    let report = aapl_io::security::tcc_preflight::probe(&opts).ok()?;
    Some(TccPermissionSummary {
        has_app_bundle: report.has_app_bundle,
        accessibility_authorized: report.accessibility.authorized,
        screen_capture_authorized: report.screen_capture.authorized,
        notifications_authorized: report.notifications.authorized,
    })
}

// ---------------------------------------------------------------------------
// Wave 9-1: Native Remote Host / NAS Pre-Flight Probe (nw_path + ICMP + TCP)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct RemoteHostProbe {
    pub host: String,
    pub port: u16,
    pub resolved_ip: Option<String>,
    pub path_satisfied: bool,
    pub interface_kind: String,
    pub is_expensive: bool,
    pub is_constrained: bool,
    pub icmp_rtt_ms: Option<f64>,
    pub tcp_reachable: bool,
    pub tcp_rtt_ms: Option<f64>,
    pub tcp_mss: Option<u32>,
    pub proxy_summary: Option<String>,
    pub error: Option<String>,
}

/// Pre-flight reachability & latency probe for SMB/NFS/AFP/WebDAV servers using
/// `nw_path_evaluator`, unprivileged XNU datagram ICMP ping (`SOCK_DGRAM` + `IPPROTO_ICMP`),
/// and XNU-tuned TCP connect + `TCP_CONNECTION_INFO` RTT/MSS inspection.
#[uniffi::export]
pub fn probe_remote_host(host: String, port: u16, timeout_ms: u32) -> RemoteHostProbe {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let timeout = Duration::from_millis(u64::from(timeout_ms.clamp(200, 5000)));
    let path_info = aapl_io::net::nw_path_eval::evaluate_endpoint_path(&host, port);
    let path_satisfied = path_info.as_ref().is_some_and(|p| p.is_satisfied);
    let interface_kind = path_info
        .as_ref()
        .map(|p| {
            if p.uses_wired {
                "Ethernet"
            } else if p.uses_wifi {
                "Wi-Fi"
            } else if p.uses_cellular {
                "Cellular"
            } else if p.uses_loopback {
                "Loopback"
            } else {
                "Other"
            }
            .to_string()
        })
        .unwrap_or_else(|| "Unknown".to_string());
    let is_expensive = path_info.as_ref().is_some_and(|p| p.is_expensive);
    let is_constrained = path_info.as_ref().is_some_and(|p| p.is_constrained);

    let scheme = match port {
        445 => "smb",
        548 => "afp",
        2049 => "nfs",
        443 => "https",
        80 => "http",
        21 => "ftp",
        _ => "https",
    };
    let proxy_url = format!("{scheme}://{host}:{port}/");
    let proxies = aapl_io::net::pac_proxy::resolve_proxies_for_url(&proxy_url);
    let proxy_summary = proxies.first().map(|p| match p.kind {
        aapl_io::net::pac_proxy::PacProxyKind::Direct => "Direct".to_string(),
        kind => match (&p.host, p.port) {
            (Some(h), Some(pt)) => format!("{kind:?} {h}:{pt}"),
            (Some(h), None) => format!("{kind:?} {h}"),
            _ => format!("{kind:?}"),
        },
    });

    let addrs: Vec<std::net::SocketAddr> = match (host.as_str(), port).to_socket_addrs() {
        Ok(it) => it.collect(),
        Err(e) => {
            return RemoteHostProbe {
                host,
                port,
                resolved_ip: None,
                path_satisfied,
                interface_kind,
                is_expensive,
                is_constrained,
                icmp_rtt_ms: None,
                tcp_reachable: false,
                tcp_rtt_ms: None,
                tcp_mss: None,
                proxy_summary,
                error: Some(format!("DNS resolve failed: {e}")),
            };
        }
    };

    let Some(target) = addrs.iter().find(|a| a.is_ipv4()).copied().or_else(|| addrs.first().copied()) else {
        return RemoteHostProbe {
            host,
            port,
            resolved_ip: None,
            path_satisfied,
            interface_kind,
            is_expensive,
            is_constrained,
            icmp_rtt_ms: None,
            tcp_reachable: false,
            tcp_rtt_ms: None,
            tcp_mss: None,
            proxy_summary,
            error: Some("No IP address resolved".to_string()),
        };
    };

    let icmp_opts = aapl_io::net::icmp_probe::IcmpProbeOptions {
        timeout: timeout.min(Duration::from_millis(1200)),
        ..Default::default()
    };
    let icmp_rtt_ms = aapl_io::net::icmp_probe::icmp_probe(target.ip(), icmp_opts)
        .ok()
        .map(|r| r.rtt_us as f64 / 1000.0);

    let t0 = Instant::now();
    let (tcp_reachable, tcp_rtt_ms, tcp_mss, error) = match TcpStream::connect_timeout(&target, timeout) {
        Ok(stream) => {
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = aapl_io::net::tcp_info::tune_tcp_socket_xnu(stream.as_raw_fd(), 5, 0);
            let info = aapl_io::net::tcp_info::inspect_tcp_connection(stream.as_raw_fd()).ok();
            let srtt = info.as_ref().map(|i| i.srtt_ms as f64).filter(|&v| v > 0.0);
            let mss = info.map(|i| i.maxseg).filter(|&v| v > 0);
            (true, srtt.or(Some(elapsed_ms)), mss, None)
        }
        Err(e) => (false, None, None, Some(e.to_string())),
    };

    RemoteHostProbe {
        host,
        port,
        resolved_ip: Some(target.ip().to_string()),
        path_satisfied,
        interface_kind,
        is_expensive,
        is_constrained,
        icmp_rtt_ms,
        tcp_reachable,
        tcp_rtt_ms,
        tcp_mss,
        proxy_summary,
        error,
    }
}

// ---------------------------------------------------------------------------
// Wave 9-2: Wi-Fi Radio Telemetry, XNU Interface Counters & KernNetWatcher
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct WlanTelemetry {
    pub interface_name: String,
    pub power_on: bool,
    pub rssi_dbm: i64,
    pub noise_dbm: i64,
    pub snr_db: i64,
    pub transmit_rate_mbps: f64,
    pub channel_number: Option<i64>,
    pub phy_mode: String,
    pub ssid: Option<String>,
}

/// Samples the default macOS Wi-Fi interface radio telemetry via `CoreWLAN`.
#[uniffi::export]
pub fn sample_wlan_telemetry() -> Option<WlanTelemetry> {
    let w = aapl_io::net::wlan::inspect_default_wlan()?;
    Some(WlanTelemetry {
        interface_name: w.interface_name,
        power_on: w.power_on,
        rssi_dbm: w.rssi_dbm,
        noise_dbm: w.noise_dbm,
        snr_db: w.snr_db,
        transmit_rate_mbps: w.transmit_rate_mbps,
        channel_number: w.channel_number,
        phy_mode: w.phy_mode,
        ssid: w.ssid,
    })
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct InterfaceTelemetry {
    pub name: String,
    pub baudrate_mbps: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
}

/// Samples active macOS network interface counters via XNU `PF_ROUTE / NET_RT_IFLIST2`.
#[uniffi::export]
pub fn sample_network_interfaces() -> Vec<InterfaceTelemetry> {
    let Ok(list) = aapl_io::net::xnu_net::list_interface_counters() else {
        return Vec::new();
    };
    list.into_iter()
        .filter(|c| {
            (c.name.starts_with("en") || c.name.starts_with("utun") || c.name.starts_with("bridge"))
                && (c.rx_bytes > 0 || c.tx_bytes > 0 || c.baudrate > 0)
        })
        .map(|c| InterfaceTelemetry {
            name: c.name,
            baudrate_mbps: c.baudrate / 1_000_000,
            rx_bytes: c.rx_bytes,
            tx_bytes: c.tx_bytes,
            rx_errors: c.rx_errors,
            tx_errors: c.tx_errors,
        })
        .collect()
}

/// Callback for zero-polling XNU `PF_SYSTEM` + `PF_ROUTE` network change notifications.
#[uniffi::export(callback_interface)]
pub trait KernNetListener: Send + Sync {
    fn on_network_change(&self, kind: String);
}

/// Zero-polling XNU kernel network event watcher (`SYSPROTO_EVENT` + `PF_ROUTE`).
#[derive(uniffi::Object)]
pub struct KernNetWatcher {
    _inner: aapl_io::net::kern_net_watch::KernNetEventWatcher,
}

#[uniffi::export]
impl KernNetWatcher {
    #[uniffi::constructor]
    pub fn start(listener: Box<dyn KernNetListener>) -> Result<Self, FsError> {
        let inner = aapl_io::net::kern_net_watch::KernNetEventWatcher::watch(
            aapl_io::net::kern_net_watch::KernNetFilter::default(),
            move |ev| {
                let kind = match ev {
                    aapl_io::net::kern_net_watch::KernNetEvent::KernelEvent { kev_subclass, .. } => {
                        format!("kern:{kev_subclass:?}")
                    }
                    aapl_io::net::kern_net_watch::KernNetEvent::RouteMessage { kind, .. } => {
                        format!("route:{kind:?}")
                    }
                };
                listener.on_network_change(kind);
            },
        )
        .map_err(|e| FsError::Other {
            path: String::new(),
            message: format!("KernNetEventWatcher failed: {e}"),
        })?;
        Ok(Self { _inner: inner })
    }
}

// ---------------------------------------------------------------------------
// Wave 9-3: VPN / System Proxy / PAC / DHCP Network Environment Summary
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct NetworkEnvironmentSummary {
    pub always_on_vpn_present: bool,
    pub app_vpn_present: bool,
    pub proxy_enabled: bool,
    pub resolved_proxy: Option<String>,
    pub gateway_ip: Option<String>,
    pub dns_servers: Vec<String>,
    pub domain_name: Option<String>,
    pub captive_portal_uri: Option<String>,
}

/// Samples system VPN presence, System Proxy / PAC resolution, and primary DHCP lease topology.
#[uniffi::export]
pub fn sample_network_environment(target_url: Option<String>) -> NetworkEnvironmentSummary {
    let ne = aapl_io::net::ne_session_probe::probe_ne_session_presence();
    let sys_proxy = aapl_io::net::system_proxy::inspect_system_proxies();
    let proxy_enabled = sys_proxy
        .as_ref()
        .is_some_and(|p| p.http_enabled || p.https_enabled);
    let resolved_proxy = target_url.as_deref().and_then(|url| {
        aapl_io::net::pac_proxy::resolve_proxies_for_url(url)
            .into_iter()
            .next()
            .map(|p| match p.kind {
                aapl_io::net::pac_proxy::PacProxyKind::Direct => "Direct".to_string(),
                kind => match (p.host, p.port) {
                    (Some(h), Some(pt)) => format!("{kind:?} {h}:{pt}"),
                    (Some(h), None) => format!("{kind:?} {h}"),
                    _ => format!("{kind:?}"),
                },
            })
    });
    let dhcp = aapl_io::net::dhcp_topology::query_dhcp_lease(None).ok().flatten();
    NetworkEnvironmentSummary {
        always_on_vpn_present: ne.always_on_vpn_present,
        app_vpn_present: ne.app_vpn_present,
        proxy_enabled,
        resolved_proxy,
        gateway_ip: dhcp.as_ref().and_then(|d| d.routers.first().map(ToString::to_string)),
        dns_servers: dhcp
            .as_ref()
            .map(|d| d.dns_servers.iter().map(ToString::to_string).collect())
            .unwrap_or_default(),
        domain_name: dhcp.as_ref().and_then(|d| d.domain_name.clone()),
        captive_portal_uri: dhcp.and_then(|d| d.captive_portal_uri),
    }
}

// ---------------------------------------------------------------------------
// Wave 9-4: XNU net_qos_guideline (#525) & Batch UDP sendmsg_x / recvmsg_x
// ---------------------------------------------------------------------------

/// Queries XNU `net_qos_guideline` (#525) to check whether the kernel recommends
/// background traffic class (`SO_TC_BK`) for a transfer of `transfer_bytes`.
#[uniffi::export]
pub fn recommend_background_transfer_qos(transfer_bytes: u64, uplink: bool) -> bool {
    let params = aapl_io::net::tcp_info::NetQosGuidelineParams {
        transfer_size: transfer_bytes,
        use_expensive: false,
        uplink,
        use_constrained: false,
    };
    aapl_io::net::tcp_info::query_net_qos_guideline_with_params(params).unwrap_or(false)
}

/// Sends a batch of UDP datagrams in a single XNU `sendmsg_x(2)` syscall to `host:port`
/// and returns the number of datagrams accepted by the kernel.
#[uniffi::export]
pub fn send_udp_batch_xnu(
    host: String,
    port: u16,
    payloads: Vec<Vec<u8>>,
) -> Result<u32, FsError> {
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;

    if payloads.is_empty() {
        return Ok(0);
    }
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| FsError::Other {
        path: String::new(),
        message: e.to_string(),
    })?;
    sock.connect((host.as_str(), port)).map_err(|e| FsError::Other {
        path: String::new(),
        message: e.to_string(),
    })?;
    let slices: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
    let mut sent_total = 0usize;
    while sent_total < slices.len() {
        let n = aapl_io::net::batch_socket::send_batch_connected(
            sock.as_raw_fd(),
            &slices[sent_total..],
            0,
        )
        .map_err(|e| FsError::Other {
            path: String::new(),
            message: e.to_string(),
        })?;
        if n == 0 {
            break;
        }
        sent_total += n;
    }
    Ok(sent_total as u32)
}

// ---------------------------------------------------------------------------
// Wave 10-1: Image Perceptual Hashing & Visual Similarity Finder (ImageIO + pHash/dHash)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct ImageHashInfo {
    pub dhash_hex: String,
    pub phash_hex: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SimilarImageGroup {
    pub representative_path: String,
    pub member_paths: Vec<String>,
    pub max_distance: u32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SimilarImagesReport {
    pub scanned_images: u32,
    pub groups: Vec<SimilarImageGroup>,
}

/// Decodes any macOS ImageIO-supported image (JPEG/PNG/HEIC/WebP/TIFF/BMP/GIF)
/// into a compact `64x64` RGBA8 bitmap via `CoreGraphics` + `ImageIO` (zero third-party crates).
fn decode_image_rgba8_64(path: &Path) -> Option<(Vec<u8>, u32, u32)> {
    use std::ffi::{c_void, c_char};
    use std::os::unix::ffi::OsStrExt;

    type CFRef = *const c_void;
    const K_CF_URL_POSIX_PATH_STYLE: isize = 0;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    const K_CG_BITMAP_BYTE_ORDER_32_BIG: u32 = 4 << 12;

    // SAFETY: Standard public macOS CoreFoundation / CoreGraphics / ImageIO C APIs.
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: CFRef);
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: CFRef,
            buffer: *const u8,
            buf_len: isize,
            is_directory: u8,
        ) -> CFRef;
        fn CFDictionaryCreate(
            allocator: CFRef,
            keys: *const CFRef,
            values: *const CFRef,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFRef;
        fn CFNumberCreate(allocator: CFRef, the_type: isize, value_ptr: *const c_void) -> CFRef;
        static kCFBooleanTrue: CFRef;
        static kCFTypeDictionaryKeyCallBacks: c_char;
        static kCFTypeDictionaryValueCallBacks: c_char;
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageSourceCreateWithURL(url: CFRef, options: CFRef) -> CFRef;
        fn CGImageSourceCreateThumbnailAtIndex(source: CFRef, index: usize, options: CFRef) -> CFRef;
        fn CGImageSourceCreateImageAtIndex(source: CFRef, index: usize, options: CFRef) -> CFRef;
        static kCGImageSourceCreateThumbnailFromImageAlways: CFRef;
        static kCGImageSourceThumbnailMaxPixelSize: CFRef;
        static kCGImageSourceCreateThumbnailWithTransform: CFRef;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGImageGetWidth(image: CFRef) -> usize;
        fn CGImageGetHeight(image: CFRef) -> usize;
        fn CGColorSpaceCreateDeviceRGB() -> CFRef;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CFRef,
            bitmap_info: u32,
        ) -> CFRef;
        fn CGContextDrawImage(ctx: CFRef, rect: CGRect, image: CFRef);
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let _ = K_CF_URL_POSIX_PATH_STYLE;

    // SAFETY: Every CF object created is checked for null and released before returning.
    unsafe {
        let url = CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as isize,
            0,
        );
        if url.is_null() {
            return None;
        }
        let src = CGImageSourceCreateWithURL(url, std::ptr::null());
        CFRelease(url);
        if src.is_null() {
            return None;
        }

        let max_px: i32 = 128;
        let max_px_num = CFNumberCreate(std::ptr::null(), 3 /* kCFNumberSInt32Type */, (&raw const max_px).cast());
        let keys = [
            kCGImageSourceCreateThumbnailFromImageAlways,
            kCGImageSourceThumbnailMaxPixelSize,
            kCGImageSourceCreateThumbnailWithTransform,
        ];
        let vals = [kCFBooleanTrue, max_px_num, kCFBooleanTrue];
        let opts = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            3,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        );

        let mut img = CGImageSourceCreateThumbnailAtIndex(src, 0, opts);
        if img.is_null() {
            img = CGImageSourceCreateImageAtIndex(src, 0, std::ptr::null());
        }
        if !opts.is_null() {
            CFRelease(opts);
        }
        if !max_px_num.is_null() {
            CFRelease(max_px_num);
        }
        CFRelease(src);
        if img.is_null() {
            return None;
        }

        let w = CGImageGetWidth(img) as u32;
        let h = CGImageGetHeight(img) as u32;
        if w == 0 || h == 0 {
            CFRelease(img);
            return None;
        }

        let target = 64usize;
        let mut rgba = vec![0u8; target * target * 4];
        let cs = CGColorSpaceCreateDeviceRGB();
        if cs.is_null() {
            CFRelease(img);
            return None;
        }
        let ctx = CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            target,
            target,
            8,
            target * 4,
            cs,
            K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_BITMAP_BYTE_ORDER_32_BIG,
        );
        CFRelease(cs);
        if ctx.is_null() {
            CFRelease(img);
            return None;
        }
        CGContextDrawImage(
            ctx,
            CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize { width: target as f64, height: target as f64 },
            },
            img,
        );
        CFRelease(ctx);
        CFRelease(img);
        Some((rgba, w, h))
    }
}

/// Computes native perceptual hashes (`dHash` + DCT `pHash`) for an image file using
/// `ImageIO` thumbnail decode + `aapl_silicon::compute::phash`.
#[uniffi::export]
pub fn compute_image_perceptual_hash(path: String) -> Option<ImageHashInfo> {
    let p = Path::new(&path);
    let (rgba, width, height) = decode_image_rgba8_64(p)?;
    let dhash = aapl_silicon::compute::phash::dhash_rgba8(&rgba, 64, 64);
    let phash = aapl_silicon::compute::phash::phash_rgba8(&rgba, 64, 64);
    Some(ImageHashInfo {
        dhash_hex: format!("{dhash:016x}"),
        phash_hex: format!("{phash:016x}"),
        width,
        height,
    })
}

/// Scans `root` for visually similar images (by combined `dHash` / `pHash` Hamming distance)
/// using parallel `rayon` hashing and `ImageIO` thumbnail decoding.
#[uniffi::export]
pub fn find_similar_images(
    root: String,
    max_hamming_distance: u32,
    max_images: u32,
) -> Result<SimilarImagesReport, FsError> {
    use rayon::prelude::*;

    const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "heic", "heif", "webp", "tif", "tiff", "bmp", "gif"];
    let root_path = Path::new(&root);
    if !root_path.is_dir() {
        return Err(FsError::NotFound { path: root });
    }
    let cap = (max_images as usize).clamp(2, 5000);
    let threshold = max_hamming_distance.min(20);

    let mut candidates = Vec::new();
    let mut stack = vec![root_path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if candidates.len() >= cap {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
            if m.is_dir() {
                if !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                    stack.push(p);
                }
            } else if m.is_file()
                && let Some(ext) = p.extension().and_then(|e| e.to_str())
                && IMAGE_EXTS.contains(&ext.to_ascii_lowercase().as_str())
            {
                candidates.push(p);
                if candidates.len() >= cap {
                    break;
                }
            }
        }
    }

    let hashed: Vec<(String, u64, u64)> = candidates
        .par_iter()
        .filter_map(|p| {
            let (rgba, _, _) = decode_image_rgba8_64(p)?;
            let dh = aapl_silicon::compute::phash::dhash_rgba8(&rgba, 64, 64);
            let ph = aapl_silicon::compute::phash::phash_rgba8(&rgba, 64, 64);
            Some((p.display().to_string(), dh, ph))
        })
        .collect();

    let scanned_images = hashed.len() as u32;
    let mut visited = vec![false; hashed.len()];
    let mut groups = Vec::new();

    for i in 0..hashed.len() {
        if visited[i] {
            continue;
        }
        let mut members = vec![hashed[i].0.clone()];
        let mut max_d = 0u32;
        for j in (i + 1)..hashed.len() {
            if visited[j] {
                continue;
            }
            let dist_d = (hashed[i].1 ^ hashed[j].1).count_ones();
            let dist_p = (hashed[i].2 ^ hashed[j].2).count_ones();
            let dist = dist_d.min(dist_p);
            if dist <= threshold {
                visited[j] = true;
                members.push(hashed[j].0.clone());
                max_d = max_d.max(dist);
            }
        }
        if members.len() > 1 {
            visited[i] = true;
            groups.push(SimilarImageGroup {
                representative_path: members[0].clone(),
                member_paths: members,
                max_distance: max_d,
            });
        }
    }

    Ok(SimilarImagesReport { scanned_images, groups })
}

// ---------------------------------------------------------------------------
// Wave 10-2: ICC Color Profile Inspection (aapl_media::color_sync)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct IccProfileSummary {
    pub description: Option<String>,
    pub is_wide_gamut: bool,
    pub is_matrix_based: bool,
    pub is_pq_based: bool,
    pub is_hlg_based: bool,
    pub verify_ok: bool,
}

/// Inspects an `.icc` or `.icm` color profile file using native Apple `ColorSync.framework`.
#[uniffi::export]
pub fn inspect_icc_profile_file(path: String) -> Option<IccProfileSummary> {
    let p = Path::new(&path);
    let meta = std::fs::metadata(p).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > 32 * 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    let info = aapl_media::color_sync::inspect_icc_bytes(&bytes).ok()?;
    Some(IccProfileSummary {
        description: info.description,
        is_wide_gamut: info.is_wide_gamut,
        is_matrix_based: info.is_matrix_based,
        is_pq_based: info.is_pq_based,
        is_hlg_based: info.is_hlg_based,
        verify_ok: info.verify_ok,
    })
}

// ---------------------------------------------------------------------------
// Wave 10-3: APFS Sparse Hole Punching (F_PUNCHHOLE via trim_active_file)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct HolePunchReport {
    pub logical_bytes: u64,
    pub punched_holes: u32,
    pub reclaimed_bytes: u64,
}

/// Scans `path` for contiguous 64 KiB-aligned all-zero runs and punches APFS sparse holes
/// (`F_PUNCHHOLE`) in-place, reclaiming physical disk blocks without altering logical file content.
#[uniffi::export]
pub fn punch_sparse_zero_holes(path: String) -> Result<HolePunchReport, FsError> {
    use std::io::Read;
    use std::os::macos::fs::MetadataExt as _;

    const CHUNK: usize = 64 * 1024;
    let _nap_guard = aapl_darwin::sys::power::AppNapGuard::acquire_with_timeout(
        "RustyFiles APFS sparse hole punch",
        std::time::Duration::from_secs(600),
    )
    .ok();

    let p = Path::new(&path);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(p)
        .map_err(|e| FsError::from_io(p, e))?;
    let meta_before = file.metadata().map_err(|e| FsError::from_io(p, e))?;
    if !meta_before.is_file() {
        return Err(FsError::from_io(
            p,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"),
        ));
    }
    let logical_bytes = meta_before.len();
    let alloc_before = meta_before.st_blocks().saturating_mul(512);

    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    let mut zero_run_start: Option<u64> = None;
    let mut zero_run_len = 0u64;
    let mut punched_holes = 0u32;

    loop {
        let n = file.read(&mut buf).map_err(|e| FsError::from_io(p, e))?;
        if n == 0 {
            break;
        }
        let is_full_zero = n == CHUNK && buf.iter().all(|&b| b == 0);
        if is_full_zero {
            if zero_run_start.is_none() {
                zero_run_start = Some(offset);
            }
            zero_run_len = zero_run_len.saturating_add(n as u64);
        } else if let Some(start) = zero_run_start.take() {
            if aapl_io::storage::apfs::punch_hole(&file, start, zero_run_len).is_ok() {
                punched_holes = punched_holes.saturating_add(1);
            }
            zero_run_len = 0;
        }
        offset = offset.saturating_add(n as u64);
    }

    if let Some(start) = zero_run_start.take()
        && zero_run_len >= CHUNK as u64
        && aapl_io::storage::apfs::punch_hole(&file, start, zero_run_len).is_ok()
    {
        punched_holes = punched_holes.saturating_add(1);
    }

    let alloc_after = file
        .metadata()
        .map(|m| m.st_blocks().saturating_mul(512))
        .unwrap_or(alloc_before);
    let reclaimed_bytes = alloc_before.saturating_sub(alloc_after);

    Ok(HolePunchReport {
        logical_bytes,
        punched_holes,
        reclaimed_bytes,
    })
}

// ---------------------------------------------------------------------------
// Wave 10-4: Apple Silicon P/E-Core Topology & Gradient2 Adaptive Concurrency
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct SiliconTopologySummary {
    pub p_core_count: u32,
    pub e_core_count: u32,
    pub cache_line_bytes: u64,
    pub recommended_workers: u32,
    pub recommended_throttled_workers: u32,
    pub cluster_names: Vec<String>,
}

/// Probes live Apple Silicon P-core / E-core cluster topology via `aapl_sched::topology`.
#[uniffi::export]
pub fn sample_silicon_topology() -> SiliconTopologySummary {
    let topo = aapl_sched::topology::SiliconTopology::detect();
    SiliconTopologySummary {
        p_core_count: topo.p_core_count,
        e_core_count: topo.e_core_count,
        cache_line_bytes: topo.cache_line_bytes,
        recommended_workers: topo.recommended_workers(false) as u32,
        recommended_throttled_workers: topo.recommended_workers(true) as u32,
        cluster_names: topo.cluster_names,
    }
}

/// Latency-driven adaptive concurrency controller backed by `aapl_sched::adaptive_limit::Gradient2Limit`
/// for smooth thumbnailing, indexing, and network-volume I/O throttling.
#[derive(uniffi::Object)]
pub struct AdaptiveConcurrencyLimiter {
    inner: std::sync::Mutex<aapl_sched::adaptive_limit::Gradient2Limit>,
}

#[uniffi::export]
impl AdaptiveConcurrencyLimiter {
    #[uniffi::constructor]
    pub fn new(initial: u32, min_limit: u32, max_limit: u32) -> Self {
        let cfg = aapl_sched::adaptive_limit::Gradient2Config {
            initial_limit: initial.max(1) as usize,
            min_limit: min_limit.max(1) as usize,
            max_limit: max_limit.max(min_limit.max(1)) as usize,
            ..Default::default()
        };
        Self {
            inner: std::sync::Mutex::new(aapl_sched::adaptive_limit::Gradient2Limit::new(cfg)),
        }
    }

    pub fn current_limit(&self) -> u32 {
        self.inner.lock().map(|g| g.limit() as u32).unwrap_or(1)
    }

    pub fn record_sample(&self, rtt_us: u64, inflight: u32) -> u32 {
        self.inner
            .lock()
            .map(|mut g| g.on_sample(rtt_us.saturating_mul(1000), inflight as usize) as u32)
            .unwrap_or(1)
    }

    pub fn short_rtt_us(&self) -> f64 {
        self.inner.lock().map(|g| g.short_rtt_ns() / 1000.0).unwrap_or(0.0)
    }
}

// ---------------------------------------------------------------------------
// Apple Silicon IOPort topology & hotplug (aapl_darwin::sys::ioport)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct IoPortSummary {
    pub entry_id: u64,
    pub name: String,
    pub port_number: Option<i64>,
    pub port_type_description: Option<String>,
    pub connection_active: bool,
    pub transports_supported: Vec<String>,
    pub transports_active: Vec<String>,
}

/// Enumerates Apple Silicon `IOPort` entries (Thunderbolt / USB4 / SD / HDMI)
/// with active connection state and negotiated transports (L0, zero root).
#[uniffi::export]
pub fn sample_ioports() -> Vec<IoPortSummary> {
    aapl_darwin::sys::ioport::inspect_ioports()
        .unwrap_or_default()
        .into_iter()
        .map(|p| IoPortSummary {
            entry_id: p.entry_id,
            name: p.name,
            port_number: p.port_number,
            port_type_description: p.port_type_description,
            connection_active: p.connection_active.unwrap_or(false),
            transports_supported: p.transports_supported,
            transports_active: p.transports_active,
        })
        .collect()
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct IoPortHotplugEvent {
    pub is_matched: bool,
    pub io_class: String,
    pub entry_id: u64,
    pub name: String,
}

/// Zero-polling IOKit hotplug monitor backed by `aapl_darwin::sys::ioport::IoServiceHotplugMonitor`.
#[derive(uniffi::Object)]
pub struct IoPortHotplugWatcher {
    _monitor: std::sync::Mutex<aapl_darwin::sys::ioport::IoServiceHotplugMonitor>,
    events: std::sync::Arc<std::sync::Mutex<Vec<IoPortHotplugEvent>>>,
}

#[uniffi::export]
impl IoPortHotplugWatcher {
    #[uniffi::constructor]
    pub fn start(io_class: String) -> Result<Self, FsError> {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&events);
        let monitor = aapl_darwin::sys::ioport::IoServiceHotplugMonitor::start(
            &io_class,
            aapl_darwin::sys::ioport::InitialDrainPolicy::SilentArm,
            move |ev| {
                if let Ok(mut guard) = sink.lock() {
                    if guard.len() >= 256 {
                        guard.remove(0);
                    }
                    guard.push(IoPortHotplugEvent {
                        is_matched: matches!(
                            ev.kind,
                            aapl_darwin::sys::ioport::HotplugEventKind::Matched
                        ),
                        io_class: ev.io_class,
                        entry_id: ev.entry_id,
                        name: ev.name,
                    });
                }
            },
        )
        .map_err(|e| FsError::Other {
            path: io_class,
            message: e.to_string(),
        })?;
        Ok(Self {
            _monitor: std::sync::Mutex::new(monitor),
            events,
        })
    }

    pub fn drain_events(&self) -> Vec<IoPortHotplugEvent> {
        self.events
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// CoreFoundation Unicode normalization & ICU script transforms
// (aapl_silicon::compute::unicode)
// ---------------------------------------------------------------------------

/// Normalizes a macOS NFD filename or text to canonical NFC.
#[uniffi::export]
pub fn normalize_filename_nfc(text: String) -> String {
    aapl_silicon::compute::unicode::normalize_nfc(&text)
}

/// Normalizes search text via NFKC + Traditional-to-Simplified Chinese canonicalization
/// so NFD/NFC, fullwidth/halfwidth, and Traditional/Simplified queries match uniformly.
#[uniffi::export]
pub fn normalize_search_text(text: String) -> String {
    let nfkc = aapl_silicon::compute::unicode::normalize_nfkc(&text);
    aapl_silicon::compute::unicode::traditional_to_simplified(&nfkc)
}

/// Transliterates arbitrary Unicode text to ASCII Latin via Apple ICU.
#[uniffi::export]
pub fn transliterate_to_ascii_latin(text: String) -> String {
    aapl_silicon::compute::unicode::to_ascii_latin(&text)
}

/// Inserts spaces at CJK <-> Latin/Digit boundaries after NFKC normalization
/// to improve FTS5 recall on mixed-script filenames and OCR snippets.
#[uniffi::export]
pub fn segment_cjk_latin_text(text: String) -> String {
    aapl_silicon::compute::unicode::segment_mixed_script(&text)
}

// ---------------------------------------------------------------------------
// Native ImageIO + Accelerate/vImage inspection, histogram & optimization
// (aapl_silicon::compute::image_opt)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum NativeImageFormat {
    Auto,
    Jpeg,
    Png,
    Webp,
}

impl NativeImageFormat {
    fn to_aapl(self) -> aapl_silicon::compute::image_opt::ImageFormat {
        match self {
            Self::Auto => aapl_silicon::compute::image_opt::ImageFormat::Auto,
            Self::Jpeg => aapl_silicon::compute::image_opt::ImageFormat::Jpeg,
            Self::Png => aapl_silicon::compute::image_opt::ImageFormat::Png,
            Self::Webp => aapl_silicon::compute::image_opt::ImageFormat::Webp,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct NativeImageAnalysis {
    pub width: u32,
    pub height: u32,
    pub has_alpha: bool,
    pub uti: Option<String>,
    pub file_bytes: u64,
    pub mean_luma: Option<f64>,
    pub dark_ratio_pct: Option<f64>,
    pub bright_ratio_pct: Option<f64>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct NativeImageOptimizeResult {
    pub output_path: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub original_width: u32,
    pub original_height: u32,
    pub original_bytes: u64,
    pub output_bytes: u64,
}

/// Inspects an image file via native `ImageIO` + `Accelerate/vImage` SIMD histogram.
/// Files larger than 64 MiB skip full RGBA8 histogram decode to stay fast.
#[uniffi::export]
pub fn inspect_image_native(path: String) -> Option<NativeImageAnalysis> {
    const MAX_HISTOGRAM_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_HISTOGRAM_PIXELS: u64 = 24_000_000;

    let file_bytes = std::fs::metadata(&path).ok()?.len();
    if file_bytes == 0 || file_bytes > MAX_HISTOGRAM_BYTES {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let meta = aapl_silicon::compute::image_opt::inspect_image(&bytes)?;

    let mut mean_luma = None;
    let mut dark_ratio_pct = None;
    let mut bright_ratio_pct = None;

    let pixels = u64::from(meta.width).saturating_mul(u64::from(meta.height));
    if pixels > 0
        && pixels <= MAX_HISTOGRAM_PIXELS
        && let Some((rgba, w, h)) = aapl_silicon::compute::image_opt::decode_rgba8(&bytes)
        && let Ok(hist) = aapl_silicon::compute::image_opt::compute_rgba8_histogram(&rgba, w, h)
    {
        let total = (w as f64) * (h as f64);
        if total > 0.0 {
            // Rec.709 weighted mean from per-channel 256-bin histograms
            let channel_mean = |bins: &[u64; 256]| -> f64 {
                let sum: f64 = bins
                    .iter()
                    .enumerate()
                    .map(|(i, &c)| (i as f64) * (c as f64))
                    .sum();
                sum / total
            };
            let r_mean = channel_mean(&hist[0]);
            let g_mean = channel_mean(&hist[1]);
            let b_mean = channel_mean(&hist[2]);
            mean_luma = Some(0.2126 * r_mean + 0.7152 * g_mean + 0.0722 * b_mean);

            // Approximate shadow (<32) and highlight (>223) share using green (luma proxy)
            let dark: u64 = hist[1][..32].iter().sum();
            let bright: u64 = hist[1][224..].iter().sum();
            dark_ratio_pct = Some((dark as f64 / total) * 100.0);
            bright_ratio_pct = Some((bright as f64 / total) * 100.0);
        }
    }

    Some(NativeImageAnalysis {
        width: meta.width,
        height: meta.height,
        has_alpha: meta.has_alpha,
        uti: meta.uti,
        file_bytes,
        mean_luma,
        dark_ratio_pct,
        bright_ratio_pct,
    })
}

/// Downscales and re-encodes an image file using native `ImageIO` + `CoreGraphics`
/// (`aapl_silicon::compute::image_opt::optimize_image`).
#[uniffi::export]
pub fn optimize_image_file_native(
    src: String,
    dst: String,
    max_edge: u32,
    quality: f32,
    format: NativeImageFormat,
) -> Result<NativeImageOptimizeResult, FsError> {
    let bytes = std::fs::read(&src).map_err(|e| FsError::Other {
        path: src.clone(),
        message: e.to_string(),
    })?;
    let original_bytes = bytes.len() as u64;
    let opts = aapl_silicon::compute::image_opt::ImageOptimizeOptions {
        max_edge: max_edge.max(16),
        quality: quality.clamp(0.1, 1.0),
        output_format: format.to_aapl(),
    };
    let optimized = aapl_silicon::compute::image_opt::optimize_image(&bytes, opts).ok_or_else(
        || FsError::Other {
            path: src.clone(),
            message: "native image optimization failed".to_string(),
        },
    )?;
    let output_bytes = optimized.bytes.len() as u64;
    std::fs::write(&dst, &optimized.bytes).map_err(|e| FsError::Other {
        path: dst.clone(),
        message: e.to_string(),
    })?;
    Ok(NativeImageOptimizeResult {
        output_path: dst,
        mime_type: optimized.mime_type,
        width: optimized.width,
        height: optimized.height,
        original_width: optimized.original_width,
        original_height: optimized.original_height,
        original_bytes,
        output_bytes,
    })
}

// ---------------------------------------------------------------------------
// Zero-blocking Network.framework Bonjour LAN discovery
// (aapl_io::net::group_browser)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct BonjourServiceInfo {
    pub name: String,
    pub service_type: String,
    pub domain: String,
}

/// Persistent zero-blocking Bonjour service browser (`nw_browser_t`) for LAN
/// SMB/SFTP/Nearby discovery without polling.
#[derive(uniffi::Object)]
pub struct BonjourLanBrowser {
    inner: aapl_io::net::group_browser::BonjourBrowser,
}

#[uniffi::export]
impl BonjourLanBrowser {
    #[uniffi::constructor]
    pub fn start(service_type: String, domain: Option<String>) -> Result<Self, FsError> {
        let inner = aapl_io::net::group_browser::BonjourBrowser::start(
            &service_type,
            domain.as_deref(),
        )
        .map_err(|e| FsError::Other {
            path: service_type,
            message: e.to_string(),
        })?;
        Ok(Self { inner })
    }

    pub fn state(&self) -> String {
        format!("{:?}", self.inner.state())
    }

    pub fn snapshot(&self) -> Vec<BonjourServiceInfo> {
        self.inner
            .snapshot()
            .into_iter()
            .map(|s| BonjourServiceInfo {
                name: s.name,
                service_type: s.service_type,
                domain: s.domain,
            })
            .collect()
    }

    pub fn cancel(&self) {
        self.inner.cancel();
    }
}

/// One-shot LAN Bonjour discovery for a given service type (e.g. `"_smb._tcp"`),
/// waiting up to `wait_ms` (clamped to 50..=3000 ms) before returning the snapshot.
#[uniffi::export]
pub fn discover_lan_services(service_type: String, wait_ms: u32) -> Vec<BonjourServiceInfo> {
    let Ok(browser) =
        aapl_io::net::group_browser::BonjourBrowser::start(&service_type, Some("local."))
    else {
        return Vec::new();
    };
    let clamped = wait_ms.clamp(50, 3000);
    std::thread::sleep(std::time::Duration::from_millis(u64::from(clamped)));
    let services = browser
        .snapshot()
        .into_iter()
        .map(|s| BonjourServiceInfo {
            name: s.name,
            service_type: s.service_type,
            domain: s.domain,
        })
        .collect();
    browser.cancel();
    services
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
        for algo in [AppleCompression::Lzfse, AppleCompression::Lz4, AppleCompression::Brotli] {
            let enc = d.join(format!("out.{algo:?}"));
            let dec = d.join(format!("dec.{algo:?}"));
            let written = compress_file_native(src.display().to_string(), enc.display().to_string(), algo).unwrap();
            assert!(written > 0 && (written as usize) < raw.len());
            let restored = decompress_file_native(enc.display().to_string(), dec.display().to_string(), algo).unwrap();
            assert_eq!(restored as usize, raw.len());
            assert_eq!(std::fs::read(&dec).unwrap(), raw);
        }
        for algo in [
            AppleCompression::Lzraven,
            AppleCompression::Lzbitmap,
            AppleCompression::Lz4Raw,
            AppleCompression::Brotli,
        ] {
            let compressed = compress_bytes_native(raw.clone(), algo).unwrap();
            assert!(compressed.len() < raw.len());
            let restored = decompress_bytes_native(compressed, raw.len() as u64, algo).unwrap();
            assert_eq!(restored, raw);
        }
        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn deeg5_6_7_vfs_apfs_vm_zone_and_qos_integration() {
        let d = scratch("deeg567");
        // 1. O_RESOLVE_BENEATH | O_NOFOLLOW_ANY + F_BARRIERFSYNC + F_PREALLOCATE
        let payload = b"rustyfiles deeg5..7 verification payload\n".repeat(2048);
        safe_write_file_beneath(d.display().to_string(), "safe.txt".into(), payload.clone()).unwrap();
        assert_eq!(std::fs::read(d.join("safe.txt")).unwrap(), payload);
        assert!(safe_write_file_beneath(d.display().to_string(), "../escape.txt".into(), b"x".to_vec()).is_err());

        // 2. fclonefileat + F_PREALLOCATE + F_BARRIERFSYNC + IOPOL_VFS_NOCACHE_WRITE_FS_BLKSIZE
        clone_file_at_beneath(
            d.join("safe.txt").display().to_string(),
            d.display().to_string(),
            "cloned.txt".into(),
        )
        .unwrap();
        assert_eq!(std::fs::read(d.join("cloned.txt")).unwrap(), payload);
        let pre = d.join("prealloc.bin");
        assert!(preallocate_file_contiguous(pre.display().to_string(), 128 * 1024).unwrap() >= 128 * 1024);
        barrier_fsync_file(pre.display().to_string()).unwrap();
        assert!(enable_nocache_write_blksize());

        // 3. MAP_RESILIENT_MEDIA + F_RDADVISEV_NOAGE via inspect_text_file_neon & fast_crc32c_file
        let stats = inspect_text_file_neon(d.join("safe.txt").display().to_string(), 1024 * 1024).unwrap();
        assert_eq!(stats.bytes_scanned, payload.len() as u64);
        assert!(!stats.is_likely_binary);
        let crc1 = fast_crc32c_file(d.join("safe.txt").display().to_string()).unwrap();
        let crc2 = fast_crc32c_file(d.join("cloned.txt").display().to_string()).unwrap();
        assert_eq!(crc1, crc2);

        // 4. IsolatedMallocZone + malloc_zone_pressure_relief + VM_PURGABLE_ORDERING_OBSOLETE / DEBUG_FAULT
        let zone = aapl_darwin::mem::isolated_zone::IsolatedMallocZone::new("rf-mac-batch-test", 64 * 1024).unwrap();
        let slice = zone.alloc_zeroed(4096).unwrap();
        assert_eq!(slice.len(), 4096);
        drop(slice);
        drop(zone);
        let _ = relieve_memory_pressure(0);

        let mut pbuf = aapl_darwin::mem::purgeable::PurgeableBuffer::from_bytes(&vec![0xAAu8; 16 * 1024]).unwrap();
        pbuf.mark_obsolete().unwrap();
        #[cfg(debug_assertions)]
        let _ = pbuf.mark_volatile_with_debug(
            aapl_darwin::mem::purgeable::VolatilePolicy::OBSOLETE,
            aapl_darwin::mem::purgeable::PurgeableDebugMode::Fault,
        );

        // 5. ScopedDarwinBackground + kqueue(EVFILT_FS) watcher
        let _bg = aapl_darwin::sys::task_policy::ScopedDarwinBackground::enter(
            aapl_darwin::sys::task_policy::DarwinPriorityScope::CurrentThread,
        )
        .unwrap();
        struct NoopFs;
        impl FsWatchListener for NoopFs {
            fn on_fs_event(&self, _m: bool, _u: bool, _l: bool) {}
        }
        let fs_w = FsEventWatcher::start(Arc::new(NoopFs)).unwrap();
        drop(fs_w);

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn volume_io_profile_classification_and_budgets() {
        assert_eq!(
            VolumeIoProfile::classify(false, Some("Solid State"), Some("PCI-Express")),
            VolumeIoProfile::Network
        );
        assert_eq!(
            VolumeIoProfile::classify(true, Some("Rotational"), Some("SATA")),
            VolumeIoProfile::Rotational
        );
        assert_eq!(
            VolumeIoProfile::classify(true, Some("Rotational"), Some("USB")),
            VolumeIoProfile::Rotational
        );
        assert_eq!(
            VolumeIoProfile::classify(true, Some("Solid State"), Some("USB")),
            VolumeIoProfile::SolidState
        );
        assert_eq!(
            VolumeIoProfile::classify(true, None, Some("USB")),
            VolumeIoProfile::RemovableSlow
        );
        assert_eq!(
            VolumeIoProfile::classify(true, None, Some("Secure Digital")),
            VolumeIoProfile::RemovableSlow
        );
        assert_eq!(
            VolumeIoProfile::classify(true, None, Some("Virtual Interface")),
            VolumeIoProfile::SolidState
        );

        // Rotational HDD stays single-threaded and skips F_RDADVISE prefetch.
        let hdd = VolumeIoProfile::Rotational;
        assert!(hdd.is_rotational());
        assert!(hdd.is_slow());
        assert_eq!(hdd.diskusage_threads(), 1);
        assert_eq!(hdd.search_threads(), 1);
        assert_eq!(hdd.folder_size_threads(), 1);
        assert_eq!(hdd.folder_size_slots(), 1);
        assert!(!hdd.allow_prefetch());
        assert_eq!(hdd.thumbnail_budget().max_concurrent_decodes, 1);
        assert!(hdd.thumbnail_budget().prefer_embedded_only);
        assert!(!hdd.thumbnail_budget().allow_video_scrub);

        // Network share caps walks to 4 threads (hides RTT without flooding SMB) and skips prefetch.
        let net = VolumeIoProfile::Network;
        assert!(!net.is_rotational());
        assert!(net.is_slow());
        assert_eq!(net.diskusage_threads(), 4);
        assert_eq!(net.search_threads(), 4);
        assert_eq!(net.folder_size_threads(), 4);
        assert!(!net.allow_prefetch());
        assert_eq!(net.thumbnail_budget().max_concurrent_decodes, 2);
        assert!(net.thumbnail_budget().prefer_embedded_only);
        assert!(!net.thumbnail_budget().allow_video_scrub);

        // Local SSD keeps full concurrency and viewport prefetch.
        let ssd = VolumeIoProfile::SolidState;
        assert!(!ssd.is_rotational());
        assert!(!ssd.is_slow());
        assert_eq!(ssd.diskusage_threads(), 12);
        assert_eq!(ssd.search_threads(), 8);
        assert_eq!(ssd.folder_size_threads(), 2);
        assert_eq!(ssd.folder_size_slots(), 2);
        assert!(ssd.allow_prefetch());
        assert_eq!(ssd.thumbnail_budget().max_concurrent_decodes, 8);
        assert!(!ssd.thumbnail_budget().prefer_embedded_only);
        assert!(ssd.thumbnail_budget().allow_video_scrub);
    }

    #[test]
    fn probe_live_root_and_tmp_volumes() {
        let root_profile = volume_io_profile(Path::new("/"));
        assert_eq!(root_profile, volume_io_profile(Path::new("/")));
        let tmp_vol = probe_volume(std::env::temp_dir().display().to_string()).unwrap();
        assert!(tmp_vol.is_local);
        assert_eq!(tmp_vol.is_rotational, volume_io_profile(&std::env::temp_dir()).is_rotational());
        assert_eq!(tmp_vol.is_slow_volume, volume_io_profile(&std::env::temp_dir()).is_slow());
    }

    #[test]
    fn wave5_nvme_smart_apfs_dedup_sendfile_and_ocr_fts() {
        // 1. NVMe SMART & APFS topology (live IOKit, non-root)
        let nvme = sample_nvme_health();
        assert!(!nvme.is_empty(), "expected at least one NVMe drive on Apple Silicon");
        let topo = sample_apfs_topology_summary().unwrap();
        assert!(topo.container_count >= 1 && topo.volume_count >= 1);

        // 2. APFS CoW Clone deduplication
        let d = scratch("apfs-dedup");
        let payload = vec![0x5Au8; 64 * 1024];
        let f1 = d.join("orig.bin");
        let f2 = d.join("copy.bin");
        std::fs::write(&f1, &payload).unwrap();
        std::fs::write(&f2, &payload).unwrap();
        assert!(!files_share_apfs_extents(f1.display().to_string(), f2.display().to_string()));
        let report = deduplicate_apfs_clones(d.display().to_string(), 4096).unwrap();
        assert_eq!(report.duplicate_groups, 1);
        assert_eq!(report.cloned_files, 1);
        assert_eq!(report.bytes_saved, payload.len() as u64);
        assert!(files_share_apfs_extents(f1.display().to_string(), f2.display().to_string()));
        assert_eq!(std::fs::read(&f2).unwrap(), payload);
        // Second pass sees them as already shared clones.
        let report2 = deduplicate_apfs_clones(d.display().to_string(), 4096).unwrap();
        assert_eq!(report2.cloned_files, 0);
        assert_eq!(report2.already_shared_clones, 1);

        // 3. Network.framework path evaluation + zero-copy sendfile(2) over loopback TCP
        let path_info = evaluate_peer_network_path("127.0.0.1".into(), 80);
        assert!(path_info.is_some());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let receiver = std::thread::spawn(move || {
            use std::io::Read;
            let (mut sock, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            sock.read_to_end(&mut got).unwrap();
            got
        });
        let sent = sendfile_to_peer_tcp(f1.display().to_string(), "127.0.0.1".into(), port, 0, 0).unwrap();
        assert_eq!(sent, payload.len() as u64);
        assert_eq!(receiver.join().unwrap(), payload);

        // 4. SQLite FTS5 OCR index upsert & scoped search
        let img = d.join("receipt_screenshot.png");
        std::fs::write(&img, b"fake").unwrap();
        assert!(ocr_index_upsert(img.display().to_string(), "Apple Silicon M4 Max Invoice 987654".into()));
        let hits = ocr_index_search("987654".into(), Some(d.display().to_string()), 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, img.display().to_string());

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn wave6_decmpfs_watermark_snapshots_cdc_and_signpost() {
        let d = scratch("wave6");

        // 1. In-place APFS transparent LZFSE compression (decmpfs)
        let log_file = d.join("repetitive.log");
        let content = b"2027-01-01 INFO rustyfiles apfs decmpfs transparent compression test\n".repeat(400);
        std::fs::write(&log_file, &content).unwrap();
        let res = compress_file_transparent_apfs(log_file.display().to_string()).unwrap();
        assert_eq!(res.uncompressed_bytes, content.len() as u64);
        assert!(res.transparently_compressed);
        assert!(res.stored_bytes < res.uncompressed_bytes);
        // XNU transparently decompresses on standard read.
        assert_eq!(std::fs::read(&log_file).unwrap(), content);

        // 2. Volume disk watermark & APFS snapshot listing
        let wm = query_volume_disk_watermark(d.display().to_string()).unwrap();
        assert!(wm.total_bytes > 0);
        let _snaps = list_volume_apfs_snapshots("/".into());

        // 3. CDC incremental delta comparison
        let a = d.join("v1.bin");
        let b = d.join("v2.bin");
        let mut buf: Vec<u8> = (0..(256 * 1024u32)).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
        std::fs::write(&a, &buf).unwrap();
        buf[100..200].fill(0xEE);
        std::fs::write(&b, &buf).unwrap();
        let delta = compare_files_cdc_delta(a.display().to_string(), b.display().to_string()).unwrap();
        assert_eq!(delta.old_size, buf.len() as u64);
        assert_eq!(delta.new_size, buf.len() as u64);
        assert!(delta.reused_bytes > 0 && delta.changed_bytes > 0 && delta.changed_pct < 100.0);

        // 4. Low-latency policy & os_signpost span
        let _ = enable_low_latency_ui_process();
        let _span = signpost_log().begin_interval("wave6_test");

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn wave7_plist_checksums_extents_and_thermal() {
        let d = scratch("wave7");

        // 1. Plist XML <-> Binary roundtrip
        let plist = d.join("sample.plist");
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>App</key><string>rustyfiles</string></dict></plist>\n";
        std::fs::write(&plist, xml).unwrap();
        assert_eq!(inspect_plist_format(plist.display().to_string()).as_deref(), Some("XML"));
        assert_eq!(convert_plist_file(plist.display().to_string(), false).unwrap(), "Binary");
        assert_eq!(inspect_plist_format(plist.display().to_string()).as_deref(), Some("Binary"));
        assert_eq!(convert_plist_file(plist.display().to_string(), true).unwrap(), "XML");

        // 2. Single-pass hardware SHA-256 + NEON CRC32C
        let blob = d.join("data.bin");
        std::fs::write(&blob, b"abc").unwrap();
        let cksum = compute_file_checksums(blob.display().to_string()).unwrap();
        assert_eq!(
            cksum.sha256_hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(cksum.crc32c_hex, "364b3fb7");
        assert_eq!(cksum.bytes_hashed, 3);

        // 3. APFS extent & DocGen anatomy
        let big = d.join("extents.bin");
        std::fs::write(&big, vec![0x42u8; 64 * 1024]).unwrap();
        let ext = inspect_apfs_extents(big.display().to_string()).unwrap();
        assert!(ext.extent_count >= 1);
        assert!(ext.file_id > 0);

        // 4. Apple Silicon thermal / GPU telemetry
        let thermal = sample_silicon_thermal();
        assert!(thermal.gpu_model.is_some() || thermal.max_temp_c.is_some());

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn wave8_appnap_security_biometry_blockstats_power_and_nlp() {
        let d = scratch("wave8");

        // 1. App Nap / Idle Sleep guard acquire & drop
        let guard = AppNapActivityGuard::acquire("rf-mac wave8 test".into(), 30);
        assert!(guard.is_active());
        drop(guard);

        // 2. Quarantine inspect & clear + atomic UF_IMMUTABLE toggle
        let f = d.join("download.txt");
        std::fs::write(&f, b"Hello from https://example.com and team@apple.com on 2027-01-01.\n").unwrap();
        set_xattr_utf8(
            f.display().to_string(),
            "com.apple.quarantine".into(),
            "0081;6955a100;Safari;11111111-2222-3333-4444-555555555555".into(),
        )
        .unwrap();

        let sec = inspect_file_security(f.display().to_string()).unwrap();
        assert!(sec.is_quarantined);
        assert_eq!(sec.quarantine_agent.as_deref(), Some("Safari"));
        assert!(sec.quarantine_timestamp_secs.is_some());
        assert!(!sec.is_immutable);

        let cleared = clear_quarantine_flag(f.display().to_string(), false).unwrap();
        assert_eq!(cleared, 1);
        let sec2 = inspect_file_security(f.display().to_string()).unwrap();
        assert!(!sec2.is_quarantined);

        set_file_immutable(f.display().to_string(), true).unwrap();
        assert!(inspect_file_security(f.display().to_string()).unwrap().is_immutable);
        set_file_immutable(f.display().to_string(), false).unwrap();
        assert!(!inspect_file_security(f.display().to_string()).unwrap().is_immutable);

        // 3. Biometry status probe (non-interactive)
        let bio = probe_biometry_status();
        assert!(!bio.biometry_kind.is_empty());

        // 4. Physical block storage I/O stats & battery telemetry
        let blk = sample_block_storage_summary();
        assert!(blk.is_some_and(|b| b.driver_count >= 1));
        let _bat = sample_power_battery();

        // 5. Offline NaturalLanguage + NSDataDetector text intelligence
        let intel = analyze_text_file_intelligence(f.display().to_string(), 8192).unwrap();
        assert!(intel.url_count >= 1 || intel.email_count >= 1);
        assert!(!intel.sample_links.is_empty());

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn wave9_network_probe_wlan_env_qos_and_batch() {
        use std::net::{TcpListener, UdpSocket};
        use std::os::fd::AsRawFd;

        // 1. Remote host pre-flight probe against loopback TCP listener
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_thread = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let probe = probe_remote_host("127.0.0.1".into(), port, 1000);
        accept_thread.join().unwrap();
        assert_eq!(probe.resolved_ip.as_deref(), Some("127.0.0.1"));
        assert!(probe.tcp_reachable);
        assert!(probe.tcp_rtt_ms.is_some());

        // 2. Wi-Fi telemetry & XNU interface counters
        let _wlan = sample_wlan_telemetry();
        let ifaces = sample_network_interfaces();
        assert!(!ifaces.is_empty());

        // 3. VPN / Proxy / DHCP network environment summary
        let env = sample_network_environment(Some("https://example.com".into()));
        assert!(env.resolved_proxy.is_some());

        // 4. XNU net_qos_guideline + sendmsg_x / recvmsg_x batch UDP roundtrip
        let _bg = recommend_background_transfer_qos(64 * 1024 * 1024, true);
        let recv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        recv_sock.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
        let udp_port = recv_sock.local_addr().unwrap().port();
        let sent = send_udp_batch_xnu(
            "127.0.0.1".into(),
            udp_port,
            vec![b"ping-1".to_vec(), b"ping-2".to_vec(), b"ping-3".to_vec()],
        )
        .unwrap();
        assert_eq!(sent, 3);
        let mut b0 = [0u8; 32];
        let mut b1 = [0u8; 32];
        let mut b2 = [0u8; 32];
        let mut slots: [&mut [u8]; 3] = [&mut b0, &mut b1, &mut b2];
        let lens = aapl_io::net::batch_socket::recv_batch(recv_sock.as_raw_fd(), &mut slots, 0).unwrap();
        assert!(!lens.is_empty());
        assert!(b0[..lens[0]].starts_with(b"ping-"));
    }

    #[test]
    fn wave10_phash_icc_hole_punch_and_sched() {
        let d = scratch("wave10");

        // 1. ICC ColorSync profile inspection using system Display P3 profile bytes
        let icc_bytes = aapl_media::color_sync::system_profile_icc_bytes(
            aapl_media::color_sync::ColorSpacePreset::DisplayP3,
        )
        .unwrap();
        let icc_path = d.join("display_p3.icc");
        std::fs::write(&icc_path, &icc_bytes).unwrap();
        let icc = inspect_icc_profile_file(icc_path.display().to_string()).unwrap();
        assert!(icc.is_wide_gamut);
        assert!(icc.verify_ok);

        // 2. APFS Sparse Hole Punching (F_PUNCHHOLE)
        let sparse = d.join("disk.img");
        let mut blob = vec![0u8; 512 * 1024];
        blob[0..4096].fill(0xAB);
        blob[512 * 1024 - 4096..].fill(0xCD);
        std::fs::write(&sparse, &blob).unwrap();
        let punch = punch_sparse_zero_holes(sparse.display().to_string()).unwrap();
        assert_eq!(punch.logical_bytes, 512 * 1024);
        assert!(punch.punched_holes >= 1);
        // Logical contents must remain byte-for-byte identical.
        assert_eq!(std::fs::read(&sparse).unwrap(), blob);

        // 3. Apple Silicon topology & Gradient2 adaptive concurrency limiter
        let topo = sample_silicon_topology();
        assert!(topo.p_core_count + topo.e_core_count >= 1);
        assert!(topo.recommended_workers >= 1);
        let lim = AdaptiveConcurrencyLimiter::new(8, 2, 32);
        assert_eq!(lim.current_limit(), 8);
        let after_fast = lim.record_sample(500, 6);
        assert!((2..=32).contains(&after_fast));

        // 4. Image perceptual hash & similar image detection (two minimal 1x1 BMPs)
        // 58-byte valid 1x1 24-bit BMP
        let bmp: [u8; 58] = [
            0x42, 0x4D, 0x3A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x36, 0x00, 0x00, 0x00,
            0x28, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x13, 0x0B, 0x00, 0x00,
            0x13, 0x0B, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x80,
            0xFF, 0x00,
        ];
        let img1 = d.join("a.bmp");
        let img2 = d.join("b.bmp");
        std::fs::write(&img1, bmp).unwrap();
        std::fs::write(&img2, bmp).unwrap();
        let h1 = compute_image_perceptual_hash(img1.display().to_string()).unwrap();
        assert_eq!(h1.width, 1);
        assert_eq!(h1.dhash_hex.len(), 16);
        let sim = find_similar_images(d.display().to_string(), 6, 100).unwrap();
        assert_eq!(sim.scanned_images, 2);
        assert_eq!(sim.groups.len(), 1);
        assert_eq!(sim.groups[0].member_paths.len(), 2);

        let _ = remove_path_slim(d.display().to_string());
    }

    #[test]
    fn ioport_unicode_image_opt_and_bonjour_smoke() {
        let d = scratch("wave-new");

        // 1. Apple Silicon IOPort topology & hotplug monitor
        let ports = sample_ioports();
        assert!(!ports.is_empty(), "expected at least one Apple Silicon IOPort");
        let watcher = IoPortHotplugWatcher::start("IOPort".to_string()).unwrap();
        let _ = watcher.drain_events();
        drop(watcher);

        // 2. CoreFoundation Unicode normalization & ICU script transforms
        assert_eq!(normalize_filename_nfc("Cafe\u{0301}".to_string()), "Café");
        assert_eq!(normalize_search_text("檔案".to_string()), "档案");
        assert_eq!(segment_cjk_latin_text("APFS壓縮".to_string()), "APFS 壓縮");
        assert!(!transliterate_to_ascii_latin("東京".to_string()).is_empty());

        // 3. Native ImageIO + vImage inspection & optimization (valid 1x1 24-bit BMP)
        let bmp: [u8; 58] = [
            0x42, 0x4D, 0x3A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x36, 0x00, 0x00, 0x00,
            0x28, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x13, 0x0B, 0x00, 0x00,
            0x13, 0x0B, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x80,
            0xFF, 0x00,
        ];
        let src = d.join("sample.bmp");
        let dst = d.join("sample_opt.jpg");
        std::fs::write(&src, bmp).unwrap();
        let analysis = inspect_image_native(src.display().to_string()).unwrap();
        assert_eq!(analysis.width, 1);
        assert_eq!(analysis.height, 1);
        assert!(analysis.mean_luma.is_some());
        let opt = optimize_image_file_native(
            src.display().to_string(),
            dst.display().to_string(),
            512,
            0.82,
            NativeImageFormat::Jpeg,
        )
        .unwrap();
        assert_eq!(opt.mime_type, "image/jpeg");
        assert!(opt.output_bytes > 0);
        assert!(dst.exists());

        // 4. Zero-blocking Network.framework Bonjour LAN browser
        let browser =
            BonjourLanBrowser::start("_smb._tcp".to_string(), Some("local.".to_string())).unwrap();
        let _ = browser.snapshot();
        assert_ne!(browser.state(), "Failed");
        browser.cancel();
        let _ = discover_lan_services("_smb._tcp".to_string(), 60);

        let _ = remove_path_slim(d.display().to_string());
    }
}
