pub mod attribution;
pub mod audit;
pub mod bytes;
pub mod cli;
pub mod config;
pub mod guard;
pub mod metadata;
pub mod output;
pub mod pins;
pub mod psi;
pub mod stop;
pub mod watch;

use std::path::Path;

use anyhow::{bail, Result};
use awayctl_sys::{AwayStats, PriorityResult, RegionPriority, SysError, VirtaxControl};

use crate::config::{load_worker_config, WorkerPutAwayConfig};
use crate::metadata::HeldMetadata;
use crate::output::KeepOutput;

/// Memory that is held in RAM for some VMs, by `pin` or by `guard`, may take this
/// much of keep. What is left has to hold the working set of everything else.
pub const MOST_OF_KEEP_PERCENT: u64 = 90;

/// How many bytes `pin` and `guard` may hold under `keep_bytes`.
pub fn most_held_under(keep_bytes: u64) -> u64 {
    (u128::from(keep_bytes) * u128::from(MOST_OF_KEEP_PERCENT) / 100) as u64
}

/// An error with its causes, each told once: many name their cause themselves.
pub fn explain(err: &anyhow::Error) -> String {
    let mut text = err.to_string();
    for cause in err.chain().skip(1).map(|cause| cause.to_string()) {
        if !text.ends_with(&cause) {
            text = format!("{text}: {cause}");
        }
    }
    text
}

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

pub use crate::output::KeepSource;

/// Resolve live kernel keep ceiling from `AWAY_STATS(18)` when available,
/// falling back cleanly to `worker.toml` on stock ABI v2 kernels.
pub fn resolve_live_keep(
    control: &dyn VirtaxControl,
    worker_keep_bytes: Option<u64>,
) -> Result<(Option<u64>, KeepSource, Option<AwayStats>)> {
    match control.away_stats() {
        Ok(stats) => Ok((stats.keep_bytes, KeepSource::Kernel, Some(stats))),
        Err(SysError::Unsupported { .. }) => {
            let source = if worker_keep_bytes.is_some() {
                KeepSource::Config
            } else {
                KeepSource::None
            };
            Ok((worker_keep_bytes, source, None))
        }
        Err(err) => Err(err.into()),
    }
}

/// Resolve a priority target that may be either a kernel region name (`region-N`)
/// or a Virtax machine ID (`mch_*`) mapped via `held.json`.
/// Returns `(region_name, resolved_from_machine_id)`.
pub fn resolve_priority_target(
    target: &str,
    meta: &HeldMetadata,
) -> Result<(String, Option<String>)> {
    if meta.machines.contains_key(target) {
        return match meta.regions_of(target).as_slice() {
            [] => bail!("machine '{target}' has no memory regions recorded in held.json"),
            [single] => Ok(((*single).to_string(), Some(target.to_string()))),
            many => bail!(
                "machine '{target}' maps to multiple memory regions ({}); pass an explicit region name",
                many.join(", ")
            ),
        };
    }
    if target.starts_with("mch_") {
        bail!("machine '{target}' is not in held.json: it does not run on this host, or the file cannot be read");
    }
    Ok((target.to_string(), None))
}

/// As `resolve_priority_target`, for a target that may come and go: none when it
/// names a machine that is not on this host now.
pub fn locate(target: &str, meta: &HeldMetadata) -> Result<Option<String>> {
    if target.starts_with("mch_") && meta.regions_of(target).is_empty() {
        return Ok(None);
    }
    let (region, _) = resolve_priority_target(target, meta)?;
    Ok(Some(region))
}

/// Set or query a region's eviction priority tier via `REGION_PRIORITY(17)`.
pub fn execute_priority(
    control: &dyn VirtaxControl,
    region: &str,
    tier: Option<RegionPriority>,
) -> Result<PriorityResult> {
    match control.region_priority(region, tier) {
        Ok(res) => Ok(res),
        Err(SysError::Unsupported { .. }) => {
            bail!("kernel module does not support REGION_PRIORITY(17) (-ENOTTY); load patched virtax_host.ko with tiered eviction enabled")
        }
        Err(err) => Err(err.into()),
    }
}

/// Execute an atomic `PUT_AWAY(11)` keep update against `VirtaxControl`.
#[allow(clippy::too_many_arguments)]
pub fn execute_keep(
    control: &dyn VirtaxControl,
    backing_file: &str,
    requested_keep_bytes: Option<u64>,
    previous_keep_bytes: Option<u64>,
    previous_keep_source: KeepSource,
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
    if !disabled && requested_keep_bytes.is_some_and(|k| k < awayctl_sys::MIN_KEEP) && !allow_zero {
        bail!(
            "refusing keep < {} B: a machine can need two pages in memory at once, so running machines may stall under a smaller ceiling; pass --allow-zero to confirm on a host with no running machines, or --disable to remove the keep limit",
            awayctl_sys::MIN_KEEP
        );
    }
    let keep_arg = if disabled { None } else { requested_keep_bytes };
    let res = control.put_away(backing_file, keep_arg).map_err(|err| {
        let in_use = matches!(&err, SysError::Ioctl { source, .. } if source.kind() == std::io::ErrorKind::ResourceBusy);
        let err = anyhow::Error::from(err);
        if in_use {
            return err.context("the put-away file holds pages of running VMs, so it can be neither left nor changed now");
        }
        err
    })?;
    Ok(KeepOutput {
        file: backing_file.to_string(),
        disabled,
        previous_keep_bytes,
        previous_keep_source,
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
    fn an_error_that_names_its_cause_does_not_name_it_twice() {
        let missing = crate::metadata::load_held_json(Path::new("/nonexistent/held.json"));
        let err = anyhow::Error::from(missing.unwrap_err()).context("reading the host");
        let text = explain(&err);
        assert!(
            text.starts_with("reading the host: failed to read held.json"),
            "{text}"
        );
        assert_eq!(text.matches("os error").count(), 1, "{text}");
    }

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
            KeepSource::Kernel,
            Some(4 * 1024 * 1024 * 1024),
            false,
            false,
        )
        .unwrap();
        assert_eq!(out.keeping_bytes, Some(256 * 1024 * 1024));
        assert_eq!(out.previous_keep_source, KeepSource::Kernel);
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
            KeepSource::Config,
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
        assert!(execute_keep(
            &mock,
            "",
            Some(256 * 1024 * 1024),
            None,
            KeepSource::None,
            None,
            false,
            false
        )
        .is_err());
        assert!(execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            None,
            None,
            KeepSource::None,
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
            KeepSource::None,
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
            KeepSource::None,
            None,
            false,
            false,
        )
        .is_err());
        assert!(execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            Some(awayctl_sys::MIN_KEEP - 1),
            None,
            KeepSource::None,
            None,
            false,
            false,
        )
        .is_err());
        assert!(mock.with_put_away_calls().is_empty());
        assert!(execute_keep(
            &MockControl::default(),
            "/var/lib/virtax/away/memory",
            Some(awayctl_sys::MIN_KEEP),
            None,
            KeepSource::None,
            None,
            false,
            false,
        )
        .is_ok());

        let zero_ok = execute_keep(
            &mock,
            "/var/lib/virtax/away/memory",
            Some(0),
            None,
            KeepSource::None,
            None,
            false,
            true,
        )
        .unwrap();
        assert_eq!(zero_ok.keeping_bytes, Some(0));

        let dis = execute_keep(&mock, "", None, None, KeepSource::None, None, true, false).unwrap();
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
    fn resolve_live_keep_prefers_kernel_and_falls_back_to_config() {
        let stock = MockControl::default();
        let (k, src, stats) = resolve_live_keep(&stock, Some(512 * 1024 * 1024)).unwrap();
        assert_eq!(k, Some(512 * 1024 * 1024));
        assert_eq!(src, KeepSource::Config);
        assert!(stats.is_none());

        let (k_none, src_none, _) = resolve_live_keep(&stock, None).unwrap();
        assert_eq!(k_none, None);
        assert_eq!(src_none, KeepSource::None);

        let patched = MockControl {
            away_stats: Some(AwayStats {
                keep_bytes: Some(256 * 1024 * 1024),
                features: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (k_kern, src_kern, stats_kern) =
            resolve_live_keep(&patched, Some(512 * 1024 * 1024)).unwrap();
        assert_eq!(k_kern, Some(256 * 1024 * 1024));
        assert_eq!(src_kern, KeepSource::Kernel);
        assert_eq!(stats_kern.unwrap().features, 3);
    }

    #[test]
    fn execute_priority_and_cli_parse_priority_and_pin() {
        use crate::cli::{Cli, Command};
        use clap::Parser;

        let parsed_prio = Cli::try_parse_from(["awayctl", "priority", "r-a", "bulk"]).unwrap();
        assert!(matches!(parsed_prio.command, Command::Priority(_)));
        let parsed_query = Cli::try_parse_from(["awayctl", "priority", "r-a", "query"]).unwrap();
        assert!(matches!(parsed_query.command, Command::Priority(_)));
        let parsed_pin = Cli::try_parse_from(["awayctl", "pin", "r-a", "--json"]).unwrap();
        assert!(matches!(parsed_pin.command, Command::Pin(_)));
        assert!(Cli::try_parse_from(["awayctl", "priority", "r-a", "invalid"]).is_err());

        let mock = MockControl::default();
        mock.region_priorities
            .borrow_mut()
            .insert("r-a".into(), RegionPriority::Normal);
        let pinned = execute_priority(&mock, "r-a", Some(RegionPriority::Pinned)).unwrap();
        assert_eq!(pinned.previous, RegionPriority::Normal);
        assert_eq!(pinned.priority, RegionPriority::Pinned);
        assert!(!pinned.queried);

        let queried = execute_priority(&mock, "r-a", None).unwrap();
        assert_eq!(queried.priority, RegionPriority::Pinned);
        assert!(queried.queried);

        let mut stock = MockControl {
            priority_unsupported: true,
            ..Default::default()
        };
        let err = execute_priority(&stock, "r-a", Some(RegionPriority::Bulk)).unwrap_err();
        assert!(err.to_string().contains("REGION_PRIORITY(17)"));
        stock.priority_unsupported = false;
        assert!(execute_priority(&stock, "r-a", None).is_err());
    }

    #[test]
    fn status_and_keep_json_preserve_v2_fields_and_add_sources() {
        use crate::output::{format_watch_line, StatusOutput};
        use crate::watch::{WatchAction, WatchDecision};

        let status = StatusOutput {
            abi_version: 2,
            held: HostHeld {
                in_memory: 4096,
                put_away: 0,
                room: 8192,
                layers: 1,
                regions: 1,
            },
            keep_source: KeepSource::Config,
            away_stats: None,
            worker_put_away: None,
            psi: None,
            warnings: Vec::new(),
        };
        let sjson: serde_json::Value = serde_json::to_value(&status).unwrap();
        assert_eq!(sjson["abi_version"], 2);
        assert_eq!(sjson["keep_source"], "config");
        assert!(sjson["away_stats"].is_null());
        assert_eq!(sjson["held"]["in_memory"], 4096);

        let keep = KeepOutput {
            file: "/away/mem".into(),
            disabled: false,
            previous_keep_bytes: Some(8192),
            previous_keep_source: KeepSource::Kernel,
            backing_size_bytes: None,
            requested_keep_bytes: Some(4096),
            keeping_bytes: Some(4096),
            room_bytes: 16384,
            latency_us: 15,
            ephemeral: true,
        };
        let kjson: serde_json::Value = serde_json::to_value(&keep).unwrap();
        assert_eq!(kjson["previous_keep_source"], "kernel");
        assert_eq!(kjson["keeping_bytes"], 4096);

        let line = format_watch_line(&WatchDecision {
            timestamp_ms: 0,
            psi_metric: crate::cli::PsiMetric::Full,
            psi_value: 12.0,
            psi_full_avg10: 12.0,
            psi_full_total_us: 0,
            psi_some_avg10: 12.0,
            pages_brought_in_per_sec: Some(612.3),
            in_memory_bytes: 4096,
            put_away_bytes: 4096,
            room_bytes: 8192,
            old_keep_bytes: 4096,
            new_keep_bytes: 8192,
            action: WatchAction::RelaxThrashGuard,
            reason: "thrash".into(),
            applied: true,
            dry_run: false,
            ioctl_us: Some(21),
        });
        assert!(line.contains("[RELAX_THRASH_GUARD]"));
        assert!(line.contains("thrash=612.3pg/s"));
    }

    #[test]
    fn priority_output_serializes_set_and_query() {
        for (tier, text) in [
            (RegionPriority::Bulk, "bulk"),
            (RegionPriority::Normal, "normal"),
            (RegionPriority::High, "high"),
            (RegionPriority::Pinned, "pinned"),
        ] {
            let encoded = serde_json::to_string(&tier).unwrap();
            assert_eq!(encoded, format!("\"{text}\""));
            let decoded: RegionPriority = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, tier);
        }
        let out = PriorityResult {
            region: "r-a".into(),
            priority: RegionPriority::Pinned,
            previous: RegionPriority::Normal,
            queried: false,
        };
        let json: serde_json::Value = serde_json::to_value(&out).unwrap();
        assert_eq!(json["region"], "r-a");
        assert_eq!(json["priority"], "pinned");
        assert_eq!(json["previous"], "normal");
        assert_eq!(json["queried"], false);
    }

    #[test]
    fn watch_cli_parses_thrash_high() {
        use crate::cli::{Cli, Command};
        use clap::Parser;

        let parsed = Cli::try_parse_from([
            "awayctl",
            "watch",
            "--min-keep",
            "128MiB",
            "--max-keep",
            "1GiB",
            "--thrash-high",
            "500.5",
        ])
        .unwrap();
        match parsed.command {
            Command::Watch(args) => assert_eq!(args.thrash_high, Some(500.5)),
            other => panic!("expected Watch, got {other:?}"),
        }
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

    #[test]
    fn keep_source_serializes_expected_strings() {
        assert_eq!(
            serde_json::to_string(&KeepSource::Kernel).unwrap(),
            "\"kernel\""
        );
        assert_eq!(
            serde_json::to_string(&KeepSource::Config).unwrap(),
            "\"config\""
        );
        assert_eq!(
            serde_json::to_string(&KeepSource::None).unwrap(),
            "\"none\""
        );
    }

    #[test]
    fn resolve_priority_target_handles_region_and_machine_id() {
        use crate::metadata::parse_held_json;

        let meta = parse_held_json(
            r#"{
                "mch_one": { "regions": [{ "name": "region-1" }] },
                "mch_multi": { "regions": [{ "name": "region-2" }, { "name": "region-3" }] },
                "mch_empty": { "regions": [] }
            }"#,
            "held.json",
        )
        .unwrap();

        assert_eq!(
            resolve_priority_target("region-9", &meta).unwrap(),
            ("region-9".to_string(), None)
        );
        assert_eq!(
            resolve_priority_target("mch_one", &meta).unwrap(),
            ("region-1".to_string(), Some("mch_one".to_string()))
        );
        assert!(resolve_priority_target("mch_missing", &meta).is_err());
        assert!(resolve_priority_target("mch_empty", &meta).is_err());
        let err_multi = resolve_priority_target("mch_multi", &meta).unwrap_err();
        assert!(err_multi.to_string().contains("region-2, region-3"));
    }
}
