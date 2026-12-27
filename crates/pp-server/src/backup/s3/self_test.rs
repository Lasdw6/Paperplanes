//! Run the snapshot and restore storage path in an isolated, file-backed sandbox.

use super::*;
use crate::backup::{BackupSelfTest, BackupSelfTestFailure, CHUNK, Chunk, checksum, verify_chunk};
use std::io::{Read, Write};

pub(super) const SELF_TEST: &str = "self-test/";
pub(super) const SELF_TEST_MANIFEST: &str = "manifest.json";
pub(super) const SELF_TEST_CHUNK: &str = "chunk";

impl S3 {
    pub(super) fn self_test_prefix(&self) -> String {
        format!("{}{SELF_TEST}{}/", self.prefix, self.host_id)
    }

    pub(in crate::backup) async fn test_backup(&self) -> BackupSelfTest {
        use BackupSelfTestFailure::*;
        let task = self.self_test_prefix();
        let manifest = format!("{task}{SELF_TEST_MANIFEST}");
        let chunk = format!("{task}{SELF_TEST_CHUNK}");
        let checked = tokio::time::timeout(
            Duration::from_secs(20),
            self.round_trip_fixture(&task, &manifest, &chunk),
        )
        .await
        .unwrap_or(Err(Timeout));
        match checked {
            Ok(()) => BackupSelfTest::Passed,
            Err(reason) => BackupSelfTest::Failed { reason },
        }
    }

    async fn round_trip_fixture(
        &self,
        prefix: &str,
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
            (chunk_key, data, "application/octet-stream"),
            (manifest_key, encoded, "application/json"),
        ] {
            self.prepare_put(key, contents, content_type)
                .customize()
                .config_override(single_attempt())
                .send()
                .await
                .map_err(|error| {
                    fixture_error(error.raw_response().map(|r| r.status().as_u16()))
                })?;
        }
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .delimiter("/")
            .into_paginator()
            .send();
        let (mut found_manifest, mut found_chunk) = (false, false);
        while let Some(page) = pages.next().await {
            let page = page.map_err(|error| {
                fixture_error(error.raw_response().map(|r| r.status().as_u16()))
            })?;
            for key in page.contents().iter().filter_map(|item| item.key()) {
                found_manifest |= key == manifest_key;
                found_chunk |= key == chunk_key;
            }
            if found_manifest && found_chunk {
                break;
            }
        }
        if !found_manifest || !found_chunk {
            return Err(RestoreMismatch);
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
            .map_err(|error| fixture_error(error.raw_response().map(|r| r.status().as_u16())))?;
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
}

fn fixture_error(status: Option<u16>) -> BackupSelfTestFailure {
    match status {
        Some(401 | 403) => BackupSelfTestFailure::AccessDenied,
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
