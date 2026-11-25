use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IoActivity {
    pub read_calls: u64,
    pub read_bytes: u64,
    pub write_calls: u64,
    pub write_bytes: u64,
    pub sync_calls: u64,
}

impl IoActivity {
    pub(crate) fn since(self, before: Self) -> Self {
        Self {
            read_calls: self.read_calls - before.read_calls,
            read_bytes: self.read_bytes - before.read_bytes,
            write_calls: self.write_calls - before.write_calls,
            write_bytes: self.write_bytes - before.write_bytes,
            sync_calls: self.sync_calls - before.sync_calls,
        }
    }
}

#[derive(Default)]
pub(super) struct Activity {
    read_calls: AtomicU64,
    read_bytes: AtomicU64,
    write_calls: AtomicU64,
    write_bytes: AtomicU64,
    sync_calls: AtomicU64,
}

impl Activity {
    pub fn read(&self, bytes: usize) {
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        self.read_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn write(&self, bytes: usize) {
        self.write_calls.fetch_add(1, Ordering::Relaxed);
        self.write_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn sync(&self) {
        self.sync_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> IoActivity {
        IoActivity {
            read_calls: self.read_calls.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            write_calls: self.write_calls.load(Ordering::Relaxed),
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
            sync_calls: self.sync_calls.load(Ordering::Relaxed),
        }
    }
}
