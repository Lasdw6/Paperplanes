use pp_api::{CreateSandbox, NODE_PROTOCOL_VERSION, Node, NodeState, Sandbox, SandboxState};
use pp_profile::{Profile, ValidationError};
use pp_store::{Store, StoreError};
use pp_vmm::{FakeVmm, MachineConfig, Vmm, VmmError};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use uuid::Uuid;

const LOCAL_NODE: &str = "local-fake";
const PROTECTED_LABEL: &str = "ppr.ignore";

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("{0}")]
    NotFound(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("invalid profile {id}: {source}")]
    InvalidProfile { id: String, source: ValidationError },
    #[error("state refers to a missing profile: {0}")]
    MissingProfile(String),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Driver(#[from] VmmError),
    #[error("system time is outside the supported range")]
    Clock,
}

pub(crate) struct Runtime {
    pub(crate) store: Store,
    vmm: FakeVmm,
}

impl Runtime {
    pub(crate) fn new(mut store: Store, profiles: &[Profile]) -> Result<Self, RuntimeError> {
        for profile in profiles {
            profile
                .validate()
                .map_err(|source| RuntimeError::InvalidProfile {
                    id: profile.id.clone(),
                    source,
                })?;
        }
        store.register_catalog(
            profiles,
            &Node {
                id: LOCAL_NODE.into(),
                state: NodeState::Ready,
                protocol_version: NODE_PROTOCOL_VERSION.into(),
            },
        )?;

        let mut runtime = Self {
            store,
            vmm: FakeVmm::default(),
        };
        // Recreate the fake machines that SQLite says are still active.
        for sandbox in runtime.store.sandboxes()? {
            let profile = runtime
                .store
                .profile_definition(&sandbox.profile_id)?
                .ok_or_else(|| RuntimeError::MissingProfile(sandbox.profile_id.clone()))?;
            runtime.start_vm(sandbox.id, &profile)?;
            if sandbox.state == SandboxState::Paused {
                runtime.vmm.pause(sandbox.id)?;
            }
        }
        Ok(runtime)
    }

    pub(crate) fn create(
        &mut self,
        request: CreateSandbox,
        key: Option<&str>,
    ) -> Result<Sandbox, RuntimeError> {
        if let Some(key) = key
            && let Some(mut original) = self.store.sandbox_by_idempotency_key(key)?
        {
            if original.profile_id != request.profile_id || original.labels != request.labels {
                return Err(RuntimeError::Conflict("idempotency key already used"));
            }
            original.state = SandboxState::Running;
            return Ok(original);
        }

        let profile = self
            .store
            .profile_definition(&request.profile_id)?
            .ok_or(RuntimeError::NotFound("profile not found"))?;
        let created_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| RuntimeError::Clock)?
            .as_millis()
            .try_into()
            .map_err(|_| RuntimeError::Clock)?;
        let sandbox = Sandbox {
            id: Uuid::new_v4(),
            template_id: profile.id.clone(),
            profile_id: request.profile_id,
            node_id: LOCAL_NODE.into(),
            state: SandboxState::Running,
            labels: request.labels,
            created_at_ms,
        };

        self.start_vm(sandbox.id, &profile)?;
        if let Err(error) = self.store.insert_sandbox(&sandbox, key) {
            self.vmm.stop(sandbox.id)?;
            self.vmm.destroy(sandbox.id)?;
            return Err(error.into());
        }
        Ok(sandbox)
    }

    pub(crate) fn get(&self, id: Uuid) -> Result<Sandbox, RuntimeError> {
        self.store
            .sandbox(id)?
            .filter(|(_, deleted)| !deleted)
            .map(|(sandbox, _)| sandbox)
            .ok_or(RuntimeError::NotFound("sandbox not found"))
    }

    pub(crate) fn set_state(
        &mut self,
        id: Uuid,
        state: SandboxState,
    ) -> Result<Sandbox, RuntimeError> {
        let mut sandbox = self.get(id)?;
        ensure_unprotected(&sandbox)?;
        if sandbox.state == state {
            return Ok(sandbox);
        }

        self.set_vm_state(id, state)?;
        if let Err(error) = self.store.update_sandbox_state(id, state) {
            self.set_vm_state(id, sandbox.state)?;
            return Err(error.into());
        }
        sandbox.state = state;
        Ok(sandbox)
    }

    pub(crate) fn delete(&mut self, id: Uuid) -> Result<(), RuntimeError> {
        let (sandbox, deleted) = self
            .store
            .sandbox(id)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        ensure_unprotected(&sandbox)?;
        if deleted {
            return Ok(());
        }

        self.vmm.stop(id)?;
        if let Err(error) = self.store.mark_sandbox_deleted(id) {
            self.vmm.start(id)?;
            if sandbox.state == SandboxState::Paused {
                self.vmm.pause(id)?;
            }
            return Err(error.into());
        }
        self.vmm.destroy(id)?;
        Ok(())
    }

    pub(crate) fn check_guest_access(&self, id: Uuid) -> Result<(), RuntimeError> {
        let sandbox = self.get(id)?;
        ensure_unprotected(&sandbox)?;
        if sandbox.state == SandboxState::Paused {
            return Err(RuntimeError::Conflict("sandbox is paused"));
        }
        Ok(())
    }

    fn set_vm_state(&mut self, id: Uuid, state: SandboxState) -> Result<(), VmmError> {
        match state {
            SandboxState::Running => self.vmm.resume(id),
            SandboxState::Paused => self.vmm.pause(id),
        }
    }

    fn start_vm(&mut self, id: Uuid, profile: &Profile) -> Result<(), VmmError> {
        let image = self.vmm.prepare_image(&profile.guest)?;
        self.vmm.create(
            id,
            &MachineConfig {
                image,
                resources: profile.resources.clone(),
            },
        )?;
        if let Err(error) = self.vmm.start(id) {
            self.vmm.destroy(id)?;
            return Err(error);
        }
        Ok(())
    }
}

fn ensure_unprotected(sandbox: &Sandbox) -> Result<(), RuntimeError> {
    if sandbox.labels.contains_key(PROTECTED_LABEL) {
        return Err(RuntimeError::Conflict("sandbox is protected by ppr.ignore"));
    }
    Ok(())
}
