//! What this computer can take, so re-encoding runs as many cameras at once as it can
//! without running short of memory: a powerful desktop runs many, a small laptop few.

/// Memory one camera's re-encode is allowed for: measured at 1.2 to 1.4 GB for 1080p H.265
/// with every core, less with fewer threads. Larger pictures would need more.
const MEMORY_PER_CAMERA: u64 = 1_500_000_000;

/// Assumed when the system does not say how much memory it has.
const MEMORY_IF_UNKNOWN: u64 = 8_000_000_000;

/// How a re-encode is spread over the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Cameras re-encoded at the same time.
    pub at_once: usize,
    /// Threads each camera's decoder and encoder may use.
    pub threads: usize,
}

/// The plan for `cameras` cameras on a computer with `cores` cores and `memory` bytes.
/// Half the memory is left to the system and other programs. Each camera gets at least
/// two cores, because an encoder on one core is slower than two cameras taking turns.
pub fn plan(cameras: usize, cores: usize, memory: Option<u64>) -> Plan {
    let cores = cores.max(1);
    let usable = memory.unwrap_or(MEMORY_IF_UNKNOWN) / 2;
    let by_memory = (usable / MEMORY_PER_CAMERA).max(1) as usize;
    let at_once = cameras.min(cores / 2).min(by_memory).max(1);
    Plan {
        at_once,
        threads: (cores / at_once).max(1),
    }
}

/// The plan for this computer. `MCAP2MP4_AT_ONCE` sets how many cameras run at once, for
/// measuring.
pub fn plan_here(cameras: usize) -> Plan {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut plan = plan(cameras, cores, memory());
    if let Some(at_once) = std::env::var("MCAP2MP4_AT_ONCE")
        .ok()
        .and_then(|text| text.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        plan = Plan {
            at_once: at_once.min(cameras.max(1)),
            threads: (cores / at_once).max(1),
        };
    }
    plan
}

/// The computer's memory in bytes, if the system says.
pub fn memory() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        String::from_utf8(out.stdout).ok()?.trim().parse().ok()
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
        let kilobytes: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kilobytes * 1024)
    }
    #[cfg(windows)]
    {
        windows_memory()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        None
    }
}

#[cfg(windows)]
fn windows_memory() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    // SAFETY: `status` is a MEMORYSTATUSEX with its length set, as the call requires, and
    // lives for the whole call.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    (ok != 0).then_some(status.total_phys)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn a_powerful_computer_runs_many_cameras_and_a_small_one_few() {
        // 18 cores, 64 GB: nine cameras, two cores each.
        assert_eq!(
            plan(9, 18, Some(64 * GB)),
            Plan {
                at_once: 9,
                threads: 2
            }
        );
        // 8 cores, 8 GB: memory allows two.
        assert_eq!(
            plan(9, 8, Some(8 * GB)),
            Plan {
                at_once: 2,
                threads: 4
            }
        );
        // 4 cores, 4 GB: one at a time, with every core.
        assert_eq!(
            plan(9, 4, Some(4 * GB)),
            Plan {
                at_once: 1,
                threads: 4
            }
        );
    }

    #[test]
    fn never_more_than_the_cameras_and_never_none() {
        assert_eq!(plan(2, 18, Some(64 * GB)).at_once, 2);
        assert_eq!(plan(2, 18, Some(64 * GB)).threads, 9);
        assert_eq!(plan(0, 1, None).at_once, 1);
        assert_eq!(plan(5, 1, Some(GB)).threads, 1);
    }

    #[test]
    fn this_computer_reports_its_memory() {
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            assert!(memory().is_some_and(|bytes| bytes > GB));
        }
    }
}
