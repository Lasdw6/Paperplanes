//! Copies of sleeping sandboxes in the backup bucket.

use super::*;
use crate::backup::{
    sleep_copy::{
        CopyFile, CopyFolder, RECORD_LIMIT, Released, SleepRecord, StoredObject, Used, VERSION,
    },
    sleep_upload::LONGEST_COPY,
};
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

    /// Says that S3 has the only copy of this sleep. Only after this returned the record may
    /// the server delete its own files.
    #[allow(dead_code)] // Servers still keep their files.
    pub(in crate::backup) async fn release_sleep_copy(
        &self,
        folder: &CopyFolder,
        host_id: &str,
    ) -> Result<SleepRecord, BackupError> {
        // No cleanup holds the lock while this is registered, and nothing on the list of an
        // unfinished one is accepted. So no delete is on its way to what is checked here.
        let mut guard = self.transfer_as(Some(host_id)).await?;
        let released = guard.write_released(folder, host_id).await;
        // Once this is confirmed, every cleanup has to list the bucket again.
        guard.release().await?;
        released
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
    /// Everything that the record names, with the sizes.
    fn sleep_files(
        &self,
        folder: &CopyFolder,
        record: &SleepRecord,
    ) -> impl Iterator<Item = (String, u64)> {
        let key = |file| format!("{}{}", self.prefix, folder.key(file));
        let mut files = Vec::new();
        if let Some(memory) = &record.memory {
            let packs = (0..).zip(&memory.packs);
            files.extend(packs.map(|(index, pack)| (key(CopyFile::Pack(index)), pack.bytes)));
            files.push((key(CopyFile::State), memory.state.bytes));
        }
        files.extend(self.chunks_of(&record.disk));
        files.into_iter()
    }
}

impl Guard<'_> {
    /// Whether S3 has everything that the record names. No cleanup can remove any of it
    /// while the guard is held.
    pub(in crate::backup) async fn sleep_copy_complete(
        &self,
        folder: &CopyFolder,
        record: &SleepRecord,
    ) -> Result<bool, BackupError> {
        self.store
            .all_exist(self.store.sleep_files(folder, record))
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
    ) -> Result<SleepRecord, BackupError> {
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
        if !self.sleep_copy_complete(folder, &record).await? {
            return Err(BackupError::Corrupt);
        }
        let released = Released {
            version: VERSION,
            copy: folder.copy,
            host_id: host_id.to_owned(),
            record_sha256: crate::backup::checksum(&stored),
        };
        let data = serde_json::to_vec(&released).map_err(|_| BackupError::Corrupt)?;
        // A cleanup that made its list before this must not use it any more.
        self.needs_inventory_rescan = true;
        let created = self
            .store
            .create_sleep_file(folder, CopyFile::Released, data)
            .await;
        self.finish_mutation(created)?;
        Ok(record)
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
