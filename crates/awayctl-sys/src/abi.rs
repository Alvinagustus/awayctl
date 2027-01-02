//! Exact `/dev/virtax-control` ABI v2 layouts verified against
//! `/usr/src/virtax-host-0.1.21/host.c`.

use std::mem::{offset_of, size_of};

pub const PAGE_SIZE: u64 = 4096;
/// The smallest `keep` a host can run machines under. An instruction that reads
/// one page and writes another needs both in memory at once; with a ceiling
/// below two pages each evicts the other and the vCPU never finishes it.
pub const MIN_KEEP: u64 = 2 * PAGE_SIZE;
pub const NO_LIMIT: u64 = u64::MAX;
pub const MOST_LAYERS: usize = 64;
pub const NAME_LEN: usize = 64;
pub const PATH_LEN: usize = 4096;
pub const MIN_ABI_VERSION: u32 = 2;

/// Failure codes of the module for what it does not have.
pub const NO_SUCH_LAYER: u32 = 1;
pub const NO_SUCH_REGION: u32 = 2;
pub const NO_SUCH_MEMORY: u32 = 5;

pub const PRIORITY_BULK: u32 = 0;
pub const PRIORITY_NORMAL: u32 = 1;
pub const PRIORITY_HIGH: u32 = 2;
pub const PRIORITY_PINNED: u32 = 3;
pub const PRIORITY_QUERY: u32 = u32::MAX;

pub const FEATURE_TIERED_EVICTION: u32 = 1 << 0;
pub const FEATURE_AWAY_STATS: u32 = 1 << 1;

pub const ABI_VERSION_PATH: &str = "/sys/module/virtax_host/parameters/abi";
pub const CONTROL_DEVICE_PATH: &str = "/dev/virtax-control";
pub const MEMORY_DEVICE_PATH: &str = "/dev/virtax-memory";

pub const IOCTL_HOLDS: libc::Ioctl = 0xC060_7808;
pub const IOCTL_PUT_AWAY: libc::Ioctl = 0xD020_780B;
pub const IOCTL_HELD: libc::Ioctl = 0xC028_780C;
pub const IOCTL_REGIONS: libc::Ioctl = 0xC028_7810;
pub const IOCTL_REGION_PRIORITY: libc::Ioctl = 0xC050_7811;
pub const IOCTL_AWAY_STATS: libc::Ioctl = 0xC068_7812;
/// `TAKE` on `/dev/virtax-memory`, which numbers its ioctls apart from the control device.
pub const IOCTL_TAKE: libc::Ioctl = 0xC050_7801;
/// Takes a memory without sealing it against the worker's writes.
pub const TAKE_OPEN: u32 = 1;

/// Physical page run returned by `IOCTL_HOLDS`. `size` is in bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AbiPages {
    pub from: u64,
    pub size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AbiHolds {
    pub layer: [u8; NAME_LEN],
    pub runs: u64,
    pub capacity: u64,
    pub count: u64,
    pub failure: u32,
    pub reserved: u32,
}

impl Default for AbiHolds {
    fn default() -> Self {
        Self {
            layer: [0u8; NAME_LEN],
            runs: 0,
            capacity: 0,
            count: 0,
            failure: 0,
            reserved: 0,
        }
    }
}

/// Request and response for `IOCTL_PUT_AWAY`. All size fields are in bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AbiPutAway {
    pub into: [u8; PATH_LEN],
    pub keep: u64,
    pub keeping: u64,
    pub room: u64,
    pub failure: u32,
    pub reserved: u32,
}

impl Default for AbiPutAway {
    fn default() -> Self {
        Self {
            into: [0u8; PATH_LEN],
            keep: 0,
            keeping: 0,
            room: 0,
            failure: 0,
            reserved: 0,
        }
    }
}

/// Response for `IOCTL_HELD`. `in_memory`, `put_away`, and `room` are in bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AbiHeld {
    pub in_memory: u64,
    pub put_away: u64,
    pub room: u64,
    pub layers: u64,
    pub regions: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AbiRegions {
    pub entries: u64,
    pub capacity: u64,
    pub from: u64,
    pub count: u64,
    pub total: u64,
}

/// Entry populated by `IOCTL_REGIONS`.
/// Units: `size` is in bytes; `held` and `away` are in 4 KiB pages.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AbiListed {
    pub region: [u8; NAME_LEN],
    pub own: [u8; NAME_LEN],
    pub memory: [u8; NAME_LEN],
    pub size: u64,
    pub held: u64,
    pub away: u64,
    pub taken: u32,
    pub mapped: u32,
}

impl Default for AbiListed {
    fn default() -> Self {
        Self {
            region: [0u8; NAME_LEN],
            own: [0u8; NAME_LEN],
            memory: [0u8; NAME_LEN],
            size: 0,
            held: 0,
            away: 0,
            taken: 0,
            mapped: 0,
        }
    }
}

/// Request and response for `IOCTL_TAKE`. `size` is the memory's, in bytes, as answered.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AbiTake {
    pub memory: [u8; NAME_LEN],
    pub size: u64,
    pub failure: u32,
    pub mode: u32,
}

/// Request and response for additive `IOCTL_REGION_PRIORITY` (ioctl #17).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AbiRegionPriority {
    pub region: [u8; NAME_LEN],
    pub priority: u32,
    pub previous: u32,
    pub failure: u32,
    pub reserved: u32,
}

impl Default for AbiRegionPriority {
    fn default() -> Self {
        Self {
            region: [0u8; NAME_LEN],
            priority: PRIORITY_QUERY,
            previous: 0,
            failure: 0,
            reserved: 0,
        }
    }
}

/// Response for additive `IOCTL_AWAY_STATS` (ioctl #18).
/// Byte fields are in bytes; counter fields are monotonic event/page counts.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AbiAwayStats {
    pub keep_bytes: u64,
    pub in_memory_bytes: u64,
    pub put_away_bytes: u64,
    pub room_bytes: u64,
    pub pages_evicted: u64,
    pub pages_brought_in: u64,
    pub bring_faults: u64,
    pub evict_skips_pinned: u64,
    pub evict_passes_bulk: u64,
    pub evict_passes_normal: u64,
    pub evict_passes_high: u64,
    pub pinned_regions: u32,
    pub bulk_regions: u32,
    pub features: u32,
    pub reserved: u32,
}

const _: () = assert!(size_of::<AbiPages>() == 16);
const _: () = assert!(size_of::<AbiHolds>() == 96);
const _: () = assert!(size_of::<AbiPutAway>() == 4128);
const _: () = assert!(size_of::<AbiHeld>() == 40);
const _: () = assert!(size_of::<AbiRegions>() == 40);
const _: () = assert!(size_of::<AbiListed>() == 224);
const _: () = assert!(size_of::<AbiTake>() == 80);
const _: () = assert!(offset_of!(AbiTake, size) == 64);
const _: () = assert!(offset_of!(AbiTake, failure) == 72);
const _: () = assert!(offset_of!(AbiTake, mode) == 76);
const _: () = assert!(size_of::<AbiRegionPriority>() == 80);
const _: () = assert!(offset_of!(AbiRegionPriority, priority) == 64);
const _: () = assert!(offset_of!(AbiRegionPriority, previous) == 68);
const _: () = assert!(offset_of!(AbiRegionPriority, failure) == 72);
const _: () = assert!(offset_of!(AbiRegionPriority, reserved) == 76);
const _: () = assert!(size_of::<AbiAwayStats>() == 104);
const _: () = assert!(offset_of!(AbiAwayStats, pages_evicted) == 32);
const _: () = assert!(offset_of!(AbiAwayStats, pages_brought_in) == 40);
const _: () = assert!(offset_of!(AbiAwayStats, bring_faults) == 48);
const _: () = assert!(offset_of!(AbiAwayStats, evict_skips_pinned) == 56);
const _: () = assert!(offset_of!(AbiAwayStats, evict_passes_bulk) == 64);
const _: () = assert!(offset_of!(AbiAwayStats, evict_passes_normal) == 72);
const _: () = assert!(offset_of!(AbiAwayStats, evict_passes_high) == 80);
const _: () = assert!(offset_of!(AbiAwayStats, pinned_regions) == 88);
const _: () = assert!(offset_of!(AbiAwayStats, bulk_regions) == 92);
const _: () = assert!(offset_of!(AbiAwayStats, features) == 96);
const _: () = assert!(offset_of!(AbiAwayStats, reserved) == 100);

/// Decode a NUL-terminated fixed-size byte buffer as lossy UTF-8.
pub fn decode_cstr(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}
