//! Copies of sleeping sandboxes in the backup bucket.

use super::*;
use crate::backup::{
    sleep_copy::{
        Claim, CopyFile, CopyFolder, MARK_LIMIT, Mark, RECORD_LIMIT, Released, SleepRecord,
        StoredObject, Used, VERSION,
    },
    sleep_upload::LONGEST_COPY,
};
use aws_sdk_s3::types::ChecksumMode;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use sha2::{Digest, Sha256};

const PUT_ATTEMPTS: usize = 3;

/// Set before the first copy, and never removed. A cleaner that does not see it has no
/// copies to look for and sends no request for them.
const FIELD: &str = "sleep_copies";
const LAYOUT: u64 = 1;

impl Coordination {
    /// Whether the bucket can hold copies. An unknown layout stops a cleanup, because
    /// it could hold disk blocks that only a newer version can protect.
    pub(super) fn has_sleep_copies(&self) -> Result<bool, BackupError> {
        match self.extra.get(FIELD) {
            None => Ok(false),
            Some(layout) if layout.as_u64() == Some(LAYOUT) => Ok(true),
            Some(_) => Err(BackupError::Corrupt),
        }
    }
}

impl S3 {
    /// Tells every cleaner to look for copies. Must succeed before anything is uploaded.
    pub(in crate::backup) async fn announce_sleep_copies(&self) -> Result<(), BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        if self.read_coordination(&key).await?.0.has_sleep_copies()? {
            return Ok(());
        }
        self.update_coordination(|state| {
            if !state.has_sleep_copies()? {
                state
                    .extra
                    .insert(FIELD.to_owned(), serde_json::json!(LAYOUT));
                // A cleaner that already made its list has to look again.
                state.invalidate_inventory();
            }
            Ok(())
        })
        .await
    }

    /// The time that the ages in a listing are measured against.
    pub(in crate::backup) async fn storage_now(&self) -> Result<u64, BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        let coordination = self.read_coordination(&key).await?.0;
        coordination.storage_now_ms.ok_or(BackupError::Unavailable)
    }

    pub(in crate::backup) async fn put_sleep_file(
        &self,
        folder: &CopyFolder,
        file: CopyFile,
        data: Vec<u8>,
    ) -> Result<StoredObject, BackupError> {
        let stored = StoredObject {
            bytes: data.len() as u64,
            sha256: crate::backup::checksum(&data),
        };
        self.create_sleep_file(folder, file, data)
            .await
            .map_err(MutationError::backup_error)?;
        Ok(stored)
    }

    /// Succeeds only once the file is known to be in S3 with exactly this content.
    async fn create_sleep_file(
        &self,
        folder: &CopyFolder,
        file: CopyFile,
        data: Vec<u8>,
    ) -> Result<(), MutationError> {
        let key = format!("{}{}", self.prefix, folder.key(file));
        let content_type = match file {
            CopyFile::State | CopyFile::Pack(_) => "application/octet-stream",
            _ => "application/json",
        };
        let checksum = BASE64.encode(Sha256::digest(&data));
        for _ in 0..PUT_ATTEMPTS {
            let put = self
                .conditional_put_checked(
                    &key,
                    data.clone(),
                    content_type,
                    None,
                    None,
                    None,
                    Some(&checksum),
                )
                .await;
            let exists = match put {
                Ok(true) => return Ok(()),
                Ok(false) | Err(MutationError::Conflict) => true,
                // Nothing ever changes the file, so asking again is harmless.
                Err(MutationError::Unconfirmed) => false,
                Err(error) => return Err(error),
            };
            match self.get_object(&key, data.len()).await {
                Ok(object) if object.data == data => return Ok(()),
                Ok(_) | Err(BackupError::Corrupt) => return Err(MutationError::Refused),
                Err(_) if exists => return Err(MutationError::Unconfirmed),
                Err(_) => {}
            }
        }
        Err(MutationError::Unconfirmed)
    }

    /// The record of a copy, if it was finished.
    pub(in crate::backup) async fn sleep_record(
        &self,
        folder: &CopyFolder,
    ) -> Result<Option<SleepRecord>, BackupError> {
        let account = self.account.as_deref().ok_or(BackupError::Unavailable)?;
        let key = format!("{}{}", self.prefix, folder.key(CopyFile::Record));
        match self.get_object(&key, RECORD_LIMIT).await {
            Ok(object) => SleepRecord::decode(folder, account, &object.data).map(Some),
            Err(BackupError::Missing) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The record with exactly this digest. The digest and the record come from one answer,
    /// because a second one could have another content.
    pub(in crate::backup) async fn released_record(
        &self,
        folder: &CopyFolder,
        record_sha256: &str,
    ) -> Result<SleepRecord, BackupError> {
        let account = self.account.as_deref().ok_or(BackupError::Unavailable)?;
        let key = format!("{}{}", self.prefix, folder.key(CopyFile::Record));
        let data = self.get_object(&key, RECORD_LIMIT).await?.data;
        if crate::backup::checksum(&data) != record_sha256 {
            return Err(BackupError::Corrupt);
        }
        SleepRecord::decode(folder, account, &data)
    }

    /// Lets this server, and no other, wake the sandbox from a copy. It can be asked again
    /// at any time. `false` means that another server has the copy, for good.
    ///
    /// This needs no registration: a claim alone never lets a cleanup remove anything. So
    /// a sandbox can wake while a cleanup holds the lock.
    pub(in crate::backup) async fn claim_sleep_copy(
        &self,
        folder: &CopyFolder,
        claim: &Claim,
    ) -> Result<bool, BackupError> {
        let data = serde_json::to_vec(claim).map_err(|_| BackupError::Corrupt)?;
        let asked = self.create_sleep_file(folder, CopyFile::Claim, data).await;
        let Err(error) = asked else {
            return Ok(true);
        };
        // The answer can have been lost, or somebody was first. Only the file says which.
        let key = format!("{}{}", self.prefix, folder.key(CopyFile::Claim));
        match self.get_object(&key, MARK_LIMIT).await {
            Ok(found) => match Claim::decode(folder, &found.data) {
                Ok(found) if found == *claim => Ok(true),
                found => {
                    tracing::error!(sandbox = %folder.sandbox, copy = %folder.copy,
                        by = found.map_or_else(|_| "unknown".into(), |claim| claim.host_id),
                        "another server woke this sandbox from the backup storage");
                    Ok(false)
                }
            },
            Err(BackupError::Corrupt) => Ok(false),
            Err(_) => Err(error.backup_error()),
        }
    }

    /// One file of a copy, or one disk block, as it is stored.
    pub(in crate::backup) fn read_sleep_file(
        &self,
        key: &str,
        len: usize,
    ) -> impl Future<Output = Result<Vec<u8>, ReadFailure>> + Send + 'static + use<> {
        let (store, key) = (self.clone(), format!("{}{key}", self.prefix));
        async move { store.read_object(&key, len).await.map(|object| object.data) }
    }

    /// Says that S3 has the only copy of this sleep. Only after this succeeded may the server
    /// delete its own files. `proven` is called with the digest of the record once S3 is
    /// known to have all of it, and nothing is written unless it agrees.
    pub(in crate::backup) async fn release_sleep_copy(
        &self,
        folder: &CopyFolder,
        host_id: &str,
        proven: impl FnOnce(&str) -> bool,
    ) -> Result<(), BackupError> {
        // No cleanup holds the lock while this is registered, and nothing on the list of an
        // unfinished one is accepted. So no delete is on its way to what is checked here.
        let mut guard = self.transfer_as(Some(host_id)).await?;
        let released = guard.write_released(folder, host_id, proven).await;
        // Once this is confirmed, every cleanup has to list the bucket again.
        guard.release().await?;
        released
    }

    /// Whether S3 already has the release of this record.
    pub(in crate::backup) async fn is_released(
        &self,
        folder: &CopyFolder,
        record_sha256: &str,
    ) -> Result<bool, BackupError> {
        let key = format!("{}{}", self.prefix, folder.key(CopyFile::Released));
        match self.get_object(&key, MARK_LIMIT).await {
            Ok(found) => Ok(Released::decode(folder, &found.data)?.record_sha256 == record_sha256),
            Err(BackupError::Missing) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The sandbox ran again, so cleanup can remove this copy.
    pub(in crate::backup) async fn mark_sleep_used(
        &self,
        folder: &CopyFolder,
        used: &Used,
    ) -> Result<(), BackupError> {
        let data = serde_json::to_vec(used).map_err(|_| BackupError::Corrupt)?;
        self.put_sleep_file(folder, CopyFile::Used, data)
            .await
            .map(drop)
    }
}

impl S3 {
    /// Whether S3 has everything that the record names.
    pub(in crate::backup) async fn sleep_copy_complete(
        &self,
        folder: &CopyFolder,
        record: &SleepRecord,
    ) -> Result<bool, BackupError> {
        let files = self.sleep_files(folder, record);
        self.all_exist(files.map(|(key, stored)| (key, stored.bytes)))
            .await
    }

    /// Everything that the record names, by its key.
    fn sleep_files(
        &self,
        folder: &CopyFolder,
        record: &SleepRecord,
    ) -> impl Iterator<Item = (String, StoredObject)> {
        let key = |file| format!("{}{}", self.prefix, folder.key(file));
        let mut files = Vec::new();
        if let Some(memory) = &record.memory {
            let packs = (0..).zip(&memory.packs);
            files.extend(packs.map(|(index, pack)| (key(CopyFile::Pack(index)), pack.clone())));
            files.push((key(CopyFile::State), memory.state.clone()));
        }
        let blocks = self.chunks_of(&record.disk).zip(&record.disk.chunks);
        files.extend(blocks.map(|((key, bytes), chunk)| {
            let sha256 = chunk.sha256.clone();
            (key, StoredObject { bytes, sha256 })
        }));
        files.into_iter()
    }

    /// Whether S3 has exactly this content. S3 keeps the checksum that it compared with the
    /// data of an upload. A file that was uploaded without one is read.
    async fn has_content(&self, key: &str, wanted: &StoredObject) -> Result<bool, BackupError> {
        let head = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .checksum_mode(ChecksumMode::Enabled)
            .send()
            .await;
        let head = match head {
            Ok(head) => head,
            Err(error) if error.as_service_error().is_some_and(|e| e.is_not_found()) => {
                return Ok(false);
            }
            Err(_) => return Err(BackupError::Unavailable),
        };
        if head.content_length() != i64::try_from(wanted.bytes).ok() {
            return Err(BackupError::Corrupt);
        }
        let same = match head.checksum_sha256() {
            Some(checksum) => base64_checksum(&wanted.sha256).as_deref() == Some(checksum),
            None => {
                let data = self.get_object(key, wanted.bytes as usize).await?.data;
                crate::backup::checksum(&data) == wanted.sha256
            }
        };
        if !same {
            tracing::error!(
                key,
                "a file of a sleeping sandbox is damaged in the backup storage"
            );
            return Err(BackupError::Corrupt);
        }
        Ok(true)
    }
}

/// From the notation of the records to that of S3.
pub(super) fn base64_checksum(sha256: &str) -> Option<String> {
    compact_digest(sha256).map(|digest| BASE64.encode(digest))
}

impl Guard<'_> {
    /// Whether S3 has everything that the record names. No cleanup can remove any of it
    /// while the guard is held.
    pub(in crate::backup) async fn sleep_copy_complete(
        &self,
        folder: &CopyFolder,
        record: &SleepRecord,
    ) -> Result<bool, BackupError> {
        self.store.sleep_copy_complete(folder, record).await
    }

    /// Like `sleep_copy_complete`, with a proof of the content.
    async fn sleep_copy_proven(
        &self,
        folder: &CopyFolder,
        record: &SleepRecord,
    ) -> Result<bool, BackupError> {
        let files = self.store.sleep_files(folder, record);
        all_true(files.map(|(key, stored)| {
            let store = self.store.clone();
            async move { store.has_content(&key, &stored).await }
        }))
        .await
    }

    fn sleep_key(&self, folder: &CopyFolder, file: CopyFile) -> String {
        format!("{}{}", self.store.prefix, folder.key(file))
    }

    /// A backup can be made again. The only copy of a sleep cannot, so for that even the
    /// deletes of cleanups before this version count.
    async fn every_cleanup_listed_its_deletes(&self) -> Result<bool, BackupError> {
        if self.pending_deletes.complete {
            return Ok(true);
        }
        let marker = format!("{}{}", self.store.prefix, gc::CLEANUP_STARTED);
        Ok(!self.store.cleanup_object_exists(&marker).await?)
    }

    async fn write_released(
        &mut self,
        folder: &CopyFolder,
        host_id: &str,
        proven: impl FnOnce(&str) -> bool,
    ) -> Result<(), BackupError> {
        let account = self
            .store
            .account
            .as_deref()
            .ok_or(BackupError::Unavailable)?;
        let key = self.sleep_key(folder, CopyFile::Record);
        let stored = self.store.get_object(&key, RECORD_LIMIT).await?.data;
        let record = SleepRecord::decode(folder, account, &stored)?;
        let marks = [CopyFile::Record, CopyFile::Released].map(|file| self.sleep_key(folder, file));
        let files = self.store.sleep_files(folder, &record).map(|(key, _)| key);
        if self.pending_deletes.include(files.chain(marks))
            || !self.every_cleanup_listed_its_deletes().await?
        {
            tracing::warn!(
                ?folder,
                "an unfinished cleanup may still delete a file of this sleeping sandbox; it stays on this server"
            );
            return Err(BackupError::UnfinishedCleanup);
        }
        // After this the server can delete its own files, so their size is not enough.
        if !self.sleep_copy_proven(folder, &record).await? {
            return Err(BackupError::Corrupt);
        }
        let record_sha256 = crate::backup::checksum(&stored);
        if !proven(&record_sha256) {
            return Err(BackupError::Busy);
        }
        let released = Released {
            version: VERSION,
            copy: folder.copy,
            host_id: host_id.to_owned(),
            record_sha256,
        };
        let data = serde_json::to_vec(&released).map_err(|_| BackupError::Corrupt)?;
        // A cleanup that made its list before this must not use it any more.
        self.needs_inventory_rescan = true;
        let created = self
            .store
            .create_sleep_file(folder, CopyFile::Released, data)
            .await;
        self.finish_mutation(created)
    }

    /// Finishes a copy, once S3 has everything that the record names.
    pub(in crate::backup) async fn commit_sleep(
        &mut self,
        folder: &CopyFolder,
        record: &SleepRecord,
        started_at_ms: u64,
    ) -> Result<(), BackupError> {
        // Cleanup may have begun to remove the files of a copy that took too long.
        let now = self.store.storage_now().await?;
        if u128::from(now.abs_diff(started_at_ms)) > LONGEST_COPY.as_millis() {
            return Err(BackupError::Unavailable);
        }
        let account = self.store.account.as_deref();
        let data = record.encode(folder, account.ok_or(BackupError::Unavailable)?)?;
        // No cleanup runs from here on, so nothing can go between this check and the record.
        if !self.sleep_copy_complete(folder, record).await? {
            return Err(BackupError::Unavailable);
        }
        // A cleaner with an older list does not know that this copy needs its blocks.
        self.needs_inventory_rescan = true;
        let created = self
            .store
            .create_sleep_file(folder, CopyFile::Record, data)
            .await;
        self.finish_mutation(created)?;
        match self.store.sleep_record(folder).await? {
            Some(stored) if stored == *record => Ok(()),
            _ => Err(BackupError::Corrupt),
        }
    }
}
