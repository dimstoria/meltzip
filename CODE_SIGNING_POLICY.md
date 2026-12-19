# Code Signing Policy

This document describes the code signing and build-integrity policy for **MeltZip** (`https://github.com/dimstoria/meltzip`), prepared in accordance with [SignPath Foundation](https://signpath.org/) guidelines for open-source projects.

## Current Status

Official release binaries are **currently unsigned** while the project prepares its free open-source code signing application with SignPath Foundation.

*(Once approved, official binaries distributed on GitHub Releases will be signed with: "Free code signing provided by SignPath.io, certificate by SignPath Foundation".)*

For the optional Windows 11 top-level Explorer context menu (`win11/meltzip-shell.msix`), the CI release workflow currently signs the sparse package with an ephemeral self-signed `CN=DmsLabs` certificate whose private key is discarded immediately after signing, and exports only the public `meltzip-shell.cer` for explicit user opt-in via `enable-win11-menu.ps1`.

## Team Roles & Responsibilities

MeltZip is currently maintained by a single maintainer, with Multi-Factor Authentication (MFA) required on GitHub and any connected signing account:

- **Authors / Committers**: `@dimstoria` — authorized to commit changes to the repository.
- **Reviewers**: `@dimstoria` — reviews all pull requests and external contributions before merging into `main`.
- **Approvers**: `@dimstoria` — manually verifies and approves each code-signing request prior to publishing a release.

## Build Provenance & Signing Scope

- **No local signing**: Only official artifacts built directly from version tags (`v*`) by the public GitHub Actions workflow (`.github/workflows/release.yml`) on GitHub-hosted `windows-latest` runners are eligible for release signing.
- **Signed deliverables** (from this repository's own source code):
  - `meltzip.exe` — standalone CLI extractor (`meltzip-cli`)
  - `meltzip-gui.exe` — desktop GUI application (`meltzip-gui`, compiled against Slint under `GPL-3.0-only` for open-source distribution)
  - `meltzip_shell.dll` — Windows 11 `IExplorerCommand` shell extension (`meltzip-shell`)
  - `meltzip-shell.msix` — Windows 11 MSIX sparse package manifest (`installer/win11/pkg`)
  - `meltzip-setup-<version>.exe` — Windows installer compiled from `installer/meltzip.iss` via Inno Setup 6
- **Third-party source-available notice**: RAR extraction uses the Rust crate [`unrar-rs`](https://crates.io/crates/unrar-rs), which includes the UnRAR license restriction prohibiting creation of a RAR-compatible archiver. MeltZip performs extraction only.
- **Verification**: Every release publishes SHA-256 checksums generated inside GitHub Actions. Users can verify downloaded binaries against those checksums before running them.

## Privacy Policy

MeltZip does **not** collect, transmit, store, or share any personal data, telemetry, crash reports, analytics, or archive contents. It makes **zero** network connections at runtime. All operations run strictly offline on the local filesystem. User preferences (GUI options only) are stored locally at `%APPDATA%\DmsLabs\MeltZip\settings.json`.
