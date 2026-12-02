use crate::{
    Capabilities, MachineConfig, PreparedImage, SNAPSHOT_FORMAT_VERSION, Snapshot,
    SnapshotMetadata, Vmm, VmmError,
};
use pp_profile::Guest;
use std::collections::{HashMap, HashSet, hash_map::Entry};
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
    machines: HashMap<Uuid, VmState>,
    snapshots: HashSet<Uuid>,
}

impl FakeVmm {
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

impl Vmm for FakeVmm {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            pause: true,
            snapshots: true,
            vmm_version: env!("CARGO_PKG_VERSION").into(),
            cpu_model: "fake".into(),
        }
    }

    fn prepare_image(&mut self, guest: &Guest) -> Result<PreparedImage, VmmError> {
        Ok(PreparedImage {
            image_ref: guest.image_ref.clone(),
            kernel_ref: guest.kernel_ref.clone(),
            kernel_args: guest.kernel_args.clone(),
        })
    }

    fn create(&mut self, id: Uuid, _config: &MachineConfig) -> Result<(), VmmError> {
        self.insert(id, VmState::Created)
    }

    fn start(&mut self, id: Uuid) -> Result<(), VmmError> {
        self.transition(
            id,
            &[VmState::Created, VmState::Stopped],
            VmState::Running,
            "start",
        )
    }

    fn pause(&mut self, id: Uuid) -> Result<(), VmmError> {
        self.transition(id, &[VmState::Running], VmState::Paused, "pause")
    }

    fn resume(&mut self, id: Uuid) -> Result<(), VmmError> {
        self.transition(id, &[VmState::Paused], VmState::Running, "resume")
    }

    fn snapshot(&mut self, id: Uuid) -> Result<Snapshot, VmmError> {
        match self.machines.get(&id) {
            Some(VmState::Paused) => {
                let snapshot = Snapshot {
                    id: Uuid::new_v4(),
                    metadata: Self::snapshot_metadata(),
                };
                self.snapshots.insert(snapshot.id);
                Ok(snapshot)
            }
            Some(_) => Err(VmmError::InvalidState {
                id,
                operation: "snapshot",
            }),
            None => Err(VmmError::NotFound(id)),
        }
    }

    fn restore(&mut self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError> {
        if snapshot.metadata != Self::snapshot_metadata() {
            return Err(VmmError::IncompatibleSnapshot(snapshot.id));
        }
        if !self.snapshots.contains(&snapshot.id) {
            return Err(VmmError::SnapshotNotFound(snapshot.id));
        }
        self.insert(id, VmState::Paused)
    }

    fn stop(&mut self, id: Uuid) -> Result<(), VmmError> {
        self.transition(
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

    fn destroy(&mut self, id: Uuid) -> Result<(), VmmError> {
        match self.machines.get(&id) {
            Some(VmState::Created | VmState::Stopped) => {
                self.machines.remove(&id);
                Ok(())
            }
            Some(_) => Err(VmmError::InvalidState {
                id,
                operation: "destroy",
            }),
            None => Err(VmmError::NotFound(id)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_a_paused_snapshot_on_a_compatible_driver() {
        let mut vmm = FakeVmm::default();
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let image = vmm.prepare_image(&profile.guest).unwrap();
        let id = Uuid::new_v4();
        vmm.create(
            id,
            &MachineConfig {
                image,
                resources: profile.resources,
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
