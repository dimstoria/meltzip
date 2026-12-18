//! Windows Explorer cascading right-click context menu integration.
//!
//! Registers under `HKCU\Software\Classes\SystemFileAssociations\.<ext>\shell\meltzip`
//! so zero administrator privileges (UAC) and zero code signing are required.
//! On Windows 10 the submenu appears directly on right-click; on Windows 11 it
//! appears under **Show more options** (`Shift + Right-Click`).

use std::path::Path;

/// Archive extensions registered with Windows Explorer (matching `meltzip-core`).
pub const EXTENSIONS: &[&str] = &[
    "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "tbz2", "tbz", "xz", "txz", "zst", "tzst",
    "001", "r00",
];

const ASSOC_PREFIX: &str = r"Software\Classes\SystemFileAssociations";
const MENU_KEY: &str = "meltzip";
const MENU_LABEL: &str = "MeltZip (In-Place)";

struct SubCommandSpec {
    key: &'static str,
    label: &'static str,
    extra_arg: &'static str,
}

const SUBCOMMANDS: &[SubCommandSpec] = &[
    SubCommandSpec {
        key: "01_here",
        label: "Ekstrak di sini...",
        extra_arg: " --here",
    },
    SubCommandSpec {
        key: "02_folder",
        label: "Ekstrak ke folder...",
        extra_arg: " --to-folder",
    },
    SubCommandSpec {
        key: "03_open",
        label: "Buka di MeltZip...",
        extra_arg: "",
    },
];

/// Strip the extended-length `\\?\` prefix because Windows Explorer shell `command`
/// strings expect a standard Win32 path.
pub fn format_exe_for_shell(exe_path: &Path) -> String {
    let abs = std::path::absolute(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
    let raw = abs.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        raw.into_owned()
    }
}

fn format_shell_command(exe_str: &str, extra_arg: &str) -> String {
    format!("\"{exe_str}\" \"%1\"{extra_arg}")
}

#[cfg(windows)]
mod imp {
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
    };
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegOpenKeyExW, RegSetValueExW,
    };

    use super::{
        ASSOC_PREFIX, EXTENSIONS, MENU_KEY, MENU_LABEL, SUBCOMMANDS, format_exe_for_shell,
        format_shell_command,
    };

    struct RegKey(HKEY);

    impl Drop for RegKey {
        fn drop(&mut self) {
            // SAFETY: `self.0` was opened or created by `RegOpenKeyExW` / `RegCreateKeyExW`.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn create_key(subkey: &str) -> Result<RegKey, String> {
        let wide = to_wide(subkey);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated UTF-16 and outlives the call; `hkey` is valid for writes.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide.as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                ptr::null(),
                &mut hkey,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("Gagal membuat key registry `{subkey}` (kode {status})"));
        }
        Ok(RegKey(hkey))
    }

    fn set_sz(key: &RegKey, name: Option<&str>, value: &str) -> Result<(), String> {
        let wide_name = name.map(to_wide);
        let name_ptr = wide_name.as_ref().map_or(ptr::null(), Vec::as_ptr);
        let wide_val = to_wide(value);
        let byte_len = u32::try_from(wide_val.len() * std::mem::size_of::<u16>())
            .map_err(|_| "Nilai registry terlalu panjang".to_string())?;
        // SAFETY: `name_ptr` is NULL or NUL-terminated UTF-16; `wide_val` is valid for `byte_len` bytes.
        let status = unsafe {
            RegSetValueExW(
                key.0,
                name_ptr,
                0,
                REG_SZ,
                wide_val.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "Gagal menulis nilai registry `{}` (kode {status})",
                name.unwrap_or("(Default)")
            ));
        }
        Ok(())
    }

    fn root_subkey(ext: &str) -> String {
        format!(r"{ASSOC_PREFIX}\.{ext}\shell\{MENU_KEY}")
    }

    pub fn is_installed() -> bool {
        let subkey = root_subkey("zip");
        let wide = to_wide(&subkey);
        let mut hkey: HKEY = ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated UTF-16 and outlives the call.
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide.as_ptr(), 0, KEY_READ, &mut hkey) };
        if status == ERROR_SUCCESS {
            let _guard = RegKey(hkey);
            true
        } else {
            false
        }
    }

    pub fn install(exe_path: &Path) -> Result<usize, String> {
        let exe_str = format_exe_for_shell(exe_path);
        let icon_val = format!("{exe_str},0");
        for &ext in EXTENSIONS {
            let base = root_subkey(ext);
            let root = create_key(&base)?;
            set_sz(&root, Some("MUIVerb"), MENU_LABEL)?;
            set_sz(&root, Some("Icon"), &icon_val)?;
            // Empty `SubCommands` tells Windows Explorer to load nested `shell\*` entries.
            set_sz(&root, Some("SubCommands"), "")?;

            for spec in SUBCOMMANDS {
                let item_path = format!(r"{base}\shell\{}", spec.key);
                let item_key = create_key(&item_path)?;
                set_sz(&item_key, Some("MUIVerb"), spec.label)?;

                let cmd_path = format!(r"{item_path}\command");
                let cmd_key = create_key(&cmd_path)?;
                let cmd = format_shell_command(&exe_str, spec.extra_arg);
                set_sz(&cmd_key, None, &cmd)?;
            }
        }
        Ok(EXTENSIONS.len())
    }

    pub fn uninstall() -> Result<usize, String> {
        let mut removed = 0usize;
        for &ext in EXTENSIONS {
            let base = root_subkey(ext);
            let wide = to_wide(&base);
            // SAFETY: `wide` is NUL-terminated UTF-16 and outlives the call.
            let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr()) };
            if status == ERROR_SUCCESS {
                removed += 1;
            } else if status != ERROR_FILE_NOT_FOUND && status != ERROR_PATH_NOT_FOUND {
                return Err(format!("Gagal menghapus key registry `{base}` (kode {status})"));
            }
        }
        Ok(removed)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    pub fn is_installed() -> bool {
        false
    }

    pub fn install(_exe_path: &Path) -> Result<usize, String> {
        Err("Menu klik kanan Windows Explorer hanya tersedia di Windows.".to_string())
    }

    pub fn uninstall() -> Result<usize, String> {
        Err("Menu klik kanan Windows Explorer hanya tersedia di Windows.".to_string())
    }
}

pub use imp::{install, is_installed, uninstall};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_command_quotes_paths_with_spaces() {
        let cmd = format_shell_command(r"C:\Program Files\MeltZip\meltzip-gui.exe", " --here");
        assert_eq!(
            cmd,
            "\"C:\\Program Files\\MeltZip\\meltzip-gui.exe\" \"%1\" --here"
        );
    }

    #[test]
    fn strips_verbatim_prefix() {
        let plain = format_exe_for_shell(Path::new(r"\\?\C:\meltzip\meltzip-gui.exe"));
        assert_eq!(plain, r"C:\meltzip\meltzip-gui.exe");

        let unc = format_exe_for_shell(Path::new(r"\\?\UNC\server\share\meltzip-gui.exe"));
        assert_eq!(unc, r"\\server\share\meltzip-gui.exe");
    }
}
