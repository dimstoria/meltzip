# MeltZip

A crash-safe, **in-place** archive extractor written in **pure Rust**, targeting Windows (CLI + Slint desktop GUI + Windows Explorer context menu). Inspired by [HatchZip](https://github.com/xevrion/hatchzip).

Instead of requiring double the disk space (archive + extracted contents), `meltzip` progressively shrinks and deletes the source archive as files are safely flushed and verified.

## Supported Formats
- **ZIP** (Store, Deflate, Bzip2, LZMA, XZ, PPMd, AES) — *reverse truncation* + mid-entry NTFS hole-punching for huge stored files.
- **7z** (Copy, LZMA, LZMA2, Bzip2, Deflate, PPMd, AES-256) — block-level *reverse truncation*, plus LZMA2 dictionary-reset restart-point scanning, progressive hole-punching, and **lossless mid-solid-block resume** from saved restart points on large solid blocks (≥ 512 MiB).
- **TAR** (`.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`, `.tar.xz`/`.txz`, `.tar.zst`/`.tzst`) — forward extraction with NTFS sparse *hole-punching* (`FSCTL_SET_ZERO_DATA`), including **mid-entry hole-punching** for huge single files. Uncompressed `.tar` supports full crash-resume (even mid-file).
- **RAR** (RAR4 & RAR5 via pure-Rust `unrar-rs`) — *reverse truncation* with cached headers for non-solid RAR (resumable, works on FAT32/exFAT too); forward + NTFS hole-punching for solid RAR; supports multi-volume encrypted headers (`-hp`).
- **Split archives** — `.001`/`.002`..., `.part1.rar`/`.part2.rar`..., and `.rar`/`.r00`...

## Safety Features
- **Tail/header sidecar (`.meltzip-tail`)** saved before truncation so parsers and resume can read indices without the original tail.
- **Crash-safety journal (`.meltzip-journal`)** written atomically (`write` + `sync_all` + `rename`) with multi-tier BLAKE3 prefix fingerprints (64 KiB, 4 KiB, 32 B) and `output_dir` verification. Re-running `meltzip extract` resumes automatically; `meltzip check` inspects pending resume status.
- **Graceful `Ctrl+C` handling** — finishes the current file/chunk and journal save safely before exiting (press `Ctrl+C` twice to force terminate).
- **Crash-safety & speed modes**: by default, `meltzip` calls `FlushFileBuffers` (`sync_all`) on extracted files and journals before truncating (power-loss safe). Pass `--fast` (`--no-fsync`) to use OS-cached writes like WinRAR/`tar.exe` — still safe against `Ctrl+C`, app crashes, and antivirus quarantine via journal + BLAKE3 read-back, while running **~3× faster than WinRAR** on typical archives (sudden physical power loss may lose in-flight files not yet flushed by Windows).
- **Adaptive parallel ZIP extraction**: automatically uses up to 4 lock-free worker threads when free disk space is plentiful (capped at `min(256 MiB, free/4)` in-flight), falling back to 1 thread when disk space is tight (or pass `-t 1` for minimum possible peak disk usage).
- **Safe overwrite policy** — refuses to overwrite existing files by default (exit code `9`; identical-hash files during crash resume are accepted). Pass `--overwrite` or `--skip-existing` to customize.
- **Post-extraction read-back verification**: every extracted file is flushed, renamed to its final path, re-opened with `FILE_FLAG_SEQUENTIAL_SCAN`, and re-hashed with BLAKE3 *before* any archive bytes are truncated (catching antivirus quarantine or silent tampering).
- **`--skip-damaged`**: skips corrupt entries (including corrupt ZIP local headers/codecs), saves partially decoded bytes as `NAME.damaged`, writes `meltzip-damaged-entries.txt`, and exits with code `6`.
- **Strict format & path validation**: rejects 0-byte archives, extension/header mismatches, Zip-Slip (`..`), drive prefixes, alternate data streams (`:`), Windows reserved device names (`CON`, `NUL`, `COM1`, etc.), archive/sidecar self-overwrite, and older duplicate entries during reverse extraction; safely skips symlinks/hardlinks; supports Windows `\\?\` long paths (`> 260` chars) and preserves file `mtime` (disable with `--no-mtime`).

## Usage

```powershell
# Inspect archive, peak space estimate, and 7z solid block restart points (read-only)
meltzip check archive.7z -o .\out
meltzip check archive.7z -o .\out --json

# List entries (read-only)
meltzip list archive.zip

# Extract in place (prompts for confirmation unless -y/--yes is passed)
meltzip extract archive.zip -o .\out -y
meltzip extract archive.rar -o .\out --ask-password
meltzip extract archive.7z  -o .\out --skip-damaged --overwrite -y
```

## Desktop GUI, Installer & Windows Explorer Context Menu (`meltzip-gui`)

Build the standalone GUI or the Windows installer (via Inno Setup 6):

```powershell
cargo build --release -p meltzip-gui -p meltzip-cli
& "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe" .\installer\meltzip.iss
# Output: .\dist\meltzip-setup-0.1.0.exe (per-user, zero Admin/UAC)
```

Running `meltzip-setup-0.1.0.exe` installs `meltzip-gui.exe` and `meltzip.exe` to `%LocalAppData%\Programs\meltzip`, creates a Start Menu shortcut, registers the Explorer right-click menu automatically, and removes it automatically on uninstall from Windows Settings.

Alternatively, run `.\target\release\meltzip-gui.exe` directly:

- **Right-click menu (zero Admin / UAC)**: click **Pasang Menu Klik Kanan** inside `meltzip-gui` (or run `Start-Process -Wait .\target\release\meltzip-gui.exe -ArgumentList '--install-menu'`, and `--uninstall-menu` to remove).
- Registers a cascading **MeltZip (In-Place)** submenu (`Ekstrak di sini...`, `Ekstrak ke folder...`, `Buka di MeltZip...`) under `HKCU\Software\Classes\SystemFileAssociations\.<ext>\shell\meltzip` for `.zip`, `.7z`, `.rar`, `.tar`, `.gz`, `.tgz`, `.bz2`, `.tbz2`, `.tbz`, `.xz`, `.txz`, `.zst`, `.tzst`, `.001`, and `.r00`.
- Selecting a menu item always opens the GUI preview window first — it never deletes an archive silently without clicking **Ekstrak In-Place**.
- **Windows 11 note**: `HKCU\Software\Classes` menus appear directly on Windows 10 and under **Show more options (`Shift + Right-Click`)** on Windows 11. Appearing in the top-level Windows 11 menu requires a signed MSIX sparse package with a COM `IExplorerCommand` DLL.

## Exit Codes
| Code | Meaning |
|------|---------|
| `0` | Success |
| `1` | General error |
| `2` | Invalid/empty archive or format mismatch |
| `3` | Insufficient disk space |
| `4` | Post-extraction verification failed (halted before cutting archive) |
| `5` | Resume journal mismatch |
| `6` | Completed with `--skip-damaged` (at least one entry was damaged) |
| `7` | Unsafe path rejected |
| `8` | Password required or incorrect |
| `9` | Destination file already exists (without `--overwrite` / `--skip-existing`) |
| `130` | Interrupted gracefully (e.g. `Ctrl+C`); progress saved for resume |

## License
Workspace source code (`meltzip-core`, `meltzip-cli`, `meltzip-gui`) is licensed under the [MIT License](LICENSE) (Copyright © 2026 DmsLabs).

### Third-Party Notices
- **GUI ([Slint](https://slint.dev/))**: Compiled `meltzip-gui` binaries link against Slint, which is licensed under `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`. Distributed desktop binaries may use either the GPLv3 license (with source available) or Slint's free Royalty-free license (crediting Slint). `meltzip-core` and `meltzip-cli` do not depend on Slint.
- **Installer ([Inno Setup](https://jrsoftware.org/isinfo.php))**: The Windows setup script (`installer/meltzip.iss`) compiles with Inno Setup 6 (free for personal/non-commercial use; check Inno Setup's license for commercial distribution).
- **RAR extraction ([`unrar-rs`](https://crates.io/crates/unrar-rs))**: Per its UnRAR license notice:
> UnRAR source code may be used in any software to handle RAR archives without limitations free of charge, but cannot be used to develop RAR (WinRAR) compatible archiver and to re-create RAR compression algorithm, which is proprietary.
