use std::io;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SysError {
    #[error("failed to read kernel ABI version from {path}: {source}")]
    AbiRead {
        path: String,
        #[source]
        source: io::Error,
    },

    #[error("invalid kernel ABI version '{raw}' in {path}")]
    AbiParse { path: String, raw: String },

    #[error("unsupported virtax_host ABI version {found}; ABI >= {required} is required")]
    AbiUnsupported { found: u32, required: u32 },

    #[error("failed to open {path}: permission denied (run with sudo or as root)")]
    PermissionDenied { path: String },

    #[error("failed to open {path}: {source}")]
    OpenDevice {
        path: String,
        #[source]
        source: io::Error,
    },

    #[error("ioctl {op} is not supported by loaded virtax_host.ko (ENOTTY)")]
    Unsupported { op: &'static str },

    #[error("ioctl {op} failed: {source}")]
    Ioctl {
        op: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("ioctl {op} returned kernel failure code {code}")]
    KernelFailure { op: &'static str, code: u32 },

    #[error("name '{name}' is invalid: {reason}")]
    InvalidName { name: String, reason: &'static str },

    #[error("backing file path length {len} exceeds maximum {max} bytes")]
    PathTooLong { len: usize, max: usize },

    #[error("HOLDS({layer}) exceeded buffer resize attempts ({attempts}); needed {needed} runs")]
    HoldsBufferExhausted {
        layer: String,
        attempts: usize,
        needed: u64,
    },

    #[error("REGIONS pagination exceeded maximum page limit ({pages})")]
    RegionsLimitExceeded { pages: usize },
}
