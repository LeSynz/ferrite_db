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

// full from max, free again under nine tenths of it, so it doesn't flip on every sample
fn next(full: bool, size: usize, max: usize) -> bool {
    if size >= max { true } else if size < (max / 10) * 9 { false } else { full }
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
