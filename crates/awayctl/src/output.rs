use std::fmt;
use std::io::{self, Write};

use awayctl_sys::{AwayStats, HostHeld, PriorityResult};
use serde::Serialize;

use crate::attribution::{AttributionReport, Reconciliation};
use crate::audit::{AuditReport, AuditSeverity};
use crate::bytes::{format_bytes, format_bytes_exact, format_signed_bytes};
use crate::config::WorkerPutAwayConfig;
use crate::guard::{GuardEnd, GuardPass, GuardSummary};
use crate::pins::{PinState, SavedPin};
use crate::psi::MemoryPsi;
use crate::watch::{WatchAction, WatchDecision};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepSource {
    Kernel,
    Config,
    None,
}

impl KeepSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kernel => "kernel",
            Self::Config => "config",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StatusOutput {
    pub abi_version: u32,
    pub held: HostHeld,
    pub keep_source: KeepSource,
    pub away_stats: Option<AwayStats>,
    pub worker_put_away: Option<WorkerPutAwayConfig>,
    pub psi: Option<MemoryPsi>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct KeepOutput {
    pub file: String,
    pub disabled: bool,
    pub previous_keep_bytes: Option<u64>,
    pub previous_keep_source: KeepSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backing_size_bytes: Option<u64>,
    pub requested_keep_bytes: Option<u64>,
    pub keeping_bytes: Option<u64>,
    pub room_bytes: u64,
    pub latency_us: u64,
    pub ephemeral: bool,
}

/// Writes one line of output. A reader that went away, as in
/// `awayctl status | head -3`, is no failure: the command has done its work by
/// now, and its exit code still says how that went.
fn write_line(out: &mut impl Write, line: fmt::Arguments<'_>) -> io::Result<()> {
    match writeln!(out, "{line}") {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// `println!`, except that a closed pipe is fine and any other failure, such as
/// a full disk, ends the command with an error and not with a panic.
macro_rules! outln {
    ($($arg:tt)*) => {
        if let Err(err) = write_line(&mut io::stdout(), format_args!($($arg)*)) {
            eprintln!("error: failed to write to stdout: {err}");
            std::process::exit(1);
        }
    };
}

pub fn print_json<T: Serialize>(value: &T) -> anyhow::Result<()> {
    outln!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// One line of JSON, for output that is followed as it comes.
pub fn print_json_line<T: Serialize>(value: &T) -> anyhow::Result<()> {
    outln!("{}", serde_json::to_string(value)?);
    Ok(())
}

pub fn print_guard_pass_human(pass: &GuardPass) {
    outln!(
        "pass {}: read {} of {} through in {:.1} ms; {} of it had been put away{}",
        pass.pass,
        format_bytes(pass.guarded_bytes),
        pass.regions.join(", "),
        pass.took_us as f64 / 1000.0,
        format_bytes(pass.away_bytes_before),
        if pass.failed_bytes > 0 {
            format!("; {} could not be read", format_bytes(pass.failed_bytes))
        } else {
            String::new()
        }
    );
}

pub fn print_guard_summary_human(summary: &GuardSummary) {
    outln!(
        "guard ended ({}): {} passes in {:.1} s, mean {:.1} ms, slowest {:.1} ms, {:.1}% of one CPU; most put away between passes: {}",
        match summary.end {
            GuardEnd::Stopped => "stopped",
            GuardEnd::Gone => "the VMs are gone",
        },
        summary.passes,
        summary.elapsed_ms as f64 / 1000.0,
        summary.mean_pass_us as f64 / 1000.0,
        summary.slowest_pass_us as f64 / 1000.0,
        100.0 * summary.cpu_ms as f64 / summary.elapsed_ms.max(1) as f64,
        format_bytes(summary.most_away_bytes)
    );
}

pub fn print_status_human(status: &StatusOutput) {
    outln!("Virtax Host Status (ABI v{})", status.abi_version);
    outln!("  in_memory : {}", format_bytes(status.held.in_memory));
    outln!("  put_away  : {}", format_bytes(status.held.put_away));
    outln!("  room      : {}", format_bytes(status.held.room));
    outln!("  layers    : {}", status.held.layers);
    outln!("  regions   : {}", status.held.regions);
    outln!("  keep src  : {}", status.keep_source.as_str());

    if let Some(stats) = &status.away_stats {
        outln!(
            "Kernel Away Telemetry (features=0x{:x}, keep={}):",
            stats.features,
            format_optional_keep(stats.keep_bytes)
        );
        outln!(
            "  pages     : evicted={} brought_in={} bring_faults={}",
            stats.pages_evicted,
            stats.pages_brought_in,
            stats.bring_faults
        );
        outln!(
            "  tiers     : bulk_evicts={} normal_evicts={} high_evicts={} skips_pinned={}",
            stats.evict_passes_bulk,
            stats.evict_passes_normal,
            stats.evict_passes_high,
            stats.evict_skips_pinned
        );
        outln!(
            "  regions   : pinned={} bulk={}",
            stats.pinned_regions,
            stats.bulk_regions
        );
    } else {
        outln!("Kernel Away Telemetry: unavailable (stock ABI v2 kernel)");
    }

    match &status.worker_put_away {
        Some(cfg) => {
            outln!("Worker Config ([own.put_away]):");
            outln!(
                "  file      : {}",
                if cfg.file.is_empty() {
                    "<empty>"
                } else {
                    &cfg.file
                }
            );
            if let Some(k) = cfg.keep_bytes {
                outln!("  keep      : {} ({k} B)", format_bytes(k));
            }
            if let Some(s) = cfg.size_bytes {
                outln!("  size      : {} ({s} B)", format_bytes(s));
            }
        }
        None => {
            outln!("Worker Config ([own.put_away]): not configured");
        }
    }

    match status.psi {
        Some(psi) => {
            outln!("Memory PSI (/proc/pressure/memory):");
            outln!(
                "  some      : avg10={:.2} avg60={:.2} avg300={:.2} total={} us",
                psi.some.avg10,
                psi.some.avg60,
                psi.some.avg300,
                psi.some.total_us
            );
            outln!(
                "  full      : avg10={:.2} avg60={:.2} avg300={:.2} total={} us",
                psi.full.avg10,
                psi.full.avg60,
                psi.full.avg300,
                psi.full.total_us
            );
        }
        None => {
            outln!("Memory PSI (/proc/pressure/memory): unavailable");
        }
    }
}

fn print_reconciliation_footer(rec: &Reconciliation) {
    outln!("");
    outln!("Reconciliation vs HELD(12):");
    outln!(
        "  regions        : listed={} kernel={} drift={:+} duplicates_dropped={}",
        rec.listed_regions,
        rec.kernel_regions,
        rec.region_count_drift,
        rec.duplicates_dropped
    );
    outln!(
        "  region sums    : held={} away={} total={}",
        format_bytes(rec.sum_region_held_bytes),
        format_bytes(rec.sum_region_away_bytes),
        format_bytes(rec.sum_region_resident_bytes)
    );
    outln!(
        "  dedup HOLDS(8) : {} ({} distinct layers) vs kernel={} delta={}",
        format_bytes(rec.dedup_holds_bytes),
        rec.distinct_layers_queried,
        format_bytes(rec.kernel_total_bytes),
        format_signed_bytes(rec.holds_vs_kernel_delta_bytes)
    );
}

pub fn print_top_human(report: &AttributionReport) {
    if report.regions.is_empty() {
        outln!("No active regions reported by kernel.");
        print_reconciliation_footer(&report.reconciliation);
        return;
    }

    outln!(
        "{:<24} {:<27} {:>6} {:>11} {:>11} {:>11} {:>11} {:>11} {:>5}",
        "MACHINE",
        "REGION",
        "PRIO",
        "HELD(RAM)",
        "AWAY(SWAP)",
        "SIZE",
        "UNIQUE",
        "SHARED",
        "DEPTH"
    );
    outln!("{}", "-".repeat(126));

    for r in &report.regions {
        outln!(
            "{:<24} {:<27} {:>6} {:>11} {:>11} {:>11} {:>11} {:>11} {:>5}",
            truncate(&r.machine_id, 24),
            truncate(&r.region, 27),
            r.priority.as_deref().unwrap_or("-"),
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
        outln!(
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

    outln!(
        "{:<24} {:<8} {:>4} {:>6} {:>12} MACHINES",
        "LAYER",
        "CLASS",
        "REF",
        "RUNS",
        "BYTES"
    );
    outln!("{}", "-".repeat(86));

    for l in rows {
        let machines = if l.machines.is_empty() {
            "-".to_string()
        } else {
            l.machines.join(",")
        };
        outln!(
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
    outln!(
        "Audit Result: {status} (blockers={}, critical={}, warnings={}, regions={}, put_away={})",
        report.blocker_count,
        report.critical_count,
        report.warning_count,
        report.listed_regions,
        format_bytes(report.kernel_held.put_away),
    );

    if report.findings.is_empty() {
        outln!("  No findings.");
        return;
    }

    outln!("");
    outln!("{:<9} {:<22} {:<27} DETAIL", "SEVERITY", "KIND", "REGION");
    outln!("{}", "-".repeat(103));
    for f in &report.findings {
        let sev = match f.severity {
            AuditSeverity::Blocker => "BLOCKER",
            AuditSeverity::Critical => "CRITICAL",
            AuditSeverity::Warning => "WARNING",
        };
        let region = f.region.as_deref().unwrap_or("<global>");
        outln!(
            "{:<9} {:<22} {:<27} {}",
            sev,
            f.kind,
            truncate(region, 27),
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
        outln!("Updated put_away: DISABLED (empty backing file, unlimited keep)");
    } else {
        outln!("Updated put_away atomically (zero drain):");
        outln!("  file      : {}", res.file);
    }
    if let Some(prev) = res.previous_keep_bytes {
        let src = match res.previous_keep_source {
            KeepSource::Kernel => "live kernel",
            KeepSource::Config => "worker.toml",
            KeepSource::None => "unknown",
        };
        outln!(
            "  prev keep : {} ({prev} B) (from {src})",
            format_bytes(prev)
        );
    }
    outln!(
        "  requested : {}",
        format_optional_keep(res.requested_keep_bytes)
    );
    outln!("  keeping   : {}", format_optional_keep(res.keeping_bytes));
    outln!(
        "  room      : {} ({} B)",
        format_bytes(res.room_bytes),
        res.room_bytes
    );
    outln!("  latency   : {} us", res.latency_us);
    outln!("  ephemeral : true (lives in virtax_host.ko RAM until virtax-worker restarts)");

    if let (false, Some(req_bytes)) = (res.disabled, res.requested_keep_bytes) {
        outln!("");
        outln!("To keep it across virtax-worker restarts, give the worker's [[worker]] block in");
        outln!("cluster.toml this line and run virtax-install up:");
        outln!(
            "  {}",
            put_away_setting(&res.file, res.backing_size_bytes, req_bytes)
        );
    }
}

/// The worker setting as docs.virtax.dev/internals/placement-and-memory writes it.
fn put_away_setting(file: &str, size_bytes: Option<u64>, keep_bytes: u64) -> String {
    let size = size_bytes.map_or("<backing-file-size>".to_string(), format_bytes_exact);
    format!(
        "put_away = {{ file = {file:?}, size = \"{size}\", keep = \"{}\" }}",
        format_bytes_exact(keep_bytes)
    )
}

pub fn print_priority_human(res: &PriorityResult) {
    if res.queried {
        outln!(
            "Region '{}' eviction priority: {} (code {})",
            res.region,
            res.priority,
            res.priority.as_u32()
        );
    } else {
        outln!(
            "Updated region '{}' eviction priority: {} -> {}",
            res.region,
            res.previous,
            res.priority
        );
    }
}

pub fn print_saved_pins_human(pins: &Vec<SavedPin>) {
    if pins.is_empty() {
        outln!("no saved pins");
    }
    for SavedPin { machine_id, state } in pins {
        match state {
            PinState::NotHere => outln!("{machine_id}: not on this host now"),
            PinState::Pinned { region } => outln!("{machine_id}: pinned ({region})"),
            PinState::NotPinned { region } => outln!("{machine_id}: NOT pinned ({region})"),
            PinState::Failed { reason } => outln!("{machine_id}: FAILED: {reason}"),
        }
    }
}

fn format_keep(keep_bytes: u64) -> String {
    if keep_bytes == awayctl_sys::NO_LIMIT {
        "unlimited".to_string()
    } else {
        format_bytes(keep_bytes)
    }
}

pub fn format_watch_line(d: &WatchDecision) -> String {
    let action = match d.action {
        WatchAction::Init => "INIT",
        WatchAction::Restore => "RESTORE",
        WatchAction::Tighten => "TIGHTEN",
        WatchAction::Relax => "RELAX",
        WatchAction::RelaxRoomGuard => "RELAX_ROOM_GUARD",
        WatchAction::RelaxThrashGuard => "RELAX_THRASH_GUARD",
        WatchAction::RoomFloorGuard => "ROOM_FLOOR_GUARD",
        WatchAction::Cooldown => "COOLDOWN",
        WatchAction::Hold => "HOLD",
    };
    let mode = if d.dry_run { " [dry-run]" } else { "" };
    let ioctl = d
        .ioctl_us
        .map(|u| format!(" ioctl={u}us"))
        .unwrap_or_default();
    let thrash = d
        .pages_brought_in_per_sec
        .map(|r| format!(" thrash={r:.1}pg/s"))
        .unwrap_or_default();
    let psi_tag = match d.psi_metric {
        crate::cli::PsiMetric::Full => format!("psi_full={:.2}", d.psi_full_avg10),
        crate::cli::PsiMetric::Some => format!("psi_some={:.2}", d.psi_some_avg10),
    };
    format!(
        "[{action}{mode}] {psi_tag}{thrash} room={} in_mem={} away={} keep={} -> {}{ioctl} ({})",
        format_bytes(d.room_bytes),
        format_bytes(d.in_memory_bytes),
        format_bytes(d.put_away_bytes),
        format_keep(d.old_keep_bytes),
        format_keep(d.new_keep_bytes),
        d.reason
    )
}

/// Cuts the middle out of a long name: those of one worker differ at the end.
fn truncate(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(3);
    let tail = keep / 2;
    let start: String = s.chars().take(keep - tail).collect();
    let end: String = s.chars().skip(count - tail).collect();
    format!("{start}...{end}")
}

#[cfg(test)]
mod tests {
    use super::{put_away_setting, truncate, write_line};
    use std::io::{self, ErrorKind, Write};

    struct Fails(ErrorKind);

    #[test]
    fn a_long_name_keeps_the_end_that_tells_it_apart() {
        assert_eq!(truncate("region-12", 9), "region-12");
        assert_eq!(
            truncate("region-7d34f108c4f17889-12", 15),
            "region...889-12"
        );
    }

    impl Write for Fails {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_reader_that_went_away_is_no_failure_but_a_full_disk_is() {
        let line = format_args!("in_memory : {}", 1);
        assert!(write_line(&mut Fails(ErrorKind::BrokenPipe), line).is_ok());
        assert!(write_line(&mut Fails(ErrorKind::StorageFull), line).is_err());
        let mut out = Vec::new();
        write_line(&mut out, line).unwrap();
        assert_eq!(out, b"in_memory : 1\n");
    }

    #[test]
    fn put_away_setting_is_the_documented_inline_table() {
        let line = put_away_setting("/var/lib/virtax/away/memory", Some(4 << 30), 256 << 20);
        assert_eq!(
            line,
            r#"put_away = { file = "/var/lib/virtax/away/memory", size = "4GiB", keep = "256MiB" }"#
        );
        let parsed: toml::Table = line.parse().unwrap();
        assert_eq!(parsed["put_away"]["keep"].as_str(), Some("256MiB"));
    }
}
