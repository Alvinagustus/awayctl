//! `awayctl guard`: keep a VM's memory in RAM on an unmodified virtax_host.
//!
//! Virtax puts away pages that were not used since its clock last passed them,
//! and a page counts as used when a read of it faults. `guard` maps the VM's
//! memory read-only through `/dev/virtax-memory`, as the VM's own VMM does, and
//! reads it through over and over, so that the clock finds the pages used and
//! takes another VM's instead.
//!
//! It is a weaker promise than a pin: the clock still unmaps the pages it
//! passes, so the VM pays a short fault to reach one again, and a page can go
//! to disk when the clock comes round faster than `guard` does. It sees that
//! only for a VM's own layer: the module does not tell which pages of a shared
//! one are put away, so those are read in again without being counted.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use awayctl_sys::{
    own_cpu_time, GuestMemory, ListedRegion, PageRun, SysError, VirtaxControl, PAGE_SIZE,
};
use serde::Serialize;

use crate::bytes::format_bytes;
use crate::metadata::{build_layer_stack, HeldMetadata};
use crate::stop::rest;
use crate::{locate, most_held_under};

/// Runs nearer to each other than this are read as one: a page no layer has
/// costs a read of the shared zero page, a call costs more.
const NEAR: u64 = 16 * PAGE_SIZE;

/// The worker asks every 50 ms whether it can remove a stopped VM's memory,
/// which it cannot while a pass has it. A longer pause always lets it in.
pub const MIN_PAUSE: Duration = Duration::from_millis(60);

/// A pass that finds more than this much of a VM put away is a lost one.
const LOST_PERCENT: u64 = 10;

/// So many lost passes one after the other end the guard, and so many empty ones.
const MOST_LOST: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardConfig {
    pub interval: Duration,
    /// The keep in force, when it is known.
    pub keep_bytes: Option<u64>,
    /// How often a pass is reported; the first one always is.
    pub report_every: Duration,
}

/// One pass over every guarded VM.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GuardPass {
    pub pass: u64,
    pub regions: Vec<String>,
    pub guarded_bytes: u64,
    /// What the VMs' own layers had put away when the pass began.
    pub away_bytes_before: u64,
    pub failed_bytes: u64,
    pub took_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardEnd {
    /// SIGINT or SIGTERM.
    Stopped,
    /// None of the VMs is on this host any more.
    Gone,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GuardSummary {
    pub end: GuardEnd,
    pub passes: u64,
    pub mean_pass_us: u64,
    pub slowest_pass_us: u64,
    pub most_away_bytes: u64,
    pub elapsed_ms: u64,
    /// Processor time of the guard, the kernel's for it included.
    pub cpu_ms: u64,
}

/// The pages of several layers as one list of runs, sorted, with overlaps and
/// small gaps closed.
pub fn join_runs(mut runs: Vec<PageRun>) -> Vec<PageRun> {
    runs.retain(|run| run.size_bytes > 0);
    runs.sort_by_key(|run| run.from);
    let mut joined: Vec<PageRun> = Vec::with_capacity(runs.len());
    for run in runs {
        let end = run.from.saturating_add(run.size_bytes);
        match joined.last_mut() {
            Some(last) if run.from <= last.from + last.size_bytes + NEAR => {
                last.size_bytes = last.size_bytes.max(end - last.from);
            }
            _ => joined.push(run),
        }
    }
    joined
}

/// The listed region of each target, and the targets that are not on this host now.
fn find<'a>(
    targets: &'a [String],
    meta: &HeldMetadata,
    listed: &'a [ListedRegion],
) -> Result<(Vec<&'a ListedRegion>, Vec<&'a str>)> {
    let mut seen = BTreeSet::new();
    let (mut found, mut missing) = (Vec::new(), Vec::new());
    for target in targets {
        let here = locate(target, meta)?.and_then(|name| {
            listed
                .iter()
                .find(|region| region.region == name && !region.memory.is_empty())
        });
        match here {
            Some(region) if seen.insert(region.region.as_str()) => found.push(region),
            Some(_) => {}
            None => missing.push(target.as_str()),
        }
    }
    Ok((found, missing))
}

/// None when what was asked about went away with its VM.
fn went_away<T>(answer: Result<T, SysError>) -> Result<Option<T>, SysError> {
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.is_gone() => Ok(None),
        Err(err) => Err(err),
    }
}

/// What a VM's layers have, or none when it went away.
fn runs_of(
    control: &dyn VirtaxControl,
    region: &ListedRegion,
    meta: &HeldMetadata,
) -> Result<Option<Vec<PageRun>>> {
    let (_, _, layers) = build_layer_stack(&region.region, &region.own, meta);
    let mut runs = Vec::new();
    for layer in layers {
        match went_away(control.holds(&layer))? {
            Some(held) => runs.extend(held.runs),
            None => return Ok(None),
        }
    }
    Ok(Some(join_runs(runs)))
}

fn bytes_of(runs: &[PageRun]) -> u64 {
    runs.iter().map(|run| run.size_bytes).sum()
}

/// Runs passes until `running` is cleared or the VMs are gone.
///
/// `held` is asked before every pass, so that a VM named by its machine ID is
/// followed to the region it has now.
pub fn guard_until_stopped(
    control: &dyn VirtaxControl,
    guest: &dyn GuestMemory,
    held: &mut dyn FnMut() -> Result<HeldMetadata>,
    targets: &[String],
    cfg: GuardConfig,
    running: &AtomicBool,
    report: &mut dyn FnMut(&GuardPass) -> Result<()>,
) -> Result<GuardSummary> {
    let started = Instant::now();
    let mut last_report: Option<Instant> = None;
    let (mut passes, mut total, mut slowest, mut most_away) = (0u64, Duration::ZERO, 0u64, 0u64);
    let mut lost = 0u32;
    let mut empty = 0u32;

    let end = loop {
        if !running.load(Ordering::SeqCst) {
            break GuardEnd::Stopped;
        }
        let began = Instant::now();
        let meta = held()?;
        let listed = control.regions()?.entries;
        let (found, missing) = find(targets, &meta, &listed)?;
        if passes == 0 && !missing.is_empty() {
            bail!("not on this host: {}", missing.join(", "));
        }

        let mut wanted = Vec::with_capacity(found.len());
        for region in found {
            if let Some(runs) = runs_of(control, region, &meta)? {
                wanted.push((region, runs));
            }
        }
        // Before anything is read: bringing in what does not fit would push out
        // the other VMs' memory first.
        if let Some(keep) = cfg.keep_bytes {
            let bytes: u64 = wanted.iter().map(|(_, runs)| bytes_of(runs)).sum();
            if bytes > most_held_under(keep) {
                bail!(
                    "the guarded memory ({}) does not fit in keep ({}) with room for anything else; raise keep, or guard fewer VMs",
                    format_bytes(bytes),
                    format_bytes(keep)
                );
            }
        }

        let mut pass = GuardPass::default();
        let mut lost_one = false;
        for (region, runs) in wanted {
            let Some(read) = went_away(guest.read_through(&region.memory, &runs))? else {
                continue;
            };
            let bytes = bytes_of(&runs);
            lost_one |= region.away_bytes > bytes / 100 * LOST_PERCENT;
            pass.regions.push(region.region.clone());
            pass.guarded_bytes += bytes;
            pass.away_bytes_before += region.away_bytes;
            pass.failed_bytes += read.failed_bytes;
        }

        if pass.regions.is_empty() {
            // held.json is rewritten after the module's own list changes, so
            // one look at a moment between the two is not taken for the end.
            empty += 1;
            if empty == MOST_LOST {
                break GuardEnd::Gone;
            }
            rest(cfg.interval.max(MIN_PAUSE), running);
            continue;
        }
        empty = 0;

        // The first pass brings back what was put away before the guard came.
        if passes > 0 && lost_one {
            lost += 1;
            if lost == MOST_LOST {
                bail!(
                    "guard is losing: {} of {} was put away again between passes, {MOST_LOST} times in a row; raise keep, or start guard before the other VMs need the memory",
                    format_bytes(pass.away_bytes_before),
                    format_bytes(pass.guarded_bytes)
                );
            }
        } else {
            lost = 0;
        }

        let took = began.elapsed();
        passes += 1;
        total += took;
        pass.pass = passes;
        pass.took_us = took.as_micros() as u64;
        slowest = slowest.max(pass.took_us);
        if passes > 1 {
            most_away = most_away.max(pass.away_bytes_before);
        }
        if last_report.is_none_or(|at| at.elapsed() >= cfg.report_every) {
            report(&pass)?;
            last_report = Some(Instant::now());
        }
        rest(cfg.interval.saturating_sub(took).max(MIN_PAUSE), running);
    };

    Ok(GuardSummary {
        end,
        passes,
        mean_pass_us: (total.as_micros() as u64).checked_div(passes).unwrap_or(0),
        slowest_pass_us: slowest,
        most_away_bytes: most_away,
        elapsed_ms: started.elapsed().as_millis() as u64,
        cpu_ms: own_cpu_time().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use awayctl_sys::{HostHeld, LayerHolds, MockControl, ReadThrough};

    use super::*;
    use crate::metadata::parse_held_json;

    const MIB: u64 = 1024 * 1024;

    /// Notes what was read, and stops the guard or takes the VM away.
    struct Guest<'a> {
        read: RefCell<Vec<(String, Vec<PageRun>)>>,
        stop_after: usize,
        running: &'a AtomicBool,
        gone_from: Option<usize>,
        failure: Cell<Option<SysError>>,
    }

    impl<'a> Guest<'a> {
        fn new(stop_after: usize, running: &'a AtomicBool) -> Self {
            Self {
                read: RefCell::default(),
                stop_after,
                running,
                gone_from: None,
                failure: Cell::new(None),
            }
        }
    }

    impl GuestMemory for Guest<'_> {
        fn read_through(&self, memory: &str, runs: &[PageRun]) -> Result<ReadThrough, SysError> {
            if let Some(err) = self.failure.take() {
                return Err(err);
            }
            let mut read = self.read.borrow_mut();
            if self.gone_from.is_some_and(|from| read.len() >= from) {
                return Err(SysError::KernelFailure {
                    op: "TAKE",
                    code: 5,
                });
            }
            read.push((memory.to_string(), runs.to_vec()));
            if read.len() >= self.stop_after {
                self.running.store(false, Ordering::SeqCst);
            }
            Ok(ReadThrough {
                read_bytes: runs.iter().map(|run| run.size_bytes).sum(),
                failed_bytes: 0,
            })
        }
    }

    fn run(from: u64, size_bytes: u64) -> PageRun {
        PageRun { from, size_bytes }
    }

    fn region(name: &str, away_bytes: u64) -> ListedRegion {
        ListedRegion {
            region: name.to_string(),
            own: format!("{name}.own"),
            memory: format!("{name}.memory"),
            size_bytes: 768 * MIB,
            held_bytes: 600 * MIB - away_bytes,
            away_bytes,
            taken: true,
            mapped: true,
        }
    }

    fn control(regions: Vec<ListedRegion>) -> MockControl {
        let mut holds = BTreeMap::new();
        for listed in &regions {
            holds.insert(
                listed.own.clone(),
                LayerHolds {
                    layer: listed.own.clone(),
                    runs: vec![run(0, 600 * MIB)],
                    total_bytes: 600 * MIB,
                },
            );
        }
        MockControl {
            held: HostHeld::default(),
            regions,
            holds,
            ..Default::default()
        }
    }

    fn config(keep_bytes: Option<u64>) -> GuardConfig {
        GuardConfig {
            interval: Duration::ZERO,
            keep_bytes,
            report_every: Duration::ZERO,
        }
    }

    fn guard(
        control: &MockControl,
        guest: &Guest<'_>,
        meta: &HeldMetadata,
        target: &str,
        cfg: GuardConfig,
    ) -> Result<(GuardSummary, Vec<GuardPass>)> {
        let mut seen = Vec::new();
        let summary = guard_until_stopped(
            control,
            guest,
            &mut || Ok(meta.clone()),
            &[target.to_string()],
            cfg,
            guest.running,
            &mut |pass| {
                seen.push(pass.clone());
                Ok(())
            },
        )?;
        Ok((summary, seen))
    }

    #[test]
    fn runs_are_joined_across_layers_overlaps_and_small_gaps() {
        let far = NEAR + PAGE_SIZE;
        assert_eq!(
            join_runs(vec![
                run(PAGE_SIZE * 100, PAGE_SIZE),
                run(0, PAGE_SIZE * 4),
                run(PAGE_SIZE, PAGE_SIZE),
                run(PAGE_SIZE * 4 + NEAR, PAGE_SIZE),
                run(0, 0),
            ]),
            vec![
                run(0, PAGE_SIZE * 5 + NEAR),
                run(PAGE_SIZE * 100, PAGE_SIZE)
            ]
        );
        assert_eq!(
            join_runs(vec![run(0, PAGE_SIZE), run(PAGE_SIZE + far, PAGE_SIZE)]).len(),
            2
        );
    }

    #[test]
    fn a_machine_is_read_through_with_the_layers_under_its_own() {
        let mut control = control(vec![region("region-1", 0), region("region-2", 0)]);
        control.holds.insert(
            "base".into(),
            LayerHolds {
                layer: "base".into(),
                runs: vec![run(700 * MIB, MIB)],
                total_bytes: MIB,
            },
        );
        let meta = parse_held_json(
            r#"{"mch_a": {"regions": [{"name": "region-1", "own": "region-1.own", "under": ["base"]}]}}"#,
            "held.json",
        )
        .unwrap();
        let running = AtomicBool::new(true);
        let guest = Guest::new(3, &running);
        let (summary, seen) = guard(&control, &guest, &meta, "mch_a", config(None)).unwrap();

        assert_eq!(summary.end, GuardEnd::Stopped);
        assert_eq!(summary.passes, 3);
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].regions, ["region-1"]);
        assert_eq!(seen[0].guarded_bytes, 601 * MIB);
        let read = guest.read.borrow();
        assert!(read.iter().all(|(memory, _)| memory == "region-1.memory"));
        assert_eq!(read[0].1, [run(0, 600 * MIB), run(700 * MIB, MIB)]);
    }

    #[test]
    fn memory_that_does_not_fit_in_keep_is_refused() {
        let control = control(vec![region("region-1", 0)]);
        let meta = HeldMetadata::default();
        for (keep, fits) in [(256 * MIB, false), (660 * MIB, false), (768 * MIB, true)] {
            let running = AtomicBool::new(true);
            let guest = Guest::new(1, &running);
            let answer = guard(&control, &guest, &meta, "region-1", config(Some(keep)));
            assert_eq!(answer.is_ok(), fits, "keep {keep}: {answer:?}");
            assert_eq!(guest.read.borrow().is_empty(), !fits, "keep {keep}");
        }
    }

    #[test]
    fn a_guard_that_keeps_losing_says_so_and_ends() {
        let control = control(vec![region("region-1", 300 * MIB)]);
        let running = AtomicBool::new(true);
        let guest = Guest::new(100, &running);
        let err = guard(
            &control,
            &guest,
            &HeldMetadata::default(),
            "region-1",
            config(None),
        )
        .unwrap_err();
        assert!(err.to_string().contains("guard is losing"), "{err}");
        // The first pass may find anything away; five after it may not.
        assert_eq!(guest.read.borrow().len(), 6);
    }

    #[test]
    fn a_small_vm_that_is_lost_is_not_hidden_by_a_large_one() {
        let mut control = control(vec![region("large", 0), region("small", 10 * MIB)]);
        let small = control.holds.get_mut("small.own").unwrap();
        small.runs = vec![run(0, 20 * MIB)];
        let running = AtomicBool::new(true);
        let guest = Guest::new(100, &running);
        let err = guard_until_stopped(
            &control,
            &guest,
            &mut || Ok(HeldMetadata::default()),
            &["large".to_string(), "small".to_string()],
            config(None),
            &running,
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("guard is losing"), "{err}");
    }

    #[test]
    fn a_vm_that_goes_away_ends_the_guard_without_an_error() {
        let control = control(vec![region("region-1", 0)]);
        let running = AtomicBool::new(true);
        let mut guest = Guest::new(100, &running);
        guest.gone_from = Some(2);
        let (summary, _) = guard(
            &control,
            &guest,
            &HeldMetadata::default(),
            "region-1",
            config(None),
        )
        .unwrap();
        assert_eq!(summary.end, GuardEnd::Gone);
        assert_eq!(summary.passes, 2);
    }

    #[test]
    fn every_vm_has_to_be_here_when_the_guard_starts() {
        let control = control(vec![region("region-1", 0)]);
        let running = AtomicBool::new(true);
        let guest = Guest::new(1, &running);
        let err = guard_until_stopped(
            &control,
            &guest,
            &mut || Ok(HeldMetadata::default()),
            &["region-1".to_string(), "region-8".to_string()],
            config(None),
            &running,
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "not on this host: region-8");
    }

    #[test]
    fn a_vm_that_was_never_here_and_an_errno_are_errors() {
        let control = control(vec![region("region-1", 0)]);
        let running = AtomicBool::new(true);
        let guest = Guest::new(1, &running);
        let meta = HeldMetadata::default();
        for target in ["region-9", "mch_missing"] {
            let err = guard(&control, &guest, &meta, target, config(None)).unwrap_err();
            assert!(err.to_string().contains("on this host"), "{err}");
        }
        guest.failure.set(Some(SysError::PermissionDenied {
            path: "/dev/virtax-memory".into(),
        }));
        assert!(guard(&control, &guest, &meta, "region-1", config(None)).is_err());
    }
}
