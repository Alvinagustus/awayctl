use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_PSI_MEMORY_PATH: &str = "/proc/pressure/memory";

#[derive(Debug, Error)]
pub enum PsiError {
    #[error("failed to read memory PSI from '{path}': {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid memory PSI format in '{path}': {reason}")]
    Parse { path: String, reason: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiLine {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
    pub total_us: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryPsi {
    pub some: PsiLine,
    pub full: PsiLine,
}

fn parse_psi_line(line: &str, path_hint: &str) -> Result<PsiLine, PsiError> {
    let mut out = PsiLine::default();
    let mut saw_avg10 = false;

    for token in line.split_whitespace().skip(1) {
        let Some((key, val)) = token.split_once('=') else {
            continue;
        };
        match key {
            "avg10" => {
                out.avg10 = val.parse().map_err(|_| PsiError::Parse {
                    path: path_hint.to_string(),
                    reason: format!("invalid avg10 '{val}'"),
                })?;
                saw_avg10 = true;
            }
            "avg60" => {
                out.avg60 = val.parse().map_err(|_| PsiError::Parse {
                    path: path_hint.to_string(),
                    reason: format!("invalid avg60 '{val}'"),
                })?;
            }
            "avg300" => {
                out.avg300 = val.parse().map_err(|_| PsiError::Parse {
                    path: path_hint.to_string(),
                    reason: format!("invalid avg300 '{val}'"),
                })?;
            }
            "total" => {
                out.total_us = val.parse().map_err(|_| PsiError::Parse {
                    path: path_hint.to_string(),
                    reason: format!("invalid total '{val}'"),
                })?;
            }
            _ => {}
        }
    }

    if !saw_avg10 {
        return Err(PsiError::Parse {
            path: path_hint.to_string(),
            reason: format!("missing avg10 in line '{line}'"),
        });
    }

    Ok(out)
}

/// Parse `/proc/pressure/memory` content into `some` and `full` metrics.
pub fn parse_memory_psi(content: &str, path_hint: &str) -> Result<MemoryPsi, PsiError> {
    let mut some = None;
    let mut full = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("some ") {
            some = Some(parse_psi_line(trimmed, path_hint)?);
        } else if trimmed.starts_with("full ") {
            full = Some(parse_psi_line(trimmed, path_hint)?);
        }
    }

    let Some(some) = some else {
        return Err(PsiError::Parse {
            path: path_hint.to_string(),
            reason: "missing 'some' line".to_string(),
        });
    };
    let Some(full) = full else {
        return Err(PsiError::Parse {
            path: path_hint.to_string(),
            reason: "missing 'full' line".to_string(),
        });
    };

    Ok(MemoryPsi { some, full })
}

/// Read and parse `/proc/pressure/memory`.
pub fn read_memory_psi(path: &Path) -> Result<MemoryPsi, PsiError> {
    let path_str = path.display().to_string();
    let content = fs::read_to_string(path).map_err(|source| PsiError::Read {
        path: path_str.clone(),
        source,
    })?;
    parse_memory_psi(&content, &path_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_pressure_memory() {
        let sample = "\
some avg10=12.34 avg60=5.67 avg300=1.23 total=987654
full avg10=4.50 avg60=2.10 avg300=0.50 total=123456
";
        let psi = parse_memory_psi(sample, "/proc/pressure/memory").unwrap();
        assert_eq!(psi.some.avg10, 12.34);
        assert_eq!(psi.some.avg60, 5.67);
        assert_eq!(psi.some.avg300, 1.23);
        assert_eq!(psi.some.total_us, 987_654);
        assert_eq!(psi.full.avg10, 4.50);
        assert_eq!(psi.full.avg60, 2.10);
        assert_eq!(psi.full.avg300, 0.50);
        assert_eq!(psi.full.total_us, 123_456);
    }

    #[test]
    fn rejects_incomplete_psi_payload() {
        let sample = "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert!(matches!(
            parse_memory_psi(sample, "psi"),
            Err(PsiError::Parse { .. })
        ));
    }
}
