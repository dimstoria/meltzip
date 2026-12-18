use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Result, MeltzipError};

/// NTFS sparse allocation unit (compression unit) is typically 64 KiB.
/// Aligning hole-punch ranges to 64 KiB guarantees clusters are actually released.
pub const SPARSE_ALIGN_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub filesystem: String,
    pub supports_sparse: bool,
    pub supports_truncate: bool,
    pub available_bytes: u64,
    pub total_bytes: u64,
    pub volume_root: String,
}

/// Align `v` up to a multiple of `align` (power of two).
#[inline]
pub const fn align_up(v: u64, align: u64) -> u64 {
    let rem = v % align;
    if rem == 0 { v } else { v.saturating_add(align - rem) }
}

/// Align `v` down to a multiple of `align`.
#[inline]
pub const fn align_down(v: u64, align: u64) -> u64 {
    v - (v % align)
}

/// On Windows, add the extended-length `\\?\` prefix when a path is long (>= 240 chars)
/// so deeply nested files exceed the legacy 260-char `MAX_PATH` limit even if
/// `LongPathsEnabled` is disabled in the registry.
pub fn win_long_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.as_os_str().to_string_lossy();
        if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
            return path.to_path_buf();
        }
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let s = abs.to_string_lossy();
        if s.len() >= 240 {
            if let Some(unc) = s.strip_prefix(r"\\") {
                return PathBuf::from(format!(r"\\?\UNC\{unc}"));
            }
            return PathBuf::from(format!(r"\\?\{s}"));
        }
        path.to_path_buf()
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Convert a UTC Gregorian calendar date/time into `SystemTime` using Howard Hinnant's
/// `days_from_civil` formula (zero external dependencies).
pub fn utc_datetime_to_system_time(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<SystemTime> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = month as i64;
    let d = day as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour as i64 * 3600 + minute as i64 * 60 + second as i64)?;
    if secs >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(secs as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs()))
    }
}

/// Convert Windows FILETIME / NT time (100-ns intervals since 1601-01-01 UTC) to `SystemTime`.
pub fn nt_time_to_system_time(ticks: u64) -> Option<SystemTime> {
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    if ticks == 0 {
        return None;
    }
    let unix_100ns = ticks.checked_sub(EPOCH_DIFF_100NS)?;
    let secs = unix_100ns / 10_000_000;
    let nanos = ((unix_100ns % 10_000_000) * 100) as u32;
    UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
}

/// Convert a local-time calendar date/time (as stored in ZIP MS-DOS headers) into UTC `SystemTime`,
/// matching WinRAR and Windows Explorer behavior.
pub fn local_datetime_to_system_time(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<SystemTime> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{
            SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime,
        };
        if !(1601..=30827).contains(&year)
            || !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }
        let local = SYSTEMTIME {
            wYear: year as u16,
            wMonth: month as u16,
            wDayOfWeek: 0,
            wDay: day as u16,
            wHour: hour as u16,
            wMinute: minute as u16,
            wSecond: second as u16,
            wMilliseconds: 0,
        };
        let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
        if unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) } != 0 {
            let mut ft = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            if unsafe { SystemTimeToFileTime(&utc, &mut ft) } != 0 {
                let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
                if let Some(st) = nt_time_to_system_time(ticks) {
                    return Some(st);
                }
            }
        }
        utc_datetime_to_system_time(year, month, day, hour, minute, second)
    }
    #[cfg(not(windows))]
    {
        utc_datetime_to_system_time(year, month, day, hour, minute, second)
    }
}

/// Best-effort set modification time on an already-closed file path.
pub fn set_file_mtime(path: &Path, mtime: SystemTime) {
    let lp = win_long_path(path);
    if let Ok(f) = OpenOptions::new().write(true).open(&lp) {
        let _ = f.set_modified(mtime);
    }
}

/// Retry an I/O operation with short exponential backoff when Windows reports transient
/// antivirus/indexer locks (`ERROR_SHARING_VIOLATION` = 32, `ERROR_LOCK_VIOLATION` = 33,
/// or brief `ERROR_ACCESS_DENIED` = 5 during rename/delete).
pub fn retry_transient_io<T, F: FnMut() -> io::Result<T>>(mut op: F) -> io::Result<T> {
    #[cfg(windows)]
    {
        const LOCK_BACKOFF_MS: &[u64] = &[10, 25, 50, 100, 200, 400, 800, 1000];
        const ACCESS_BACKOFF_MS: &[u64] = &[10, 25, 50, 100, 200];
        let mut attempt = 0usize;
        loop {
            match op() {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let schedule = match e.raw_os_error() {
                        Some(32 | 33) => Some(LOCK_BACKOFF_MS),
                        Some(5) => Some(ACCESS_BACKOFF_MS),
                        _ => None,
                    };
                    if let Some(ms_list) = schedule
                        && attempt < ms_list.len()
                    {
                        std::thread::sleep(Duration::from_millis(ms_list[attempt]));
                        attempt += 1;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        op()
    }
}

/// Rename a file using Windows `\\?\` long-path handling and transient-lock retry backoff.
pub fn rename_retry(from: &Path, to: &Path) -> io::Result<()> {
    let lf = win_long_path(from);
    let lt = win_long_path(to);
    retry_transient_io(|| std::fs::rename(&lf, &lt))
}

/// Remove a file using Windows `\\?\` long-path handling and transient-lock retry backoff.
pub fn remove_file_retry(path: &Path) -> io::Result<()> {
    let lp = win_long_path(path);
    retry_transient_io(|| match std::fs::remove_file(&lp) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    })
}

/// Open a file read-only with `FILE_FLAG_SEQUENTIAL_SCAN` on Windows for fast verification reads.
pub fn open_sequential_ro(path: &Path) -> io::Result<File> {
    let lp = win_long_path(path);
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        opts.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    }
    opts.open(&lp)
}

/// Open an archive file read-write so we can truncate and/or hole-punch it.
pub fn open_archive_rw(path: &Path) -> Result<File> {
    let lp = win_long_path(path);
    if !lp.exists() {
        return Err(MeltzipError::NotFound(path.to_path_buf()));
    }
    let meta = std::fs::metadata(&lp)?;
    if meta.permissions().readonly() {
        return Err(MeltzipError::ReadOnlyArchive(path.to_path_buf()));
    }
    let file = retry_transient_io(|| {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
            opts.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
        }
        opts.open(&lp)
    })?;
    Ok(file)
}

/// Truncate an open source archive to `new_len`.
/// Note: We intentionally do NOT call `FlushFileBuffers` (`sync_all`) on the *source* archive.
/// We never write payload data into the source archive, and the extracted output + journal are
/// already persisted via `sync_all()` *before* calling truncate. If power fails before the shrink
/// hits NAND, the archive is simply slightly longer on resume and `journal.completed` still skips
/// those entries safely. Skipping `FlushFileBuffers` here avoids draining huge dirty copy caches.
pub fn truncate_and_sync(file: &File, new_len: u64) -> io::Result<()> {
    file.set_len(new_len)?;
    Ok(())
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_STANDARD_INFO, FileStandardInfo, GetDiskFreeSpaceExW, GetFileInformationByHandleEx,
        GetVolumeInformationW, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA,
    };

    const FILE_SUPPORTS_SPARSE_FILES: u32 = 0x0000_0040;

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn wide_buf_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        std::ffi::OsString::from_wide(&buf[..len])
            .to_string_lossy()
            .into_owned()
    }

    pub fn query_volume_info(path: &Path) -> io::Result<VolumeInfo> {
        // Resolve an existing ancestor if `path` doesn't exist yet (e.g. new output dir).
        let mut probe = path;
        while !probe.exists() {
            match probe.parent() {
                Some(p) if !p.as_os_str().is_empty() => probe = p,
                _ => {
                    probe = Path::new(".");
                    break;
                }
            }
        }
        let abs = std::fs::canonicalize(probe)?;
        // Strip extended-length `\\?\` prefix for GetVolumePathNameW compatibility.
        let abs_str = abs.to_string_lossy();
        let clean = abs_str.strip_prefix(r"\\?\").unwrap_or(&abs_str);
        let wide_path = to_wide_null(OsStr::new(clean));

        let mut root_buf = vec![0u16; 1024];
        let ok = unsafe {
            GetVolumePathNameW(wide_path.as_ptr(), root_buf.as_mut_ptr(), root_buf.len() as u32)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let volume_root = wide_buf_to_string(&root_buf);

        let mut fs_name_buf = vec![0u16; 256];
        let mut fs_flags: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                root_buf.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut fs_flags,
                fs_name_buf.as_mut_ptr(),
                fs_name_buf.len() as u32,
            )
        };
        let filesystem = if ok != 0 {
            wide_buf_to_string(&fs_name_buf)
        } else {
            "UNKNOWN".to_string()
        };
        let supports_sparse = ok != 0 && (fs_flags & FILE_SUPPORTS_SPARSE_FILES) != 0;

        let mut free_avail: u64 = 0;
        let mut total: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                root_buf.as_ptr(),
                &mut free_avail,
                &mut total,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(VolumeInfo {
            filesystem,
            supports_sparse,
            supports_truncate: true,
            available_bytes: free_avail,
            total_bytes: total,
            volume_root,
        })
    }

    /// Mark an open writable file as sparse so `FSCTL_SET_ZERO_DATA` actually frees clusters.
    pub fn mark_sparse(file: &File) -> io::Result<()> {
        let handle = file.as_raw_handle() as HANDLE;
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Punch a zeroed sparse hole covering `[aligned_start, aligned_end)`.
    /// Returns the number of bytes actually deallocated (0 if the aligned range is empty).
    pub fn punch_hole_aligned(file: &File, start: u64, end: u64) -> io::Result<u64> {
        let a_start = align_up(start, SPARSE_ALIGN_BYTES);
        let a_end = align_down(end, SPARSE_ALIGN_BYTES);
        if a_end <= a_start {
            return Ok(0);
        }
        let info = FILE_ZERO_DATA_INFORMATION {
            FileOffset: a_start as i64,
            BeyondFinalZero: a_end as i64,
        };
        let handle = file.as_raw_handle() as HANDLE;
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_SET_ZERO_DATA,
                (&info as *const FILE_ZERO_DATA_INFORMATION).cast(),
                std::mem::size_of::<FILE_ZERO_DATA_INFORMATION>() as u32,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(a_end - a_start)
        }
    }

    /// Query actual allocated bytes on disk for an open file (reflects sparse holes).
    pub fn allocated_size(file: &File) -> io::Result<u64> {
        let handle = file.as_raw_handle() as HANDLE;
        let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStandardInfo,
                (&mut info as *mut FILE_STANDARD_INFO).cast(),
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(info.AllocationSize.max(0) as u64)
        }
    }
}

#[cfg(not(windows))]
mod win {
    use super::*;

    pub fn query_volume_info(_path: &Path) -> io::Result<VolumeInfo> {
        Ok(VolumeInfo {
            filesystem: "UNKNOWN".to_string(),
            supports_sparse: false,
            supports_truncate: true,
            available_bytes: u64::MAX / 2,
            total_bytes: u64::MAX / 2,
            volume_root: "/".to_string(),
        })
    }

    pub fn mark_sparse(_file: &File) -> io::Result<()> {
        Ok(())
    }

    pub fn punch_hole_aligned(_file: &File, _start: u64, _end: u64) -> io::Result<u64> {
        Ok(0)
    }

    pub fn allocated_size(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.len())
    }
}

pub use win::{allocated_size, mark_sparse, punch_hole_aligned, query_volume_info};

/// Check whether `archive` and `output_dir` reside on the same volume.
pub fn same_volume(archive: &Path, output_dir: &Path) -> bool {
    match (query_volume_info(archive), query_volume_info(output_dir)) {
        (Ok(a), Ok(b)) => a.volume_root.eq_ignore_ascii_case(&b.volume_root),
        _ => false,
    }
}

/// Atomically write `bytes` to `target` using a sibling temp file + optional `sync_all` + rename.
/// On Windows, `std::fs::rename` uses `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`.
pub fn atomic_write_opt(target: &Path, bytes: &[u8], fsync: bool) -> io::Result<()> {
    use std::io::Write;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?
        .to_string_lossy();
    let tmp_path = parent.join(format!("{file_name}.tmp.{}", std::process::id()));
    let lp_tmp = win_long_path(&tmp_path);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&lp_tmp)?;
        f.write_all(bytes)?;
        if fsync {
            f.sync_all()?;
        }
    }
    rename_retry(&tmp_path, target)?;
    Ok(())
}

/// Atomically write and `sync_all()` `bytes` to `target`.
pub fn atomic_write(target: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_opt(target, bytes, true)
}
