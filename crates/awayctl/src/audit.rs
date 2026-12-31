use awayctl_sys::{HostHeld, SysError, VirtaxControl, MOST_LAYERS};
use serde::{Deserialize, Serialize};

use crate::metadata::{build_layer_stack, HeldMetadata};

pub const DEFAULT_WARN_LAYERS: usize = 48;
pub const CRITICAL_LAYERS_THRESHOLD: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditSeverity {
    Warning,
    Critical,
    Blocker,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditFinding {
    pub kind: String,
    pub severity: AuditSeverity,
    pub region: Option<String>,
    pub machine_id: Option<String>,
    pub own_layer: Option<String>,
    pub held_bytes: Option<u64>,
    pub away_bytes: Option<u64>,
    pub layer_depth: Option<usize>,
    pub in_held_json: Option<bool>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    pub drain_ready: bool,
    pub blocker_count: usize,
    pub warning_count: usize,
    pub critical_count: usize,
    pub kernel_held: HostHeld,
    pub listed_regions: usize,
    pub duplicates_dropped: usize,
    pub most_layers_limit: usize,
    pub warn_layers_threshold: usize,
    pub findings: Vec<AuditFinding>,
    pub warnings: Vec<String>,
}

/// Inspect kernel state and `held.json` for orphan regions, swapped pages, unmatched regions,
/// orphan layers, and deep layer stacks approaching `MOST_LAYERS = 64`.
pub fn run_audit(
    control: &dyn VirtaxControl,
    meta: &HeldMetadata,
    warn_layers: usize,
    mut warnings: Vec<String>,
) -> Result<AuditReport, SysError> {
    let held = control.held()?;
    let snap = control.regions()?;
    let mut findings = Vec::new();

    if snap.duplicates_dropped > 0 {
        warnings.push(format!(
            "REGIONS pagination deduplicated {} duplicate entries during audit snapshot",
            snap.duplicates_dropped
        ));
    }
    if snap.entries.len() as u64 != held.regions {
        warnings.push(format!(
            "region count drift detected: listed={}, kernel_held={}",
            snap.entries.len(),
            held.regions
        ));
    }

    if held.put_away > 0 {
        findings.push(AuditFinding {
            kind: "global_put_away".to_string(),
            severity: AuditSeverity::Blocker,
            region: None,
            machine_id: None,
            own_layer: None,
            held_bytes: Some(held.in_memory),
            away_bytes: Some(held.put_away),
            layer_depth: None,
            in_held_json: None,
            message: format!(
                "kernel reports {} bytes currently put away; module swap drain will block until paged back in",
                held.put_away
            ),
        });
    }

    if held.regions > 0 && snap.entries.is_empty() {
        findings.push(AuditFinding {
            kind: "active_regions".to_string(),
            severity: AuditSeverity::Blocker,
            region: None,
            machine_id: None,
            own_layer: None,
            held_bytes: Some(held.in_memory),
            away_bytes: Some(held.put_away),
            layer_depth: None,
            in_held_json: None,
            message: format!(
                "kernel reports {} active region(s); virtax-install up refuses module swap until all regions are cleared",
                held.regions
            ),
        });
    }

    if held.layers > 0 && snap.entries.is_empty() {
        findings.push(AuditFinding {
            kind: "orphan_layers".to_string(),
            severity: AuditSeverity::Blocker,
            region: None,
            machine_id: None,
            own_layer: None,
            held_bytes: Some(held.in_memory),
            away_bytes: Some(held.put_away),
            layer_depth: None,
            in_held_json: None,
            message: format!(
                "kernel holds {} layer(s) with zero active regions; module swap drain may block",
                held.layers
            ),
        });
    }

    for entry in &snap.entries {
        let (mch_name, in_held_json, stack) = build_layer_stack(&entry.region, &entry.own, meta);
        let machine_id = in_held_json.then_some(mch_name);
        let layer_depth = stack.len();

        if !entry.taken && !entry.mapped {
            let note = if in_held_json {
                "present in held.json"
            } else {
                "absent from held.json"
            };
            findings.push(AuditFinding {
                kind: "orphan_region".to_string(),
                severity: AuditSeverity::Blocker,
                region: Some(entry.region.clone()),
                machine_id: machine_id.clone(),
                own_layer: Some(entry.own.clone()),
                held_bytes: Some(entry.held_bytes),
                away_bytes: Some(entry.away_bytes),
                layer_depth: Some(layer_depth),
                in_held_json: Some(in_held_json),
                message: format!(
                    "region '{}' has taken=0 and mapped=0 ({note})",
                    entry.region
                ),
            });
        } else {
            findings.push(AuditFinding {
                kind: "active_region".to_string(),
                severity: AuditSeverity::Blocker,
                region: Some(entry.region.clone()),
                machine_id: machine_id.clone(),
                own_layer: Some(entry.own.clone()),
                held_bytes: Some(entry.held_bytes),
                away_bytes: Some(entry.away_bytes),
                layer_depth: Some(layer_depth),
                in_held_json: Some(in_held_json),
                message: format!(
                    "region '{}' is still live in virtax_host.ko (taken={}, mapped={}); drain or stop VMs before swapping module",
                    entry.region, entry.taken, entry.mapped
                ),
            });
            if !in_held_json {
                findings.push(AuditFinding {
                    kind: "unmatched_region".to_string(),
                    severity: AuditSeverity::Warning,
                    region: Some(entry.region.clone()),
                    machine_id: None,
                    own_layer: Some(entry.own.clone()),
                    held_bytes: Some(entry.held_bytes),
                    away_bytes: Some(entry.away_bytes),
                    layer_depth: Some(layer_depth),
                    in_held_json: Some(false),
                    message: format!(
                        "region '{}' is live in kernel (taken={}, mapped={}) but absent from held.json",
                        entry.region, entry.taken, entry.mapped
                    ),
                });
            }
        }

        if entry.away_bytes > 0 {
            findings.push(AuditFinding {
                kind: "active_swap_holder".to_string(),
                severity: AuditSeverity::Blocker,
                region: Some(entry.region.clone()),
                machine_id: machine_id.clone(),
                own_layer: Some(entry.own.clone()),
                held_bytes: Some(entry.held_bytes),
                away_bytes: Some(entry.away_bytes),
                layer_depth: Some(layer_depth),
                in_held_json: Some(in_held_json),
                message: format!(
                    "region '{}' holds {} bytes in put_away backing file",
                    entry.region, entry.away_bytes
                ),
            });
        }

        if layer_depth >= CRITICAL_LAYERS_THRESHOLD {
            findings.push(AuditFinding {
                kind: "layer_depth_critical".to_string(),
                severity: AuditSeverity::Critical,
                region: Some(entry.region.clone()),
                machine_id,
                own_layer: Some(entry.own.clone()),
                held_bytes: Some(entry.held_bytes),
                away_bytes: Some(entry.away_bytes),
                layer_depth: Some(layer_depth),
                in_held_json: Some(in_held_json),
                message: format!(
                    "region '{}' layer depth {layer_depth} is critically close to MOST_LAYERS={MOST_LAYERS}",
                    entry.region
                ),
            });
        } else if layer_depth >= warn_layers {
            findings.push(AuditFinding {
                kind: "layer_depth_warning".to_string(),
                severity: AuditSeverity::Warning,
                region: Some(entry.region.clone()),
                machine_id,
                own_layer: Some(entry.own.clone()),
                held_bytes: Some(entry.held_bytes),
                away_bytes: Some(entry.away_bytes),
                layer_depth: Some(layer_depth),
                in_held_json: Some(in_held_json),
                message: format!(
                    "region '{}' layer depth {layer_depth} meets warning threshold {warn_layers} (MOST_LAYERS={MOST_LAYERS})",
                    entry.region
                ),
            });
        }
    }

    match control.away_stats() {
        Ok(stats) => {
            if let Some(keep_bytes) = stats.keep_bytes {
                if stats.pinned_regions > 0 && stats.in_memory_bytes > keep_bytes {
                    findings.push(AuditFinding {
                        kind: "pinned_exceeds_keep".to_string(),
                        severity: AuditSeverity::Warning,
                        region: None,
                        machine_id: None,
                        own_layer: None,
                        held_bytes: Some(stats.in_memory_bytes),
                        away_bytes: Some(stats.put_away_bytes),
                        layer_depth: None,
                        in_held_json: None,
                        message: format!(
                            "pinned_exceeds_keep: host in_memory ({} B) is over the keep ceiling ({} B) with {} pinned region(s) set (pinned pages are never evicted, so keep is a soft ceiling; also seen briefly while eviction catches up)",
                            stats.in_memory_bytes, keep_bytes, stats.pinned_regions
                        ),
                    });
                }
            }
        }
        Err(SysError::Unsupported { .. }) => {}
        Err(err) => {
            warnings.push(format!("AWAY_STATS(18) unavailable during audit: {err}"));
        }
    }

    let blocker_count = findings
        .iter()
        .filter(|f| f.severity == AuditSeverity::Blocker)
        .count();
    let critical_count = findings
        .iter()
        .filter(|f| f.severity == AuditSeverity::Critical)
        .count();
    let warning_count = findings
        .iter()
        .filter(|f| f.severity == AuditSeverity::Warning)
        .count();

    let drain_ready =
        blocker_count == 0 && held.put_away == 0 && held.regions == 0 && held.layers == 0;

    Ok(AuditReport {
        drain_ready,
        blocker_count,
        warning_count,
        critical_count,
        kernel_held: held,
        listed_regions: snap.entries.len(),
        duplicates_dropped: snap.duplicates_dropped,
        most_layers_limit: MOST_LAYERS,
        warn_layers_threshold: warn_layers,
        findings,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::parse_held_json;
    use awayctl_sys::{ListedRegion, MockControl};

    #[test]
    fn clean_host_is_drain_ready() {
        let mock = MockControl {
            held: HostHeld {
                in_memory: 0,
                put_away: 0,
                room: 4096 * 1024,
                layers: 0,
                regions: 0,
            },
            ..Default::default()
        };

        let report = run_audit(
            &mock,
            &HeldMetadata::default(),
            DEFAULT_WARN_LAYERS,
            Vec::new(),
        )
        .unwrap();
        assert!(report.drain_ready);
        assert_eq!(report.blocker_count, 0);
        assert!(report.findings.is_empty());
    }

    #[test]
    fn flags_orphan_region_and_active_swap_holder_as_blockers() {
        let mock = MockControl {
            held: HostHeld {
                in_memory: 8192,
                put_away: 4096,
                room: 1024 * 1024,
                layers: 2,
                regions: 2,
            },
            regions: vec![
                ListedRegion {
                    region: "reg-orphan".into(),
                    own: "lay-1".into(),
                    memory: "mem-1".into(),
                    size_bytes: 8192,
                    held_bytes: 4096,
                    away_bytes: 0,
                    taken: false,
                    mapped: false,
                },
                ListedRegion {
                    region: "reg-swap".into(),
                    own: "lay-2".into(),
                    memory: "mem-2".into(),
                    size_bytes: 8192,
                    held_bytes: 4096,
                    away_bytes: 4096,
                    taken: true,
                    mapped: true,
                },
            ],
            ..Default::default()
        };

        let report = run_audit(
            &mock,
            &HeldMetadata::default(),
            DEFAULT_WARN_LAYERS,
            Vec::new(),
        )
        .unwrap();
        assert!(!report.drain_ready);
        assert!(report.findings.iter().any(|f| {
            f.kind == "orphan_region"
                && f.severity == AuditSeverity::Blocker
                && f.region.as_deref() == Some("reg-orphan")
                && f.in_held_json == Some(false)
        }));
        assert!(report.findings.iter().any(|f| {
            f.kind == "active_swap_holder"
                && f.severity == AuditSeverity::Blocker
                && f.region.as_deref() == Some("reg-swap")
        }));
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == "global_put_away" && f.severity == AuditSeverity::Blocker));
    }

    #[test]
    fn flags_deep_layer_chain_warning_and_critical() {
        let under_50: Vec<String> = (0..49).map(|i| format!("\"l{i}\"")).collect();
        let under_61: Vec<String> = (0..60).map(|i| format!("\"k{i}\"")).collect();
        let json = format!(
            r#"{{
                "mch_w": {{ "regions": [{{ "name": "reg-w", "own": "own-w", "under": [{}] }}] }},
                "mch_c": {{ "regions": [{{ "name": "reg-c", "own": "own-c", "under": [{}] }}] }}
            }}"#,
            under_50.join(","),
            under_61.join(",")
        );
        let meta = parse_held_json(&json, "held.json").unwrap();
        let mock = MockControl {
            held: HostHeld {
                in_memory: 8192,
                put_away: 0,
                room: 4096,
                layers: 111,
                regions: 2,
            },
            regions: vec![
                ListedRegion {
                    region: "reg-w".into(),
                    own: "own-w".into(),
                    memory: "mem-w".into(),
                    size_bytes: 4096,
                    held_bytes: 4096,
                    away_bytes: 0,
                    taken: true,
                    mapped: true,
                },
                ListedRegion {
                    region: "reg-c".into(),
                    own: "own-c".into(),
                    memory: "mem-c".into(),
                    size_bytes: 4096,
                    held_bytes: 4096,
                    away_bytes: 0,
                    taken: true,
                    mapped: true,
                },
            ],
            ..Default::default()
        };

        let report = run_audit(&mock, &meta, DEFAULT_WARN_LAYERS, Vec::new()).unwrap();
        assert!(!report.drain_ready);
        assert_eq!(report.blocker_count, 2);
        assert_eq!(report.warning_count, 1);
        assert_eq!(report.critical_count, 1);
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == "active_region" && f.severity == AuditSeverity::Blocker));
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == "layer_depth_warning" && f.layer_depth == Some(50)));
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == "layer_depth_critical" && f.layer_depth == Some(61)));
    }

    #[test]
    fn flags_orphan_layers_when_no_regions_exist() {
        let mock = MockControl {
            held: HostHeld {
                in_memory: 4096,
                put_away: 0,
                room: 1024 * 1024,
                layers: 2,
                regions: 0,
            },
            ..Default::default()
        };
        let report = run_audit(
            &mock,
            &HeldMetadata::default(),
            DEFAULT_WARN_LAYERS,
            Vec::new(),
        )
        .unwrap();
        assert!(!report.drain_ready);
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == "orphan_layers" && f.severity == AuditSeverity::Blocker));
    }

    #[test]
    fn flags_pinned_exceeds_keep_as_non_fatal_warning() {
        let mock = MockControl {
            held: HostHeld {
                in_memory: 512 * 1024 * 1024,
                put_away: 0,
                room: 1024 * 1024 * 1024,
                layers: 0,
                regions: 0,
            },
            away_stats: Some(awayctl_sys::AwayStats {
                keep_bytes: Some(256 * 1024 * 1024),
                in_memory_bytes: 512 * 1024 * 1024,
                pinned_regions: 1,
                features: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        let report = run_audit(
            &mock,
            &HeldMetadata::default(),
            DEFAULT_WARN_LAYERS,
            Vec::new(),
        )
        .unwrap();
        assert!(report.drain_ready);
        assert_eq!(report.blocker_count, 0);
        assert_eq!(report.warning_count, 1);
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == "pinned_exceeds_keep" && f.severity == AuditSeverity::Warning));
    }
}
