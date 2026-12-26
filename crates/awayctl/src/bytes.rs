use thiserror::Error;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;
const TIB: u64 = 1024 * 1024 * 1024 * 1024;

const KB: u64 = 1_000;
const MB: u64 = 1_000_000;
const GB: u64 = 1_000_000_000;
const TB: u64 = 1_000_000_000_000;

#[derive(Debug, Error)]
#[error("invalid byte size '{raw}': {reason}")]
pub struct ByteSizeError {
    pub raw: String,
    pub reason: &'static str,
}

/// Parse a byte size string such as `256MiB`, `4GiB`, `512MB`, `64KiB`, or `4294967296`.
pub fn parse_bytes(raw: &str) -> Result<u64, ByteSizeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ByteSizeError {
            raw: raw.to_string(),
            reason: "value is empty",
        });
    }
    if trimmed.starts_with('-') {
        return Err(ByteSizeError {
            raw: raw.to_string(),
            reason: "size must not be negative",
        });
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '_')
        .unwrap_or(trimmed.len());
    let num_part = trimmed[..split_idx].replace('_', "");
    let unit_part = trimmed[split_idx..].trim().to_ascii_lowercase();

    if num_part.is_empty() {
        return Err(ByteSizeError {
            raw: raw.to_string(),
            reason: "missing numeric value",
        });
    }

    let value: u64 = num_part.parse().map_err(|_| ByteSizeError {
        raw: raw.to_string(),
        reason: "numeric value out of range",
    })?;

    let multiplier = match unit_part.as_str() {
        "" | "b" => 1,
        "kib" | "ki" | "k" => KIB,
        "mib" | "mi" | "m" => MIB,
        "gib" | "gi" | "g" => GIB,
        "tib" | "ti" | "t" => TIB,
        "kb" => KB,
        "mb" => MB,
        "gb" => GB,
        "tb" => TB,
        _ => {
            return Err(ByteSizeError {
                raw: raw.to_string(),
                reason: "unknown unit (use B, K/KiB, M/MiB, G/GiB, T/TiB, KB, MB, GB, or TB)",
            });
        }
    };

    value.checked_mul(multiplier).ok_or_else(|| ByteSizeError {
        raw: raw.to_string(),
        reason: "size overflows u64",
    })
}

/// Format bytes using binary IEC units (B, KiB, MiB, GiB, TiB).
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.2} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Format a byte count using exact integer IEC units when evenly divisible,
/// otherwise exact integer bytes (safe for `cluster.toml` config snippets).
pub fn format_bytes_exact(bytes: u64) -> String {
    if bytes == 0 {
        return "0".to_string();
    }
    for (unit, suffix) in [(TIB, "TiB"), (GIB, "GiB"), (MIB, "MiB"), (KIB, "KiB")] {
        if bytes.is_multiple_of(unit) {
            return format!("{}{suffix}", bytes / unit);
        }
    }
    bytes.to_string()
}

/// Format a signed byte delta with an explicit `+` or `-` prefix.
pub fn format_signed_bytes(delta: i128) -> String {
    if delta == 0 {
        return "0 B".to_string();
    }
    let sign = if delta > 0 { "+" } else { "-" };
    let abs = delta.unsigned_abs().min(u64::MAX as u128) as u64;
    format!("{sign}{}", format_bytes(abs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_binary_decimal_and_raw_sizes() {
        assert_eq!(parse_bytes("0").unwrap(), 0);
        assert_eq!(parse_bytes("4096").unwrap(), 4096);
        assert_eq!(parse_bytes("64KiB").unwrap(), 64 * 1024);
        assert_eq!(parse_bytes("256MiB").unwrap(), 256 * 1024 * 1024);
        assert_eq!(parse_bytes("4GiB").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_bytes("4 GiB").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_bytes("4G").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_bytes("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_bytes("1K").unwrap(), 1024);
        assert_eq!(parse_bytes("512MB").unwrap(), 512_000_000);
        assert_eq!(parse_bytes("2GB").unwrap(), 2_000_000_000);
        assert_eq!(parse_bytes("1_024B").unwrap(), 1024);
        assert_eq!(parse_bytes("128mi").unwrap(), 128 * 1024 * 1024);
    }

    #[test]
    fn rejects_invalid_sizes() {
        assert!(parse_bytes("").is_err());
        assert!(parse_bytes("-1MiB").is_err());
        assert!(parse_bytes("MiB").is_err());
        assert!(parse_bytes("10XB").is_err());
        assert!(parse_bytes("999999999999TiB").is_err());
    }

    #[test]
    fn formats_bytes_and_signed_deltas() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.00 KiB");
        assert_eq!(format_bytes(256 * MIB), "256.00 MiB");
        assert_eq!(format_bytes(4 * GIB), "4.00 GiB");
        assert_eq!(format_signed_bytes(0), "0 B");
        assert_eq!(format_signed_bytes(4096), "+4.00 KiB");
        assert_eq!(format_signed_bytes(-8192), "-8.00 KiB");
    }

    #[test]
    fn formats_exact_iec_or_integer_bytes() {
        assert_eq!(format_bytes_exact(0), "0");
        assert_eq!(format_bytes_exact(256 * MIB), "256MiB");
        assert_eq!(format_bytes_exact(4 * GIB), "4GiB");
        assert_eq!(format_bytes_exact(64 * KIB), "64KiB");
        assert_eq!(format_bytes_exact(1500), "1500");
        assert_eq!(format_bytes_exact(256 * MIB + 4096), "262148KiB");
    }
}
