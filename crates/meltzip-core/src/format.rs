use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, MeltzipError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    Zip,
    SevenZ,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    Rar4,
    Rar5,
}

impl ArchiveFormat {
    pub fn is_tar_family(self) -> bool {
        matches!(
            self,
            Self::Tar | Self::TarGz | Self::TarBz2 | Self::TarXz | Self::TarZst
        )
    }

    pub fn is_rar_family(self) -> bool {
        matches!(self, Self::Rar4 | Self::Rar5)
    }

    pub fn short_name(self) -> &'static str {
        match self {
            Self::Zip => "ZIP",
            Self::SevenZ => "7z",
            Self::Tar => "TAR",
            Self::TarGz => "TAR.GZ",
            Self::TarBz2 => "TAR.BZ2",
            Self::TarXz => "TAR.XZ",
            Self::TarZst => "TAR.ZST",
            Self::Rar4 => "RAR4",
            Self::Rar5 => "RAR5",
        }
    }

    fn same_family(self, other: Self) -> bool {
        self == other || (self.is_rar_family() && other.is_rar_family())
    }
}

impl fmt::Display for ArchiveFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.short_name())
    }
}

/// Detect format hint from filename extension (handling compound `.tar.*` and split suffixes).
pub fn format_from_extension(path: &Path) -> Option<ArchiveFormat> {
    let raw_name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    // Strip trailing split suffixes like `.001` when inspecting base extension.
    let name = strip_numeric_split_suffix(&raw_name).unwrap_or(&raw_name);

    if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(ArchiveFormat::TarGz)
    } else if name.ends_with(".tar.bz2") || name.ends_with(".tbz2") || name.ends_with(".tbz") {
        Some(ArchiveFormat::TarBz2)
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        Some(ArchiveFormat::TarXz)
    } else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
        Some(ArchiveFormat::TarZst)
    } else if name.ends_with(".tar") {
        Some(ArchiveFormat::Tar)
    } else if name.ends_with(".zip") {
        Some(ArchiveFormat::Zip)
    } else if name.ends_with(".7z") {
        Some(ArchiveFormat::SevenZ)
    } else if name.ends_with(".rar") || is_old_rar_volume_ext(name) {
        Some(ArchiveFormat::Rar5) // Family hint; magic bytes distinguish RAR4 vs RAR5.
    } else {
        None
    }
}

fn strip_numeric_split_suffix(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    if ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()) {
        Some(stem)
    } else {
        None
    }
}

fn is_old_rar_volume_ext(name: &str) -> bool {
    if let Some((_, ext)) = name.rsplit_once('.') {
        let b = ext.as_bytes();
        return b.len() == 3 && b[0] == b'r' && b[1].is_ascii_digit() && b[2].is_ascii_digit();
    }
    false
}

/// Detect format strictly from the first up to 512 bytes of an archive.
pub fn format_from_magic(buf: &[u8]) -> Option<ArchiveFormat> {
    // 7z: 37 7A BC AF 27 1C
    if buf.len() >= 6 && buf[..6] == [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C] {
        return Some(ArchiveFormat::SevenZ);
    }
    // RAR5: 52 61 72 21 1A 07 01 00
    if buf.len() >= 8 && buf[..8] == [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00] {
        return Some(ArchiveFormat::Rar5);
    }
    // RAR4: 52 61 72 21 1A 07 00
    if buf.len() >= 7 && buf[..7] == [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00] {
        return Some(ArchiveFormat::Rar4);
    }
    // ZIP: PK\x03\x04 (local header), PK\x05\x06 (empty EOCD), PK\x07\x08 (spanned)
    if buf.len() >= 4
        && (buf[..4] == [0x50, 0x4B, 0x03, 0x04]
            || buf[..4] == [0x50, 0x4B, 0x05, 0x06]
            || buf[..4] == [0x50, 0x4B, 0x07, 0x08])
    {
        return Some(ArchiveFormat::Zip);
    }
    // GZIP: 1F 8B
    if buf.len() >= 2 && buf[..2] == [0x1F, 0x8B] {
        return Some(ArchiveFormat::TarGz);
    }
    // BZIP2: BZh
    if buf.len() >= 3 && &buf[..3] == b"BZh" {
        return Some(ArchiveFormat::TarBz2);
    }
    // XZ: FD 37 7A 58 5A 00
    if buf.len() >= 6 && buf[..6] == [0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00] {
        return Some(ArchiveFormat::TarXz);
    }
    // ZSTD: 28 B5 2F FD
    if buf.len() >= 4 && buf[..4] == [0x28, 0xB5, 0x2F, 0xFD] {
        return Some(ArchiveFormat::TarZst);
    }
    // TAR (USTAR / GNU tar): "ustar" at offset 257
    if buf.len() >= 262 && &buf[257..262] == b"ustar" {
        return Some(ArchiveFormat::Tar);
    }
    // Older V7 tar heuristic: valid octal checksum over first 512 bytes (and non-zero header).
    if buf.len() >= 512 && is_valid_tar_header_checksum(&buf[..512]) {
        return Some(ArchiveFormat::Tar);
    }
    None
}

fn is_valid_tar_header_checksum(header: &[u8]) -> bool {
    if header.iter().all(|&b| b == 0) {
        return false;
    }
    let chksum_field = &header[148..156];
    let s = match std::str::from_utf8(chksum_field) {
        Ok(v) => v.trim_matches(|c: char| c == '\0' || c == ' '),
        Err(_) => return false,
    };
    if s.is_empty() {
        return false;
    }
    let expected = match u32::from_str_radix(s, 8) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mut sum: u32 = 0;
    for (i, &b) in header.iter().enumerate() {
        sum += if (148..156).contains(&i) {
            b' ' as u32
        } else {
            b as u32
        };
    }
    sum == expected
}

/// Detect the format of `path`, rejecting 0-byte files and mismatched headers clearly.
pub fn detect_format(path: &Path) -> Result<ArchiveFormat> {
    if !path.exists() {
        return Err(MeltzipError::NotFound(path.to_path_buf()));
    }
    let meta = std::fs::metadata(path)?;
    if meta.len() == 0 {
        return Err(MeltzipError::EmptyArchive(path.to_path_buf()));
    }
    let mut file = File::open(path)?;
    let mut buf = [0u8; 512];
    let n = file.read(&mut buf)?;
    if n == 0 {
        return Err(MeltzipError::EmptyArchive(path.to_path_buf()));
    }

    let ext_hint = format_from_extension(path);
    let magic = format_from_magic(&buf[..n]);

    match (ext_hint, magic) {
        (Some(exp), Some(act)) if exp.same_family(act) => Ok(act),
        (Some(exp), Some(act)) => Err(MeltzipError::FormatMismatch {
            path: path.to_path_buf(),
            expected: exp.short_name().to_string(),
            actual: act.short_name().to_string(),
        }),
        (Some(exp), None) => {
            // Note: empty tar archive (1024 zero bytes) has no ustar magic.
            if exp == ArchiveFormat::Tar && buf[..n].iter().all(|&b| b == 0) {
                return Ok(ArchiveFormat::Tar);
            }
            let preview: String = buf[..n.min(8)]
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" ");
            Err(MeltzipError::FormatMismatch {
                path: path.to_path_buf(),
                expected: exp.short_name().to_string(),
                actual: format!("unrecognized header ({preview})"),
            })
        }
        (None, Some(act)) => Ok(act),
        (None, None) => Err(MeltzipError::UnsupportedFormat(path.to_path_buf())),
    }
}

/// Discover all ordered volumes of a split archive set given any volume path.
/// Returns a 1-element vec containing `path` for normal single-file archives.
pub fn discover_volumes(path: &Path) -> Result<Vec<PathBuf>> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| MeltzipError::NotFound(path.to_path_buf()))?
        .to_string_lossy()
        .to_string();
    let lower = file_name.to_ascii_lowercase();

    // Case 1: `.001`, `.002`, ...
    if let Some((stem, ext)) = file_name.rsplit_once('.')
        && ext.len() == 3
        && ext.bytes().all(|b| b.is_ascii_digit())
    {
        let mut vols = Vec::new();
        for idx in 1u32..=9999 {
            let candidate = parent.join(format!("{stem}.{idx:03}"));
            if candidate.exists() {
                vols.push(candidate);
            } else {
                break;
            }
        }
        if !vols.is_empty() {
            return Ok(vols);
        }
    }

    // Case 2: `.part1.rar`, `.part01.rar`, `.part001.rar`
    if lower.ends_with(".rar")
        && let Some(without_rar) = file_name.get(..file_name.len() - 4)
        && let Some(part_pos) = without_rar.to_ascii_lowercase().rfind(".part")
    {
        let digits = &without_rar[part_pos + 5..];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let prefix = &without_rar[..part_pos + 5];
            let width = digits.len();
            let mut vols = Vec::new();
            for idx in 1u32..=99999 {
                let candidate = parent.join(format!("{prefix}{idx:0width$}.rar"));
                if candidate.exists() {
                    vols.push(candidate);
                } else {
                    break;
                }
            }
            if !vols.is_empty() {
                return Ok(vols);
            }
        }
    }

    // Case 3: Old-style RAR `.rar`, `.r00`, `.r01`, ...
    if (lower.ends_with(".rar") || is_old_rar_volume_ext(&lower))
        && let Some((stem, _)) = file_name.rsplit_once('.')
    {
        let first = parent.join(format!("{stem}.rar"));
        let second = parent.join(format!("{stem}.r00"));
        if first.exists() && second.exists() {
            let mut vols = vec![first];
            for idx in 0u32..=999 {
                let candidate = parent.join(format!("{stem}.r{idx:02}"));
                if candidate.exists() {
                    vols.push(candidate);
                } else {
                    break;
                }
            }
            return Ok(vols);
        }
    }

    Ok(vec![path.to_path_buf()])
}
