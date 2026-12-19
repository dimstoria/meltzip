# Security Policy

## Supported Versions

Only the latest released minor version (`0.2.x`) receives security fixes.

## Reporting a Vulnerability

If you discover a security vulnerability (for example: path traversal / Zip-Slip bypass, unsafe archive self-overwrite, symlink escape, or accidental data loss), please report it privately rather than opening a public issue:

1. Use **GitHub Private Vulnerability Reporting** under the repository's **Security** tab (`https://github.com/dimstoria/meltzip/security/advisories`), or
2. Contact the maintainer (`@dimstoria`) with reproduction steps and, if possible, a minimal sample archive.

Please allow up to 7 days for an initial response.

## Safety Scope

MeltZip is explicitly an **in-place** extractor that permanently shrinks and deletes the source archive after verifying extracted entries with BLAKE3. Because this is its intended behavior:
- Every extraction is verified and journaled before archive bytes are removed.
- Windows Explorer context menu entries always launch the GUI preview window first rather than deleting archives immediately.
- Users should always keep backups of irreplaceable archives when using `--fast` (`--no-fsync`), which trades power-loss durability for speed.
