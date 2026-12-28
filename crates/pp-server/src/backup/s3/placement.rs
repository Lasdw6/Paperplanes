use super::{CAPTURED_AT, GENERATION, INITIAL_GENERATION, OP_TIMEOUT, PLACEMENT_READS, SEQUENCE};
use super::{Guard, Manifest, S3, SnapshotHeader, canonical};
use crate::backup::RestoreError;
use aws_sdk_s3::types::Object;
use pp_api::BackupError;
use pp_vmm::CreateCheck;
use std::num::NonZeroU64;
use uuid::Uuid;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum SnapshotClock {
    // Sequenced snapshots were published after the legacy writer stopped.
    Legacy(u64),
    Sequenced(NonZeroU64),
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct SnapshotOrder {
    generation: NonZeroU64,
    clock: SnapshotClock,
}

impl SnapshotOrder {
    fn new(generation: NonZeroU64, captured_at: u64, sequence: Option<NonZeroU64>) -> Self {
        Self {
            generation,
            clock: sequence.map_or(SnapshotClock::Legacy(captured_at), SnapshotClock::Sequenced),
        }
    }
}

impl SnapshotHeader {
    fn placement_order(&self) -> SnapshotOrder {
        SnapshotOrder::new(self.generation, self.captured_at, self.sequence)
    }
}

#[derive(Clone, Copy)]
enum Selection {
    Newer {
        selected: SnapshotOrder,
        exclude: Uuid,
    },
    Through(NonZeroU64),
}

impl Selection {
    fn includes_generation(self, generation: NonZeroU64) -> bool {
        match self {
            Self::Newer { selected, .. } => generation >= selected.generation,
            Self::Through(through) => generation <= through,
        }
    }

    fn includes(self, order: SnapshotOrder) -> bool {
        match self {
            Self::Newer { selected, .. } => order > selected,
            Self::Through(through) => order.generation <= through,
        }
    }
}

enum PlacementRead {
    Ignore,
    Candidate(SnapshotHeader),
    Unreadable {
        id: Uuid,
        generation: Option<NonZeroU64>,
    },
}

impl S3 {
    pub(in crate::backup) fn publication_key(&self, id: Uuid, generation: NonZeroU64) -> String {
        format!("publication-{}-{id}-{generation}", self.publication_scope)
    }

    pub(in crate::backup) async fn final_placement_snapshot(
        &self,
        sandbox: Uuid,
        through: NonZeroU64,
        check: CreateCheck<'_>,
    ) -> Result<Option<Uuid>, RestoreError> {
        self.placement_inventory(sandbox, Selection::Through(through), check)
            .await
    }

    pub(in crate::backup) async fn placement_manifest(
        &self,
        snapshot: Uuid,
        sandbox: Option<Uuid>,
        generation: NonZeroU64,
    ) -> Result<(Manifest, Option<NonZeroU64>), BackupError> {
        let (manifest, object) = self.read_manifest(snapshot, sandbox).await?;
        if object.generation()? != generation {
            return Err(BackupError::Missing);
        }
        Ok((manifest, object.sequence()?))
    }

    async fn placement_header(
        &self,
        listed: &Object,
        select: Selection,
    ) -> Result<PlacementRead, BackupError> {
        let Some(key) = listed.key() else {
            return Err(BackupError::Corrupt);
        };
        let Some((id, source)) = self.parse_manifest_key(key) else {
            tracing::warn!(object=%key, "ignoring non-snapshot placement inventory object");
            return Ok(PlacementRead::Ignore);
        };
        if matches!(select, Selection::Newer { exclude, .. } if exclude == id) {
            return Ok(PlacementRead::Ignore);
        }
        let mut known_generation = None;
        let result = async {
            let etag = listed
                .e_tag()
                .filter(|tag| !tag.is_empty())
                .ok_or(BackupError::Corrupt)?;
            let published_at = listed
                .last_modified()
                .and_then(|at| at.to_millis().ok())
                .ok_or(BackupError::Corrupt)?;
            let head = self
                .client
                .head_object()
                .bucket(&self.bucket)
                .key(key)
                .if_match(etag)
                .send()
                .await
                .map_err(|_| BackupError::Unavailable)?;
            if head.e_tag() != Some(etag)
                || head
                    .last_modified()
                    .and_then(|at| at.to_millis().ok())
                    .map(|ms| ms / 1000)
                    != Some(published_at / 1000)
            {
                return Err(BackupError::Busy);
            }
            let metadata = head.metadata();
            let generation = match metadata.and_then(|m| m.get(GENERATION)) {
                Some(value) => canonical(value).ok_or(BackupError::Corrupt)?,
                None => INITIAL_GENERATION,
            };
            known_generation = Some(generation);
            if !select.includes_generation(generation) {
                return Ok(PlacementRead::Ignore);
            }
            let sequence = metadata
                .and_then(|m| m.get(SEQUENCE))
                .map(|value| canonical(value).ok_or(BackupError::Corrupt))
                .transpose()?;
            let header = match metadata.and_then(|m| m.get(CAPTURED_AT)) {
                Some(value) => SnapshotHeader {
                    id,
                    source,
                    generation,
                    sequence,
                    published_at,
                    captured_at: value.parse().map_err(|_| BackupError::Corrupt)?,
                },
                None => self.listed_snapshot(listed).await?.0,
            };
            if header.generation != generation || header.sequence != sequence {
                return Err(BackupError::Busy);
            }
            Ok(if select.includes(header.placement_order()) {
                PlacementRead::Candidate(header)
            } else {
                PlacementRead::Ignore
            })
        }
        .await;
        if let Err(error) = &result {
            tracing::warn!(object=%key, ?error, "could not verify placement snapshot");
            if *error == BackupError::Corrupt {
                return Ok(PlacementRead::Unreadable {
                    id,
                    generation: known_generation,
                });
            }
        }
        result
    }

    async fn placement_inventory(
        &self,
        sandbox: Uuid,
        select: Selection,
        check: CreateCheck<'_>,
    ) -> Result<Option<Uuid>, RestoreError> {
        let timeout = || {
            check
                .limit(OP_TIMEOUT)
                .map_err(|_| BackupError::Unavailable)
        };
        let mut newest = None;
        let mut unreadable = None;
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(self.manifest_prefix(Some(sandbox)))
            .into_paginator()
            .send();
        while let Some(page) = tokio::time::timeout(timeout()?, pages.next())
            .await
            .map_err(|_| BackupError::Unavailable)?
        {
            let page = page.map_err(|error| {
                tracing::warn!(%sandbox, %error, "could not list placement snapshots");
                BackupError::Unavailable
            })?;
            for entries in page.contents().chunks(PLACEMENT_READS) {
                let mut reads = tokio::task::JoinSet::new();
                for entry in entries {
                    let store = self.clone();
                    let entry = entry.clone();
                    reads.spawn(
                        async move { (store.placement_header(&entry, select).await, entry) },
                    );
                }
                while !reads.is_empty() {
                    let (read, entry) = tokio::time::timeout(timeout()?, reads.join_next())
                        .await
                        .map_err(|_| BackupError::Unavailable)?
                        .expect("nonempty read batch")
                        .map_err(|_| BackupError::Unavailable)?;
                    match read? {
                        PlacementRead::Candidate(header) => {
                            let key = (header.placement_order(), header.published_at, header.id);
                            if newest.as_ref().is_none_or(|(best, _)| key > *best) {
                                newest = Some((key, entry));
                            }
                        }
                        PlacementRead::Unreadable { id, generation } => {
                            // Unknown generation cannot be ruled out by a readable candidate.
                            unreadable =
                                unreadable.max(Some((generation.is_none(), generation, id)));
                        }
                        PlacementRead::Ignore => {}
                    }
                }
            }
        }
        if let Some((_, generation, id)) = unreadable
            && generation.is_none_or(|generation| {
                newest
                    .as_ref()
                    .is_none_or(|((order, _, _), _)| generation >= order.generation)
            })
        {
            return Err(RestoreError::UnreadablePlacementSnapshot(id));
        }
        let Some(((order, _, id), listed)) = newest else {
            return Ok(None);
        };
        // Metadata can eliminate candidates without downloading them. Read
        // the selected manifest to confirm it is usable and still the same object.
        let (header, _) = tokio::time::timeout(timeout()?, self.listed_snapshot(&listed)).await
            .map_err(|_| BackupError::Unavailable)?
            .map_err(|error| {
                tracing::warn!(object=?listed.key(), ?error, "could not verify selected placement snapshot");
                match error {
                    BackupError::Corrupt => RestoreError::UnreadablePlacementSnapshot(id),
                    error => error.into(),
                }
            })?;
        if header.placement_order() != order {
            return Err(BackupError::Busy.into());
        }
        Ok(Some(id))
    }
}

impl Guard<'_> {
    pub(in crate::backup) async fn newer_placement_snapshot(
        &self,
        chosen: &Manifest,
        generation: NonZeroU64,
        sequence: Option<NonZeroU64>,
        check: CreateCheck<'_>,
    ) -> Result<Option<Uuid>, RestoreError> {
        self.store
            .placement_inventory(
                chosen.source.id,
                Selection::Newer {
                    selected: SnapshotOrder::new(generation, chosen.captured_at_ms, sequence),
                    exclude: chosen.id,
                },
                check,
            )
            .await
    }
}
