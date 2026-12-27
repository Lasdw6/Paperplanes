//! Run the snapshot and restore storage path in an isolated, file-backed sandbox.

use super::*;
use crate::backup::{BackupSelfTest, BackupSelfTestFailure, CHUNK, Chunk, checksum, verify_chunk};
use std::io::{Read, Write};

const SWEEP_GRACE_MS: i64 = 15 * 60 * 1000;

impl S3 {
    pub(super) fn self_test_prefix(&self) -> String {
        format!("{}self-test/{}/", self.prefix, self.host_id)
    }

    pub(in crate::backup) async fn test_backup(&self) -> BackupSelfTest {
        use BackupSelfTestFailure::*;
        let task = format!("{}{}/", self.self_test_prefix(), Uuid::new_v4());
        let marker = format!("{task}pending");
        let manifest = format!("{task}manifest.json");
        let chunk = format!("{task}chunk");
        let checked = tokio::time::timeout(
            Duration::from_secs(20),
            self.round_trip_fixture(&marker, &manifest, &chunk),
        )
        .await
        .unwrap_or(Err(Timeout));
        let cleanup = tokio::time::timeout(Duration::from_secs(10), async {
            for key in [&manifest, &chunk, &marker] {
                self.delete(key).await.map_err(probe_mutation_error)?;
            }
            Ok(())
        })
        .await
        .unwrap_or(Err(Timeout));
        match checked.and(cleanup) {
            Ok(()) => BackupSelfTest::Passed,
            Err(reason) => BackupSelfTest::Failed { reason },
        }
    }

    async fn round_trip_fixture(
        &self,
        marker: &str,
        manifest_key: &str,
        chunk_key: &str,
    ) -> Result<(), BackupSelfTestFailure> {
        use BackupSelfTestFailure::*;
        let profile = pp_profile::built_in_profiles()
            .map_err(|_| LocalIo)?
            .into_iter()
            .next()
            .ok_or(LocalIo)?;
        let now = pp_vmm::unix_millis().map_err(|_| LocalIo)?;
        let sandbox = SandboxFixture::new()?;
        let data = sandbox.capture()?;
        let source = pp_api::Sandbox {
            id: Uuid::new_v4(),
            labels: Default::default(),
            profile_id: profile.id.clone(),
            template_id: profile.id.clone(),
            node_id: self.host_id.clone(),
            state: pp_api::SandboxState::Paused,
            created_at_ms: now,
        };
        let id = Uuid::new_v4();
        let expected = Manifest {
            version: 1,
            id,
            account_id: self.account.clone(),
            source,
            guest: profile.guest,
            captured_at_ms: now,
            disk: pp_vmm::DiskLayout {
                bytes: data.len() as u64,
                base_sha256: None,
            },
            chunks: vec![Chunk {
                index: 0,
                sha256: checksum(&data),
            }],
            uploaded_bytes: data.len() as u64,
        };
        // The diagnostic namespace cannot collide with production chunks or manifests.
        let encoded = serde_json::to_vec(&expected).map_err(|_| LocalIo)?;
        for (key, contents, content_type) in [
            (marker, Vec::new(), "application/octet-stream"),
            (chunk_key, data, "application/octet-stream"),
            (manifest_key, encoded, "application/json"),
        ] {
            if !self
                .conditional_put(key, contents, content_type, None, Some(INITIAL_GENERATION))
                .await
                .map_err(probe_mutation_error)?
            {
                return Err(StorageUnreachable);
            }
        }
        let bytes = self.read_fixture(manifest_key, MANIFEST_LIMIT).await?;
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| RestoreMismatch)?;
        manifest.validate(id).map_err(|_| RestoreMismatch)?;
        if manifest != expected {
            return Err(RestoreMismatch);
        }
        let data = self.read_fixture(chunk_key, CHUNK as usize).await?;
        verify_chunk(
            &data,
            manifest.disk.bytes as usize,
            &manifest.chunks[0].sha256,
        )
        .map_err(|_| RestoreMismatch)?;
        sandbox.compare_restore(&data)
    }

    async fn read_fixture(&self, key: &str, max: usize) -> Result<Vec<u8>, BackupSelfTestFailure> {
        use BackupSelfTestFailure::*;
        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(
                |error| match error.raw_response().map(|r| r.status().as_u16()) {
                    Some(401 | 403) => AccessDenied,
                    _ => StorageUnreachable,
                },
            )?;
        let mut bytes = Vec::new();
        response
            .body
            .into_async_read()
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| StorageUnreachable)?;
        if bytes.len() > max {
            return Err(RestoreMismatch);
        }
        Ok(bytes)
    }

    pub(in crate::backup) async fn sweep_self_tests(&self, now_ms: i64) -> Result<(), BackupError> {
        let page = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(format!("{}self-test/", self.prefix))
            .max_keys(64)
            .send()
            .await
            .map_err(|_| BackupError::Unavailable)?;
        for item in page.contents() {
            if let Some(key) = item.key()
                && item
                    .last_modified()
                    .and_then(|time| time.to_millis().ok())
                    .is_some_and(|at| at <= now_ms.saturating_sub(SWEEP_GRACE_MS))
            {
                self.delete(key)
                    .await
                    .map_err(MutationError::backup_error)?;
            }
        }
        Ok(())
    }
}

fn probe_mutation_error(error: MutationError) -> BackupSelfTestFailure {
    match error {
        MutationError::Denied => BackupSelfTestFailure::AccessDenied,
        _ => BackupSelfTestFailure::StorageUnreachable,
    }
}

struct SandboxFixture {
    scratch: tempfile::TempDir,
    expected: Vec<u8>,
}

impl SandboxFixture {
    fn new() -> Result<Self, BackupSelfTestFailure> {
        use ring::rand::{SecureRandom, SystemRandom};
        let scratch = tempfile::tempdir().map_err(|_| BackupSelfTestFailure::LocalIo)?;
        let mut expected = vec![0; 4096];
        SystemRandom::new()
            .fill(&mut expected)
            .map_err(|_| BackupSelfTestFailure::LocalIo)?;
        let mut source = std::fs::File::create(scratch.path().join("disk"))
            .map_err(|_| BackupSelfTestFailure::LocalIo)?;
        source
            .write_all(&expected)
            .map_err(|_| BackupSelfTestFailure::LocalIo)?;
        source
            .set_len(crate::backup::MIB)
            .map_err(|_| BackupSelfTestFailure::LocalIo)?;
        Ok(Self { scratch, expected })
    }

    fn capture(&self) -> Result<Vec<u8>, BackupSelfTestFailure> {
        std::fs::read(self.scratch.path().join("disk")).map_err(|_| BackupSelfTestFailure::LocalIo)
    }

    fn compare_restore(self, data: &[u8]) -> Result<(), BackupSelfTestFailure> {
        let restored = self.scratch.path().join("restored");
        std::fs::write(&restored, data).map_err(|_| BackupSelfTestFailure::LocalIo)?;
        let mut disk = std::fs::File::open(restored).map_err(|_| BackupSelfTestFailure::LocalIo)?;
        let mut bytes = Vec::new();
        disk.read_to_end(&mut bytes)
            .map_err(|_| BackupSelfTestFailure::LocalIo)?;
        if !bytes.starts_with(&self.expected)
            || bytes[self.expected.len()..].iter().any(|byte| *byte != 0)
        {
            return Err(BackupSelfTestFailure::RestoreMismatch);
        }
        Ok(())
    }
}
