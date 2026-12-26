pub mod abi;
pub mod error;

pub use abi::{
    AbiHeld, AbiHolds, AbiListed, AbiPages, AbiPutAway, AbiRegions, ABI_VERSION_PATH,
    CONTROL_DEVICE_PATH, IOCTL_HELD, IOCTL_HOLDS, IOCTL_PUT_AWAY, IOCTL_REGIONS, MIN_ABI_VERSION,
    MOST_LAYERS, NAME_LEN, NO_LIMIT, PAGE_SIZE, PATH_LEN,
};
pub use error::SysError;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

const REGIONS_PAGE_CAPACITY: usize = 4096;
const REGIONS_MAX_PAGES: usize = 256;
const HOLDS_INITIAL_CAPACITY: usize = 4096;
const HOLDS_MAX_CAPACITY: usize = 1_048_576;
const HOLDS_MAX_ATTEMPTS: usize = 8;

/// Node-wide snapshot from `IOCTL_HELD`. All memory fields are in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHeld {
    pub in_memory: u64,
    pub put_away: u64,
    pub room: u64,
    pub layers: u64,
    pub regions: u64,
}

impl From<AbiHeld> for HostHeld {
    fn from(raw: AbiHeld) -> Self {
        Self {
            in_memory: raw.in_memory,
            put_away: raw.put_away,
            room: raw.room,
            layers: raw.layers,
            regions: raw.regions,
        }
    }
}

/// Decoded region entry from `IOCTL_REGIONS`. All size fields are converted to bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedRegion {
    pub region: String,
    pub own: String,
    pub memory: String,
    pub size_bytes: u64,
    pub held_bytes: u64,
    pub away_bytes: u64,
    pub taken: bool,
    pub mapped: bool,
}

impl From<&AbiListed> for ListedRegion {
    fn from(raw: &AbiListed) -> Self {
        Self {
            region: abi::decode_cstr(&raw.region),
            own: abi::decode_cstr(&raw.own),
            memory: abi::decode_cstr(&raw.memory),
            size_bytes: raw.size,
            held_bytes: raw.held.saturating_mul(PAGE_SIZE),
            away_bytes: raw.away.saturating_mul(PAGE_SIZE),
            taken: raw.taken != 0,
            mapped: raw.mapped != 0,
        }
    }
}

/// Deduplicated result of paginating `IOCTL_REGIONS`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionsSnapshot {
    pub entries: Vec<ListedRegion>,
    pub kernel_total: u64,
    pub duplicates_dropped: usize,
}

/// A contiguous physical page run reported by `IOCTL_HOLDS`. `size_bytes` is in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRun {
    pub from: u64,
    pub size_bytes: u64,
}

impl From<AbiPages> for PageRun {
    fn from(raw: AbiPages) -> Self {
        Self {
            from: raw.from,
            size_bytes: raw.size,
        }
    }
}

/// Result of querying `IOCTL_HOLDS` for a single layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerHolds {
    pub layer: String,
    pub runs: Vec<PageRun>,
    pub total_bytes: u64,
}

/// Result of `IOCTL_PUT_AWAY`. `keeping_bytes` is `None` when kernel reports `NO_LIMIT` (`u64::MAX`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutAwayResult {
    pub keeping_bytes: Option<u64>,
    pub room_bytes: u64,
    pub latency_us: u64,
}

/// Abstraction over `/dev/virtax-control` so domain logic is testable offline.
pub trait VirtaxControl {
    fn held(&self) -> Result<HostHeld, SysError>;
    fn regions(&self) -> Result<RegionsSnapshot, SysError>;
    fn holds(&self, layer: &str) -> Result<LayerHolds, SysError>;
    fn put_away(
        &self,
        backing_file: &str,
        keep_bytes: Option<u64>,
    ) -> Result<PutAwayResult, SysError>;
}

/// Read and verify `/sys/module/virtax_host/parameters/abi >= 2`.
pub fn check_abi_version(path: &str) -> Result<u32, SysError> {
    let raw = fs::read_to_string(path).map_err(|source| SysError::AbiRead {
        path: path.to_string(),
        source,
    })?;
    let trimmed = raw.trim();
    let version = trimmed.parse::<u32>().map_err(|_| SysError::AbiParse {
        path: path.to_string(),
        raw: trimmed.to_string(),
    })?;
    if version < MIN_ABI_VERSION {
        return Err(SysError::AbiUnsupported {
            found: version,
            required: MIN_ABI_VERSION,
        });
    }
    Ok(version)
}

/// Deduplicate paginated region snapshots by region name, keeping the latest seen entry.
pub fn deduplicate_regions(pages: Vec<Vec<ListedRegion>>, kernel_total: u64) -> RegionsSnapshot {
    let mut map: BTreeMap<String, ListedRegion> = BTreeMap::new();
    let mut duplicates_dropped = 0usize;
    for page in pages {
        for entry in page {
            if map.insert(entry.region.clone(), entry).is_some() {
                duplicates_dropped += 1;
            }
        }
    }
    RegionsSnapshot {
        entries: map.into_values().collect(),
        kernel_total,
        duplicates_dropped,
    }
}

fn encode_name(name: &str) -> Result<[u8; NAME_LEN], SysError> {
    if name.is_empty() {
        return Err(SysError::InvalidName {
            name: name.to_string(),
            reason: "name must not be empty",
        });
    }
    if name.len() >= NAME_LEN {
        return Err(SysError::InvalidName {
            name: name.to_string(),
            reason: "name exceeds 63 bytes",
        });
    }
    if name.as_bytes().contains(&0) {
        return Err(SysError::InvalidName {
            name: name.to_string(),
            reason: "name contains NUL byte",
        });
    }
    let mut out = [0u8; NAME_LEN];
    out[..name.len()].copy_from_slice(name.as_bytes());
    Ok(out)
}

fn encode_path(path: &str) -> Result<[u8; PATH_LEN], SysError> {
    if path.len() >= PATH_LEN {
        return Err(SysError::PathTooLong {
            len: path.len(),
            max: PATH_LEN - 1,
        });
    }
    if path.as_bytes().contains(&0) {
        return Err(SysError::InvalidName {
            name: path.to_string(),
            reason: "path contains NUL byte",
        });
    }
    let mut out = [0u8; PATH_LEN];
    out[..path.len()].copy_from_slice(path.as_bytes());
    Ok(out)
}

/// Live handle to `/dev/virtax-control` (ABI v2).
pub struct DeviceControl {
    file: File,
    abi_version: u32,
}

impl DeviceControl {
    /// Validate ABI version >= 2 and open `/dev/virtax-control`.
    pub fn open_default() -> Result<Self, SysError> {
        Self::open_paths(ABI_VERSION_PATH, CONTROL_DEVICE_PATH)
    }

    pub fn open_paths(abi_path: &str, device_path: &str) -> Result<Self, SysError> {
        let abi_version = check_abi_version(abi_path)?;
        let file = File::options()
            .read(true)
            .write(true)
            .open(Path::new(device_path))
            .map_err(|source| {
                if source.kind() == ErrorKind::PermissionDenied {
                    SysError::PermissionDenied {
                        path: device_path.to_string(),
                    }
                } else {
                    SysError::OpenDevice {
                        path: device_path.to_string(),
                        source,
                    }
                }
            })?;
        Ok(Self { file, abi_version })
    }

    pub fn abi_version(&self) -> u32 {
        self.abi_version
    }

    #[cfg(target_os = "linux")]
    fn issue_ioctl<T>(
        &self,
        op: &'static str,
        req: libc::Ioctl,
        arg: &mut T,
    ) -> Result<(), SysError> {
        let ret = unsafe { libc::ioctl(self.file.as_raw_fd(), req, arg as *mut T) };
        if ret < 0 {
            return Err(SysError::Ioctl {
                op,
                source: io::Error::last_os_error(),
            });
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn issue_ioctl<T>(
        &self,
        op: &'static str,
        _req: libc::Ioctl,
        _arg: &mut T,
    ) -> Result<(), SysError> {
        Err(SysError::Ioctl {
            op,
            source: io::Error::new(ErrorKind::Unsupported, "virtax ioctls require Linux"),
        })
    }
}

fn is_enospc(err: &SysError) -> bool {
    matches!(
        err,
        SysError::Ioctl { op: "HOLDS", source } if source.raw_os_error() == Some(libc::ENOSPC)
    )
}

fn next_holds_capacity(
    layer: &str,
    capacity: usize,
    count_u64: u64,
    attempt: usize,
) -> Result<usize, SysError> {
    if count_u64 > HOLDS_MAX_CAPACITY as u64 {
        return Err(SysError::HoldsBufferExhausted {
            layer: layer.to_string(),
            attempts: attempt + 1,
            needed: count_u64,
        });
    }
    let grown = if count_u64 > capacity as u64 {
        count_u64 as usize
    } else {
        capacity.saturating_mul(4).min(HOLDS_MAX_CAPACITY)
    };
    if grown <= capacity {
        return Err(SysError::HoldsBufferExhausted {
            layer: layer.to_string(),
            attempts: attempt + 1,
            needed: count_u64.max(capacity as u64 + 1),
        });
    }
    Ok(grown)
}

fn holds_with_retry<F>(layer: &str, mut fetch: F) -> Result<LayerHolds, SysError>
where
    F: FnMut(&mut [AbiPages]) -> Result<(u64, u32, bool), SysError>,
{
    let mut capacity = HOLDS_INITIAL_CAPACITY;

    for attempt in 0..HOLDS_MAX_ATTEMPTS {
        let mut buf = vec![AbiPages::default(); capacity];
        let (count_u64, failure, enospc) = fetch(&mut buf)?;

        if enospc {
            // virtax_host.ko copies exact run count into `req.count` on -ENOSPC (c/control.c:116).
            capacity = next_holds_capacity(layer, capacity, count_u64, attempt)?;
            continue;
        }

        if failure != 0 {
            return Err(SysError::KernelFailure {
                op: "HOLDS",
                code: failure,
            });
        }

        if count_u64 > buf.len() as u64 {
            capacity = next_holds_capacity(layer, capacity, count_u64, attempt)?;
            continue;
        }

        let count = count_u64 as usize;
        let runs: Vec<PageRun> = buf[..count].iter().copied().map(PageRun::from).collect();
        let total_bytes = runs
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.size_bytes));
        return Ok(LayerHolds {
            layer: layer.to_string(),
            runs,
            total_bytes,
        });
    }

    Err(SysError::HoldsBufferExhausted {
        layer: layer.to_string(),
        attempts: HOLDS_MAX_ATTEMPTS,
        needed: capacity as u64,
    })
}

impl VirtaxControl for DeviceControl {
    fn held(&self) -> Result<HostHeld, SysError> {
        let mut req = AbiHeld::default();
        self.issue_ioctl("HELD", IOCTL_HELD, &mut req)?;
        Ok(req.into())
    }

    fn regions(&self) -> Result<RegionsSnapshot, SysError> {
        let mut buf = vec![AbiListed::default(); REGIONS_PAGE_CAPACITY];
        let mut pages = Vec::new();
        let mut from = 0u64;
        let mut kernel_total = 0u64;
        let mut completed = false;

        for _page_idx in 0..REGIONS_MAX_PAGES {
            let mut req = AbiRegions {
                entries: buf.as_mut_ptr() as u64,
                capacity: buf.len() as u64,
                from,
                count: 0,
                total: 0,
            };
            self.issue_ioctl("REGIONS", IOCTL_REGIONS, &mut req)?;
            kernel_total = req.total;

            let returned = (req.count as usize).min(buf.len());
            if returned == 0 {
                completed = true;
                break;
            }
            let page_entries: Vec<ListedRegion> =
                buf[..returned].iter().map(ListedRegion::from).collect();
            pages.push(page_entries);

            from = from.saturating_add(returned as u64);
            if from >= kernel_total {
                completed = true;
                break;
            }
        }

        if !completed {
            return Err(SysError::RegionsLimitExceeded {
                pages: REGIONS_MAX_PAGES,
            });
        }

        Ok(deduplicate_regions(pages, kernel_total))
    }

    fn holds(&self, layer: &str) -> Result<LayerHolds, SysError> {
        let encoded_layer = encode_name(layer)?;
        holds_with_retry(layer, |buf| {
            let mut req = AbiHolds {
                layer: encoded_layer,
                runs: buf.as_mut_ptr() as u64,
                capacity: buf.len() as u64,
                count: 0,
                failure: 0,
                reserved: 0,
            };
            match self.issue_ioctl("HOLDS", IOCTL_HOLDS, &mut req) {
                Ok(()) => Ok((req.count, req.failure, false)),
                Err(err) if is_enospc(&err) => Ok((req.count, req.failure, true)),
                Err(err) => Err(err),
            }
        })
    }

    fn put_away(
        &self,
        backing_file: &str,
        keep_bytes: Option<u64>,
    ) -> Result<PutAwayResult, SysError> {
        let into = encode_path(backing_file)?;
        let mut req = AbiPutAway {
            into,
            keep: keep_bytes.unwrap_or(NO_LIMIT),
            keeping: 0,
            room: 0,
            failure: 0,
            reserved: 0,
        };
        let started = Instant::now();
        self.issue_ioctl("PUT_AWAY", IOCTL_PUT_AWAY, &mut req)?;
        let latency_us = started.elapsed().as_micros() as u64;

        if req.failure != 0 {
            return Err(SysError::KernelFailure {
                op: "PUT_AWAY",
                code: req.failure,
            });
        }

        Ok(PutAwayResult {
            keeping_bytes: (req.keeping != NO_LIMIT).then_some(req.keeping),
            room_bytes: req.room,
            latency_us,
        })
    }
}

/// Offline test double implementing `VirtaxControl`.
#[derive(Clone, Debug, Default)]
pub struct MockControl {
    pub held: HostHeld,
    pub regions: Vec<ListedRegion>,
    pub kernel_total: Option<u64>,
    pub duplicates_dropped: usize,
    pub holds: BTreeMap<String, LayerHolds>,
    pub put_away_calls: std::cell::RefCell<Vec<(String, Option<u64>)>>,
    pub put_away_latency_us: u64,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn abi_struct_sizes_match_kernel() {
        assert_eq!(size_of::<AbiPages>(), 16);
        assert_eq!(size_of::<AbiHolds>(), 96);
        assert_eq!(size_of::<AbiPutAway>(), 4128);
        assert_eq!(size_of::<AbiHeld>(), 40);
        assert_eq!(size_of::<AbiRegions>(), 40);
        assert_eq!(size_of::<AbiListed>(), 224);
    }

    #[test]
    fn ioctl_constants_match_abi_v2() {
        assert_eq!(IOCTL_HOLDS, 0xC060_7808);
        assert_eq!(IOCTL_PUT_AWAY, 0xD020_780B);
        assert_eq!(IOCTL_HELD, 0xC028_780C);
        assert_eq!(IOCTL_REGIONS, 0xC028_7810);
    }

    #[test]
    fn listed_region_converts_pages_to_bytes() {
        let mut raw = AbiListed::default();
        raw.region[..4].copy_from_slice(b"reg1");
        raw.own[..4].copy_from_slice(b"lay1");
        raw.memory[..4].copy_from_slice(b"mem1");
        raw.size = 1024 * 1024;
        raw.held = 10;
        raw.away = 3;
        raw.taken = 1;
        raw.mapped = 0;

        let converted = ListedRegion::from(&raw);
        assert_eq!(converted.region, "reg1");
        assert_eq!(converted.own, "lay1");
        assert_eq!(converted.memory, "mem1");
        assert_eq!(converted.size_bytes, 1024 * 1024);
        assert_eq!(converted.held_bytes, 10 * PAGE_SIZE);
        assert_eq!(converted.away_bytes, 3 * PAGE_SIZE);
        assert!(converted.taken);
        assert!(!converted.mapped);
    }

    #[test]
    fn pagination_deduplicates_regions_by_name() {
        let r1 = ListedRegion {
            region: "r-a".into(),
            own: "l-1".into(),
            memory: "m-1".into(),
            size_bytes: 4096,
            held_bytes: 4096,
            away_bytes: 0,
            taken: true,
            mapped: true,
        };
        let mut r1_updated = r1.clone();
        r1_updated.held_bytes = 8192;
        let r2 = ListedRegion {
            region: "r-b".into(),
            own: "l-2".into(),
            memory: "m-2".into(),
            size_bytes: 4096,
            held_bytes: 4096,
            away_bytes: 4096,
            taken: true,
            mapped: true,
        };

        let snap = deduplicate_regions(vec![vec![r1], vec![r1_updated, r2]], 2);
        assert_eq!(snap.entries.len(), 2);
        assert_eq!(snap.duplicates_dropped, 1);
        assert_eq!(snap.kernel_total, 2);
        assert_eq!(snap.entries[0].region, "r-a");
        assert_eq!(snap.entries[0].held_bytes, 8192);
        assert_eq!(snap.entries[1].region, "r-b");
    }

    #[test]
    fn encode_name_and_path_reject_invalid_inputs() {
        assert!(encode_name("").is_err());
        assert!(encode_name(&"a".repeat(NAME_LEN)).is_err());
        assert!(encode_name("bad\0name").is_err());
        assert!(encode_path(&"p".repeat(PATH_LEN)).is_err());
        assert!(encode_path("/tmp/bad\0file").is_err());
        assert!(encode_path("").is_ok());
    }

    #[test]
    fn forbidden_dirty_tracking_ioctl_is_absent_from_crate() {
        let forbidden_name = concat!("WRIT", "TEN");
        let forbidden_hex = concat!("78", "06");
        let files = [
            ("abi.rs", include_str!("abi.rs")),
            ("error.rs", include_str!("error.rs")),
            ("lib.rs", include_str!("lib.rs")),
        ];
        for (name, src) in files {
            assert!(
                !src.contains(forbidden_name),
                "forbidden symbol {forbidden_name} found in {name}"
            );
            assert!(
                !src.to_ascii_lowercase().contains(forbidden_hex),
                "forbidden ioctl code found in {name}"
            );
        }
    }

    #[test]
    fn check_abi_version_validates_threshold() {
        let dir = std::env::temp_dir();
        let ok_path = dir.join("awayctl_abi_ok_test");
        let old_path = dir.join("awayctl_abi_old_test");
        fs::write(&ok_path, "2\n").unwrap();
        fs::write(&old_path, "1\n").unwrap();

        assert_eq!(check_abi_version(ok_path.to_str().unwrap()).unwrap(), 2);
        assert!(matches!(
            check_abi_version(old_path.to_str().unwrap()),
            Err(SysError::AbiUnsupported {
                found: 1,
                required: 2
            })
        ));

        let _ = fs::remove_file(ok_path);
        let _ = fs::remove_file(old_path);
    }

    #[test]
    fn holds_with_retry_resizes_directly_from_enospc_count_and_falls_back() {
        // Direct 1x resize using kernel-returned req.count on -ENOSPC.
        let mut capacities = Vec::new();
        let res = holds_with_retry("lay-exact", |buf| {
            capacities.push(buf.len());
            if capacities.len() == 1 {
                return Ok((12_345, 0, true));
            }
            buf[0] = AbiPages {
                from: 0,
                size: 8192,
            };
            buf[1] = AbiPages {
                from: 16384,
                size: 4096,
            };
            Ok((2, 0, false))
        })
        .unwrap();

        assert_eq!(capacities, vec![4096, 12_345]);
        assert_eq!(res.runs.len(), 2);
        assert_eq!(res.total_bytes, 12288);

        // Fallback 4x growth if -ENOSPC reports count <= capacity.
        let mut fallback_caps = Vec::new();
        let res2 = holds_with_retry("lay-fallback", |buf| {
            fallback_caps.push(buf.len());
            if fallback_caps.len() == 1 {
                return Ok((0, 0, true));
            }
            buf[0] = AbiPages {
                from: 4096,
                size: 4096,
            };
            Ok((1, 0, false))
        })
        .unwrap();

        assert_eq!(fallback_caps, vec![4096, 16384]);
        assert_eq!(res2.total_bytes, 4096);

        // Immediately bail on attempt 1 when kernel reports count > HOLDS_MAX_CAPACITY.
        let mut oversized_calls = 0usize;
        let err = holds_with_retry("lay-huge", |_buf| {
            oversized_calls += 1;
            Ok((HOLDS_MAX_CAPACITY as u64 + 1, 0, true))
        })
        .unwrap_err();
        assert_eq!(oversized_calls, 1);
        assert!(matches!(
            err,
            SysError::HoldsBufferExhausted {
                attempts: 1,
                needed,
                ..
            } if needed == HOLDS_MAX_CAPACITY as u64 + 1
        ));
    }
}
