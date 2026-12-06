use crate::{
    Capabilities, LeaseStatus, MachineConfig, PreparedImage, SNAPSHOT_FORMAT_VERSION, Snapshot,
    SnapshotMetadata, VmLease, Vmm, VmmError, unix_millis,
};
use pp_profile::Guest;
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::{Mutex, MutexGuard},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VmState {
    Created,
    Running,
    Paused,
    Stopped,
}

/// An in-memory driver for development and contract tests. It runs no guest code.
#[derive(Default)]
pub struct FakeVmm {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    machines: HashMap<Uuid, VmState>,
    snapshots: HashSet<Uuid>,
    leases: HashMap<Uuid, (VmLease, u64)>,
}

impl State {
    fn insert(&mut self, id: Uuid, state: VmState) -> Result<(), VmmError> {
        match self.machines.entry(id) {
            Entry::Vacant(entry) => {
                entry.insert(state);
                Ok(())
            }
            Entry::Occupied(_) => Err(VmmError::AlreadyExists(id)),
        }
    }

    fn transition(
        &mut self,
        id: Uuid,
        from: &[VmState],
        to: VmState,
        operation: &'static str,
    ) -> Result<(), VmmError> {
        let state = self.machines.get_mut(&id).ok_or(VmmError::NotFound(id))?;
        if !from.contains(state) {
            return Err(VmmError::InvalidState { id, operation });
        }
        *state = to;
        Ok(())
    }

    fn snapshot_metadata() -> SnapshotMetadata {
        SnapshotMetadata {
            format_version: SNAPSHOT_FORMAT_VERSION.into(),
            vmm: "fake".into(),
            vmm_version: env!("CARGO_PKG_VERSION").into(),
            cpu_model: "fake".into(),
        }
    }
}

impl FakeVmm {
    fn state(&self) -> Result<MutexGuard<'_, State>, VmmError> {
        self.state
            .lock()
            .map_err(|_| VmmError::Driver("fake VMM lock was poisoned".into()))
    }
}

impl Vmm for FakeVmm {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            pause: true,
            snapshots: true,
            vmm_version: env!("CARGO_PKG_VERSION").into(),
            cpu_model: "fake".into(),
        }
    }

    fn prepare_image(&self, guest: &Guest) -> Result<PreparedImage, VmmError> {
        Ok(PreparedImage {
            image_ref: guest.image_ref.clone(),
            kernel_ref: guest.kernel_ref.clone(),
            kernel_args: guest.kernel_args.clone(),
            agent_protocol: 0,
            rootfs_sha256: None,
        })
    }

    fn create(&self, id: Uuid, _config: &MachineConfig) -> Result<(), VmmError> {
        self.state()?.insert(id, VmState::Created)
    }

    fn start_warm(
        &self,
        id: Uuid,
        _profile: &str,
        _warmup: &[Vec<String>],
        config: &MachineConfig,
        check: crate::CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        check.check()?;
        self.create(id, config)?;
        self.start_checked(id, check)
    }

    fn start(&self, id: Uuid) -> Result<(), VmmError> {
        self.state()?.transition(
            id,
            &[VmState::Created, VmState::Stopped],
            VmState::Running,
            "start",
        )
    }

    fn pause(&self, id: Uuid) -> Result<(), VmmError> {
        self.state()?
            .transition(id, &[VmState::Running], VmState::Paused, "pause")
    }

    fn resume(&self, id: Uuid) -> Result<(), VmmError> {
        self.state()?
            .transition(id, &[VmState::Paused], VmState::Running, "resume")
    }

    fn snapshot(&self, id: Uuid) -> Result<Snapshot, VmmError> {
        let mut state = self.state()?;
        match state.machines.get(&id) {
            Some(VmState::Paused) => {
                let snapshot = Snapshot {
                    id: Uuid::new_v4(),
                    metadata: State::snapshot_metadata(),
                };
                state.snapshots.insert(snapshot.id);
                Ok(snapshot)
            }
            Some(_) => Err(VmmError::InvalidState {
                id,
                operation: "snapshot",
            }),
            None => Err(VmmError::NotFound(id)),
        }
    }

    fn restore(&self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError> {
        if snapshot.metadata != State::snapshot_metadata() {
            return Err(VmmError::IncompatibleSnapshot(snapshot.id));
        }
        let mut state = self.state()?;
        if !state.snapshots.contains(&snapshot.id) {
            return Err(VmmError::SnapshotNotFound(snapshot.id));
        }
        state.insert(id, VmState::Paused)
    }

    fn stop(&self, id: Uuid) -> Result<(), VmmError> {
        self.state()?.transition(
            id,
            &[
                VmState::Created,
                VmState::Running,
                VmState::Paused,
                VmState::Stopped,
            ],
            VmState::Stopped,
            "stop",
        )
    }

    fn install_hosted_lease(
        &self,
        id: Uuid,
        seconds: u32,
        maximum_seconds: u32,
    ) -> Result<u64, VmmError> {
        let mut state = self.state()?;
        let ready_at_ms = unix_millis()?;
        if seconds == 0
            || seconds > maximum_seconds
            || state.machines.get(&id) != Some(&VmState::Running)
            || state.leases.contains_key(&id)
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "install initial lease",
            });
        }
        let lease = VmLease {
            revision: 1,
            expires_at_ms: ready_at_ms + u64::from(seconds) * 1000,
        };
        state
            .leases
            .insert(id, (lease, ready_at_ms + u64::from(maximum_seconds) * 1000));
        Ok(ready_at_ms)
    }

    fn set_hosted_lease(&self, id: Uuid, lease: VmLease) -> Result<bool, VmmError> {
        let mut state = self.state()?;
        let now = unix_millis()?;
        let Some((current, maximum)) = state.leases.get_mut(&id) else {
            return Ok(false);
        };
        if lease == *current {
            return Ok(true);
        }
        if lease.expires_at_ms <= now
            || lease.expires_at_ms > *maximum
            || current.revision >= lease.revision
            || current.expires_at_ms <= now
        {
            return Ok(false);
        }
        *current = lease;
        Ok(true)
    }

    fn hosted_lease_status(&self, id: Uuid) -> Result<LeaseStatus, VmmError> {
        Ok(if self.state()?.machines.contains_key(&id) {
            LeaseStatus::Live
        } else {
            LeaseStatus::Missing
        })
    }

    fn retire(&self, id: Uuid) -> Result<(), VmmError> {
        match self.stop(id) {
            Ok(()) => self.destroy(id),
            Err(VmmError::NotFound(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn destroy(&self, id: Uuid) -> Result<(), VmmError> {
        let mut state = self.state()?;
        match state.machines.get(&id) {
            Some(VmState::Created | VmState::Stopped) => {
                state.machines.remove(&id);
                state.leases.remove(&id);
                Ok(())
            }
            Some(_) => Err(VmmError::InvalidState {
                id,
                operation: "destroy",
            }),
            None => Err(VmmError::NotFound(id)),
        }
    }

    fn inventory(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(self.state()?.machines.keys().copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_a_paused_snapshot_on_a_compatible_driver() {
        let vmm = FakeVmm::default();
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let image = vmm.prepare_image(&profile.guest).unwrap();
        let id = Uuid::new_v4();
        vmm.create(
            id,
            &MachineConfig {
                placement: None,
                image,
                resources: profile.resources,
                max_per_node: None,
                egress: profile.egress,
                readiness: profile.readiness,
            },
        )
        .unwrap();
        vmm.start(id).unwrap();
        assert!(matches!(
            vmm.snapshot(id),
            Err(VmmError::InvalidState { .. })
        ));
        vmm.pause(id).unwrap();
        let snapshot = vmm.snapshot(id).unwrap();

        let restored = Uuid::new_v4();
        let mut incompatible = snapshot.clone();
        incompatible.metadata.cpu_model = "different".into();
        assert!(matches!(
            vmm.restore(restored, &incompatible),
            Err(VmmError::IncompatibleSnapshot(_))
        ));
        vmm.restore(restored, &snapshot).unwrap();
        vmm.resume(restored).unwrap();
        vmm.stop(restored).unwrap();
        vmm.destroy(restored).unwrap();
        assert!(matches!(vmm.pause(restored), Err(VmmError::NotFound(_))));
    }
}
