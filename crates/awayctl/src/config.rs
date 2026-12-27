use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::bytes::parse_bytes;

pub const DEFAULT_WORKER_CONFIG_PATH: &str = "/etc/virtax/worker.toml";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read worker config '{path}': {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse worker config '{path}': {source}")]
    Parse {
        path: String,
        #[source]
        source: toml::de::Error,
    },

    #[error("invalid [own.put_away].{field} value '{value}' in '{path}': {reason}")]
    InvalidSize {
        path: String,
        field: &'static str,
        value: String,
        reason: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerPutAwayConfig {
    pub file: String,
    pub keep_bytes: Option<u64>,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawWorkerConfig {
    own: Option<RawOwn>,
}

#[derive(Debug, Deserialize)]
struct RawOwn {
    put_away: Option<RawPutAway>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawSize {
    Bytes(u64),
    Text(String),
}

#[derive(Debug, Deserialize)]
struct RawPutAway {
    file: Option<String>,
    keep: Option<RawSize>,
    size: Option<RawSize>,
}

fn parse_raw_size(
    raw: Option<RawSize>,
    field: &'static str,
    path_hint: &str,
) -> Result<Option<u64>, ConfigError> {
    match raw {
        None => Ok(None),
        Some(RawSize::Bytes(v)) => Ok(Some(v)),
        Some(RawSize::Text(s)) => {
            parse_bytes(&s)
                .map(Some)
                .map_err(|err| ConfigError::InvalidSize {
                    path: path_hint.to_string(),
                    field,
                    value: s,
                    reason: err.to_string(),
                })
        }
    }
}

/// Parse `[own.put_away]` from a Virtax `worker.toml` string.
pub fn parse_worker_config(
    toml_str: &str,
    path_hint: &str,
) -> Result<Option<WorkerPutAwayConfig>, ConfigError> {
    let parsed: RawWorkerConfig =
        toml::from_str(toml_str).map_err(|source| ConfigError::Parse {
            path: path_hint.to_string(),
            source,
        })?;

    let Some(put_away) = parsed.own.and_then(|o| o.put_away) else {
        return Ok(None);
    };

    let file = put_away.file.unwrap_or_default();
    let keep_bytes = parse_raw_size(put_away.keep, "keep", path_hint)?;
    let size_bytes = parse_raw_size(put_away.size, "size", path_hint)?;

    if file.is_empty() && keep_bytes.is_none() && size_bytes.is_none() {
        return Ok(None);
    }

    Ok(Some(WorkerPutAwayConfig {
        file,
        keep_bytes,
        size_bytes,
    }))
}

/// Read and parse `[own.put_away]` from disk.
pub fn load_worker_config(path: &Path) -> Result<Option<WorkerPutAwayConfig>, ConfigError> {
    let path_str = path.display().to_string();
    let content = fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path_str.clone(),
        source,
    })?;
    parse_worker_config(&content, &path_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_worker_toml_layout() {
        let sample = r#"
[common]
default_issuer = "default"

[own]
at = "10.255.255.249"
keep = "/var/lib/virtax"
name = "worker-0"

[own.put_away]
file = "/var/lib/virtax/away/memory"
keep = 4294967296
size = 4294967296
"#;
        let cfg = parse_worker_config(sample, "worker.toml").unwrap().unwrap();
        assert_eq!(cfg.file, "/var/lib/virtax/away/memory");
        assert_eq!(cfg.keep_bytes, Some(4_294_967_296));
        assert_eq!(cfg.size_bytes, Some(4_294_967_296));
    }

    #[test]
    fn returns_none_when_put_away_section_missing() {
        let sample = r#"
[own]
name = "worker-0"
"#;
        assert_eq!(parse_worker_config(sample, "worker.toml").unwrap(), None);
    }

    #[test]
    fn returns_error_on_invalid_toml() {
        assert!(matches!(
            parse_worker_config("[own.put_away\nfile = ", "bad.toml"),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn parses_string_sizes_in_worker_toml() {
        let sample = r#"
[own.put_away]
file = "/var/lib/virtax/away/memory"
keep = "512MiB"
size = "4G"
"#;
        let cfg = parse_worker_config(sample, "worker.toml").unwrap().unwrap();
        assert_eq!(cfg.file, "/var/lib/virtax/away/memory");
        assert_eq!(cfg.keep_bytes, Some(512 * 1024 * 1024));
        assert_eq!(cfg.size_bytes, Some(4 * 1024 * 1024 * 1024));
    }

    #[test]
    fn rejects_invalid_size_string_in_worker_toml() {
        let sample = r#"
[own.put_away]
file = "/var/lib/virtax/away/memory"
keep = "not-a-size"
"#;
        assert!(matches!(
            parse_worker_config(sample, "worker.toml"),
            Err(ConfigError::InvalidSize { field: "keep", .. })
        ));
    }
}
