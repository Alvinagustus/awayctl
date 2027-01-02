use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use awayctl_sys::{HostHeld, SysError, VirtaxControl, MIN_KEEP, NO_LIMIT, PAGE_SIZE};
use serde::{Deserialize, Serialize};

use crate::cli::PsiMetric;
use crate::output::KeepSource;
use crate::psi::{read_memory_psi, MemoryPsi};
use crate::stop::{rest, running_until_signalled};

#[derive(Clone, Debug)]
pub struct WatchConfig {
    pub min_keep_bytes: u64,
    pub max_keep_bytes: u64,
    pub step_bytes: u64,
    pub psi_high: f64,
    pub psi_low: f64,
    pub psi_metric: PsiMetric,
    pub thrash_high: Option<f64>,
    pub min_room_bytes: u64,
    pub cooldown: Duration,
    pub interval: Duration,
    pub dry_run: bool,
}

impl WatchConfig {
    pub fn validate(&self) -> Result<()> {
        if self.min_keep_bytes < MIN_KEEP {
            bail!(
                "--min-keep ({} B) must be >= {} B (2 pages)",
                self.min_keep_bytes,
                MIN_KEEP
            );
        }
        if self.max_keep_bytes == NO_LIMIT {
            bail!("--max-keep must be < u64::MAX (NO_LIMIT)");
        }
        if self.min_keep_bytes > self.max_keep_bytes {
            bail!(
                "--min-keep ({}) must be <= --max-keep ({})",
                self.min_keep_bytes,
                self.max_keep_bytes
            );
        }
        if self.step_bytes < PAGE_SIZE {
            bail!(
                "--step ({} B) must be >= {} B (1 page)",
                self.step_bytes,
                PAGE_SIZE
            );
        }
        if !self.min_keep_bytes.is_multiple_of(PAGE_SIZE) {
            bail!(
                "--min-keep ({} B) must be a multiple of {} B (4 KiB) to match virtax_host.ko page alignment",
                self.min_keep_bytes,
                PAGE_SIZE
            );
        }
        if !self.max_keep_bytes.is_multiple_of(PAGE_SIZE) {
            bail!(
                "--max-keep ({} B) must be a multiple of {} B (4 KiB) to match virtax_host.ko page alignment",
                self.max_keep_bytes,
                PAGE_SIZE
            );
        }
        if !self.step_bytes.is_multiple_of(PAGE_SIZE) {
            bail!(
                "--step ({} B) must be a multiple of {} B (4 KiB) to match virtax_host.ko page alignment",
                self.step_bytes,
                PAGE_SIZE
            );
        }
        if !self.psi_low.is_finite() || !self.psi_high.is_finite() {
            bail!("PSI thresholds must be finite numbers");
        }
        if self.psi_low >= self.psi_high {
            bail!(
                "--psi-low ({}) must be < --psi-high ({})",
                self.psi_low,
                self.psi_high
            );
        }
        if self.psi_low < 0.0 || self.psi_high > 100.0 {
            bail!("PSI thresholds are percentages, from 0 to 100");
        }
        if let Some(thrash) = self.thrash_high {
            if !thrash.is_finite() || thrash <= 0.0 {
                bail!("--thrash-high ({thrash}) must be a finite number > 0");
            }
        }
        if self.interval.is_zero() {
            bail!("--interval must be greater than 0 seconds");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchAction {
    Init,
    Restore,
    Tighten,
    Relax,
    RelaxRoomGuard,
    RelaxThrashGuard,
    RoomFloorGuard,
    Cooldown,
    Hold,
}

impl WatchAction {
    pub fn is_write(self) -> bool {
        matches!(
            self,
            Self::Tighten | Self::Relax | Self::RelaxRoomGuard | Self::RelaxThrashGuard
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WatchDecision {
    pub timestamp_ms: u128,
    pub psi_metric: PsiMetric,
    pub psi_value: f64,
    pub psi_full_avg10: f64,
    pub psi_full_total_us: u64,
    pub psi_some_avg10: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages_brought_in_per_sec: Option<f64>,
    pub in_memory_bytes: u64,
    pub put_away_bytes: u64,
    pub room_bytes: u64,
    pub old_keep_bytes: u64,
    pub new_keep_bytes: u64,
    pub action: WatchAction,
    pub reason: String,
    pub applied: bool,
    pub dry_run: bool,
    pub ioctl_us: Option<u64>,
}

/// Compute pages brought in per second from two monotonic counter readings.
/// Returns `None` when elapsed time is zero or negative.
pub fn compute_thrash_rate(
    prev_pages: u64,
    prev_at: Instant,
    curr_pages: u64,
    curr_at: Instant,
) -> Option<f64> {
    let dt = curr_at.checked_duration_since(prev_at)?;
    let secs = dt.as_secs_f64();
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    let delta = curr_pages.saturating_sub(prev_pages) as f64;
    Some(delta / secs)
}

/// Sync `current_keep` with a live bounded kernel `keep_bytes` value when present.
pub fn sync_live_keep(current_keep: u64, live_keep_bytes: Option<u64>) -> u64 {
    live_keep_bytes
        .filter(|&k| k != NO_LIMIT)
        .unwrap_or(current_keep)
}

/// Resolve the starting `keep` ceiling for `watch`, aligning down to `PAGE_SIZE`
/// and clamping into `[min_keep, max_keep]`.
pub fn resolve_initial_keep(
    explicit: Option<u64>,
    worker_keep: Option<u64>,
    min_keep: u64,
    max_keep: u64,
) -> u64 {
    let raw = explicit.or(worker_keep).unwrap_or(max_keep);
    let aligned = (raw / PAGE_SIZE) * PAGE_SIZE;
    aligned.clamp(min_keep, max_keep)
}

/// Resolve the `keep` that `--restore-on-exit` puts back. A module that reports
/// no ceiling had none, so that is what is restored (`NO_LIMIT`); `initial_keep`
/// only stands in when the ceiling in force could not be read at all.
pub fn resolve_restore_keep(
    active_keep: Option<u64>,
    source: KeepSource,
    initial_keep: u64,
) -> u64 {
    match (active_keep, source) {
        (Some(keep), _) => keep,
        (None, KeepSource::Kernel) => NO_LIMIT,
        (None, _) => initial_keep,
    }
}

/// Pure hysteresis state machine for adaptive `keep` control.
#[derive(Clone, Debug)]
pub struct WatchController {
    cfg: WatchConfig,
    last_change: Option<Instant>,
}

impl WatchController {
    pub fn new(cfg: WatchConfig) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            last_change: None,
        })
    }

    pub fn config(&self) -> &WatchConfig {
        &self.cfg
    }

    fn cooldown_elapsed(&self, now: Instant) -> bool {
        match self.last_change {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= self.cfg.cooldown,
        }
    }

    pub fn evaluate(
        &self,
        now: Instant,
        psi: &MemoryPsi,
        held: &HostHeld,
        current_keep_bytes: u64,
        thrash_rate_pages_per_sec: Option<f64>,
    ) -> WatchDecision {
        let (psi_label, psi_val) = match self.cfg.psi_metric {
            PsiMetric::Full => ("psi_full_avg10", psi.full.avg10),
            PsiMetric::Some => ("psi_some_avg10", psi.some.avg10),
        };
        let critical_room = self.cfg.min_room_bytes / 2;
        let cooldown_ready = self.cooldown_elapsed(now);
        let thrashing = self
            .cfg
            .thrash_high
            .zip(thrash_rate_pages_per_sec)
            .filter(|(limit, rate)| rate.is_finite() && *rate >= *limit);

        let (action, new_keep_bytes, reason) = if held.room < critical_room {
            if current_keep_bytes < self.cfg.max_keep_bytes && cooldown_ready {
                let target = current_keep_bytes
                    .saturating_add(self.cfg.step_bytes)
                    .min(self.cfg.max_keep_bytes);
                (
                    WatchAction::RelaxRoomGuard,
                    target,
                    format!(
                        "room {} < critical floor {} (min_room/2); relaxing keep upward",
                        held.room, critical_room
                    ),
                )
            } else {
                (
                    WatchAction::RoomFloorGuard,
                    current_keep_bytes,
                    format!(
                        "room {} < critical floor {} (min_room/2); blocking tighten",
                        held.room, critical_room
                    ),
                )
            }
        } else if let Some((limit, rate)) = thrashing {
            if current_keep_bytes < self.cfg.max_keep_bytes && cooldown_ready {
                let target = current_keep_bytes
                    .saturating_add(self.cfg.step_bytes)
                    .min(self.cfg.max_keep_bytes);
                (
                    WatchAction::RelaxThrashGuard,
                    target,
                    format!(
                        "pages_brought_in_per_sec={rate:.1} >= thrash_high={limit:.1}; relaxing keep upward"
                    ),
                )
            } else if !cooldown_ready {
                (
                    WatchAction::Cooldown,
                    current_keep_bytes,
                    format!(
                        "cooldown active ({}s); pages_brought_in_per_sec={rate:.1} >= thrash_high={limit:.1}, blocking tighten",
                        self.cfg.cooldown.as_secs()
                    ),
                )
            } else {
                (
                    WatchAction::Hold,
                    current_keep_bytes,
                    format!(
                        "pages_brought_in_per_sec={rate:.1} >= thrash_high={limit:.1}; keep already at max_keep"
                    ),
                )
            }
        } else if held.room < self.cfg.min_room_bytes && psi_val >= self.cfg.psi_high {
            (
                WatchAction::RoomFloorGuard,
                current_keep_bytes,
                format!(
                    "room {} < min_room {}; blocking tighten despite {psi_label}={psi_val:.2}",
                    held.room, self.cfg.min_room_bytes
                ),
            )
        } else if !cooldown_ready {
            (
                WatchAction::Cooldown,
                current_keep_bytes,
                format!("cooldown active ({}s)", self.cfg.cooldown.as_secs()),
            )
        } else if psi_val >= self.cfg.psi_high && current_keep_bytes > self.cfg.min_keep_bytes {
            let target = current_keep_bytes
                .saturating_sub(self.cfg.step_bytes)
                .max(self.cfg.min_keep_bytes);
            (
                WatchAction::Tighten,
                target,
                format!(
                    "{psi_label}={psi_val:.2} >= psi_high={:.2}",
                    self.cfg.psi_high
                ),
            )
        } else if psi_val <= self.cfg.psi_low && current_keep_bytes < self.cfg.max_keep_bytes {
            let target = current_keep_bytes
                .saturating_add(self.cfg.step_bytes)
                .min(self.cfg.max_keep_bytes);
            (
                WatchAction::Relax,
                target,
                format!(
                    "{psi_label}={psi_val:.2} <= psi_low={:.2}",
                    self.cfg.psi_low
                ),
            )
        } else {
            (
                WatchAction::Hold,
                current_keep_bytes,
                format!("{psi_label}={psi_val:.2} within deadband or keep at bound"),
            )
        };

        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);

        WatchDecision {
            timestamp_ms,
            psi_metric: self.cfg.psi_metric,
            psi_value: psi_val,
            psi_full_avg10: psi.full.avg10,
            psi_full_total_us: psi.full.total_us,
            psi_some_avg10: psi.some.avg10,
            pages_brought_in_per_sec: thrash_rate_pages_per_sec,
            in_memory_bytes: held.in_memory,
            put_away_bytes: held.put_away,
            room_bytes: held.room,
            old_keep_bytes: current_keep_bytes,
            new_keep_bytes,
            action,
            reason,
            applied: false,
            dry_run: self.cfg.dry_run,
            ioctl_us: None,
        }
    }

    pub fn record_change(&mut self, now: Instant) {
        self.last_change = Some(now);
    }
}

fn build_direct_decision(
    cfg: &WatchConfig,
    psi: &MemoryPsi,
    held: &HostHeld,
    old_keep_bytes: u64,
    new_keep_bytes: u64,
    action: WatchAction,
    reason: String,
) -> WatchDecision {
    let psi_val = match cfg.psi_metric {
        PsiMetric::Full => psi.full.avg10,
        PsiMetric::Some => psi.some.avg10,
    };
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    WatchDecision {
        timestamp_ms,
        psi_metric: cfg.psi_metric,
        psi_value: psi_val,
        psi_full_avg10: psi.full.avg10,
        psi_full_total_us: psi.full.total_us,
        psi_some_avg10: psi.some.avg10,
        pages_brought_in_per_sec: None,
        in_memory_bytes: held.in_memory,
        put_away_bytes: held.put_away,
        room_bytes: held.room,
        old_keep_bytes,
        new_keep_bytes,
        action,
        reason,
        applied: false,
        dry_run: cfg.dry_run,
        ioctl_us: None,
    }
}

fn apply_decision(
    control: &dyn VirtaxControl,
    backing_file: &str,
    dry_run: bool,
    decision: &mut WatchDecision,
) -> Result<u64> {
    if dry_run {
        return Ok(decision.new_keep_bytes);
    }
    let keep = Some(decision.new_keep_bytes).filter(|&k| k != NO_LIMIT);
    let res = control.put_away(backing_file, keep)?;
    let effective = res.keeping_bytes.unwrap_or(decision.new_keep_bytes);
    decision.applied = true;
    decision.ioctl_us = Some(res.latency_us);
    decision.new_keep_bytes = effective;
    decision.room_bytes = res.room_bytes;
    Ok(effective)
}

/// Write one decision to the log and to `out`. A reader that went away is an
/// error for the caller to stop on, not a panic, so that the restore still runs.
fn emit_decision(
    out: &mut dyn Write,
    file_logger: &mut Option<std::fs::File>,
    json_mode: bool,
    decision: &WatchDecision,
) -> Result<()> {
    let json_line = serde_json::to_string(decision)?;
    if let Some(ref mut logger) = file_logger {
        writeln!(logger, "{json_line}")?;
        logger.flush()?;
    }
    let line = if json_mode {
        json_line
    } else {
        crate::output::format_watch_line(decision)
    };
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .context("failed to write to stdout")
}

/// Run the closed-loop PSI + room hysteresis watch loop until `SIGINT`/`SIGTERM`.
#[allow(clippy::too_many_arguments)]
pub fn run_watch(
    control: &dyn VirtaxControl,
    backing_file: &str,
    initial_keep_bytes: u64,
    sync_initial_keep: bool,
    restore_keep_bytes: Option<u64>,
    psi_path: &Path,
    log_file: Option<&Path>,
    json_mode: bool,
    cfg: WatchConfig,
) -> Result<()> {
    let controller = WatchController::new(cfg)?;
    let running = running_until_signalled()?;
    watch_until_stopped(
        control,
        backing_file,
        initial_keep_bytes,
        sync_initial_keep,
        restore_keep_bytes,
        psi_path,
        log_file,
        json_mode,
        controller,
        &running,
        &mut std::io::stdout(),
    )
}

#[allow(clippy::too_many_arguments)]
fn watch_until_stopped(
    control: &dyn VirtaxControl,
    backing_file: &str,
    initial_keep_bytes: u64,
    sync_initial_keep: bool,
    restore_keep_bytes: Option<u64>,
    psi_path: &Path,
    log_file: Option<&Path>,
    json_mode: bool,
    mut controller: WatchController,
    running: &AtomicBool,
    out: &mut dyn Write,
) -> Result<()> {
    let mut file_logger = match log_file {
        Some(path) => Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("failed to open watch log file '{}'", path.display()))?,
        ),
        None => None,
    };

    let mut current_keep = initial_keep_bytes;
    let interval = controller.config().interval;
    let has_thrash_high = controller.config().thrash_high.is_some();
    let mut stats_enabled = true;
    let mut warned_stats_unsupported = false;
    let mut prev_brought_in: Option<(Instant, u64)> = None;

    let mut poll_away_stats = |now: Instant| -> (Option<f64>, Option<u64>) {
        if !stats_enabled {
            return (None, None);
        }
        match control.away_stats() {
            Ok(stats) => {
                let rate = prev_brought_in.and_then(|(prev_at, prev_pages)| {
                    compute_thrash_rate(prev_pages, prev_at, stats.pages_brought_in, now)
                });
                prev_brought_in = Some((now, stats.pages_brought_in));
                (rate, stats.keep_bytes)
            }
            Err(SysError::Unsupported { .. }) => {
                stats_enabled = false;
                if has_thrash_high && !warned_stats_unsupported {
                    warned_stats_unsupported = true;
                    let _ = writeln!(
                        std::io::stderr(),
                        "warning: AWAY_STATS(18) unsupported by loaded virtax_host.ko (-ENOTTY); --thrash-high disabled, continuing in PSI-only mode"
                    );
                }
                (None, None)
            }
            Err(err) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "warning: AWAY_STATS(18) poll failed: {err}"
                );
                (None, None)
            }
        }
    };

    let loop_result: Result<()> = (|| {
        if sync_initial_keep {
            let now = Instant::now();
            let psi = read_memory_psi(psi_path)?;
            let held = control.held()?;
            let _ = poll_away_stats(now);
            let mut init_decision = build_direct_decision(
                controller.config(),
                &psi,
                &held,
                initial_keep_bytes,
                initial_keep_bytes,
                WatchAction::Init,
                "syncing initial keep ceiling to kernel at watch startup".to_string(),
            );
            current_keep = apply_decision(
                control,
                backing_file,
                controller.config().dry_run,
                &mut init_decision,
            )?;
            controller.record_change(now);
            emit_decision(out, &mut file_logger, json_mode, &init_decision)?;
            rest(interval, running);
        }

        while running.load(Ordering::SeqCst) {
            let now = Instant::now();
            let psi = read_memory_psi(psi_path)?;
            let held = control.held()?;
            let (thrash_rate, live_keep_bytes) = poll_away_stats(now);
            if !controller.config().dry_run {
                current_keep = sync_live_keep(current_keep, live_keep_bytes);
            }
            let mut decision = controller.evaluate(now, &psi, &held, current_keep, thrash_rate);

            if decision.action.is_write() && decision.new_keep_bytes != current_keep {
                current_keep = apply_decision(
                    control,
                    backing_file,
                    controller.config().dry_run,
                    &mut decision,
                )?;
                controller.record_change(now);
            }

            emit_decision(out, &mut file_logger, json_mode, &decision)?;
            rest(interval, running);
        }

        Ok(())
    })();

    let restore_result: Result<()> = if let Some(target_keep) = restore_keep_bytes {
        let psi = read_memory_psi(psi_path).unwrap_or_default();
        let held = control.held().unwrap_or_default();
        let mut restore_decision = build_direct_decision(
            controller.config(),
            &psi,
            &held,
            current_keep,
            target_keep,
            WatchAction::Restore,
            "restoring initial keep ceiling on watch exit (--restore-on-exit)".to_string(),
        );
        match apply_decision(
            control,
            backing_file,
            controller.config().dry_run,
            &mut restore_decision,
        ) {
            Ok(_) => {
                let _ = emit_decision(out, &mut file_logger, json_mode, &restore_decision);
                Ok(())
            }
            Err(err) => Err(err),
        }
    } else {
        Ok(())
    };

    if let Some(ref mut logger) = file_logger {
        let _ = logger.flush();
    }

    match (loop_result, restore_result) {
        (Err(err), Err(restore)) => {
            Err(err.context(format!("keep was not put back either: {restore:#}")))
        }
        (Err(err), Ok(())) | (Ok(()), Err(err)) => Err(err),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::psi::PsiLine;

    fn base_config() -> WatchConfig {
        WatchConfig {
            min_keep_bytes: 128 * 1024 * 1024,
            max_keep_bytes: 1024 * 1024 * 1024,
            step_bytes: 128 * 1024 * 1024,
            psi_high: 10.0,
            psi_low: 1.0,
            psi_metric: PsiMetric::Full,
            thrash_high: None,
            min_room_bytes: 256 * 1024 * 1024,
            cooldown: Duration::from_secs(10),
            interval: Duration::from_secs(1),
            dry_run: false,
        }
    }

    fn psi(full_avg10: f64) -> MemoryPsi {
        MemoryPsi {
            some: PsiLine {
                avg10: full_avg10,
                ..Default::default()
            },
            full: PsiLine {
                avg10: full_avg10,
                ..Default::default()
            },
        }
    }

    fn held(room_bytes: u64) -> HostHeld {
        HostHeld {
            in_memory: 512 * 1024 * 1024,
            put_away: 64 * 1024 * 1024,
            room: room_bytes,
            layers: 4,
            regions: 2,
        }
    }

    #[test]
    fn tightens_on_high_psi_and_clamps_to_min_keep() {
        let ctrl = WatchController::new(base_config()).unwrap();
        let now = Instant::now();
        let d = ctrl.evaluate(
            now,
            &psi(15.0),
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d.action, WatchAction::Tighten);
        assert_eq!(d.new_keep_bytes, 384 * 1024 * 1024);

        let d_min = ctrl.evaluate(
            now,
            &psi(20.0),
            &held(512 * 1024 * 1024),
            128 * 1024 * 1024,
            None,
        );
        assert_eq!(d_min.action, WatchAction::Hold);
        assert_eq!(d_min.new_keep_bytes, 128 * 1024 * 1024);
    }

    #[test]
    fn psi_metric_some_evaluates_some_avg10() {
        let mut cfg = base_config();
        cfg.psi_metric = PsiMetric::Some;
        let ctrl = WatchController::new(cfg).unwrap();
        let now = Instant::now();
        let sample = MemoryPsi {
            some: PsiLine {
                avg10: 12.5,
                ..Default::default()
            },
            full: PsiLine {
                avg10: 0.0,
                ..Default::default()
            },
        };
        let d = ctrl.evaluate(
            now,
            &sample,
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d.action, WatchAction::Tighten);
        assert_eq!(d.psi_metric, PsiMetric::Some);
        assert_eq!(d.psi_value, 12.5);
        assert!(d.reason.contains("psi_some_avg10"));
    }

    #[test]
    fn holds_inside_deadband() {
        let ctrl = WatchController::new(base_config()).unwrap();
        let now = Instant::now();
        let d = ctrl.evaluate(
            now,
            &psi(5.0),
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d.action, WatchAction::Hold);
        assert_eq!(d.new_keep_bytes, 512 * 1024 * 1024);
    }

    #[test]
    fn enforces_cooldown_between_changes() {
        let mut ctrl = WatchController::new(base_config()).unwrap();
        let t0 = Instant::now();
        ctrl.record_change(t0);

        let d_cool = ctrl.evaluate(
            t0 + Duration::from_secs(5),
            &psi(25.0),
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d_cool.action, WatchAction::Cooldown);

        let d_ready = ctrl.evaluate(
            t0 + Duration::from_secs(10),
            &psi(25.0),
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d_ready.action, WatchAction::Tighten);
    }

    #[test]
    fn relaxes_on_low_psi_and_clamps_to_max_keep() {
        let ctrl = WatchController::new(base_config()).unwrap();
        let now = Instant::now();
        let d = ctrl.evaluate(
            now,
            &psi(0.5),
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d.action, WatchAction::Relax);
        assert_eq!(d.new_keep_bytes, 640 * 1024 * 1024);

        let d_max = ctrl.evaluate(
            now,
            &psi(0.0),
            &held(512 * 1024 * 1024),
            1024 * 1024 * 1024,
            None,
        );
        assert_eq!(d_max.action, WatchAction::Hold);
        assert_eq!(d_max.new_keep_bytes, 1024 * 1024 * 1024);
    }

    #[test]
    fn blocks_tighten_below_min_room_and_relaxes_below_half_min_room() {
        let ctrl = WatchController::new(base_config()).unwrap();
        let now = Instant::now();

        let d_guard = ctrl.evaluate(
            now,
            &psi(30.0),
            &held(200 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d_guard.action, WatchAction::RoomFloorGuard);
        assert_eq!(d_guard.new_keep_bytes, 512 * 1024 * 1024);

        let d_crit = ctrl.evaluate(
            now,
            &psi(30.0),
            &held(100 * 1024 * 1024),
            512 * 1024 * 1024,
            None,
        );
        assert_eq!(d_crit.action, WatchAction::RelaxRoomGuard);
        assert_eq!(d_crit.new_keep_bytes, 640 * 1024 * 1024);
    }

    #[test]
    fn validates_config_bounds() {
        let mut bad = base_config();
        bad.min_keep_bytes = bad.max_keep_bytes + 1;
        assert!(bad.validate().is_err());

        let mut bad_psi = base_config();
        bad_psi.psi_low = 12.0;
        bad_psi.psi_high = 10.0;
        assert!(bad_psi.validate().is_err());

        let mut bad_step = base_config();
        bad_step.step_bytes = 0;
        assert!(bad_step.validate().is_err());

        let mut bad_nan = base_config();
        bad_nan.psi_high = f64::NAN;
        assert!(bad_nan.validate().is_err());

        let mut bad_inf = base_config();
        bad_inf.psi_low = f64::INFINITY;
        assert!(bad_inf.validate().is_err());
    }

    #[test]
    fn resolves_and_clamps_initial_keep_and_relaxes_from_768mib() {
        let min_k = 256 * 1024 * 1024;
        let max_k = 4 * 1024 * 1024 * 1024;
        assert_eq!(
            resolve_initial_keep(Some(768 * 1024 * 1024), Some(max_k), min_k, max_k),
            768 * 1024 * 1024
        );
        assert_eq!(
            resolve_initial_keep(Some(64 * 1024 * 1024), None, min_k, max_k),
            min_k
        );
        assert_eq!(
            resolve_initial_keep(Some(8 * 1024 * 1024 * 1024), None, min_k, max_k),
            max_k
        );
        assert_eq!(
            resolve_initial_keep(None, Some(512 * 1024 * 1024), min_k, max_k),
            512 * 1024 * 1024
        );
        assert_eq!(resolve_initial_keep(None, None, min_k, max_k), max_k);

        let cfg = WatchConfig {
            min_keep_bytes: min_k,
            max_keep_bytes: max_k,
            step_bytes: 128 * 1024 * 1024,
            psi_high: 5.0,
            psi_low: 0.5,
            psi_metric: PsiMetric::Full,
            thrash_high: None,
            min_room_bytes: 256 * 1024 * 1024,
            cooldown: Duration::from_secs(2),
            interval: Duration::from_secs(1),
            dry_run: false,
        };
        let mut ctrl = WatchController::new(cfg).unwrap();
        let t0 = Instant::now();
        let d1 = ctrl.evaluate(
            t0,
            &psi(0.0),
            &held(1024 * 1024 * 1024),
            768 * 1024 * 1024,
            None,
        );
        assert_eq!(d1.action, WatchAction::Relax);
        assert_eq!(d1.new_keep_bytes, 896 * 1024 * 1024);
        ctrl.record_change(t0);

        let d2 = ctrl.evaluate(
            t0 + Duration::from_secs(1),
            &psi(0.0),
            &held(1024 * 1024 * 1024),
            896 * 1024 * 1024,
            None,
        );
        assert_eq!(d2.action, WatchAction::Cooldown);

        let d3 = ctrl.evaluate(
            t0 + Duration::from_secs(2),
            &psi(0.0),
            &held(1024 * 1024 * 1024),
            896 * 1024 * 1024,
            None,
        );
        assert_eq!(d3.action, WatchAction::Relax);
        assert_eq!(d3.new_keep_bytes, 1024 * 1024 * 1024);
    }

    #[test]
    fn rejects_unaligned_and_sub_page_watch_bounds() {
        let mut sub_page = base_config();
        sub_page.min_keep_bytes = PAGE_SIZE;
        assert!(sub_page.validate().is_err());
        sub_page.min_keep_bytes = MIN_KEEP;
        assert!(sub_page.validate().is_ok());

        let mut unaligned_max = base_config();
        unaligned_max.max_keep_bytes = 4_000_000_000;
        assert!(unaligned_max.validate().is_err());

        let mut no_limit_max = base_config();
        no_limit_max.max_keep_bytes = NO_LIMIT;
        assert!(no_limit_max.validate().is_err());

        let mut sub_page_step = base_config();
        sub_page_step.step_bytes = 2048;
        assert!(sub_page_step.validate().is_err());

        assert_eq!(
            resolve_initial_keep(
                Some(256 * 1024 * 1024 + 1234),
                None,
                128 * 1024 * 1024,
                1024 * 1024 * 1024
            ),
            256 * 1024 * 1024
        );
    }

    #[test]
    fn thrash_guard_relaxes_before_psi_tighten_and_respects_room_floor() {
        let mut cfg = base_config();
        cfg.thrash_high = Some(500.0);
        let mut ctrl = WatchController::new(cfg).unwrap();
        let t0 = Instant::now();

        let d_thrash = ctrl.evaluate(
            t0,
            &psi(25.0),
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
            Some(750.0),
        );
        assert_eq!(d_thrash.action, WatchAction::RelaxThrashGuard);
        assert_eq!(d_thrash.new_keep_bytes, 640 * 1024 * 1024);
        assert_eq!(d_thrash.pages_brought_in_per_sec, Some(750.0));
        assert!(d_thrash.action.is_write());

        ctrl.record_change(t0);
        let d_cool = ctrl.evaluate(
            t0 + Duration::from_secs(3),
            &psi(25.0),
            &held(512 * 1024 * 1024),
            640 * 1024 * 1024,
            Some(900.0),
        );
        assert_eq!(d_cool.action, WatchAction::Cooldown);
        assert_eq!(d_cool.new_keep_bytes, 640 * 1024 * 1024);

        let d_max = ctrl.evaluate(
            t0 + Duration::from_secs(15),
            &psi(25.0),
            &held(512 * 1024 * 1024),
            1024 * 1024 * 1024,
            Some(900.0),
        );
        assert_eq!(d_max.action, WatchAction::Hold);

        let d_room = ctrl.evaluate(
            t0 + Duration::from_secs(15),
            &psi(25.0),
            &held(64 * 1024 * 1024),
            512 * 1024 * 1024,
            Some(900.0),
        );
        assert_eq!(d_room.action, WatchAction::RelaxRoomGuard);

        assert_eq!(compute_thrash_rate(100, t0, 200, t0), None);
        assert_eq!(
            compute_thrash_rate(200, t0, 100, t0 + Duration::from_secs(2)),
            Some(0.0)
        );
        assert_eq!(
            compute_thrash_rate(100, t0, 1100, t0 + Duration::from_secs(2)),
            Some(500.0)
        );

        let mut bad_thrash = base_config();
        bad_thrash.thrash_high = Some(0.0);
        assert!(bad_thrash.validate().is_err());
        bad_thrash.thrash_high = Some(f64::NAN);
        assert!(bad_thrash.validate().is_err());
        bad_thrash.thrash_high = Some(-10.0);
        assert!(bad_thrash.validate().is_err());
    }

    #[test]
    fn restore_keep_puts_back_no_limit_only_when_the_kernel_said_so() {
        let initial = 512 * 1024 * 1024;
        let live = 256 * 1024 * 1024;
        assert_eq!(
            resolve_restore_keep(Some(live), KeepSource::Kernel, initial),
            live
        );
        assert_eq!(
            resolve_restore_keep(None, KeepSource::Kernel, initial),
            NO_LIMIT
        );
        assert_eq!(
            resolve_restore_keep(None, KeepSource::None, initial),
            initial
        );
    }

    /// Stands for the read end of a pipe closing, as `awayctl watch | head -1` does.
    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn restores_an_unlimited_keep_when_stdout_closes() {
        let psi_path =
            std::env::temp_dir().join(format!("awayctl_psi_closed_pipe_{}", std::process::id()));
        let zero = "avg10=0.00 avg60=0.00 avg300=0.00 total=0";
        std::fs::write(&psi_path, format!("some {zero}\nfull {zero}\n")).unwrap();
        let control = awayctl_sys::MockControl {
            held: held(1024 * 1024 * 1024),
            ..Default::default()
        };
        let initial = 512 * 1024 * 1024;
        let err = watch_until_stopped(
            &control,
            "/away/memory",
            initial,
            true,
            Some(NO_LIMIT),
            &psi_path,
            None,
            true,
            WatchController::new(base_config()).unwrap(),
            &AtomicBool::new(true),
            &mut ClosedPipe,
        )
        .unwrap_err();
        let _ = std::fs::remove_file(&psi_path);

        assert!(format!("{err:#}").contains("failed to write to stdout"));
        assert_eq!(
            control.with_put_away_calls(),
            vec![
                ("/away/memory".to_string(), Some(initial)),
                ("/away/memory".to_string(), None),
            ],
            "the ceiling set at startup is undone, back to no limit"
        );
    }

    /// Takes the output, and ends the watch after so many lines.
    struct StopAfter<'a> {
        lines: Vec<serde_json::Value>,
        most: usize,
        running: &'a AtomicBool,
    }

    impl Write for StopAfter<'_> {
        fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
            if let Ok(line) = serde_json::from_slice(text) {
                self.lines.push(line);
            }
            if self.lines.len() == self.most {
                self.running.store(false, Ordering::SeqCst);
            }
            Ok(text.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_dry_run_goes_on_from_its_own_keep_and_changes_nothing() {
        const MIB: u64 = 1024 * 1024;
        let psi_path =
            std::env::temp_dir().join(format!("awayctl_psi_dry_run_{}", std::process::id()));
        let high = "avg10=20.00 avg60=0.00 avg300=0.00 total=0";
        std::fs::write(&psi_path, format!("some {high}\nfull {high}\n")).unwrap();
        // The kernel goes on saying 512 MiB, because nothing is written to it.
        let control = awayctl_sys::MockControl {
            held: held(1024 * MIB),
            away_stats: Some(awayctl_sys::AwayStats {
                keep_bytes: Some(512 * MIB),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut cfg = base_config();
        cfg.dry_run = true;
        cfg.interval = Duration::from_millis(2);
        cfg.cooldown = Duration::ZERO;
        let running = AtomicBool::new(true);
        let mut out = StopAfter {
            lines: Vec::new(),
            most: 3,
            running: &running,
        };
        watch_until_stopped(
            &control,
            "/away/memory",
            512 * MIB,
            false,
            None,
            &psi_path,
            None,
            true,
            WatchController::new(cfg).unwrap(),
            &running,
            &mut out,
        )
        .unwrap();
        let _ = std::fs::remove_file(&psi_path);
        let keeps: Vec<_> = out
            .lines
            .iter()
            .map(|line| &line["new_keep_bytes"])
            .collect();
        assert_eq!(keeps, [384 * MIB, 256 * MIB, 128 * MIB]);
        assert!(control.with_put_away_calls().is_empty());
    }

    #[test]
    fn sync_live_keep_respects_bounded_kernel_value() {
        let fallback = 512 * 1024 * 1024;
        assert_eq!(
            sync_live_keep(fallback, Some(256 * 1024 * 1024)),
            256 * 1024 * 1024
        );
        assert_eq!(sync_live_keep(fallback, None), fallback);
        assert_eq!(sync_live_keep(fallback, Some(NO_LIMIT)), fallback);
    }
}
