# Contributing to MeltZip

Thank you for your interest in contributing to **MeltZip**! Bug reports, feature ideas, documentation improvements, and pull requests are all welcome.

## Ways to Contribute

- **Report bugs or crashes** using the [Bug Report](https://github.com/dimstoria/meltzip/issues/new?template=bug_report.yml) template.
- **Propose features or format improvements** using the [Feature Request](https://github.com/dimstoria/meltzip/issues/new?template=feature_request.yml) template.
- **Ask questions or share feedback** in [GitHub Discussions](https://github.com/dimstoria/meltzip/discussions).
- **Submit Pull Requests** for bug fixes, tests, docs, or approved features.

## Development Setup

### Prerequisites
- Rust (edition 2024, `x86_64-pc-windows-msvc`)
- Windows 10/11 SDK (`rc.exe`, `makeappx.exe`, `signtool.exe`) if building the shell extension/MSIX
- [Inno Setup 6](https://jrsoftware.org/isinfo.php) (optional, only for building the `.exe` installer)

### Build & Verify

```powershell
# Format check
cargo fmt --all -- --check

# Lint (CI fails on warnings)
cargo clippy --workspace --all-targets -- -D warnings

# Run tests
cargo test --workspace

# Optional: run crash-resume stress tests
cargo test --release -p meltzip-core --test stress -- --ignored
```

## Safety Guidelines

MeltZip performs **in-place, destructive extraction** (it progressively truncates/removes the source archive). Please keep these invariants in mind for any change affecting `meltzip-core`:

1. Never truncate or hole-punch archive data before the extracted file is safely written and verified with **BLAKE3**.
2. Reject unsafe paths (path traversal, symlinks/junctions outside destination, invalid names).
3. Include unit or integration tests covering crash/resume behavior or edge cases whenever modifying extraction logic.

## Pull Request Workflow

1. Fork the repository (or create a branch from `main` if you have write access).
2. Keep changes focused and small.
3. Run `cargo clippy` and `cargo test` locally before opening a PR.
4. Fill out the Pull Request checklist when submitting.
5. Note: MeltZip stays **100% offline** with zero telemetry or network calls.
