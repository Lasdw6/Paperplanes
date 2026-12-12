use super::{MAX_DISK_BYTES, Manifest, extents};
use std::{
    collections::VecDeque,
    fs::File,
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_BASES: usize = 64;
const MAX_BASE_BYTES: u64 = MAX_DISK_BYTES;
const MAX_IDLE: Duration = Duration::from_secs(3600);

pub(super) struct Base {
    pub(super) file: File,
    pub(super) manifest: Manifest,
    pub(super) verified_at: Instant,
    retained_at: Instant,
}

#[derive(Default)]
pub(super) struct Bases {
    entries: VecDeque<Base>,
    bytes: u64,
    disabled: bool,
}

impl Bases {
    pub(super) fn take(&mut self, source: Uuid) -> Option<Base> {
        self.expire();
        let index = self
            .entries
            .iter()
            .position(|base| base.manifest.source.id == source)?;
        let base = self.entries.remove(index)?;
        self.bytes -= base.manifest.disk.bytes;
        Some(base)
    }

    pub(super) fn retain(&mut self, file: File, manifest: Manifest, verified_at: Instant) {
        if self.disabled || !extents::supported(&file) {
            return;
        }
        self.expire();
        self.bytes += manifest.disk.bytes;
        self.entries.push_back(Base {
            file,
            manifest,
            verified_at,
            retained_at: Instant::now(),
        });
        while self.bytes > MAX_BASE_BYTES || self.entries.len() > MAX_BASES {
            self.evict_oldest();
        }
    }

    pub(super) fn expire(&mut self) {
        while self
            .entries
            .front()
            .is_some_and(|base| base.retained_at.elapsed() >= MAX_IDLE)
        {
            self.evict_oldest();
        }
    }

    fn evict_oldest(&mut self) {
        if let Some(base) = self.entries.pop_front() {
            self.bytes -= base.manifest.disk.bytes;
        }
    }

    pub(super) fn disable(&mut self) {
        *self = Self {
            disabled: true,
            ..Self::default()
        };
    }

    pub(super) fn is_disabled(&self) -> bool {
        self.disabled
    }
}
