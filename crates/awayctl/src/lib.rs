pub mod attribution;
pub mod audit;
pub mod bytes;
pub mod cli;
pub mod config;
pub mod metadata;
pub mod output;
pub mod psi;
pub mod watch;

use std::path::Path;

use anyhow::{bail, Result};
use awayctl_sys::VirtaxControl;

use crate::config::{load_worker_config, WorkerPutAwayConfig};
use crate::output::KeepOutput;

/// Resolve the active backing file path from `--backing-file` or `worker.toml`.
/// Refuses an empty path unless `allow_disable` is true.
pub fn resolve_backing_file(
    worker_config_path: &Path,
    override_path: Option<&str>,
    allow_disable: bool,
) -> Result<(String, Option<WorkerPutAwayConfig>, Vec<String>)> {
    let mut warnings = Vec::new();
    let worker_cfg = match load_worker_config(worker_config_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            if override_path.is_some() || allow_disable {
                warnings.push(err.to_string());
                return finish_resolve(None, override_path, allow_disable, warnings);
            }
            return Err(err.into());
        }
    };
    finish_resolve(worker_cfg, override_path, allow_disable, warnings)
}

fn finish_resolve(
    worker_cfg: Option<WorkerPutAwayConfig>,
    override_path: Option<&str>,
    allow_disable: bool,
    mut warnings: Vec<String>,
) -> Result<(String, Option<WorkerPutAwayConfig>, Vec<String>)> {
    if allow_disable {
        return Ok((String::new(), worker_cfg, warnings));
    }

    if let Some(explicit) = override_path {
        if explicit.is_empty() {
            bail!(
                "refusing empty --backing-file path; pass --disable to explicitly disable put_away"
            );
        }
        let configured = worker_cfg
            .as_ref()
            .map(|c| c.file.as_str())
            .unwrap_or("<none>");
        if explicit != configured {
            warnings.push(format!(
                "warning: overriding backing file '{configured}' with '{explicit}'; switching files may fail with -EBUSY while pages are put away"
            ));
        }
        return Ok((explicit.to_string(), worker_cfg, warnings));
    }

    let Some(ref cfg) = worker_cfg else {
        bail!("no [own.put_away] configuration found in worker.toml; specify --backing-file or --disable");
    };
    if cfg.file.is_empty() {
        bail!("configured [own.put_away].file is empty; refusing empty path unless --disable is passed");
    }
    Ok((cfg.file.clone(), worker_cfg, warnings))
}

/// Execute an atomic `PUT_AWAY(11)` keep update against `VirtaxControl`.
pub fn execute_keep(
    control: &dyn VirtaxControl,
    backing_file: &str,
    requested_keep_bytes: Option<u64>,
    previous_keep_bytes: Option<u64>,
    backing_size_bytes: Option<u64>,
    disabled: bool,
    allow_zero: bool,
) -> Result<KeepOutput> {
    if disabled && !backing_file.is_empty() {
        bail!("refusing non-empty backing file path when disabled=true");
    }
    if !disabled && backing_file.is_empty() {
        bail!("refusing empty backing file path unless disabled=true");
    }
    if !disabled && requested_keep_bytes == Some(awayctl_sys::NO_LIMIT) {
        bail!("refusing u64::MAX keep ceiling; pass --disable to remove the keep limit");
    }
    if !disabled && requested_keep_bytes.is_some_and(|k| k < awayctl_sys::PAGE_SIZE) && !allow_zero
    {
        bail!(
            "refusing keep < {} B (virtax_host.ko truncates keep / 4096 to 0 pages, forcing all guest memory to SSD); pass --allow-zero to confirm, or --disable to remove the keep limit",
            awayctl_sys::PAGE_SIZE
        );
    }
    let keep_arg = if disabled { None } else { requested_keep_bytes };
    let res = control.put_away(backing_file, keep_arg)?;
    Ok(KeepOutput {
        file: backing_file.to_string(),
        disabled,
        previous_keep_bytes,
        backing_size_bytes,
        requested_keep_bytes: keep_arg,
        keeping_bytes: res.keeping_bytes,
        room_bytes: res.room_bytes,
        latency_us: res.latency_us,
        ephemeral: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use awayctl_sys::{HostHeld, MockControl};
    use std::fs;

    #[test]
    fn resolve_backing_file_reads_worker_toml_and_warns_on_override() {
        let path = std::env::temp_dir().join("awayctl_resolve_test.toml");
        fs::write(
            &path,
            "[own.put_away]\nfile = \"/var/lib/virtax/away/memory\"\nkeep = 4294967296\n",
        )
        .unwrap();

        let (file, cfg, warns) = resolve_backing_file(&path, None, false).unwrap();
        assert_eq!(file, "/var/lib/virtax/away/memory");
        assert_eq!(cfg.unwrap().keep_bytes, Some(4_294_967_296));
        assert!(warns.is_empty());

        let (file_ov, _, warns_ov) =
            resolve_backing_file(&path, Some("/mnt/other/away"), false).unwrap();
        assert_eq!(file_ov, "/mnt/other/away");
        assert!(warns_ov
            .iter()
            .any(|w| w.contains("overriding backing file")));

        let (_, _, warns_missing) = resolve_backing_file(
            Path::new("/nonexistent/worker.toml"),
            Some("/mnt/other/away"),
            false,
        )
        .unwrap();
        assert_eq!(warns_missing.len(), 2);

        assert!(resolve_backing_file(&path, Some(""), false).is_err());

        let (file_dis, _, _) = resolve_backing_file(&path, None, true).unwrap();
        assert!(file_dis.is_empty());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn execute_keep_updates_via_mock_control() {
        let mock = MockControl {
            held: HostHeld {
                room: 2 * 1024 * 1024 * 1024,
                ..Default::default()
            },
            put_away_latency_us: 42,
            ..Default::default()
        };

        let out = execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            Some(256 * 1024 * 1024),
            Some(4 * 1024 * 1024 * 1024),
            Some(4 * 1024 * 1024 * 1024),
            false,
            false,
        )
        .unwrap();
        assert_eq!(out.keeping_bytes, Some(256 * 1024 * 1024));
        assert_eq!(out.backing_size_bytes, Some(4 * 1024 * 1024 * 1024));
        assert_eq!(out.latency_us, 42);
        assert!(out.ephemeral);
        assert_eq!(
            mock.with_put_away_calls(),
            vec![(
                "/var/lib/virtax/away/memory".to_string(),
                Some(256 * 1024 * 1024)
            )]
        );

        let disabled_out = execute_keep(
            &mock,
            "",
            Some(256 * 1024 * 1024),
            Some(256 * 1024 * 1024),
            Some(4 * 1024 * 1024 * 1024),
            true,
            false,
        )
        .unwrap();
        assert!(disabled_out.disabled);
        assert_eq!(disabled_out.requested_keep_bytes, None);
        assert_eq!(disabled_out.keeping_bytes, None);
        assert_eq!(
            mock.with_put_away_calls().last(),
            Some(&(String::new(), None))
        );
    }

    #[test]
    fn execute_keep_rejects_empty_path_unless_disabled() {
        let mock = MockControl::default();
        assert!(
            execute_keep(&mock, "", Some(256 * 1024 * 1024), None, None, false, false).is_err()
        );
        assert!(execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            None,
            None,
            None,
            true,
            false
        )
        .is_err());
        assert!(execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            Some(awayctl_sys::NO_LIMIT),
            None,
            None,
            false,
            false,
        )
        .is_err());
        assert!(execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            Some(0),
            None,
            None,
            false,
            false,
        )
        .is_err());
        assert!(execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            Some(2048),
            None,
            None,
            false,
            false,
        )
        .is_err());
        assert!(mock.with_put_away_calls().is_empty());

        let zero_ok = execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            Some(0),
            None,
            None,
            false,
            true,
        )
        .unwrap();
        assert_eq!(zero_ok.keeping_bytes, Some(0));

        let dis = execute_keep(&mock, "", None, None, None, true, false).unwrap();
        assert!(dis.disabled);
        assert_eq!(dis.keeping_bytes, None);
        assert_eq!(
            mock.with_put_away_calls(),
            vec![
                ("/var/lib/virtax/away/memory".to_string(), Some(0)),
                (String::new(), None)
            ]
        );
    }

    #[test]
    fn keep_disable_conflicts_with_size_and_backing_file() {
        use crate::cli::Cli;
        use clap::Parser;

        assert!(Cli::try_parse_from(["awayctl", "keep", "--disable"]).is_ok());
        assert!(Cli::try_parse_from(["awayctl", "keep", "256MiB", "--disable"]).is_err());
        assert!(
            Cli::try_parse_from(["awayctl", "keep", "--disable", "--backing-file", "/x"]).is_err()
        );
    }
}
