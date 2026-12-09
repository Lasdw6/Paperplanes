use super::{Config, MANIFEST_LIMIT, Manifest};
use aws_config::{BehaviorVersion, Region, retry::RetryConfig, timeout::TimeoutConfig};
use aws_sdk_s3::{
    Client,
    config::{RequestChecksumCalculation, ResponseChecksumValidation},
    primitives::ByteStream,
    types::ServerSideEncryption,
};
use pp_api::{BackupError, StateSnapshots};
use std::{collections::HashSet, time::Duration};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

const OP_TIMEOUT: Duration = Duration::from_secs(15);
const MANIFESTS: &str = "manifests/";
const CHUNKS: &str = "chunks/";
const ORPHAN_GRACE_MS: i64 = 86_400_000;

pub(super) struct S3 {
    client: Client,
    bucket: String,
    prefix: String,
    encryption: Encryption,
}

pub(super) enum Encryption {
    Aes256,
    Bucket,
    Kms(String),
}

impl S3 {
    pub(super) async fn new(config: Config) -> Self {
        let aws = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(config.region))
            .retry_config(RetryConfig::standard().with_max_attempts(2))
            .timeout_config(
                TimeoutConfig::builder()
                    .connect_timeout(Duration::from_secs(3))
                    .operation_attempt_timeout(Duration::from_secs(6))
                    .operation_timeout(OP_TIMEOUT)
                    .build(),
            )
            .load()
            .await;
        let mut s3 = aws_sdk_s3::config::Builder::from(&aws)
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
        if let Some(endpoint) = config.endpoint {
            s3 = s3.endpoint_url(endpoint).force_path_style(true);
        }
        Self {
            client: Client::from_conf(s3.build()),
            bucket: config.bucket,
            prefix: format!("{}/v1/", config.prefix),
            encryption: config.encryption,
        }
    }

    fn manifest_key(&self, id: Uuid) -> String {
        format!("{}{MANIFESTS}{id}.json", self.prefix)
    }

    fn chunk_key(&self, digest: &str) -> String {
        format!("{}{CHUNKS}{digest}", self.prefix)
    }

    async fn put(
        &self,
        key: &str,
        data: Vec<u8>,
        content_type: &'static str,
    ) -> Result<bool, BackupError> {
        let put = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .if_none_match("*")
            .content_type(content_type)
            .body(ByteStream::from(data));
        let put = match &self.encryption {
            Encryption::Bucket => put,
            Encryption::Aes256 => put.server_side_encryption(ServerSideEncryption::Aes256),
            Encryption::Kms(key) => put
                .server_side_encryption(ServerSideEncryption::AwsKms)
                .ssekms_key_id(key),
        };
        match put.send().await {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|r| r.status().as_u16() == 412) =>
            {
                Ok(false)
            }
            Err(_) => Err(BackupError::Unavailable),
        }
    }

    async fn get(&self, key: &str, limit: usize) -> Result<Vec<u8>, BackupError> {
        tokio::time::timeout(OP_TIMEOUT, async {
            let object = self
                .client
                .get_object()
                .bucket(&self.bucket)
                .key(key)
                .send()
                .await
                .map_err(|error| {
                    if error.as_service_error().is_some_and(|e| e.is_no_such_key()) {
                        BackupError::Missing
                    } else {
                        BackupError::Unavailable
                    }
                })?;
            if object
                .content_length()
                .is_some_and(|len| len > limit as i64)
            {
                return Err(BackupError::Corrupt);
            }
            let mut data = Vec::new();
            object
                .body
                .into_async_read()
                .take(limit as u64 + 1)
                .read_to_end(&mut data)
                .await
                .map_err(|_| BackupError::Unavailable)?;
            if data.len() > limit {
                return Err(BackupError::Corrupt);
            }
            Ok(data)
        })
        .await
        .map_err(|_| BackupError::Unavailable)?
    }

    pub(super) async fn put_chunk(&self, digest: &str, data: Vec<u8>) -> Result<bool, BackupError> {
        let key = self.chunk_key(digest);
        let head = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(&key)
            .send()
            .await;
        match head {
            Ok(head) if head.content_length() == Some(data.len() as i64) => Ok(false),
            Ok(_) => Err(BackupError::Corrupt),
            Err(error) if error.as_service_error().is_some_and(|e| e.is_not_found()) => {
                self.put(&key, data, "application/octet-stream").await
            }
            Err(_) => Err(BackupError::Unavailable),
        }
    }

    pub(super) async fn get_chunk(&self, digest: &str, len: usize) -> Result<Vec<u8>, BackupError> {
        self.get(&self.chunk_key(digest), len)
            .await
            .map_err(|error| match error {
                BackupError::Missing => BackupError::Corrupt,
                error => error,
            })
    }

    pub(super) async fn commit(&self, manifest: &Manifest) -> Result<(), BackupError> {
        let key = self.manifest_key(manifest.id);
        let json = serde_json::to_vec(manifest).map_err(|_| BackupError::Corrupt)?;
        if json.len() > MANIFEST_LIMIT {
            return Err(BackupError::Limit);
        }
        if self.put(&key, json, "application/json").await == Ok(true) {
            return Ok(());
        }
        // A dropped response may follow a committed write.
        if self.manifest(manifest.id).await.as_ref() == Ok(manifest) {
            return Ok(());
        }
        Err(BackupError::Unavailable)
    }

    pub(super) async fn manifest(&self, id: Uuid) -> Result<Manifest, BackupError> {
        let data = self.get(&self.manifest_key(id), MANIFEST_LIMIT).await?;
        let manifest: Manifest = serde_json::from_slice(&data).map_err(|_| BackupError::Corrupt)?;
        manifest.validate(id)?;
        Ok(manifest)
    }

    pub(super) async fn list(&self, cursor: Option<String>) -> Result<StateSnapshots, BackupError> {
        let page = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(format!("{}{MANIFESTS}", self.prefix))
            .max_keys(100)
            .set_continuation_token(cursor)
            .send()
            .await
            .map_err(|_| BackupError::Unavailable)?;
        Ok(StateSnapshots {
            items: page
                .contents()
                .iter()
                .filter_map(|obj| self.manifest_id(obj.key()?))
                .collect(),
            cursor: page.next_continuation_token().map(str::to_owned),
        })
    }

    fn manifest_id(&self, key: &str) -> Option<Uuid> {
        let id: Uuid = key
            .strip_prefix(&self.prefix)?
            .strip_prefix(MANIFESTS)?
            .strip_suffix(".json")?
            .parse()
            .ok()?;
        (self.manifest_key(id) == key).then_some(id)
    }

    pub(super) async fn gc(
        &self,
        now_ms: i64,
        retention_days: u16,
        apply: bool,
    ) -> Result<super::GarbageCollection, BackupError> {
        // Read and validate every manifest before any deletions. Operators
        // must exclude writers and restores while this scans the prefix.
        let cutoff = now_ms.saturating_sub(i64::from(retention_days) * ORPHAN_GRACE_MS);
        let mut reachable = HashSet::new();
        let mut expired = Vec::new();
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(format!("{}{MANIFESTS}", self.prefix))
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|_| BackupError::Unavailable)?;
            for object in page.contents() {
                let key = object.key().ok_or(BackupError::Corrupt)?;
                let id = self.manifest_id(key).ok_or(BackupError::Corrupt)?;
                let manifest = self.manifest(id).await?;
                if object
                    .last_modified()
                    .and_then(|at| at.to_millis().ok())
                    .is_some_and(|at| at < cutoff)
                {
                    expired.push(key.to_owned());
                } else {
                    reachable.extend(manifest.chunks.into_iter().map(|chunk| chunk.sha256));
                }
            }
        }
        if apply {
            for key in &expired {
                self.delete(key).await?;
            }
        }
        let mut garbage = 0;
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(format!("{}{CHUNKS}", self.prefix))
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|_| BackupError::Unavailable)?;
            for object in page.contents() {
                let key = object.key().ok_or(BackupError::Corrupt)?;
                let digest = key
                    .strip_prefix(&self.prefix)
                    .and_then(|key| key.strip_prefix(CHUNKS))
                    .ok_or(BackupError::Corrupt)?;
                if super::valid_digest(digest)
                    && !reachable.contains(digest)
                    && object
                        .last_modified()
                        .and_then(|at| at.to_millis().ok())
                        .is_some_and(|at| at < now_ms.saturating_sub(ORPHAN_GRACE_MS))
                {
                    if apply {
                        self.delete(key).await?;
                    }
                    garbage += 1;
                }
            }
        }
        Ok(super::GarbageCollection {
            expired_manifests: expired.len(),
            unreferenced_chunks: garbage,
            applied: apply,
        })
    }

    async fn delete(&self, key: &str) -> Result<(), BackupError> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map(drop)
            .map_err(|_| BackupError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{BackupService, CHUNK, MIB, Policy, checksum, tests::manifest};
    use pp_api::{BackupStatus, RecoveryErrorClass};
    use pp_vmm::CreateCheck;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[tokio::test]
    #[ignore = "requires the MinIO service and PP_BACKUP_* settings"]
    async fn minio_state_backup_round_trip() {
        let config = Config::from_env()
            .unwrap()
            .expect("configure the test bucket");
        let store = S3::new(config).await;
        store
            .client
            .create_bucket()
            .bucket(&store.bucket)
            .send()
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || {
            let service = BackupService::new(Some(store), Policy::default(), 1024 * MIB);
            let handle = tokio::runtime::Handle::current();
            let store = service.store().unwrap();
            let mut disk = tempfile::tempfile().unwrap();
            let mut first = manifest();
            disk.set_len(first.disk.bytes).unwrap();
            disk.write_all(b"sandbox root file").unwrap();
            disk.seek(SeekFrom::Start(3 * CHUNK + 42)).unwrap();
            disk.write_all(b"last partial chunk").unwrap();
            disk.sync_all().unwrap();

            // A chunk written before a failed or interrupted upload is invisible.
            let orphan = checksum(b"uncommitted");
            assert_eq!(
                handle.block_on(store.put_chunk(&orphan, b"uncommitted".to_vec())),
                Ok(true)
            );
            assert!(service.list(None).unwrap().items.is_empty());
            assert_eq!(service.lookup(first.id), Err(BackupError::Missing));

            service.upload(&mut disk, &mut first).unwrap();
            assert_eq!(
                first
                    .chunks
                    .iter()
                    .map(|chunk| chunk.index)
                    .collect::<Vec<_>>(),
                [0, 3]
            );
            assert_eq!(first.uploaded_bytes, CHUNK + MIB);
            let summary = service.lookup(first.id).unwrap();
            assert_eq!(summary.status, BackupStatus::Complete);
            assert_eq!(summary.source.labels["project"], "build-cache");

            let mut repeat = manifest();
            service.upload(&mut disk, &mut repeat).unwrap();
            assert_eq!(repeat.uploaded_bytes, 0);
            assert_eq!(repeat.chunks, first.chunks);
            assert_eq!(service.list(None).unwrap().items.len(), 2);
            let encrypted = handle
                .block_on(
                    store
                        .client
                        .head_object()
                        .bucket(&store.bucket)
                        .key(store.manifest_key(first.id))
                        .send(),
                )
                .unwrap();
            assert_eq!(
                encrypted.server_side_encryption(),
                Some(&ServerSideEncryption::Aes256)
            );

            let mut recovered = tempfile::tempfile().unwrap();
            service
                .download(&mut recovered, &first, CreateCheck::default())
                .unwrap();
            let read = |file: &mut std::fs::File| {
                file.rewind().unwrap();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                bytes
            };
            assert_eq!(read(&mut recovered), read(&mut disk));

            let later = pp_vmm::unix_millis().unwrap() as i64 + 2 * ORPHAN_GRACE_MS;
            let dry_run = handle.block_on(store.gc(later, 30, false)).unwrap();
            assert_eq!(dry_run.unreferenced_chunks, 1);
            assert_eq!(
                handle.block_on(store.get_chunk(&orphan, 11)).unwrap(),
                b"uncommitted"
            );
            handle.block_on(store.gc(later, 30, true)).unwrap();
            assert_eq!(
                handle.block_on(store.get_chunk(&orphan, 11)),
                Err(BackupError::Corrupt)
            );
            assert_eq!(service.list(None).unwrap().items.len(), 2);
            let key = store.chunk_key(&first.chunks[0].sha256);
            handle.block_on(store.delete(&key)).unwrap();
            assert_eq!(
                handle.block_on(store.put(
                    &key,
                    vec![42; CHUNK as usize],
                    "application/octet-stream"
                )),
                Ok(true)
            );
            let mut rejected = tempfile::tempfile().unwrap();
            let failed = service.download(&mut rejected, &first, CreateCheck::default());
            assert_eq!(failed, Err(BackupError::Corrupt));
            service.record(failed, RecoveryErrorClass::Backup);
            assert!(service.status().1.degraded);
            let expire = handle.block_on(store.gc(later, 1, true)).unwrap();
            assert_eq!(expire.expired_manifests, 2);
            assert_eq!(expire.unreferenced_chunks, 2);
            assert!(service.list(None).unwrap().items.is_empty());
        })
        .await
        .unwrap();
    }
}
