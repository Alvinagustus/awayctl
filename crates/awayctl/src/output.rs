use awayctl_sys::HostHeld;
use serde::Serialize;

use crate::attribution::{AttributionReport, Reconciliation};
use crate::audit::{AuditReport, AuditSeverity};
use crate::bytes::{format_bytes, format_bytes_exact, format_signed_bytes};
use crate::config::WorkerPutAwayConfig;
use crate::psi::MemoryPsi;
use crate::watch::{WatchAction, WatchDecision};

#[derive(Debug, Serialize)]
pub struct StatusOutput {
    pub abi_version: u32,
    pub held: HostHeld,
    pub worker_put_away: Option<WorkerPutAwayConfig>,
    pub psi: Option<MemoryPsi>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct KeepOutput {
    pub file: String,
    pub disabled: bool,
    pub previous_keep_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backing_size_bytes: Option<u64>,
    pub requested_keep_bytes: Option<u64>,
    pub keeping_bytes: Option<u64>,
    pub room_bytes: u64,
    pub latency_us: u64,
    pub ephemeral: bool,
}

pub fn print_json<T: Serialize>(value: &T) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub fn print_status_human(status: &StatusOutput) {
    println!("Virtax Host Status (ABI v{})", status.abi_version);
    println!("  in_memory : {}", format_bytes(status.held.in_memory));
    println!("  put_away  : {}", format_bytes(status.held.put_away));
    println!("  room      : {}", format_bytes(status.held.room));
    println!("  layers    : {}", status.held.layers);
    println!("  regions   : {}", status.held.regions);

    match &status.worker_put_away {
        Some(cfg) => {
            println!("Worker Config ([own.put_away]):");
            println!(
                "  file      : {}",
                if cfg.file.is_empty() {
                    "<empty>"
                } else {
                    &cfg.file
                }
            );
            if let Some(k) = cfg.keep_bytes {
                println!("  keep      : {} ({k} B)", format_bytes(k));
            }
            if let Some(s) = cfg.size_bytes {
                println!("  size      : {} ({s} B)", format_bytes(s));
            }
        }
        None => {
            println!("Worker Config ([own.put_away]): not configured");
        }
    }

    match status.psi {
        Some(psi) => {
            println!("Memory PSI (/proc/pressure/memory):");
            println!(
                "  some      : avg10={:.2} avg60={:.2} avg300={:.2} total={} us",
                psi.some.avg10, psi.some.avg60, psi.some.avg300, psi.some.total_us
            );
            println!(
                "  full      : avg10={:.2} avg60={:.2} avg300={:.2} total={} us",
                psi.full.avg10, psi.full.avg60, psi.full.avg300, psi.full.total_us
            );
        }
        None => {
            println!("Memory PSI (/proc/pressure/memory): unavailable");
        }
    }
}

fn print_reconciliation_footer(rec: &Reconciliation) {
    println!();
    println!("Reconciliation vs HELD(12):");
    println!(
        "  regions        : listed={} kernel={} drift={:+} duplicates_dropped={}",
        rec.listed_regions, rec.kernel_regions, rec.region_count_drift, rec.duplicates_dropped
    );
    println!(
        "  region sums    : held={} away={} total={}",
        format_bytes(rec.sum_region_held_bytes),
        format_bytes(rec.sum_region_away_bytes),
        format_bytes(rec.sum_region_resident_bytes)
    );
    println!(
        "  dedup HOLDS(8) : {} ({} distinct layers) vs kernel={} delta={}",
        format_bytes(rec.dedup_holds_bytes),
        rec.distinct_layers_queried,
        format_bytes(rec.kernel_total_bytes),
        format_signed_bytes(rec.holds_vs_kernel_delta_bytes)
    );
}

pub fn print_top_human(report: &AttributionReport) {
    if report.regions.is_empty() {
        println!("No active regions reported by kernel.");
        print_reconciliation_footer(&report.reconciliation);
        return;
    }

    println!(
        "{:<18} {:<20} {:>11} {:>11} {:>11} {:>11} {:>11} {:>5}",
        "MACHINE", "REGION", "HELD(RAM)", "AWAY(SWAP)", "SIZE", "UNIQUE", "SHARED", "DEPTH"
    );
    println!("{}", "-".repeat(106));

    for r in &report.regions {
        println!(
            "{:<18} {:<20} {:>11} {:>11} {:>11} {:>11} {:>11} {:>5}",
            truncate(&r.machine_id, 18),
            truncate(&r.region, 20),
            format_bytes(r.held_bytes),
            format_bytes(r.away_bytes),
            format_bytes(r.size_bytes),
            format_bytes(r.unique_bytes),
            format_bytes(r.shared_cow_bytes),
            r.layer_depth,
        );
    }
    print_reconciliation_footer(&report.reconciliation);
}

pub fn print_layers_human(report: &AttributionReport, shared_only: bool) {
    let rows = &report.layers;

    if rows.is_empty() {
        println!(
            "{}",
            if shared_only {
                "No shared CoW layers found."
            } else {
                "No layers reported."
            }
        );
        print_reconciliation_footer(&report.reconciliation);
        return;
    }

    println!(
        "{:<24} {:<8} {:>4} {:>6} {:>12} MACHINES",
        "LAYER", "CLASS", "REF", "RUNS", "BYTES"
    );
    println!("{}", "-".repeat(86));

    for l in rows {
        let machines = if l.machines.is_empty() {
            "-".to_string()
        } else {
            l.machines.join(",")
        };
        println!(
            "{:<24} {:<8} {:>4} {:>6} {:>12} {}",
            truncate(&l.layer, 24),
            l.classification,
            l.refcount,
            l.run_count,
            format_bytes(l.total_bytes),
            machines,
        );
    }
    print_reconciliation_footer(&report.reconciliation);
}

pub fn print_audit_human(report: &AuditReport) {
    let status = if report.drain_ready {
        "DRAIN READY"
    } else {
        "DRAIN BLOCKED"
    };
    println!(
        "Audit Result: {status} (blockers={}, critical={}, warnings={}, regions={}, put_away={})",
        report.blocker_count,
        report.critical_count,
        report.warning_count,
        report.listed_regions,
        format_bytes(report.kernel_held.put_away),
    );

    if report.findings.is_empty() {
        println!("  No findings.");
        return;
    }

    println!();
    println!("{:<9} {:<22} {:<20} DETAIL", "SEVERITY", "KIND", "REGION");
    println!("{}", "-".repeat(96));
    for f in &report.findings {
        let sev = match f.severity {
            AuditSeverity::Blocker => "BLOCKER",
            AuditSeverity::Critical => "CRITICAL",
            AuditSeverity::Warning => "WARNING",
        };
        let region = f.region.as_deref().unwrap_or("<global>");
        println!(
            "{:<9} {:<22} {:<20} {}",
            sev,
            f.kind,
            truncate(region, 20),
            f.message
        );
    }
}

fn format_optional_keep(val: Option<u64>) -> String {
    match val {
        Some(v) => format!("{} ({v} B)", format_bytes(v)),
        None => "unlimited".to_string(),
    }
}

pub fn print_keep_human(res: &KeepOutput) {
    if res.disabled {
        println!("Updated put_away: DISABLED (empty backing file, unlimited keep)");
    } else {
        println!("Updated put_away atomically (zero drain):");
        println!("  file      : {}", res.file);
    }
    if let Some(prev) = res.previous_keep_bytes {
        println!(
            "  cfg keep  : {} ({prev} B) (from worker.toml)",
            format_bytes(prev)
        );
    }
    println!(
        "  requested : {}",
        format_optional_keep(res.requested_keep_bytes)
    );
    println!("  keeping   : {}", format_optional_keep(res.keeping_bytes));
    println!(
        "  room      : {} ({} B)",
        format_bytes(res.room_bytes),
        res.room_bytes
    );
    println!("  latency   : {} us", res.latency_us);
    println!("  ephemeral : true (lives in virtax_host.ko RAM until virtax-worker restarts)");

    if let (false, Some(req_bytes)) = (res.disabled, res.requested_keep_bytes) {
        println!();
        println!("To persist across virtax-worker restarts, set in cluster.toml:");
        println!("  [worker.put_away]");
        println!("  file = {:?}", res.file);
        if let Some(size_bytes) = res.backing_size_bytes {
            println!("  size = \"{}\"", format_bytes_exact(size_bytes));
        } else {
            println!("  size = \"<backing-file-size>\"");
        }
        println!("  keep = \"{}\"", format_bytes_exact(req_bytes));
    }
}

pub fn format_watch_line(d: &WatchDecision) -> String {
    let action = match d.action {
        WatchAction::Init => "INIT",
        WatchAction::Restore => "RESTORE",
        WatchAction::Tighten => "TIGHTEN",
        WatchAction::Relax => "RELAX",
        WatchAction::RelaxRoomGuard => "RELAX_ROOM_GUARD",
        WatchAction::RoomFloorGuard => "ROOM_FLOOR_GUARD",
        WatchAction::Cooldown => "COOLDOWN",
        WatchAction::Hold => "HOLD",
    };
    let mode = if d.dry_run { " [dry-run]" } else { "" };
    let ioctl = d
        .ioctl_us
        .map(|u| format!(" ioctl={u}us"))
        .unwrap_or_default();
    let psi_tag = match d.psi_metric {
        crate::cli::PsiMetric::Full => format!("psi_full={:.2}", d.psi_full_avg10),
        crate::cli::PsiMetric::Some => format!("psi_some={:.2}", d.psi_some_avg10),
    };
    format!(
        "[{action}{mode}] {psi_tag} room={} in_mem={} away={} keep={} -> {}{ioctl} ({})",
        format_bytes(d.room_bytes),
        format_bytes(d.in_memory_bytes),
        format_bytes(d.put_away_bytes),
        format_bytes(d.old_keep_bytes),
        format_bytes(d.new_keep_bytes),
        d.reason
    )
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(3);
    let prefix: String = s.chars().take(keep).collect();
    format!("{prefix}...")
}
