<p align="center">
  <img src="docs/icon.png" alt="MeltZip icon" width="96" height="96" />
</p>

<h1 align="center">MeltZip</h1>

<p align="center">
  A crash-safe, <strong>in-place</strong> archive extractor for Windows built in pure Rust — CLI, Slint desktop GUI, and Windows Explorer right-click integration.
</p>

<p align="center">
  <a href="https://github.com/dimstoria/meltzip/actions/workflows/ci.yml"><img src="https://github.com/dimstoria/meltzip/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/dimstoria/meltzip/releases/latest"><img src="https://img.shields.io/github/v/release/dimstoria/meltzip?display_name=tag" alt="Latest Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License" /></a>
  <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6.svg" alt="Windows x64" />
  <a href="https://slint.dev/"><img src="https://img.shields.io/badge/Made%20with-Slint-2379F4.svg" alt="Made with Slint" /></a>
</p>

<p align="center">
  <a href="https://github.com/dimstoria/meltzip/releases/latest"><strong>⬇ Download MeltZip for Windows (Installer &amp; CLI)</strong></a>
</p>

---

Instead of requiring double the disk space (archive + extracted contents), **MeltZip** progressively shrinks and deletes the source archive as files are safely flushed and verified. Inspired by [HatchZip](https://github.com/xevrion/hatchzip).

> [!WARNING]
> **In-place extraction permanently removes the source archive** as entries are extracted (it does **not** move files to the Recycle Bin). Clicking a Windows Explorer context-menu item always opens the preview window first.

## How It Works

Instead of keeping the full archive until the end, MeltZip saves a tiny index sidecar (`.meltzip-tail` + `.meltzip-journal`), extracts from the **back to the front**, verifies each file with **BLAKE3**, and immediately truncates the freed tail (or punches NTFS sparse holes for forward-only TAR / solid streams):

<p align="center">
  <img src="docs/how-it-works.gif" alt="Animation comparing traditional archive extraction vs MeltZip in-place reverse truncation" />
</p>

<p align="center">
  <sub><a href="docs/how-it-works.mp4">Download HD video (MP4, 1280×680)</a></sub>
</p>

## Benchmark

Measured on a **538.62 MiB** ZIP archive (31 files, NTFS SSD, Windows 11, 3 pre-flushed runs; verified 31/31 files, 0 SHA-256 mismatches, 0 `mtime` diffs):

<p align="center">
  <img src="docs/benchmark.svg" alt="MeltZip vs WinRAR and Windows tar.exe benchmark" />
</p>

## Supported Formats
- **ZIP** (Store, Deflate, Bzip2, LZMA, XZ, PPMd, AES) — *reverse truncation* + mid-entry NTFS hole-punching for huge stored files.
- **7z** (Copy, LZMA, LZMA2, Bzip2, Deflate, PPMd, AES-256) — block-level *reverse truncation*, plus LZMA2 dictionary-reset restart-point scanning, progressive hole-punching, and **lossless mid-solid-block resume** on large solid blocks (≥ 512 MiB).
- **TAR** (`.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`/`.tbz`, `.tar.xz`/`.txz`, `.tar.zst`/`.tzst`) — forward extraction with NTFS sparse *hole-punching* (`FSCTL_SET_ZERO_DATA`), including **mid-entry hole-punching** for huge single files. Uncompressed `.tar` supports full crash-resume (even mid-file).
- **RAR** (RAR4 & RAR5 via pure-Rust `unrar-rs`) — *reverse truncation* with cached headers for non-solid RAR (resumable, works on FAT32/exFAT too); forward + NTFS hole-punching for solid RAR; supports multi-volume encrypted headers (`-hp`).
- **Split archives** — `.001`/`.002`..., `.part1.rar`/`.part2.rar`..., and `.rar`/`.r00`...

## Key Features
- **Zero-dependency Windows binaries**: compiled with static CRT (`+crt-static`) — no `.NET`, no `VCRUNTIME140.dll`, and no external archivers required.
- **Desktop GUI (`meltzip-gui.exe`)**:
  - Native Windows Fluent Light/Dark theme ([Slint](https://slint.dev/)).
  - **Drag-and-drop** archives directly onto the window.
  - **Archive content preview** (*Lihat Isi*) backed by a virtualized `ListView`.
  - **Smooth per-byte progress bar** with live throughput (`MiB/s`) and a shrinking-archive visual gauge.
  - **Peak disk estimation**, 7z solid restart-point summary, automatic password prompt, and pending `.meltzip-journal` resume detection.
  - **Persistent preferences** saved automatically to `%APPDATA%\DmsLabs\MeltZip\settings.json`.
  - Safe close/cancel interception: closing the window mid-extraction saves the journal cleanly for resume.
- **Safety & durability**:
  - Atomic `.meltzip-tail` & `.meltzip-journal` sidecars (`write` + `sync_all` + `rename`) with multi-tier BLAKE3 prefix fingerprints.
  - Default `fsync=on` (`FlushFileBuffers`, power-loss safe); opt-in `--fast` (`--no-fsync`) for OS-cached writes (~3× faster than WinRAR while retaining journal + BLAKE3 read-back).
  - Adaptive parallel ZIP extraction (up to 4 lock-free threads when free space is plentiful, capped at `min(256 MiB, free/4)` in-flight).
  - Post-extraction read-back BLAKE3 verification before cutting archive bytes (catches antivirus quarantine or silent tampering).
  - `--skip-damaged` saves partial entries as `NAME.damaged`, writes `meltzip-damaged-entries.txt`, and exits with code `6`.
  - Safe overwrite policy (default: refuse, exit code `9`), `\\?\` long paths (`> 260` chars), `mtime` preservation (local-to-UTC handled for ZIP DOS timestamps), and strict Zip-Slip / ADS / reserved device-name / self-overwrite rejection.

## Installation & Windows Explorer Context Menu

Download **`meltzip-setup-0.2.0.exe`** from the [latest release](https://github.com/dimstoria/meltzip/releases/latest) and run it (no Administrator privileges required).

It installs `meltzip-gui.exe`, `meltzip.exe`, and `meltzip_shell.dll` to `%LocalAppData%\Programs\MeltZip`, adds a Start Menu shortcut, registers the **MeltZip (In-Place)** cascading right-click submenu for 15 extensions (`.zip`, `.7z`, `.rar`, `.tar`, `.gz`, `.tgz`, `.bz2`, `.tbz2`, `.tbz`, `.xz`, `.txz`, `.zst`, `.tzst`, `.001`, `.r00`), and cleans everything up when uninstalled from **Windows Settings → Apps**.

- **Windows 10**: appears directly on right-click.
- **Windows 11 (default, zero Admin)**: appears under **Show more options (`Shift + Right-Click`)**.
- **Windows 11 top-level menu (optional)**: run `win11\enable-win11-menu.ps1` inside the installation folder to register the included `IExplorerCommand` MSIX sparse package (`DmsLabs.MeltZip`).
  - Release builds without a paid code-signing certificate are signed with an ephemeral self-signed `CN=DmsLabs` certificate (whose private key is discarded immediately after signing); the script asks for Administrator approval once to trust `meltzip-shell.cer` in `LocalMachine\TrustedPeople`.
  - To remove it anytime, run `win11\disable-win11-menu.ps1` (or uninstall MeltZip).

> [!NOTE]
> Because release binaries are currently unsigned (until a trusted code-signing certificate such as SignPath is configured), Windows SmartScreen may display *"Windows protected your PC"* on first launch. Click **More info → Run anyway** after verifying the SHA-256 checksum on the release page.

## CLI Usage

```powershell
# Inspect archive, peak space estimate, and 7z solid block restart points (read-only)
meltzip check archive.7z -o .\out
meltzip check archive.7z -o .\out --json

# List entries (read-only)
meltzip list archive.zip

# Extract in place (prompts for confirmation unless -y/--yes is passed)
meltzip extract archive.zip -o .\out -y
meltzip extract archive.zip -o .\out --fast -y
meltzip extract archive.rar -o .\out --ask-password
meltzip extract archive.7z  -o .\out --skip-damaged --overwrite -y
```

### Exit Codes
| Code | Meaning |
|------|---------|
| `0` | Success |
| `1` | General error |
| `2` | Invalid/empty archive, format mismatch, or invalid CLI arguments |
| `3` | Insufficient disk space |
| `4` | Post-extraction verification failed (halted before cutting archive) |
| `5` | Resume journal mismatch |
| `6` | Completed with `--skip-damaged` (at least one entry was damaged) |
| `7` | Unsafe path rejected |
| `8` | Password required or incorrect |
| `9` | Destination file already exists (without `--overwrite` / `--skip-existing`) |
| `130` | Interrupted gracefully (e.g. `Ctrl+C`); progress saved for resume |

## Building from Source

Requires Rust (edition 2024, MSVC toolchain), Windows 10/11 SDK (`rc.exe`, `makeappx.exe`, `signtool.exe`), and Inno Setup 6 (for the installer):

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --release -p meltzip-core --test stress -- --ignored

cargo build --release -p meltzip-cli -p meltzip-gui -p meltzip-shell
.\installer\build-win11-msix.ps1 -SelfSigned
& "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe" .\installer\meltzip.iss
```

## Privacy, Security & Code Signing
- **Privacy**: MeltZip runs 100% offline with zero telemetry, analytics, or network requests. GUI preferences are saved locally in `%APPDATA%\DmsLabs\MeltZip\settings.json`.
- **Security**: See [SECURITY.md](SECURITY.md) for vulnerability reporting and safety guarantees.
- **Code Signing Policy**: See [CODE_SIGNING_POLICY.md](CODE_SIGNING_POLICY.md) for build provenance, team roles, and signing status.

## License
Workspace source code (`meltzip-core`, `meltzip-cli`, `meltzip-gui`, `meltzip-shell`) is licensed under the [MIT License](LICENSE) (Copyright © 2026 DmsLabs).

### Third-Party Notices
- **GUI ([Slint](https://slint.dev/))**: Compiled `meltzip-gui` binaries link against Slint, licensed under `GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`. Distributed desktop binaries may use GPLv3 (with source available) or Slint's free Royalty-free license (crediting Slint). `meltzip-core`, `meltzip-cli`, and `meltzip-shell` do not depend on Slint.
- **Installer ([Inno Setup](https://jrsoftware.org/isinfo.php))**: `installer/meltzip.iss` compiles with Inno Setup 6 (free for personal/non-commercial use; check Inno Setup's license for commercial distribution).
- **RAR extraction ([`unrar-rs`](https://crates.io/crates/unrar-rs))**: Per its UnRAR license notice:
  > UnRAR source code may be used in any software to handle RAR archives without limitations free of charge, but cannot be used to develop RAR (WinRAR) compatible archiver and to re-create RAR compression algorithm, which is proprietary.
