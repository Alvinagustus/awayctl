use std::io;
use thiserror::Error;

use crate::abi::{NO_SUCH_LAYER, NO_SUCH_MEMORY, NO_SUCH_REGION};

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

    #[error("ioctl {op} returned kernel failure code {code}{}", meaning(*.code))]
    KernelFailure { op: &'static str, code: u32 },

    #[error("virtax_host.ko answered with an eviction tier awayctl does not know: {raw}")]
    UnknownTier { raw: u32 },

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

impl SysError {
    /// Whether the region, layer or memory asked about is not there. A VM that
    /// stops between two calls takes them with it.
    pub fn is_gone(&self) -> bool {
        match self {
            Self::KernelFailure { code, .. } => {
                matches!(*code, NO_SUCH_LAYER | NO_SUCH_REGION | NO_SUCH_MEMORY)
            }
            Self::Ioctl { source, .. } => source.kind() == io::ErrorKind::NotFound,
            _ => false,
        }
    }
}

/// What a refusal means. 11 and 12 are of `PUT_AWAY`, from virtax 0.1.27 and 0.1.28 on.
fn meaning(code: u32) -> &'static str {
    match code {
        NO_SUCH_LAYER => ": there is no such layer",
        NO_SUCH_REGION => ": there is no such region",
        11 => ": the put-away file is kept in memory (tmpfs, ramfs or hugetlbfs)",
        12 => ": keep is under two pages (8 KiB)",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_thing_that_is_not_there_is_gone() {
        let failure = |code| SysError::KernelFailure { op: "HOLDS", code };
        for code in 0..=12 {
            assert_eq!(failure(code).is_gone(), [1, 2, 5].contains(&code), "{code}");
        }
        assert!(!SysError::UnknownTier { raw: 2 }.is_gone());
        assert!(!SysError::Unsupported { op: "HOLDS" }.is_gone());
    }

    #[test]
    fn a_refused_put_away_says_why_and_an_unknown_code_stays_a_number() {
        let text = |code| {
            SysError::KernelFailure {
                op: "PUT_AWAY",
                code,
            }
            .to_string()
        };
        assert!(text(11)
            .ends_with("code 11: the put-away file is kept in memory (tmpfs, ramfs or hugetlbfs)"));
        assert!(text(12).ends_with("code 12: keep is under two pages (8 KiB)"));
        assert!(text(7).ends_with("code 7"));
    }
}
