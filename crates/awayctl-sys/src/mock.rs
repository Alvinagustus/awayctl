use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use crate::{
    encode_name, AwayStats, HostHeld, LayerHolds, ListedRegion, PriorityResult, PutAwayResult,
    RegionPriority, RegionsSnapshot, SysError, VirtaxControl, NO_LIMIT,
};

/// Offline test double implementing `VirtaxControl`.
#[derive(Clone, Debug, Default)]
pub struct MockControl {
    pub held: HostHeld,
    pub regions: Vec<ListedRegion>,
    pub kernel_total: Option<u64>,
    pub duplicates_dropped: usize,
    pub holds: BTreeMap<String, LayerHolds>,
    pub put_away_calls: RefCell<Vec<(String, Option<u64>)>>,
    pub put_away_latency_us: u64,
    /// When `None`, `away_stats()` returns `SysError::Unsupported` to simulate stock ABI v2.
    pub away_stats: Option<AwayStats>,
    /// Live region priorities for offline tests; defaults to `RegionPriority::Normal` for known regions.
    /// Clones of a mock share them, as two handles on one device do.
    pub region_priorities: Rc<RefCell<BTreeMap<String, RegionPriority>>>,
    /// When `true`, `region_priority()` returns `SysError::Unsupported` to simulate stock ABI v2.
    pub priority_unsupported: bool,
}

impl MockControl {
    pub fn with_put_away_calls(&self) -> Vec<(String, Option<u64>)> {
        self.put_away_calls.borrow().clone()
    }
}

impl VirtaxControl for MockControl {
    fn held(&self) -> Result<HostHeld, SysError> {
        Ok(self.held)
    }

    fn regions(&self) -> Result<RegionsSnapshot, SysError> {
        Ok(RegionsSnapshot {
            kernel_total: self.kernel_total.unwrap_or(self.regions.len() as u64),
            entries: self.regions.clone(),
            duplicates_dropped: self.duplicates_dropped,
        })
    }

    fn holds(&self, layer: &str) -> Result<LayerHolds, SysError> {
        if let Some(found) = self.holds.get(layer) {
            return Ok(found.clone());
        }
        Ok(LayerHolds {
            layer: layer.to_string(),
            runs: Vec::new(),
            total_bytes: 0,
        })
    }

    fn put_away(
        &self,
        backing_file: &str,
        keep_bytes: Option<u64>,
    ) -> Result<PutAwayResult, SysError> {
        let normalized = keep_bytes.filter(|&k| k != NO_LIMIT);
        self.put_away_calls
            .borrow_mut()
            .push((backing_file.to_string(), normalized));
        Ok(PutAwayResult {
            keeping_bytes: normalized,
            room_bytes: self.held.room,
            latency_us: self.put_away_latency_us,
        })
    }

    fn region_priority(
        &self,
        region: &str,
        priority: Option<RegionPriority>,
    ) -> Result<PriorityResult, SysError> {
        let _ = encode_name(region)?;
        if self.priority_unsupported {
            return Err(SysError::Unsupported {
                op: "REGION_PRIORITY",
            });
        }
        let mut map = self.region_priorities.borrow_mut();
        let known = map.contains_key(region) || self.regions.iter().any(|r| r.region == region);
        if !known {
            return Err(SysError::KernelFailure {
                op: "REGION_PRIORITY",
                code: 2,
            });
        }
        let previous = map.get(region).copied().unwrap_or(RegionPriority::Normal);
        let effective = match priority {
            Some(next) => {
                map.insert(region.to_string(), next);
                next
            }
            None => previous,
        };
        Ok(PriorityResult {
            region: region.to_string(),
            priority: effective,
            previous,
            queried: priority.is_none(),
        })
    }

    fn away_stats(&self) -> Result<AwayStats, SysError> {
        self.away_stats
            .ok_or(SysError::Unsupported { op: "AWAY_STATS" })
    }
}
