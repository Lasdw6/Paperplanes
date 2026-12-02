use crate::node::{NodeClient, NodeReply, NodeRequest, REMOTE_NODE, apply};
use pp_api::{
    CapacityDetails, CapacityScope, CreateSandbox, NODE_PROTOCOL_VERSION, Node, NodeState, Sandbox,
    SandboxState,
};
use pp_guest::{Reply, Request};
use pp_profile::{Profile, ValidationError};
use pp_store::{Reservation, Store, StoreError};
use pp_vmm::{CreatePhase, FakeVmm, VmmError, record_exec_phase};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU32,
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use uuid::Uuid;

const FAKE_NODE: &str = "local-fake";
const PROTECTED_LABEL: &str = "ppr.ignore";
const SANDBOX_LOCKS: usize = 64;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("{0}")]
    NotFound(&'static str),
    #[error("{0}")]
    BadRequest(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("sandbox capacity reached")]
    Capacity(CapacityDetails),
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
    #[error("runtime lock was poisoned")]
    Poisoned,
}

enum Backend {
    Fake(FakeVmm),
    Node(NodeClient),
}

impl Backend {
    fn id(&self) -> &'static str {
        match self {
            Self::Fake(_) => FAKE_NODE,
            Self::Node(_) => REMOTE_NODE,
        }
    }

    fn call(&self, request: NodeRequest) -> Result<NodeReply, RuntimeError> {
        match self {
            Self::Fake(vmm) => Ok(apply(vmm, request)?),
            Self::Node(node) => Ok(node.call(request)?),
        }
    }
}

pub(crate) struct Runtime {
    store: Mutex<Store>,
    backend: Backend,
    max_sandboxes: NonZeroU32,
    sandbox_locks: Mutex<HashMap<Uuid, Weak<Mutex<()>>>>,
    key_locks: [Mutex<()>; SANDBOX_LOCKS],
}

impl Runtime {
    pub(crate) fn new(
        mut store: Store,
        profiles: &[Profile],
        node: Option<NodeClient>,
        max_sandboxes: NonZeroU32,
    ) -> Result<Self, RuntimeError> {
        for profile in profiles {
            profile
                .validate()
                .map_err(|source| RuntimeError::InvalidProfile {
                    id: profile.id.clone(),
                    source,
                })?;
        }
        let backend = match node {
            Some(node) => {
                if !matches!(
                    node.call(NodeRequest::Describe)?,
                    NodeReply::Capabilities(_)
                ) {
                    return Err(VmmError::Driver("invalid node describe response".into()).into());
                }
                Backend::Node(node)
            }
            None => Backend::Fake(FakeVmm::default()),
        };
        store.register_catalog(
            profiles,
            &Node {
                id: backend.id().into(),
                state: NodeState::Ready,
                protocol_version: NODE_PROTOCOL_VERSION.into(),
            },
        )?;
        let runtime = Self {
            store: Mutex::new(store),
            backend,
            max_sandboxes,
            sandbox_locks: Mutex::new(HashMap::new()),
            key_locks: std::array::from_fn(|_| Mutex::new(())),
        };
        runtime.recover()?;
        Ok(runtime)
    }

    fn recover(&self) -> Result<(), RuntimeError> {
        let pending = self.store()?.pending_sandboxes()?;
        for sandbox in pending {
            if sandbox.node_id == self.backend.id() && !sandbox.labels.contains_key(PROTECTED_LABEL)
            {
                self.backend.call(NodeRequest::Delete { id: sandbox.id })?;
                self.store()?.cancel_reservation(sandbox.id)?;
            }
        }
        if matches!(self.backend, Backend::Fake(_)) {
            let sandboxes = self.store()?.sandboxes()?;
            for sandbox in sandboxes
                .into_iter()
                .filter(|sandbox| sandbox.node_id == FAKE_NODE)
            {
                let profile = self
                    .store()?
                    .profile_definition(&sandbox.profile_id)?
                    .ok_or_else(|| RuntimeError::MissingProfile(sandbox.profile_id.clone()))?;
                self.start_vm(sandbox.id, profile)?;
                if sandbox.state == SandboxState::Paused {
                    self.set_vm_state(sandbox.id, SandboxState::Paused)?;
                }
            }
        }
        self.reconcile_node()?;
        self.purge_keys()
    }

    pub(crate) fn reconcile_node(&self) -> Result<(), RuntimeError> {
        let Backend::Node(node) = &self.backend else {
            return Ok(());
        };
        let (active, pending) = {
            let store = self.store()?;
            (store.sandboxes()?, store.pending_sandboxes()?)
        };
        let NodeReply::Inventory(ids) = node.call(NodeRequest::Inventory)? else {
            return Err(VmmError::Driver("invalid node inventory response".into()).into());
        };
        let ids: HashSet<_> = ids.into_iter().collect();
        for (sandboxes, pending) in [(active, false), (pending, true)] {
            for sandbox in sandboxes {
                if sandbox.node_id != self.backend.id()
                    || sandbox.labels.contains_key(PROTECTED_LABEL)
                    || ids.contains(&sandbox.id)
                {
                    continue;
                }
                let lock = self.sandbox_lock(sandbox.id)?;
                let Ok(_guard) = lock.try_lock() else {
                    continue;
                };
                let store = self.store()?;
                let result = if pending {
                    store.cancel_reservation(sandbox.id)
                } else {
                    store.mark_sandbox_deleted(sandbox.id)
                };
                match result {
                    Ok(()) | Err(StoreError::SandboxMissing(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    pub(crate) fn store(&self) -> Result<MutexGuard<'_, Store>, RuntimeError> {
        self.store.lock().map_err(|_| RuntimeError::Poisoned)
    }

    pub(crate) fn purge_keys(&self) -> Result<(), RuntimeError> {
        self.store()?.purge_expired_keys(now_ms()?)?;
        Ok(())
    }

    fn sandbox_lock(&self, id: Uuid) -> Result<Arc<Mutex<()>>, RuntimeError> {
        let mut locks = self
            .sandbox_locks
            .lock()
            .map_err(|_| RuntimeError::Poisoned)?;
        locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = locks.get(&id).and_then(Weak::upgrade) {
            return Ok(lock);
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id, Arc::downgrade(&lock));
        Ok(lock)
    }

    pub(crate) fn create(
        &self,
        request: CreateSandbox,
        key: Option<&str>,
        started: Instant,
    ) -> Result<Sandbox, RuntimeError> {
        let mutate_wait = started.elapsed();
        if request.labels.contains_key(PROTECTED_LABEL) {
            return Err(RuntimeError::BadRequest(
                "ppr.ignore is reserved for discovery",
            ));
        }
        let id = Uuid::new_v4();
        CreatePhase::record(id, "mutate_wait", mutate_wait);
        let admission = CreatePhase::begin(id, "admit");
        let _key_lock = if let Some(key) = key {
            let mut hash = DefaultHasher::new();
            key.hash(&mut hash);
            Some(
                self.key_locks[hash.finish() as usize % SANDBOX_LOCKS]
                    .lock()
                    .map_err(|_| RuntimeError::Poisoned)?,
            )
        } else {
            None
        };
        let mut store = self.store()?;
        let profile = store.profile_definition(&request.profile_id)?;
        let sandbox = Sandbox {
            id,
            template_id: request.profile_id.clone(),
            profile_id: request.profile_id,
            node_id: self.backend.id().into(),
            state: SandboxState::Running,
            labels: request.labels,
            created_at_ms: now_ms()?,
        };

        let lock = self.sandbox_lock(sandbox.id)?;
        let _sandbox_lock = lock.lock().map_err(|_| RuntimeError::Poisoned)?;
        match store.reserve_sandbox(
            &sandbox,
            key,
            profile.as_ref().map(|p| p.admission.max_per_node.get()),
            self.max_sandboxes.get(),
        ) {
            Ok(Reservation::New) => {}
            Ok(Reservation::Replay(original)) => return Ok(original),
            Ok(Reservation::Pending) => {
                return Err(RuntimeError::Conflict("sandbox is being created"));
            }
            Ok(Reservation::KeyConflict) => {
                return Err(RuntimeError::Conflict("idempotency key already used"));
            }
            Ok(Reservation::UnknownProfile) => {
                return Err(RuntimeError::NotFound("profile not found"));
            }
            Err(StoreError::Capacity(details)) => return Err(RuntimeError::Capacity(details)),
            Err(error) => return Err(error.into()),
        }
        drop(store);
        drop(admission);
        let profile = profile.expect("reservation requires a known profile");
        if let Err(error) = self
            .start_vm(sandbox.id, profile)
            .and_then(|()| Ok(self.store()?.finish_reservation(sandbox.id)?))
        {
            match self.backend.call(NodeRequest::Delete { id: sandbox.id }) {
                Ok(_) => self.store()?.cancel_reservation(sandbox.id)?,
                Err(cleanup) => {
                    tracing::error!(sandbox = %sandbox.id, %cleanup, "sandbox reservation cleanup failed")
                }
            }
            return Err(error);
        }
        CreatePhase::record(id, "critical_path", started.elapsed());
        Ok(sandbox)
    }

    pub(crate) fn get(&self, id: Uuid) -> Result<Sandbox, RuntimeError> {
        self.store()?
            .sandbox(id)?
            .filter(|(_, deleted)| !deleted)
            .map(|(sandbox, _)| sandbox)
            .ok_or(RuntimeError::NotFound("sandbox not found"))
    }

    pub(crate) fn set_state(&self, id: Uuid, state: SandboxState) -> Result<Sandbox, RuntimeError> {
        let lock = self.sandbox_lock(id)?;
        let _sandbox_lock = match lock.try_lock() {
            Ok(lock) => lock,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(RuntimeError::Conflict("sandbox is changing state"));
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(RuntimeError::Poisoned),
        };
        let mut sandbox = self.get(id)?;
        ensure_unprotected(&sandbox)?;
        self.ensure_current_node(&sandbox)?;
        if sandbox.state == state {
            return Ok(sandbox);
        }

        self.set_vm_state(id, state)?;
        match self.store()?.update_sandbox_state(id, state) {
            Ok(()) => {}
            Err(StoreError::SandboxMissing(_)) => {
                return Err(RuntimeError::NotFound("sandbox not found"));
            }
            Err(error) => {
                self.set_vm_state(id, sandbox.state)?;
                return Err(error.into());
            }
        }
        sandbox.state = state;
        Ok(sandbox)
    }

    pub(crate) fn delete(&self, id: Uuid) -> Result<(), RuntimeError> {
        let (sandbox, deleted) = self
            .store()?
            .sandbox(id)?
            .ok_or(RuntimeError::NotFound("sandbox not found"))?;
        ensure_unprotected(&sandbox)?;
        if deleted {
            return Ok(());
        }
        self.ensure_current_node(&sandbox)?;
        self.backend.call(NodeRequest::Delete { id })?;
        match self.store()?.mark_sandbox_deleted(id) {
            Ok(()) | Err(StoreError::SandboxMissing(_)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn guest(
        &self,
        id: Uuid,
        request: Request,
        admission: Option<Instant>,
    ) -> Result<Reply, RuntimeError> {
        let sandbox = self.get(id)?;
        ensure_unprotected(&sandbox)?;
        self.ensure_current_node(&sandbox)?;
        if sandbox.state == SandboxState::Paused {
            return Err(RuntimeError::Conflict("sandbox is paused"));
        }
        if let Some(started) = admission {
            record_exec_phase(id, "exec_admit", started.elapsed());
        }
        match self.backend.call(NodeRequest::Guest { id, request })? {
            NodeReply::Guest(Reply::NotFound) => {
                Err(RuntimeError::NotFound("guest file not found"))
            }
            NodeReply::Guest(Reply::Invalid) => {
                Err(RuntimeError::BadRequest("invalid guest operation"))
            }
            NodeReply::Guest(Reply::Failed) => {
                Err(VmmError::Driver("guest operation failed".into()).into())
            }
            NodeReply::Guest(reply) => Ok(reply),
            _ => Err(VmmError::Driver("unexpected node guest response".into()).into()),
        }
    }

    fn ensure_current_node(&self, sandbox: &Sandbox) -> Result<(), RuntimeError> {
        if sandbox.node_id != self.backend.id() {
            return Err(RuntimeError::Conflict(
                "sandbox belongs to a different node",
            ));
        }
        Ok(())
    }

    fn set_vm_state(&self, id: Uuid, state: SandboxState) -> Result<(), RuntimeError> {
        self.backend.call(NodeRequest::SetPaused {
            id,
            paused: state == SandboxState::Paused,
        })?;
        Ok(())
    }

    fn start_vm(&self, id: Uuid, profile: Profile) -> Result<(), RuntimeError> {
        let reply = self.backend.call(NodeRequest::Create {
            id,
            profile: Box::new(profile),
        })?;
        match reply {
            NodeReply::Ok => Ok(()),
            NodeReply::HostCapacity { limit, current } => {
                Err(RuntimeError::Capacity(CapacityDetails {
                    scope: CapacityScope::Host,
                    limit,
                    current,
                }))
            }
            _ => Err(VmmError::Driver("unexpected node create response".into()).into()),
        }
    }
}

fn now_ms() -> Result<u64, RuntimeError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| RuntimeError::Clock)?
        .as_millis()
        .try_into()
        .map_err(|_| RuntimeError::Clock)
}

fn ensure_unprotected(sandbox: &Sandbox) -> Result<(), RuntimeError> {
    if sandbox.labels.contains_key(PROTECTED_LABEL) {
        return Err(RuntimeError::Conflict("sandbox is protected by ppr.ignore"));
    }
    Ok(())
}
