//! Virtual machine driver interface shared by the runtime roles.

mod fake;
#[cfg(target_os = "linux")]
pub mod firecracker;

pub use fake::FakeVmm;

use pp_profile::{Guest, Resources};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub const SNAPSHOT_FORMAT_VERSION: &str = "v0";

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
    #[error("{0}")]
    Driver(String),
}

pub trait Vmm: Send {
    fn capabilities(&self) -> Capabilities;
    fn prepare_image(&mut self, guest: &Guest) -> Result<PreparedImage, VmmError>;
    fn create(&mut self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError>;
    fn start(&mut self, id: Uuid) -> Result<(), VmmError>;
    fn pause(&mut self, id: Uuid) -> Result<(), VmmError>;
    fn resume(&mut self, id: Uuid) -> Result<(), VmmError>;
    /// Takes a snapshot while the VM is paused.
    fn snapshot(&mut self, id: Uuid) -> Result<Snapshot, VmmError>;
    /// Restores a snapshot as a paused VM.
    fn restore(&mut self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError>;
    fn stop(&mut self, id: Uuid) -> Result<(), VmmError>;
    fn destroy(&mut self, id: Uuid) -> Result<(), VmmError>;
    fn guest(
        &mut self,
        _id: Uuid,
        _request: pp_guest::Request,
    ) -> Result<pp_guest::Reply, VmmError> {
        Err(VmmError::GuestUnavailable)
    }
}
