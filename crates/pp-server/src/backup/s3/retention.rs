use super::{BackupGcOptions, NonZeroU64, Uuid};
use std::collections::{HashMap, HashSet};

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct ManifestKey {
    pub(super) id: Uuid,
    pub(super) source: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Tier {
    Hour(i64),
    Day(i64),
}

#[derive(Clone, Copy)]
struct Choice {
    order: (u64, Uuid),
    key: ManifestKey,
}

#[derive(Clone, Copy)]
pub(super) struct SnapshotTime {
    pub(super) captured_at: u64,
    pub(super) published_at: Option<i64>,
}

pub(super) struct Keep {
    now_ms: i64,
    cutoff: i64,
    tiered: bool,
    latest: HashMap<(Uuid, NonZeroU64), Choice>,
    sampled: HashMap<(Uuid, NonZeroU64, Tier), (i64, Choice)>,
}

impl Keep {
    pub(super) fn new(now_ms: i64, cutoff: i64, tiered: bool) -> Self {
        Self {
            now_ms,
            cutoff,
            tiered,
            latest: HashMap::new(),
            sampled: HashMap::new(),
        }
    }

    /// Return true when this manifest is certain to survive independently of
    /// any other entries. Latest and sampled winners are resolved after scanning.
    pub(super) fn register(
        &mut self,
        key: ManifestKey,
        sandbox: Uuid,
        generation: NonZeroU64,
        live: bool,
        time: SnapshotTime,
    ) -> bool {
        let choice = Choice {
            order: (time.captured_at, key.id),
            key,
        };
        if live {
            let latest = self.latest.entry((sandbox, generation)).or_insert(choice);
            if choice.order > latest.order {
                *latest = choice;
            }
        }
        let Some(at) = time.published_at else {
            return true;
        };
        if !self.tiered {
            return at >= self.cutoff;
        }
        if at < self.cutoff {
            return false;
        }
        let age = self.now_ms.saturating_sub(at);
        if age <= 2 * HOUR_MS {
            return true;
        }
        let tier = if age <= DAY_MS {
            Tier::Hour(at.div_euclid(HOUR_MS))
        } else {
            Tier::Day(at.div_euclid(DAY_MS))
        };
        let winner = self
            .sampled
            .entry((sandbox, generation, tier))
            .or_insert((at, choice));
        if (at, choice.order) > (winner.0, winner.1.order) {
            *winner = (at, choice);
        }
        false
    }

    pub(super) fn retained(self) -> HashSet<ManifestKey> {
        self.latest
            .into_values()
            .map(|choice| choice.key)
            .chain(self.sampled.into_values().map(|(_, choice)| choice.key))
            .collect()
    }
}

pub(super) struct Budget {
    options: BackupGcOptions,
    objects: u64,
    bytes: u64,
    pub(super) limited: bool,
}

impl Budget {
    pub(super) fn new(options: BackupGcOptions) -> Self {
        Self {
            options,
            objects: 0,
            bytes: 0,
            limited: false,
        }
    }

    pub(super) fn reserve(&mut self, size: Option<u64>) -> bool {
        if self
            .options
            .max_delete_objects
            .is_some_and(|max| self.objects >= max.get())
            || self.options.max_delete_bytes.is_some_and(|max| {
                size.is_none_or(|size| size > max.get().saturating_sub(self.bytes))
            })
        {
            self.limited = true;
            return false;
        }
        self.objects += 1;
        self.bytes = self.bytes.saturating_add(size.unwrap_or(0));
        true
    }
}

pub(super) struct Tallies {
    pub(super) count: usize,
    pub(super) bytes: Option<u64>,
}

impl Default for Tallies {
    fn default() -> Self {
        Self {
            count: 0,
            bytes: Some(0),
        }
    }
}

impl Tallies {
    pub(super) fn add(&mut self, size: Option<u64>) {
        self.count += 1;
        self.bytes = self
            .bytes
            .zip(size)
            .map(|(total, size)| total.saturating_add(size));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_tiers_choose_daily_and_hourly_boundaries_deterministically() {
        let now = 10 * DAY_MS;
        let sandbox = Uuid::new_v4();
        let mut keep = Keep::new(now, now - 7 * DAY_MS, true);
        let samples = [
            (2 * HOUR_MS, true),
            (2 * HOUR_MS + 1, false),
            (2 * HOUR_MS + 2, false),
            (DAY_MS, false),
            (DAY_MS + 1, false),
            (DAY_MS + 2, false),
            (7 * DAY_MS + 1, false),
        ];
        let mut keys = Vec::new();
        for (age, always) in samples {
            let key = ManifestKey {
                id: Uuid::new_v4(),
                source: Some(sandbox),
            };
            assert_eq!(
                keep.register(
                    key,
                    sandbox,
                    NonZeroU64::MIN,
                    false,
                    SnapshotTime {
                        captured_at: (now - age) as u64,
                        published_at: Some(now - age),
                    }
                ),
                always
            );
            keys.push(key);
        }
        assert_eq!(keep.retained(), HashSet::from([keys[1], keys[3], keys[4]]));
    }

    #[test]
    fn object_and_byte_budgets_are_shared_and_unknown_sizes_are_conservative() {
        let mut budget = Budget::new(BackupGcOptions {
            max_delete_objects: NonZeroU64::new(2),
            max_delete_bytes: NonZeroU64::new(10),
            ..Default::default()
        });
        assert!(!budget.reserve(None));
        assert!(budget.reserve(Some(6)));
        assert!(!budget.reserve(Some(5)));
        assert!(budget.reserve(Some(4)));
        assert!(!budget.reserve(Some(0)));
        assert!(budget.limited);
    }
}
