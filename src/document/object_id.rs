use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{ BuildHasher, Hasher };
use std::sync::OnceLock;
use std::sync::atomic::{ AtomicU64, Ordering };
use std::time::{ SystemTime, UNIX_EPOCH };

// seconds in the top half, counter in the bottom, zero until the first id
static LAST: AtomicU64 = AtomicU64::new(0);

// a restarted process can get the same pid in the same second, so the counter starts at random
fn counter_start() -> u32 {
    static START: OnceLock<u32> = OnceLock::new();
    *START.get_or_init(|| RandomState::new().build_hasher().finish() as u32)
}

// getting the pid is a system call
fn process_id() -> u32 {
    static PID: OnceLock<u32> = OnceLock::new();
    *PID.get_or_init(std::process::id)
}

// one more, or the new second with the counter going on. A clock that went back keeps the
// old second, so ids from one process only go up
fn step(last: u64, now: u32) -> u64 {
    let next = last.wrapping_add(1);
    if (now as u64) > next >> 32 {
        ((now as u64) << 32) | (next & 0xffff_ffff)
    } else {
        next
    }
}

// seconds, process id, counter
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct ObjectId([u8; 12]);

impl ObjectId {
    pub fn new() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as u32;

        let mut last = LAST.load(Ordering::Relaxed);
        let state = loop {
            let base = if last == 0 { counter_start() as u64 } else { last };
            let next = step(base, now);
            match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => {
                    break next;
                }
                Err(seen) => {
                    last = seen;
                }
            }
        };

        let mut bytes = [0u8; 12];
        bytes[0..4].copy_from_slice(&((state >> 32) as u32).to_be_bytes());
        bytes[4..8].copy_from_slice(&process_id().to_be_bytes());
        bytes[8..12].copy_from_slice(&(state as u32).to_be_bytes());
        ObjectId(bytes)
    }

    pub fn from_bytes(bytes: [u8; 12]) -> ObjectId {
        ObjectId(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 12] {
        &self.0
    }

    pub fn from_hex(hex: &str) -> Option<ObjectId> {
        if hex.len() != 24 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }

        let mut bytes = [0u8; 12];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(ObjectId(bytes))
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut text = [0u8; 24];
        for (i, byte) in self.0.iter().enumerate() {
            text[i * 2] = HEX[(byte >> 4) as usize];
            text[i * 2 + 1] = HEX[(byte & 15) as usize];
        }
        f.write_str(std::str::from_utf8(&text).map_err(|_| fmt::Error)?)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[test]
    fn step_goes_up_by_one_and_follows_the_clock_forward() {
        assert_eq!(step((5 << 32) | 7, 5), (5 << 32) | 8);
        assert_eq!(step((5 << 32) | 7, 9), (9 << 32) | 8);
        assert_eq!(step((5 << 32) | 0xffff_ffff, 5), 6 << 32);
        assert_eq!(step((5 << 32) | 0xffff_ffff, 9), 9 << 32);
    }

    #[test]
    fn step_never_goes_back_when_the_clock_does() {
        let mut state = step((100 << 32) | 3, 100);
        for now in [99, 50, 0, 100, 100] {
            let next = step(state, now);
            assert!(next > state);
            assert_eq!(next >> 32, 100);
            state = next;
        }
    }

    #[test]
    fn ids_from_many_threads_are_unique_and_rise_in_each_thread() {
        let threads: Vec<_> = (0..8)
            .map(|_| thread::spawn(|| (0..20_000).map(|_| ObjectId::new()).collect::<Vec<_>>()))
            .collect();
        let mut all = Vec::new();
        for thread in threads {
            let ids = thread.join().unwrap();
            assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
            all.extend(ids);
        }
        all.sort();
        assert!(all.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn ids_keep_the_layout() {
        let id = ObjectId::new();
        assert_eq!(&id.as_bytes()[4..8], &std::process::id().to_be_bytes());
        let secs = u32::from_be_bytes(id.as_bytes()[0..4].try_into().unwrap());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as u32;
        assert!(secs.abs_diff(now) <= 2);
    }

    #[test]
    fn hex_round_trips() {
        let id = ObjectId::from_bytes([
            0, 1, 0x0a, 0xab, 0xf0, 0xff, 0x10, 0x7f, 0x80, 0x09, 0xcd, 0xef,
        ]);
        assert_eq!(id.to_string(), "00010aabf0ff107f8009cdef");
        assert_eq!(ObjectId::from_hex(&id.to_string()), Some(id));
        let fresh = ObjectId::new();
        assert_eq!(ObjectId::from_hex(&fresh.to_string()), Some(fresh));
    }
}
