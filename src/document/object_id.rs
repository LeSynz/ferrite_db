use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{ BuildHasher, Hasher };
use std::sync::OnceLock;
use std::sync::atomic::{ AtomicU32, Ordering };
use std::time::{ SystemTime, UNIX_EPOCH };

static COUNTER: AtomicU32 = AtomicU32::new(0);

// Where the counter starts. The same process id can come back after a restart,
// in the same second, so it can't start at 0 every time. The standard library
// seeds `RandomState` from the operating system.
fn counter_start() -> u32 {
    static START: OnceLock<u32> = OnceLock::new();
    *START.get_or_init(|| RandomState::new().build_hasher().finish() as u32)
}

// seconds, process id, counter
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct ObjectId([u8; 12]);

impl ObjectId {
    pub fn new() -> Self {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as u32;
        let count = counter_start().wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed));

        let mut bytes = [0u8; 12];
        bytes[0..4].copy_from_slice(&secs.to_be_bytes());
        bytes[4..8].copy_from_slice(&std::process::id().to_be_bytes());
        bytes[8..12].copy_from_slice(&count.to_be_bytes());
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
        for byte in self.0 {
            write!(f, "{:02x}", byte)?;
        }
        Ok(())
    }
}
