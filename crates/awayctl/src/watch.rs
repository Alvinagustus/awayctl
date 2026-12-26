use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use awayctl_sys::{HostHeld, VirtaxControl};
use serde::{Deserialize, Serialize};

use crate::cli::PsiMetric;
use crate::psi::{read_memory_psi, MemoryPsi};

#[derive(Clone, Debug)]
pub struct WatchConfig {
    pub min_keep_bytes: u64,
    pub max_keep_bytes: u64,
    pub step_bytes: u64,
    pub psi_high: f64,
    pub psi_low: f64,
    pub psi_metric: PsiMetric,
    pub min_room_bytes: u64,
    pub cooldown: Duration,
    pub interval: Duration,
    pub dry_run: bool,
}

impl WatchConfig {
    pub fn validate(&self) -> Result<()> {
        if self.min_keep_bytes > self.max_keep_bytes {
            bail!(
                "--min-keep ({}) must be <= --max-keep ({})",
                self.min_keep_bytes,
                self.max_keep_bytes
            );
        }
        if self.step_bytes == 0 {
            bail!("--step must be greater than 0 bytes");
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
        if self.psi_low < 0.0 || self.psi_high < 0.0 {
            bail!("PSI thresholds must be non-negative");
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
    RoomFloorGuard,
    Cooldown,
    Hold,
}

impl WatchAction {
    pub fn is_write(self) -> bool {
        matches!(self, Self::Tighten | Self::Relax | Self::RelaxRoomGuard)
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

/// Resolve the starting `keep` ceiling for `watch` and clamp it into `[min_keep, max_keep]`.
pub fn resolve_initial_keep(
    explicit: Option<u64>,
    worker_keep: Option<u64>,
    min_keep: u64,
    max_keep: u64,
) -> u64 {
    explicit
        .or(worker_keep)
        .unwrap_or(max_keep)
        .clamp(min_keep, max_keep)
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
    ) -> WatchDecision {
        let (psi_label, psi_val) = match self.cfg.psi_metric {
            PsiMetric::Full => ("psi_full_avg10", psi.full.avg10),
            PsiMetric::Some => ("psi_some_avg10", psi.some.avg10),
        };
        let critical_room = self.cfg.min_room_bytes / 2;
        let cooldown_ready = self.cooldown_elapsed(now);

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
    let mut controller = WatchController::new(cfg)?;
    let running = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&running);
    ctrlc::set_handler(move || {
        flag.store(false, Ordering::SeqCst);
    })
    .context("failed to register SIGINT/SIGTERM handler")?;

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

    let mut emit_decision = |decision: &WatchDecision| -> Result<()> {
        let json_line = serde_json::to_string(decision)?;
        if let Some(ref mut logger) = file_logger {
            writeln!(logger, "{json_line}")?;
            logger.flush()?;
        }
        if json_mode {
            println!("{json_line}");
            let _ = std::io::stdout().flush();
        } else {
            println!("{}", crate::output::format_watch_line(decision));
            let _ = std::io::stdout().flush();
        }
        Ok(())
    };

    let mut current_keep = initial_keep_bytes;
    let interval = controller.config().interval;

    if sync_initial_keep {
        let psi = read_memory_psi(psi_path)?;
        let held = control.held()?;
        let psi_val = match controller.config().psi_metric {
            PsiMetric::Full => psi.full.avg10,
            PsiMetric::Some => psi.some.avg10,
        };
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut init_decision = WatchDecision {
            timestamp_ms,
            psi_metric: controller.config().psi_metric,
            psi_value: psi_val,
            psi_full_avg10: psi.full.avg10,
            psi_full_total_us: psi.full.total_us,
            psi_some_avg10: psi.some.avg10,
            in_memory_bytes: held.in_memory,
            put_away_bytes: held.put_away,
            room_bytes: held.room,
            old_keep_bytes: initial_keep_bytes,
            new_keep_bytes: initial_keep_bytes,
            action: WatchAction::Init,
            reason: "syncing initial keep ceiling to kernel at watch startup".to_string(),
            applied: false,
            dry_run: controller.config().dry_run,
            ioctl_us: None,
        };
        if !controller.config().dry_run {
            let res = control.put_away(backing_file, Some(initial_keep_bytes))?;
            let effective = res.keeping_bytes.unwrap_or(initial_keep_bytes);
            init_decision.applied = true;
            init_decision.ioctl_us = Some(res.latency_us);
            init_decision.new_keep_bytes = effective;
            init_decision.room_bytes = res.room_bytes;
            current_keep = effective;
        }
        emit_decision(&init_decision)?;
    }

    while running.load(Ordering::SeqCst) {
        let now = Instant::now();
        let psi = read_memory_psi(psi_path)?;
        let held = control.held()?;
        let mut decision = controller.evaluate(now, &psi, &held, current_keep);

        if decision.action.is_write() && decision.new_keep_bytes != current_keep {
            if controller.config().dry_run {
                current_keep = decision.new_keep_bytes;
                controller.record_change(now);
            } else {
                let res = control.put_away(backing_file, Some(decision.new_keep_bytes))?;
                let effective_keep = res.keeping_bytes.unwrap_or(decision.new_keep_bytes);
                decision.applied = true;
                decision.ioctl_us = Some(res.latency_us);
                decision.new_keep_bytes = effective_keep;
                decision.room_bytes = res.room_bytes;
                current_keep = effective_keep;
                controller.record_change(now);
            }
        }

        emit_decision(&decision)?;

        // Sleep in small increments so Ctrl-C exits promptly.
        let deadline = Instant::now() + interval;
        while running.load(Ordering::SeqCst) && Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            thread::sleep(rem.min(Duration::from_millis(100)));
        }
    }

    if let Some(target_keep) = restore_keep_bytes {
        let psi = read_memory_psi(psi_path).unwrap_or_default();
        let held = control.held().unwrap_or_default();
        let psi_val = match controller.config().psi_metric {
            PsiMetric::Full => psi.full.avg10,
            PsiMetric::Some => psi.some.avg10,
        };
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut restore_decision = WatchDecision {
            timestamp_ms,
            psi_metric: controller.config().psi_metric,
            psi_value: psi_val,
            psi_full_avg10: psi.full.avg10,
            psi_full_total_us: psi.full.total_us,
            psi_some_avg10: psi.some.avg10,
            in_memory_bytes: held.in_memory,
            put_away_bytes: held.put_away,
            room_bytes: held.room,
            old_keep_bytes: current_keep,
            new_keep_bytes: target_keep,
            action: WatchAction::Restore,
            reason: "restoring keep ceiling on watch exit (--restore-on-exit)".to_string(),
            applied: false,
            dry_run: controller.config().dry_run,
            ioctl_us: None,
        };
        if !controller.config().dry_run {
            let res = control.put_away(backing_file, Some(target_keep))?;
            let effective = res.keeping_bytes.unwrap_or(target_keep);
            restore_decision.applied = true;
            restore_decision.ioctl_us = Some(res.latency_us);
            restore_decision.new_keep_bytes = effective;
            restore_decision.room_bytes = res.room_bytes;
        }
        emit_decision(&restore_decision)?;
    }

    if let Some(ref mut logger) = file_logger {
        logger.flush()?;
    }
    Ok(())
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
        let d = ctrl.evaluate(now, &psi(15.0), &held(512 * 1024 * 1024), 512 * 1024 * 1024);
        assert_eq!(d.action, WatchAction::Tighten);
        assert_eq!(d.new_keep_bytes, 384 * 1024 * 1024);

        let d_min = ctrl.evaluate(now, &psi(20.0), &held(512 * 1024 * 1024), 128 * 1024 * 1024);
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
        let d = ctrl.evaluate(now, &sample, &held(512 * 1024 * 1024), 512 * 1024 * 1024);
        assert_eq!(d.action, WatchAction::Tighten);
        assert_eq!(d.psi_metric, PsiMetric::Some);
        assert_eq!(d.psi_value, 12.5);
        assert!(d.reason.contains("psi_some_avg10"));
    }

    #[test]
    fn holds_inside_deadband() {
        let ctrl = WatchController::new(base_config()).unwrap();
        let now = Instant::now();
        let d = ctrl.evaluate(now, &psi(5.0), &held(512 * 1024 * 1024), 512 * 1024 * 1024);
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
        );
        assert_eq!(d_cool.action, WatchAction::Cooldown);

        let d_ready = ctrl.evaluate(
            t0 + Duration::from_secs(10),
            &psi(25.0),
            &held(512 * 1024 * 1024),
            512 * 1024 * 1024,
        );
        assert_eq!(d_ready.action, WatchAction::Tighten);
    }

    #[test]
    fn relaxes_on_low_psi_and_clamps_to_max_keep() {
        let ctrl = WatchController::new(base_config()).unwrap();
        let now = Instant::now();
        let d = ctrl.evaluate(now, &psi(0.5), &held(512 * 1024 * 1024), 512 * 1024 * 1024);
        assert_eq!(d.action, WatchAction::Relax);
        assert_eq!(d.new_keep_bytes, 640 * 1024 * 1024);

        let d_max = ctrl.evaluate(now, &psi(0.0), &held(512 * 1024 * 1024), 1024 * 1024 * 1024);
        assert_eq!(d_max.action, WatchAction::Hold);
        assert_eq!(d_max.new_keep_bytes, 1024 * 1024 * 1024);
    }

    #[test]
    fn blocks_tighten_below_min_room_and_relaxes_below_half_min_room() {
        let ctrl = WatchController::new(base_config()).unwrap();
        let now = Instant::now();

        let d_guard = ctrl.evaluate(now, &psi(30.0), &held(200 * 1024 * 1024), 512 * 1024 * 1024);
        assert_eq!(d_guard.action, WatchAction::RoomFloorGuard);
        assert_eq!(d_guard.new_keep_bytes, 512 * 1024 * 1024);

        let d_crit = ctrl.evaluate(now, &psi(30.0), &held(100 * 1024 * 1024), 512 * 1024 * 1024);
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
            min_room_bytes: 256 * 1024 * 1024,
            cooldown: Duration::from_secs(2),
            interval: Duration::from_secs(1),
            dry_run: false,
        };
        let mut ctrl = WatchController::new(cfg).unwrap();
        let t0 = Instant::now();
        let d1 = ctrl.evaluate(t0, &psi(0.0), &held(1024 * 1024 * 1024), 768 * 1024 * 1024);
        assert_eq!(d1.action, WatchAction::Relax);
        assert_eq!(d1.new_keep_bytes, 896 * 1024 * 1024);
        ctrl.record_change(t0);

        let d2 = ctrl.evaluate(
            t0 + Duration::from_secs(1),
            &psi(0.0),
            &held(1024 * 1024 * 1024),
            896 * 1024 * 1024,
        );
        assert_eq!(d2.action, WatchAction::Cooldown);

        let d3 = ctrl.evaluate(
            t0 + Duration::from_secs(2),
            &psi(0.0),
            &held(1024 * 1024 * 1024),
            896 * 1024 * 1024,
        );
        assert_eq!(d3.action, WatchAction::Relax);
        assert_eq!(d3.new_keep_bytes, 1024 * 1024 * 1024);
    }
}
