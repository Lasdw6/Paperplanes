use super::{NonZeroU64, Uuid};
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
    capture_order: (u64, Uuid),
    publish_order: (i64, u64, Uuid),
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
    latest: HashMap<(Uuid, NonZeroU64), (Choice, Choice)>,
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
            capture_order: (time.captured_at, key.id),
            publish_order: (
                time.published_at.unwrap_or(i64::MIN),
                time.captured_at,
                key.id,
            ),
            key,
        };
        if live {
            let (published, captured) = self
                .latest
                .entry((sandbox, generation))
                .or_insert((choice, choice));
            if choice.publish_order > published.publish_order {
                *published = choice;
            }
            if choice.capture_order > captured.capture_order {
                *captured = choice;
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
        if (at, choice.capture_order) > (winner.0, winner.1.capture_order) {
            *winner = (at, choice);
        }
        false
    }

    pub(super) fn retained(self) -> HashSet<ManifestKey> {
        self.latest
            .into_values()
            .flat_map(|(published, captured)| [published.key, captured.key])
            .chain(self.sampled.into_values().map(|(_, choice)| choice.key))
            .collect()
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
    fn both_generations_keep_their_own_samples_in_the_same_hour() {
        let now = 10 * DAY_MS;
        let sandbox = Uuid::new_v4();
        let mut keep = Keep::new(now, now - 7 * DAY_MS, true);
        let mut winners = HashSet::new();
        for generation in [NonZeroU64::MIN, NonZeroU64::new(2).unwrap()] {
            for offset in [1, 2] {
                let key = ManifestKey {
                    id: Uuid::new_v4(),
                    source: Some(sandbox),
                };
                let at = now - 3 * HOUR_MS + offset;
                assert!(!keep.register(
                    key,
                    sandbox,
                    generation,
                    false,
                    SnapshotTime {
                        captured_at: at as u64,
                        published_at: Some(at),
                    }
                ));
                if offset == 2 {
                    winners.insert(key);
                }
            }
        }
        assert_eq!(keep.retained(), winners);
    }
}
