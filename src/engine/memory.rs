use std::sync::atomic::{ AtomicBool, Ordering };
use std::sync::Arc;
use std::thread;
use std::time::Duration;

// how often the size of the process is looked at
const EVERY: Duration = Duration::from_millis(100);

unsafe extern "C" {
    // glibc: gives free memory at the top and in the middle of the heap back to the system
    fn malloc_trim(pad: usize) -> i32;
}

// The size of the process in RAM, in bytes, from the line `VmRSS:   48212 kB` of
// /proc/self/status. None where that file isn't there.
pub fn resident() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kb: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

// Full from `max` bytes, and not full again until it is under nine tenths of that, so a
// process that sits on the limit doesn't flip on every sample.
fn next(full: bool, size: usize, max: usize) -> bool {
    if size >= max { true } else if size < (max / 10) * 9 { false } else { full }
}

// Looks at the process every 100 ms and sets `full` for the database to check. A load of
// an atomic costs next to nothing, a read of /proc on every insert would not.
pub fn watch(max: usize, full: Arc<AtomicBool>) {
    thread::spawn(move || {
        loop {
            if let Some(size) = resident() {
                let now = full.load(Ordering::Relaxed);
                if now {
                    unsafe {
                        malloc_trim(0);
                    }
                }
                let after = next(now, size, max);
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
        // under the size of any process, so it is full at once
        watch(1, full.clone());
        thread::sleep(Duration::from_millis(300));
        assert!(full.load(Ordering::Relaxed));
        // no way to move the limit of a running watcher, so a second one on a flag that is
        // set and a limit far above the process clears it
        let full = Arc::new(AtomicBool::new(true));
        watch(1 << 50, full.clone());
        thread::sleep(Duration::from_millis(300));
        assert!(!full.load(Ordering::Relaxed));
    }
}
