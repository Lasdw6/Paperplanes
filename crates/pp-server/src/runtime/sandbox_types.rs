use super::{Runtime, RuntimeError, hosted::HostedEnrollment};
use pp_api::hosted::LeasePolicy;
use pp_profile::{
    Egress, EgressMode, Lifecycle, OnWake, Profile, Resources, SleepPolicy, StartMode,
};
use pp_store::{
    HostedTypeState, HostedTypeUpdate, HostedTypeVersion, Store, StoreError, TypeSleep,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::Arc;

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const SPEC_V1: &str = "sandbox-type-spec/v1";
const SPEC_V2: &str = "sandbox-type-spec/v2";

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Internet {
    Blocked,
    Open,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TypeResources {
    disk_mb: NonZeroU32,
    memory_mb: NonZeroU32,
    shm_mb: u32,
    vcpu: NonZeroU16,
}

/// How sandboxes of a type sleep. New in the second version of the spec.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SleepSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_background: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_connections: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_seconds: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    keep_memory: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_sleep_seconds: Option<NonZeroU32>,
    mode: SleepMode,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SleepMode {
    Never,
    Fixed,
}

impl SleepSpec {
    /// The policy, and whether sleep keeps the memory.
    fn policy(self) -> Result<Option<(SleepPolicy, bool)>, TypeError> {
        const DAY: u32 = 86_400;
        match self {
            Self {
                mode: SleepMode::Never,
                allow_background: None,
                allow_connections: None,
                idle_seconds: None,
                keep_memory: None,
                max_sleep_seconds: None,
            } => Ok(None),
            Self {
                mode: SleepMode::Fixed,
                allow_background: Some(allow_background),
                allow_connections: Some(allow_connections),
                idle_seconds: Some(idle_seconds),
                keep_memory: Some(keep_memory),
                max_sleep_seconds: Some(max_sleep_seconds),
            } if (60..=DAY).contains(&idle_seconds.get())
                && (60..=DAY).contains(&max_sleep_seconds.get()) =>
            {
                Ok(Some((
                    SleepPolicy {
                        enabled: true,
                        idle_seconds,
                        allow_background,
                        allow_connections,
                        max_sleep_seconds,
                    },
                    keep_memory,
                )))
            }
            _ => Err(TypeError::Invalid),
        }
    }
}

// Fields are declared in canonical key order, including nested objects.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TypeSpec {
    base: String,
    pub internet: Internet,
    pub lease: LeasePolicy,
    #[serde(deserialize_with = "required_nullable")]
    pub max_per_server: Option<NonZeroU32>,
    // `Some(None)` is an explicit null, which every v2 spec without a command has.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    on_wake: Option<Option<OnWake>>,
    resources: TypeResources,
    schema: String,
    #[serde(default, deserialize_with = "present", skip_serializing)]
    sleep: Option<serde_json::Value>,
}

fn required_nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(input)
}

#[derive(Debug, thiserror::Error)]
pub enum TypeError {
    #[error("sandbox type request is invalid")]
    Invalid,
    #[error("sandbox type version is stale")]
    Stale,
    #[error("sandbox type image is unavailable")]
    ImageMissing,
    #[error("sandbox type is too large for this server")]
    TooLarge { resource: &'static str, limit: u64 },
    #[error("sandbox type exceeds a server limit")]
    LimitExceeded,
    #[error("this server's internet switch is off")]
    InternetDisabled,
    #[error("could not check this server's internet switch")]
    InternetCheckFailed,
    #[error("owner passkey approval is required")]
    ApprovalRequired,
    #[error("owner passkey approval is invalid")]
    ApprovalInvalid,
    #[error("sleep policies are unavailable in this sandbox type schema")]
    SleepUnavailable,
    #[error("sandbox type catalog is full")]
    TooMany,
}

impl From<TypeError> for RuntimeError {
    fn from(error: TypeError) -> Self {
        Self::SandboxType(error)
    }
}

impl TypeSpec {
    fn canonical(&self) -> Result<String, TypeError> {
        let mut spec = serde_json::to_string(self).map_err(|_| TypeError::Invalid)?;
        if self.schema == SPEC_V2 {
            // `sleep` is the last key.
            let sleep =
                serde_json::to_string(&self.sleep_spec()?).map_err(|_| TypeError::Invalid)?;
            spec.truncate(spec.len() - 1);
            spec.push_str(&format!(r#","sleep":{sleep}}}"#));
        }
        Ok(spec)
    }

    fn sleep_spec(&self) -> Result<SleepSpec, TypeError> {
        self.sleep
            .as_ref()
            .and_then(|sleep| SleepSpec::deserialize(sleep).ok())
            .ok_or(TypeError::Invalid)
    }

    /// What this type says about sleep. With the first spec, sandboxes never sleep.
    fn sleep(&self) -> Result<TypeSleep, TypeError> {
        if self.schema != SPEC_V2 {
            return Ok(TypeSleep::default());
        }
        let on_wake = self.on_wake.clone().ok_or(TypeError::Invalid)?;
        if let Some(command) = &on_wake {
            command.validate().map_err(|_| TypeError::Invalid)?;
        }
        let policy = self.sleep_spec()?.policy()?;
        // Without sleep there is no wake to run a command after.
        if policy.is_none() && on_wake.is_some() {
            return Err(TypeError::Invalid);
        }
        Ok(TypeSleep {
            policy: policy.map(|(policy, _)| policy),
            keep_memory: policy.is_none_or(|(_, keep_memory)| keep_memory),
            on_wake,
        })
    }

    fn verify(&self, revision: &str) -> Result<String, TypeError> {
        let canonical = self.canonical()?;
        let digest = Sha256::digest(canonical.as_bytes());
        if revision != format!("sha256-{digest:x}")
            || !match self.schema.as_str() {
                SPEC_V1 => self.on_wake.is_none(),
                SPEC_V2 => true,
                _ => false,
            }
            || self.base != "agent"
        {
            return Err(TypeError::Invalid);
        }
        self.sleep()?;
        if self.lease.maximum_seconds > 86_400 {
            return Err(TypeError::LimitExceeded);
        }
        Ok(canonical)
    }

    fn compile(
        &self,
        type_id: &str,
        revision: &str,
        base: &Profile,
        limit: NonZeroU32,
    ) -> Result<Profile, TypeError> {
        let resources = Resources {
            vcpu: self.resources.vcpu,
            memory_mb: self.resources.memory_mb,
            disk_mb: self.resources.disk_mb,
            shm_mb: self.resources.shm_mb,
            disk_io: None,
        };
        let egress = Egress {
            mode: match self.internet {
                Internet::Blocked => EgressMode::DenyByDefault,
                Internet::Open => EgressMode::Internet,
            },
            allowlist: Vec::new(),
        };
        if resources.memory_mb.get() < 512
            || !resources.memory_mb.get().is_multiple_of(256)
            || resources.disk_mb.get() < 4096
            || !resources.disk_mb.get().is_multiple_of(1024)
            || resources.shm_mb < 64
            || resources.shm_mb > resources.memory_mb.get() / 2
            || self.lease.default_seconds < 60
            || self.lease.default_seconds > self.lease.maximum_seconds
        {
            return Err(TypeError::Invalid);
        }
        if resources == base.resources && egress == base.egress {
            return Ok(base.clone());
        }
        let digest = Sha256::digest(format!("{type_id}\0{revision}"));
        let catalog_id = format!("{digest:x}");
        let mut profile = base.clone();
        profile.id = format!("tv-{}", &catalog_id[..40]);
        profile.resources = resources;
        profile.egress = egress;
        profile.start = StartMode::Cold;
        profile.lifecycle = Lifecycle::Delete;
        profile.sleep = None;
        profile.on_wake = None;
        // Public type admission applies max_per_server across all revisions.
        // The node's disk share uses the server density, independent of this cap.
        profile.admission.max_per_node = limit;
        profile.validate().map_err(|_| TypeError::Invalid)?;
        Ok(profile)
    }

    fn check_limits(&self, limit: NonZeroU32) -> Result<(), TypeError> {
        if self.max_per_server.is_some_and(|maximum| maximum > limit) {
            return Err(TypeError::LimitExceeded);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TypePut {
    pub account_id: String,
    pub host_id: String,
    pub type_id: String,
    pub version: u64,
    pub revision: String,
    pub active: bool,
    pub retain_only: bool,
    #[serde(default, deserialize_with = "present")]
    pub baseline: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub spec: Option<TypeSpec>,
    #[serde(default, deserialize_with = "present")]
    pub approval: Option<serde_json::Value>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

#[derive(Serialize)]
pub(crate) struct TypePutResult {
    pub type_id: String,
    pub version: u64,
    pub revision: String,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<bool>,
    pub result: &'static str,
}

pub(super) struct TypeSelection {
    pub profile: Arc<Profile>,
    pub sleep: TypeSleep,
    pub lease: LeasePolicy,
    pub limit: u32,
}

impl Runtime {
    pub(super) fn select_hosted_type(
        &self,
        store: &Store,
        enrollment: &HostedEnrollment,
        type_id: &str,
        revision: &str,
        restoring: bool,
    ) -> Result<Option<TypeSelection>, RuntimeError> {
        let current = store.hosted_type(&enrollment.account_id, type_id)?;
        if !restoring
            && !current.as_ref().is_some_and(|current| {
                current.active && !current.baseline && revision == current.revision
            })
        {
            return Ok(None);
        }
        let Some(version) = store.hosted_type_version(&enrollment.account_id, type_id, revision)?
        else {
            return Ok(None);
        };
        let spec: TypeSpec = serde_json::from_str(&version.spec).map_err(StoreError::from)?;
        if spec.internet == Internet::Open
            && current.as_ref().is_some_and(|state| {
                state.internet_closed_version >= version.internet_authorized_version
            })
        {
            return Ok(None);
        }
        let limit = if let Some(state) =
            current.filter(|state| !state.baseline && state.revision != revision)
            && let Some(active) =
                store.hosted_type_version(&enrollment.account_id, type_id, &state.revision)?
        {
            let active: TypeSpec = serde_json::from_str(&active.spec).map_err(StoreError::from)?;
            active.max_per_server
        } else {
            spec.max_per_server
        };
        let profile = self
            .profile(&version.catalog_id)?
            .ok_or_else(|| RuntimeError::MissingProfile(version.catalog_id))?;
        Ok(Some(TypeSelection {
            profile,
            sleep: spec.sleep()?,
            lease: spec.lease,
            limit: limit.unwrap_or(self.max_sandboxes).get(),
        }))
    }

    pub(super) fn is_current_restore_revision(
        &self,
        store: &Store,
        enrollment: &HostedEnrollment,
        type_id: &str,
        revision: &str,
    ) -> Result<bool, RuntimeError> {
        if let Some(current) = store.hosted_type(&enrollment.account_id, type_id)? {
            return Ok(current.revision == revision);
        }
        Ok(type_id == "agent"
            && enrollment
                .profiles
                .get(type_id)
                .is_some_and(|profile| profile.revision == revision))
    }

    pub(super) fn hosted_type_restore_limit(
        &self,
        store: &Store,
        enrollment: &HostedEnrollment,
        type_id: &str,
    ) -> Result<Option<u32>, RuntimeError> {
        let Some(current) = store
            .hosted_type(&enrollment.account_id, type_id)?
            .filter(|state| !state.baseline)
        else {
            return Ok(None);
        };
        let version = store
            .hosted_type_version(&enrollment.account_id, type_id, &current.revision)?
            .ok_or(RuntimeError::StorageUnavailable)?;
        let spec: TypeSpec = serde_json::from_str(&version.spec).map_err(StoreError::from)?;
        Ok(Some(
            spec.max_per_server.unwrap_or(self.max_sandboxes).get(),
        ))
    }

    pub(super) fn hosted_baseline(
        &self,
        store: &Store,
        enrollment: &HostedEnrollment,
        type_id: &str,
        revision: &str,
        restoring: bool,
    ) -> Result<Option<LeasePolicy>, RuntimeError> {
        let current = store.hosted_type(&enrollment.account_id, type_id)?;
        if let Some(current) = current {
            if !restoring && (!current.baseline || !current.active) {
                return Ok(None);
            }
            if restoring
                && current.internet_closed_version != 0
                && self
                    .profile(type_id)?
                    .is_some_and(|profile| profile.egress.mode == EgressMode::Internet)
            {
                let approved = !current.baseline
                    && store
                        .hosted_type_version(&enrollment.account_id, type_id, &current.revision)?
                        .is_some_and(|version| {
                            version.internet_authorized_version > current.internet_closed_version
                        });
                if !approved {
                    return Ok(None);
                }
            }
        }
        Ok(enrollment
            .profiles
            .get(type_id)
            .filter(|profile| profile.revision == revision)
            .map(|profile| profile.lease.clone()))
    }

    pub(crate) fn put_hosted_type(
        &self,
        enrollment: &HostedEnrollment,
        request: TypePut,
        check_approval: impl FnOnce(Option<&serde_json::Value>, u64) -> Result<u64, TypeError>,
    ) -> Result<TypePutResult, RuntimeError> {
        self.storage.require_available()?;
        if !enrollment.owns(&request.account_id, &request.host_id) {
            return Err(RuntimeError::NotFound("host enrollment not found"));
        }
        let slug = request.type_id.as_bytes();
        if slug.len() > 63
            || !slug.first().is_some_and(u8::is_ascii_lowercase)
            || !slug
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
            || !(1..=MAX_SAFE_INTEGER).contains(&request.version)
            || (request.type_id != "agent" && enrollment.profiles.contains_key(&request.type_id))
        {
            return Err(TypeError::Invalid.into());
        }
        let canonical = match (&request.spec, request.baseline) {
            (Some(spec), None) => Some(spec.verify(&request.revision)?),
            (None, Some(true))
                if request.type_id == "agent"
                    && !request.retain_only
                    && request.approval.is_none()
                    && enrollment
                        .profiles
                        .get("agent")
                        .is_some_and(|base| base.revision == request.revision) =>
            {
                None
            }
            _ => return Err(TypeError::Invalid.into()),
        };
        let _update = self
            .hosted_type_updates
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?;
        let current = self
            .read_store()?
            .hosted_type(&enrollment.account_id, &request.type_id)?;
        let stopping = !request.active && !request.retain_only;
        if let Some(current) = &current {
            // A stop acknowledged at capacity may still have the prior revision.
            // Replaying that version cannot install a spec or reopen the type.
            let stopped_replay = stopping && !current.active && request.version == current.version;
            if !stopped_replay
                && ((!request.retain_only
                    && (request.version < current.version
                        || (request.version == current.version
                            && (request.revision != current.revision
                                || request.active != current.active
                                || request.baseline.unwrap_or(false) != current.baseline))))
                    || (request.baseline == Some(true) && !current.baseline))
            {
                return Err(TypeError::Stale.into());
            }
        }
        if !request.retain_only
            && current
                .as_ref()
                .is_some_and(|current| current.version == request.version)
        {
            return Ok(TypePutResult {
                type_id: request.type_id,
                version: request.version,
                revision: request.revision,
                active: request.active,
                baseline: request.baseline,
                result: "unchanged",
            });
        }
        let base = self
            .profile("agent")?
            .filter(|_| self.installed_profiles.contains("agent"))
            .ok_or(TypeError::ImageMissing)?;
        if request.baseline == Some(true)
            && request.active
            && base.egress.mode == EgressMode::Internet
            && current
                .as_ref()
                .is_some_and(|row| row.internet_closed_version != 0)
        {
            return Err(TypeError::ApprovalRequired.into());
        }
        let compiled = match &request.spec {
            Some(spec) => Some(spec.compile(
                &request.type_id,
                &request.revision,
                &base,
                self.max_sandboxes,
            )?),
            None => None,
        };
        // A server must be able to stop offering a type even after its limits
        // change. Only a put that can enable creation or restore needs a probe.
        if let (Some(spec), Some(profile)) = (&request.spec, &compiled) {
            if !stopping {
                if profile.resources.disk_mb > enrollment.retained_disk_limit_mib {
                    return Err(TypeError::TooLarge {
                        resource: "disk_mb",
                        limit: enrollment.retained_disk_limit_mib.get().into(),
                    }
                    .into());
                }
                self.check_hosted_type_profile(profile, spec.internet == Internet::Open)?;
                spec.check_limits(self.max_sandboxes)?;
            }
            // The first spec only reserved the key.
            let reserved = spec.schema == SPEC_V1 && spec.sleep.is_some();
            let sleeps = spec.sleep()?.policy.is_some();
            if reserved || (sleeps && !stopping && !self.sleep_enabled()) {
                return Err(TypeError::SleepUnavailable.into());
            }
        }
        if !request.retain_only && request.active {
            let states = self.read_store()?.hosted_types(&enrollment.account_id)?;
            let additions = states
                .iter()
                .filter(|state| state.active && !enrollment.profiles.contains_key(&state.type_id))
                .count()
                + usize::from(
                    current.as_ref().is_none_or(|state| !state.active)
                        && !enrollment.profiles.contains_key(&request.type_id),
                );
            let removals = states
                .iter()
                .filter(|state| {
                    !state.active
                        && state.type_id != request.type_id
                        && enrollment.profiles.contains_key(&state.type_id)
                })
                .count();
            if enrollment.profiles.len() + additions - removals > 100 {
                return Err(TypeError::TooMany.into());
            }
        }
        let mut closed = current
            .as_ref()
            .map_or(0, |current| current.internet_closed_version);
        let retained = if let (Some(spec), Some(compiled), Some(canonical)) =
            (&request.spec, &compiled, canonical)
        {
            if compiled.id != base.id && self.installed_profiles.contains(&compiled.id) {
                return Err(TypeError::Invalid.into());
            }
            let saved = self.read_store()?.hosted_type_version(
                &enrollment.account_id,
                &request.type_id,
                &request.revision,
            )?;
            let authorized = if spec.internet == Internet::Blocked {
                if !request.retain_only {
                    closed = request.version;
                }
                0
            } else {
                let prior = if let Some(current) = &current
                    && !current.baseline
                {
                    self.read_store()?.hosted_type_version(
                        &enrollment.account_id,
                        &request.type_id,
                        &current.revision,
                    )?
                } else {
                    None
                };
                let existing = saved
                    .as_ref()
                    .map_or(0, |saved| saved.internet_authorized_version);
                let previous = prior.map_or(0, |prior| prior.internet_authorized_version);
                let installed_open = request.type_id == "agent"
                    && closed == 0
                    && current.as_ref().is_none_or(|row| row.baseline)
                    && base.egress.mode == EgressMode::Internet
                    && enrollment.profiles.contains_key("agent");
                if stopping || existing > closed {
                    // A stop keeps any existing authorization for this revision.
                    // It cannot authorize a new Open revision.
                    existing
                } else if !request.retain_only && previous > closed {
                    previous
                } else if !request.retain_only && installed_open {
                    request.version
                } else {
                    check_approval(request.approval.as_ref(), closed)?
                }
            };
            Some(HostedTypeVersion {
                type_id: request.type_id.clone(),
                revision: request.revision.clone(),
                catalog_id: saved
                    .as_ref()
                    .map_or_else(|| compiled.id.clone(), |saved| saved.catalog_id.clone()),
                spec: canonical,
                internet_authorized_version: authorized,
            })
        } else {
            None
        };
        let baseline = request.baseline.unwrap_or(false);
        let activation = HostedTypeState {
            type_id: request.type_id.clone(),
            revision: request.revision.clone(),
            version: request.version,
            active: request.active,
            baseline,
            internet_closed_version: closed,
        };
        let profile = compiled.filter(|compiled| compiled.id != base.id);
        let stop_fallback = if !stopping {
            None
        } else if let Some(current) = &current {
            Some((current.revision.as_str(), current.baseline))
        } else {
            enrollment
                .profiles
                .get(request.type_id.as_str())
                .map(|enrolled| (enrolled.revision.as_str(), true))
        };
        let mut store = self.store()?;
        let result = store
            .update_hosted_type(HostedTypeUpdate {
                account: &enrollment.account_id,
                current: (!request.retain_only).then_some(&activation),
                retained: retained.as_ref(),
                stop_fallback,
                profile: profile.as_ref(),
                now_ms: super::now_ms()?,
                enrolled_agent: enrollment.profiles.contains_key("agent"),
            })
            .map_err(|error| match error {
                StoreError::TooManyHostedTypes => TypeError::TooMany.into(),
                _ => RuntimeError::from(error),
            })?;
        // Hold the store through the map update so create sees both or neither.
        // Startup loads committed catalog definitions even if this process dies here.
        if result.applied {
            let mut profiles = self.profiles.write().map_err(|_| RuntimeError::Poisoned)?;
            for id in result.removed_profiles {
                profiles.remove(&id);
            }
            if !result.retained_skipped
                && let Some(profile) = profile
            {
                profiles.insert(profile.id.clone(), Arc::new(profile));
            }
        }
        Ok(TypePutResult {
            type_id: request.type_id,
            version: request.version,
            revision: request.revision,
            active: request.active,
            baseline: request.baseline,
            result: if result.applied {
                "applied"
            } else {
                "unchanged"
            },
        })
    }
}

impl Runtime {
    pub(crate) fn check_hosted_type_profile(
        &self,
        profile: &Profile,
        check_internet: bool,
    ) -> Result<(), RuntimeError> {
        use crate::node::{NodeReply, NodeRequest, TypeProfileRejection::*};

        let NodeReply::TypeProfileCheck(rejection) =
            self.backend.call(NodeRequest::CheckTypeProfile {
                profile: Box::new(profile.clone()),
                check_internet,
            })?
        else {
            return Err(RuntimeError::StorageUnavailable);
        };
        let (resource, limit) = match rejection {
            None => return Ok(()),
            Some(ImageMissing) => return Err(TypeError::ImageMissing.into()),
            Some(DiskBelowImage) => return Err(TypeError::Invalid.into()),
            Some(InternetDisabled) => return Err(TypeError::InternetDisabled.into()),
            Some(InternetCheckFailed) => return Err(TypeError::InternetCheckFailed.into()),
            Some(Vcpu(limit)) => ("vcpu", limit),
            Some(Memory(limit)) => ("memory_mb", limit),
            Some(Disk(limit)) => ("disk_mb", limit),
        };
        Err(TypeError::TooLarge { resource, limit }.into())
    }

    pub(crate) fn verify_hosted_type_approval(&self, approval: &serde_json::Value) -> bool {
        // The privileged node reads the same current root-owned pins as host
        // operations. This works on upgrades that replace only the binaries.
        matches!(
            self.backend
                .call(crate::node::NodeRequest::VerifyTypeApproval {
                    approval: approval.clone()
                }),
            Ok(crate::node::NodeReply::TypeApprovalVerified(true))
        )
    }

    pub(crate) fn list_hosted_types(
        &self,
        account: &str,
    ) -> Result<serde_json::Value, RuntimeError> {
        use serde_json::{Value, json};
        let store = self.store()?;
        let versions = store.hosted_type_versions(account)?;
        let types: Vec<_> = store
            .hosted_types(account)?
            .into_iter()
            .map(|current| {
                let mut value = json!({
                    "type_id": current.type_id,
                    "version": current.version,
                    "revision": current.revision,
                    "active": current.active,
                    "internet_closed_version": current.internet_closed_version,
                });
                if current.baseline {
                    value["baseline"] = json!(true);
                } else {
                    let retained = versions
                        .iter()
                        .find(|version| {
                            version.type_id == current.type_id
                                && version.revision == current.revision
                        })
                        .ok_or(RuntimeError::StorageUnavailable)?;
                    value["spec"] =
                        serde_json::from_str(&retained.spec).map_err(StoreError::from)?;
                    if let Some(profile) = self.profile(&retained.catalog_id)?
                        && let StartMode::Warm {
                            pool_size: Some(size),
                            ..
                        } = profile.start
                    {
                        value["warm_slots"] = json!(size);
                    }
                }
                Ok(value)
            })
            .collect::<Result<_, RuntimeError>>()?;
        let versions: Vec<_> = versions
            .into_iter()
            .map(|version| {
                Ok(json!({
                    "type_id": version.type_id,
                    "revision": version.revision,
                    "spec": serde_json::from_str::<Value>(&version.spec).map_err(StoreError::from)?,
                }))
            })
            .collect::<Result<_, RuntimeError>>()?;
        Ok(json!({ "types": types, "versions": versions }))
    }
}

impl Runtime {
    pub(crate) fn set_hosted_baseline_sleep_policy(
        &self,
        account: &str,
        profile: &str,
        policy: pp_profile::SleepPolicy,
    ) -> Result<(), RuntimeError> {
        let _update = self
            .hosted_type_updates
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?;
        let mut store = self.store()?;
        if store
            .hosted_type(account, profile)?
            .is_some_and(|state| !state.baseline)
        {
            return Err(RuntimeError::Conflict(
                "sleep policy is managed by the sandbox type",
            ));
        }
        if !store.set_profile_sleep_policy(profile, policy)? {
            return Err(RuntimeError::NotFound("profile not found"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
