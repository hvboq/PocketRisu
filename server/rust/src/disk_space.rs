#[cfg(any(windows, unix))]
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::path::Component;

#[derive(Debug, Clone, Copy, Default)]
pub struct DiskSpace {
    pub free: Option<u64>,
    pub total: Option<u64>,
}

/// Strips the Windows `\\?\` or `\\?\UNC\` verbatim prefix returned by `fs::canonicalize`
/// so paths match standard user-facing / Node `path.resolve` formatting.
pub fn strip_windows_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(local) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(local);
        }
        path.to_path_buf()
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(windows)]
fn resolve_existing_dir(dir: &Path) -> PathBuf {
    let mut cur = dir.to_path_buf();
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    cur
}

#[cfg(windows)]
pub fn disk_free_stat(dir: &Path) -> DiskSpace {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let probe = resolve_existing_dir(dir);
    let mut wide: Vec<u16> = probe.as_os_str().encode_wide().collect();
    wide.push(0);

    let mut free_avail: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 and output pointers are valid stack locals.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok != 0 {
        DiskSpace {
            free: Some(free_avail),
            total: Some(total_bytes),
        }
    } else {
        DiskSpace::default()
    }
}

#[cfg(unix)]
pub fn disk_free_stat(dir: &Path) -> DiskSpace {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mut cur = dir.to_path_buf();
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    let Ok(c_path) = CString::new(cur.as_os_str().as_bytes()) else {
        return DiskSpace::default();
    };
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut vfs) };
    if rc != 0 {
        return DiskSpace::default();
    }
    let block = if vfs.f_frsize > 0 {
        vfs.f_frsize as u64
    } else {
        vfs.f_bsize as u64
    };
    DiskSpace {
        free: Some((vfs.f_bavail as u64).saturating_mul(block)),
        total: Some((vfs.f_blocks as u64).saturating_mul(block)),
    }
}

#[cfg(not(any(windows, unix)))]
pub fn disk_free_stat(_dir: &Path) -> DiskSpace {
    DiskSpace::default()
}

pub fn check_disk_space(dir: &Path, required_bytes: u64) -> (bool, i64) {
    let stat = disk_free_stat(dir);
    match stat.free {
        Some(avail) => {
            let clamped = avail.min(i64::MAX as u64) as i64;
            (avail >= required_bytes, clamped)
        }
        None => (true, -1),
    }
}

pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(sa), Ok(sb)) => sa.dev() == sb.dev(),
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        let ca = fs::canonicalize(a)
            .map(|p| strip_windows_verbatim(&p))
            .ok();
        let cb = fs::canonicalize(b)
            .map(|p| strip_windows_verbatim(&p))
            .ok();
        match (ca, cb) {
            (Some(pa), Some(pb)) => match (pa.components().next(), pb.components().next()) {
                (Some(Component::Prefix(ka)), Some(Component::Prefix(kb))) => ka
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&kb.as_os_str().to_string_lossy()),
                _ => false,
            },
            _ => false,
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (a, b);
        false
    }
}
