//! Versioned workload profiles shared by the server and node.

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::num::{NonZeroU16, NonZeroU32};
use thiserror::Error;
use utoipa::ToSchema;

pub const SCHEMA_VERSION: &str = "v0";
// The pinned Firecracker accepts 64. More than 32 has not been tested here.
const MAX_VCPUS: u16 = 32;
pub const INVALID_VCPU_MESSAGE: &str =
    "profile resources.vcpu must be 1 or an even integer from 2 through 32";

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub schema_version: ProfileVersion,
    #[schemars(regex(pattern = "^[a-z][a-z0-9-]{0,62}$"))]
    pub id: String,
    pub resources: Resources,
    pub guest: Guest,
    pub start: StartMode,
    pub lifecycle: Lifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep: Option<SleepPolicy>,
    /// Runs after every wake. Used only while the sandbox can sleep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_wake: Option<OnWake>,
    pub admission: Admission,
    pub readiness: Vec<ReadinessCheck>,
    pub egress: Egress,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SleepPolicy {
    #[serde(default)]
    pub enabled: bool,
    pub idle_seconds: NonZeroU32,
    #[serde(default)]
    pub allow_background: bool,
    #[serde(default)]
    pub allow_connections: bool,
    pub max_sleep_seconds: NonZeroU32,
}

/// A command that runs in the sandbox after every wake, from memory or from disk.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OnWake {
    /// The program and its arguments. It does not run in a shell.
    pub argv: Vec<String>,
    /// How long the command may run.
    #[serde(default = "OnWake::default_timeout_ms")]
    pub timeout_ms: u32,
    /// How long requests wait for the command after a wake. 0 does not wait.
    #[serde(default = "OnWake::default_wait_ms")]
    pub wait_ms: u32,
}

impl OnWake {
    pub const MAX_TIMEOUT_MS: u32 = 300_000;
    pub const MAX_WAIT_MS: u32 = 10_000;
    const MAX_ARGS: usize = 64;
    const MAX_ARG_BYTES: usize = 8 * 1024;

    fn default_timeout_ms() -> u32 {
        30_000
    }

    fn default_wait_ms() -> u32 {
        5_000
    }

    pub fn validate(&self) -> Result<(), InvalidOnWake> {
        // `env` runs the command, so a program must not look like one of its
        // options or variables.
        let program = self.argv.first().is_some_and(|program| {
            !program.is_empty() && !program.starts_with('-') && !program.contains('=')
        });
        if !program || self.argv.iter().any(|arg| arg.contains('\0')) {
            return Err(InvalidOnWake(
                "on_wake needs a program name without '=' or a leading '-', and no NUL",
            ));
        }
        if self.argv.len() > Self::MAX_ARGS
            || self.argv.iter().map(String::len).sum::<usize>() > Self::MAX_ARG_BYTES
        {
            return Err(InvalidOnWake(
                "on_wake accepts at most 64 arguments and 8 KiB in total",
            ));
        }
        if !(1..=Self::MAX_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err(InvalidOnWake(
                "on_wake timeout_ms must be from 1 through 300000",
            ));
        }
        if self.wait_ms > Self::MAX_WAIT_MS {
            return Err(InvalidOnWake("on_wake wait_ms cannot exceed 10000"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Error)]
#[error("{0}")]
pub struct InvalidOnWake(pub &'static str);

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileVersion {
    V0,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    #[schemars(schema_with = "vcpu_schema")]
    pub vcpu: NonZeroU16,
    pub memory_mb: NonZeroU32,
    pub disk_mb: NonZeroU32,
    pub shm_mb: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_io: Option<DiskIo>,
}

#[derive(Debug, Error)]
#[error("{INVALID_VCPU_MESSAGE}")]
pub struct InvalidVcpu;

impl Resources {
    pub fn validate_vcpu(&self) -> Result<(), InvalidVcpu> {
        let count = self.vcpu.get();
        if count > MAX_VCPUS || (count != 1 && !count.is_multiple_of(2)) {
            return Err(InvalidVcpu);
        }
        Ok(())
    }
}

fn vcpu_schema(_: &mut schemars::SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "type": "integer",
        "anyOf": [
            { "const": 1 },
            { "minimum": 2, "maximum": MAX_VCPUS, "multipleOf": 2 }
        ]
    })
}

/// Overrides for the node's default virtio block I/O budget per sandbox.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiskIo {
    pub bandwidth_mib_per_sec: Option<NonZeroU32>,
    pub ops_per_sec: Option<NonZeroU32>,
    /// Refillable bandwidth credits in MiB. Zero uses a small pacing bucket.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub burst_credit_mib: Option<u32>,
    /// Physical read and write ceilings in MiB/s, each capped by the node's limits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_mib_per_sec: Option<NonZeroU32>,
    /// Additional one-time budget. Zero disables the extra burst.
    pub burst_mib: Option<u32>,
    pub burst_ops: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Guest {
    /// Image or root filesystem artifact reference.
    #[schemars(length(min = 1))]
    pub image_ref: String,
    #[schemars(length(min = 1))]
    pub kernel_ref: String,
    pub kernel_args: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum StartMode {
    Cold,
    Warm {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool_size: Option<u16>,
        /// Commands run in order after each clone initializes, with egress blocked.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warmup: Vec<Vec<String>>,
    },
    WarmSnapshot {
        warm_level: WarmLevel,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmLevel {
    /// Capture after guest boot.
    Booted,
    /// Capture after all readiness checks pass.
    Ready,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Lifecycle {
    Delete,
    ParkWhenIdle {
        idle_after_seconds: NonZeroU32,
    },
    Durable {
        /// Destination in local object-store configuration.
        #[schemars(length(min = 1))]
        store_ref: String,
    },
}

#[derive(Clone, Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub max_per_node: NonZeroU32,
    /// Optional ceiling on this profile's aggregate vCPU commitment.
    #[schemars(range(min = 1, max = 8))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_oversubscription: Option<u8>,
    /// Optional ceiling on this profile's aggregate memory commitment.
    #[schemars(range(min = 1, max = 8))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_oversubscription: Option<u8>,
}

impl<'de> Deserialize<'de> for Admission {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PersistedAdmission {
            // Existing installed profiles and SQLite catalog definitions can
            // still contain this formerly accepted field.
            #[serde(rename = "launch_concurrency")]
            _launch_concurrency: Option<NonZeroU32>,
            max_per_node: NonZeroU32,
            cpu_oversubscription: Option<u8>,
            memory_oversubscription: Option<u8>,
        }

        let parsed = PersistedAdmission::deserialize(deserializer)?;
        Ok(Self {
            max_per_node: parsed.max_per_node,
            cpu_oversubscription: parsed.cpu_oversubscription,
            memory_oversubscription: parsed.memory_oversubscription,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadinessCheck {
    GuestAgent {
        timeout_ms: NonZeroU32,
    },
    Http {
        port: NonZeroU16,
        #[schemars(regex(pattern = "^/"))]
        path: String,
        timeout_ms: NonZeroU32,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Egress {
    pub mode: EgressMode,
    pub allowlist: Vec<EgressRule>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressMode {
    DenyByDefault,
    Internet,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EgressRule {
    /// Exact hostname, IP address, or IP CIDR.
    #[schemars(length(min = 1))]
    pub host: String,
    /// Destination TCP port.
    pub port: NonZeroU16,
}

#[derive(Debug, Error)]
#[error("invalid workload profile: {0}")]
pub struct ValidationError(&'static str);

impl Profile {
    /// Checks cross-field constraints and reference syntax after deserialization.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let id = self.id.as_bytes();
        if !id.first().is_some_and(u8::is_ascii_lowercase)
            || id.len() > 63
            || !id
                .iter()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        {
            return Err(ValidationError("id must match ^[a-z][a-z0-9-]{0,62}$"));
        }
        self.resources
            .validate_vcpu()
            .map_err(|_| ValidationError(INVALID_VCPU_MESSAGE))?;
        if self.resources.shm_mb > self.resources.memory_mb.get() {
            return Err(ValidationError("shm_mb cannot exceed memory_mb"));
        }
        if [
            self.admission.cpu_oversubscription,
            self.admission.memory_oversubscription,
        ]
        .into_iter()
        .flatten()
        .any(|ratio| !(1..=8).contains(&ratio))
        {
            return Err(ValidationError(
                "oversubscription ratios must be between 1 and 8",
            ));
        }
        if let StartMode::Warm {
            pool_size: Some(size),
            ..
        } = self.start
            && u32::from(size) > self.admission.max_per_node.get()
        {
            return Err(ValidationError("pool_size cannot exceed max_per_node"));
        }
        if let StartMode::Warm { warmup, .. } = &self.start
            && warmup.iter().any(|argv| {
                argv.first().is_none_or(|program| program.is_empty())
                    || argv.iter().any(|arg| arg.contains('\0'))
            })
        {
            return Err(ValidationError(
                "warmup commands require a program and cannot contain NUL",
            ));
        }
        if let Some(on_wake) = &self.on_wake {
            on_wake
                .validate()
                .map_err(|error| ValidationError(error.0))?;
        }
        if self.guest.image_ref.trim().is_empty() || self.guest.kernel_ref.trim().is_empty() {
            return Err(ValidationError(
                "guest image_ref and kernel_ref are required",
            ));
        }
        if let Lifecycle::Durable { store_ref, .. } = &self.lifecycle
            && store_ref.trim().is_empty()
        {
            return Err(ValidationError("durable lifecycle requires a store_ref"));
        }
        for check in &self.readiness {
            if let ReadinessCheck::Http { path, .. } = check
                && (!path.starts_with('/') || path.starts_with("//") || path.contains('#'))
            {
                return Err(ValidationError(
                    "HTTP readiness requires an origin-relative path",
                ));
            }
        }
        if self.egress.mode == EgressMode::Internet && !self.egress.allowlist.is_empty() {
            return Err(ValidationError(
                "internet egress requires an empty allowlist",
            ));
        }
        if self
            .egress
            .allowlist
            .iter()
            .any(|rule| !valid_host(&rule.host))
        {
            return Err(ValidationError(
                "egress hosts must be exact hostnames, IP addresses, or IP CIDRs",
            ));
        }
        Ok(())
    }
}

fn valid_host(host: &str) -> bool {
    if let Some((host, prefix)) = host.split_once('/') {
        return match (host.parse::<IpAddr>(), prefix.parse::<u8>()) {
            (Ok(IpAddr::V4(_)), Ok(prefix)) => prefix <= 32,
            (Ok(IpAddr::V6(_)), Ok(prefix)) => prefix <= 128,
            _ => false,
        };
    }
    host.parse::<IpAddr>().is_ok()
        || (host.len() <= 253
            && host.split('.').all(|label| {
                label.len() <= 63
                    && label
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && label
                        .as_bytes()
                        .last()
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }))
}

pub fn schema() -> Schema {
    schemars::schema_for!(Profile)
}

pub fn built_in_profiles() -> Result<Vec<Profile>, serde_json::Error> {
    [
        include_str!("../../../profiles/agent.json"),
        include_str!("../../../profiles/browser.json"),
        include_str!("../../../profiles/desktop.json"),
        include_str!("../../../profiles/ci.json"),
    ]
    .into_iter()
    .map(serde_json::from_str)
    .collect()
}

/// Charge for per-sandbox files in addition to the writable disk.
pub const HOSTED_DISK_OVERHEAD_MIB: u64 = 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_in_schema_matches_profile_types() {
        let checked_in = include_str!("../../../contracts/profile/v0/profile.schema.json");
        let schema_json = serde_json::to_string_pretty(&schema()).unwrap();
        assert_eq!(
            checked_in,
            format!("{schema_json}\n"),
            "regenerate with cargo run --quiet -p pp-profile --example export_schema"
        );
    }

    #[test]
    fn validates_vcpu_counts() {
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("../../../profiles/agent.json")).unwrap();
        for count in [1, 2, 32] {
            value["resources"]["vcpu"] = count.into();
            let profile: Profile = serde_json::from_value(value.clone()).unwrap();
            profile.validate().unwrap();
        }
        for count in [3, 33, 34] {
            value["resources"]["vcpu"] = count.into();
            let profile: Profile = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(
                profile.validate().unwrap_err().to_string(),
                format!("invalid workload profile: {INVALID_VCPU_MESSAGE}")
            );
        }
        for count in [serde_json::json!(0), serde_json::json!(1.5)] {
            value["resources"]["vcpu"] = count;
            assert!(serde_json::from_value::<Profile>(value.clone()).is_err());
        }
    }

    #[test]
    fn on_wake_is_optional_and_bounded() {
        let mut profile = built_in_profiles().unwrap().remove(0);
        assert!(!serde_json::to_string(&profile).unwrap().contains("on_wake"));
        let parse = |value: &str| serde_json::from_str::<OnWake>(value).unwrap();
        let command = parse(r#"{"argv":["/bin/start","--fast"]}"#);
        assert_eq!((command.timeout_ms, command.wait_ms), (30_000, 5_000));
        profile.on_wake = Some(command);
        profile.validate().unwrap();
        for invalid in [
            r#"{"argv":[]}"#,
            r#"{"argv":[""]}"#,
            r#"{"argv":["-i"]}"#,
            r#"{"argv":["A=1","sh"]}"#,
            r#"{"argv":["sh","\u0000"]}"#,
            r#"{"argv":["sh"],"timeout_ms":0}"#,
            r#"{"argv":["sh"],"timeout_ms":300001}"#,
            r#"{"argv":["sh"],"wait_ms":10001}"#,
        ] {
            profile.on_wake = Some(parse(invalid));
            assert!(profile.validate().is_err(), "{invalid}");
        }
        for argv in [vec!["a".into(); 65], vec!["a".repeat(8 * 1024 + 1)]] {
            let command = OnWake {
                argv,
                timeout_ms: 1,
                wait_ms: 0,
            };
            assert!(command.validate().is_err());
        }
        assert!(serde_json::from_str::<OnWake>(r#"{"argv":["sh"],"shell":true}"#).is_err());
    }

    #[test]
    fn warmup_is_optional_and_requires_valid_argument_vectors() {
        let mut profile = built_in_profiles().unwrap().remove(0);
        profile.start = serde_json::from_str(r#"{"mode":"warm"}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&profile.start).unwrap(),
            r#"{"mode":"warm"}"#
        );
        for warmup in [r#"[[]]"#, r#"[[""]]"#, r#"[["node","\u0000"]]"#] {
            profile.start =
                serde_json::from_str(&format!(r#"{{"mode":"warm","warmup":{warmup}}}"#)).unwrap();
            assert!(profile.validate().is_err());
        }
    }

    #[test]
    fn disk_io_overrides_are_optional_and_rates_must_be_nonzero() {
        let agent = include_str!("../../../profiles/agent.json");
        let mut profile: serde_json::Value = serde_json::from_str(agent).unwrap();
        let original: Profile = serde_json::from_value(profile.clone()).unwrap();
        assert!(original.resources.disk_io.is_none());
        assert_eq!(serde_json::to_value(original).unwrap(), profile);

        profile["resources"]["disk_io"] = serde_json::json!({
            "bandwidth_mib_per_sec": 125,
            "burst_credit_mib": 0,
            "burst_mib": 0,
            "ops_per_sec": 2400,
            "peak_mib_per_sec": 300
        });
        let overrides = serde_json::from_value::<Profile>(profile.clone())
            .unwrap()
            .resources
            .disk_io
            .unwrap();
        assert_eq!(overrides.bandwidth_mib_per_sec.unwrap().get(), 125);
        assert_eq!(overrides.ops_per_sec.unwrap().get(), 2400);
        assert_eq!(overrides.burst_credit_mib, Some(0));
        assert_eq!(overrides.peak_mib_per_sec.unwrap().get(), 300);
        assert_eq!(overrides.burst_mib, Some(0));
        assert_eq!(overrides.burst_ops, None);
        for field in ["ops_per_sec", "peak_mib_per_sec"] {
            let mut invalid = profile.clone();
            invalid["resources"]["disk_io"][field] = 0.into();
            assert!(serde_json::from_value::<Profile>(invalid).is_err());
        }
    }

    #[test]
    fn validates_examples_and_rejects_invalid_settings() {
        let mut profiles = built_in_profiles().unwrap();
        assert_eq!(profiles.len(), 4);
        for profile in &profiles {
            profile.validate().unwrap();
        }

        let profile = &mut profiles[0];
        profile.resources.shm_mb = u32::MAX;
        assert!(profile.validate().is_err());
        profile.resources.shm_mb = 0;
        profile.egress.allowlist.push(EgressRule {
            host: "*.example.com".into(),
            port: NonZeroU16::new(443).unwrap(),
        });
        assert!(profile.validate().is_err());
        profile.egress.allowlist[0].host = "::1".into();
        profile.validate().unwrap();
        assert!(serde_json::from_str::<NonZeroU32>("0").is_err());
    }
}
