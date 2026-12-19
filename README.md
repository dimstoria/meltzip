<div align="center">

<img src="docs/icon.png" alt="MeltZip icon" width="96" height="96" />

# MeltZip

<p>
  <strong>A crash-safe, in-place archive extractor for Windows — built in pure Rust.</strong><br />
  <sub>Free up space as you extract. Zero double disk usage. Zero external runtimes.</sub>
</p>

<p>
  <a href="https://github.com/dimstoria/meltzip/actions/workflows/ci.yml"><img src="https://github.com/dimstoria/meltzip/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/dimstoria/meltzip/releases/latest"><img src="https://img.shields.io/github/v/release/dimstoria/meltzip?display_name=tag&color=2563eb" alt="Latest Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-10b981.svg" alt="MIT License" /></a>
  <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6.svg" alt="Windows x64" />
  <a href="https://slint.dev/"><img src="https://img.shields.io/badge/Made%20with-Slint-2379F4.svg" alt="Made with Slint" /></a>
</p>

<p>
  <a href="https://github.com/dimstoria/meltzip/releases/latest"><strong>⬇ Download for Windows (Installer &amp; CLI)</strong></a><br />
  <a href="#how-it-works">How It Works</a> ·
  <a href="#benchmark">Benchmark</a> ·
  <a href="#supported-formats">Formats</a> ·
  <a href="#features">Features</a> ·
  <a href="#installation">Install</a> ·
  <a href="#cli-usage">CLI</a> ·
  <a href="#building-from-source">Build</a> ·
  <a href="#license">License</a>
</p>

</div>

---

> *"Honestly? Zero clue how to vibe-code — just said 'let's wing it,' stayed curious, and sent it anyway."*

**MeltZip** is a crash-safe, **in-place** archive extractor for Windows that started as a hands-on experiment to ship something genuinely fast and useful from scratch. Instead of requiring double the disk space (archive + extracted contents), it progressively shrinks and deletes the source archive as entries are safely flushed and verified — backed by an automated test suite, crash-resume stress tests, and public GitHub Actions builds. It ships as a desktop GUI ([Slint](https://slint.dev/)), a standalone CLI, and a Windows Explorer right-click extension.

> [!WARNING]
> **In-place extraction permanently removes the source archive** as files are extracted — it does **not** move files to the Recycle Bin. Selecting a Windows Explorer context-menu item always opens the preview window first so you confirm before extraction begins.

## How It Works

MeltZip writes a tiny index sidecar (`.meltzip-tail` + `.meltzip-journal`), extracts from **back to front**, verifies every file on disk with **BLAKE3**, and immediately truncates the freed tail (or punches NTFS sparse holes behind the reader for forward-only TAR and solid streams):

<p align="center">
  <img src="docs/how-it-works.gif" alt="Animation comparing traditional archive extraction vs MeltZip in-place reverse truncation" />
</p>

## Benchmark

Measured on a **538.62 MiB** ZIP archive (31 media files, NTFS SSD, Windows 11, median of 3 pre-flushed runs; verified 31/31 files, 0 SHA-256 mismatches, 0 `mtime` diffs):

<p align="center">
  <img src="docs/benchmark.svg" alt="MeltZip vs WinRAR and Windows tar.exe benchmark" />
</p>

> [!TIP]
> **Why is default mode slower than `--fast`?** By default, MeltZip calls `FlushFileBuffers` (`fsync`) per file and journal so an unexpected power loss cannot corrupt in-flight data. Passing `--fast` (or checking *Mode cepat* in the GUI) switches to OS-cached writes — matching how WinRAR and `tar.exe` operate — delivering **~3× the speed of WinRAR** while still keeping **BLAKE3 read-back verification**, crash-resume journaling, and **63% less peak extra disk space** on this dataset.

## Supported Formats

| Format | Extensions / Codecs | In-Place Strategy | Crash Resume |
| :--- | :--- | :--- | :--- |
| **ZIP** | `.zip` — Store, Deflate, Bzip2, LZMA, XZ, PPMd, AES | Reverse truncation + mid-entry NTFS hole-punch for huge stored files | Yes (including mid-file stored) |
| **7z** | `.7z` — Copy, LZMA, LZMA2, Bzip2, Deflate, PPMd, AES-256 | Block-level reverse truncation + LZMA2 restart-point hole-punching | Yes (including lossless mid-solid-block resume on blocks ≥ 512 MiB) |
| **TAR** | `.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`/`.tbz`, `.tar.xz`/`.txz`, `.tar.zst`/`.tzst` | Forward + NTFS sparse hole-punching (`FSCTL_SET_ZERO_DATA`), including mid-entry | Yes for uncompressed `.tar` (even mid-file) |
| **RAR** | `.rar` (RAR4 & RAR5 via `unrar-rs`), including `-hp` encrypted headers | Reverse truncation (non-solid) / forward + NTFS hole-punch (solid) | Yes for non-solid RAR |
| **Split** | `.001`/`.002`…, `.part1.rar`/`.part2.rar`…, `.rar`/`.r00`… | Virtual multi-volume overlay | Follows underlying format |

## Features

### Desktop GUI (`meltzip-gui.exe`)
- **Native Windows Fluent UI** — automatically follows system Light and Dark themes.
- **Drag-and-drop** — drop archives directly onto the window from File Explorer.
- **Archive preview (*Lihat Isi*)** — inspect entries, sizes, compression methods, and encryption flags inside a virtualized `ListView` before extracting.
- **Compact right-click extract popup** — choosing *Ekstrak di sini…* or *Ekstrak ke folder…* opens a compact WinRAR-style progress popup (with an *Opsi lengkap…* button to expand the full window if needed).
- **Beginner-friendly layout** — clean empty-state drop zone, properly sized Fluent controls, plain-language labels, and collapsible *Pengaturan Lanjutan*.
- **Live byte-level progress** — smooth per-byte progress bar with live throughput (`MiB/s`) plus a shrinking-archive visual gauge.
- **Pre-flight inspection** — estimates peak extra disk usage, summarizes 7z solid LZMA2 restart points, detects pending `.meltzip-journal` sessions, and prompts for passwords automatically.
- **Persistent preferences** — saves your options to `%APPDATA%\DmsLabs\MeltZip\settings.json`.
- **Safe close handling** — closing the window mid-extraction cleanly stops and saves the journal instead of aborting abruptly.

### Engine & Safety
- **Zero-dependency binaries** — compiled with static CRT (`+crt-static`); no `.NET`, no `VCRUNTIME140.dll`, and no external archivers required.
- **Post-extraction read-back verification** — every file is flushed, renamed, re-opened with `FILE_FLAG_SEQUENTIAL_SCAN`, and re-hashed with **BLAKE3** *before* cutting source archive bytes (catching antivirus quarantine or silent tampering).
- **Atomic journaling** — `.meltzip-tail` and `.meltzip-journal` use write + sync + rename with multi-tier BLAKE3 prefix fingerprints.
- **Adaptive parallel ZIP extraction** — uses up to 4 lock-free worker threads when free space is plentiful (capped at `min(256 MiB, free / 4)` in-flight) and drops to 1 thread when space is tight (or `-t 1`).
- **Damaged-entry recovery** — `--skip-damaged` saves partially decoded bytes as `NAME.damaged`, logs them to `meltzip-damaged-entries.txt`, and exits with code `6`.
- **Hardened path handling** — safe overwrite policy (refuses by default, exit code `9`), Windows `\\?\` long paths (`> 260` chars), `mtime` preservation (local-to-UTC handled for ZIP DOS timestamps), and strict rejection of Zip-Slip (`..`), ADS (`:`), reserved device names, and self-overwrites.

## Installation

1. Download **`meltzip-setup-0.2.2.exe`** from the [latest release](https://github.com/dimstoria/meltzip/releases/latest).
2. Run the installer (**no Administrator privileges required**). It installs `meltzip-gui.exe`, `meltzip.exe`, and `meltzip_shell.dll` to `%LocalAppData%\Programs\MeltZip` and creates a Start Menu shortcut.
3. Uninstall anytime from **Windows Settings → Apps** — registry keys and any registered Windows 11 shell package are removed automatically.

### Windows Explorer Context Menu

The cascading **MeltZip (In-Place)** submenu (*Ekstrak di sini…*, *Ekstrak ke folder…*, *Buka di MeltZip…*) registers for 15 extensions (`.zip`, `.7z`, `.rar`, `.tar`, `.gz`, `.tgz`, `.bz2`, `.tbz2`, `.tbz`, `.xz`, `.txz`, `.zst`, `.tzst`, `.001`, `.r00`):

| Platform | Menu Location | Admin Required? |
| :--- | :--- | :--- |
| **Windows 10** | Top-level right-click menu | No |
| **Windows 11** *(top-level, default in installer)* | Top-level right-click menu, right above *Show more options* (`IExplorerCommand` MSIX sparse package) | One-time UAC |
| **Windows 11** *(classic fallback)* | **Show more options** (`Shift + Right-Click`) | No |

The installer enables the **Windows 11 top-level menu** automatically when checked (one-time UAC prompt to trust the public `meltzip-shell.cer` certificate in `LocalMachine\TrustedPeople`). You can also toggle it manually afterward using:

```powershell
& "$env:LOCALAPPDATA\Programs\MeltZip\win11\enable-win11-menu.ps1"
& "$env:LOCALAPPDATA\Programs\MeltZip\win11\disable-win11-menu.ps1"
```

> Release builds without a CA-issued signing certificate sign `meltzip-shell.msix` with an ephemeral self-signed `CN=DmsLabs` certificate (private key discarded immediately after signing). If you decline the UAC prompt, MeltZip still installs normally with the classic menu under **Show more options**.

> [!NOTE]
> Because release executables are currently unsigned, Windows SmartScreen may show *"Windows protected your PC"* on first launch. Verify the SHA-256 checksum on the release page, then click **More info → Run anyway**.

## CLI Usage

```powershell
# Inspect archive, peak space estimate, and 7z solid restart points (read-only)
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

<details>
<summary><strong>CLI Exit Codes</strong></summary>

| Code | Meaning |
| :--- | :--- |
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

</details>

## Building from Source

**Prerequisites:** Rust (edition 2024, `x86_64-pc-windows-msvc`), Windows 10/11 SDK (`rc.exe`, `makeappx.exe`, `signtool.exe`), and [Inno Setup 6](https://jrsoftware.org/isinfo.php) (for the `.exe` installer).

```powershell
# Lint & test
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test --release -p meltzip-core --test stress -- --ignored

# Build release binaries (static CRT via .cargo/config.toml)
cargo build --release -p meltzip-cli -p meltzip-gui -p meltzip-shell

# Package Windows 11 MSIX sparse package & Windows installer
.\installer\build-win11-msix.ps1 -SelfSigned
& "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe" .\installer\meltzip.iss
```

## Privacy, Security & Code Signing

- **Privacy:** MeltZip runs **100% offline** with zero telemetry, analytics, crash reporting, or network calls.
- **Security:** See [SECURITY.md](SECURITY.md) for vulnerability reporting and safety guarantees.
- **Code Signing Policy:** See [CODE_SIGNING_POLICY.md](CODE_SIGNING_POLICY.md) for CI build provenance, maintainer roles, and signing status.

## License

Workspace source code (`meltzip-core`, `meltzip-cli`, `meltzip-gui`, `meltzip-shell`) is licensed under the [MIT License](LICENSE) — Copyright © 2026 DmsLabs.

### Third-Party Notices

- **GUI ([Slint](https://slint.dev/)):** Compiled `meltzip-gui` binaries link against Slint (`GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0`). Distributed desktop binaries may use GPLv3 (with source available) or Slint's free Royalty-free license (crediting Slint). `meltzip-core`, `meltzip-cli`, and `meltzip-shell` do not depend on Slint.
- **Installer ([Inno Setup](https://jrsoftware.org/isinfo.php)):** `installer/meltzip.iss` compiles with Inno Setup 6 (free for personal/non-commercial use; check Inno Setup's license for commercial distribution).
- **RAR extraction ([`unrar-rs`](https://crates.io/crates/unrar-rs)):** Per its UnRAR license notice:
  > UnRAR source code may be used in any software to handle RAR archives without limitations free of charge, but cannot be used to develop RAR (WinRAR) compatible archiver and to re-create RAR compression algorithm, which is proprietary.

### Acknowledgments

Concept inspired by [HatchZip](https://github.com/xevrion/hatchzip).
