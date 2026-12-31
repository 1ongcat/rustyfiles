//! Yazi-inspired architecture composed directly from XNU / Darwin primitives
//! (100% macOS system libraries via `aapl_darwin`, `aapl_io`, and `libSystem`):
//!
//! 1. **Micro / Macro QoS + Viewport Preloader** (`ViewportPreloader`):
//!    generation-cancelled background `F_RDADVISE` UBC prefetching running at
//!    `QOS_CLASS_UTILITY` + `IOPOL_THROTTLE` + `IOPOL_VFS_MATERIALIZE_DATALESS_FILES=OFF`.
//! 2. **Active-Directory Instant Watcher** (`VnodeDirWatcher`):
//!    sub-millisecond `O_EVTONLY` + `DISPATCH_SOURCE_TYPE_VNODE` on `DispatchWorkloop`
//!    (complements `FSEvents` for the currently viewed folder without blocking eject).
//! 3. **Cross-Instance DDS Event Bus** (`DdsSubscription` / `dds_publish`):
//!    zero-socket kernel shared-memory Pub/Sub via Darwin `<notify.h>`.
//! 4. **Isolated Cancellable Worker** (`IsolatedWorker`):
//!    `posix_spawn` (`POSIX_SPAWN_CLOEXEC_DEFAULT` + `QOS_CLASS_UTILITY`) monitored via
//!    `kqueue(EVFILT_PROC, NOTE_EXIT)` with timeout and instant kill/reap.
//! 5. **Rename-Resilient Path Tracker** (`PathTracker`):
//!    `O_EVTONLY` FD + `fcntl(F_GETPATH)` + `fstat` so open tabs and Shelf items
//!    follow external renames and same-volume moves without blocking volume unmount.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use aapl_darwin::sys::darwin_notify::{DarwinNotifyListener, post_notification};
use aapl_darwin::sys::iopolicy::{
    DatalessMaterializePolicy, DiskIoPolicy, IoPolicyScope, set_dataless_materialize_policy,
    set_disk_io_policy,
};
use aapl_io::storage::vnode_watch::{VnodeEventFlags, VnodeWatcher};

use crate::FsError;
use crate::diskusage::SF_DATALESS;

// ---------------------------------------------------------------------------
// Darwin constants & libSystem FFI
// ---------------------------------------------------------------------------

const O_RDONLY: c_int = 0x0000;
const O_NONBLOCK: c_int = 0x0004;
const O_EVTONLY: c_int = 0x8000;
const O_CLOEXEC: c_int = 0x0100_0000;

const F_RDADVISE: c_int = 44;
const F_GETPATH: c_int = 50;
const MAXPATHLEN: usize = 1024;

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
const QOS_CLASS_UTILITY: u32 = 0x11;

const POSIX_SPAWN_CLOEXEC_DEFAULT: i16 = 0x4000;
const EVFILT_PROC: i16 = -5;
const EV_ADD: u16 = 0x0001;
const EV_ONESHOT: u16 = 0x0010;
const NOTE_EXIT: u32 = 0x8000_0000;
const SIGKILL: c_int = 9;
const WNOHANG: c_int = 1;

#[repr(C)]
struct Radvisory {
    ra_offset: i64,
    ra_count: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Kevent {
    ident: usize,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: isize,
    udata: *mut c_void,
}

#[repr(C)]
struct Timespec {
    tv_sec: isize,
    tv_nsec: isize,
}

#[repr(C)]
struct DarwinStat {
    st_dev: i32,
    st_mode: u16,
    st_nlink: u16,
    _pad: [u8; 136],
}

// SAFETY: All symbols below are standard Darwin `libSystem` POSIX/BSD syscalls with stable C ABI.
#[link(name = "System")]
unsafe extern "C" {
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn fstat(fd: c_int, buf: *mut DarwinStat) -> c_int;
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: c_int) -> c_int;

    fn pipe(fds: *mut c_int) -> c_int;
    fn kqueue() -> c_int;
    fn kevent(
        kq: c_int,
        changelist: *const Kevent,
        nchanges: c_int,
        eventlist: *mut Kevent,
        nevents: c_int,
        timeout: *const Timespec,
    ) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;

    fn posix_spawn_file_actions_init(actions: *mut *mut c_void) -> c_int;
    fn posix_spawn_file_actions_destroy(actions: *mut *mut c_void) -> c_int;
    fn posix_spawn_file_actions_adddup2(
        actions: *mut *mut c_void,
        fd: c_int,
        newfd: c_int,
    ) -> c_int;
    fn posix_spawn_file_actions_addclose(actions: *mut *mut c_void, fd: c_int) -> c_int;
    fn posix_spawn_file_actions_addopen(
        actions: *mut *mut c_void,
        fd: c_int,
        path: *const c_char,
        oflag: c_int,
        mode: u16,
    ) -> c_int;
    fn posix_spawnattr_init(attr: *mut *mut c_void) -> c_int;
    fn posix_spawnattr_destroy(attr: *mut *mut c_void) -> c_int;
    fn posix_spawnattr_setflags(attr: *mut *mut c_void, flags: i16) -> c_int;
    fn posix_spawnattr_set_qos_class_np(attr: *mut *mut c_void, qos_class: u32) -> c_int;
    fn posix_spawnp(
        pid: *mut c_int,
        file: *const c_char,
        file_actions: *const *mut c_void,
        attrp: *const *mut c_void,
        argv: *const *mut c_char,
        envp: *const *mut c_char,
    ) -> c_int;
    static environ: *const *mut c_char;
}

// ---------------------------------------------------------------------------
// 1. Yazi Micro / Macro QoS + Viewport Preloader (F_RDADVISE + SF_DATALESS)
// ---------------------------------------------------------------------------

/// Sets the calling thread's Darwin QoS class (`true` = Micro / `QOS_CLASS_USER_INTERACTIVE`,
/// `false` = Macro / `QOS_CLASS_UTILITY` + `IOPOL_THROTTLE`).
#[uniffi::export]
pub fn set_thread_lane_qos(interactive: bool) -> bool {
    let qos = if interactive { QOS_CLASS_USER_INTERACTIVE } else { QOS_CLASS_UTILITY };
    // SAFETY: `pthread_set_qos_class_self_np` operates on the calling pthread with valid Darwin QoS enum.
    let ok = unsafe { pthread_set_qos_class_self_np(qos, 0) } == 0;
    if !interactive {
        let _ = set_disk_io_policy(IoPolicyScope::Thread, DiskIoPolicy::Throttle);
    }
    ok
}

struct PreloadBatch {
    epoch: u64,
    paths: Vec<String>,
    read_ahead_bytes: u32,
}

struct PreloaderState {
    pending: Option<PreloadBatch>,
    shutdown: bool,
}

/// Generation-cancelled background UBC preloader (`F_RDADVISE`) modelled after Yazi's
/// Preloader stage. Submitting a new viewport batch immediately supersedes any older
/// batch so rapid scrolling never wastes NVMe I/O. Runs on a single throttled E-core
/// thread with `IOPOL_VFS_MATERIALIZE_DATALESS_FILES=OFF` so iCloud placeholders are
/// never downloaded.
#[derive(uniffi::Object)]
pub struct ViewportPreloader {
    epoch: Arc<AtomicU64>,
    shared: Arc<(Mutex<PreloaderState>, Condvar)>,
}

#[uniffi::export]
impl ViewportPreloader {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        let epoch = Arc::new(AtomicU64::new(0));
        let shared = Arc::new((
            Mutex::new(PreloaderState { pending: None, shutdown: false }),
            Condvar::new(),
        ));
        let epoch_bg = epoch.clone();
        let shared_bg = shared.clone();
        let _ = std::thread::Builder::new()
            .name("rf-preloader".into())
            .spawn(move || {
                // WHY: Force Macro/Utility QoS + disk throttle + no-materialize at the XNU
                // VFS layer so preloading never competes with UI/P-cores and never triggers
                // FileProvider cloud downloads even under a race condition.
                let _ = set_thread_lane_qos(false);
                let _ = set_dataless_materialize_policy(
                    IoPolicyScope::Thread,
                    DatalessMaterializePolicy::Off,
                );
                loop {
                    let batch = {
                        let (lock, cv) = &*shared_bg;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.pending.is_none() && !guard.shutdown {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.shutdown {
                            break;
                        }
                        guard.pending.take()
                    };
                    if let Some(batch) = batch {
                        run_preload_batch(&epoch_bg, batch);
                    }
                }
            });
        Arc::new(Self { epoch, shared })
    }

    /// Queues `paths` for asynchronous kernel UBC prefetch (`F_RDADVISE` of `read_ahead_bytes`,
    /// clamped to `[4 KiB, 512 KiB]`). Supersedes any previous in-flight batch.
    pub fn preload(&self, paths: Vec<String>, read_ahead_bytes: u32) {
        let next_epoch = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let bytes = read_ahead_bytes.clamp(4096, 512 * 1024);
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = Some(PreloadBatch { epoch: next_epoch, paths, read_ahead_bytes: bytes });
        cv.notify_one();
    }

    /// Cancels any currently queued or in-flight preload batch.
    pub fn cancel(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).pending = None;
    }
}

impl Drop for ViewportPreloader {
    fn drop(&mut self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.shutdown = true;
        guard.pending = None;
        cv.notify_all();
    }
}

fn run_preload_batch(current_epoch: &AtomicU64, batch: PreloadBatch) {
    // WHY: Speculative `F_RDADVISE` cannot be cancelled once queued in the
    // block layer; on rotational HDDs, network shares, or slow removable flash,
    // viewport read-ahead wastes head seeks / RTT and starves foreground reads.
    if let Some(first) = batch.paths.first()
        && !crate::xnu_ops::volume_io_profile(Path::new(first)).allow_prefetch()
    {
        return;
    }
    for path in &batch.paths {
        if current_epoch.load(Ordering::Acquire) != batch.epoch {
            break;
        }
        let p = Path::new(path);
        let Ok(meta) = std::fs::symlink_metadata(p) else { continue };
        if !meta.is_file() || meta.len() == 0 || (meta.st_flags() & SF_DATALESS) != 0 {
            continue;
        }
        let Ok(c_path) = CString::new(p.as_os_str().as_bytes()) else { continue };
        // SAFETY: `c_path` is a valid NUL-terminated path; `O_RDONLY | O_NONBLOCK | O_CLOEXEC`
        // prevents blocking on FIFOs and avoids leaking the fd across exec.
        let fd = unsafe { open(c_path.as_ptr(), O_RDONLY | O_NONBLOCK | O_CLOEXEC) };
        if fd < 0 {
            continue;
        }
        let count = (batch.read_ahead_bytes as u64).min(meta.len()).min(c_int::MAX as u64) as c_int;
        let adv = Radvisory { ra_offset: 0, ra_count: count };
        // SAFETY: `fd` is a valid open file descriptor and `adv` points to a valid `radvisory`.
        let _ = unsafe { fcntl(fd, F_RDADVISE, &adv) };
        // SAFETY: `fd` was opened above and is closed exactly once here.
        unsafe { close(fd) };
    }
}

// ---------------------------------------------------------------------------
// 2. Active-Directory Instant Watcher (O_EVTONLY + DISPATCH_SOURCE_TYPE_VNODE)
// ---------------------------------------------------------------------------

/// Callback invoked from `DISPATCH_SOURCE_TYPE_VNODE` on `DispatchWorkloop`.
#[uniffi::export(with_foreign)]
pub trait VnodeDirListener: Send + Sync {
    fn vnode_changed(&self, wrote: bool, renamed: bool, deleted: bool, attrib: bool);
}

/// Sub-millisecond directory watcher using `O_EVTONLY` + `DISPATCH_SOURCE_TYPE_VNODE`
/// on a shared `DispatchWorkloop`. Unlike `FSEvents`, fires immediately on direct
/// mutations in the watched directory and never blocks volume eject.
#[derive(uniffi::Object)]
pub struct VnodeDirWatcher {
    _watcher: VnodeWatcher,
}

#[uniffi::export]
impl VnodeDirWatcher {
    #[uniffi::constructor]
    pub fn start(path: String, listener: Arc<dyn VnodeDirListener>) -> Result<Arc<Self>, FsError> {
        let p = Path::new(&path);
        let watcher = VnodeWatcher::watch(p, move |flags: VnodeEventFlags| {
            listener.vnode_changed(
                flags.wrote || flags.extended,
                flags.renamed,
                flags.deleted,
                flags.attrib,
            );
        })
        .map_err(|e| FsError::from_io(p, e))?;
        Ok(Arc::new(Self { _watcher: watcher }))
    }
}

// ---------------------------------------------------------------------------
// 3. Yazi DDS (Cross-Instance Pub/Sub Event Bus via Darwin <notify.h>)
// ---------------------------------------------------------------------------

const DDS_PREFIX: &str = "com.rustyfiles.dds.";

fn dds_channel_name(topic: &str) -> String {
    if topic.starts_with(DDS_PREFIX) {
        topic.to_string()
    } else {
        format!("{DDS_PREFIX}{topic}")
    }
}

/// Broadcasts a zero-socket Darwin kernel notification (`notify_post`) on
/// `com.rustyfiles.dds.<topic>` so all running rustyfiles instances or CLI scripts
/// react immediately (e.g. `"shelf"`, `"yank"`, `"bookmarks"`).
#[uniffi::export]
pub fn dds_publish(topic: String) -> bool {
    let channel = dds_channel_name(&topic);
    post_notification(&channel).is_ok()
}

/// Callback invoked when a Darwin DDS notification arrives on a subscribed topic.
#[uniffi::export(with_foreign)]
pub trait DdsListener: Send + Sync {
    fn on_dds_event(&self, topic: String);
}

/// Active subscription to a Darwin DDS notification topic. Automatically unregisters on drop.
#[derive(uniffi::Object)]
pub struct DdsSubscription {
    _listener: DarwinNotifyListener,
}

#[uniffi::export]
impl DdsSubscription {
    #[uniffi::constructor]
    pub fn subscribe(topic: String, listener: Arc<dyn DdsListener>) -> Result<Arc<Self>, FsError> {
        let channel = dds_channel_name(&topic);
        let topic_owned = topic.clone();
        let handle = DarwinNotifyListener::start(&channel, move || {
            listener.on_dds_event(topic_owned.clone());
        })
        .ok_or_else(|| FsError::Other {
            path: channel,
            message: "notify_register_dispatch failed".into(),
        })?;
        Ok(Arc::new(Self { _listener: handle }))
    }
}

// ---------------------------------------------------------------------------
// 4. Isolated Cancellable Previewer / Worker (posix_spawn + kqueue EVFILT_PROC)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, uniffi::Record)]
pub struct WorkerOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Isolated, cancellable subprocess runner modelled after Yazi's Spotter/Previewer
/// isolation. Uses `posix_spawnp` (`POSIX_SPAWN_CLOEXEC_DEFAULT` + `QOS_CLASS_UTILITY`)
/// and waits via `kqueue(EVFILT_PROC, NOTE_EXIT)` so cancellation or timeout kills and
/// reaps the child immediately without zombies or main-thread stalls.
#[derive(uniffi::Object)]
pub struct IsolatedWorker {
    pid: AtomicI32,
    cancelled: AtomicBool,
}

#[uniffi::export]
impl IsolatedWorker {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self { pid: AtomicI32::new(0), cancelled: AtomicBool::new(false) })
    }

    /// Cancels the currently running child (if any) via `SIGKILL`.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let pid = self.pid.load(Ordering::Acquire);
        if pid > 0 {
            // SAFETY: `pid` is a child process spawned by this worker and not yet reaped.
            unsafe { kill(pid, SIGKILL) };
        }
    }

    /// Spawns `program` with `args`, captures up to `max_bytes` of stdout, and enforces
    /// `timeout_ms` via `kqueue(EVFILT_PROC, NOTE_EXIT)`.
    pub fn run(
        &self,
        program: String,
        args: Vec<String>,
        timeout_ms: u32,
        max_bytes: u32,
    ) -> Result<WorkerOutput, FsError> {
        self.cancelled.store(false, Ordering::Release);
        let prog_c = CString::new(program.as_str()).map_err(|_| FsError::Other {
            path: program.clone(),
            message: "program contains interior NUL".into(),
        })?;
        let mut c_args: Vec<CString> = Vec::with_capacity(args.len() + 1);
        c_args.push(prog_c.clone());
        for a in &args {
            c_args.push(CString::new(a.as_str()).map_err(|_| FsError::Other {
                path: program.clone(),
                message: "argument contains interior NUL".into(),
            })?);
        }
        let mut argv: Vec<*mut c_char> =
            c_args.iter().map(|s| s.as_ptr() as *mut c_char).collect();
        argv.push(std::ptr::null_mut());

        let mut pipe_fds = [-1 as c_int; 2];
        // SAFETY: `pipe_fds` is a valid 2-element `c_int` array.
        if unsafe { pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return Err(FsError::from_io(Path::new(&program), std::io::Error::last_os_error()));
        }
        let (read_fd, write_fd) = (pipe_fds[0], pipe_fds[1]);

        let mut actions: *mut c_void = std::ptr::null_mut();
        let mut attr: *mut c_void = std::ptr::null_mut();
        let devnull = c"/dev/null";
        let mut child_pid: c_int = 0;

        // SAFETY: `actions` and `attr` are initialized and destroyed in this scope; all
        // pointers (`prog_c`, `argv`, `environ`, `devnull`) stay valid across `posix_spawnp`.
        let spawn_rc = unsafe {
            let mut rc = posix_spawn_file_actions_init(&raw mut actions);
            if rc == 0 {
                rc = posix_spawn_file_actions_addopen(
                    &raw mut actions,
                    0,
                    devnull.as_ptr(),
                    O_RDONLY,
                    0,
                );
            }
            if rc == 0 {
                rc = posix_spawn_file_actions_adddup2(&raw mut actions, write_fd, 1);
            }
            if rc == 0 {
                rc = posix_spawn_file_actions_addopen(
                    &raw mut actions,
                    2,
                    devnull.as_ptr(),
                    O_RDONLY,
                    0,
                );
            }
            if rc == 0 {
                rc = posix_spawn_file_actions_addclose(&raw mut actions, read_fd);
            }
            if rc == 0 {
                rc = posix_spawn_file_actions_addclose(&raw mut actions, write_fd);
            }
            if rc == 0 {
                rc = posix_spawnattr_init(&raw mut attr);
            }
            if rc == 0 {
                rc = posix_spawnattr_setflags(&raw mut attr, POSIX_SPAWN_CLOEXEC_DEFAULT);
            }
            if rc == 0 {
                let _ = posix_spawnattr_set_qos_class_np(&raw mut attr, QOS_CLASS_UTILITY);
                rc = posix_spawnp(
                    &raw mut child_pid,
                    prog_c.as_ptr(),
                    &raw const actions,
                    &raw const attr,
                    argv.as_ptr(),
                    environ,
                );
            }
            if !attr.is_null() {
                posix_spawnattr_destroy(&raw mut attr);
            }
            if !actions.is_null() {
                posix_spawn_file_actions_destroy(&raw mut actions);
            }
            close(write_fd);
            rc
        };

        if spawn_rc != 0 {
            // SAFETY: `read_fd` was opened by `pipe` and is not owned elsewhere on error.
            unsafe { close(read_fd) };
            return Err(FsError::from_io(
                Path::new(&program),
                std::io::Error::from_raw_os_error(spawn_rc),
            ));
        }

        self.pid.store(child_pid, Ordering::Release);
        if self.cancelled.load(Ordering::Acquire) {
            // SAFETY: `child_pid` is our live child.
            unsafe { kill(child_pid, SIGKILL) };
        }

        // Drain stdout on a scoped helper thread so a chatty child can never deadlock on a full pipe.
        let cap = (max_bytes as usize).clamp(1024, 16 * 1024 * 1024);
        let mut stdout = Vec::new();
        let mut timed_out = false;
        let mut exit_status: c_int = 0;

        std::thread::scope(|scope| {
            let reader = scope.spawn(move || {
                // SAFETY: `read_fd` is exclusively owned by this reader thread.
                let mut f = unsafe { std::fs::File::from_raw_fd(read_fd) };
                let mut out = Vec::new();
                let mut buf = [0u8; 8192];
                while out.len() < cap {
                    let want = (cap - out.len()).min(buf.len());
                    match f.read(&mut buf[..want]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => out.extend_from_slice(&buf[..n]),
                    }
                }
                out
            });

            // Wait for child exit using kqueue(EVFILT_PROC, NOTE_EXIT) with exact timeout.
            // SAFETY: `kqueue()` creates a new kernel event queue closed before returning.
            let kq = unsafe { kqueue() };
            let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms.max(10)));
            let mut exited = false;
            if kq >= 0 {
                let change = Kevent {
                    ident: child_pid as usize,
                    filter: EVFILT_PROC,
                    flags: EV_ADD | EV_ONESHOT,
                    fflags: NOTE_EXIT,
                    data: 0,
                    udata: std::ptr::null_mut(),
                };
                let mut ev = change;
                loop {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    let ts = Timespec {
                        tv_sec: rem.as_secs() as isize,
                        tv_nsec: rem.subsec_nanos() as isize,
                    };
                    // SAFETY: `kq`, `change`, `ev`, and `ts` are valid stack values.
                    let n = unsafe { kevent(kq, &raw const change, 1, &raw mut ev, 1, &raw const ts) };
                    if n > 0 {
                        exited = true;
                        break;
                    }
                    if n == 0 {
                        // Timeout expired.
                        break;
                    }
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if err == 3 /* ESRCH: already exited */ {
                        exited = true;
                        break;
                    }
                    if err != 4 /* EINTR */ {
                        break;
                    }
                }
                // SAFETY: `kq` was opened above.
                unsafe { close(kq) };
            }

            if !exited {
                timed_out = !self.cancelled.load(Ordering::Acquire);
                // SAFETY: `child_pid` has not been reaped yet.
                unsafe { kill(child_pid, SIGKILL) };
            }

            // Reap the child cleanly (never leave a zombie).
            // SAFETY: `child_pid` is our child and `exit_status` is valid.
            unsafe {
                if waitpid(child_pid, &raw mut exit_status, WNOHANG) <= 0 {
                    let _ = waitpid(child_pid, &raw mut exit_status, 0);
                }
            }
            self.pid.store(0, Ordering::Release);
            stdout = reader.join().unwrap_or_default();
        });

        let cancelled = self.cancelled.load(Ordering::Acquire);
        let exit_code = if (exit_status & 0x7f) == 0 {
            (exit_status >> 8) & 0xff
        } else {
            -(exit_status & 0x7f)
        };
        Ok(WorkerOutput { exit_code, stdout, timed_out, cancelled })
    }
}

// ---------------------------------------------------------------------------
// 5. Rename-Resilient Path Tracker (O_EVTONLY + fcntl(F_GETPATH))
// ---------------------------------------------------------------------------

/// Tracks a file or directory by an open `O_EVTONLY` file descriptor.
/// - Does NOT prevent external volumes from being ejected/unmounted.
/// - Survives external renames and same-volume moves: [`PathTracker::current_path`]
///   resolves the live canonical path via `fcntl(F_GETPATH)`.
#[derive(uniffi::Object)]
pub struct PathTracker {
    fd: c_int,
}

#[uniffi::export]
impl PathTracker {
    #[uniffi::constructor]
    pub fn open(path: String) -> Result<Arc<Self>, FsError> {
        let p = Path::new(&path);
        let c_path = CString::new(p.as_os_str().as_bytes()).map_err(|_| FsError::Other {
            path: path.clone(),
            message: "path contains interior NUL".into(),
        })?;
        // SAFETY: `c_path` is a valid NUL-terminated path; `O_EVTONLY | O_CLOEXEC`
        // holds only an event-only vnode reference (never blocks volume unmount).
        let fd = unsafe { open(c_path.as_ptr(), O_EVTONLY | O_CLOEXEC) };
        if fd < 0 {
            return Err(FsError::from_io(p, std::io::Error::last_os_error()));
        }
        Ok(Arc::new(Self { fd }))
    }

    /// Resolves the tracked item's live path via `fcntl(F_GETPATH)`.
    /// Returns `None` if the item was unlinked (`st_nlink == 0`) or the call failed.
    pub fn current_path(&self) -> Option<String> {
        if !self.is_alive() {
            return None;
        }
        let mut buf = [0u8; MAXPATHLEN];
        // SAFETY: `self.fd` is a valid open fd and `buf` is at least `MAXPATHLEN` bytes as required by `F_GETPATH`.
        if unsafe { fcntl(self.fd, F_GETPATH, buf.as_mut_ptr()) } != 0 {
            return None;
        }
        let cstr = CStr::from_bytes_until_nul(&buf).ok()?;
        let s = cstr.to_str().ok()?;
        if s.is_empty() { None } else { Some(s.to_string()) }
    }

    /// Returns `true` if the tracked vnode still has at least one directory link (`st_nlink > 0`).
    pub fn is_alive(&self) -> bool {
        let mut st = std::mem::MaybeUninit::<DarwinStat>::zeroed();
        // SAFETY: `self.fd` is valid and `st` has size >= `struct stat` (144 bytes on arm64/x86_64 Darwin).
        if unsafe { fstat(self.fd, st.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: `fstat` succeeded and populated `st`.
        let st = unsafe { st.assume_init() };
        st.st_nlink > 0
    }
}

impl Drop for PathTracker {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: `self.fd` is uniquely owned by this `PathTracker`.
            unsafe { close(self.fd) };
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn path_tracker_follows_rename_and_detects_unlink() {
        let dir = std::env::temp_dir().join(format!("rf-tracker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("alpha");
        let b = dir.join("beta_moved");
        std::fs::create_dir(&a).unwrap();

        let tracker = PathTracker::open(a.display().to_string()).unwrap();
        assert!(tracker.is_alive());
        let before = tracker.current_path().unwrap();
        assert!(before.ends_with("/alpha"), "got {before}");

        std::fs::rename(&a, &b).unwrap();
        let after = tracker.current_path().unwrap();
        assert!(after.ends_with("/beta_moved"), "expected /beta_moved, got {after}");

        std::fs::remove_dir(&b).unwrap();
        assert!(!tracker.is_alive());
        assert_eq!(tracker.current_path(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dds_publish_and_subscribe_delivers_notification() {
        struct CountListener(Arc<AtomicUsize>);
        impl DdsListener for CountListener {
            fn on_dds_event(&self, _topic: String) {
                self.0.fetch_add(1, Ordering::Release);
            }
        }
        let hits = Arc::new(AtomicUsize::new(0));
        let topic = format!("test_{}", std::process::id());
        let _sub = DdsSubscription::subscribe(topic.clone(), Arc::new(CountListener(hits.clone()))).unwrap();
        assert!(dds_publish(topic));

        let start = Instant::now();
        while hits.load(Ordering::Acquire) == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(hits.load(Ordering::Acquire) >= 1, "expected Darwin notify delivery");
    }

    #[test]
    fn isolated_worker_runs_and_enforces_timeout() {
        let worker = IsolatedWorker::new();
        let out = worker.run("/bin/echo".into(), vec!["hello-xnu".into()], 2000, 4096).unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
        assert!(!out.cancelled);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello-xnu");

        let slow = worker.run("/bin/sleep".into(), vec!["5".into()], 80, 4096).unwrap();
        assert!(slow.timed_out);
        assert_ne!(slow.exit_code, 0);
    }

    #[test]
    fn viewport_preloader_advise_and_cancel() {
        let dir = std::env::temp_dir().join(format!("rf-preload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("one.bin");
        std::fs::write(&f1, vec![42u8; 32 * 1024]).unwrap();

        let preloader = ViewportPreloader::new();
        preloader.preload(vec![f1.display().to_string()], 16 * 1024);
        std::thread::sleep(Duration::from_millis(50));
        preloader.cancel();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vnode_dir_watcher_fires_on_write() {
        struct HitListener(Arc<AtomicUsize>);
        impl VnodeDirListener for HitListener {
            fn vnode_changed(&self, wrote: bool, _renamed: bool, _deleted: bool, _attrib: bool) {
                if wrote {
                    self.0.fetch_add(1, Ordering::Release);
                }
            }
        }
        let dir = std::env::temp_dir().join(format!("rf-vnode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let _w = VnodeDirWatcher::start(
            dir.display().to_string(),
            Arc::new(HitListener(hits.clone())),
        )
        .unwrap();
        std::fs::write(dir.join("new.txt"), b"hi").unwrap();

        let start = Instant::now();
        while hits.load(Ordering::Acquire) == 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(hits.load(Ordering::Acquire) >= 1, "expected vnode write event");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
