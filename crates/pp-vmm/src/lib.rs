//! Virtual machine driver interface shared by the runtime roles.

mod fake;
#[cfg(target_os = "linux")]
pub mod firecracker;

pub use fake::FakeVmm;

use pp_profile::{Guest, Resources};
use serde::{Deserialize, Serialize};
use std::time::Instant;
use thiserror::Error;
use uuid::Uuid;

pub const SNAPSHOT_FORMAT_VERSION: &str = "v0";

/// A synchronous create phase correlated across the runtime and node by sandbox ID.
#[must_use]
pub struct CreatePhase {
    sandbox: Uuid,
    phase: &'static str,
    start: Instant,
    _span: tracing::span::EnteredSpan,
}

impl CreatePhase {
    pub fn begin(sandbox: Uuid, phase: &'static str) -> Self {
        let span = tracing::debug_span!(target: "pp_create", "create_phase", %sandbox, phase);
        Self {
            sandbox,
            phase,
            start: Instant::now(),
            _span: span.entered(),
        }
    }
}

impl Drop for CreatePhase {
    fn drop(&mut self) {
        tracing::info!(
            target: "pp_create",
            sandbox = %self.sandbox,
            phase = self.phase,
            elapsed_us = self.start.elapsed().as_micros() as u64,
            "sandbox create phase"
        );
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Capabilities {
    pub pause: bool,
    pub snapshots: bool,
    pub vmm_version: String,
    pub cpu_model: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreparedImage {
    pub image_ref: String,
    pub kernel_ref: String,
    pub kernel_args: Vec<String>,
    #[serde(default)]
    pub agent_protocol: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MachineConfig {
    pub image: PreparedImage,
    pub resources: Resources,
    pub egress: pp_profile::Egress,
    pub readiness: Vec<pp_profile::ReadinessCheck>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub metadata: SnapshotMetadata,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SnapshotMetadata {
    pub format_version: String,
    pub vmm: String,
    pub vmm_version: String,
    pub cpu_model: String,
}

#[derive(Debug, Error)]
pub enum VmmError {
    #[error("VM {0} not found")]
    NotFound(Uuid),
    #[error("VM {0} already exists")]
    AlreadyExists(Uuid),
    #[error("VM {id} cannot {operation} in its current state")]
    InvalidState { id: Uuid, operation: &'static str },
    #[error("snapshot {0} not found")]
    SnapshotNotFound(Uuid),
    #[error("snapshot {0} is incompatible with this driver")]
    IncompatibleSnapshot(Uuid),
    #[error("guest operations are unavailable")]
    GuestUnavailable,
    #[error("sandbox already has an active guest operation")]
    GuestBusy,
    #[error("host {resource} capacity reached")]
    HostCapacity {
        resource: &'static str,
        limit: u32,
        current: u32,
    },
    #[error("{0}")]
    Driver(String),
}

pub trait Vmm: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn prepare_image(&self, guest: &Guest) -> Result<PreparedImage, VmmError>;
    fn create(&self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError>;
    fn start(&self, id: Uuid) -> Result<(), VmmError>;
    fn start_warm(
        &self,
        _id: Uuid,
        _profile: &str,
        _config: &MachineConfig,
    ) -> Result<(), VmmError> {
        Err(VmmError::Driver(
            "warm starts are unavailable on this node".into(),
        ))
    }
    fn pause(&self, id: Uuid) -> Result<(), VmmError>;
    fn resume(&self, id: Uuid) -> Result<(), VmmError>;
    /// Takes a snapshot while the VM is paused.
    fn snapshot(&self, id: Uuid) -> Result<Snapshot, VmmError>;
    /// Restores a snapshot as a paused VM.
    fn restore(&self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError>;
    fn stop(&self, id: Uuid) -> Result<(), VmmError>;
    fn destroy(&self, id: Uuid) -> Result<(), VmmError>;
    fn delete(&self, id: Uuid) -> Result<(), VmmError> {
        match self.stop(id) {
            Ok(()) | Err(VmmError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        match self.destroy(id) {
            Ok(()) | Err(VmmError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }
    fn inventory(&self) -> Result<Vec<Uuid>, VmmError>;
    fn guest(&self, _id: Uuid, _request: pp_guest::Request) -> Result<pp_guest::Reply, VmmError> {
        Err(VmmError::GuestUnavailable)
    }
}
