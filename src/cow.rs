//! Cross-platform Copy-on-Write (CoW) primitives, Delta overlay helpers,
//! advisory file locking, and kernel-level APFS block-sharing diagnostics.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    Auto,
    ApfsClone,
    OverlayFs,
    Reflink,
    Delta,
    Copy,
}

impl Backend {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "apfs" | "apfs-clone" | "clonefile" => Ok(Self::ApfsClone),
            "overlay" | "overlayfs" | "overlay-fs" => Ok(Self::OverlayFs),
            "reflink" | "ficlone" => Ok(Self::Reflink),
            "delta" | "agentfs" => Ok(Self::Delta),
            "copy" => Ok(Self::Copy),
            other => Err(format!("unknown CoW backend: {other}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ApfsClone => "apfs-clone",
            Self::OverlayFs => "overlay-fs",
            Self::Reflink => "reflink",
            Self::Delta => "delta",
            Self::Copy => "copy",
        }
    }

    /// Detect the optimal kernel CoW backend supported on the filesystem containing `probe_dir`.
    pub fn resolve(self, probe_dir: &Path) -> Self {
        if self != Self::Auto {
            return self;
        }
        #[cfg(target_os = "macos")]
        {
            if probe_apfs_clone(probe_dir) {
                return Self::ApfsClone;
            }
        }
        #[cfg(target_os = "linux")]
        {
            if probe_overlayfs(probe_dir) {
                return Self::OverlayFs;
            }
            if probe_reflink(probe_dir) {
                return Self::Reflink;
            }
        }
        let _ = probe_dir;
        Self::Copy
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CloneReport {
    pub files_total: u64,
    pub files_cow: u64,
    pub bytes_logical: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CowStats {
    pub workspace: String,
    pub backend: Backend,
    pub files_total: u64,
    pub files_shared: u64,
    pub logical_bytes: u64,
    pub private_bytes: u64,
    pub shared_bytes: u64,
}

/// Process- and thread-safe advisory file lock backed by `flock(2)`.
pub struct FileLock {
    file: File,
}

impl FileLock {
    pub fn acquire(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

// ---------------------------------------------------------------------------
// macOS APFS clonefile(2) + kernel block-sharing inspection
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::ffi::CString;

    pub const CLONE_NOFOLLOW: u32 = 0x0001;
    const F_LOG2PHYS: libc::c_int = 49;
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
    const FSOPT_NOFOLLOW: u32 = 0x0000_0001;

    #[repr(C, packed(4))]
    struct Log2Phys {
        l2p_flags: u32,
        l2p_contigbytes: libc::off_t,
        l2p_devoffset: libc::off_t,
    }

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C, packed(4))]
    struct PrivateSizeBuf {
        length: u32,
        private_size: libc::off_t,
    }

    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
        fn getattrlist(
            path: *const libc::c_char,
            attrlist: *const AttrList,
            attrbuf: *mut libc::c_void,
            attrbufsize: libc::size_t,
            options: u32,
        ) -> libc::c_int;
    }

    pub fn apfs_clonefile(src: &Path, dst: &Path) -> io::Result<()> {
        let s = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in src path"))?;
        let d = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in dst path"))?;
        let rc = unsafe { clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Physical device byte offset for byte 0 of `path` via `fcntl(F_LOG2PHYS)`.
    pub fn physical_offset(path: &Path) -> Option<i64> {
        let f = File::open(path).ok()?;
        let mut l2p = Log2Phys {
            l2p_flags: 0,
            l2p_contigbytes: 0,
            l2p_devoffset: 0,
        };
        let rc = unsafe { libc::fcntl(f.as_raw_fd(), F_LOG2PHYS, &mut l2p) };
        if rc == -1 {
            return None;
        }
        let off = l2p.l2p_devoffset;
        if off > 0 { Some(off) } else { None }
    }

    /// Bytes uniquely owned by `path` (not shared with APFS clones/snapshots) via `ATTR_CMNEXT_PRIVATESIZE`.
    pub fn private_size(path: &Path) -> Option<u64> {
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let list = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: 0,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: ATTR_CMNEXT_PRIVATESIZE,
        };
        let mut buf = PrivateSizeBuf {
            length: 0,
            private_size: 0,
        };
        let rc = unsafe {
            getattrlist(
                cpath.as_ptr(),
                &list,
                (&mut buf as *mut PrivateSizeBuf).cast(),
                std::mem::size_of::<PrivateSizeBuf>(),
                FSOPT_NOFOLLOW,
            )
        };
        if rc != 0 {
            return None;
        }
        let sz = buf.private_size;
        Some(sz.max(0) as u64)
    }
}

#[cfg(target_os = "macos")]
fn probe_apfs_clone(dir: &Path) -> bool {
    let _ = fs::create_dir_all(dir);
    let pid = std::process::id();
    let src = dir.join(format!(".graft-probe-src-{pid}"));
    let dst = dir.join(format!(".graft-probe-dst-{pid}"));
    let _ = fs::remove_file(&dst);
    let ok = fs::write(&src, b"graft").is_ok() && macos::apfs_clonefile(&src, &dst).is_ok();
    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&dst);
    ok
}

// ---------------------------------------------------------------------------
// Linux OverlayFS + ioctl(FICLONE) reflink
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;

    // _IOW(0x94, 9, int) on Linux across x86_64/aarch64/riscv64
    const FICLONE: libc::c_ulong = 0x4004_9409;

    pub fn reflink_file(src: &Path, dst: &Path) -> io::Result<()> {
        let src_f = File::open(src)?;
        let mode = src_f.metadata()?.permissions().mode();
        let dst_f = OpenOptions::new().create_new(true).write(true).open(dst)?;
        let rc = unsafe { libc::ioctl(dst_f.as_raw_fd(), FICLONE as _, src_f.as_raw_fd()) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            drop(dst_f);
            let _ = fs::remove_file(dst);
            return Err(err);
        }
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
        Ok(())
    }

    pub fn mount_overlay(lower: &Path, upper: &Path, work: &Path, merged: &Path) -> io::Result<()> {
        fs::create_dir_all(upper)?;
        fs::create_dir_all(work)?;
        fs::create_dir_all(merged)?;
        let src = CString::new("overlay").unwrap();
        let fstype = CString::new("overlay").unwrap();
        let tgt = CString::new(merged.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in merged path"))?;
        let opts = format!(
            "lowerdir={},upperdir={},workdir={}",
            lower.display(),
            upper.display(),
            work.display()
        );
        let data = CString::new(opts)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in overlay opts"))?;
        let rc = unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fstype.as_ptr(), 0, data.as_ptr().cast()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn unmount_overlay(merged: &Path) -> io::Result<()> {
        let tgt = CString::new(merged.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in merged path"))?;
        let rc = unsafe { libc::umount2(tgt.as_ptr(), libc::MNT_DETACH) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINVAL) {
                return Err(err);
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn probe_reflink(dir: &Path) -> bool {
    let _ = fs::create_dir_all(dir);
    let pid = std::process::id();
    let src = dir.join(format!(".graft-probe-src-{pid}"));
    let dst = dir.join(format!(".graft-probe-dst-{pid}"));
    let _ = fs::remove_file(&dst);
    let ok = fs::write(&src, b"graft").is_ok() && linux::reflink_file(&src, &dst).is_ok();
    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&dst);
    ok
}

#[cfg(target_os = "linux")]
fn probe_overlayfs(dir: &Path) -> bool {
    let pid = std::process::id();
    let root = dir.join(format!(".graft-ovl-probe-{pid}"));
    let lower = root.join("l");
    let upper = root.join("u");
    let work = root.join("w");
    let merged = root.join("m");
    let ok = fs::create_dir_all(&lower).is_ok()
        && linux::mount_overlay(&lower, &upper, &work, &merged).is_ok();
    if ok {
        let _ = linux::unmount_overlay(&merged);
    }
    let _ = fs::remove_dir_all(&root);
    ok
}

pub fn mount_overlay(lower: &Path, upper: &Path, work: &Path, merged: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux::mount_overlay(lower, upper, work, merged)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (lower, upper, work, merged);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "OverlayFS mount is only supported on Linux",
        ))
    }
}

pub fn unmount_overlay(merged: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux::unmount_overlay(merged)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = merged;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Portable CoW File & Tree Cloning
// ---------------------------------------------------------------------------

/// Clone a single regular file or symlink from `src` to `dst` using the given CoW backend.
/// Returns `Ok(true)` if kernel CoW sharing succeeded, `Ok(false)` if fell back to byte copy.
pub fn clone_file(src: &Path, dst: &Path, backend: Backend) -> io::Result<bool> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(dst).is_ok() {
        fs::remove_file(dst)?;
    }

    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(true);
    }

    #[cfg(target_os = "macos")]
    if backend == Backend::ApfsClone {
        match macos::apfs_clonefile(src, dst) {
            Ok(()) => return Ok(true),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOTSUP) | Some(libc::EXDEV) | Some(libc::EOPNOTSUPP)
                ) => {}
            Err(e) => return Err(e),
        }
    }

    #[cfg(target_os = "linux")]
    if backend == Backend::Reflink {
        match linux::reflink_file(src, dst) {
            Ok(()) => return Ok(true),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOTSUP) | Some(libc::EOPNOTSUPP) | Some(libc::EXDEV) | Some(libc::EINVAL)
                ) => {}
            Err(e) => return Err(e),
        }
    }

    let _ = backend;
    fs::copy(src, dst)?;
    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(meta.permissions().mode()));
    Ok(false)
}

/// Recursively CoW-clone a directory tree from `src_root` into `dst_root`, skipping `.git` and `.graft`.
pub fn clone_tree(src_root: &Path, dst_root: &Path, backend: Backend) -> io::Result<CloneReport> {
    fs::create_dir_all(dst_root)?;
    let mut report = CloneReport::default();
    clone_tree_rec(src_root, dst_root, backend, &mut report)?;
    Ok(report)
}

fn clone_tree_rec(src: &Path, dst: &Path, backend: Backend, report: &mut CloneReport) -> io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == ".graft" {
            continue;
        }
        let s_path = entry.path();
        let d_path = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            fs::create_dir_all(&d_path)?;
            clone_tree_rec(&s_path, &d_path, backend, report)?;
        } else {
            let meta = fs::symlink_metadata(&s_path)?;
            let cow = clone_file(&s_path, &d_path, backend)?;
            report.files_total += 1;
            if cow {
                report.files_cow += 1;
            }
            if meta.is_file() {
                report.bytes_logical += meta.len();
            }
        }
    }
    Ok(())
}

/// Returns `true` if `a` and `b` are distinct inodes sharing identical physical disk blocks (APFS CoW proof).
pub fn shares_physical_blocks(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() == 0 || ma.len() != mb.len() {
        return false;
    }
    if ma.ino() == mb.ino() && ma.dev() == mb.dev() {
        return false; // hardlink, not CoW clone
    }
    #[cfg(target_os = "macos")]
    {
        matches!(
            (macos::physical_offset(a), macos::physical_offset(b)),
            (Some(oa), Some(ob)) if oa == ob
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Compute real disk-sharing statistics for a workspace compared to its cached base directory.
pub fn compute_cow_stats(
    workspace: &str,
    backend: Backend,
    base_dir: &Path,
    ws_dir: &Path,
) -> io::Result<CowStats> {
    match backend {
        Backend::Delta => compute_delta_stats(workspace, base_dir, ws_dir),
        Backend::OverlayFs => {
            let upper = ws_dir.with_extension("upper");
            let mut files_total = 0;
            let mut logical_bytes = 0;
            walk_files(ws_dir, ws_dir, &mut |_, m| {
                files_total += 1;
                logical_bytes += m.len();
            })?;
            let mut upper_files = 0;
            let mut private_bytes = 0;
            if upper.exists() {
                walk_files(&upper, &upper, &mut |_, m| {
                    upper_files += 1;
                    private_bytes += m.len();
                })?;
            }
            Ok(CowStats {
                workspace: workspace.to_string(),
                backend,
                files_total,
                files_shared: files_total.saturating_sub(upper_files),
                logical_bytes,
                private_bytes,
                shared_bytes: logical_bytes.saturating_sub(private_bytes),
            })
        }
        _ => {
            let mut files_total = 0u64;
            let mut files_shared = 0u64;
            let mut logical_bytes = 0u64;
            let mut private_bytes = 0u64;

            walk_files(ws_dir, ws_dir, &mut |rel, meta| {
                files_total += 1;
                let len = meta.len();
                logical_bytes += len;
                let ws_file = ws_dir.join(rel);
                let base_file = base_dir.join(rel);

                #[cfg(target_os = "macos")]
                if backend == Backend::ApfsClone {
                    let shared = len == 0 && base_file.exists() || shares_physical_blocks(&base_file, &ws_file);
                    if shared {
                        files_shared += 1;
                    }
                    if let Some(ps) = macos::private_size(&ws_file) {
                        private_bytes += ps;
                    } else if !shared {
                        private_bytes += len;
                    }
                    return;
                }

                let _ = (&base_file, &ws_file);
                private_bytes += len;
            })?;

            Ok(CowStats {
                workspace: workspace.to_string(),
                backend,
                files_total,
                files_shared,
                logical_bytes,
                private_bytes,
                shared_bytes: logical_bytes.saturating_sub(private_bytes),
            })
        }
    }
}

fn compute_delta_stats(workspace: &str, base_dir: &Path, ws_dir: &Path) -> io::Result<CowStats> {
    let delta_files_dir = ws_dir.join("files");
    let whiteouts = load_whiteouts(ws_dir);
    let mut delta_set = BTreeSet::new();
    let mut private_bytes = 0u64;
    let mut logical_bytes = 0u64;
    let mut files_total = 0u64;

    if delta_files_dir.exists() {
        walk_files(&delta_files_dir, &delta_files_dir, &mut |rel, m| {
            let key = rel.to_string_lossy().to_string();
            delta_set.insert(key);
            private_bytes += m.len();
            logical_bytes += m.len();
            files_total += 1;
        })?;
    }

    let mut files_shared = 0u64;
    if base_dir.exists() {
        walk_files(base_dir, base_dir, &mut |rel, m| {
            let key = rel.to_string_lossy().to_string();
            if !whiteouts.contains(&key) && !delta_set.contains(&key) {
                files_total += 1;
                files_shared += 1;
                logical_bytes += m.len();
            }
        })?;
    }

    Ok(CowStats {
        workspace: workspace.to_string(),
        backend: Backend::Delta,
        files_total,
        files_shared,
        logical_bytes,
        private_bytes,
        shared_bytes: logical_bytes.saturating_sub(private_bytes),
    })
}

pub fn load_whiteouts(ws_dir: &Path) -> BTreeSet<String> {
    let p = ws_dir.join("whiteouts.json");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_whiteouts(ws_dir: &Path, set: &BTreeSet<String>) -> io::Result<()> {
    let p = ws_dir.join("whiteouts.json");
    let data = serde_json::to_vec_pretty(set).map_err(io::Error::other)?;
    atomic_write(&p, &data)
}

/// Write a file atomically via temp file + rename in the same directory.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!(
        "tmp.{}.{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

pub fn walk_files(root: &Path, dir: &Path, f: &mut impl FnMut(&Path, &fs::Metadata)) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == ".graft" {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            walk_files(root, &path, f)?;
        } else if meta.file_type().is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                f(rel, &meta);
            }
        }
    }
    Ok(())
}

/// Collect relative paths of all regular files and symlinks in `dir`.
pub fn list_rel_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    list_rel_rec(dir, dir, &mut out)?;
    out.sort();
    Ok(out)
}

fn list_rel_rec(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == ".graft" {
            continue;
        }
        let p = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            list_rel_rec(root, &p, out)?;
        } else if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}
