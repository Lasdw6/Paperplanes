//! A bounded publication history, carried atomically with transfer release.
use super::{BackupError, COORDINATION_LIMIT, Coordination, Uuid};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

// 100 sandboxes at five-minute intervals publish about 20 times a minute.
// This covers several synchronized waves and a full scan of a large bucket,
// without adding another storage write or object to a transfer.
const LIMIT: usize = 512;
const FIELD: &str = "publication_history_v1";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Publication {
    pub(super) id: Uuid,
    pub(super) source: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Watermark {
    epoch: Uuid,
    next: u64,
    pub(super) last_cleanup: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct History {
    revision: Uuid,
    watermark: Watermark,
    publications: VecDeque<Publication>,
}

impl History {
    pub(super) fn watermark(&self) -> Watermark {
        self.watermark
    }

    pub(super) fn since(&self, prior: Watermark) -> Option<Vec<Publication>> {
        if prior.epoch != self.watermark.epoch || prior.last_cleanup != self.watermark.last_cleanup
        {
            return None;
        }
        let first = self
            .watermark
            .next
            .checked_sub(self.publications.len() as u64)?;
        let index = usize::try_from(prior.next.checked_sub(first)?).ok()?;
        (index <= self.publications.len())
            .then(|| self.publications.iter().skip(index).copied().collect())
    }
}

impl Coordination {
    pub(super) fn history(&self) -> Option<History> {
        let history: History = serde_json::from_value(self.extra.get(FIELD)?.clone()).ok()?;
        // An older runtime may preserve unknown fields while changing the CAS revision.
        (history.revision == self.revision
            && history.publications.len() <= LIMIT
            && history.watermark.next >= history.publications.len() as u64)
            .then_some(history)
    }

    pub(super) fn invalidate_inventory(&mut self) {
        self.extra.remove(FIELD);
    }

    pub(super) fn begin_cleanup_history(&mut self, id: Uuid) {
        let mut history = self.current_history();
        history.watermark.last_cleanup = Some(id);
        self.install_history(history);
    }

    pub(super) fn record_publication(&mut self, publication: Publication) {
        let mut history = self.current_history();
        if let Some(next) = history.watermark.next.checked_add(1) {
            history.watermark.next = next;
            history.publications.push_back(publication);
            if history.publications.len() > LIMIT {
                history.publications.pop_front();
            }
            self.install_history(history);
        } else {
            self.invalidate_inventory();
        }
    }

    pub(super) fn encode_next_revision(&mut self) -> Result<Vec<u8>, BackupError> {
        let mut history = self.current_history();
        self.revision = Uuid::new_v4();
        history.revision = self.revision;
        self.encode_with_history(history)
    }

    fn encode_with_history(&mut self, mut history: History) -> Result<Vec<u8>, BackupError> {
        loop {
            self.install_history(history);
            let body = serde_json::to_vec(self).map_err(|_| BackupError::Corrupt)?;
            if body.len() <= COORDINATION_LIMIT {
                return Ok(body);
            }
            // A burst of concurrent registrations can need space used by history.
            // Dropping a prefix is detectable using the sequence watermark.
            history = self.history().ok_or(BackupError::Corrupt)?;
            if history.publications.is_empty() {
                return Err(BackupError::Limit);
            }
            let trim = (body.len() - COORDINATION_LIMIT).div_ceil(64);
            history
                .publications
                .drain(..trim.min(history.publications.len()));
        }
    }

    fn current_history(&self) -> History {
        self.history().unwrap_or_else(|| History {
            revision: self.revision,
            watermark: Watermark {
                epoch: Uuid::new_v4(),
                next: 0,
                last_cleanup: None,
            },
            publications: VecDeque::new(),
        })
    }

    fn install_history(&mut self, history: History) {
        self.extra
            .insert(FIELD.to_owned(), serde_json::json!(history));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn publish(state: &mut Coordination) -> Publication {
        let publication = Publication {
            id: Uuid::new_v4(),
            source: Some(Uuid::new_v4()),
        };
        state.record_publication(publication);
        state.encode_next_revision().unwrap();
        publication
    }

    #[test]
    fn a_legacy_writer_preserving_history_cannot_hide_a_revision_change() {
        let mut state = Coordination::default();
        publish(&mut state);
        let before = state.history().unwrap().watermark();

        state.revision = Uuid::new_v4();
        assert!(state.history().is_none());

        let published = publish(&mut state);
        let next = state.history().unwrap();
        assert_eq!(next.since(before), None);
        assert!(next.publications.contains(&published));
    }

    #[test]
    fn overflowing_history_requires_one_fresh_watermark_then_accepts_changes() {
        let mut state = Coordination::default();
        publish(&mut state);
        let before = state.history().unwrap().watermark();
        for _ in 0..LIMIT + 1 {
            publish(&mut state);
        }
        let history = state.history().unwrap();
        assert_eq!(history.publications.len(), LIMIT);
        assert_eq!(history.since(before), None);
        let rescanned = history.watermark();

        let next = publish(&mut state);
        assert_eq!(state.history().unwrap().since(rescanned), Some(vec![next]));
    }
}
