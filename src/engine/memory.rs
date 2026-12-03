use std::sync::atomic::{ AtomicBool, Ordering };
use std::sync::Arc;
use std::thread;
use std::time::{ Duration, Instant };

const EVERY: Duration = Duration::from_millis(100);

// trimming a big heap isn't cheap, so not on every sample
const TRIM_EVERY: Duration = Duration::from_secs(1);

#[cfg(target_env = "gnu")]
unsafe extern "C" {
    // glibc, hands free memory back to the system
    fn malloc_trim(pad: usize) -> i32;
}

#[cfg(target_env = "gnu")]
fn trim() {
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(not(target_env = "gnu"))]
fn trim() {}

// from the VmRSS line of /proc/self/status, None where there is no /proc
pub fn resident() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kb: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

// below this a limit would stop the server doing anything
const MIN_LIMIT: usize = 64 << 20;

// seven tenths of the memory there is, leaving the rest to the system and to the lag of the sampler
fn derive(meminfo: &str, cgroup_max: Option<&str>) -> Option<usize> {
    let line = meminfo.lines().find(|line| line.starts_with("MemTotal:"))?;
    let kb: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    let mut total = kb.checked_mul(1024)?;
    // "max" and no number mean no cgroup limit, and a v1 cgroup with none says a huge number
    if let Some(limit) = cgroup_max.and_then(|text| text.trim().parse::<usize>().ok()) {
        total = total.min(limit);
    }
    Some((total / 10 * 7).max(MIN_LIMIT))
}

// the line of /proc/self/cgroup for cgroup v2 is "0::/system.slice/ferrite.service"
fn cgroup_dir(proc_cgroup: &str) -> Option<String> {
    let path = proc_cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(format!("/sys/fs/cgroup{}", path))
}

// the limit used when FERRITE_MAX_MEMORY is not set, None where /proc can't be read
pub fn default_limit() -> Option<usize> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let cgroup_max = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| cgroup_dir(&text))
        .and_then(|dir| std::fs::read_to_string(format!("{}/memory.max", dir)).ok())
        .or_else(|| {
            std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes").ok()
        });
    derive(&meminfo, cgroup_max.as_deref())
}

// full from max, free again under nine tenths of it, so it doesn't flip on every sample
fn next(full: bool, size: usize, max: usize) -> bool {
    if size >= max { true } else if size < (max / 10) * 9 { false } else { full }
}

// set once a write has been refused, so the line is written once per time at the limit and not per request
static REFUSED: AtomicBool = AtomicBool::new(false);

pub fn refused() {
    if !REFUSED.swap(true, Ordering::Relaxed) {
        eprintln!("memory limit reached, refusing writes until memory is freed");
    }
}

// sampled, since reading /proc on every insert would be a syscall each
pub fn watch(max: usize, full: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut last_trim: Option<Instant> = None;
        loop {
            if let Some(mut size) = resident() {
                let now = full.load(Ordering::Relaxed);
                let mut after = next(now, size, max);
                if after && last_trim.is_none_or(|at| at.elapsed() >= TRIM_EVERY) {
                    // read the size again, the trim changes it
                    trim();
                    last_trim = Some(Instant::now());
                    if let Some(trimmed) = resident() {
                        size = trimmed;
                        after = next(now, size, max);
                    }
                }
                if !after {
                    last_trim = None;
                    REFUSED.store(false, Ordering::Relaxed);
                }
                if after != now {
                    full.store(after, Ordering::Relaxed);
                }
            }
            thread::sleep(EVERY);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_at_the_limit_and_free_below_nine_tenths() {
        assert!(!next(false, 899, 1000));
        assert!(!next(false, 950, 1000));
        assert!(next(false, 1000, 1000));
        assert!(next(true, 950, 1000));
        assert!(next(true, 900, 1000));
        assert!(!next(true, 899, 1000));
    }

    #[test]
    fn the_default_is_seven_tenths_of_the_ram() {
        let meminfo = "MemTotal:        2048000 kB\nMemFree:          100000 kB\n";
        assert_eq!(derive(meminfo, None), Some(2048000 * 1024 / 10 * 7));
        assert_eq!(derive(meminfo, Some("max\n")), Some(2048000 * 1024 / 10 * 7));
    }

    #[test]
    fn a_cgroup_limit_below_the_ram_is_used() {
        let meminfo = "MemTotal:       16000000 kB\n";
        assert_eq!(derive(meminfo, Some("1073741824\n")), Some(1073741824 / 10 * 7));
        // a v1 cgroup without a limit says a number near the top of an i64
        assert_eq!(derive(meminfo, Some("9223372036854771712\n")), Some(16000000 * 1024 / 10 * 7));
    }

    #[test]
    fn the_default_does_not_go_below_the_minimum() {
        assert_eq!(derive("MemTotal:  65536 kB\n", None), Some(MIN_LIMIT));
        assert_eq!(derive("MemTotal:  16000000 kB\n", Some("1048576")), Some(MIN_LIMIT));
    }

    #[test]
    fn no_limit_when_meminfo_is_unreadable() {
        assert_eq!(derive("", None), None);
        assert_eq!(derive("MemTotal: lots kB\n", None), None);
    }

    #[test]
    fn the_cgroup_of_the_process_is_found() {
        let text = "0::/system.slice/ferrite.service\n";
        assert_eq!(cgroup_dir(text).unwrap(), "/sys/fs/cgroup/system.slice/ferrite.service");
        assert_eq!(cgroup_dir("0::/\n").unwrap(), "/sys/fs/cgroup/");
        assert!(cgroup_dir("4:memory:/x\n").is_none());
    }

    #[test]
    fn a_default_is_found_on_this_machine() {
        assert!(default_limit().unwrap() >= MIN_LIMIT);
    }

    #[test]
    fn the_size_of_this_process_is_read() {
        let size = resident().unwrap();
        assert!(size > 100_000 && size < 100 << 30);
    }

    #[test]
    fn the_watcher_sets_and_clears_the_flag() {
        let full = Arc::new(AtomicBool::new(false));
        watch(1, full.clone());
        thread::sleep(Duration::from_millis(300));
        assert!(full.load(Ordering::Relaxed));
        // a second watcher with a high limit clears a flag that is set
        let full = Arc::new(AtomicBool::new(true));
        watch(1 << 50, full.clone());
        thread::sleep(Duration::from_millis(300));
        assert!(!full.load(Ordering::Relaxed));
    }
}
