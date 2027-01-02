//! Pins that outlive a VM's region, and the limit on how much may be pinned.
//!
//! The module keeps a pin with the region it was set on. A VM that hibernates
//! or stops loses that region and comes back with another, unpinned; so do all
//! VMs when the host or the module starts anew. A saved pin names the machine
//! instead, and `awayctl repin` sets it again on the region the machine has now.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use awayctl_sys::{PriorityResult, RegionPriority, SysError, VirtaxControl};
use serde::{Deserialize, Serialize};

use crate::bytes::format_bytes;
use crate::metadata::HeldMetadata;
use crate::stop::rest;
use crate::{execute_priority, explain, locate, most_held_under, MOST_OF_KEEP_PERCENT};

pub const DEFAULT_PINS_PATH: &str = "/var/lib/awayctl/pins.json";

/// The machines whose pins are saved, in one file.
pub struct PinStore {
    path: PathBuf,
}

/// What was asked for with a saved pin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinOptions {
    /// Pin even what is over the limit.
    pub over_limit: bool,
}

/// The saved pins by machine ID.
pub type Saved = BTreeMap<String, PinOptions>;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PinFile {
    machines: Saved,
}

impl PinStore {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
        }
    }

    /// The saved machines; none when nothing was ever saved.
    pub fn load(&self) -> Result<Saved> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Saved::new()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", self.shown())),
        };
        let file: PinFile =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", self.shown()))?;
        Ok(file.machines)
    }

    pub fn add(&self, machine: &str, options: PinOptions) -> Result<()> {
        self.change(|machines| machines.insert(machine.to_string(), options) != Some(options))?;
        Ok(())
    }

    /// Forgets `machine`; false when it was not saved.
    pub fn remove(&self, machine: &str) -> Result<bool> {
        self.change(|machines| machines.remove(machine).is_some())
    }

    /// Calls `act` with the saved pins, which nobody changes until it returns.
    pub fn during<T>(&self, act: impl FnOnce(&Saved) -> T) -> Result<T> {
        let _lock = self.lock()?;
        Ok(act(&self.load()?))
    }

    /// Held until the file is dropped.
    fn lock(&self) -> Result<File> {
        let locking = || format!("locking {}", self.shown());
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).with_context(locking)?;
        }
        let lock = File::create(self.beside("lock")).with_context(locking)?;
        lock.lock().with_context(locking)?;
        Ok(lock)
    }

    /// Two commands at once both get their change in, and a crash leaves the
    /// old file or the new one.
    fn change(&self, change: impl FnOnce(&mut Saved) -> bool) -> Result<bool> {
        let saving = || format!("saving {}", self.shown());
        let _lock = self.lock()?;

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
            "what the VM may hold ({}) and what is pinned already ({}) come to more than {MOST_OF_KEEP_PERCENT}% of keep ({})",
            format_bytes(self.asked_bytes),
            format_bytes(self.pinned_bytes),
            format_bytes(self.keep_bytes),
        )
    }
}

/// Whether pinning `region` would pin too much. A VM counts with its whole
/// size and not with what it holds now, which for a fresh one is next to nothing.
/// The layers of the saved point it was started from come on top, once for all
/// pinned VMs that share them: a pin keeps those too, also where the VM has
/// written pages of its own since.
pub fn over_limit(
    control: &dyn VirtaxControl,
    meta: &HeldMetadata,
    region: &str,
) -> Result<Option<OverLimit>, SysError> {
    let Some(keep_bytes) = control.away_stats()?.keep_bytes else {
        return Ok(None);
    };
    let (mut asked_bytes, mut pinned_bytes) = (0u64, 0u64);
    let mut shared = BTreeSet::new();
    for listed in control.regions()?.entries {
        if listed.region == region {
            asked_bytes = listed.size_bytes;
        } else if priority_of(control, &listed.region)? == Some(RegionPriority::Pinned) {
            pinned_bytes = pinned_bytes.saturating_add(listed.size_bytes);
            for layer in layers_under(meta, &listed.region) {
                if shared.insert(layer) {
                    pinned_bytes = pinned_bytes.saturating_add(layer_bytes(control, layer)?);
                }
            }
        }
    }
    for layer in layers_under(meta, region) {
        if shared.insert(layer) {
            asked_bytes = asked_bytes.saturating_add(layer_bytes(control, layer)?);
        }
    }
    let fits = pinned_bytes.saturating_add(asked_bytes) <= most_held_under(keep_bytes);
    Ok((!fits).then_some(OverLimit {
        asked_bytes,
        pinned_bytes,
        keep_bytes,
    }))
}

fn layers_under<'a>(meta: &'a HeldMetadata, region: &str) -> &'a [String] {
    meta.lookup_region(region)
        .map_or(&[], |(_, held)| held.under.as_slice())
}

/// What a layer holds, in RAM or put away.
fn layer_bytes(control: &dyn VirtaxControl, layer: &str) -> Result<u64, SysError> {
    match control.holds(layer) {
        Ok(holds) => Ok(holds.total_bytes),
        Err(err) if err.is_gone() => Ok(0),
        Err(err) => Err(err),
    }
}

/// The tier of a region, or none when its VM stopped since its name was read.
fn priority_of(
    control: &dyn VirtaxControl,
    region: &str,
) -> Result<Option<RegionPriority>, SysError> {
    match control.region_priority(region, None) {
        Ok(found) => Ok(Some(found.priority)),
        Err(err) if err.is_gone() => Ok(None),
        Err(err) => Err(err),
    }
}

/// Fails when pinning `region` would pin too much.
pub fn within_limit(control: &dyn VirtaxControl, meta: &HeldMetadata, region: &str) -> Result<()> {
    if let Some(over) = over_limit(control, meta, region)? {
        bail!("refusing to pin '{region}': {over}; raise keep, or pin it anyway with `awayctl pin --over-limit`");
    }
    Ok(())
}

/// Pins `region`. One over the limit is refused, unless it is pinned already or
/// `options` allow it.
pub fn pin(
    control: &dyn VirtaxControl,
    meta: &HeldMetadata,
    region: &str,
    options: PinOptions,
) -> Result<PriorityResult> {
    let set = |tier| execute_priority(control, region, tier);
    if options.over_limit || set(None)?.priority == RegionPriority::Pinned {
        return set(Some(RegionPriority::Pinned));
    }
    within_limit(control, meta, region)?;
    let pinned = set(Some(RegionPriority::Pinned))?;
    // Another command may have pinned a VM since the check. Of two that did so at
    // once, the later one sees the other here.
    if let Err(err) = within_limit(control, meta, region) {
        set(Some(pinned.previous))?;
        return Err(err);
    }
    Ok(pinned)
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

/// How a saved machine stands now, given the region held.json has for it.
fn look(control: &dyn VirtaxControl, region: String) -> Result<PinState> {
    Ok(match priority_of(control, &region)? {
        None => PinState::NotHere,
        Some(RegionPriority::Pinned) => PinState::Pinned { region },
        Some(_) => PinState::NotPinned { region },
    })
}

type Open<'a> = dyn FnMut() -> Result<Box<dyn VirtaxControl>> + 'a;

/// The control device is opened only when a saved machine is on this host, and
/// closed again after: an open one would keep the module from being replaced.
fn for_each_saved(
    open: &mut Open<'_>,
    meta: &HeldMetadata,
    saved: &Saved,
    state_of: impl Fn(&dyn VirtaxControl, String, PinOptions) -> Result<PinState>,
) -> Vec<SavedPin> {
    let mut control = None;
    let mut ask = |machine: &str, options: PinOptions| {
        let Some(region) = locate(machine, meta)? else {
            return Ok(PinState::NotHere);
        };
        let control = match &control {
            Some(control) => control,
            None => control.insert(open()?),
        };
        state_of(control.as_ref(), region, options)
    };
    saved
        .iter()
        .map(|(machine, options)| SavedPin {
            machine_id: machine.clone(),
            state: ask(machine, *options).unwrap_or_else(|err: anyhow::Error| PinState::Failed {
                reason: explain(&err),
            }),
        })
        .collect()
}

/// How every saved machine stands, with nothing changed.
pub fn saved_pins(open: &mut Open<'_>, meta: &HeldMetadata, saved: &Saved) -> Vec<SavedPin> {
    for_each_saved(open, meta, saved, |control, region, _| {
        look(control, region)
    })
}

/// Pins every saved machine that is on this host without its pin. The store stays
/// locked meanwhile, so that a pin taken back is not set again by a pass that had
/// read it before.
pub fn repin(open: &mut Open<'_>, meta: &HeldMetadata, store: &PinStore) -> Result<Vec<SavedPin>> {
    store.during(|saved| {
        for_each_saved(open, meta, saved, |control, region, options| {
            let state = look(control, region)?;
            let PinState::NotPinned { region } = state else {
                return Ok(state);
            };
            pin(control, meta, &region, options)?;
            Ok(PinState::Pinned { region })
        })
    })
}

/// What a pass of `repin_until_stopped` found, or why there was none.
pub type Pass = Result<Vec<SavedPin>, String>;

/// Repins every `interval` until `running` is cleared, and reports a pass when
/// it ends otherwise than the one before.
///
/// `held` and the store are read anew each time, so that a machine saved or
/// started meanwhile is found. A file that cannot be read now may be read later.
pub fn repin_until_stopped(
    open: &mut Open<'_>,
    held: &mut dyn FnMut() -> Result<HeldMetadata>,
    store: &PinStore,
    interval: Duration,
    running: &AtomicBool,
    report: &mut dyn FnMut(&Pass) -> Result<()>,
) -> Result<()> {
    let mut before = None;
    while running.load(Ordering::SeqCst) {
        let pass: Pass = held()
            .and_then(|meta| repin(open, &meta, store))
            .map_err(|err| explain(&err));
        if before.as_ref() != Some(&pass) {
            report(&pass)?;
            before = Some(pass);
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

    const WITHIN: PinOptions = PinOptions { over_limit: false };
    const OVER: PinOptions = PinOptions { over_limit: true };

    fn saved(machines: &[&str]) -> Saved {
        let entry = |machine: &&str| (machine.to_string(), WITHIN);
        machines.iter().map(entry).collect()
    }

    /// A store in a directory of its own, which goes away with it.
    struct TestStore(PinStore);

    impl std::ops::Deref for TestStore {
        type Target = PinStore;
        fn deref(&self) -> &PinStore {
            &self.0
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.path.parent().unwrap());
        }
    }

    fn store(name: &str) -> TestStore {
        let dir = std::env::temp_dir().join(format!("awayctl-pins-{name}-{}", std::process::id()));
        TestStore(PinStore::new(&dir.join("pins.json")))
    }

    fn states(pins: Vec<SavedPin>) -> Vec<PinState> {
        pins.into_iter().map(|pin| pin.state).collect()
    }

    #[test]
    fn the_store_keeps_what_was_added_and_forgets_what_was_removed() {
        let store = store("round-trip");
        assert!(store.load().unwrap().is_empty());
        store.add("mch_b", WITHIN).unwrap();
        store.add("mch_a", OVER).unwrap();
        store.add("mch_a", WITHIN).unwrap();
        assert_eq!(store.load().unwrap(), saved(&["mch_a", "mch_b"]));
        assert!(store.remove("mch_b").unwrap());
        assert!(!store.remove("mch_b").unwrap());
        assert_eq!(store.load().unwrap(), saved(&["mch_a"]));
    }

    #[test]
    fn a_broken_store_is_an_error_and_is_left_as_it_is() {
        let store = store("broken");
        store.add("mch_a", WITHIN).unwrap();
        fs::write(&store.path, "{\"machines\": [\"mch_a\"").unwrap();
        assert!(store.load().is_err());
        assert!(store.add("mch_b", WITHIN).is_err());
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
                scope.spawn(move || store.add(&format!("mch_{n}"), WITHIN).unwrap());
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
        assert_eq!(
            over_limit(&control, &HeldMetadata::default(), "a").unwrap(),
            None
        );
        control
            .region_priority("a", Some(RegionPriority::Pinned))
            .unwrap();
        assert_eq!(
            over_limit(&control, &HeldMetadata::default(), "b").unwrap(),
            None
        );
        assert_eq!(
            over_limit(&control, &HeldMetadata::default(), "c").unwrap(),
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
        assert_eq!(
            over_limit(&control, &HeldMetadata::default(), "b").unwrap(),
            None
        );
        let control = host(None, &[("a", 800 * GIB)]);
        assert_eq!(
            over_limit(&control, &HeldMetadata::default(), "a").unwrap(),
            None
        );
    }

    #[test]
    fn the_layers_of_a_saved_point_count_once_for_all_who_share_them() {
        let mut control = host(
            Some(10 * GIB),
            &[("a", 2 * GIB), ("b", 3 * GIB), ("c", 2 * GIB)],
        );
        let point = awayctl_sys::LayerHolds {
            layer: "point".to_string(),
            runs: Vec::new(),
            total_bytes: 4 * GIB,
        };
        control.holds.insert("point".to_string(), point);
        let meta = parse_held_json(
            r#"{"mch_a": {"regions": [{"name": "a", "under": ["point"]}]},
                "mch_b": {"regions": [{"name": "b", "under": ["point"]}]}}"#,
            "held.json",
        )
        .unwrap();
        pin(&control, &meta, "a", WITHIN).unwrap();
        // 2 + 4 of the point, and then 3: exactly the 9 GiB there are.
        assert_eq!(over_limit(&control, &meta, "b").unwrap(), None);
        pin(&control, &meta, "b", WITHIN).unwrap();
        let over = over_limit(&control, &meta, "c").unwrap().unwrap();
        assert_eq!((over.asked_bytes, over.pinned_bytes), (2 * GIB, 9 * GIB));
    }

    #[test]
    fn a_saved_machine_is_pinned_again_on_the_region_it_came_back_with() {
        let control = host(Some(10 * GIB), &[("region-2", GIB), ("region-9", GIB)]);
        let meta = held(&[("mch_a", "region-2"), ("mch_other", "region-9")]);
        let mut open = || Ok(Box::new(control.clone()) as Box<dyn VirtaxControl>);

        let store = store("came-back");
        store.add("mch_a", WITHIN).unwrap();
        store.add("mch_stopped", WITHIN).unwrap();
        let wanted = store.load().unwrap();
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

        assert_eq!(
            states(repin(&mut open, &meta, &store).unwrap()),
            [PinState::Pinned { region }, PinState::NotHere]
        );
        let tier = |name: &str| priority_of(&control, name).unwrap();
        assert_eq!(tier("region-2"), Some(RegionPriority::Pinned));
        assert_eq!(tier("region-9"), Some(RegionPriority::Normal));
    }

    #[test]
    fn pin_refuses_what_is_over_the_limit_until_told_otherwise() {
        let control = host(Some(GIB), &[("a", GIB)]);
        let refused = pin(&control, &HeldMetadata::default(), "a", WITHIN)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("--over-limit"), "{refused}");
        assert_eq!(
            priority_of(&control, "a").unwrap(),
            Some(RegionPriority::Normal)
        );
        assert_eq!(
            pin(&control, &HeldMetadata::default(), "a", OVER)
                .unwrap()
                .priority,
            RegionPriority::Pinned
        );
        // Pinned already, it can be asked for again.
        assert!(pin(&control, &HeldMetadata::default(), "a", WITHIN).is_ok());
    }

    #[test]
    fn repin_keeps_to_the_limit() {
        let control = host(Some(GIB), &[("region-1", GIB)]);
        let meta = held(&[("mch_a", "region-1")]);
        let mut open = || Ok(Box::new(control.clone()) as Box<dyn VirtaxControl>);
        let store = store("limit");
        store.add("mch_a", WITHIN).unwrap();
        let pins = states(repin(&mut open, &meta, &store).unwrap());
        assert!(
            matches!(&pins[..], [PinState::Failed { reason }] if reason.contains("of keep")),
            "{pins:?}"
        );
        // Unless it was saved with leave to go over it.
        store.add("mch_a", OVER).unwrap();
        let region = "region-1".to_string();
        assert_eq!(
            states(repin(&mut open, &meta, &store).unwrap()),
            [PinState::Pinned { region }]
        );
    }

    #[test]
    fn a_host_without_saved_machines_never_opens_the_device() {
        let mut open = || -> Result<Box<dyn VirtaxControl>> { panic!("opened") };
        let meta = held(&[("mch_other", "region-9")]);
        let store = store("never-opens");
        store.add("mch_a", WITHIN).unwrap();
        assert_eq!(
            states(repin(&mut open, &meta, &store).unwrap()),
            [PinState::NotHere]
        );
    }

    #[test]
    fn repin_waits_out_a_module_that_is_missing_and_reports_only_changes() {
        let store = store("watch");
        store.add("mch_a", WITHIN).unwrap();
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
            &mut || Ok(held(&[("mch_a", "region-1")])),
            &store,
            Duration::from_millis(1),
            &running,
            &mut |pins| {
                reports.push(states(pins.clone().unwrap()));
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
