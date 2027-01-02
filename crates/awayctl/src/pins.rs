//! Pins that outlive a VM's region, and the limit on how much may be pinned.
//!
//! The module keeps a pin with the region it was set on. A VM that hibernates
//! or stops loses that region and comes back with another, unpinned; so do all
//! VMs when the host or the module starts anew. A saved pin names the machine
//! instead, and `awayctl repin` sets it again on the region the machine has now.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use awayctl_sys::{RegionPriority, SysError, VirtaxControl};
use serde::{Deserialize, Serialize};

use crate::bytes::format_bytes;
use crate::cli::PriorityArg;
use crate::metadata::{HeldMetadata, MachineHeldMeta};
use crate::output::PriorityOutput;
use crate::stop::rest;
use crate::{execute_priority, most_held_under, resolve_priority_target, MOST_OF_KEEP_PERCENT};

pub const DEFAULT_PINS_PATH: &str = "/var/lib/awayctl/pins.json";

/// The machines whose pins are saved, in one file.
pub struct PinStore {
    path: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinFile {
    machines: BTreeSet<String>,
}

impl PinStore {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }

    /// The saved machines; none when nothing was ever saved.
    pub fn load(&self) -> Result<BTreeSet<String>> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", self.shown())),
        };
        let file: PinFile =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", self.shown()))?;
        Ok(file.machines)
    }

    /// Saves `machine`; false when it was saved already.
    pub fn add(&self, machine: &str) -> Result<bool> {
        self.change(|machines| machines.insert(machine.to_string()))
    }

    /// Forgets `machine`; false when it was not saved.
    pub fn remove(&self, machine: &str) -> Result<bool> {
        self.change(|machines| machines.remove(machine))
    }

    /// Two commands at once both get their change in, and a crash leaves the
    /// old file or the new one.
    fn change(&self, change: impl FnOnce(&mut BTreeSet<String>) -> bool) -> Result<bool> {
        let saving = || format!("saving {}", self.shown());
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).with_context(saving)?;
        }
        let lock = File::create(self.beside("lock")).with_context(saving)?;
        lock.lock().with_context(saving)?;

        let mut machines = self.load()?;
        if !change(&mut machines) {
            return Ok(false);
        }
        let new = self.beside("new");
        let mut file = File::create(&new).with_context(saving)?;
        serde_json::to_writer_pretty(&mut file, &PinFile { machines }).with_context(saving)?;
        writeln!(file).with_context(saving)?;
        file.sync_all().with_context(saving)?;
        fs::rename(&new, &self.path).with_context(saving)?;
        Ok(true)
    }

    fn beside(&self, ending: &str) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".");
        name.push(ending);
        name.into()
    }

    fn shown(&self) -> std::path::Display<'_> {
        self.path.display()
    }
}

/// Why a pin is refused: pinned memory is never put away, so what all pinned
/// VMs could come to hold has to leave room under keep for everything else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverLimit {
    pub asked_bytes: u64,
    pub pinned_bytes: u64,
    pub keep_bytes: u64,
}

impl fmt::Display for OverLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the VM's memory ({}) and the memory pinned already ({}) come to more than {MOST_OF_KEEP_PERCENT}% of keep ({})",
            format_bytes(self.asked_bytes),
            format_bytes(self.pinned_bytes),
            format_bytes(self.keep_bytes),
        )
    }
}

/// Whether pinning `region` would pin too much. A VM counts with its whole
/// size and not with what it holds now, which for a fresh one is next to nothing.
pub fn over_limit(
    control: &dyn VirtaxControl,
    region: &str,
) -> Result<Option<OverLimit>, SysError> {
    let Some(keep_bytes) = control.away_stats()?.keep_bytes else {
        return Ok(None);
    };
    let (mut asked_bytes, mut pinned_bytes) = (0u64, 0u64);
    for listed in control.regions()?.entries {
        if listed.region == region {
            asked_bytes = listed.size_bytes;
        } else if priority_of(control, &listed.region)? == Some(RegionPriority::Pinned) {
            pinned_bytes = pinned_bytes.saturating_add(listed.size_bytes);
        }
    }
    let fits = pinned_bytes.saturating_add(asked_bytes) <= most_held_under(keep_bytes);
    Ok((!fits).then_some(OverLimit {
        asked_bytes,
        pinned_bytes,
        keep_bytes,
    }))
}

/// The tier of a region, or none when its VM stopped since it was listed.
fn priority_of(
    control: &dyn VirtaxControl,
    region: &str,
) -> Result<Option<RegionPriority>, SysError> {
    match control.region_priority(region, None) {
        Ok(found) => Ok(Some(found.priority)),
        Err(SysError::KernelFailure { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Pins `region`. One over the limit is refused, unless it is pinned already or
/// `allow_over_limit` is set.
pub fn pin(
    control: &dyn VirtaxControl,
    region: &str,
    allow_over_limit: bool,
) -> Result<PriorityOutput> {
    let now = execute_priority(control, region, PriorityArg::Query)?;
    if now.priority != RegionPriority::Pinned && !allow_over_limit {
        if let Some(over) = over_limit(control, region)? {
            bail!("refusing to pin '{region}': {over}; raise keep, or pin it anyway with `awayctl pin --over-limit`");
        }
    }
    execute_priority(control, region, PriorityArg::Pinned)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PinState {
    /// The machine has no memory on this host: it is stopped, hibernated, or elsewhere.
    NotHere,
    Pinned {
        region: String,
    },
    NotPinned {
        region: String,
    },
    /// The machine is here, and it cannot be pinned or asked about.
    Failed {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SavedPin {
    pub machine_id: String,
    #[serde(flatten)]
    pub state: PinState,
}

/// How a saved machine stands now.
fn look(control: &dyn VirtaxControl, meta: &HeldMetadata, machine: &str) -> Result<PinState> {
    let (region, _) = resolve_priority_target(machine, meta)?;
    Ok(match priority_of(control, &region)? {
        None => PinState::NotHere,
        Some(RegionPriority::Pinned) => PinState::Pinned { region },
        Some(_) => PinState::NotPinned { region },
    })
}

/// As `look`, and pins the machine when it is here without its pin.
fn look_and_pin(
    control: &dyn VirtaxControl,
    meta: &HeldMetadata,
    machine: &str,
) -> Result<PinState> {
    let state = look(control, meta, machine)?;
    let PinState::NotPinned { region } = state else {
        return Ok(state);
    };
    pin(control, &region, false)?;
    Ok(PinState::Pinned { region })
}

type Open<'a> = dyn FnMut() -> Result<Box<dyn VirtaxControl>> + 'a;

/// The control device is opened only when a saved machine is on this host, and
/// closed again after: an open one would keep the module from being replaced.
fn for_each_saved(
    open: &mut Open<'_>,
    meta: &HeldMetadata,
    saved: &BTreeSet<String>,
    state_of: fn(&dyn VirtaxControl, &HeldMetadata, &str) -> Result<PinState>,
) -> Vec<SavedPin> {
    let mut control = None;
    let mut ask = |machine: &str| {
        let has_memory = |held: &MachineHeldMeta| !held.regions.is_empty();
        if !meta.machines.get(machine).is_some_and(has_memory) {
            return Ok(PinState::NotHere);
        }
        let control = match &control {
            Some(control) => control,
            None => control.insert(open()?),
        };
        state_of(control.as_ref(), meta, machine)
    };
    saved
        .iter()
        .map(|machine| SavedPin {
            machine_id: machine.clone(),
            state: ask(machine).unwrap_or_else(|err| PinState::Failed {
                reason: format!("{err:#}"),
            }),
        })
        .collect()
}

/// How every saved machine stands, with nothing changed.
pub fn saved_pins(
    open: &mut Open<'_>,
    meta: &HeldMetadata,
    saved: &BTreeSet<String>,
) -> Vec<SavedPin> {
    for_each_saved(open, meta, saved, look)
}

/// Pins every saved machine that is on this host without its pin.
pub fn repin(open: &mut Open<'_>, meta: &HeldMetadata, saved: &BTreeSet<String>) -> Vec<SavedPin> {
    for_each_saved(open, meta, saved, look_and_pin)
}

/// Repins every `interval` until `running` is cleared, and reports a pass when
/// it ends otherwise than the one before.
///
/// `held` and the store are read anew each time, so that a machine saved or
/// started meanwhile is found.
pub fn repin_until_stopped(
    open: &mut Open<'_>,
    held: &mut dyn FnMut() -> HeldMetadata,
    store: &PinStore,
    interval: Duration,
    running: &AtomicBool,
    report: &mut dyn FnMut(&[SavedPin]) -> Result<()>,
) -> Result<()> {
    let mut before = None;
    while running.load(Ordering::SeqCst) {
        let pins = repin(open, &held(), &store.load()?);
        if before.as_ref() != Some(&pins) {
            report(&pins)?;
            before = Some(pins);
        }
        rest(interval, running);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use awayctl_sys::{AwayStats, ListedRegion, MockControl};

    use crate::metadata::parse_held_json;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn region(name: &str, size_bytes: u64) -> ListedRegion {
        ListedRegion {
            region: name.to_string(),
            own: format!("{name}.own"),
            memory: format!("{name}.memory"),
            size_bytes,
            held_bytes: 0,
            away_bytes: 0,
            taken: false,
            mapped: true,
        }
    }

    fn host(keep_bytes: Option<u64>, regions: &[(&str, u64)]) -> MockControl {
        MockControl {
            regions: regions
                .iter()
                .map(|(name, size)| region(name, *size))
                .collect(),
            away_stats: Some(AwayStats {
                keep_bytes,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn held(machines: &[(&str, &str)]) -> HeldMetadata {
        let entries: Vec<String> = machines
            .iter()
            .map(|(machine, region)| {
                format!(r#""{machine}": {{"regions": [{{"name": "{region}"}}]}}"#)
            })
            .collect();
        parse_held_json(&format!("{{{}}}", entries.join(",")), "held.json").unwrap()
    }

    fn saved(machines: &[&str]) -> BTreeSet<String> {
        machines.iter().map(|machine| machine.to_string()).collect()
    }

    fn store(name: &str) -> PinStore {
        let dir = std::env::temp_dir().join(format!("awayctl-pins-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        PinStore::new(&dir.join("pins.json"))
    }

    fn states(pins: Vec<SavedPin>) -> Vec<PinState> {
        pins.into_iter().map(|pin| pin.state).collect()
    }

    #[test]
    fn the_store_keeps_what_was_added_and_forgets_what_was_removed() {
        let store = store("round-trip");
        assert!(store.load().unwrap().is_empty());
        assert!(store.add("mch_b").unwrap());
        assert!(store.add("mch_a").unwrap());
        assert!(!store.add("mch_a").unwrap());
        assert_eq!(store.load().unwrap(), saved(&["mch_a", "mch_b"]));
        assert!(store.remove("mch_b").unwrap());
        assert!(!store.remove("mch_b").unwrap());
        assert_eq!(store.load().unwrap(), saved(&["mch_a"]));
    }

    #[test]
    fn a_broken_store_is_an_error_and_is_left_as_it_is() {
        let store = store("broken");
        store.add("mch_a").unwrap();
        fs::write(&store.path, "{\"machines\": [\"mch_a\"").unwrap();
        assert!(store.load().is_err());
        assert!(store.add("mch_b").is_err());
        assert_eq!(
            fs::read_to_string(&store.path).unwrap(),
            "{\"machines\": [\"mch_a\""
        );
    }

    #[test]
    fn no_change_is_lost_when_many_are_saved_at_once() {
        let store = store("at-once");
        std::thread::scope(|scope| {
            for n in 0..16 {
                let store = &store;
                scope.spawn(move || store.add(&format!("mch_{n}")).unwrap());
            }
        });
        assert_eq!(store.load().unwrap().len(), 16);
    }

    #[test]
    fn a_pin_over_the_limit_is_told_apart_from_one_that_fits() {
        let control = host(
            Some(10 * GIB),
            &[("a", 5 * GIB), ("b", 4 * GIB), ("c", 4 * GIB + 1)],
        );
        assert_eq!(over_limit(&control, "a").unwrap(), None);
        control
            .region_priority("a", Some(RegionPriority::Pinned))
            .unwrap();
        assert_eq!(over_limit(&control, "b").unwrap(), None);
        assert_eq!(
            over_limit(&control, "c").unwrap(),
            Some(OverLimit {
                asked_bytes: 4 * GIB + 1,
                pinned_bytes: 5 * GIB,
                keep_bytes: 10 * GIB,
            })
        );
    }

    #[test]
    fn only_pinned_regions_count_and_no_keep_means_no_limit() {
        let control = host(Some(10 * GIB), &[("a", 8 * GIB), ("b", 8 * GIB)]);
        control
            .region_priority("a", Some(RegionPriority::High))
            .unwrap();
        assert_eq!(over_limit(&control, "b").unwrap(), None);
        let control = host(None, &[("a", 800 * GIB)]);
        assert_eq!(over_limit(&control, "a").unwrap(), None);
    }

    #[test]
    fn a_saved_machine_is_pinned_again_on_the_region_it_came_back_with() {
        let control = host(Some(10 * GIB), &[("region-2", GIB), ("region-9", GIB)]);
        let shared = control.clone();
        let meta = held(&[("mch_a", "region-2"), ("mch_other", "region-9")]);
        let mut open = || Ok(Box::new(shared.clone()) as Box<dyn VirtaxControl>);

        let wanted = saved(&["mch_a", "mch_stopped"]);
        let region = "region-2".to_string();
        assert_eq!(
            states(saved_pins(&mut open, &meta, &wanted)),
            [
                PinState::NotPinned {
                    region: region.clone()
                },
                PinState::NotHere
            ]
        );

        let pinned = look_and_pin(&control, &meta, "mch_a").unwrap();
        assert_eq!(pinned, PinState::Pinned { region });
        let tier = |name: &str| priority_of(&control, name).unwrap();
        assert_eq!(tier("region-2"), Some(RegionPriority::Pinned));
        assert_eq!(tier("region-9"), Some(RegionPriority::Normal));
    }

    #[test]
    fn pin_refuses_what_is_over_the_limit_until_told_otherwise() {
        let control = host(Some(GIB), &[("a", GIB)]);
        let refused = pin(&control, "a", false).unwrap_err().to_string();
        assert!(refused.contains("--over-limit"), "{refused}");
        assert_eq!(
            priority_of(&control, "a").unwrap(),
            Some(RegionPriority::Normal)
        );
        assert_eq!(
            pin(&control, "a", true).unwrap().priority,
            RegionPriority::Pinned
        );
        // Pinned already, it can be asked for again.
        assert!(pin(&control, "a", false).is_ok());
    }

    #[test]
    fn repin_keeps_to_the_limit() {
        let control = host(Some(GIB), &[("region-1", GIB)]);
        let meta = held(&[("mch_a", "region-1")]);
        let mut open = || Ok(Box::new(control.clone()) as Box<dyn VirtaxControl>);
        let pins = states(repin(&mut open, &meta, &saved(&["mch_a"])));
        assert!(
            matches!(&pins[..], [PinState::Failed { reason }] if reason.contains("of keep")),
            "{pins:?}"
        );
    }

    #[test]
    fn a_host_without_saved_machines_never_opens_the_device() {
        let mut open = || -> Result<Box<dyn VirtaxControl>> { panic!("opened") };
        let meta = held(&[("mch_other", "region-9")]);
        assert_eq!(
            states(repin(&mut open, &meta, &saved(&["mch_a"]))),
            [PinState::NotHere]
        );
    }

    #[test]
    fn repin_waits_out_a_module_that_is_missing_and_reports_only_changes() {
        let store = store("watch");
        store.add("mch_a").unwrap();
        let running = AtomicBool::new(true);
        let control = host(Some(10 * GIB), &[("region-1", GIB)]);
        let mut opened = 0;
        let mut open = || {
            opened += 1;
            if opened <= 2 {
                bail!("no module");
            }
            if opened == 5 {
                running.store(false, Ordering::SeqCst);
            }
            Ok(Box::new(control.clone()) as Box<dyn VirtaxControl>)
        };
        let mut reports = Vec::new();
        repin_until_stopped(
            &mut open,
            &mut || held(&[("mch_a", "region-1")]),
            &store,
            Duration::from_millis(1),
            &running,
            &mut |pins| {
                reports.push(states(pins.to_vec()));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            reports,
            [
                [PinState::Failed {
                    reason: "no module".to_string()
                }],
                [PinState::Pinned {
                    region: "region-1".to_string()
                }],
            ]
        );
    }
}
