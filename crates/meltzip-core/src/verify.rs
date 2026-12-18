use std::io::{self, Read, Write};
use std::path::Path;

use crate::error::{Result, MeltzipError};
use crate::fs_ops::{open_sequential_ro, retry_transient_io};

const VERIFY_BUF_SIZE: usize = 1024 * 1024;

/// A `Write` wrapper that computes a streaming BLAKE3 hash and byte count
/// while forwarding all bytes to the inner writer.
pub struct HashingWriter<W: Write> {
    inner: W,
    hasher: blake3::Hasher,
    bytes_written: u64,
}

impl<W: Write> HashingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: blake3::Hasher::new(),
            bytes_written: 0,
        }
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn inner_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    pub fn finish(self) -> (W, [u8; 32], u64) {
        let hash = *self.hasher.finalize().as_bytes();
        (self.inner, hash, self.bytes_written)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes_written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Read back an extracted file from disk from scratch (fresh handle) and verify
/// its exact byte length and BLAKE3 digest match what we wrote.
/// This detects antivirus quarantine, silent truncation, or external tampering
/// BEFORE we delete/truncate the corresponding bytes from the archive.
pub fn verify_file_on_disk(
    path: &Path,
    expected_len: u64,
    expected_hash: &[u8; 32],
) -> Result<()> {
    let mut file = retry_transient_io(|| open_sequential_ro(path)).map_err(|e| {
        MeltzipError::VerificationFailed {
            path: path.to_path_buf(),
            reason: format!("cannot re-open file after write (possibly quarantined/removed): {e}"),
        }
    })?;

    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; VERIFY_BUF_SIZE];
    let mut total: u64 = 0;

    loop {
        let n = file.read(&mut buf).map_err(|e| MeltzipError::VerificationFailed {
            path: path.to_path_buf(),
            reason: format!("read-back I/O error: {e}"),
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }

    if total != expected_len {
        return Err(MeltzipError::VerificationFailed {
            path: path.to_path_buf(),
            reason: format!("size mismatch (expected {expected_len} bytes, read back {total} bytes)"),
        });
    }

    let actual_hash = *hasher.finalize().as_bytes();
    if &actual_hash != expected_hash {
        return Err(MeltzipError::VerificationFailed {
            path: path.to_path_buf(),
            reason: "BLAKE3 digest mismatch (file modified on disk after flush)".to_string(),
        });
    }

    Ok(())
}

/// Compute a hex-encoded BLAKE3 digest over the first `max_bytes` of `path`
/// (used as an untouched-prefix fingerprint in the crash-safety journal).
pub fn hash_file_prefix(path: &Path, max_bytes: usize) -> io::Result<(String, usize)> {
    let mut file = open_sequential_ro(path)?;
    let mut buf = vec![0u8; max_bytes];
    let mut read_total = 0usize;
    while read_total < max_bytes {
        let n = file.read(&mut buf[read_total..])?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    let digest = blake3::hash(&buf[..read_total]).to_hex().to_string();
    Ok((digest, read_total))
}

/// Compute the BLAKE3 digest and byte length of an existing file on disk.
pub fn hash_whole_file(path: &Path) -> io::Result<([u8; 32], u64)> {
    let mut file = retry_transient_io(|| open_sequential_ro(path))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; VERIFY_BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((*hasher.finalize().as_bytes(), total))
}
