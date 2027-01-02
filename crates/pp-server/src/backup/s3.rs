use super::{
    Config, INITIAL_GENERATION, MANIFEST_LIMIT, Manifest, Placement,
    fence::{Evidence, FenceError, local_machine, local_process, require_local_exit},
};
use aws_config::{BehaviorVersion, Region, retry::RetryConfig, timeout::TimeoutConfig};
use aws_sdk_s3::{
    Client,
    config::{
        ConfigBag, Intercept, RequestChecksumCalculation, ResponseChecksumValidation,
        RuntimeComponents, interceptors::BeforeDeserializationInterceptorContextRef,
    },
    error::{ProvideErrorMetadata, SdkError},
    primitives::{ByteStream, DateTime, DateTimeFormat, SdkBody},
    types::ServerSideEncryption,
};
use pp_api::{BackupError, BackupOwner, BackupProcess, BackupRegistration, StateSnapshots};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub(super) mod gc;
mod pending_deletes;
pub(super) mod placement;
mod publication_history;
mod retention;
use pending_deletes::{Batch, MAX_LISTS, PendingDeletes, signed_at};
use publication_history::InventoryChange;
mod self_test;
mod sleep;

const OP_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const PUBLICATION_GRACE: Duration = OP_TIMEOUT;
const MANIFESTS: &str = "manifests/";
const CHUNKS: &str = "chunks/";
const GENERATION: &str = "generation";
const CAPTURED_AT: &str = "captured-at-ms";
const SEQUENCE: &str = "placement-sequence";
const ABANDONED: &str = "placement-abandoned";
const PLACEMENT_READS: usize = 16;
const PINS: &str = "retention/pins/";
const DELETIONS: &str = "retention/deleted/";
const EXPIRATIONS: &str = "retention/expired/";
/// Content of an expiry mark if the server makes no backups. Other marks are empty.
const WITHOUT_BACKUPS: &[u8] = b"without-backups";
const COORDINATION: &str = "coordination.json";
const COORDINATION_LIMIT: usize = 64 * 1024;
const COORDINATION_ATTEMPTS: usize = 8;
const ORPHAN_GRACE_MS: i64 = 86_400_000;

#[derive(Clone)]
pub(super) struct S3 {
    client: Client,
    bucket: String,
    account: Option<String>,
    host_id: String,
    prefix: String,
    publication_scope: String,
    encryption: Encryption,
    #[cfg(test)]
    put_requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default, Deserialize, Serialize)]
struct Coordination {
    // Every write changes the body, including transitions back to idle.
    revision: Uuid,
    #[serde(skip)]
    storage_now_ms: Option<u64>,
    gc: Option<Registration>,
    transfers: Vec<Registration>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl Coordination {
    fn entries(&self, cleanup: bool) -> &[Registration] {
        if cleanup {
            self.gc.as_slice()
        } else {
            &self.transfers
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum Registration {
    Timed {
        holder: Uuid,
        started_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<Owner>,
        #[serde(flatten)]
        extra: BTreeMap<String, serde_json::Value>,
    },
    // Preserve existing locks even when their age cannot be established.
    Legacy(Uuid),
}

impl Registration {
    fn holder(&self) -> Uuid {
        match self {
            Self::Timed { holder, .. } | Self::Legacy(holder) => *holder,
        }
    }

    fn started_at_ms(&self) -> Option<u64> {
        match self {
            Self::Timed { started_at_ms, .. } => Some(*started_at_ms),
            Self::Legacy(_) => None,
        }
    }

    fn owner(&self) -> Option<&Owner> {
        match self {
            Self::Timed { owner, .. } => owner.as_ref(),
            Self::Legacy(_) => None,
        }
    }

    fn unconfirmed_write(&self) -> bool {
        matches!(self, Self::Timed { extra, .. } if extra.get("unconfirmed_write") == Some(&serde_json::Value::Bool(true)))
    }

    fn unconfirmed_cleanup(&self, now_ms: u64) -> bool {
        self.unconfirmed_write()
            || matches!(
                self,
                Self::Timed { extra, .. } if extra.get("cleanup_deadline_ms")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|deadline| now_ms > deadline.saturating_add(2_000))
            )
    }

    fn observed(self, now_ms: u64) -> BackupRegistration {
        BackupRegistration {
            holder: self.holder(),
            age_seconds: self
                .started_at_ms()
                .map(|start| now_ms.saturating_sub(start) / 1_000),
            owner: self.owner().map(|owner| BackupOwner {
                host_id: owner.host_id.clone(),
                boot_id: owner.boot_id,
                process: owner.process(),
            }),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Owner {
    pub(super) host_id: String,
    pub(super) boot_id: Option<Uuid>,
    #[serde(flatten)]
    pub(super) extra: BTreeMap<String, serde_json::Value>,
}

impl Owner {
    pub(super) fn process(&self) -> Option<BackupProcess> {
        serde_json::from_value(self.extra.get("process")?.clone()).ok()
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Registrations {
    pub(super) gc: Option<BackupRegistration>,
    pub(super) transfers: Vec<BackupRegistration>,
    #[serde(skip)]
    pub(super) unconfirmed_gc: bool,
    #[serde(skip)]
    pub(super) unfinished_cleanups: usize,
    #[serde(skip)]
    pub(super) deletes_settle_at_ms: Option<u64>,
}

pub(super) struct Guard<'a> {
    store: &'a S3,
    id: Uuid,
    gc: bool,
    // An unacknowledged manifest PUT or GC DELETE may still take effect.
    unresolved_write: bool,
    change: Option<InventoryChange>,
    needs_inventory_rescan: bool,
    /// By the clock of S3. Every delete of a cleanup is signed with it.
    signed_at_ms: Option<u64>,
    pending_deletes: PendingDeletes,
}

#[derive(Clone)]
pub(super) enum Encryption {
    Aes256,
    Bucket,
    Kms(String),
}

/// The key of a disk block below the account's prefix.
pub(super) fn chunk_name(digest: &str) -> String {
    format!("{CHUNKS}{digest}")
}

impl S3 {
    pub(super) async fn new(config: Config) -> Self {
        let publication_scope = super::checksum(
            &serde_json::to_vec(&(
                &config.bucket,
                &config.prefix,
                &config.account,
                &config.region,
                &config.endpoint,
            ))
            .expect("serializable backup destination"),
        );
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
            prefix: match &config.account {
                Some(account) => format!("{}/hosted/{account}/v1/", config.prefix),
                None => format!("{}/v1/", config.prefix),
            },
            account: config.account,
            host_id: config.host_id,
            publication_scope,
            encryption: config.encryption,
            #[cfg(test)]
            put_requests: Default::default(),
        }
    }

    pub(super) fn check_account(&self, account: Option<&str>) -> Result<(), BackupError> {
        if self.account.as_deref() == account {
            Ok(())
        } else {
            Err(BackupError::Missing)
        }
    }

    fn manifest_prefix(&self, source: Option<Uuid>) -> String {
        match source {
            Some(source) => format!("{}{MANIFESTS}{source}/", self.prefix),
            None => format!("{}{MANIFESTS}", self.prefix),
        }
    }

    fn manifest_key(&self, id: Uuid, source: Option<Uuid>) -> String {
        format!("{}{id}.json", self.manifest_prefix(source))
    }

    fn chunk_key(&self, digest: &str) -> String {
        format!("{}{CHUNKS}{digest}", self.prefix)
    }

    #[cfg(test)]
    async fn put(
        &self,
        key: &str,
        data: Vec<u8>,
        content_type: &'static str,
    ) -> Result<bool, BackupError> {
        self.conditional_put(key, data, content_type, None, None)
            .await
            .map_err(MutationError::backup_error)
    }

    async fn conditional_put(
        &self,
        key: &str,
        data: Vec<u8>,
        content_type: &'static str,
        etag: Option<&str>,
        generation: Option<NonZeroU64>,
    ) -> Result<bool, MutationError> {
        self.conditional_put_version(key, data, content_type, etag, generation, None)
            .await
    }

    async fn conditional_put_version(
        &self,
        key: &str,
        data: Vec<u8>,
        content_type: &'static str,
        etag: Option<&str>,
        generation: Option<NonZeroU64>,
        publication: Option<PublicationMetadata>,
    ) -> Result<bool, MutationError> {
        self.conditional_put_checked(key, data, content_type, etag, generation, publication, None)
            .await
    }

    /// With a SHA-256 checksum in Base64, S3 refuses data that does not match it.
    #[allow(clippy::too_many_arguments)]
    async fn conditional_put_checked(
        &self,
        key: &str,
        data: Vec<u8>,
        content_type: &'static str,
        etag: Option<&str>,
        generation: Option<NonZeroU64>,
        publication: Option<PublicationMetadata>,
        checksum: Option<&str>,
    ) -> Result<bool, MutationError> {
        let data = SdkBody::from(data);
        let mut backoff = MutationBackoff::default();
        loop {
            let stream = ByteStream::new(data.try_clone().expect("in-memory S3 body"));
            let put = self.prepare_put(key, stream, content_type);
            let put = if let Some(generation) = generation {
                put.metadata(GENERATION, generation.to_string())
            } else {
                put
            };
            let put = match publication {
                Some(PublicationMetadata::Snapshot {
                    captured_at,
                    sequence,
                }) => {
                    let put = put.metadata(CAPTURED_AT, captured_at.to_string());
                    match sequence {
                        Some(sequence) => put.metadata(SEQUENCE, sequence.to_string()),
                        None => put,
                    }
                }
                Some(PublicationMetadata::Abandoned(sequence)) => put
                    .metadata(ABANDONED, "1")
                    .metadata(SEQUENCE, sequence.to_string()),
                None => put,
            };
            let put = match checksum {
                Some(checksum) => put.checksum_sha256(checksum),
                None => put,
            };
            let put = match etag {
                Some(etag) => put.if_match(etag),
                None => put.if_none_match("*"),
            };
            #[cfg(test)]
            self.put_requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match put
                .customize()
                .config_override(single_attempt())
                .send()
                .await
            {
                Ok(_) => return Ok(true),
                Err(error) => {
                    let code = error
                        .as_service_error()
                        .and_then(ProvideErrorMetadata::code);
                    let status = error.raw_response().map(|r| r.status().as_u16());
                    if status == Some(412) {
                        return Ok(false);
                    }
                    let failure = MutationError::from_response(
                        code,
                        status.filter(|_| error.as_service_error().is_some()),
                    );
                    if failure != MutationError::SlowDown || !backoff.wait().await {
                        return Err(failure);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    async fn get(&self, key: &str, limit: usize) -> Result<Vec<u8>, BackupError> {
        self.get_object(key, limit).await.map(|object| object.data)
    }

    #[cfg(test)]
    pub(super) async fn put_test_manifest(&self, manifest: &Manifest) -> Result<bool, BackupError> {
        self.conditional_put_version(
            &self.manifest_key(manifest.id, Some(manifest.source.id)),
            serde_json::to_vec(manifest).map_err(|_| BackupError::Corrupt)?,
            "application/json",
            None,
            Some(INITIAL_GENERATION),
            Some(PublicationMetadata::Snapshot {
                captured_at: manifest.captured_at_ms,
                sequence: None,
            }),
        )
        .await
        .map_err(|error| error.backup_error())
    }

    async fn get_object(&self, key: &str, limit: usize) -> Result<Object, BackupError> {
        self.read_object(key, limit)
            .await
            .map_err(ReadFailure::backup_error)
    }

    async fn read_object(&self, key: &str, limit: usize) -> Result<Object, ReadFailure> {
        self.read_object_with(key, limit, aws_sdk_s3::config::Builder::new())
            .await
    }

    async fn read_object_with(
        &self,
        key: &str,
        limit: usize,
        config: aws_sdk_s3::config::Builder,
    ) -> Result<Object, ReadFailure> {
        tokio::time::timeout(OP_TIMEOUT, async {
            let date = S3Date::default();
            let object = self
                .client
                .get_object()
                .bucket(&self.bucket)
                .key(key)
                .customize()
                .config_override(config)
                .interceptor(date.clone())
                .send()
                .await
                .map_err(|error| {
                    if error.as_service_error().is_some_and(|e| e.is_no_such_key()) {
                        return ReadFailure::Final(BackupError::Missing);
                    }
                    let status = error.raw_response().map(|r| r.status().as_u16());
                    if matches!(error, SdkError::ConstructionFailure(_))
                        || !may_work_later(error.code(), status)
                    {
                        ReadFailure::Final(BackupError::Unavailable)
                    } else {
                        ReadFailure::Interrupted
                    }
                })?;
            if object
                .content_length()
                .is_some_and(|len| len > limit as i64)
            {
                return Err(ReadFailure::Final(BackupError::Corrupt));
            }
            let etag = object.e_tag().map(str::to_owned);
            let modified_ms = object
                .last_modified()
                .and_then(|time| time.to_millis().ok())
                .and_then(|millis| u64::try_from(millis).ok());
            let generation = object.metadata().and_then(|m| m.get(GENERATION)).cloned();
            let sequence = object.metadata().and_then(|m| m.get(SEQUENCE)).cloned();
            let abandoned = object
                .metadata()
                .and_then(|m| m.get(ABANDONED))
                .is_some_and(|value| value == "1");
            let mut data = Vec::new();
            object
                .body
                .into_async_read()
                .take(limit as u64 + 1)
                .read_to_end(&mut data)
                .await
                .map_err(|_| ReadFailure::Interrupted)?;
            if data.len() > limit {
                return Err(ReadFailure::Final(BackupError::Corrupt));
            }
            Ok(Object {
                data,
                etag,
                generation,
                sequence,
                abandoned,
                modified_ms,
                storage_now_ms: u64::try_from(date.0.load(Ordering::Relaxed))
                    .ok()
                    .filter(|&now| now != 0),
            })
        })
        .await
        .map_err(|_| ReadFailure::Interrupted)?
    }

    async fn read_coordination(
        &self,
        key: &str,
    ) -> Result<(Coordination, Option<String>), BackupError> {
        let (data, etag, storage_now_ms) = match self.get_object(key, COORDINATION_LIMIT).await {
            Ok(Object {
                data,
                etag: Some(etag),
                storage_now_ms,
                ..
            }) => (data, etag, storage_now_ms),
            Ok(_) => return Err(BackupError::Corrupt),
            Err(BackupError::Missing) => return Ok((Coordination::default(), None)),
            Err(error) => return Err(error),
        };
        let mut state: Coordination =
            serde_json::from_slice(&data).map_err(|_| BackupError::Corrupt)?;
        state.storage_now_ms = storage_now_ms;
        if state.gc.is_some() && !state.transfers.is_empty() {
            return Err(BackupError::Corrupt);
        }
        Ok((state, Some(etag)))
    }

    pub(super) async fn registrations(&self) -> Result<Registrations, BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        let (mut state, _) = self.read_coordination(&key).await?;
        let now_ms = pp_vmm::unix_millis().map_err(|_| BackupError::Unavailable)?;
        state
            .transfers
            .sort_unstable_by_key(|entry| (entry.started_at_ms(), entry.holder()));
        Ok(state.observed(now_ms))
    }

    async fn update_coordination<E>(
        &self,
        update: impl Fn(&mut Coordination) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<BackupError>,
    {
        self.update_coordination_revision(update).await.map(drop)
    }

    async fn update_coordination_revision<E>(
        &self,
        update: impl Fn(&mut Coordination) -> Result<(), E>,
    ) -> Result<Uuid, E>
    where
        E: From<BackupError>,
    {
        let key = format!("{}{COORDINATION}", self.prefix);
        for _ in 0..COORDINATION_ATTEMPTS {
            let (mut state, etag) = self.read_coordination(&key).await?;
            update(&mut state)?;
            let body = state.encode_next_revision()?;
            match self
                .conditional_put(&key, body, "application/json", etag.as_deref(), None)
                .await
            {
                Ok(true) => return Ok(state.revision),
                Ok(false) | Err(MutationError::Conflict) => {}
                Err(error) => return Err(error.backup_error().into()),
            }
        }
        Err(BackupError::Busy.into())
    }

    pub(super) async fn clear_registration(&self, proof: &Evidence) -> Result<(), FenceError> {
        if proof.bucket != self.bucket || proof.prefix != self.prefix {
            return Err(FenceError::Mismatch);
        }
        self.clear_holder(proof.holder, proof.cleanup, |entry| {
            proof.check_expiry()?;
            if !entry.owner().is_some_and(|owner| proof.matches(owner))
                || entry
                    .started_at_ms()
                    .is_none_or(|start| start > proof.observed_at_ms())
            {
                return Err(FenceError::Mismatch);
            }
            Ok(())
        })
        .await?;
        tracing::warn!(host = %proof.owner.host_id, registration = %proof.holder, cleanup = proof.cleanup,
            evidence = %proof.reference, "cleared fenced backup registration");
        Ok(())
    }

    /// Transfers of processes on this server that have exited, also because the server was
    /// started again. Nobody else ends them. From before a restart, only those that this
    /// server made under its `enrolled` name count.
    pub(super) async fn dead_local_transfers(
        &self,
        enrolled: Option<&str>,
    ) -> Result<Vec<Uuid>, BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        let (state, _) = self.read_coordination(&key).await?;
        let dead = state.transfers.iter().filter(|entry| {
            entry
                .owner()
                .is_some_and(|owner| require_local_exit(owner, enrolled).is_ok())
        });
        Ok(dead.map(Registration::holder).collect())
    }

    pub(super) async fn clear_local_holder(
        &self,
        holder: Uuid,
        cleanup: bool,
        enrolled: Option<&str>,
        wait: impl Future<Output = ()>,
    ) -> Result<(), FenceError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        let (state, _) = self.read_coordination(&key).await?;
        let owner = state
            .entries(cleanup)
            .iter()
            .find(|entry| entry.holder() == holder)
            .and_then(Registration::owner)
            .ok_or(FenceError::Mismatch)?;
        require_local_exit(owner, enrolled)?;
        wait.await;
        self.clear_holder(holder, cleanup, |entry| {
            if entry.owner() != Some(owner) {
                return Err(FenceError::Mismatch);
            }
            require_local_exit(owner, enrolled)
        })
        .await?;
        tracing::warn!(host = %owner.host_id, registration = %holder, cleanup, "cleared registration of a local process that ended");
        Ok(())
    }

    async fn clear_holder(
        &self,
        holder: Uuid,
        cleanup: bool,
        verify: impl Fn(&Registration) -> Result<(), FenceError>,
    ) -> Result<(), FenceError> {
        self.update_coordination::<FenceError>(|state| {
            let entries = state.entries(cleanup);
            let index = entries
                .iter()
                .position(|entry| entry.holder() == holder)
                .ok_or(FenceError::Mismatch)?;
            verify(&entries[index])?;
            if cleanup {
                state.gc = None;
                state.leave_deletes(holder);
            } else {
                state.transfers.swap_remove(index);
            }
            state.invalidate_inventory();
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    pub(super) async fn transfer(&self) -> Result<Guard<'_>, BackupError> {
        self.transfer_as(None).await
    }

    pub(super) async fn transfer_as(
        &self,
        host_id: Option<&str>,
    ) -> Result<Guard<'_>, BackupError> {
        self.acquire(false, host_id).await
    }

    pub(super) async fn acquire(
        &self,
        gc: bool,
        host_id: Option<&str>,
    ) -> Result<Guard<'_>, BackupError> {
        self.acquire_at(gc, host_id, None, None).await
    }

    async fn acquire_at(
        &self,
        gc: bool,
        host_id: Option<&str>,
        expected: Option<Uuid>,
        retirement_proof: Option<&str>,
    ) -> Result<Guard<'_>, BackupError> {
        self.acquire_with_deadline(gc, host_id, expected, retirement_proof, None, None)
            .await
    }

    async fn acquire_with_deadline(
        &self,
        gc: bool,
        host_id: Option<&str>,
        expected: Option<Uuid>,
        retirement_proof: Option<&str>,
        lock_window: Option<Duration>,
        batch: Option<&Batch>,
    ) -> Result<Guard<'_>, BackupError> {
        let id = Uuid::new_v4();
        let now = pp_vmm::unix_millis().map_err(|_| BackupError::Unavailable)?;
        // Without a coordination file there is no answer to read the time from.
        let storage_now = if lock_window.is_some() && expected == Some(Uuid::nil()) {
            let now = self.cleanup_now().await?;
            Some(u64::try_from(now).map_err(|_| BackupError::Unavailable)?)
        } else {
            None
        };
        let entry = Registration::Timed {
            holder: id,
            started_at_ms: now,
            owner: Some(Owner {
                host_id: host_id.unwrap_or(&self.host_id).to_owned(),
                boot_id: crate::machine_boot_id(),
                extra: [
                    local_process().map(|process| ("process", serde_json::json!(process))),
                    local_machine().map(|name| ("machine", serde_json::json!(name))),
                ]
                .into_iter()
                .flatten()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
            }),
            extra: BTreeMap::new(),
        };
        // The cleanup CAS binds a read-only inventory to this exclusive batch.
        let (signed_at_ms, pending_deletes) = tokio::time::timeout(
            OP_TIMEOUT,
            self.claim_registration(id, gc, |state| {
                if expected.is_some_and(|revision| revision != state.revision)
                    || state.gc.is_some()
                    || (gc && !state.transfers.is_empty())
                    || (!gc && state.cleanup_waiting(now))
                {
                    return Err(BackupError::Busy);
                }
                if gc {
                    let mut entry = entry.clone();
                    if let (Some(window), Registration::Timed { extra, .. }) =
                        (lock_window, &mut entry)
                    {
                        let deadline = state
                            .storage_now_ms
                            .or(storage_now)
                            .unwrap_or(now)
                            .saturating_add(u64::try_from(window.as_millis()).unwrap_or(u64::MAX));
                        extra.insert(
                            "cleanup_deadline_ms".to_owned(),
                            serde_json::json!(deadline),
                        );
                    }
                    state.gc = Some(entry);
                    let signed_at_ms = state.storage_now_ms.or(storage_now);
                    if batch.is_some() && signed_at_ms.is_none() {
                        return Err(BackupError::Unavailable);
                    }
                    state.list_deletes(id, signed_at_ms, batch)?;
                    state.begin_cleanup_history(id);
                    state.clear_cleanup_waiting();
                    if let Some(proof) = retirement_proof {
                        state.remember_cleanup_proof(proof);
                    }
                    Ok((signed_at_ms, PendingDeletes::default()))
                } else {
                    state.transfers.push(entry.clone());
                    // Nobody can add to the lists while this is registered.
                    Ok((None, state.pending_deletes()))
                }
            }),
        )
        .await
        .map_err(|_| {
            tracing::error!(operation = %id, gc, "could not confirm state backup coordination");
            BackupError::Unavailable
        })??;
        Ok(Guard {
            store: self,
            id,
            gc,
            unresolved_write: false,
            change: None,
            needs_inventory_rescan: false,
            signed_at_ms,
            pending_deletes,
        })
    }

    async fn claim_registration<T>(
        &self,
        id: Uuid,
        gc: bool,
        update: impl Fn(&mut Coordination) -> Result<T, BackupError>,
    ) -> Result<T, BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        for _ in 0..COORDINATION_ATTEMPTS {
            let (mut state, etag) = self.read_coordination(&key).await?;
            let claimed = update(&mut state)?;
            let body = state.encode_next_revision()?;
            match self
                .conditional_put(
                    &key,
                    body.clone(),
                    "application/json",
                    etag.as_deref(),
                    None,
                )
                .await
            {
                Ok(true) => return Ok(claimed),
                Ok(false) | Err(MutationError::Conflict) => {}
                Err(MutationError::Unconfirmed) => {
                    if self
                        .confirm_registration(&key, etag.as_deref(), &body, id, gc)
                        .await?
                    {
                        return Ok(claimed);
                    }
                }
                Err(error) => return Err(error.backup_error()),
            }
        }
        Err(BackupError::Busy)
    }

    async fn confirm_registration(
        &self,
        key: &str,
        previous_etag: Option<&str>,
        body: &[u8],
        id: Uuid,
        gc: bool,
    ) -> Result<bool, BackupError> {
        let mut delay = Duration::from_millis(25);
        loop {
            match self.read_coordination(key).await {
                Ok((state, etag)) => {
                    if state.entries(gc).iter().any(|entry| entry.holder() == id) {
                        return Ok(true);
                    }
                    if etag.as_deref() != previous_etag {
                        // Once the CAS version advances, the delayed PUT
                        // cannot add this holder to a later version.
                        return Ok(false);
                    }
                    // Replay only the identical conditional request. The two
                    // PUTs compete for the same version and at most one wins.
                    if let Ok(true) = self
                        .conditional_put(
                            key,
                            body.to_vec(),
                            "application/json",
                            previous_etag,
                            None,
                        )
                        .await
                    {
                        return Ok(true);
                    }
                }
                Err(BackupError::Unavailable | BackupError::Busy) => {}
                Err(error) => return Err(error),
            }
            let jitter = Uuid::new_v4().as_u128() % (delay.as_millis() + 1);
            tokio::time::sleep(delay + Duration::from_millis(jitter as u64)).await;
            delay = (delay * 2).min(Duration::from_millis(500));
        }
    }

    async fn chunk_exists(&self, digest: &str, len: usize) -> Result<bool, BackupError> {
        self.object_exists(self.chunk_key(digest), len as u64).await
    }

    async fn object_exists(&self, key: String, len: u64) -> Result<bool, BackupError> {
        let head = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await;
        match head {
            Ok(head) if head.content_length() == i64::try_from(len).ok() => Ok(true),
            Ok(_) => Err(BackupError::Corrupt),
            Err(error) if error.as_service_error().is_some_and(|e| e.is_not_found()) => Ok(false),
            Err(_) => Err(BackupError::Unavailable),
        }
    }

    fn chunks_of(&self, manifest: &Manifest) -> impl Iterator<Item = (String, u64)> {
        manifest.chunks.iter().map(|chunk| {
            let bytes = (manifest.disk.bytes - chunk.index * super::CHUNK).min(super::CHUNK);
            (self.chunk_key(&chunk.sha256), bytes)
        })
    }

    async fn all_exist(
        &self,
        objects: impl Iterator<Item = (String, u64)>,
    ) -> Result<bool, BackupError> {
        all_true(objects.map(|(key, bytes)| {
            let store = self.clone();
            async move { store.object_exists(key, bytes).await }
        }))
        .await
    }

    async fn put_chunk(&self, digest: &str, data: Vec<u8>) -> Result<bool, BackupError> {
        let len = data.len();
        if self.chunk_exists(digest, len).await? {
            return Ok(false);
        }
        let created = self
            .conditional_put_checked(
                &self.chunk_key(digest),
                data,
                "application/octet-stream",
                None,
                None,
                None,
                sleep::base64_checksum(digest).as_deref(),
            )
            .await;
        if created.map_err(MutationError::backup_error)? {
            return Ok(true);
        }
        // A concurrent transfer may have won the conditional PUT.
        if self.chunk_exists(digest, len).await? {
            Ok(false)
        } else {
            Err(BackupError::Unavailable)
        }
    }

    #[cfg(test)]
    pub(super) async fn read_file(&self, key: &str) -> Vec<u8> {
        let key = format!("{}{key}", self.prefix);
        let object = self.get_object(&key, super::CHUNK as usize * 4).await;
        object.unwrap().data
    }

    #[cfg(test)]
    pub(super) fn for_account(mut self, account: &str) -> Self {
        self.account = Some(account.into());
        self
    }

    #[cfg(test)]
    async fn get_chunk(&self, digest: &str, len: usize) -> Result<Vec<u8>, BackupError> {
        self.read_chunk(digest, len)
            .await
            .map_err(ReadFailure::backup_error)
    }

    async fn read_chunk(&self, digest: &str, len: usize) -> Result<Vec<u8>, ReadFailure> {
        // The restore repeats it by itself. A repeat in the client would hide the fault.
        self.read_object_with(&self.chunk_key(digest), len, single_attempt())
            .await
            .map(|object| object.data)
            .map_err(|failure| match failure {
                ReadFailure::Final(BackupError::Missing) => {
                    ReadFailure::Final(BackupError::Corrupt)
                }
                failure => failure,
            })
    }

    pub(super) async fn manifest(
        &self,
        id: Uuid,
        source: Option<Uuid>,
    ) -> Result<Manifest, BackupError> {
        self.read_manifest(id, source).await.map(|(m, _)| m)
    }

    pub(super) async fn manifest_and_generation(
        &self,
        id: Uuid,
        source: Option<Uuid>,
    ) -> Result<(Manifest, NonZeroU64), BackupError> {
        let (manifest, object) = self.read_manifest(id, source).await?;
        Ok((manifest, object.generation()?))
    }

    pub(super) async fn manifest_for_generation(
        &self,
        id: Uuid,
        source: Option<Uuid>,
        generation: NonZeroU64,
    ) -> Result<(Manifest, Option<u64>), BackupError> {
        let (manifest, object) = self.read_manifest(id, source).await?;
        if object.generation()? != generation {
            return Err(BackupError::Missing);
        }
        Ok((manifest, object.modified_ms))
    }

    async fn read_manifest(
        &self,
        id: Uuid,
        source: Option<Uuid>,
    ) -> Result<(Manifest, Object), BackupError> {
        let object = self
            .get_object(&self.manifest_key(id, source), MANIFEST_LIMIT)
            .await?;
        let manifest = self.decode_manifest(id, source, &object)?;
        Ok((manifest, object))
    }

    fn decode_manifest(
        &self,
        id: Uuid,
        source: Option<Uuid>,
        object: &Object,
    ) -> Result<Manifest, BackupError> {
        if object.abandoned && object.data.is_empty() {
            return Err(BackupError::Missing);
        }
        let manifest: Manifest =
            serde_json::from_slice(&object.data).map_err(|_| BackupError::Corrupt)?;
        manifest.validate(id)?;
        if manifest.account_id != self.account
            || source.is_some_and(|source| manifest.source.id != source)
        {
            return Err(BackupError::Corrupt);
        }
        Ok(manifest)
    }

    async fn listed_tombstone(
        &self,
        listed: &aws_sdk_s3::types::Object,
    ) -> Result<bool, BackupError> {
        if listed.size() != Some(0) {
            return Ok(false);
        }
        let key = listed.key().ok_or(BackupError::Corrupt)?;
        let publication = self.get_object(key, 0).await?;
        if publication.etag.as_deref() != listed.e_tag()
            || !listed
                .last_modified()
                .and_then(|date| date.to_millis().ok())
                .is_some_and(|listed| publication.was_published_at(listed))
        {
            return Err(BackupError::Busy);
        }
        Ok(publication.abandoned)
    }

    pub(super) async fn list(
        &self,
        cursor: Option<String>,
        source: Option<Uuid>,
    ) -> Result<StateSnapshots, BackupError> {
        let page = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(self.manifest_prefix(source))
            .max_keys(100)
            .set_continuation_token(cursor)
            .send()
            .await
            .map_err(|_| BackupError::Unavailable)?;
        let mut items = Vec::new();
        for object in page.contents() {
            if let Some((id, actual_source)) =
                object.key().and_then(|key| self.parse_manifest_key(key))
                && actual_source == source
            {
                match self.listed_tombstone(object).await {
                    Ok(false) => items.push(id),
                    Ok(true) | Err(BackupError::Missing) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(StateSnapshots {
            items,
            cursor: page.next_continuation_token().map(str::to_owned),
        })
    }

    fn parse_manifest_key(&self, key: &str) -> Option<(Uuid, Option<Uuid>)> {
        let suffix = key
            .strip_prefix(&self.manifest_prefix(None))?
            .strip_suffix(".json")?;
        let (source, id) = if self.account.is_some() {
            let (source, id) = suffix.split_once('/')?;
            (Some(source.parse().ok()?), id)
        } else {
            (None, suffix)
        };
        let id = id.parse().ok()?;
        (self.manifest_key(id, source) == key).then_some((id, source))
    }

    pub(super) async fn cleanup_now(&self) -> Result<i64, BackupError> {
        let date = S3Date::default();
        self.client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(self.manifest_prefix(None))
            .max_keys(1)
            .customize()
            .interceptor(date.clone())
            .send()
            .await
            .map_err(|_| BackupError::Unavailable)?;
        let now = date.0.load(Ordering::Relaxed);
        (now > 0).then_some(now).ok_or(BackupError::Unavailable)
    }

    async fn listed_snapshot(
        &self,
        listed: &aws_sdk_s3::types::Object,
    ) -> Result<(SnapshotHeader, Manifest), BackupError> {
        let key = listed.key().ok_or(BackupError::Corrupt)?;
        let (id, source) = self.parse_manifest_key(key).ok_or(BackupError::Corrupt)?;
        let (manifest, stored) = self.read_manifest(id, source).await?;
        let etag = listed
            .e_tag()
            .filter(|tag| !tag.is_empty())
            .ok_or(BackupError::Corrupt)?;
        let published_at = listed
            .last_modified()
            .and_then(|at| at.to_millis().ok())
            .ok_or(BackupError::Corrupt)?;
        if stored.etag.as_deref() != Some(etag) || !stored.was_published_at(published_at) {
            return Err(BackupError::Busy);
        }
        Ok((
            SnapshotHeader {
                id,
                source,
                generation: stored.generation()?,
                sequence: stored.sequence()?,
                captured_at: manifest.captured_at_ms,
                published_at,
            },
            manifest,
        ))
    }

    pub(super) async fn mark_retired(
        &self,
        placement: &Placement,
        expired_at_ms: Option<u64>,
    ) -> Result<(), BackupError> {
        self.put_retirement(placement, expired_at_ms, &[]).await
    }

    /// Lets the next cleanup remove the whole copy of a sandbox that was asleep. Backups
    /// that were asked for are kept as long as after any other expiry.
    pub(super) async fn mark_expired_without_backups(
        &self,
        placement: &Placement,
        expired_at_ms: u64,
    ) -> Result<(), BackupError> {
        self.put_retirement(placement, Some(expired_at_ms), WITHOUT_BACKUPS)
            .await
    }

    async fn put_retirement(
        &self,
        placement: &Placement,
        expired_at_ms: Option<u64>,
        content: &[u8],
    ) -> Result<(), BackupError> {
        let key = match expired_at_ms {
            None => self.placement_key(DELETIONS, placement),
            Some(at) => format!("{}/{at}", self.placement_key(EXPIRATIONS, placement)),
        };
        // Confirmed marker writes are recorded with the transfer release.
        let mut guard = self.transfer_as(None).await?;
        let result = if self.account.is_none() && expired_at_ms.is_none() {
            guard.needs_inventory_rescan = true;
            guard.refresh_standalone_marker(&key).await
        } else {
            let put = self
                .conditional_put(
                    &key,
                    content.to_vec(),
                    "application/octet-stream",
                    None,
                    None,
                )
                .await;
            guard.finish_mutation(put).map(|created| {
                if created {
                    let change = match expired_at_ms {
                        None => InventoryChange::HostedDeletion,
                        Some(_) => InventoryChange::Expiration {
                            sandbox: placement.sandbox_id,
                            generation: placement.generation,
                        },
                    };
                    guard.record_change(change);
                }
            })
        };
        let release = guard.release().await;
        result.and(release)
    }

    pub(super) async fn unmark_deleted(&self, placement: &Placement) -> Result<(), BackupError> {
        let mut guard = self.transfer_as(None).await?;
        guard.needs_inventory_rescan = true;
        let key = self.placement_key(DELETIONS, placement);
        let result = guard.finish_mutation(self.delete(&key).await);
        let release = guard.release().await;
        result.and(release)
    }

    fn placement_key(&self, kind: &str, placement: &Placement) -> String {
        format!(
            "{}{kind}{}/{}",
            self.prefix, placement.sandbox_id, placement.generation
        )
    }

    fn parse_placement<'a>(
        &self,
        kind: &str,
        key: &'a str,
    ) -> Option<(Uuid, NonZeroU64, Option<&'a str>)> {
        let (sandbox, rest) = key
            .strip_prefix(&self.prefix)?
            .strip_prefix(kind)?
            .split_once('/')?;
        let (generation, tail) = match rest.split_once('/') {
            Some((generation, tail)) => (generation, Some(tail)),
            None => (rest, None),
        };
        Some((canonical(sandbox)?, canonical(generation)?, tail))
    }

    async fn retired_placements(&self, cutoff: i64) -> Result<Retired, BackupError> {
        let mut retired = Retired::default();
        let mut expiry_times = HashMap::<(Uuid, NonZeroU64), (i64, i64, bool)>::new();
        for kind in [DELETIONS, EXPIRATIONS] {
            let mut pages = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(format!("{}{kind}", self.prefix))
                .into_paginator()
                .send();
            while let Some(page) = pages.next().await {
                let page = page.map_err(|_| BackupError::Unavailable)?;
                for object in page.contents() {
                    if self.empty_folder(object, kind) {
                        continue;
                    }
                    let (sandbox, generation, tail) = object
                        .key()
                        .and_then(|key| self.parse_placement(kind, key))
                        .ok_or(BackupError::Corrupt)?;
                    let published = object
                        .last_modified()
                        .and_then(|at| at.to_millis().ok())
                        .ok_or(BackupError::Corrupt)?;
                    match (kind, tail) {
                        (DELETIONS, None) => {
                            if published > cutoff {
                                continue;
                            }
                            if self.account.is_none() {
                                retired
                                    .standalone_deleted
                                    .entry(sandbox)
                                    .and_modify(|previous| {
                                        *previous = i64::max(*previous, published)
                                    })
                                    .or_insert(published);
                                continue;
                            }
                            retired
                                .deleted
                                .entry(sandbox)
                                .and_modify(|floor| *floor = (*floor).max(generation))
                                .or_insert(generation);
                        }
                        (EXPIRATIONS, Some(time)) => {
                            let at: i64 = canonical(time)
                                .filter(|time| *time > 0)
                                .ok_or(BackupError::Corrupt)?;
                            let grace_start = at.max(published);
                            // An old version writes an empty mark, and only lists them.
                            let no_backups = object.size().is_some_and(|size| size > 0);
                            expiry_times
                                .entry((sandbox, generation))
                                .and_modify(|(grace, upload, without)| {
                                    *grace = (*grace).max(grace_start);
                                    *upload = (*upload).max(published);
                                    // The marks can come from different settings.
                                    *without &= no_backups;
                                })
                                .or_insert((grace_start, published, no_backups));
                        }
                        _ => return Err(BackupError::Corrupt),
                    }
                }
            }
        }
        for (placement, (grace, marker, without_backups)) in expiry_times {
            if grace <= cutoff {
                retired.expired.insert(placement, marker);
                if without_backups {
                    retired.without_backups.insert(placement);
                }
            }
        }
        Ok(retired)
    }

    async fn source_pins(&self, retired: &Retired) -> Result<HashSet<(Uuid, Uuid)>, BackupError> {
        let mut pins = HashSet::new();
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(format!("{}{PINS}", self.prefix))
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|_| BackupError::Unavailable)?;
            for object in page.contents() {
                let (sandbox, generation, source) = object
                    .key()
                    .and_then(|key| self.parse_placement(PINS, key))
                    .ok_or(BackupError::Corrupt)?;
                let (source, snapshot) = source
                    .and_then(|tail| tail.split_once('/'))
                    .and_then(|(source, snapshot)| Some((canonical(source)?, canonical(snapshot)?)))
                    .ok_or(BackupError::Corrupt)?;
                if !retired.contains(sandbox, generation) {
                    pins.insert((source, snapshot));
                }
            }
        }
        Ok(pins)
    }

    fn prepare_put(
        &self,
        key: &str,
        data: impl Into<ByteStream>,
        content_type: &'static str,
    ) -> aws_sdk_s3::operation::put_object::builders::PutObjectFluentBuilder {
        let put = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .body(data.into());
        match &self.encryption {
            Encryption::Bucket => put,
            Encryption::Aes256 => put.server_side_encryption(ServerSideEncryption::Aes256),
            Encryption::Kms(key) => put
                .server_side_encryption(ServerSideEncryption::AwsKms)
                .ssekms_key_id(key),
        }
    }

    async fn delete(&self, key: &str) -> Result<(), MutationError> {
        self.conditional_delete(key, None, single_attempt())
            .await
            .and_then(|deleted| deleted.then_some(()).ok_or(MutationError::Conflict))
    }

    async fn conditional_delete(
        &self,
        key: &str,
        etag: Option<&str>,
        config: aws_sdk_s3::config::Builder,
    ) -> Result<bool, MutationError> {
        let mut backoff = MutationBackoff::default();
        loop {
            let response = self
                .client
                .delete_object()
                .bucket(&self.bucket)
                .key(key)
                .set_if_match(etag.map(str::to_owned))
                .customize()
                .config_override(config.clone())
                .send()
                .await;
            match response {
                Ok(_) => return Ok(true),
                Err(error) => {
                    let code = error
                        .as_service_error()
                        .and_then(ProvideErrorMetadata::code);
                    let status = error.raw_response().map(|r| r.status().as_u16());
                    if status == Some(412) {
                        return Ok(false);
                    }
                    let failure = MutationError::from_response(
                        code,
                        status.filter(|_| error.as_service_error().is_some()),
                    );
                    if failure != MutationError::SlowDown || !backoff.wait().await {
                        return Err(failure);
                    }
                }
            }
        }
    }
}

impl Guard<'_> {
    pub(super) async fn put_chunk(&self, digest: &str, data: Vec<u8>) -> Result<bool, BackupError> {
        self.store.put_chunk(digest, data).await
    }

    async fn refresh_standalone_marker(&mut self, key: &str) -> Result<(), BackupError> {
        for _ in 0..COORDINATION_ATTEMPTS {
            let etag = match self.store.get_object(key, 128).await {
                Ok(object) => Some(object.etag.ok_or(BackupError::Corrupt)?),
                Err(BackupError::Missing) => None,
                Err(error) => return Err(error),
            };
            let put = self
                .store
                .conditional_put(
                    key,
                    Uuid::new_v4().as_bytes().to_vec(),
                    "application/octet-stream",
                    etag.as_deref(),
                    None,
                )
                .await;
            if self.finish_mutation(put)? {
                return Ok(());
            }
        }
        Err(BackupError::Busy)
    }

    pub(super) async fn verify_manifest_chunks(
        &self,
        manifest: &Manifest,
    ) -> Result<bool, BackupError> {
        self.store.all_exist(self.store.chunks_of(manifest)).await
    }

    pub(super) fn download_chunk(
        &self,
        digest: String,
        len: usize,
    ) -> impl Future<Output = Result<Vec<u8>, ReadFailure>> + Send + 'static + use<> {
        let store = self.store.clone();
        async move { store.read_chunk(&digest, len).await }
    }

    pub(super) async fn pin_source(
        &mut self,
        placement: &Placement,
        source: Uuid,
        snapshot: Uuid,
    ) -> Result<(), BackupError> {
        let key = format!(
            "{}/{source}/{snapshot}",
            self.store.placement_key(PINS, placement)
        );
        let manifest = self.store.manifest_key(snapshot, Some(source));
        if self.pending_deletes.include(std::iter::once(manifest)) {
            tracing::warn!(sandbox = %placement.sandbox_id, %snapshot,
                "an unfinished cleanup wanted to delete the backup that this sandbox was restored from");
        }
        // Repeating the same pin is harmless. Record the pin before releasing
        // the transfer so GC cannot delete the source between restore and pin.
        let result = self
            .store
            .conditional_put(&key, Vec::new(), "application/octet-stream", None, None)
            .await;
        if self.finish_mutation(result)? {
            self.record_change(InventoryChange::Pin {
                id: snapshot,
                source,
            });
        }
        Ok(())
    }

    /// Whether a delete of an unfinished cleanup can still remove a block of this backup.
    pub(super) fn may_lose_blocks(&self, manifest: &Manifest) -> bool {
        let blocks = manifest.chunks.iter();
        self.pending_deletes
            .include(blocks.map(|chunk| self.store.chunk_key(&chunk.sha256)))
    }

    #[cfg(test)]
    pub(super) async fn commit(
        &mut self,
        manifest: &Manifest,
        generation: NonZeroU64,
    ) -> Result<(), BackupError> {
        self.commit_sequenced(manifest, generation, None).await
    }

    pub(super) async fn commit_sequenced(
        &mut self,
        manifest: &Manifest,
        generation: NonZeroU64,
        sequence: Option<NonZeroU64>,
    ) -> Result<(), BackupError> {
        let source = self.store.account.as_ref().map(|_| manifest.source.id);
        let key = self.store.manifest_key(manifest.id, source);
        let json = serde_json::to_vec(manifest).map_err(|_| BackupError::Corrupt)?;
        if json.len() > MANIFEST_LIMIT {
            return Err(BackupError::Limit);
        }
        if self.may_lose_blocks(manifest) {
            tracing::warn!(snapshot = %manifest.id, sandbox = %manifest.source.id,
                "an unfinished cleanup may still delete a disk block of this backup; the backup has to wait");
            return Err(BackupError::UnfinishedCleanup);
        }
        let put = self
            .store
            .conditional_put_version(
                &key,
                json,
                "application/json",
                None,
                Some(generation),
                Some(PublicationMetadata::Snapshot {
                    captured_at: manifest.captured_at_ms,
                    sequence,
                }),
            )
            .await;
        // A dropped response may follow a committed write.
        if put == Ok(true)
            || (matches!(
                put,
                Ok(false) | Err(MutationError::Conflict | MutationError::Unconfirmed)
            ) && self
                .store
                .read_manifest(manifest.id, source)
                .await
                .is_ok_and(|(stored, object)| {
                    &stored == manifest
                        && object.generation() == Ok(generation)
                        && object.sequence() == Ok(sequence)
                }))
        {
            self.record_change(InventoryChange::Published {
                id: manifest.id,
                source,
            });
            return Ok(());
        }
        self.finish_mutation(put.and(Err(MutationError::Refused)))
    }

    #[cfg(test)]
    async fn delete(&mut self, key: &str) -> Result<(), BackupError> {
        self.needs_inventory_rescan = true;
        let result = self.store.delete(key).await;
        self.finish_mutation(result)
    }

    fn record_change(&mut self, change: InventoryChange) {
        self.needs_inventory_rescan |= self.change.is_some_and(|prior| prior != change);
        self.change = Some(change);
    }

    fn finish_mutation<T>(&mut self, result: Result<T, MutationError>) -> Result<T, BackupError> {
        result.map_err(|error| {
            self.unresolved_write |= error == MutationError::Unconfirmed;
            error.backup_error()
        })
    }

    pub(super) fn has_unconfirmed_write(&self) -> bool {
        self.unresolved_write
    }

    pub(super) async fn release(self) -> Result<(), BackupError> {
        self.release_revision().await.map(drop)
    }

    async fn release_revision(self) -> Result<Uuid, BackupError> {
        self.release_revision_until(tokio::time::Instant::now() + OP_TIMEOUT)
            .await
    }

    async fn release_revision_until(
        self,
        deadline: tokio::time::Instant,
    ) -> Result<Uuid, BackupError> {
        if !self.unresolved_write {
            let released = tokio::time::timeout_at(deadline, self.try_release()).await;
            if let Ok(Ok(revision)) = released {
                return Ok(revision);
            }
        }
        if self.gc {
            let update = self.store.update_coordination::<BackupError>(|state| {
                let Some(Registration::Timed { holder, extra, .. }) = state.gc.as_mut() else {
                    return Err(BackupError::Busy);
                };
                if *holder != self.id {
                    return Err(BackupError::Busy);
                }
                extra.insert(
                    "unconfirmed_write".to_owned(),
                    serde_json::Value::Bool(true),
                );
                Ok(())
            });
            let _ = tokio::time::timeout(Duration::from_secs(1), update).await;
        }
        tracing::error!(operation = %self.id, gc = self.gc, "could not confirm state backup coordination release");
        Err(BackupError::Unavailable)
    }

    async fn try_release(&self) -> Result<Uuid, BackupError> {
        let key = format!("{}{COORDINATION}", self.store.prefix);
        let mut attempted = None;
        let mut delay = Duration::from_millis(25);
        // The caller bounds this loop by the lock deadline.
        loop {
            match self.store.read_coordination(&key).await {
                Ok((mut state, etag)) => {
                    let index = state
                        .entries(self.gc)
                        .iter()
                        .position(|entry| entry.holder() == self.id);
                    let Some(index) = index else {
                        // A release may have committed despite losing its reply.
                        return attempted.ok_or(BackupError::Corrupt);
                    };
                    if self.gc {
                        state.gc = None;
                        state.deletes_answered(self.id);
                    } else {
                        state.transfers.swap_remove(index);
                        if self.needs_inventory_rescan {
                            state.invalidate_inventory();
                        } else if let Some(change) = self.change {
                            state.record_inventory_change(change);
                        }
                    }
                    let body = state.encode_next_revision()?;
                    let revision = state.revision;
                    match self
                        .store
                        .conditional_put(&key, body, "application/json", etag.as_deref(), None)
                        .await
                    {
                        Ok(true) => return Ok(revision),
                        Ok(false)
                        | Err(
                            MutationError::Conflict
                            | MutationError::SlowDown
                            | MutationError::Denied,
                        ) => {}
                        Err(MutationError::Unconfirmed) => attempted = Some(revision),
                        Err(error) => return Err(error.backup_error()),
                    }
                }
                // A failed read cannot change ownership. Retry it, including
                // temporary access refusals, within the same release deadline.
                Err(BackupError::Unavailable | BackupError::Busy) => {}
                Err(error) => return Err(error),
            }
            let jitter = Uuid::new_v4().as_u128() % (delay.as_millis() + 1);
            tokio::time::sleep(delay + Duration::from_millis(jitter as u64)).await;
            delay = (delay * 2).min(Duration::from_millis(500));
        }
    }
}

struct Object {
    data: Vec<u8>,
    etag: Option<String>,
    generation: Option<String>,
    sequence: Option<String>,
    abandoned: bool,
    modified_ms: Option<u64>,
    storage_now_ms: Option<u64>,
}

impl Object {
    fn sequence(&self) -> Result<Option<NonZeroU64>, BackupError> {
        self.sequence
            .as_deref()
            .map(|value| canonical(value).ok_or(BackupError::Corrupt))
            .transpose()
    }

    fn was_published_at(&self, listed_millis: i64) -> bool {
        // GET returns an HTTP date with second precision. LIST can retain
        // fractional seconds, which still matter when selecting snapshots.
        u64::try_from(listed_millis).is_ok_and(|listed| {
            self.modified_ms
                .is_some_and(|read| read / 1000 == listed / 1000)
        })
    }

    fn generation(&self) -> Result<NonZeroU64, BackupError> {
        self.generation
            .as_deref()
            .map_or(Ok(INITIAL_GENERATION), |generation| {
                canonical(generation).ok_or(BackupError::Corrupt)
            })
    }
}

#[derive(Default)]
struct Retired {
    deleted: HashMap<Uuid, NonZeroU64>,
    standalone_deleted: HashMap<Uuid, i64>,
    expired: HashMap<(Uuid, NonZeroU64), i64>,
    /// Expired on a server that makes no backups.
    without_backups: HashSet<(Uuid, NonZeroU64)>,
}

impl Retired {
    fn check_upload(&mut self, sandbox: Uuid, snapshot: &SnapshotHeader) -> bool {
        let mut changed = false;
        if self
            .standalone_deleted
            .get(&sandbox)
            .is_some_and(|marker| snapshot.published_at >= *marker)
        {
            self.standalone_deleted.remove(&sandbox);
            changed = true;
        }
        self.check_expiry(sandbox, snapshot.generation, snapshot.published_at) || changed
    }

    fn check_expiry(&mut self, sandbox: Uuid, generation: NonZeroU64, published_at: i64) -> bool {
        let placement = (sandbox, generation);
        // LastModified is only precise to a second. A tie cannot prove that
        // the upload preceded the expiry marker.
        let changed = self
            .expired
            .get(&placement)
            .is_some_and(|marker| published_at >= *marker);
        if changed {
            self.expired.remove(&placement);
        }
        changed
    }

    fn reason(&self, sandbox: Uuid, generation: NonZeroU64) -> Option<gc::CleanupReason> {
        if self.standalone_deleted.contains_key(&sandbox)
            || self
                .deleted
                .get(&sandbox)
                .is_some_and(|through| generation <= *through)
        {
            Some(gc::CleanupReason::Deleted)
        } else if self.expired.contains_key(&(sandbox, generation)) {
            Some(gc::CleanupReason::Expired)
        } else {
            None
        }
    }

    fn contains(&self, sandbox: Uuid, generation: NonZeroU64) -> bool {
        self.reason(sandbox, generation).is_some()
    }
}

#[derive(Clone, Copy)]
enum PublicationMetadata {
    Snapshot {
        captured_at: u64,
        sequence: Option<NonZeroU64>,
    },
    Abandoned(NonZeroU64),
}

struct SnapshotHeader {
    id: Uuid,
    source: Option<Uuid>,
    generation: NonZeroU64,
    sequence: Option<NonZeroU64>,
    captured_at: u64,
    published_at: i64,
}

/// Runs some requests at the same time, and ends with the first that is not true.
async fn all_true(
    requests: impl Iterator<Item = impl Future<Output = Result<bool, BackupError>> + Send + 'static>,
) -> Result<bool, BackupError> {
    let mut running = tokio::task::JoinSet::new();
    for request in requests {
        running.spawn(request);
        if running.len() >= 16
            && !running
                .join_next()
                .await
                .ok_or(BackupError::Unavailable)?
                .map_err(|_| BackupError::Unavailable)??
        {
            return Ok(false);
        }
    }
    while let Some(answer) = running.join_next().await {
        if !answer.map_err(|_| BackupError::Unavailable)?? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn compact_digest(digest: &str) -> Option<[u8; 32]> {
    if !super::valid_digest(digest) {
        return None;
    }
    let mut compact = [0; 32];
    for (byte, encoded) in compact.iter_mut().zip(digest.as_bytes().as_chunks::<2>().0) {
        *byte = u8::from_str_radix(std::str::from_utf8(encoded).ok()?, 16).ok()?;
    }
    Some(compact)
}

#[derive(Clone, Debug, Default)]
struct S3Date(Arc<AtomicI64>);

impl Intercept for S3Date {
    fn name(&self) -> &'static str {
        "CleanupS3Date"
    }

    fn read_before_deserialization(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> {
        let millis = context
            .response()
            .headers()
            .get("date")
            .and_then(|date| DateTime::from_str(date, DateTimeFormat::HttpDate).ok())
            .and_then(|date| date.to_millis().ok())
            .unwrap_or_default();
        self.0.store(millis, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MutationError {
    Conflict,
    Denied,
    Refused,
    SlowDown,
    Unconfirmed,
}

/// Why an object could not be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReadFailure {
    /// The storage did not answer, stopped halfway or asked for a pause.
    /// The same read can work later.
    Interrupted,
    Final(BackupError),
}

impl ReadFailure {
    fn backup_error(self) -> BackupError {
        match self {
            Self::Interrupted => BackupError::Unavailable,
            Self::Final(error) => error,
        }
    }
}

/// Without a status there was no answer at all.
fn may_work_later(code: Option<&str>, status: Option<u16>) -> bool {
    status.is_none_or(|status| status == 408 || status >= 500)
        || MutationError::from_response(code, status) == MutationError::SlowDown
}

impl MutationError {
    fn from_response(code: Option<&str>, status: Option<u16>) -> Self {
        if matches!(status, Some(429))
            || (matches!(status, Some(400 | 403 | 503))
                && matches!(
                    code,
                    Some(
                        "SlowDown"
                            | "RequestLimitExceeded"
                            | "Throttling"
                            | "ThrottlingException"
                            | "TooManyRequests"
                            | "TooManyRequestsException"
                            | "RequestThrottled"
                            | "RequestThrottledException"
                    )
                ))
        {
            return Self::SlowDown;
        }
        match status {
            Some(401 | 403) => Self::Denied,
            Some(409) => Self::Conflict,
            Some(400..=407 | 410..=499) => Self::Refused,
            _ => Self::Unconfirmed,
        }
    }

    fn backup_error(self) -> BackupError {
        match self {
            Self::SlowDown => BackupError::Busy,
            _ => BackupError::Unavailable,
        }
    }
}

#[derive(Default)]
struct MutationBackoff(u32);

impl MutationBackoff {
    async fn wait(&mut self) -> bool {
        if self.0 == 3 {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25 << self.0)).await;
        self.0 += 1;
        true
    }
}

fn canonical<T: std::str::FromStr + ToString>(value: &str) -> Option<T> {
    let parsed: T = value.parse().ok()?;
    (parsed.to_string() == value).then_some(parsed)
}

fn single_attempt() -> aws_sdk_s3::config::Builder {
    // A successful retry could hide an earlier, still pending mutation.
    aws_sdk_s3::config::Builder::new().retry_config(RetryConfig::standard().with_max_attempts(1))
}

#[cfg(test)]
pub(super) mod gc_fault_tests;
#[cfg(test)]
pub(super) mod recovery_tests;

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::backup::{
        BackupService, CHUNK, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, Disk,
        DownloadError, MIB, Policy, checksum, tests::manifest,
    };
    use axum::{
        Router,
        http::{StatusCode, header::ETAG},
        routing::get,
    };
    use pp_api::{BackupHealthStatus, BackupStatus, RecoveryErrorClass};
    use pp_vmm::CreateCheck;
    use serde_json::json;
    use std::{
        fs::File,
        io::{Read, Seek, SeekFrom, Write},
        sync::{Arc, Mutex},
    };

    #[test]
    fn throttle_responses_are_distinguished_from_ambiguous_server_failures() {
        for (status, code) in [
            (429, None),
            (503, Some("SlowDown")),
            (403, Some("RequestLimitExceeded")),
            (400, Some("ThrottlingException")),
        ] {
            assert_eq!(
                MutationError::from_response(code, Some(status)),
                MutationError::SlowDown
            );
        }
        for (status, code) in [
            (503, None),
            (503, Some("InternalError")),
            (500, Some("SlowDown")),
        ] {
            assert_eq!(
                MutationError::from_response(code, Some(status)),
                MutationError::Unconfirmed
            );
        }
    }

    #[test]
    fn shared_coordination_preserves_future_fields_at_each_level() {
        let wire = json!({
            "revision": Uuid::new_v4(),
            "gc": null,
            "transfers": [{
                "holder":Uuid::new_v4(), "started_at_ms":1,
                "owner":{"host_id":"host", "boot_id":null, "future_owner":{"term":3}},
                "future_transfer":true
            }],
            "future_coordination":"next"
        });
        let mut state: Coordination = serde_json::from_value(wire.clone()).unwrap();
        state.revision = Uuid::new_v4();
        let rewritten = serde_json::to_value(state).unwrap();
        assert_eq!(rewritten["transfers"], wire["transfers"]);
        assert_eq!(
            rewritten["future_coordination"],
            wire["future_coordination"]
        );
    }

    #[tokio::test]
    async fn only_unconfirmed_s3_mutations_hold_coordination() {
        use axum::routing::{delete, put};
        let response = Arc::new(Mutex::new(StatusCode::FORBIDDEN));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let store = test_store(listener.local_addr().unwrap());
        let answer = {
            let response = Arc::clone(&response);
            move || {
                let status = *response.lock().unwrap();
                async move { (status, "<Error><Code>AccessDenied</Code></Error>") }
            }
        };
        let app = Router::new().route("/backups/{*key}", put(answer.clone()).merge(delete(answer)));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let m = manifest();
        for (status, ambiguous) in [
            (StatusCode::FORBIDDEN, false),
            (StatusCode::PRECONDITION_FAILED, false),
            (StatusCode::CONFLICT, false),
            (StatusCode::REQUEST_TIMEOUT, true),
            (StatusCode::INTERNAL_SERVER_ERROR, true),
        ] {
            *response.lock().unwrap() = status;
            let mut pin_guard = Guard {
                store: &store,
                id: Uuid::new_v4(),
                gc: false,
                unresolved_write: false,
                needs_inventory_rescan: false,
                signed_at_ms: None,
                pending_deletes: PendingDeletes::default(),
                change: None,
            };
            let placement = Placement {
                sandbox_id: Uuid::new_v4(),
                generation: INITIAL_GENERATION,
            };
            let result = pin_guard.pin_source(&placement, m.source.id, m.id).await;
            assert_eq!(
                result,
                if status == StatusCode::PRECONDITION_FAILED {
                    Ok(())
                } else {
                    Err(BackupError::Unavailable)
                }
            );
            assert_eq!(pin_guard.unresolved_write, ambiguous);
            let mut guard = Guard {
                store: &store,
                id: Uuid::new_v4(),
                gc: false,
                unresolved_write: false,
                needs_inventory_rescan: false,
                signed_at_ms: None,
                pending_deletes: PendingDeletes::default(),
                change: None,
            };
            assert_eq!(
                guard.commit(&m, INITIAL_GENERATION).await,
                Err(BackupError::Unavailable)
            );
            assert_eq!(guard.unresolved_write, ambiguous);
            let mut guard = Guard {
                store: &store,
                id: Uuid::new_v4(),
                gc: true,
                unresolved_write: false,
                needs_inventory_rescan: false,
                signed_at_ms: None,
                pending_deletes: PendingDeletes::default(),
                change: None,
            };
            assert_eq!(guard.delete("sample").await, Err(BackupError::Unavailable));
            assert_eq!(guard.unresolved_write, ambiguous);
        }
    }

    pub(in crate::backup) fn test_store(address: std::net::SocketAddr) -> S3 {
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .endpoint_url(format!("http://{address}"))
            .force_path_style(true)
            .build();
        S3 {
            client: Client::from_conf(config),
            bucket: "backups".into(),
            account: None,
            host_id: "test-host".into(),
            prefix: "test/v1/".into(),
            publication_scope: "test".into(),
            encryption: Encryption::Bucket,
            put_requests: Default::default(),
        }
    }

    #[tokio::test]
    async fn node_delete_refuses_to_remove_a_disk_while_it_is_being_read() {
        use axum::body::{Body, to_bytes};
        use tower::ServiceExt;
        let service = Arc::new(BackupService::new(
            None,
            Policy::default(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        ));
        let held = Uuid::new_v4();
        service.disk_access.lock().unwrap().capture = Some(held);
        let auth = "fixture-node-authorization-token";
        let app = crate::node::node_router_with_backup(
            Arc::new(pp_vmm::FakeVmm::default()),
            crate::RuntimeToken::new(auth).unwrap(),
            Some(service.clone()),
        );
        let node = |message: serde_json::Value| {
            let request = axum::http::Request::post("/node")
                .header("authorization", format!("Bearer {auth}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"node_protocol_version":pp_api::NODE_PROTOCOL_VERSION,
                    "message":message})
                    .to_string(),
                ))
                .unwrap();
            let app = app.clone();
            async move {
                let body = to_bytes(app.oneshot(request).await.unwrap().into_body(), 4096)
                    .await
                    .unwrap();
                let response: serde_json::Value = serde_json::from_slice(&body).unwrap();
                response["message"]["result"].clone()
            }
        };
        assert_eq!(node(json!({"operation":"release_hosted_disk","id":held,"captured":false,"probe_only":true})).await, "sleep_busy");
        assert_eq!(
            node(json!({"operation":"delete","id":held})).await,
            "sleep_busy"
        );
        assert_eq!(
            node(json!({"operation":"delete","id":Uuid::new_v4()})).await,
            "ok"
        );
        service.disk_access.lock().unwrap().capture = None;
        assert_eq!(node(json!({"operation":"delete","id":held})).await, "ok");
    }

    #[tokio::test]
    async fn queued_captures_stay_healthy_and_a_skipped_final_capture_reports_once() {
        use super::super::{Reply, Request};
        use std::time::Instant;
        let service = Arc::new(BackupService::new(
            Some(test_store("127.0.0.1:0".parse().unwrap())),
            crate::backup::tests::with_backups(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        ));
        let _upload = service.transfer.try_acquire().unwrap();
        let vmm: Arc<dyn pp_vmm::Vmm> = Arc::new(pp_vmm::FakeVmm::default());
        let capture = |distinguish_capture_busy| {
            let sample = manifest();
            service.call(
                &vmm,
                Request::Capture {
                    sandbox: sample.source,
                    sandbox_type: None,
                    guest: sample.guest,
                    report_busy: true,
                    distinguish_capture_busy,
                    account: None,
                    placement: None,
                    reuse_unchanged: true,
                    remember: false,
                    last: false,
                },
            )
        };
        service.record(Ok(()), RecoveryErrorClass::Backup);
        let now = Instant::now();
        service.recovery.lock().unwrap().busy =
            Some((now - Duration::from_secs(7), now - Duration::from_secs(6)));
        assert!(matches!(capture(false), Reply::Error(BackupError::Busy)));
        let (_, healthy) = service.status(false);
        assert_eq!(healthy.check.status, BackupHealthStatus::Complete);
        assert!(!healthy.check.degraded);
        assert_eq!(healthy.check.consecutive_failures, 0);
        assert!(matches!(capture(true), Reply::Error(BackupError::Busy)));
        let (_, missed) = service.status(false);
        assert_eq!(missed.check.status, BackupHealthStatus::Failed);
        assert_eq!(
            missed.check.last_error_class,
            Some(RecoveryErrorClass::Capacity)
        );
        assert_eq!(missed.check.consecutive_failures, 1);
    }

    #[tokio::test]
    async fn restore_downloads_concurrently_and_writes_at_manifest_offsets() {
        let first = vec![41; CHUNK as usize];
        let last = vec![73; MIB as usize];
        let mut snapshot = manifest();
        snapshot.chunks = vec![
            super::super::Chunk {
                index: 0,
                sha256: checksum(&first),
            },
            super::super::Chunk {
                index: 3,
                sha256: checksum(&last),
            },
        ];
        let received_last = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let store = test_store(listener.local_addr().unwrap());
        let router = Router::new()
            .route(
                &format!("/backups/{}", store.chunk_key(&snapshot.chunks[0].sha256)),
                get({
                    let received_last = Arc::clone(&received_last);
                    move || async move {
                        tokio::time::timeout(Duration::from_secs(2), received_last.notified())
                            .await
                            .map(|()| first)
                            .map_err(|_| StatusCode::REQUEST_TIMEOUT)
                    }
                }),
            )
            .route(
                &format!("/backups/{}", store.chunk_key(&snapshot.chunks[1].sha256)),
                get(move || async move {
                    received_last.notify_one();
                    last
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        tokio::task::spawn_blocking(move || {
            let service = BackupService::new(
                Some(store),
                Policy::default(),
                MIB,
                1024 * MIB,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            let guard = Guard {
                store: service.store().unwrap(),
                id: Uuid::new_v4(),
                gc: false,
                unresolved_write: false,
                needs_inventory_rescan: false,
                signed_at_ms: None,
                pending_deletes: PendingDeletes::default(),
                change: None,
            };
            let mut file = tempfile::tempfile().unwrap();
            service
                .download(&guard, &mut file, &snapshot, CreateCheck::default())
                .unwrap();
            file.rewind().unwrap();
            let mut contents = Vec::new();
            file.read_to_end(&mut contents).unwrap();
            assert_eq!(
                contents,
                [
                    vec![41; CHUNK as usize],
                    vec![0; (2 * CHUNK) as usize],
                    vec![73; MIB as usize]
                ]
                .concat()
            );
        })
        .await
        .unwrap();
    }

    /// Answers for one chunk, in order. The last one stays.
    #[derive(Clone, Copy, Debug)]
    enum Answer {
        Status(StatusCode, &'static str),
        /// Ends the connection halfway through the data.
        CutOff,
        WrongData,
        /// No answer and no error.
        Nothing,
        Data,
    }

    struct CutOffBody(Option<axum::body::Bytes>);

    impl http_body::Body for CutOffBody {
        type Data = axum::body::Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            std::task::Poll::Ready(Some(match self.0.take() {
                Some(half) => Ok(http_body::Frame::data(half)),
                None => Err(std::io::Error::other("cut off")),
            }))
        }
    }

    /// Downloads a disk of two chunks. The storage gives `answers` for the second one.
    async fn download_with(
        answers: Vec<Answer>,
        window: Duration,
    ) -> (Result<(), DownloadError>, usize, Duration) {
        download_at(tempfile::tempfile().unwrap(), 1024 * MIB, answers, window).await
    }

    async fn download_at(
        mut file: File,
        rate: u64,
        answers: Vec<Answer>,
        window: Duration,
    ) -> (Result<(), DownloadError>, usize, Duration) {
        use axum::body::{Body, Bytes};

        let data = [vec![41_u8; CHUNK as usize], vec![73_u8; MIB as usize]];
        let mut snapshot = manifest();
        snapshot.disk.bytes = CHUNK + MIB;
        snapshot.chunks = (0..)
            .zip(&data)
            .map(|(index, data)| super::super::Chunk {
                index,
                sha256: checksum(data),
            })
            .collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let store = test_store(listener.local_addr().unwrap());
        let key = |index: usize| {
            format!(
                "/backups/{}",
                store.chunk_key(&snapshot.chunks[index].sha256)
            )
        };
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let [first, second] = data.clone();
        let router = Router::new()
            .route(&key(0), get(move || async move { first }))
            .route(
                &key(1),
                get({
                    let requests = Arc::clone(&requests);
                    move || async move {
                        let request = requests.fetch_add(1, Ordering::AcqRel);
                        let answer = axum::http::Response::builder();
                        let body = match answers[request.min(answers.len() - 1)] {
                            Answer::Status(status, code) => {
                                return answer
                                    .status(status)
                                    .body(Body::from(format!("<Error><Code>{code}</Code></Error>")))
                                    .unwrap();
                            }
                            Answer::CutOff => {
                                let half = second[..second.len() / 2].to_vec();
                                Body::new(CutOffBody(Some(Bytes::from(half))))
                            }
                            Answer::WrongData => Body::from(vec![74_u8; second.len()]),
                            Answer::Nothing => std::future::pending().await,
                            Answer::Data => Body::from(second),
                        };
                        answer.body(body).unwrap()
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        tokio::task::spawn_blocking(move || {
            let service = BackupService::new(
                Some(store),
                Policy::default(),
                rate,
                rate,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            let guard = Guard {
                store: service.store().unwrap(),
                id: Uuid::new_v4(),
                gc: false,
                unresolved_write: false,
                needs_inventory_rescan: false,
                signed_at_ms: None,
                pending_deletes: PendingDeletes::default(),
                change: None,
            };
            let cancelled = std::sync::atomic::AtomicBool::new(false);
            let expires = pp_vmm::create_clock_us() + window.as_micros() as u64;
            let started = std::time::Instant::now();
            let result = service.download(
                &guard,
                &mut file,
                &snapshot,
                CreateCheck::new(&cancelled, expires),
            );
            let took = started.elapsed();
            if result.is_ok() {
                file.rewind().unwrap();
                let mut contents = Vec::new();
                file.read_to_end(&mut contents).unwrap();
                assert!(contents == data.concat(), "the disk has other data");
            }
            (result, requests.load(Ordering::Acquire), took)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_restore_goes_on_after_the_storage_was_away() {
        let away = Answer::Status(StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable");
        for interruption in [
            away,
            Answer::Status(StatusCode::FORBIDDEN, "SlowDown"),
            Answer::CutOff,
        ] {
            let (result, requests, took) =
                download_with(vec![interruption, Answer::Data], Duration::from_secs(60)).await;
            assert_eq!((result, requests), (Ok(()), 2), "{interruption:?}");
            assert!(took >= Duration::from_secs(1), "{interruption:?} {took:?}");
        }
        // The pauses grow: one second, then two.
        let (result, requests, took) =
            download_with(vec![away, away, Answer::Data], Duration::from_secs(60)).await;
        assert_eq!((result, requests), (Ok(()), 3));
        assert!(took >= Duration::from_secs(3), "{took:?}");
    }

    #[tokio::test]
    async fn a_restore_does_not_repeat_what_cannot_get_better() {
        for (answer, expected) in [
            (
                Answer::Status(StatusCode::FORBIDDEN, "AccessDenied"),
                BackupError::Unavailable,
            ),
            (
                Answer::Status(StatusCode::NOT_FOUND, "NoSuchKey"),
                BackupError::Corrupt,
            ),
            (Answer::WrongData, BackupError::Corrupt),
        ] {
            let (result, requests, _) =
                download_with(vec![answer, Answer::Data], Duration::from_secs(60)).await;
            assert_eq!((result, requests), (Err(expected.into()), 1), "{answer:?}");
        }
    }

    #[tokio::test]
    async fn a_restore_ends_with_its_own_time_while_the_storage_is_away() {
        let away = Answer::Status(StatusCode::INTERNAL_SERVER_ERROR, "InternalError");
        let (result, requests, took) = download_with(vec![away], Duration::from_secs(2)).await;
        assert_eq!(result, Err(BackupError::Unavailable.into()));
        assert!(requests >= 2);
        // Not after the pause of two seconds that had just begun.
        assert!(took < Duration::from_millis(2900), "{took:?}");
    }

    #[tokio::test]
    async fn only_a_restore_without_an_open_fault_was_too_slow() {
        let slow = async |answers, ms| {
            let file = tempfile::tempfile().unwrap();
            let window = Duration::from_millis(ms);
            download_at(file, 2 * MIB, answers, window).await.0
        };
        // Its own speed limit is the only reason.
        assert_eq!(
            slow(vec![Answer::Data], 3_500).await,
            Err(DownloadError::TooSlow)
        );
        // No answer looks the same as a slow storage.
        let (result, ..) = download_with(vec![Answer::Nothing], Duration::from_secs(3)).await;
        assert_eq!(result, Err(DownloadError::TooSlow));
        // The time ends while the first part is written, and the other one has failed by
        // then. Or it ends after that, in the pause before the next try.
        let away = Answer::Status(StatusCode::SERVICE_UNAVAILABLE, "ServiceUnavailable");
        for ms in [3_500, 5_000] {
            assert_eq!(
                slow(vec![away, Answer::Data], ms).await,
                Err(BackupError::Unavailable.into()),
                "{ms}"
            );
        }
        // It was away, but the time was also too short without that.
        let file = tempfile::tempfile().unwrap();
        let window = Duration::from_millis(19_400);
        let (result, ..) = download_at(file, MIB / 2, vec![away, Answer::Data], window).await;
        assert_eq!(result, Err(DownloadError::TooSlow));
        assert_eq!(
            slow(vec![Answer::WrongData], 10_000).await,
            Err(BackupError::Corrupt.into())
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_disk_that_cannot_be_written_is_not_a_slow_restore() {
        use std::os::fd::{AsRawFd, FromRawFd};
        let fd = unsafe { libc::memfd_create(c"full".as_ptr(), libc::MFD_ALLOW_SEALING) };
        assert!(fd >= 0);
        let file = unsafe { File::from_raw_fd(fd) };
        // It can still grow, but every write fails.
        let sealed =
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_WRITE) };
        assert_eq!(sealed, 0);
        let answers = vec![Answer::Nothing];
        let window = Duration::from_secs(60);
        let (result, ..) = download_at(file, 1024 * MIB, answers, window).await;
        assert_eq!(result, Err(BackupError::Capture.into()));
    }

    #[tokio::test]
    async fn coordination_probe_reports_stale_registrations_and_recovers() {
        let response = Arc::new(Mutex::new((StatusCode::OK, String::new())));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/backups/test/v1/coordination.json",
            get({
                let response = Arc::clone(&response);
                move || async move {
                    let (status, body) = response.lock().unwrap().clone();
                    (status, [(ETAG, "\"revision\"")], body)
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let store = test_store(address);
        let service = BackupService::new(
            Some(store),
            Policy::default(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            std::num::NonZeroU32::new(60).unwrap(),
        );
        let reply = |status, body| *response.lock().unwrap() = (status, body);
        let now = pp_vmm::unix_millis().unwrap();
        let fresh = Uuid::new_v4();
        let stale = Uuid::new_v4();
        let revision = Uuid::new_v4();
        let fresh_entry = json!({"holder": fresh, "started_at_ms": now, "owner":{"host_id":"source-host","future":1}});
        let stale_entry = json!({"holder": stale, "started_at_ms": now - 120_000});
        reply(
            StatusCode::OK,
            json!({"revision": revision, "gc": null, "transfers": [fresh_entry]}).to_string(),
        );
        service.poll_coordination().await;
        let (_, health) = service.status(false);
        assert!(!health.check.degraded);
        assert_eq!(
            health
                .coordination
                .as_ref()
                .unwrap()
                .oldest_registration
                .as_ref()
                .unwrap()
                .owner
                .as_ref()
                .unwrap()
                .host_id,
            "source-host"
        );
        assert_eq!(
            health
                .coordination
                .unwrap()
                .oldest_registration
                .unwrap()
                .holder,
            fresh
        );

        reply(
            StatusCode::OK,
            json!({"revision": revision, "gc": null, "transfers": [fresh_entry, stale_entry]})
                .to_string(),
        );
        service.poll_coordination().await;
        service.record(Ok(()), RecoveryErrorClass::Backup);
        let (_, health) = service.status(false);
        assert!(health.check.degraded);
        let wire = serde_json::to_value(health).unwrap();
        assert_eq!(wire["degraded"], true);
        assert_eq!(wire["coordination"]["gc_blocks_transfers"], false);
        let oldest = &wire["coordination"]["oldest_registration"];
        assert_eq!(oldest["holder"], json!(stale));
        assert!(oldest["age_seconds"].as_u64().unwrap() >= 120);

        reply(
            StatusCode::OK,
            json!({"revision": revision, "gc": stale_entry, "transfers": []}).to_string(),
        );
        service.poll_coordination().await;
        let (_, health) = service.status(false);
        assert!(health.check.degraded);
        assert!(health.coordination.unwrap().gc_blocks_transfers);

        reply(
            StatusCode::OK,
            json!({"revision": revision, "gc": stale, "transfers": []}).to_string(),
        );
        service.poll_coordination().await;
        let (_, health) = service.status(false);
        assert!(health.check.degraded);
        assert_eq!(
            health.coordination.unwrap().oldest_registration,
            Some(BackupRegistration {
                holder: stale,
                owner: None,
                age_seconds: None
            })
        );

        let missing = "<Error><Code>NoSuchKey</Code></Error>";
        reply(StatusCode::NOT_FOUND, missing.into());
        service.poll_coordination().await;
        let (_, health) = service.status(false);
        assert!(!health.check.degraded);
        let coordination = health.coordination.unwrap();
        assert!(coordination.oldest_registration.is_none());
        assert!(!coordination.gc_blocks_transfers);

        reply(
            StatusCode::FORBIDDEN,
            "<Error><Code>AccessDenied</Code></Error>".into(),
        );
        service.poll_coordination().await;
        let (_, health) = service.status(false);
        assert!(health.check.degraded);
        // Automatic backups are off, but what uses the storage cannot work.
        assert_eq!(health.check.status, BackupHealthStatus::Failed);
        assert_eq!(health.coordination_error, Some(BackupError::Unavailable));
        assert!(health.coordination.is_none());

        reply(StatusCode::NOT_FOUND, missing.into());
        service.poll_coordination().await;
        let (_, health) = service.status(false);
        assert!(!health.check.degraded);
        assert_eq!(health.check.status, BackupHealthStatus::Off);
        assert!(health.coordination_error.is_none());
    }

    #[tokio::test]
    #[ignore = "requires the MinIO service and PP_BACKUP_* settings"]
    async fn minio_state_backup_round_trip() {
        let config = Config::from_env()
            .unwrap()
            .expect("configure the test bucket");
        let store = S3::new(config).await;
        let maintenance = S3::new(Config::from_env().unwrap().unwrap()).await;
        store
            .client
            .create_bucket()
            .bucket(&store.bucket)
            .send()
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || {
            let service = BackupService::new(
                Some(store),
                Policy::default(),
                1024 * MIB,
                1024 * MIB,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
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
            assert!(service.list(None, None).unwrap().items.is_empty());
            assert_eq!(service.lookup(first.id, None), Err(BackupError::Missing));

            // Seed an old, unreferenced chunk, then interleave GC between
            // the export's deduplication check and manifest publication.
            let later = pp_vmm::unix_millis().unwrap() as i64 + 2 * ORPHAN_GRACE_MS;
            let mut reused_chunk = vec![0; CHUNK as usize];
            disk.rewind().unwrap();
            disk.read_exact(&mut reused_chunk).unwrap();
            let reused = checksum(&reused_chunk);
            let mut export = handle.block_on(store.transfer()).unwrap();
            assert_eq!(
                handle.block_on(store.put_chunk(&reused, reused_chunk)),
                Ok(true)
            );
            service
                .upload_chunks(&export, &mut disk, &mut first, None, service.rate, &|| {
                    Ok(())
                })
                .unwrap();
            assert_eq!(first.chunks[0].sha256, reused);
            assert_eq!(first.uploaded_bytes, MIB);
            assert!(matches!(
                handle.block_on(maintenance.gc(later, 30, true)),
                Err(BackupError::Busy)
            ));
            let preview = handle.block_on(maintenance.gc(later, 30, false)).unwrap();
            let registrations = preview.registrations.unwrap();
            assert!(registrations.gc.is_none());
            assert_eq!(registrations.transfers.len(), 1);
            assert_eq!(registrations.transfers[0].holder, export.id);
            assert!(registrations.transfers[0].age_seconds.is_some());
            handle
                .block_on(export.commit(&first, INITIAL_GENERATION))
                .unwrap();
            // A replacement host can register a restore as soon as it sees a
            // committed manifest, even if the exporter exits before release.
            let restore = handle.block_on(maintenance.transfer()).unwrap();
            handle.block_on(export.release()).unwrap();
            assert!(matches!(
                handle.block_on(store.gc(later, 30, true)),
                Err(BackupError::Busy)
            ));
            handle.block_on(restore.release()).unwrap();
            let gc = handle.block_on(maintenance.acquire(true, None)).unwrap();
            assert!(matches!(
                handle.block_on(store.transfer()),
                Err(BackupError::Busy)
            ));
            let preview = handle.block_on(store.gc(later, 30, false)).unwrap();
            let registrations = preview.registrations.unwrap();
            assert!(registrations.transfers.is_empty());
            assert_eq!(registrations.gc.unwrap().holder, gc.id);
            handle.block_on(gc.release()).unwrap();
            assert_eq!(
                first
                    .chunks
                    .iter()
                    .map(|chunk| chunk.index)
                    .collect::<Vec<_>>(),
                [0, 3]
            );
            let summary = service.lookup(first.id, None).unwrap();
            assert_eq!(summary.status, BackupStatus::Complete);
            assert_eq!(summary.source.labels["project"], "build-cache");

            let mut repeat = manifest();
            repeat.source = first.source.clone();
            repeat.captured_at_ms = first.captured_at_ms + 1;
            service
                .upload(
                    &|| Ok(()),
                    Disk::File(&mut disk),
                    &mut repeat,
                    None,
                    None,
                    &mut Ok(()),
                )
                .unwrap();
            assert_eq!(repeat.uploaded_bytes, 0);
            assert_eq!(repeat.chunks, first.chunks);
            // Nothing new was stored, but a restore still loads both blocks.
            let found = service.lookup(repeat.id, None).unwrap();
            assert_eq!(found.uploaded_bytes, Some(0));
            assert_eq!(found.restore_bytes, Some(CHUNK + MIB));
            assert_eq!(found.generation, None);
            assert_eq!(service.list(None, None).unwrap().items.len(), 2);
            let encrypted = handle
                .block_on(
                    store
                        .client
                        .head_object()
                        .bucket(&store.bucket)
                        .key(store.manifest_key(first.id, None))
                        .send(),
                )
                .unwrap();
            assert_eq!(
                encrypted.server_side_encryption(),
                Some(&ServerSideEncryption::Aes256)
            );

            let mut recovered = tempfile::tempfile().unwrap();
            let restore = handle.block_on(maintenance.transfer()).unwrap();
            service
                .download(&restore, &mut recovered, &first, CreateCheck::default())
                .unwrap();
            handle.block_on(restore.release()).unwrap();
            let read = |file: &mut std::fs::File| {
                file.rewind().unwrap();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                bytes
            };
            assert_eq!(read(&mut recovered), read(&mut disk));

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
            assert_eq!(service.list(None, None).unwrap().items.len(), 2);
            let key = store.chunk_key(&first.chunks[0].sha256);
            handle.block_on(store.delete(&key)).unwrap();
            assert_eq!(
                handle.block_on(store.conditional_put(
                    &key,
                    vec![42; CHUNK as usize],
                    "application/octet-stream",
                    None,
                    None
                )),
                Ok(true)
            );
            let mut rejected = tempfile::tempfile().unwrap();
            let restore = handle.block_on(maintenance.transfer()).unwrap();
            let failed = service.download(&restore, &mut rejected, &first, CreateCheck::default());
            handle.block_on(restore.release()).unwrap();
            assert_eq!(failed, Err(BackupError::Corrupt.into()));
            service.record(Err(BackupError::Corrupt), RecoveryErrorClass::Backup);
            assert!(service.status(false).1.check.degraded);
            let policy = gc::CleanupPolicy {
                retention_days: std::num::NonZeroU16::MIN,
                tiered_retention: false,
            };
            let preview = handle.block_on(store.preview_gc(later, policy)).unwrap();
            assert_eq!(
                preview.safety_stop,
                Some(gc::CleanupStopReason::RetentionPolicyChanged)
            );
            let bytes = serde_json::to_vec(&preview).unwrap();
            let approved = gc::CleanupPreview::from_json(&bytes, Some(&checksum(&bytes))).unwrap();
            let expire =
                handle.block_on(store.apply_gc(later, approved, gc::CleanupTiming::default()));
            assert_eq!(expire.status, gc::CleanupStatus::Complete);
            assert_eq!(expire.deleted.snapshots, 1);
            assert_eq!(expire.deleted.chunks, 0);
            assert_eq!(service.list(None, None).unwrap().items.len(), 1);

            let placement = Placement {
                sandbox_id: first.source.id,
                generation: INITIAL_GENERATION,
            };
            handle
                .block_on(store.mark_retired(&placement, None))
                .unwrap();
            // The grace period starts at the time in the list, which MinIO gives in
            // milliseconds. The storage's clock only has whole seconds.
            let listed = handle.block_on(store.retired_placements(i64::MAX)).unwrap();
            let marked = listed.standalone_deleted[&placement.sandbox_id];
            let now = handle.block_on(store.cleanup_now()).unwrap();
            assert!(marked / 1000 <= now / 1000, "{marked} {now}");
            for (cutoff, ended) in [
                (now - ORPHAN_GRACE_MS, false),
                (marked - 1, false),
                (marked, true),
            ] {
                let retired = handle.block_on(store.retired_placements(cutoff)).unwrap();
                assert_eq!(
                    retired.contains(placement.sandbox_id, placement.generation),
                    ended,
                    "{cutoff}"
                );
            }
            let grace = handle
                .block_on(store.gc(marked + ORPHAN_GRACE_MS - 1, 1, true))
                .unwrap();
            assert_eq!(grace.expired_manifests, 0);
            let retired = handle
                .block_on(store.gc(now + 2 * ORPHAN_GRACE_MS, 1, true))
                .unwrap();
            assert_eq!(retired.status, gc::CleanupStatus::Complete);
            assert_eq!(retired.expired_manifests, 1);
            assert!(service.list(None, None).unwrap().items.is_empty());
        })
        .await
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires MinIO and a reflink XFS mount at PP_BACKUP_TEST_XFS_DIR"]
    async fn minio_incremental_xfs_round_trip() {
        use std::os::{fd::AsRawFd, unix::fs::FileExt};

        let directory = std::env::var_os("PP_BACKUP_TEST_XFS_DIR").expect("configure XFS mount");
        let mut config = Config::from_env().unwrap().unwrap();
        config.bucket = format!("paperplanes-xfs-{}", Uuid::new_v4().simple());
        let store = S3::new(config).await;
        store
            .client
            .create_bucket()
            .bucket(&store.bucket)
            .send()
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || {
            let mut service = BackupService::new(
                Some(store),
                Policy::default(),
                1024 * MIB,
                1024 * MIB,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            let source = tempfile::tempfile_in(&directory).unwrap();
            let size = 8 * CHUNK + MIB;
            source.set_len(size).unwrap();
            for index in [0, 1, 2, 4, 5, 7, 8] {
                let len = (size - index * CHUNK).min(CHUNK);
                source
                    .write_all_at(&vec![index as u8 + 1; len as usize], index * CHUNK)
                    .unwrap();
            }
            let sandbox = Uuid::new_v4();
            let capture = |service: &BackupService, base: Option<&super::super::Base>| {
                let mut disk = tempfile::tempfile_in(&directory).unwrap();
                assert_eq!(
                    unsafe { libc::ioctl(disk.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) },
                    0,
                    "XFS reflink failed: {}",
                    std::io::Error::last_os_error()
                );
                let mut snapshot = manifest();
                snapshot.source.id = sandbox;
                snapshot.disk.bytes = source.metadata().unwrap().len();
                let verified_at = service
                    .upload(
                        &|| Ok(()),
                        Disk::File(&mut disk),
                        &mut snapshot,
                        base,
                        None,
                        &mut Ok(()),
                    )
                    .unwrap();

                let handle = tokio::runtime::Handle::current();
                let transfer = handle
                    .block_on(service.store().unwrap().transfer())
                    .unwrap();
                let mut recovered = tempfile::tempfile().unwrap();
                service
                    .download(&transfer, &mut recovered, &snapshot, CreateCheck::default())
                    .unwrap();
                handle.block_on(transfer.release()).unwrap();
                assert_eq!(snapshot.disk.bytes, recovered.metadata().unwrap().len());
                let mut expected = vec![0; CHUNK as usize];
                let mut actual = vec![0; CHUNK as usize];
                for offset in (0..snapshot.disk.bytes).step_by(CHUNK as usize) {
                    let len = (snapshot.disk.bytes - offset).min(CHUNK) as usize;
                    source.read_exact_at(&mut expected[..len], offset).unwrap();
                    recovered.read_exact_at(&mut actual[..len], offset).unwrap();
                    assert!(
                        actual[..len] == expected[..len],
                        "restored bytes differ at offset {offset}"
                    );
                }
                service.bases().retain(disk, snapshot, verified_at);
                service.bases().take(sandbox).unwrap()
            };

            let first = capture(&service, None);
            let checks = tempfile::tempdir().unwrap();
            service.checks_dir = Some(checks.path().into());
            let checked_at = pp_vmm::unix_millis().unwrap();
            service
                .save_check(
                    first.manifest.id,
                    &first.manifest,
                    INITIAL_GENERATION,
                    checked_at,
                    checked_at,
                )
                .unwrap();
            let mut still_shared = tempfile::tempfile_in(&directory).unwrap();
            assert_eq!(
                unsafe { libc::ioctl(still_shared.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) },
                0
            );
            let mut unchanged = manifest();
            unchanged.source = first.manifest.source.clone();
            unchanged.disk = first.manifest.disk.clone();
            unchanged.captured_at_ms = checked_at;
            let baseline = service
                .store()
                .unwrap()
                .put_requests
                .load(Ordering::Relaxed);
            service
                .complete_capture(&mut still_shared, &mut unchanged, Some(&first), None, true)
                .unwrap();
            assert_eq!(unchanged.id, first.manifest.id);
            assert_eq!(service.unchanged_disk_reads.load(Ordering::Relaxed), 0);
            assert_eq!(
                service
                    .store()
                    .unwrap()
                    .put_requests
                    .load(Ordering::Relaxed),
                baseline
            );

            let mtime = source.metadata().unwrap().modified().unwrap();
            let mut random = 10249_u64;
            for _ in 0..128 {
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let offset = (random % (3 * CHUNK / 4096)) * 4096;
                source.write_all_at(&[0xfe; 4096], offset).unwrap();
            }
            // Allocate in an old hole and punch out a whole allocated chunk.
            source
                .write_all_at(&[0xab; 4096], 3 * CHUNK + 4096)
                .unwrap();
            assert_eq!(
                unsafe {
                    libc::fallocate(
                        source.as_raw_fd(),
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                        (5 * CHUNK) as libc::off_t,
                        CHUNK as libc::off_t,
                    )
                },
                0
            );
            source
                .set_times(std::fs::FileTimes::new().set_modified(mtime))
                .unwrap();
            assert_eq!(source.metadata().unwrap().modified().unwrap(), mtime);
            assert_eq!(source.metadata().unwrap().len(), size);
            let next = capture(&service, Some(&first));
            assert_eq!(
                next.verified_at, first.verified_at,
                "expected the incremental path"
            );
            assert_eq!(next.manifest.uploaded_bytes, 4 * CHUNK);
            assert!(!next.manifest.chunks.iter().any(|chunk| chunk.index == 5));
            assert_eq!(
                next.manifest.chunks.iter().find(|chunk| chunk.index == 7),
                first.manifest.chunks.iter().find(|chunk| chunk.index == 7)
            );

            source.set_len(7 * CHUNK + MIB).unwrap();
            let truncated = capture(&service, Some(&next));
            assert!(truncated.verified_at > next.verified_at);
            source.set_len(size).unwrap();
            source.write_all_at(&[0xf0; 4096], size - 4096).unwrap();
            let extended = capture(&service, Some(&truncated));
            assert!(extended.verified_at > truncated.verified_at);

            // A full verification is due even while the base is still valid.
            service.full_verify = Duration::from_nanos(1);
            let verified = capture(&service, Some(&extended));
            assert!(verified.verified_at > extended.verified_at);
            service.full_verify = DEFAULT_FULL_VERIFY;

            // If the base manifest has expired, its chunks are no longer pinned
            // by GC. Export must read the disk and repair missing objects.
            let handle = tokio::runtime::Handle::current();
            let store = service.store().unwrap();
            let tail = &verified.manifest.chunks.last().unwrap().sha256;
            handle
                .block_on(store.delete(&store.manifest_key(verified.manifest.id, None)))
                .unwrap();
            handle
                .block_on(store.delete(&store.chunk_key(tail)))
                .unwrap();
            let repaired = capture(&service, Some(&verified));
            assert!(repaired.verified_at > verified.verified_at);
            assert_eq!(repaired.manifest.uploaded_bytes, MIB);

            let restarted = capture(&service, None);
            assert!(restarted.verified_at > repaired.verified_at);
            assert_eq!(restarted.manifest.chunks, repaired.manifest.chunks);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires the MinIO service and PP_BACKUP_* settings"]
    async fn minio_state_backup_round_trip_hosted_isolation() {
        let config = |account: &str, bucket: &str| {
            let mut config = Config::from_env()
                .unwrap()
                .expect("configure the test bucket");
            config.bucket = bucket.into();
            config.account = Some(account.to_owned());
            config
        };
        let bucket = format!("hosted-test-{}", Uuid::new_v4());
        let alice = S3::new(config("alice", &bucket)).await;
        let replacement = S3::new(config("alice", &bucket)).await;
        let bob = S3::new(config("bob", &bucket)).await;
        alice
            .client
            .create_bucket()
            .bucket(&bucket)
            .send()
            .await
            .unwrap();

        let mut snapshot = manifest();
        snapshot.account_id = Some("alice".to_owned());
        let source = snapshot.source.id;
        let id = snapshot.id;
        let mut writer = alice.transfer().await.unwrap();
        writer.commit(&snapshot, INITIAL_GENERATION).await.unwrap();
        writer.release().await.unwrap();
        assert_eq!(
            replacement.list(None, Some(source)).await.unwrap().items,
            vec![id]
        );
        assert_eq!(
            replacement.manifest(id, Some(source)).await.unwrap(),
            snapshot
        );
        assert!(bob.list(None, Some(source)).await.unwrap().items.is_empty());
        assert_eq!(
            bob.manifest(id, Some(source)).await,
            Err(BackupError::Missing)
        );
        assert_eq!(
            replacement.manifest(id, Some(Uuid::new_v4())).await,
            Err(BackupError::Missing)
        );

        let now = i64::try_from(pp_vmm::unix_millis().unwrap()).unwrap();
        assert_eq!(
            replacement
                .gc(now + 6 * ORPHAN_GRACE_MS, 7, true)
                .await
                .unwrap()
                .expired_manifests,
            0
        );
        assert_eq!(
            replacement
                .gc(now + 8 * ORPHAN_GRACE_MS, 7, true)
                .await
                .unwrap()
                .expired_manifests,
            0
        );

        let bob = BackupService::new(
            Some(bob),
            Policy::default(),
            MIB,
            MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        // Even when a caller knows Alice's exact IDs, the isolated node rejects
        // an explicit cross-account request before reaching the object store.
        let alice_source = super::super::HostedSource {
            account_id: "alice".into(),
            sandbox_id: source,
            revision_switch: None,
            sandbox_type: None,
            host_id: None,
        };
        let bob = std::sync::Arc::new(bob);
        let vmm: std::sync::Arc<dyn pp_vmm::Vmm> = std::sync::Arc::new(pp_vmm::FakeVmm::default());
        assert!(matches!(
            bob.call(
                &vmm,
                super::super::Request::List {
                    cursor: None,
                    hosted: Some(alice_source.clone()),
                }
            ),
            super::super::Reply::Error(BackupError::Missing)
        ));
        assert!(matches!(
            bob.call(
                &vmm,
                super::super::Request::Get {
                    id,
                    hosted: Some(alice_source.clone()),
                }
            ),
            super::super::Reply::Error(BackupError::Missing)
        ));
        assert!(matches!(
            bob.restore(
                vmm.as_ref(),
                Uuid::new_v4(),
                id,
                Some(&alice_source),
                pp_profile::built_in_profiles().unwrap().remove(0),
                CreateCheck::default()
            ),
            Err(super::super::RestoreError::Backup(BackupError::Missing))
        ));
    }
}
