//! Which copies of sleeping sandboxes a cleanup may remove.
//!
//! Age alone is never a reason: a sandbox may sleep for as long as its lifetime allows,
//! and this can be its only copy.

use super::*;
use crate::backup::sleep_copy::{
    Claim, CopyFile, CopyFolder, MARK_LIMIT, Mark, RECORD_LIMIT, Released, SLEEP, SleepRecord, Used,
};
use std::collections::BTreeMap;

/// What this cleaner knows about sleeping sandboxes in the storage. A manager asks for it
/// before a server may send its first one there, because an older cleaner could remove disk
/// blocks that only they need. Raise it with every change after which an older cleaner must
/// not touch the storage any more.
///
/// 1: copies, releases and claims, the locks of stopped cleaners, and expiry marks of
/// servers without backups.
pub const SLEEP_STORAGE_VERSION: u32 = 1;

pub(super) struct SleepCopy {
    folder: CopyFolder,
    files: BTreeMap<CopyFile, CleanupObject>,
    record: Option<Arc<SleepFile>>,
}

pub(super) enum SleepFile {
    Record {
        parked_at_ms: u64,
        chunks: CachedReferences,
    },
    Mark,
}

pub(super) struct Removal<'a> {
    pub(super) objects: Vec<&'a CleanupObject>,
    pub(super) reason: CleanupReason,
}

/// The record goes after the memory, and the marks go last. Whatever an interrupted
/// cleanup leaves behind still shows why it can go.
pub(super) fn delete_step(key: &str) -> u8 {
    match key.rsplit('/').next() {
        Some("record.json" | "released.json") => 2,
        Some("claim.json" | "used.json") => 3,
        _ => 1,
    }
}

impl SleepCopy {
    fn has(&self, file: CopyFile) -> bool {
        self.files.contains_key(&file)
    }

    fn parked_at_ms(&self) -> Option<u64> {
        match self.record.as_deref() {
            Some(SleepFile::Record { parked_at_ms, .. }) => Some(*parked_at_ms),
            _ => None,
        }
    }

    pub(super) fn objects(&self) -> impl Iterator<Item = &CleanupObject> {
        self.files.values()
    }

    pub(super) async fn chunks(&self) -> Result<Cow<'_, [[u8; 32]]>, BackupError> {
        match self.record.as_deref() {
            Some(SleepFile::Record { chunks, .. }) => chunks.read().await,
            _ => Ok(Cow::Borrowed(&[])),
        }
    }

    /// A sandbox that fell asleep after it was marked as expired had its lifetime extended.
    pub(super) fn check_expiry(&self, retired: &mut Retired) {
        if let Some(record) = self.files.get(&CopyFile::Record) {
            retired.check_expiry(
                self.folder.sandbox,
                self.folder.generation,
                record.modified_at_ms,
            );
        }
    }

    /// S3 has the only copy, and no server has said that the sandbox runs again. A server
    /// with a claim may still be downloading, or may need to begin again after a crash.
    fn only_copy(&self) -> bool {
        self.has(CopyFile::Released) && !(self.has(CopyFile::Claim) && self.has(CopyFile::Used))
    }
}

/// `ended` has every deleted or expired sandbox, `retired` only those whose backups
/// have been kept for long enough since.
pub(super) fn removals<'a>(
    copies: &'a [SleepCopy],
    ended: &Retired,
    retired: &Retired,
    now: i64,
) -> Result<Vec<Removal<'a>>, BackupError> {
    // The last sleep of each sandbox, and the last one that it woke from.
    let mut newest = HashMap::<(Uuid, NonZeroU64), (u64, u64)>::new();
    for copy in copies {
        if let Some(parked) = copy.parked_at_ms() {
            let (last, woken) = newest
                .entry((copy.folder.sandbox, copy.folder.generation))
                .or_default();
            *last = parked.max(*last);
            if copy.has(CopyFile::Used) && !copy.only_copy() {
                *woken = parked.max(*woken);
            }
        }
    }
    let mut removals = Vec::new();
    for copy in copies {
        let CopyFolder {
            sandbox,
            generation,
            ..
        } = copy.folder;
        let all = |reason| {
            Some(Removal {
                objects: copy.objects().collect(),
                reason,
            })
        };
        let removal = match ended.reason(sandbox, generation) {
            Some(CleanupReason::Expired)
                if copy.record.is_some()
                    && !retired.contains(sandbox, generation)
                    && !ended.without_backups.contains(&(sandbox, generation)) =>
            {
                // The files of an expired sandbox are kept as long as its backups. Without
                // backups they were only needed for the sleep.
                let objects: Vec<_> = copy
                    .files
                    .iter()
                    .filter(|(file, _)| matches!(file, CopyFile::State | CopyFile::Pack(_)))
                    .map(|(_, object)| object)
                    .collect();
                (!objects.is_empty()).then_some(Removal {
                    objects,
                    reason: CleanupReason::Expired,
                })
            }
            Some(reason) => all(reason),
            None => match copy.parked_at_ms() {
                // Never removed, whatever else the bucket says.
                Some(_) if copy.only_copy() => None,
                Some(parked) => {
                    let (last, woken) = newest[&(sandbox, generation)];
                    (copy.has(CopyFile::Used) || parked < last || parked <= woken)
                        .then(|| all(CleanupReason::RetentionSchedule))
                        .flatten()
                }
                None if copy.has(CopyFile::Claim) || copy.has(CopyFile::Used) => {
                    all(CleanupReason::RetentionSchedule)
                }
                None if copy.has(CopyFile::Released) => {
                    tracing::error!(folder = ?copy.folder, "the only copy of a sleeping sandbox has lost its record");
                    return Err(BackupError::Corrupt);
                }
                None => copy
                    .objects()
                    .all(|object| object.modified_at_ms < now.saturating_sub(ORPHAN_GRACE_MS))
                    .then(|| all(CleanupReason::RetentionSchedule))
                    .flatten(),
            },
        };
        removals.extend(removal);
    }
    Ok(removals)
}

impl S3 {
    /// "Create folder" on the S3 website stores an empty object with the name of the folder.
    pub(in crate::backup::s3) fn empty_folder(
        &self,
        listed: &aws_sdk_s3::types::Object,
        folder: &str,
    ) -> bool {
        let name = listed.key().and_then(|key| key.strip_prefix(&self.prefix));
        name == Some(folder) && listed.size() == Some(0)
    }

    pub(super) async fn sleep_copies(
        &self,
        cache: &mut ManifestCache,
    ) -> Result<Vec<SleepCopy>, BackupError> {
        let mut copies = BTreeMap::<CopyFolder, BTreeMap<CopyFile, CleanupObject>>::new();
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(format!("{}{SLEEP}", self.prefix))
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            // Without the list, a cleanup could remove disk blocks that only these copies
            // need. So it removes nothing at all.
            let page = page.map_err(|error| {
                let code = error.as_service_error().and_then(ProvideErrorMetadata::code);
                tracing::error!(?code, "backup cleanup stopped: it could not list the copies of sleeping sandboxes. It needs the rights to list, read and delete sleep/");
                BackupError::Unavailable
            })?;
            for listed in page.contents() {
                if self.empty_folder(listed, SLEEP) {
                    continue;
                }
                let object = CleanupObject::listed(listed, CleanupKind::Sleep)?;
                let Some((folder, file)) = object
                    .key
                    .strip_prefix(&self.prefix)
                    .and_then(CopyFolder::parse)
                else {
                    tracing::error!(key = %object.key, "unknown file among sleeping sandboxes");
                    return Err(BackupError::Corrupt);
                };
                copies.entry(folder).or_default().insert(file, object);
            }
        }
        // A record or mark of a newer version can mean something that this version
        // would get wrong, so each of them is read before anything is removed.
        let mut known = std::mem::take(&mut cache.sleep_files);
        let mut tasks = JoinSet::new();
        for (folder, files) in &copies {
            for (file, object) in files {
                if matches!(file, CopyFile::State | CopyFile::Pack(_)) {
                    continue;
                }
                if let Some(read) = known.remove(object) {
                    cache.sleep_files.insert(object.clone(), read);
                    continue;
                }
                let (store, directory) = (self.clone(), cache.directory.path().to_owned());
                let (folder, file, object) = (*folder, *file, object.clone());
                tasks.spawn(async move {
                    let read = store.sleep_file(&folder, file, &object, &directory).await;
                    if let Err(error) = &read {
                        tracing::error!(key = %object.key, ?error, "backup cleanup could not read a sleeping sandbox");
                    }
                    read.map(|read| (object, Arc::new(read)))
                });
                if tasks.len() >= INVENTORY_CONCURRENCY {
                    let read = tasks.join_next().await.ok_or(BackupError::Unavailable)?;
                    let (object, read) = read.map_err(|_| BackupError::Unavailable)??;
                    cache.sleep_files.insert(object, read);
                }
            }
        }
        while let Some(read) = tasks.join_next().await {
            let (object, read) = read.map_err(|_| BackupError::Unavailable)??;
            cache.sleep_files.insert(object, read);
        }
        Ok(copies
            .into_iter()
            .map(|(folder, files)| SleepCopy {
                folder,
                record: files
                    .get(&CopyFile::Record)
                    .and_then(|object| cache.sleep_files.get(object).cloned()),
                files,
            })
            .collect())
    }

    async fn sleep_file(
        &self,
        folder: &CopyFolder,
        file: CopyFile,
        listed: &CleanupObject,
        cache: &std::path::Path,
    ) -> Result<SleepFile, BackupError> {
        let limit = match file {
            CopyFile::Record => RECORD_LIMIT,
            _ => MARK_LIMIT,
        };
        // Another cleaner can remove it after the listing. The caller then starts again.
        let object = self
            .get_object(&listed.key, limit)
            .await
            .map_err(|error| match error {
                BackupError::Missing => BackupError::Busy,
                error => error,
            })?;
        if object.etag.as_ref() != Some(&listed.etag) {
            return Err(BackupError::Busy);
        }
        let data = &object.data;
        match file {
            CopyFile::Record => {
                let account = self.account.as_deref().ok_or(BackupError::Corrupt)?;
                let record = SleepRecord::decode(folder, account, data)?;
                return Ok(SleepFile::Record {
                    parked_at_ms: record.parked_at_ms,
                    chunks: CachedReferences::save(cache, &record.disk).await?,
                });
            }
            CopyFile::Released => drop(Released::decode(folder, data)?),
            CopyFile::Claim => drop(Claim::decode(folder, data)?),
            CopyFile::Used => drop(Used::decode(folder, data)?),
            CopyFile::State | CopyFile::Pack(_) => {}
        }
        Ok(SleepFile::Mark)
    }
}

#[cfg(test)]
mod tests;
