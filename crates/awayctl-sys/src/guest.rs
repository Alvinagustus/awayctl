//! A machine's memory as `/dev/virtax-memory` hands it out, mapped read-only.
//!
//! This is the device the worker's own VMM maps a machine's memory through. A
//! read through a second mapping of it faults like the machine's own reads do,
//! and a fault is what marks a page as used for the eviction clock.

use std::io;
use std::time::Duration;

use crate::{PageRun, SysError};

/// What one pass over a memory did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadThrough {
    pub read_bytes: u64,
    /// Bytes of runs the module could not serve; the pass went on without them.
    pub failed_bytes: u64,
}

/// Abstraction over `/dev/virtax-memory` so callers are testable offline.
pub trait GuestMemory {
    /// Touches every page of `runs` in the memory named `memory`, and lets go
    /// of the memory before returning.
    fn read_through(&self, memory: &str, runs: &[PageRun]) -> Result<ReadThrough, SysError>;
}

/// The processor time this process has used, its own and the kernel's for it.
pub fn own_cpu_time() -> Duration {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: all zeroes is a valid rusage, and the call only writes into it.
        let used = unsafe {
            let mut used: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut used);
            used
        };
        let of = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        of(used.ru_utime) + of(used.ru_stime)
    }
    #[cfg(not(target_os = "linux"))]
    Duration::ZERO
}

/// The live device. Nothing is kept open between passes: the module refuses to
/// remove a region whose memory is taken, and the worker must be able to.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeviceMemory;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::ptr;

    use super::*;
    use crate::abi::{AbiTake, IOCTL_TAKE, MEMORY_DEVICE_PATH, TAKE_OPEN};
    use crate::encode_name;

    /// So much is asked for at once; a signal is answered between two asks.
    const AT_ONCE: u64 = 8 * 1024 * 1024;

    /// A read-only mapping of a taken memory. The mapping goes first and the
    /// take with the file after it, in the order the fields are declared.
    struct Mapping {
        start: *mut libc::c_void,
        size: usize,
        _taken: File,
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: start and size are what mmap returned and was given.
            unsafe { libc::munmap(self.start, self.size) };
        }
    }

    fn map(memory: &str) -> Result<Mapping, SysError> {
        let file = File::options()
            .read(true)
            .write(true)
            .open(MEMORY_DEVICE_PATH)
            .map_err(|source| SysError::OpenDevice {
                path: MEMORY_DEVICE_PATH.to_string(),
                source,
            })?;
        // An open take: a plain one would refuse the worker's writes into a
        // machine it is still restoring.
        let mut take = AbiTake {
            memory: encode_name(memory)?,
            size: 0,
            failure: 0,
            mode: TAKE_OPEN,
        };
        // SAFETY: the argument is the struct this ioctl takes, and lives through the call.
        if unsafe { libc::ioctl(file.as_raw_fd(), IOCTL_TAKE, &mut take as *mut AbiTake) } < 0 {
            return Err(SysError::Ioctl {
                op: "TAKE",
                source: io::Error::last_os_error(),
            });
        }
        if take.failure != 0 {
            return Err(SysError::KernelFailure {
                op: "TAKE",
                code: take.failure,
            });
        }
        let size = take.size as usize;
        // SAFETY: a new read-only mapping at an address the kernel chooses.
        let start = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(SysError::Ioctl {
                op: "mmap of /dev/virtax-memory",
                source: io::Error::last_os_error(),
            });
        }
        Ok(Mapping {
            start,
            size,
            _taken: file,
        })
    }

    impl GuestMemory for DeviceMemory {
        fn read_through(&self, memory: &str, runs: &[PageRun]) -> Result<ReadThrough, SysError> {
            let mapping = map(memory)?;
            let mut done = ReadThrough::default();
            for run in runs {
                let end = run
                    .from
                    .saturating_add(run.size_bytes)
                    .min(mapping.size as u64);
                let mut at = run.from;
                while at < end {
                    let length = AT_ONCE.min(end - at);
                    // MADV_POPULATE_READ faults the pages in as a read of each
                    // would, and answers with an error where such a read would
                    // kill this process with SIGBUS.
                    // SAFETY: the range lies inside the live mapping.
                    let answer = unsafe {
                        libc::madvise(
                            mapping.start.add(at as usize),
                            length as usize,
                            libc::MADV_POPULATE_READ,
                        )
                    };
                    if answer == 0 {
                        done.read_bytes += length;
                    } else {
                        let source = io::Error::last_os_error();
                        match source.raw_os_error() {
                            Some(libc::EINTR | libc::EAGAIN) => continue,
                            Some(libc::EINVAL) => {
                                return Err(SysError::Ioctl {
                                    op: "MADV_POPULATE_READ",
                                    source,
                                })
                            }
                            _ => done.failed_bytes += length,
                        }
                    }
                    at += length;
                }
            }
            Ok(done)
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl GuestMemory for DeviceMemory {
    fn read_through(&self, _memory: &str, _runs: &[PageRun]) -> Result<ReadThrough, SysError> {
        Err(SysError::Ioctl {
            op: "TAKE",
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "/dev/virtax-memory requires Linux",
            ),
        })
    }
}
