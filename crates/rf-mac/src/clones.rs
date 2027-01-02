//! What a file takes on the disk when others share its blocks: APFS clones (`cp -c`, Finder's
//! Duplicate) and hard links each report the full size, so a folder of clones showed many times
//! what it takes (issue 7187).

use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_ulong, c_void, CString};
use std::fs::Metadata;
use std::os::fd::RawFd;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::diskusage::{AttrList, CMN_RETURNED_ATTRS, EINVAL, ENOTSUP, Entry, SF_DATALESS};

/// The shared files one walk has counted. The walk stays on one disk, so the numbers are enough.
#[derive(Default)]
pub struct Seen {
    links: Mutex<HashSet<u64>>,
    clones: Mutex<HashSet<u64>>,
    /// The disk knows no clones (HFS+, exFAT, a share): asked once, not for every file.
    no_clones: AtomicBool,
}

impl Seen {
    /// The bytes the file at `path` adds to the walk's total: all of its blocks the first time,
    /// then only those that no other file shares.
    ///
    /// A clone changed since it was made has an id of its own and counts in full, the blocks it
    /// still shares too: macOS does not say with whom it shares them.
    pub fn size_on_disk(&self, path: &Path, m: &Metadata) -> u64 {
        self.contribution(path, m).0
    }

    /// Returns `(on_disk, shared_saved)` for `path`, where `shared_saved` is the portion of
    /// allocated blocks already accounted for by an earlier hard link or APFS clone in this walk.
    pub fn contribution(&self, path: &Path, m: &Metadata) -> (u64, u64) {
        // Cloud-only FileProvider placeholders take 0 local bytes; skip `getattrlist`
        // so inspecting size never materializes or triggers a download.
        if m.st_flags() & SF_DATALESS != 0 {
            return (0, 0);
        }
        let allocated = m.blocks() * 512;
        if allocated == 0 {
            return (0, 0);
        }
        if m.nlink() > 1 && !first(&self.links, m.ino()) {
            return (0, allocated);
        }
        if self.no_clones.load(Ordering::Relaxed) {
            return (allocated, 0);
        }
        match clone_of(path) {
            Ok(Some(c)) if c.files > 1 && !first(&self.clones, c.id) => {
                let on_disk = c.private.min(allocated);
                (on_disk, allocated.saturating_sub(on_disk))
            }
            Ok(Some(_)) => (allocated, 0),
            answer => {
                // (an error of the file itself, gone or closed to us, says nothing about the disk)
                if answer.map_or_else(|e| matches!(e.raw_os_error(), Some(ENOTSUP | EINVAL)), |_| true) {
                    self.no_clones.store(true, Ordering::Relaxed);
                }
                (allocated, 0)
            }
        }
    }

    /// `size_on_disk` for a file from a bulk listing of `dirfd`, which already tells the clones.
    /// Uses `getattrlistat(2)` relative to the already-open directory fd so repeated clones do not
    /// re-walk the full VFS path from `/` or allocate a `PathBuf`.
    pub fn listed_size_on_disk_at(&self, dirfd: RawFd, e: &Entry) -> u64 {
        self.listed_contribution_at(dirfd, e).0
    }

    /// Returns `(on_disk, shared_saved)` for a bulk-listed entry relative to `dirfd`.
    /// The bytes no other file shares are the slow part of the answer, so they are asked for
    /// only where they count: for a clone of a file counted before.
    pub fn listed_contribution_at(&self, dirfd: RawFd, e: &Entry) -> (u64, u64) {
        if e.flags & SF_DATALESS != 0 || e.allocated == 0 {
            return (0, 0);
        }
        if e.links > 1 && !first(&self.links, e.inode) {
            return (0, e.allocated);
        }
        if e.clones < 2 || first(&self.clones, e.clone_id) {
            return (e.allocated, 0);
        }
        match clone_of_at(dirfd, e.name) {
            Ok(Some(c)) => {
                let on_disk = c.private.min(e.allocated);
                (on_disk, e.allocated.saturating_sub(on_disk))
            }
            _ => (e.allocated, 0),
        }
    }
}

fn first(seen: &Mutex<HashSet<u64>>, id: u64) -> bool {
    seen.lock().unwrap_or_else(|e| e.into_inner()).insert(id)
}

struct Sharing {
    /// Bytes that no other file shares.
    private: u64,
    id: u64,
    /// How many files have this id.
    files: u32,
}

// SAFETY: `getattrlist(2)` and `getattrlistat(2)` are standard Darwin libSystem syscalls with
// stable C ABIs (`<sys/unistd.h>`).
unsafe extern "C" {
    fn getattrlist(path: *const c_char, list: *mut c_void, buf: *mut c_void, size: usize, options: u32) -> c_int;
    fn getattrlistat(
        fd: c_int,
        path: *const c_char,
        list: *mut c_void,
        buf: *mut c_void,
        size: usize,
        options: c_ulong,
    ) -> c_int;
}
const CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
pub(crate) const CMNEXT_CLONEID: u32 = 0x0000_0100;
pub(crate) const CMNEXT_CLONE_REFCNT: u32 = 0x0000_1000;
const FSOPT_NOFOLLOW: u32 = 0x0000_0001;
pub(crate) const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x0000_0020;

/// None on a disk that answers without clones.
fn clone_of(path: &Path) -> std::io::Result<Option<Sharing>> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let wanted = CMNEXT_PRIVATESIZE | CMNEXT_CLONEID | CMNEXT_CLONE_REFCNT;
    let mut want = AttrList { bitmapcount: 5, reserved: 0, commonattr: CMN_RETURNED_ATTRS, volattr: 0, dirattr: 0, fileattr: 0, forkattr: wanted };
    // the length, the five words of what was returned (forkattr last), then the three values
    // in the order of their bits
    let mut b = [0u32; 11];
    // SAFETY: `path`, `want` and `b` are valid for the sizes given
    if unsafe { getattrlist(path.as_ptr(), (&raw mut want).cast(), b.as_mut_ptr().cast(), size_of_val(&b), FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let long = |at: usize| u64::from(b[at]) | u64::from(b[at + 1]) << 32;
    Ok((b[5] & wanted == wanted).then(|| Sharing { private: long(6), id: long(8), files: b[10] }))
}

/// Dirfd-relative `getattrlistat(2)` query for clone sharing attributes, avoiding full-path
/// VFS lookups and heap allocation for typical filenames (<256 bytes).
fn clone_of_at(dirfd: RawFd, name: &[u8]) -> std::io::Result<Option<Sharing>> {
    if name.is_empty() || name.contains(&0) {
        return Err(std::io::Error::from_raw_os_error(EINVAL));
    }
    let wanted = CMNEXT_PRIVATESIZE | CMNEXT_CLONEID | CMNEXT_CLONE_REFCNT;
    let mut want = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: wanted,
    };
    let mut b = [0u32; 11];
    let opts = c_ulong::from(FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED);
    let rc = if name.len() < 256 {
        let mut stack = [0u8; 256];
        stack[..name.len()].copy_from_slice(name);
        // SAFETY: `dirfd` is an open directory descriptor, `stack` is NUL-terminated, and
        // `want` and `b` are valid for the sizes passed to `getattrlistat(2)`.
        unsafe {
            getattrlistat(dirfd, stack.as_ptr().cast(), (&raw mut want).cast(), b.as_mut_ptr().cast(), size_of_val(&b), opts)
        }
    } else {
        let cname = CString::new(name)?;
        // SAFETY: `dirfd` is an open directory descriptor, `cname` is NUL-terminated, and
        // `want` and `b` are valid for the sizes passed to `getattrlistat(2)`.
        unsafe {
            getattrlistat(dirfd, cname.as_ptr(), (&raw mut want).cast(), b.as_mut_ptr().cast(), size_of_val(&b), opts)
        }
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let long = |at: usize| u64::from(b[at]) | u64::from(b[at + 1]) << 32;
    Ok((b[5] & wanted == wanted).then(|| Sharing { private: long(6), id: long(8), files: b[10] }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dataless_placeholder_counts_zero_on_disk() {
        let seen = Seen::default();
        let mut entry = Entry::default();
        entry.flags = SF_DATALESS;
        entry.allocated = 1_048_576;
        entry.bytes = 1_048_576;
        entry.name = b"cloud-only.mov";
        entry.links = 1;
        assert_eq!(seen.listed_size_on_disk_at(-1, &entry), 0);
        assert_eq!(seen.listed_contribution_at(-1, &entry), (0, 0));
    }
}
