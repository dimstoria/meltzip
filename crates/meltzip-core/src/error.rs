use std::path::PathBuf;
use thiserror::Error;

/// Exit codes matching HatchZip conventions where applicable.
pub mod exit_code {
    pub const OK: i32 = 0;
    pub const GENERAL_ERROR: i32 = 1;
    pub const INVALID_ARCHIVE: i32 = 2;
    pub const INSUFFICIENT_SPACE: i32 = 3;
    pub const VERIFICATION_FAILED: i32 = 4;
    pub const RESUME_MISMATCH: i32 = 5;
    /// Extraction completed with `--skip-damaged` and at least one damaged entry.
    pub const COMPLETED_WITH_DAMAGED: i32 = 6;
    pub const UNSAFE_PATH: i32 = 7;
    pub const PASSWORD_REQUIRED: i32 = 8;
    pub const ALREADY_EXISTS: i32 = 9;
    pub const INTERRUPTED: i32 = 130;
}

#[derive(Debug, Error)]
pub enum MeltzipError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Archive is empty (0 bytes) and cannot be extracted: {0}")]
    EmptyArchive(PathBuf),

    #[error("Archive file not found: {0}")]
    NotFound(PathBuf),

    #[error("Archive is read-only and cannot be shrunk in place: {0}")]
    ReadOnlyArchive(PathBuf),

    #[error("Format mismatch for {path}: extension suggests {expected}, but header is {actual}")]
    FormatMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },

    #[error("Unsupported or unrecognized archive format: {0}")]
    UnsupportedFormat(PathBuf),

    #[error("Invalid or corrupt archive: {0}")]
    InvalidArchive(String),

    #[error(
        "Insufficient disk space: need approximately {needed} bytes free (peak overhead), \
         but only {available} bytes available on target volume ({filesystem})"
    )]
    InsufficientSpace {
        needed: u64,
        available: u64,
        filesystem: String,
    },

    #[error(
        "Post-extraction verification failed for {path}: {reason}. \
         Extraction halted BEFORE removing further archive bytes to protect your data."
    )]
    VerificationFailed { path: PathBuf, reason: String },

    #[error("Unsafe path inside archive rejected (path traversal / invalid Windows name): {0}")]
    UnsafePath(String),

    #[error("Archive entry collides with the source archive or sidecar file (refusing self-overwrite): {0}")]
    SelfOverwrite(PathBuf),

    #[error("Destination file already exists (use --overwrite or --skip-existing): {0}")]
    AlreadyExists(PathBuf),

    #[error("Journal / resume state mismatch: {0}")]
    ResumeMismatch(String),

    #[error("Password required or incorrect for archive/entry: {0}")]
    PasswordRequired(String),

    #[error("Archive contains overlapping entries; refusing to truncate past overlapping region")]
    OverlappingEntries,

    #[error("Unsupported operation: {0}")]
    Unsupported(String),

    #[error("Interrupted at checkpoint: {0}")]
    Interrupted(String),

    #[error("Archive extraction error ({format}): {message}")]
    Codec { format: &'static str, message: String },

    #[error("Journal serialization error: {0}")]
    JournalSerde(#[from] serde_json::Error),
}

impl MeltzipError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::EmptyArchive(_)
            | Self::FormatMismatch { .. }
            | Self::UnsupportedFormat(_)
            | Self::InvalidArchive(_)
            | Self::OverlappingEntries => exit_code::INVALID_ARCHIVE,
            Self::InsufficientSpace { .. } => exit_code::INSUFFICIENT_SPACE,
            Self::VerificationFailed { .. } => exit_code::VERIFICATION_FAILED,
            Self::ResumeMismatch(_) => exit_code::RESUME_MISMATCH,
            Self::UnsafePath(_) | Self::SelfOverwrite(_) => exit_code::UNSAFE_PATH,
            Self::PasswordRequired(_) => exit_code::PASSWORD_REQUIRED,
            Self::AlreadyExists(_) => exit_code::ALREADY_EXISTS,
            Self::Interrupted(_) => exit_code::INTERRUPTED,
            _ => exit_code::GENERAL_ERROR,
        }
    }
}

pub type Result<T> = std::result::Result<T, MeltzipError>;
