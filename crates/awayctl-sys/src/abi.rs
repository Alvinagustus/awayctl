//! Exact `/dev/virtax-control` ABI v2 layouts verified against
//! `/usr/src/virtax-host-0.1.21/host.c`.

use std::mem::size_of;

pub const PAGE_SIZE: u64 = 4096;
pub const NO_LIMIT: u64 = u64::MAX;
pub const MOST_LAYERS: usize = 64;
pub const NAME_LEN: usize = 64;
pub const PATH_LEN: usize = 4096;
pub const MIN_ABI_VERSION: u32 = 2;

pub const ABI_VERSION_PATH: &str = "/sys/module/virtax_host/parameters/abi";
pub const CONTROL_DEVICE_PATH: &str = "/dev/virtax-control";

pub const IOCTL_HOLDS: libc::Ioctl = 0xC060_7808;
pub const IOCTL_PUT_AWAY: libc::Ioctl = 0xD020_780B;
pub const IOCTL_HELD: libc::Ioctl = 0xC028_780C;
pub const IOCTL_REGIONS: libc::Ioctl = 0xC028_7810;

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

const _: () = assert!(size_of::<AbiPages>() == 16);
const _: () = assert!(size_of::<AbiHolds>() == 96);
const _: () = assert!(size_of::<AbiPutAway>() == 4128);
const _: () = assert!(size_of::<AbiHeld>() == 40);
const _: () = assert!(size_of::<AbiRegions>() == 40);
const _: () = assert!(size_of::<AbiListed>() == 224);

/// Decode a NUL-terminated fixed-size byte buffer as lossy UTF-8.
pub fn decode_cstr(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}
