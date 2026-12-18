use std::path::{Component, Path, PathBuf};

use crate::error::{Result, MeltzipError};

/// Windows reserved DOS device names (case-insensitive, even with an extension like `CON.txt`).
const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate and resolve an archive entry's relative path inside `dest_root`.
/// Rejects absolute paths, drive prefixes (`C:`), `..` traversal, NUL bytes,
/// trailing dots/spaces (Windows normalization hazard), and DOS reserved names.
pub fn safe_join(dest_root: &Path, entry_name: &str) -> Result<PathBuf> {
    if entry_name.is_empty() || entry_name.contains('\0') {
        return Err(MeltzipError::UnsafePath(entry_name.to_string()));
    }

    // Normalize both `/` and `\` uniformly so Unix-style archives can't sneak backslashes past checks.
    let normalized = entry_name.replace('\\', "/");

    if normalized.starts_with('/') {
        return Err(MeltzipError::UnsafePath(entry_name.to_string()));
    }

    let mut out = PathBuf::from(dest_root);
    let mut pushed = 0usize;

    for raw_seg in normalized.split('/') {
        if raw_seg.is_empty() || raw_seg == "." {
            continue;
        }
        if raw_seg == ".." {
            return Err(MeltzipError::UnsafePath(entry_name.to_string()));
        }
        // Reject Windows drive letters (`C:`) or alternate data streams (`file.txt:stream`).
        if raw_seg.contains(':') {
            return Err(MeltzipError::UnsafePath(entry_name.to_string()));
        }
        // Reject invalid Windows filename characters and control chars.
        if raw_seg
            .chars()
            .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(MeltzipError::UnsafePath(entry_name.to_string()));
        }
        // Trailing dot or space gets silently stripped by Win32 and can alias reserved names.
        if raw_seg.ends_with('.') || raw_seg.ends_with(' ') {
            return Err(MeltzipError::UnsafePath(entry_name.to_string()));
        }
        let stem = raw_seg.split('.').next().unwrap_or(raw_seg);
        if WINDOWS_RESERVED
            .iter()
            .any(|&r| r.eq_ignore_ascii_case(stem))
        {
            return Err(MeltzipError::UnsafePath(entry_name.to_string()));
        }

        // Double-check via Rust's Path component parser.
        let p = Path::new(raw_seg);
        match p.components().collect::<Vec<_>>().as_slice() {
            [Component::Normal(os)] => {
                out.push(os);
                pushed += 1;
            }
            _ => return Err(MeltzipError::UnsafePath(entry_name.to_string())),
        }
    }

    if pushed == 0 {
        // Entry was just `.` or `./`
        return Ok(dest_root.to_path_buf());
    }

    Ok(out)
}

/// Produce a sibling path with an appended suffix (e.g. `.meltzip-part` or `.damaged`).
pub fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Normalize a filesystem path for identity comparison (absolute, stripped `\\?\`,
/// forward slashes normalized to `\`, and lowercased on Windows).
pub fn normalize_for_compare(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    #[cfg(windows)]
    {
        stripped
            .replace('/', r"\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped.trim_end_matches('/').to_string()
    }
}

/// Reject `dest` if it resolves to any protected path (the archive volumes or sidecars).
pub fn check_not_protected(dest: &Path, protected_keys: &[String]) -> Result<()> {
    let key = normalize_for_compare(dest);
    if protected_keys.iter().any(|p| p == &key) {
        return Err(MeltzipError::SelfOverwrite(dest.to_path_buf()));
    }
    Ok(())
}
