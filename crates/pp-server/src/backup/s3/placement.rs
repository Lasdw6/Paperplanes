use super::{
    ABANDONED, Guard, Manifest, MutationError, PublicationMetadata, S3, SnapshotHeader, canonical,
};
use super::{CAPTURED_AT, GENERATION, INITIAL_GENERATION, OP_TIMEOUT, PLACEMENT_READS, SEQUENCE};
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
    Generation(NonZeroU64),
}

impl Selection {
    fn includes_generation(self, generation: NonZeroU64) -> bool {
        match self {
            Self::Newer { selected, .. } => generation >= selected.generation,
            Self::Through(through) => generation <= through,
            Self::Generation(current) => generation == current,
        }
    }

    fn includes(self, order: SnapshotOrder) -> bool {
        match self {
            Self::Newer { selected, .. } => order > selected,
            Self::Through(through) => order.generation <= through,
            Self::Generation(current) => order.generation == current,
        }
    }
}

enum PlacementRead {
    Ignore,
    Candidate(SnapshotHeader),
    Abandoned(NonZeroU64),
    Unreadable {
        id: Uuid,
        generation: Option<NonZeroU64>,
    },
}

#[derive(Clone, Copy)]
pub(in crate::backup) struct CommittedSnapshot {
    pub(in crate::backup) id: Uuid,
    pub(in crate::backup) generation: NonZeroU64,
}

#[derive(Default)]
struct Inventory {
    latest: Option<CommittedSnapshot>,
    max_sequence: Option<NonZeroU64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::backup) enum PublicationReceipt {
    Missing,
    Abandoned,
    Committed,
}

impl S3 {
    pub(in crate::backup) fn publication_prefix(&self, id: Uuid) -> String {
        format!("publication-{}-{id}-", self.publication_scope)
    }

    pub(in crate::backup) fn publication_key(&self, id: Uuid, generation: NonZeroU64) -> String {
        format!("{}{generation}", self.publication_prefix(id))
    }

    pub(in crate::backup) async fn final_placement_snapshot(
        &self,
        sandbox: Uuid,
        through: NonZeroU64,
        check: CreateCheck<'_>,
    ) -> Result<Option<CommittedSnapshot>, RestoreError> {
        Ok(self
            .placement_inventory(sandbox, Selection::Through(through), check)
            .await?
            .latest)
    }

    pub(in crate::backup) async fn placement_sequence(
        &self,
        sandbox: Uuid,
        generation: NonZeroU64,
        check: CreateCheck<'_>,
    ) -> Result<Option<NonZeroU64>, RestoreError> {
        Ok(self
            .placement_inventory(sandbox, Selection::Generation(generation), check)
            .await?
            .max_sequence)
    }

    pub(in crate::backup) async fn publication_receipt(
        &self,
        sandbox: Uuid,
        snapshot: Uuid,
        generation: NonZeroU64,
        sequence: NonZeroU64,
    ) -> Result<PublicationReceipt, BackupError> {
        let source = Some(sandbox);
        let object = match self
            .get_object(&self.manifest_key(snapshot, source), super::MANIFEST_LIMIT)
            .await
        {
            Ok(object) => object,
            Err(BackupError::Missing) => return Ok(PublicationReceipt::Missing),
            Err(error) => return Err(error),
        };
        if object.generation()? != generation || object.sequence()? != Some(sequence) {
            return Err(BackupError::Corrupt);
        }
        if object.abandoned && object.data.is_empty() {
            return Ok(PublicationReceipt::Abandoned);
        }
        self.decode_manifest(snapshot, source, &object)?;
        Ok(PublicationReceipt::Committed)
    }

    pub(in crate::backup) async fn fence_publication(
        &self,
        sandbox: Uuid,
        snapshot: Uuid,
        generation: NonZeroU64,
        sequence: NonZeroU64,
    ) -> Result<PublicationReceipt, BackupError> {
        let key = self.manifest_key(snapshot, Some(sandbox));
        match self
            .conditional_put_version(
                &key,
                Vec::new(),
                "application/octet-stream",
                None,
                Some(generation),
                Some(PublicationMetadata::Abandoned(sequence)),
            )
            .await
        {
            Ok(true) => Ok(PublicationReceipt::Abandoned),
            Ok(false) | Err(MutationError::Conflict | MutationError::Unconfirmed) => {
                // The manifest and the fence both use If-None-Match. Read
                // the actual winner, including when our own reply was lost.
                self.publication_receipt(sandbox, snapshot, generation, sequence)
                    .await
            }
            Err(error) => Err(error.backup_error()),
        }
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
            if head.content_length() == Some(0)
                && metadata
                    .and_then(|m| m.get(ABANDONED))
                    .is_some_and(|value| value == "1")
            {
                return Ok(PlacementRead::Abandoned(
                    sequence.ok_or(BackupError::Corrupt)?,
                ));
            }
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
    ) -> Result<Inventory, RestoreError> {
        let timeout = || {
            check
                .limit(OP_TIMEOUT)
                .map_err(|_| BackupError::Unavailable)
        };
        let mut newest = None;
        let mut unreadable = None;
        let mut max_sequence = None;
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
                            max_sequence = max_sequence.max(header.sequence);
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
                        PlacementRead::Abandoned(sequence) => {
                            max_sequence = max_sequence.max(Some(sequence));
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
            return Ok(Inventory {
                max_sequence,
                ..Inventory::default()
            });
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
        Ok(Inventory {
            latest: Some(CommittedSnapshot {
                id,
                generation: header.generation,
            }),
            max_sequence,
        })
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
        Ok(self
            .store
            .placement_inventory(
                chosen.source.id,
                Selection::Newer {
                    selected: SnapshotOrder::new(generation, chosen.captured_at_ms, sequence),
                    exclude: chosen.id,
                },
                check,
            )
            .await?
            .latest
            .map(|snapshot| snapshot.id))
    }
}
