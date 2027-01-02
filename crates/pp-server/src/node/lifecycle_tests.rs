use super::*;
use crate::runtime::{CreateOutcome, Runtime, RuntimeError};
use crate::{HostedEnrollment, HostedProfile};
use pp_api::hosted;
use pp_api::{
    CreateSandbox, Health, HealthStatus, Node, NodeState as ApiNodeState, ReconciliationStatus,
    RecoveryErrorClass, Sandbox, SandboxState,
};
use pp_store::{PreparedReservation, Reservation, Store};
use pp_vmm::{FakeVmm, PreparedImage};
use std::{
    fs, io,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    path::PathBuf,
    sync::{atomic::AtomicUsize, mpsc},
    thread,
    time::Instant,
};
use tokio::{net::TcpListener, sync::oneshot, task::spawn_blocking};

struct Gate {
    entered: oneshot::Sender<Uuid>,
    cancelled: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

#[derive(Default)]
struct GuestDisconnect {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    vm_exits: AtomicBool,
}

struct DeleteGate {
    entered: mpsc::Sender<Uuid>,
    released: AtomicBool,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum FixtureSleepSupport {
    #[default]
    Enabled,
    /// Turned off, but sandboxes that already sleep still count and can wake.
    Off,
    Disabled,
    Legacy,
}

#[derive(Default)]
pub(crate) struct IdleSleepFixture {
    sleep_support: FixtureSleepSupport,
    /// The next sleep still happens before the switch is turned off.
    pub(crate) before_off: AtomicBool,
    pub(crate) reports_capacity: AtomicBool,
    pub(crate) operations: Mutex<Option<Vec<String>>>,
    upload_busy: AtomicBool,
    reported_upload_busy: AtomicUsize,
    snapshots: Mutex<HashMap<Uuid, pp_api::StateSnapshot>>,
    after_pending_lookup: Mutex<Option<(Uuid, Option<pp_api::BackupStatus>)>>,
    captured_types: Mutex<Vec<backup::SnapshotType>>,
    completed_probe: Mutex<Option<Uuid>>,
    indexed_probe: Mutex<Option<pp_api::StateSnapshot>>,
    backup_lookup_unavailable: AtomicBool,
    before_kept_sleepers: AtomicBool,
    pub(crate) can_release: AtomicBool,
    unconfirmed_backup: AtomicBool,
    capture_error: AtomicBool,
    probe_unknown: AtomicBool,
    probe_active: AtomicBool,
    pub(crate) delete_busy: AtomicBool,
    inventory_unavailable: AtomicBool,
    stopped: AtomicBool,
    probes: Mutex<Vec<Uuid>>,
    refuse: Mutex<Option<Uuid>>,
    hold: Mutex<Option<IdleSleepGate>>,
    pub(crate) explicit_sleep_gate: Mutex<Option<IdleSleepGate>>,
    pub(crate) in_use: AtomicBool,
    pub(crate) wake_output: Mutex<HashMap<Uuid, pp_api::power::OnWakeRun>>,
    pub(crate) lost_memory: Mutex<std::collections::HashSet<Uuid>>,
    disk_starts: Mutex<HashMap<Uuid, DiskStarts>>,
    waking: Mutex<std::collections::HashSet<Uuid>>,
    pub(crate) sleep_reply: Mutex<Option<NodeReply>>,
    /// Why the files of the sandbox do not come back from the storage.
    pub(crate) not_back: Mutex<Option<pp_vmm::ReturnFailure>>,
    pub(crate) wake_gate: Mutex<Option<IdleSleepGate>>,
    quiescence_gate: Mutex<Option<IdleSleepGate>>,
    backup_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    busy_wakes: AtomicUsize,
    /// The server has no room for a sleeping sandbox.
    pub(crate) full: AtomicBool,
    busy_backups: AtomicUsize,
    retired: Mutex<std::collections::HashSet<Uuid>>,
    waiter: tokio::sync::Notify,
    cancelled: Mutex<HashMap<Uuid, u64>>,
    on_wake: Mutex<HashMap<Uuid, Option<pp_profile::OnWake>>>,
    cancellation: tokio::sync::Notify,
    pub(crate) parked: Mutex<HashMap<Uuid, u64>>,
    park_epoch: std::sync::atomic::AtomicU64,
    preparing: Mutex<std::collections::HashSet<Uuid>>,
    completed: std::sync::Condvar,
    pub(crate) events: Mutex<Vec<(Uuid, &'static str)>>,
    pub(crate) backup_policy: Mutex<Option<backup::Policy>>,
    fail_begin: AtomicBool,
    fail_after_commit: AtomicBool,
    /// Runs once after the node kept a sleeping placement, before its answer.
    pub(crate) after_keep: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub(crate) placement_boot: AtomicBool,
    /// Copies that were asked for, and the answers to them in turn.
    pub(crate) copies: Mutex<Vec<backup::CopySleep>>,
    pub(crate) copy_answers: Mutex<std::collections::VecDeque<backup::Reply>>,
    /// Sleepers that count only in the storage.
    pub(crate) away: Mutex<BTreeMap<Uuid, pp_vmm::AwayStage>>,
    /// Runs once after the node listed its sleepers, and before it answers.
    pub(crate) before_inventory: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub(crate) settled: AtomicUsize,
}

#[derive(Clone, Copy, Default)]
struct DiskStarts {
    count: u64,
    latest_wake: bool,
}

impl IdleSleepFixture {
    fn hold(&self, id: Uuid) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        Self::hold_next(&self.hold, id)
    }

    pub(crate) fn hold_next(
        slot: &Mutex<Option<IdleSleepGate>>,
        id: Uuid,
    ) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (entered, probe) = oneshot::channel();
        let (release, gate) = mpsc::channel();
        *slot.lock().unwrap() = Some(IdleSleepGate {
            id,
            entered,
            release: gate,
        });
        (probe, release)
    }

    pub(crate) fn hold_backup(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, started) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        *self.backup_gate.lock().unwrap() = Some((entered, proceed));
        (started, release)
    }

    fn run_gate(
        &self,
        gate: IdleSleepGate,
        event: &'static str,
        finish: impl FnOnce() -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let id = gate.id;
        self.preparing.lock().unwrap().insert(id);
        let result = gate.wait().and_then(|()| finish());
        self.events.lock().unwrap().push((id, event));
        self.preparing.lock().unwrap().remove(&id);
        self.completed.notify_all();
        result
    }

    fn cancelled(&self, id: Uuid, attempt: u64) -> bool {
        self.cancelled
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|number| *number >= attempt)
    }
}

pub(crate) struct IdleSleepGate {
    id: Uuid,
    entered: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl IdleSleepGate {
    fn wait(self) -> Result<(), VmmError> {
        self.entered
            .send(())
            .map_err(|_| driver_error("idle test exited before the probe"))?;
        self.release
            .recv_timeout(Duration::from_secs(5))
            .map_err(driver_error)
    }
}

struct TestVmm {
    idle_sleep: Option<Arc<IdleSleepFixture>>,
    driver: FakeVmm,
    inventory_gap: Arc<AtomicBool>,
    accepted_disk_wake: Option<Arc<AtomicBool>>,
    artifacts: PathBuf,
    gate: Mutex<Option<Gate>>,
    delay_launch_once: AtomicBool,
    allow_hosted_leases: bool,
    delay_after_launch_once: AtomicBool,
    starts: Arc<AtomicUsize>,
    execs: Option<Arc<AtomicUsize>>,
    guest_limit: NonZeroUsize,
    guest_entered: Option<Arc<tokio::sync::Notify>>,
    guest_finished: Option<Arc<tokio::sync::Notify>>,
    guest_disconnect: Option<Arc<GuestDisconnect>>,
    missing_browser_image: Option<Arc<AtomicBool>>,
    capacity_resource: Option<&'static str>,
    room_busy: Arc<AtomicBool>,
    type_capacity: Option<hosted::Resources>,
    capacity_unavailable: Arc<AtomicBool>,
    launch_asset_unusable: Arc<AtomicBool>,
    remove_image_during_measurement: Arc<Mutex<Option<bool>>>,
    fail_delete: Option<Uuid>,
    unused_pool_vm: Option<Uuid>,
    delete_gate: Option<Arc<DeleteGate>>,
    fail_template_cleanup: Option<Arc<AtomicBool>>,
    image_unchecked: Arc<AtomicBool>,
    image_damaged: Arc<AtomicBool>,
    placement_steps: Option<Arc<Mutex<Vec<&'static str>>>>,
    given_up: Option<pp_vmm::GivenUp>,
    template: Mutex<Option<Uuid>>,
    warm_pools: Arc<Mutex<BTreeMap<String, RecoveryCheck<WarmPoolStatus>>>>,
    reattached_paused: Arc<Mutex<Vec<Uuid>>>,
}

impl TestVmm {
    fn new(artifacts: PathBuf) -> Self {
        Self {
            driver: FakeVmm::default(),
            idle_sleep: None,
            inventory_gap: Arc::default(),
            accepted_disk_wake: None,
            artifacts,
            gate: Mutex::new(None),
            delay_launch_once: AtomicBool::new(false),
            allow_hosted_leases: false,
            delay_after_launch_once: AtomicBool::new(false),
            starts: Arc::new(AtomicUsize::new(0)),
            execs: None,
            guest_limit: NonZeroUsize::MIN,
            guest_entered: None,
            guest_finished: None,
            guest_disconnect: None,
            missing_browser_image: None,
            capacity_resource: None,
            room_busy: Arc::default(),
            type_capacity: None,
            capacity_unavailable: Arc::default(),
            launch_asset_unusable: Arc::default(),
            remove_image_during_measurement: Arc::default(),
            image_unchecked: Arc::default(),
            image_damaged: Arc::default(),
            placement_steps: None,
            given_up: None,
            fail_delete: None,
            unused_pool_vm: None,
            delete_gate: None,
            fail_template_cleanup: None,
            template: Mutex::new(None),
            warm_pools: Arc::default(),
            reattached_paused: Arc::default(),
        }
    }
}

impl TestVmm {
    fn placement_step(&self, step: &'static str) -> Result<(), VmmError> {
        let steps = self
            .placement_steps
            .as_ref()
            .ok_or_else(|| VmmError::Driver("placement is unavailable".into()))?;
        steps.lock().unwrap().push(step);
        Ok(())
    }
}

impl Vmm for TestVmm {
    fn capabilities(&self) -> Capabilities {
        self.driver.capabilities()
    }

    fn prepare_image(&self, guest: &pp_profile::Guest) -> Result<PreparedImage, VmmError> {
        if self.launch_asset_unusable.load(Ordering::Acquire) {
            return Err(VmmError::ImageUnusable);
        }
        if guest.image_ref == "browser-rootfs"
            && self
                .missing_browser_image
                .as_ref()
                .is_some_and(|missing| missing.load(Ordering::Acquire))
        {
            return Err(VmmError::ImageNotInstalled(guest.image_ref.clone()));
        }
        self.driver.prepare_image(guest)
    }

    fn image_check(&self, _: &MachineConfig) -> hosted::ImageCheck {
        if self.image_damaged.load(Ordering::Acquire) {
            hosted::ImageCheck::Failed
        } else if self.image_unchecked.load(Ordering::Acquire) {
            hosted::ImageCheck::Checking
        } else {
            hosted::ImageCheck::Ready
        }
    }

    fn placement_given_up(&self, _: Uuid, _: u64) -> Result<Option<pp_vmm::GivenUp>, VmmError> {
        Ok(self.given_up.clone())
    }

    fn retire_placement_through(
        &self,
        id: Uuid,
        generation: u64,
        _: Option<&pp_vmm::Release>,
    ) -> Result<bool, VmmError> {
        if self.placement_steps.is_some() {
            return self.placement_step("retire").map(|()| true);
        }
        self.fence_placement(id, generation).map(|()| true)
    }

    fn prepare_placement(
        &self,
        _: Uuid,
        _: pp_vmm::PlacementLease,
        _: bool,
    ) -> Result<pp_vmm::PlacementPreparation, VmmError> {
        self.placement_step("prepare")?;
        Ok(pp_vmm::PlacementPreparation::New)
    }

    fn retry_placement(&self, _: Uuid, _: u64) -> Result<(), VmmError> {
        self.placement_step("retry")
    }

    fn stage_retained_placement(
        &self,
        _: Uuid,
    ) -> Result<(pp_vmm::BackupDisk, pp_vmm::DiskLayout), VmmError> {
        self.placement_step("stage")?;
        let disk = tempfile::NamedTempFile::new_in(&self.artifacts).map_err(driver_error)?;
        let layout = pp_vmm::DiskLayout {
            bytes: 0,
            base_sha256: None,
        };
        Ok((pp_vmm::BackupDisk::from_staged_file(disk), layout))
    }

    fn boot_placement_disk(
        &self,
        _: Uuid,
        _: &MachineConfig,
        _: pp_vmm::BackupDisk,
        _: &pp_vmm::DiskLayout,
        _: pp_vmm::PlacementLease,
        _: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        self.placement_step("boot")
    }

    fn finish_placement(&self, _: Uuid, ready: bool) -> Result<u64, VmmError> {
        self.placement_step(if ready { "ready" } else { "failed" })?;
        Ok(1)
    }

    fn admission_capacity(
        &self,
        _: &MachineConfig,
        _: Option<&str>,
    ) -> Result<Option<hosted::AdmissionCapacity>, VmmError> {
        if let Some(measurement_detects_loss) =
            self.remove_image_during_measurement.lock().unwrap().take()
        {
            self.missing_browser_image
                .as_ref()
                .unwrap()
                .store(true, Ordering::Release);
            if measurement_detects_loss {
                return Err(VmmError::ImageUnusable);
            }
        }
        Ok(self
            .capacity_without_image()?
            .map(|capacity| hosted::AdmissionCapacity {
                headroom: capacity.clone(),
                capacity,
            }))
    }

    fn capacity_without_image(&self) -> Result<Option<hosted::Resources>, VmmError> {
        if self.capacity_unavailable.load(Ordering::Acquire) {
            return Err(driver_error("capacity measurement failed"));
        }
        Ok(self.type_capacity.clone())
    }

    fn create(&self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError> {
        if self.room_busy.load(Ordering::Acquire) {
            return Err(VmmError::RoomBusy);
        }
        if let Some(resource) = self.capacity_resource {
            return Err(VmmError::HostCapacity {
                resource,
                limit: 118,
                current: 118,
            });
        }
        let dir = self.artifacts.join(id.to_string());
        fs::create_dir(&dir).map_err(driver_error)?;
        for name in ["jail", "netns", "tap"] {
            fs::create_dir(dir.join(name)).map_err(driver_error)?;
        }
        self.driver.create(id, config)
    }

    fn start(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.start(id)?;
        self.starts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn start_checked(&self, id: Uuid, check: CreateCheck<'_>) -> Result<(), VmmError> {
        if self.delay_launch_once.swap(false, Ordering::AcqRel) {
            check.check()?;
            thread::sleep(FIRST_CREATE_WINDOW + Duration::from_millis(100));
        }
        check.check()?;
        self.start(id)?;
        if self.delay_after_launch_once.swap(false, Ordering::AcqRel) {
            thread::sleep(FIRST_CREATE_WINDOW + Duration::from_millis(100));
        }
        Ok(())
    }

    fn hosted_lease_status(&self, id: Uuid) -> Result<LeaseStatus, VmmError> {
        if self
            .idle_sleep
            .as_ref()
            .is_some_and(|control| control.retired.lock().unwrap().contains(&id))
        {
            return Ok(LeaseStatus::Retired {
                lease: None,
                expired: !self
                    .idle_sleep
                    .as_ref()
                    .unwrap()
                    .stopped
                    .load(Ordering::Acquire),
            });
        }
        self.driver.hosted_lease_status(id)
    }

    fn confirm_hosted_disk_missing(&self, id: Uuid) -> Result<bool, VmmError> {
        Ok(!self
            .artifacts
            .join("ownerless-jail")
            .try_exists()
            .map_err(driver_error)?
            && self.driver.hosted_lease_status(id)? == LeaseStatus::Missing)
    }

    fn install_hosted_lease(
        &self,
        id: Uuid,
        seconds: u32,
        maximum_seconds: u32,
    ) -> Result<u64, VmmError> {
        if !self.allow_hosted_leases {
            return Err(VmmError::Driver(
                "fixture cannot install hosted leases".into(),
            ));
        }
        self.driver
            .install_hosted_lease(id, seconds, maximum_seconds)
    }

    fn start_warm(
        &self,
        id: Uuid,
        _profile: &str,
        _warmup: &[Vec<String>],
        config: &MachineConfig,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        if let Some(gate) = self.gate.lock().unwrap().take() {
            gate.entered.send(id).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !check.is_cancelled() {
                assert!(Instant::now() < deadline, "Delete did not cancel the claim");
                thread::sleep(Duration::from_millis(1));
            }
            gate.cancelled.send(()).unwrap();
            gate.release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        if self
            .fail_template_cleanup
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            self.create(id, config)?;
            *self.template.lock().unwrap() = Some(id);
            return self.delete(id);
        }
        // Simulate a launch past its last cancellation checkpoint.
        self.create(id, config)?;
        self.start(id)
    }

    fn pause(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.pause(id)
    }

    fn begin_idle_sleep(&self) -> bool {
        self.idle_sleep.is_some()
    }

    fn idle_sleep(
        &self,
        id: Uuid,
        _: pp_profile::SleepPolicy,
        attempt: pp_vmm::IdleSleepAttempt,
    ) -> Result<(), VmmError> {
        use pp_api::power::IdleSleepRefusal::*;
        let fixture = self.idle_sleep.as_ref().unwrap();
        fixture.probes.lock().unwrap().push(id);
        let mut refuse = fixture.refuse.lock().unwrap();
        if *refuse == Some(id) {
            *refuse = None;
            return Err(VmmError::IdleSleepRefused(DiskSpace));
        }
        drop(refuse);
        let gate = fixture.hold.lock().unwrap().take_if(|gate| gate.id == id);
        if let Some(gate) = gate {
            fixture.run_gate(gate, "attempt_finished", || Ok(()))?;
        }
        if fixture.cancelled(id, attempt.number) {
            return Err(VmmError::IdleSleepRefused(Request));
        }
        if fixture.parked.lock().unwrap().contains_key(&id) {
            return Err(VmmError::IdleSleepRefused(AlreadyParked));
        }
        self.driver.pause(id)?;
        fixture
            .parked
            .lock()
            .unwrap()
            .insert(id, fixture.park_epoch.fetch_add(1, Ordering::AcqRel) + 1);
        if fixture.fail_after_commit.swap(false, Ordering::AcqRel) {
            return Err(VmmError::Driver(
                "lost acknowledgement after capture".into(),
            ));
        }
        Ok(())
    }

    fn set_on_wake(&self, id: Uuid, command: Option<pp_profile::OnWake>) -> Result<(), VmmError> {
        if let Some(fixture) = self.idle_sleep.as_ref() {
            fixture.on_wake.lock().unwrap().insert(id, command);
        }
        Ok(())
    }

    fn sleep(&self, id: Uuid, _: pp_profile::SleepPolicy) -> Result<(), VmmError> {
        let fixture = self.idle_sleep.as_ref().ok_or(VmmError::SleepUnavailable)?;
        let started = pp_vmm::create_clock_us();
        if fixture.in_use.load(Ordering::Acquire) {
            return Err(VmmError::IdleSleepRefused(
                pp_api::power::IdleSleepRefusal::Background,
            ));
        }
        if fixture.preparing.lock().unwrap().contains(&id) {
            return Err(VmmError::SleepBusy);
        }
        if fixture.parked.lock().unwrap().contains_key(&id) {
            return Ok(());
        }
        let finish = || {
            if fixture.cancelled(id, started) {
                return Err(VmmError::SleepBusy);
            }
            self.driver.pause(id)?;
            fixture
                .parked
                .lock()
                .unwrap()
                .insert(id, fixture.park_epoch.fetch_add(1, Ordering::AcqRel) + 1);
            Ok(())
        };
        let gate = fixture
            .explicit_sleep_gate
            .lock()
            .unwrap()
            .take_if(|gate| gate.id == id);
        match gate {
            Some(gate) => fixture.run_gate(gate, "explicit_sleep_finished", finish),
            None => finish(),
        }
    }

    fn cancel_idle_sleep(&self, id: Uuid, attempt: u64) -> Result<(), VmmError> {
        let fixture = self.idle_sleep.as_ref().unwrap();
        let mut cancellations = fixture.cancelled.lock().unwrap();
        let previous = cancellations.entry(id).or_default();
        *previous = (*previous).max(attempt);
        if fixture.preparing.lock().unwrap().contains(&id) {
            fixture.cancellation.notify_one();
        }
        Ok(())
    }

    fn wait_idle_sleep(&self, id: Uuid, attempt: u64, _deleting: bool) -> Result<(), VmmError> {
        self.cancel_idle_sleep(id, attempt)?;
        let fixture = self.idle_sleep.as_ref().unwrap();
        let preparing = fixture.preparing.lock().unwrap();
        fixture.waiter.notify_one();
        drop(
            fixture
                .completed
                .wait_while(preparing, |running| running.contains(&id))
                .unwrap(),
        );
        let gate = fixture
            .quiescence_gate
            .lock()
            .unwrap()
            .take_if(|gate| gate.id == id);
        if let Some(gate) = gate {
            gate.wait()?;
        }
        Ok(())
    }

    fn sleep_available(&self) -> bool {
        self.idle_sleep.is_some()
    }

    fn keep_sleeping_placement(
        &self,
        id: Uuid,
        _kept: pp_vmm::KeptPlacement,
    ) -> Result<bool, VmmError> {
        let fixture = self.idle_sleep.as_ref().ok_or(VmmError::SleepUnavailable)?;
        let kept = fixture.parked.lock().unwrap().contains_key(&id);
        if let Some(after) = fixture.after_keep.lock().unwrap().take() {
            after();
        }
        Ok(kept)
    }

    fn placement_boot_id(&self) -> Option<Uuid> {
        let fixture = self.idle_sleep.as_ref()?;
        let known = fixture.placement_boot.load(Ordering::Acquire);
        known.then(crate::machine_boot_id).flatten()
    }

    fn power_inventory(&self) -> Result<pp_vmm::PowerInventory, VmmError> {
        let mut awake = self.inventory()?;
        let sleeping = self
            .idle_sleep
            .as_ref()
            .map_or_else(BTreeMap::new, |fixture| {
                use pp_api::power::SleepState;
                let mut sleeping: BTreeMap<_, _> = fixture
                    .parked
                    .lock()
                    .unwrap()
                    .keys()
                    .map(|id| (*id, SleepState::Asleep))
                    .collect();
                sleeping.extend(
                    fixture
                        .preparing
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|id| (*id, SleepState::Sleeping)),
                );
                let retired = fixture.retired.lock().unwrap();
                sleeping.retain(|id, _| !retired.contains(id));
                awake.retain(|id| !sleeping.contains_key(id) && !retired.contains(id));
                sleeping
            });
        let away = self.idle_sleep.as_ref().map(|fixture| {
            let mut away = fixture.away.lock().unwrap().clone();
            away.retain(|id, _| sleeping.contains_key(id));
            away
        });
        Ok(pp_vmm::PowerInventory {
            awake,
            sleeping,
            away: away.unwrap_or_default(),
        })
    }

    fn wake(&self, id: Uuid, allow_memory_loss: bool) -> Result<bool, VmmError> {
        if let Some(fixture) = self.idle_sleep.as_ref() {
            if fixture.preparing.lock().unwrap().contains(&id) {
                return Err(VmmError::SleepBusy);
            }
            if fixture
                .busy_wakes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                return Err(VmmError::SleepBusy);
            }
            if let Some(failure) = *fixture.not_back.lock().unwrap() {
                return Err(VmmError::SleepReturn(failure));
            }
            if fixture.full.load(Ordering::Acquire) {
                return Err(VmmError::HostCapacity {
                    resource: "memory",
                    limit: 8,
                    current: 8,
                });
            }
            let gate = fixture
                .wake_gate
                .lock()
                .unwrap()
                .take_if(|gate| gate.id == id);
            if fixture.parked.lock().unwrap().contains_key(&id) {
                let lost = fixture.lost_memory.lock().unwrap().contains(&id);
                if lost && !allow_memory_loss {
                    return Err(VmmError::WakeMemoryLossRequired);
                }
                // Like the real node, count the disk start before it happens.
                let mut starts = fixture.disk_starts.lock().unwrap();
                let starts = starts.entry(id).or_default();
                starts.latest_wake = lost;
                starts.count += u64::from(lost);
                fixture.waking.lock().unwrap().insert(id);
            }
            let finish = || {
                if fixture.parked.lock().unwrap().remove(&id).is_some() {
                    self.driver.resume(id)?;
                }
                fixture.away.lock().unwrap().remove(&id);
                fixture.lost_memory.lock().unwrap().remove(&id);
                fixture.waking.lock().unwrap().remove(&id);
                Ok(())
            };
            if let Some(gate) = gate {
                fixture.run_gate(gate, "wake_finished", finish)?;
            } else {
                finish()?;
            }
            let starts = fixture.disk_starts.lock().unwrap();
            return Ok(!starts.get(&id).is_some_and(|starts| starts.latest_wake));
        }
        let accepted = self
            .accepted_disk_wake
            .as_ref()
            .ok_or(VmmError::SleepUnavailable)?;
        if !allow_memory_loss {
            return Err(VmmError::WakeMemoryLossRequired);
        }
        accepted.store(true, Ordering::Release);
        Ok(false)
    }

    fn sandbox_power(&self, id: Uuid) -> Result<pp_api::power::SandboxPower, VmmError> {
        use pp_api::power::{SandboxPower, SleepState};
        if let Some(fixture) = self.idle_sleep.as_ref() {
            let parked_at_ms = fixture.parked.lock().unwrap().get(&id).copied();
            let starts = fixture.disk_starts.lock().unwrap().get(&id).copied();
            let starts = starts.unwrap_or_default();
            return Ok(SandboxPower {
                cannot_sleep: None,
                generation: 1,
                boot: 1 + starts.count,
                power: if fixture.waking.lock().unwrap().contains(&id) {
                    SleepState::Waking
                } else if parked_at_ms.is_some() {
                    SleepState::Asleep
                } else if fixture.preparing.lock().unwrap().contains(&id) {
                    SleepState::Sleeping
                } else {
                    SleepState::Awake
                },
                snapshot_bytes: 0,
                wake_reason: (starts.count != 0).then(|| "memory_checkpoint_unavailable".into()),
                pause_ms: 0,
                parked_at_ms,
                waiting_for_boot_confirmation: false,
                on_wake: fixture.wake_output.lock().unwrap().get(&id).cloned(),
            });
        }
        if self.accepted_disk_wake.is_none() {
            return Err(VmmError::SleepUnavailable);
        }
        Ok(pp_api::power::SandboxPower {
            cannot_sleep: None,
            generation: 1,
            boot: 2,
            power: pp_api::power::SleepState::Awake,
            snapshot_bytes: 0,
            wake_reason: Some("memory_checkpoint_unavailable".into()),
            pause_ms: 0,
            parked_at_ms: None,
            waiting_for_boot_confirmation: false,
            on_wake: None,
        })
    }

    fn resume(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.resume(id)
    }

    fn snapshot(&self, id: Uuid) -> Result<Snapshot, VmmError> {
        self.driver.snapshot(id)
    }

    fn restore(&self, id: Uuid, snapshot: &Snapshot) -> Result<(), VmmError> {
        self.driver.restore(id, snapshot)
    }

    fn stop(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.stop(id)
    }

    fn destroy(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.destroy(id)
    }

    fn capture_disk(
        &self,
        id: Uuid,
    ) -> Result<(pp_vmm::BackupDisk, pp_vmm::DiskLayout, u64), VmmError> {
        let mut source = fs::File::open(self.artifacts.join(id.to_string()).join("disk"))
            .map_err(driver_error)?;
        let mut staged = tempfile::NamedTempFile::new_in(&self.artifacts).map_err(driver_error)?;
        let bytes = io::copy(&mut source, &mut staged).map_err(driver_error)?;
        Ok((
            pp_vmm::BackupDisk::from_staged_file(staged),
            pp_vmm::DiskLayout {
                bytes,
                base_sha256: None,
            },
            1,
        ))
    }

    fn delete(&self, id: Uuid) -> Result<(), VmmError> {
        if let Some(gate) = &self.delete_gate
            && !gate.released.load(Ordering::Acquire)
        {
            gate.entered.send(id).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !gate.released.load(Ordering::Acquire) {
                if Instant::now() >= deadline {
                    return Err(VmmError::Driver(
                        "test did not release blocked cleanup".into(),
                    ));
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
        if self.fail_delete == Some(id) {
            return Err(VmmError::Driver(
                "injected persistent cleanup failure".into(),
            ));
        }
        if self
            .fail_template_cleanup
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
            && *self.template.lock().unwrap() == Some(id)
        {
            return Err(VmmError::Driver(
                "injected warm template cleanup failure".into(),
            ));
        }
        if let Some(fixture) = &self.idle_sleep {
            let running = fixture.preparing.lock().unwrap();
            let _guard = fixture
                .completed
                .wait_while(running, |running| running.contains(&id))
                .unwrap();
            fixture.events.lock().unwrap().push((id, "delete"));
        }
        self.driver.delete(id)?;
        match fs::remove_dir_all(self.artifacts.join(id.to_string())) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(driver_error(error)),
        }
    }

    fn guest(&self, id: Uuid, request: GuestRequest) -> Result<GuestReply, VmmError> {
        match (&self.execs, request) {
            (Some(execs), GuestRequest::Exec { argv, .. }) => {
                execs.fetch_add(1, Ordering::Relaxed);
                Ok(GuestReply::Exec(pp_guest::ExecReply {
                    result: pp_api::ExecResult {
                        exit_code: 0,
                        stdout: if argv == ["read-file"] {
                            fs::read_to_string(
                                self.artifacts.join(id.to_string()).join("test-file"),
                            )
                            .map_err(driver_error)?
                        } else {
                            argv.join(" ")
                        },
                        stderr: String::new(),
                        guest_oom_kills: None,
                        timed_out: None,
                    },
                    timings: None,
                }))
            }
            _ => Err(VmmError::GuestUnavailable),
        }
    }

    fn guest_concurrency_limit(&self, _: Uuid) -> Result<NonZeroUsize, VmmError> {
        Ok(self.guest_limit)
    }

    fn guest_async(&self, id: Uuid, request: GuestRequest, _: u64) -> pp_vmm::GuestFuture<'_> {
        Box::pin(async move {
            if let Some(fixture) = &self.idle_sleep
                && (fixture.parked.lock().unwrap().contains_key(&id)
                    || fixture.preparing.lock().unwrap().contains(&id))
            {
                return Err(VmmError::SleepBusy);
            }
            if let Some(disconnect) = &self.guest_disconnect {
                disconnect.entered.notify_one();
                disconnect.release.notified().await;
                if disconnect.vm_exits.load(Ordering::Acquire) {
                    self.driver.delete(id)?;
                    return Err(VmmError::NotFound(id));
                }
                return Err(driver_error(io::Error::from(io::ErrorKind::UnexpectedEof)));
            }
            match &request {
                GuestRequest::Exec { argv, .. } if argv == &["wait"] => {
                    struct Closed<'a>(&'a tokio::sync::Notify);
                    impl Drop for Closed<'_> {
                        fn drop(&mut self) {
                            self.0.notify_one();
                        }
                    }
                    let _closed = Closed(self.guest_finished.as_ref().unwrap());
                    self.guest_entered.as_ref().unwrap().notify_one();
                    std::future::pending().await
                }
                GuestRequest::Read { path } => {
                    let bytes = if path == "/test-file" {
                        fs::read(self.artifacts.join(id.to_string()).join("test-file"))
                            .map_err(driver_error)?
                    } else {
                        b"short".to_vec()
                    };
                    Ok(GuestReply::File(pp_guest::FileData::encode(&bytes)))
                }
                GuestRequest::WriteAtomic { data, .. } => {
                    fs::write(
                        self.artifacts.join(id.to_string()).join("test-file"),
                        data.decode().map_err(driver_error)?,
                    )
                    .map_err(driver_error)?;
                    Ok(GuestReply::Ok)
                }
                _ => self.guest(id, request),
            }
        })
    }

    fn inventory(&self) -> Result<Vec<Uuid>, VmmError> {
        if self.inventory_gap.swap(false, Ordering::AcqRel) {
            return Ok(Vec::new());
        }
        self.driver.inventory()
    }

    fn reattached_paused(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(self.reattached_paused.lock().unwrap().clone())
    }

    fn warm_pool_health(&self) -> BTreeMap<String, RecoveryCheck<WarmPoolStatus>> {
        self.warm_pools.lock().unwrap().clone()
    }

    fn unused_pool_vms(&self) -> Result<Vec<Uuid>, VmmError> {
        Ok(self.unused_pool_vm.into_iter().collect())
    }

    fn untracked_jails(&self) -> Result<Vec<Uuid>, VmmError> {
        let live = self.inventory()?;
        Ok(fs::read_dir(&self.artifacts)
            .map_err(driver_error)?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|id| !live.contains(id))
            .collect())
    }
}

const TOKEN: &str = "warm-lifecycle-test-token";

fn client(address: std::net::SocketAddr) -> NodeClient {
    client_with_timeout(address, Duration::from_millis(600))
}

fn client_with_timeout(address: std::net::SocketAddr, timeout: Duration) -> NodeClient {
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(timeout))
        .build()
        .new_agent();
    NodeClient::with_agent(format!("http://{address}/node"), TOKEN.into(), agent).unwrap()
}

async fn serve_fixture(fixture: TestVmm) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    serve_fixture_with_backup(fixture, None).await
}

async fn serve_fixture_with_backup(
    fixture: TestVmm,
    backup: Option<Arc<backup::BackupService>>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let control = fixture.idle_sleep.clone();
    let mut router =
        node_router_with_backup(Arc::new(fixture), RuntimeToken::new(TOKEN).unwrap(), backup);
    if let Some(control) = control {
        router = router.layer(axum::middleware::from_fn_with_state(
            control,
            idle_fixture_node,
        ));
    }
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (address, server)
}

async fn idle_fixture_node(
    State(control): State<Arc<IdleSleepFixture>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::{
        body::{Body, to_bytes},
        response::IntoResponse,
    };
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, pp_guest::MAX_FRAME + 4096).await.unwrap();
    if let Some(operations) = control.operations.lock().unwrap().as_mut()
        && let Ok(frame) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(operation) = frame["message"]["operation"].as_str()
    {
        if let Some(suboperation) = frame["message"]["request"]["operation"].as_str() {
            operations.push(format!("{operation}/{suboperation}"));
        } else {
            operations.push(operation.to_owned());
        }
    }
    let request = serde_json::from_slice::<Envelope<NodeRequest>>(&bytes);
    let reply = |message| Json(Envelope::new(message)).into_response();
    match request.map(|request| request.message) {
        Ok(NodeRequest::Sleep { .. }) => {
            if matches!(control.sleep_support, FixtureSleepSupport::Off)
                && !control.before_off.swap(false, Ordering::AcqRel)
            {
                return reply(NodeReply::SleepUnavailable);
            }
            if let Some(message) = control.sleep_reply.lock().unwrap().take() {
                return reply(message);
            }
        }
        Ok(NodeRequest::SleepSupported)
            if matches!(control.sleep_support, FixtureSleepSupport::Off) =>
        {
            let asleep = !control.parked.lock().unwrap().is_empty();
            return reply(NodeReply::SleepSupported(asleep));
        }
        Ok(NodeRequest::BeginIdleSleep | NodeRequest::SleepSupported)
            if !matches!(control.sleep_support, FixtureSleepSupport::Enabled) =>
        {
            return match control.sleep_support {
                FixtureSleepSupport::Legacy => StatusCode::BAD_REQUEST.into_response(),
                _ => reply(NodeReply::SleepSupported(false)),
            };
        }
        // A node from before this request existed cannot parse it.
        Ok(NodeRequest::KeepSleepingPlacement { .. })
            if control.before_kept_sleepers.load(Ordering::Acquire) =>
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        Ok(NodeRequest::SupersedePlacement { .. })
            if control.can_release.load(Ordering::Acquire) =>
        {
            return reply(NodeReply::PlacementRetired {
                stopped_current: true,
                release: None,
            });
        }
        Ok(NodeRequest::BeginIdleSleep) if control.fail_begin.swap(false, Ordering::AcqRel) => {
            return reply(NodeReply::Error(
                "idle support check was interrupted".into(),
            ));
        }
        Ok(NodeRequest::Backup {
            request:
                backup::Request::Capture {
                    sandbox_type,
                    sandbox,
                    distinguish_capture_busy,
                    report_busy,
                    ..
                },
        }) if control.backup_policy.lock().unwrap().is_some() => {
            let id = sandbox.id;
            if let Some(sandbox_type) = sandbox_type.as_ref() {
                control
                    .captured_types
                    .lock()
                    .unwrap()
                    .push(sandbox_type.clone());
            }
            let busy = if distinguish_capture_busy {
                backup::Reply::CaptureBusy
            } else {
                backup::Reply::Error(BackupError::Busy)
            };
            if control.preparing.lock().unwrap().contains(&id) {
                control.events.lock().unwrap().push((id, "backup_failed"));
                return reply(NodeReply::Backup(busy));
            }
            if control.upload_busy.load(Ordering::Acquire) {
                if report_busy {
                    control.reported_upload_busy.fetch_add(1, Ordering::AcqRel);
                }
                control.events.lock().unwrap().push((id, "upload_busy"));
                return reply(NodeReply::Backup(backup::Reply::Error(BackupError::Busy)));
            }
            if control
                .busy_backups
                .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                control.events.lock().unwrap().push((id, "backup_busy"));
                return reply(NodeReply::Backup(busy));
            }
            let gate = control.backup_gate.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = tokio::time::timeout(Duration::from_secs(5), release).await;
            }
            if control.capture_error.swap(false, Ordering::AcqRel) {
                control.events.lock().unwrap().push((id, "backup_error"));
                return reply(NodeReply::Backup(backup::Reply::Error(
                    BackupError::Capture,
                )));
            }
            if control.unconfirmed_backup.swap(false, Ordering::AcqRel) {
                control
                    .events
                    .lock()
                    .unwrap()
                    .push((id, "backup_unconfirmed"));
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            }
            control.events.lock().unwrap().push((id, "backup"));
            let snapshot = pp_api::StateSnapshot {
                id: Uuid::new_v4(),
                status: pp_api::BackupStatus::Pending,
                source: match sandbox_type {
                    Some(sandbox_type) => Sandbox {
                        profile_id: sandbox_type.id.clone(),
                        template_id: sandbox_type.id,
                        ..sandbox
                    },
                    None => sandbox,
                },
                captured_at_ms: crate::runtime::now_ms().unwrap(),
                checked_at_ms: None,
                uploaded_bytes: None,
                restore_bytes: None,
                generation: None,
                error: None,
            };
            control
                .snapshots
                .lock()
                .unwrap()
                .insert(snapshot.id, snapshot.clone());
            return reply(NodeReply::Backup(backup::Reply::Snapshot(snapshot)));
        }
        Ok(NodeRequest::Backup {
            request: backup::Request::CopySleep(copy),
        }) => {
            control.copies.lock().unwrap().push(*copy);
            let answer = control.copy_answers.lock().unwrap().pop_front();
            return reply(NodeReply::Backup(answer.unwrap()));
        }
        Ok(NodeRequest::Backup {
            request: backup::Request::SettleSleepCopies,
        }) => {
            control.settled.fetch_add(1, Ordering::AcqRel);
            return reply(NodeReply::Backup(backup::Reply::SleepCopy(
                backup::SleepCopied::Done,
            )));
        }
        Ok(NodeRequest::Backup {
            request: backup::Request::Get { id, .. },
        }) if control.backup_policy.lock().unwrap().is_some() => {
            if control.backup_lookup_unavailable.load(Ordering::Acquire) {
                return reply(NodeReply::Backup(backup::Reply::Error(
                    BackupError::Unavailable,
                )));
            }
            let mut snapshots = control.snapshots.lock().unwrap();
            let found = snapshots.get(&id).cloned();
            let mut transition = control.after_pending_lookup.lock().unwrap();
            if let Some((_, next)) = transition.take_if(|(capture, _)| *capture == id) {
                match next {
                    Some(status) => snapshots.get_mut(&id).unwrap().status = status,
                    None => {
                        snapshots.remove(&id);
                    }
                }
            }
            return reply(NodeReply::Backup(found.map_or(
                backup::Reply::Error(BackupError::Missing),
                backup::Reply::Snapshot,
            )));
        }
        Ok(NodeRequest::Delete { id }) if control.delete_busy.load(Ordering::Acquire) => {
            control.events.lock().unwrap().push((id, "delete_refused"));
            return reply(NodeReply::SleepBusy);
        }
        Ok(NodeRequest::ReleaseHostedDisk {
            id,
            probe_only: true,
            ..
        }) => {
            let lost_reply = control
                .events
                .lock()
                .unwrap()
                .contains(&(id, "backup_unconfirmed"));
            if lost_reply && control.probe_unknown.load(Ordering::Acquire) {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if lost_reply && control.probe_active.load(Ordering::Acquire) {
                return reply(NodeReply::SleepBusy);
            }
            if let Some(snapshot) = control.indexed_probe.lock().unwrap().clone() {
                return reply(NodeReply::Backup(backup::Reply::Snapshot(snapshot)));
            }
            let completed = *control.completed_probe.lock().unwrap();
            if let Some(snapshot) = completed
                .and_then(|capture| control.snapshots.lock().unwrap().get(&capture).cloned())
                .filter(|snapshot| snapshot.source.id == id)
            {
                return reply(NodeReply::Backup(backup::Reply::Snapshot(snapshot)));
            }
        }
        Ok(NodeRequest::AdmissionCapacity { .. })
            if control.reports_capacity.load(Ordering::Acquire) =>
        {
            let capacity = hosted::Resources {
                slots: 4,
                cpu_millis: 4000,
                memory_bytes: 1 << 40,
                disk_bytes: 1 << 40,
            };
            return reply(NodeReply::AdmissionCapacity(Some(
                hosted::AdmissionCapacity {
                    headroom: capacity.clone(),
                    capacity,
                },
            )));
        }
        Ok(NodeRequest::Inventory) => {
            if control.inventory_unavailable.load(Ordering::Acquire) {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let policy = *control.backup_policy.lock().unwrap();
            if let Some(policy) = policy {
                let response = next
                    .run(axum::extract::Request::from_parts(parts, Body::from(bytes)))
                    .await;
                let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
                let envelope: Envelope<NodeReply> = serde_json::from_slice(&bytes).unwrap();
                let mut inventory = envelope.message;
                if let NodeReply::Inventory { backup, .. } = &mut inventory {
                    *backup = Some((policy, BackupHealth::default()));
                }
                let before = control.before_inventory.lock().unwrap().take();
                if let Some(before) = before {
                    tokio::task::spawn_blocking(before).await.unwrap();
                }
                return reply(inventory);
            }
        }
        _ => {}
    }
    next.run(axum::extract::Request::from_parts(parts, Body::from(bytes)))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_health_reports_failure_streaks_without_changing_liveness() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let orphan = Uuid::new_v4();
    let jail = artifacts.path().join(orphan.to_string());
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.fail_delete = Some(orphan);
    let warm_pools = Arc::clone(&fixture.warm_pools);
    let (address, server) = serve_fixture(fixture).await;
    // Run the usual maintenance entry point explicitly to control when each
    // health snapshot is taken.
    let state = thread::spawn(move || {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let mut store = Store::in_memory("recovery-health").unwrap();
        store
            .register_catalog(
                std::slice::from_ref(&profile),
                &Node {
                    id: REMOTE_NODE.into(),
                    state: ApiNodeState::Ready,
                    protocol_version: NODE_PROTOCOL_VERSION.into(),
                },
            )
            .unwrap();
        let sandbox = Sandbox {
            id: orphan,
            template_id: profile.id.clone(),
            profile_id: profile.id,
            node_id: REMOTE_NODE.into(),
            state: SandboxState::Running,
            labels: Default::default(),
            created_at_ms: 1,
        };
        store
            .reserve_sandbox(&PreparedReservation::new(&sandbox).unwrap(), None, 1, 1)
            .unwrap();
        store
            .write_reservations([pp_store::ReservationWrite::Ready(orphan)])
            .unwrap()
            .results[0]
            .as_ref()
            .unwrap();
        store.mark_sandbox_deleted(orphan).unwrap();
        crate::runtime_state(store, &[], Some(client(address)), NonZeroU32::MIN).unwrap()
    })
    .join()
    .unwrap();
    let app = crate::v0_router(state.clone(), RuntimeToken::new(TOKEN).unwrap());
    let maintain = || {
        let runtime = Arc::clone(&state.runtime);
        spawn_blocking(move || runtime.maintain(false).unwrap())
    };
    let health = || async {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v0/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let health: Health = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(health.status, HealthStatus::Ok);
        health.recovery.unwrap()
    };

    let pending = health().await;
    assert_eq!(pending.reconciliation.status, ReconciliationStatus::Pending);
    assert!(!pending.degraded);
    maintain().await.unwrap();
    let last_success = health().await.reconciliation.last_success_at_ms;
    assert!(last_success.is_some());

    fs::create_dir(&jail).unwrap();
    let threshold = pp_vmm::recovery_failure_threshold("PP_API_RECONCILIATION_FAILURE_THRESHOLD");
    for failures in 1..=threshold.get() {
        maintain().await.unwrap();
        let current = health().await;
        assert_eq!(current.reconciliation.status, ReconciliationStatus::Failing);
        assert_eq!(current.reconciliation.consecutive_failures, failures);
        assert_eq!(
            current.reconciliation.last_error_class,
            Some(RecoveryErrorClass::Node)
        );
        assert_eq!(current.reconciliation.last_success_at_ms, last_success);
        assert_eq!(current.reconciliation.degraded, failures == threshold.get());
        assert_eq!(current.degraded, current.reconciliation.degraded);
    }

    fs::remove_dir(&jail).unwrap();
    maintain().await.unwrap();
    let recovered = health().await;
    assert_eq!(recovered.reconciliation.status, ReconciliationStatus::Ok);
    assert_eq!(recovered.reconciliation.consecutive_failures, 0);
    assert_eq!(recovered.reconciliation.last_error_class, None);
    assert!(recovered.reconciliation.last_success_at_ms >= last_success);
    assert!(!recovered.degraded);

    warm_pools.lock().unwrap().extend([
        (
            "agent".into(),
            RecoveryCheck {
                status: WarmPoolStatus::Failing,
                consecutive_failures: 3,
                last_error_class: Some(RecoveryErrorClass::WarmTemplate),
                degraded: true,
                ..RecoveryCheck::default()
            },
        ),
        ("other".into(), RecoveryCheck::default()),
    ]);
    maintain().await.unwrap();
    let warm_failure = health().await;
    assert_eq!(warm_failure.reconciliation.status, ReconciliationStatus::Ok);
    assert!(warm_failure.degraded);
    assert_eq!(
        warm_failure.warm_pools["agent"].status,
        WarmPoolStatus::Failing
    );
    assert!(warm_failure.warm_pools["agent"].degraded);
    assert_eq!(
        warm_failure.warm_pools["other"].status,
        WarmPoolStatus::Preparing
    );
    assert!(!warm_failure.warm_pools["other"].degraded);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattached_pause_degrades_health_only_for_a_running_catalog_entry() {
    let artifacts = tempfile::tempdir().unwrap();
    let fixture = TestVmm::new(artifacts.path().to_owned());
    let paused = Arc::clone(&fixture.reattached_paused);
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let request = CreateSandbox {
            profile_id: profile.id.clone(),
            labels: Default::default(),
            on_wake: None,
        };
        let runtime = Runtime::new(
            Store::in_memory("reattached-pause").unwrap(),
            &[profile],
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap();
        let CreateOutcome::Ready(sandbox, _publication) = runtime
            .create(&request, None, Instant::now(), Instant::now())
            .unwrap()
        else {
            panic!("expected a new sandbox");
        };
        runtime.publish_sandbox(sandbox.id).unwrap();
        paused.lock().unwrap().push(sandbox.id);
        runtime.maintain(false).unwrap();
        let health = runtime.recovery_health();
        assert!(health.degraded);
        assert_eq!(health.unexpected_paused_sandboxes, 1);

        runtime.set_state(sandbox.id, SandboxState::Paused).unwrap();
        runtime.maintain(false).unwrap();
        let health = runtime.recovery_health();
        assert!(!health.degraded);
        assert_eq!(health.unexpected_paused_sandboxes, 0);
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnected_guest_operations_return_gone_only_after_vm_exit() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use pp_api::{CreateAndExecResult, ErrorCode, ErrorEnvelope, InitialExec};
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let disconnect = Arc::new(GuestDisconnect::default());
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.guest_disconnect = Some(disconnect.clone());
    let (address, node) = serve_fixture(fixture).await;
    // Build outside a Tokio context so maintenance cannot update sandbox state.
    let state = thread::spawn(move || {
        crate::runtime_state(
            Store::in_memory("guest-exit").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap()
    })
    .join()
    .unwrap();
    let app = crate::v0_router(state.clone(), RuntimeToken::new(TOKEN).unwrap());
    let request = |method, path: &str, content_type, body| {
        Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap()
    };
    let json = "application/json";
    let command = r#"{"argv":["true"]}"#;
    let within = Duration::from_secs(2);
    for (method, route, content_type, body) in [
        ("POST", "exec", json, command),
        ("GET", "files?path=/test", json, ""),
        (
            "PUT",
            "files?path=/test",
            "application/octet-stream",
            "data",
        ),
    ] {
        for vm_exits in [false, true] {
            let created = app
                .clone()
                .oneshot(request(
                    "POST",
                    "/v0/sandboxes",
                    json,
                    r#"{"profile_id":"agent"}"#,
                ))
                .await
                .unwrap();
            assert_eq!(created.status(), StatusCode::CREATED);
            let bytes = to_bytes(created.into_body(), 4096).await.unwrap();
            let sandbox: Sandbox = serde_json::from_slice(&bytes).unwrap();
            let path = format!("/v0/sandboxes/{}", sandbox.id);
            let operation = request(method, &format!("{path}/{route}"), content_type, body);
            let pending = tokio::spawn(app.clone().oneshot(operation));
            tokio::time::timeout(within, disconnect.entered.notified())
                .await
                .unwrap();
            disconnect.vm_exits.store(vm_exits, Ordering::Release);
            disconnect.release.notify_one();
            let response = tokio::time::timeout(within, pending)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let (status, code, expected_state) = if vm_exits {
                (StatusCode::GONE, ErrorCode::SandboxDead, SandboxState::Dead)
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ErrorCode::Internal,
                    SandboxState::Running,
                )
            };
            assert_eq!(response.status(), status, "{method} {route}");
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            let error = serde_json::from_slice::<ErrorEnvelope>(&bytes)
                .unwrap()
                .error;
            assert_eq!(error.code, code);
            if vm_exits {
                assert_eq!(error.message, "sandbox VM exited");
            }

            // Observe the state immediately, without running reconciliation.
            let response = app
                .clone()
                .oneshot(request("GET", &path, json, ""))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Sandbox>(&bytes).unwrap().state,
                expected_state
            );
            if vm_exits {
                let exec = request("POST", &format!("{path}/exec"), json, command);
                let retry = tokio::time::timeout(within, app.clone().oneshot(exec))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(retry.status(), StatusCode::GONE);
                if route == "exec" {
                    let jail = artifacts.path().join(sandbox.id.to_string());
                    assert!(jail.exists());
                    let runtime = state.runtime.clone();
                    assert!(
                        spawn_blocking(move || runtime.reconcile_node())
                            .await
                            .unwrap()
                            .unwrap()
                            .is_none()
                    );
                    assert!(!jail.exists());
                }
            }
            let deleted = app
                .clone()
                .oneshot(request("DELETE", &path, json, ""))
                .await
                .unwrap();
            assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
        }
    }

    let create_and_exec = request(
        "POST",
        "/v0/sandboxes/create-and-exec",
        json,
        r#"{"sandbox":{"profile_id":"agent"},"exec":{"argv":["true"]}}"#,
    );
    let pending = tokio::spawn(app.oneshot(create_and_exec));
    tokio::time::timeout(within, disconnect.entered.notified())
        .await
        .unwrap();
    disconnect.vm_exits.store(true, Ordering::Release);
    disconnect.release.notify_one();
    let response = tokio::time::timeout(within, pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let result: CreateAndExecResult = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result.sandbox.state, SandboxState::Dead);
    assert!(
        matches!(result.exec, InitialExec::Failed { error } if error.code == ErrorCode::SandboxDead)
    );
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_profile_image_standalone_leaves_no_reservation() {
    check_missing_profile_image(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_profile_image_hosted_keeps_refusal_without_reservation() {
    check_missing_profile_image(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_capacity_reports_a_missing_image_and_recovers_when_it_returns() {
    use axum::{body::Body, body::to_bytes, http::Request};
    use serde_json::Value;
    use tower::ServiceExt;

    const MANAGEMENT: &str = "hosted-management-fixture-token";
    let artifacts = tempfile::tempdir().unwrap();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    let missing = Arc::new(AtomicBool::new(true));
    fixture.missing_browser_image = Some(missing.clone());
    fixture.allow_hosted_leases = true;
    fixture.idle_sleep = Some(Arc::new(IdleSleepFixture::default()));
    let totals = hosted::Resources {
        slots: 4,
        cpu_millis: 8000,
        memory_bytes: 16_000_000_000,
        disk_bytes: 120_000_000_000,
    };
    fixture.type_capacity = Some(totals);
    let checking = fixture.image_unchecked.clone();
    let damaged = fixture.image_damaged.clone();
    let unavailable = fixture.capacity_unavailable.clone();
    let launch_asset_unusable = fixture.launch_asset_unusable.clone();
    let remove_during_measurement = fixture.remove_image_during_measurement.clone();
    let (address, node) = serve_fixture(fixture).await;
    let routers = spawn_blocking(move || {
        let mut profiles = pp_profile::built_in_profiles().unwrap();
        profiles
            .iter_mut()
            .find(|profile| profile.id == "browser")
            .unwrap()
            .start = StartMode::Cold;
        crate::hosted_lifecycle(
            Store::in_memory("image-capacity").unwrap(),
            RuntimeToken::new(TOKEN).unwrap(),
            &profiles,
            Some(client(address)),
            NonZeroU32::new(4).unwrap(),
            idle_enrollment("browser"),
            crate::HostedManagementCredentials {
                lifecycle: RuntimeToken::new(MANAGEMENT).unwrap(),
                customer_delete: RuntimeToken::new("customer-delete-fixture-token").unwrap(),
            },
        )
        .unwrap()
    })
    .await
    .unwrap();
    let get = |query: &str| {
        routers.management.clone().oneshot(
            Request::get(format!("/hosted/v1/capacity{query}"))
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    let read = |query| {
        let response = get(query);
        async move {
            let response = response.await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };
    let examples: Value = serde_json::from_str(include_str!(
        "../../../../contracts/runtime-api/hosted-v1/conformance.json"
    ))
    .unwrap();
    let absent_with_power = examples["samples"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sample| sample["schema"] == "HostedCapacity" && sample["value"]["image"] == "failed")
        .unwrap()["value"]
        .clone();
    let mut absent = absent_with_power.clone();
    let power = absent.as_object_mut().unwrap().remove("power").unwrap();
    assert_eq!(read("?image=1").await, (StatusCode::OK, absent.clone()));
    assert_eq!(read("").await.0, StatusCode::SERVICE_UNAVAILABLE);
    unavailable.store(true, Ordering::Release);
    assert_eq!(read("?image=1").await.0, StatusCode::SERVICE_UNAVAILABLE);
    unavailable.store(false, Ordering::Release);

    missing.store(false, Ordering::Release);
    launch_asset_unusable.store(true, Ordering::Release);
    assert_eq!(read("?image=1").await, (StatusCode::OK, absent.clone()));
    launch_asset_unusable.store(false, Ordering::Release);
    for measurement_detects_loss in [false, true] {
        *remove_during_measurement.lock().unwrap() = Some(measurement_detects_loss);
        assert_eq!(read("?image=1").await, (StatusCode::OK, absent.clone()));
        missing.store(false, Ordering::Release);
    }
    checking.store(true, Ordering::Release);
    let (status, body) = read("?image=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["image"], "checking");
    assert_eq!(body["headroom"]["slots"], 0);
    checking.store(false, Ordering::Release);
    let (status, body) = read("?image=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["image"], "ready");
    assert!(body["headroom"]["slots"].as_u64().unwrap() > 0);

    damaged.store(true, Ordering::Release);
    let (status, body) = read("?image=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["image"], "failed");
    assert_eq!(body["headroom"]["slots"], 0);
    unavailable.store(true, Ordering::Release);
    assert_eq!(read("?image=1").await.0, StatusCode::SERVICE_UNAVAILABLE);
    unavailable.store(false, Ordering::Release);
    damaged.store(false, Ordering::Release);

    let create = routers
        .standalone
        .clone()
        .oneshot(
            Request::post("/v0/sandboxes")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"profile_id":"browser"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create.status(), StatusCode::CREATED);
    let (status, before) = read("?power=1&image=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["power"], power);
    assert!(before["headroom"]["slots"].as_u64().unwrap() > 0);

    missing.store(true, Ordering::Release);
    assert_eq!(
        read("?power=1&image=1").await,
        (StatusCode::OK, absent_with_power)
    );
    missing.store(false, Ordering::Release);
    assert_eq!(read("?power=1&image=1").await, (StatusCode::OK, before));
    node.abort();
}

async fn check_missing_profile_image(hosted: bool) {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    const MANAGEMENT: &str = "hosted-management-fixture-token";
    let artifacts = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let db = state.path().join("runtime.sqlite");
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    let missing_image = Arc::new(AtomicBool::new(true));
    fixture.missing_browser_image = Some(missing_image.clone());
    let starts = fixture.starts.clone();
    fixture.allow_hosted_leases = true;
    let (address, node) = serve_fixture(fixture).await;
    let (routers, store) = spawn_blocking(move || {
        let mut profiles = pp_profile::built_in_profiles().unwrap();
        profiles
            .iter_mut()
            .find(|profile| profile.id == "browser")
            .unwrap()
            .start = StartMode::Cold;
        let enrollment = serde_json::from_value(json!({
            "account_id": "acct", "host_id": "host", "data_origin": "https://host.example",
            "trust_root_id": "root",
            "profiles": {
                "browser": {"revision":"1","lease":{"default_seconds":60,"maximum_seconds":60}}
            }
        }))
        .unwrap();
        let store = Store::open(&db, "local").unwrap();
        let reader = store.open_reader().unwrap().unwrap();
        let routers = crate::hosted_lifecycle(
            store,
            RuntimeToken::new(TOKEN).unwrap(),
            &profiles,
            Some(client(address)),
            NonZeroU32::MIN,
            enrollment,
            crate::HostedManagementCredentials {
                lifecycle: RuntimeToken::new(MANAGEMENT).unwrap(),
                customer_delete: RuntimeToken::new("customer-delete-fixture-token").unwrap(),
            },
        )
        .unwrap();
        (routers, reader)
    })
    .await
    .unwrap();
    let attempt = hosted::Attempt {
        account_id: "acct".into(),
        host_id: "host".into(),
        operation_id: "image-create".into(),
        attempt_key: "image-key".into(),
    };
    let send_hosted = |uri: &str, body: Value| {
        routers.management.clone().oneshot(
            Request::post(uri)
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let send_create = |attempt: &hosted::Attempt| {
        if hosted {
            send_hosted(
                "/hosted/v1/sandboxes",
                json!(hosted::Create {
                    attempt: attempt.clone(),
                    budget: idle_request_budget(),
                    profile_id: "browser".into(),
                    profile_revision: "1".into(),
                    metadata: BTreeMap::new(),
                    timeout_seconds: None,
                    binding: None,
                }),
            )
        } else {
            routers.standalone.clone().oneshot(
                Request::post("/v0/sandboxes")
                    .header("authorization", format!("Bearer {TOKEN}"))
                    .header("content-type", "application/json")
                    .header("idempotency-key", attempt.attempt_key.as_str())
                    .body(Body::from(r#"{"profile_id":"browser"}"#))
                    .unwrap(),
            )
        }
    };
    let assert_unallocated = || {
        assert!(store.sandboxes().unwrap().is_empty());
        assert!(store.pending_sandboxes().unwrap().is_empty());
        let usage = store
            .hosted_capacity_usage("acct", "host", REMOTE_NODE, "browser")
            .unwrap();
        assert_eq!(
            (usage.active, usage.profile_active, usage.disk_mib),
            (0, 0, 0)
        );
        assert_eq!(fs::read_dir(artifacts.path()).unwrap().count(), 0);
        assert_eq!(starts.load(Ordering::Relaxed), 0);
    };
    let reject = json!({
        "code": "image_not_installed",
        "message": "profile 'browser' requires image 'browser-rootfs', which is not installed on this server"
    });
    let expected_error = if hosted {
        reject
    } else {
        json!({"error":reject})
    };
    async fn response_body(response: axum::response::Response, status: StatusCode) -> Value {
        assert_eq!(response.status(), status);
        assert!(!response.headers().contains_key(header::RETRY_AFTER));
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
    }

    assert_eq!(
        response_body(
            send_create(&attempt).await.unwrap(),
            StatusCode::UNPROCESSABLE_ENTITY
        )
        .await,
        expected_error,
    );
    assert_unallocated();

    if hosted {
        let refusal =
            json!({"state": "rejected", "attempt": attempt, "reason": "profile_unavailable"});
        let status_request = json!(hosted::CreateStatus {
            attempt: attempt.clone(),
            fence_if_missing: false,
        });
        assert_eq!(
            response_body(
                send_hosted("/hosted/v1/create-status", status_request)
                    .await
                    .unwrap(),
                StatusCode::OK
            )
            .await,
            refusal,
        );
        assert_eq!(
            response_body(send_create(&attempt).await.unwrap(), StatusCode::OK).await,
            refusal,
        );
        assert_unallocated();

        missing_image.store(false, Ordering::Release);
        assert_eq!(
            response_body(send_create(&attempt).await.unwrap(), StatusCode::OK).await,
            refusal,
        );
        assert_unallocated();
        let next = hosted::Attempt {
            attempt_key: "installed-image".into(),
            operation_id: "installed-image".into(),
            ..attempt
        };
        let outcome = response_body(send_create(&next).await.unwrap(), StatusCode::OK).await;
        assert_eq!(outcome["state"], "ready");
        assert_eq!(outcome["sandbox"]["profile_id"], "browser");
    } else {
        assert_eq!(
            response_body(
                send_create(&attempt).await.unwrap(),
                StatusCode::UNPROCESSABLE_ENTITY
            )
            .await,
            expected_error,
        );
        assert_unallocated();

        missing_image.store(false, Ordering::Release);
        let sandbox =
            response_body(send_create(&attempt).await.unwrap(), StatusCode::CREATED).await;
        assert_eq!(sandbox["profile_id"], "browser");
    }
    assert_eq!(starts.load(Ordering::Relaxed), 1);
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_capacity_resource_reaches_the_create_response() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.capacity_resource = Some("file descriptors");
    let (address, node) = serve_fixture(fixture).await;
    let app = spawn_blocking(move || {
        crate::server_router(
            Store::in_memory("host-capacity").unwrap(),
            RuntimeToken::new(TOKEN).unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap()
    })
    .await
    .unwrap();
    let response = app
        .oneshot(
            Request::post("/v0/sandboxes")
                .header("authorization", format!("Bearer {TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"profile_id":"agent"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"error": {
            "code": "capacity_exceeded",
            "message": "sandbox capacity reached",
            "details": {"scope": "host", "limit": 118, "current": 118, "resource": "file descriptors"}
        }})
    );
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_that_got_its_room_too_late_can_be_sent_again() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.allow_hosted_leases = true;
    let busy = Arc::clone(&fixture.room_busy);
    busy.store(true, Ordering::Release);
    let (address, node) = serve_fixture(fixture).await;
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.start = StartMode::Cold;
    let state = spawn_blocking({
        let profile = profile.clone();
        move || {
            crate::runtime_state(
                Store::in_memory("room-busy").unwrap(),
                &[profile],
                Some(client(address)),
                // One place, so a refused create that kept it would block the next one.
                NonZeroU32::MIN,
            )
            .unwrap()
        }
    })
    .await
    .unwrap();
    let app = crate::v0_router(state.clone(), RuntimeToken::new(TOKEN).unwrap());
    let create = || {
        let request = Request::post("/v0/sandboxes")
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .header("idempotency-key", "room")
            .body(Body::from(format!(r#"{{"profile_id":"{}"}}"#, profile.id)))
            .unwrap();
        app.clone().oneshot(request)
    };
    for _ in 0..2 {
        let response = create().await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "2");
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"error": {
                "code": "lifecycle_busy",
                "message": "the server is still making room for the sandbox; try again shortly",
            }})
        );
    }

    let hosted = {
        let state = state.clone();
        let busy = Arc::clone(&busy);
        let profile = profile.clone();
        move || {
            let runtime = &state.runtime;
            let enrollment = idle_enrollment(&profile.id);
            runtime.pin_hosted(&enrollment).unwrap();
            let attempt = hosted::Attempt {
                account_id: "acct".into(),
                host_id: "host".into(),
                operation_id: "op".into(),
                attempt_key: "key".into(),
            };
            let create = || {
                let request = hosted::Create {
                    attempt: attempt.clone(),
                    budget: idle_request_budget(),
                    profile_id: profile.id.clone(),
                    profile_revision: "1".into(),
                    metadata: BTreeMap::new(),
                    timeout_seconds: None,
                    binding: None,
                };
                let deadline = Instant::now() + Duration::from_secs(10);
                runtime.hosted_create(&enrollment, request, None, deadline)
            };
            for _ in 0..2 {
                let error = crate::HttpError::from(create().unwrap_err()).api_error();
                assert_eq!(error.code, pp_api::ErrorCode::LifecycleBusy);
                // Neither a failed attempt nor a used place stays behind.
                let store = runtime.read_store().unwrap();
                assert!(matches!(
                    store.hosted_attempt(&attempt).unwrap(),
                    hosted::CreateOutcome::Unknown { .. }
                ));
                assert!(store.sandboxes().unwrap().is_empty());
                assert!(store.pending_sandboxes().unwrap().is_empty());
            }
            busy.store(false, Ordering::Release);
            let hosted::CreateOutcome::Ready { sandbox, .. } = create().unwrap() else {
                panic!("the same attempt did not work once there was room");
            };
            runtime.delete(sandbox.target.sandbox_id).unwrap();
        }
    };
    spawn_blocking(hosted).await.unwrap();
    assert_eq!(create().await.unwrap().status(), StatusCode::CREATED);
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_standalone_create_waits_for_the_image_or_says_that_it_is_unusable() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let fixture = TestVmm::new(artifacts.path().to_owned());
    let unchecked = Arc::clone(&fixture.image_unchecked);
    let damaged = Arc::clone(&fixture.image_damaged);
    let starts = Arc::clone(&fixture.starts);
    let (address, node) = serve_fixture(fixture).await;
    let (app, state) = spawn_blocking(move || {
        let state = crate::runtime_state(
            Store::in_memory("standalone-image").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap();
        let app = crate::v0_router(state.clone(), RuntimeToken::new(TOKEN).unwrap());
        (app, state)
    })
    .await
    .unwrap();
    let create = || {
        let request = Request::post("/v0/sandboxes")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("idempotency-key", "image")
            .body(Body::from(r#"{"profile_id":"agent"}"#))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            assert!(!response.headers().contains_key(header::RETRY_AFTER));
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };

    damaged.store(true, Ordering::Release);
    let refused = json!({"error": {
        "code": "image_unusable",
        "message": "the sandbox image on this server is missing or damaged, so no sandbox was created",
    }});
    for _ in 0..2 {
        assert_eq!(
            create().await,
            (StatusCode::SERVICE_UNAVAILABLE, refused.clone())
        );
    }
    assert_eq!(starts.load(Ordering::Relaxed), 0);
    {
        let store = state.runtime.read_store().unwrap();
        assert!(store.sandboxes().unwrap().is_empty());
        assert!(store.pending_sandboxes().unwrap().is_empty());
    }

    // The same key works after the repair, and the create waits for a running check.
    unchecked.store(true, Ordering::Release);
    damaged.store(false, Ordering::Release);
    let ends = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        unchecked.store(false, Ordering::Release);
    });
    let (status, body) = create().await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(ends.is_finished(), "it did not wait");
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_guest_burst_preserves_fifo_and_rejects_only_before_dispatch() {
    use crate::guest_slots::GuestSlots;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let execs = Arc::new(AtomicUsize::new(0));
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.execs = Some(execs.clone());
    let (address, node) = serve_fixture(fixture).await;
    let mut state = spawn_blocking(move || {
        crate::runtime_state(
            Store::in_memory("guest-burst").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::new(4).unwrap(),
        )
        .unwrap()
    })
    .await
    .unwrap();
    state.guests = Arc::new(GuestSlots::with_limits(
        "test",
        1,
        2,
        Duration::from_millis(500),
    ));
    let app = crate::v0_router(state.clone(), RuntimeToken::new(TOKEN).unwrap());
    let request = |route: &str, body: &'static str| {
        Request::post(route)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let exec = |id| request(&format!("/v0/sandboxes/{id}/exec"), r#"{"argv":["true"]}"#);

    let mut ids = Vec::new();
    for _ in 0..4 {
        let response = app
            .clone()
            .oneshot(request("/v0/sandboxes", r#"{"profile_id":"agent"}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        ids.push(serde_json::from_slice::<Sandbox>(&body).unwrap().id);
    }

    let mut worker = state
        .guests
        .acquire(ids[0], crate::guest_slots::GuestClass::Exec, None)
        .await
        .unwrap();
    worker.dispatch().unwrap();
    let first = app.clone().oneshot(exec(ids[1]));
    let second = app.clone().oneshot(exec(ids[2]));
    tokio::pin!(first, second);
    // Wait for each authenticated request to finish the node metadata lookup
    // and join the FIFO queue before submitting the next one.
    for (mut request, count) in [(first.as_mut(), 1), (second.as_mut(), 2)] {
        tokio::time::timeout(
            Duration::from_secs(1),
            std::future::poll_fn(|cx| {
                assert!(request.as_mut().poll(cx).is_pending());
                if state.guests.queued() == count {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
    }
    assert_eq!(state.guests.queued(), 2);

    let same = app.clone().oneshot(exec(ids[2])).await.unwrap();
    assert_eq!(same.status(), StatusCode::CONFLICT);
    assert!(!same.headers().contains_key(header::RETRY_AFTER));
    let full = app.clone().oneshot(exec(ids[3])).await.unwrap();
    assert_eq!(full.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(full.headers()[header::RETRY_AFTER], "2");
    assert_eq!(execs.load(Ordering::Relaxed), 0);

    drop(worker);
    std::future::poll_fn(|cx| {
        assert!(second.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert_eq!(first.await.unwrap().status(), StatusCode::OK);
    assert_eq!(second.await.unwrap().status(), StatusCode::OK);

    let mut worker = state
        .guests
        .acquire(ids[0], crate::guest_slots::GuestClass::Exec, None)
        .await
        .unwrap();
    worker.dispatch().unwrap();
    let expired = app.clone().oneshot(exec(ids[3])).await.unwrap();
    assert_eq!(expired.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(expired.headers()[header::RETRY_AFTER], "2");
    assert_eq!(execs.load(Ordering::Relaxed), 2);
    assert_eq!(state.guests.queued(), 0);
    drop(worker);
    assert_eq!(
        app.oneshot(exec(ids[3])).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(execs.load(Ordering::Relaxed), 3);
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_v0_upload_bodies_never_reach_the_guest() {
    use axum::{
        body::{Body, Bytes},
        http::Request,
    };
    use http_body::Frame;
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use tower::ServiceExt;

    struct UploadBody(std::vec::IntoIter<io::Result<Bytes>>);

    impl http_body::Body for UploadBody {
        type Data = Bytes;
        type Error = io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
            Poll::Ready(self.0.next().map(|chunk| chunk.map(Frame::data)))
        }
    }

    let artifacts = tempfile::tempdir().unwrap();
    let (address, node) = serve_fixture(TestVmm::new(artifacts.path().to_owned())).await;
    let state = spawn_blocking(move || {
        crate::runtime_state(
            Store::in_memory("failed-uploads").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::new(2).unwrap(),
        )
        .unwrap()
    })
    .await
    .unwrap();
    let app = crate::v0_router(state, RuntimeToken::new(TOKEN).unwrap());
    let auth = format!("Bearer {TOKEN}");
    let created = app
        .clone()
        .oneshot(
            Request::post("/v0/sandboxes")
                .header("authorization", &auth)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"profile_id":"agent"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let body = axum::body::to_bytes(created.into_body(), 4096)
        .await
        .unwrap();
    let sandbox: Sandbox = serde_json::from_slice(&body).unwrap();
    let directory = artifacts.path().join(sandbox.id.to_string());
    let destination = directory.join("test-file");
    fs::write(&destination, b"original").unwrap();
    let before = destination.metadata().unwrap();
    let entries = directory.read_dir().unwrap().count();
    let route = format!("/v0/sandboxes/{}/files?path=/test-file", sandbox.id);

    for final_chunk in [
        Err(io::ErrorKind::UnexpectedEof.into()),
        Ok(Bytes::from(vec![0; pp_guest::MAX_FILE_BYTES])),
    ] {
        let chunks = vec![Ok(Bytes::from_static(b"partial")), final_chunk];
        let response = app
            .clone()
            .oneshot(
                Request::put(&route)
                    .header("authorization", &auth)
                    .header("content-type", "application/octet-stream")
                    .body(Body::new(UploadBody(chunks.into_iter())))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let after = destination.metadata().unwrap();
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(after.permissions(), before.permissions());
        assert_eq!(fs::read(&destination).unwrap(), b"original");
        assert_eq!(directory.read_dir().unwrap().count(), entries);
    }
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_guest_connection_leaves_short_admission_available_and_cancels_on_disconnect() {
    use crate::guest_slots::{GuestClass, GuestSlots};
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finished = Arc::new(tokio::sync::Notify::new());
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.execs = Some(Arc::default());
    fixture.guest_limit = NonZeroUsize::new(4).unwrap();
    fixture.guest_entered = Some(entered.clone());
    fixture.guest_finished = Some(finished.clone());
    let (address, node) = serve_fixture(fixture).await;
    let mut state = spawn_blocking(move || {
        crate::runtime_state(
            Store::in_memory("guest-disconnect").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::new(2).unwrap(),
        )
        .unwrap()
    })
    .await
    .unwrap();
    // Just one admission slot across both work classes.
    state.guests = Arc::new(
        GuestSlots::with_limits("test", 1, 1, Duration::from_secs(2)).with_sandbox_limits(2, 1),
    );
    let app = crate::v0_router(state.clone(), RuntimeToken::new(TOKEN).unwrap());
    let request = |method, route: String, body: &'static str| {
        Request::builder()
            .method(method)
            .uri(route)
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let mut ids = Vec::new();
    for _ in 0..2 {
        let created = app
            .clone()
            .oneshot(request(
                "POST",
                "/v0/sandboxes".into(),
                r#"{"profile_id":"agent"}"#,
            ))
            .await
            .unwrap();
        let body = axum::body::to_bytes(created.into_body(), 4096)
            .await
            .unwrap();
        ids.push(serde_json::from_slice::<Sandbox>(&body).unwrap().id);
    }
    let command = request(
        "POST",
        format!("/v0/sandboxes/{}/exec", ids[0]),
        r#"{"argv":["wait"]}"#,
    );
    let exec = tokio::spawn(app.clone().oneshot(command));
    let within = Duration::from_secs(1);
    tokio::time::timeout(within, entered.notified())
        .await
        .unwrap();

    let file = request(
        "GET",
        format!("/v0/sandboxes/{}/files?path=/test", ids[1]),
        "",
    );
    assert_eq!(
        tokio::time::timeout(within, app.clone().oneshot(file))
            .await
            .unwrap()
            .unwrap()
            .status(),
        StatusCode::OK,
    );
    let short_exec = request(
        "POST",
        format!("/v0/sandboxes/{}/exec", ids[1]),
        r#"{"argv":["true"],"timeout_ms":3000}"#,
    );
    assert_eq!(
        tokio::time::timeout(within, app.clone().oneshot(short_exec))
            .await
            .unwrap()
            .unwrap()
            .status(),
        StatusCode::OK,
    );
    let route = format!("/v0/sandboxes/{}/files?path=/test-file", ids[0]);
    let mut write = request("PUT", route.clone(), "written during exec");
    write
        .headers_mut()
        .insert("content-type", "application/octet-stream".parse().unwrap());
    assert_eq!(
        tokio::time::timeout(within, app.clone().oneshot(write))
            .await
            .unwrap()
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT,
    );
    let read = request("GET", route, "");
    let read = tokio::time::timeout(within, app.clone().oneshot(read))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(read.into_body(), 4096).await.unwrap(),
        "written during exec"
    );

    let same_sandbox = request(
        "POST",
        format!("/v0/sandboxes/{}/exec", ids[0]),
        r#"{"argv":["read-file"],"timeout_ms":3000}"#,
    );
    let same_sandbox = tokio::time::timeout(within, app.oneshot(same_sandbox))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(same_sandbox.status(), StatusCode::OK);
    let body = axum::body::to_bytes(same_sandbox.into_body(), 4096)
        .await
        .unwrap();
    let result = serde_json::from_slice::<pp_api::ExecResult>(&body).unwrap();
    assert_eq!(result.stdout, "written during exec");
    assert!(!exec.is_finished());

    exec.abort();
    assert!(exec.await.unwrap_err().is_cancelled());
    tokio::time::timeout(within, finished.notified())
        .await
        .unwrap();
    assert!(
        state
            .guests
            .acquire(ids[0], GuestClass::Exec, None)
            .await
            .is_ok()
    );
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_admission_respects_the_guest_image_concurrency_limit() {
    for limit in [NonZeroUsize::MIN, NonZeroUsize::new(4).unwrap()] {
        let artifacts = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(tokio::sync::Notify::new());
        let mut fixture = TestVmm::new(artifacts.path().to_owned());
        fixture.guest_limit = limit;
        fixture.guest_entered = Some(entered.clone());
        fixture.guest_finished = Some(finished.clone());
        let (address, node) = serve_fixture(fixture).await;
        let client = Arc::new(client(address));
        let id = Uuid::new_v4();
        let open = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .call_guest(
                        id,
                        GuestRequest::Exec {
                            argv: vec!["wait".into()],
                            timeout_ms: None,
                            vm_stats: false,
                        },
                        None,
                        create_clock_us() + 2_000_000,
                    )
                    .await
            }
        });
        let within = Duration::from_secs(2);
        tokio::time::timeout(within, entered.notified())
            .await
            .unwrap();
        let file = || GuestRequest::Read {
            path: "/short".into(),
        };
        let reply = tokio::time::timeout(
            within,
            client.call_guest(id, file(), None, create_clock_us() + 500_000),
        )
        .await
        .unwrap();
        if limit == NonZeroUsize::MIN {
            assert!(matches!(reply, Err(VmmError::GuestBusy)));
        } else {
            assert!(matches!(reply, Ok(NodeReply::Guest(GuestReply::File(_)))));
        }
        assert!(!open.is_finished());
        open.abort();
        assert!(matches!(open.await, Err(error) if error.is_cancelled()));
        tokio::time::timeout(within, finished.notified())
            .await
            .unwrap();
        assert!(matches!(
            client
                .call_guest(id, file(), None, create_clock_us() + 500_000)
                .await,
            Ok(NodeReply::Guest(GuestReply::File(_))),
        ));
        node.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_admission_rejects_legacy_double_submit_and_allows_four_modern_execs() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use tower::ServiceExt;

    for limit in [NonZeroUsize::MIN, NonZeroUsize::new(4).unwrap()] {
        let artifacts = tempfile::tempdir().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(tokio::sync::Notify::new());
        let mut fixture = TestVmm::new(artifacts.path().to_owned());
        fixture.guest_limit = limit;
        fixture.guest_entered = Some(entered.clone());
        fixture.guest_finished = Some(finished);
        fixture.execs = Some(Arc::default());
        let (address, node) = serve_fixture(fixture).await;
        let state = spawn_blocking(move || {
            crate::runtime_state(
                Store::in_memory("guest-image-http-admission").unwrap(),
                &pp_profile::built_in_profiles().unwrap(),
                Some(client(address)),
                NonZeroU32::MIN,
            )
            .unwrap()
        })
        .await
        .unwrap();
        let app = crate::v0_router(state.clone(), RuntimeToken::new(TOKEN).unwrap());
        let post = |route: &str, body: &'static str| {
            Request::post(route)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let created = app
            .clone()
            .oneshot(post("/v0/sandboxes", r#"{"profile_id":"agent"}"#))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let body = to_bytes(created.into_body(), 4096).await.unwrap();
        let id = serde_json::from_slice::<Sandbox>(&body).unwrap().id;
        let route = format!("/v0/sandboxes/{id}/exec");
        let within = Duration::from_secs(2);

        if limit == NonZeroUsize::MIN {
            // Occupy the API claim without sending work to the node. A request
            // that bypassed API admission could execute successfully there.
            let first = GuestRequest::Exec {
                argv: vec!["wait".into()],
                timeout_ms: None,
                vm_stats: false,
            };
            let mut permit = state
                .admit_guest(id, &first, std::future::ready(Ok(())))
                .await
                .unwrap();
            permit.dispatch().unwrap();
            let response =
                tokio::time::timeout(within, app.oneshot(post(&route, r#"{"argv":["true"]}"#)))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(!response.headers().contains_key(header::RETRY_AFTER));
        } else {
            let mut execs = Vec::new();
            for _ in 0..4 {
                execs.push(tokio::spawn(
                    app.clone().oneshot(post(&route, r#"{"argv":["wait"]}"#)),
                ));
                tokio::time::timeout(within, entered.notified())
                    .await
                    .unwrap();
            }
            assert!(execs.iter().all(|exec| !exec.is_finished()));
            for exec in execs {
                exec.abort();
                assert!(matches!(exec.await, Err(error) if error.is_cancelled()));
            }
        }
        node.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_create_and_exec_retries_execute_one_command() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use pp_api::{CreateAndExecResult, InitialExec};
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let execs = Arc::new(AtomicUsize::new(0));
    let mut fixture = TestVmm::new(artifacts.path().to_path_buf());
    fixture.execs = Some(execs.clone());
    let (address, node) = serve_fixture(fixture).await;
    let app = spawn_blocking(move || {
        crate::server_router(
            Store::in_memory("combined-race").unwrap(),
            RuntimeToken::new(TOKEN).unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap()
    })
    .await
    .unwrap();
    let call = || async {
        let request = Request::post("/v0/sandboxes/create-and-exec")
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .header("idempotency-key", "same-create")
            .body(Body::from(
                r#"{"sandbox":{"profile_id":"agent"},"exec":{"argv":["node","-v"]}}"#,
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        serde_json::from_slice::<CreateAndExecResult>(&body).unwrap()
    };
    let (first, second) = tokio::join!(call(), call());
    assert_eq!(first.sandbox, second.sandbox);
    assert_eq!(execs.load(Ordering::Relaxed), 1);
    let completed = match (first.exec, second.exec) {
        (InitialExec::Completed { result }, InitialExec::Replay)
        | (InitialExec::Replay, InitialExec::Completed { result }) => result,
        other => panic!("expected one result and one replay, got {other:?}"),
    };
    assert_eq!(completed.stdout, "node -v");
    node.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_warm_create_is_joined_before_capacity_is_released() {
    let artifacts = tempfile::tempdir().unwrap();
    let (entered, saw_entered) = oneshot::channel();
    let (cancelled, saw_cancelled) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    *fixture.gate.get_mut().unwrap() = Some(Gate {
        entered,
        cancelled,
        release: released,
    });
    let (address, server) = serve_fixture(fixture).await;
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.start = StartMode::Warm {
        pool_size: None,
        warmup: Vec::new(),
    };
    let request = CreateSandbox {
        profile_id: profile.id.clone(),
        labels: Default::default(),
        on_wake: None,
    };
    let runtime = spawn_blocking({
        let profile = profile.clone();
        move || {
            Arc::new(
                Runtime::new(
                    Store::in_memory("warm-cancel").unwrap(),
                    &[profile],
                    Some(client(address)),
                    NonZeroU32::MIN,
                )
                .unwrap(),
            )
        }
    })
    .await
    .unwrap();

    let first = spawn_blocking({
        let runtime = Arc::clone(&runtime);
        let request = request.clone();
        move || runtime.create(&request, None, Instant::now(), Instant::now())
    });
    let id = tokio::time::timeout(Duration::from_secs(5), saw_entered)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), saw_cancelled)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime.store().unwrap().pending_sandboxes().unwrap()[0].id,
        id
    );
    assert!(matches!(
        runtime.create(&request, None, Instant::now(), Instant::now()),
        Err(RuntimeError::Capacity(_))
    ));
    assert!(!first.is_finished());
    release.send(()).unwrap();
    assert!(matches!(
        first.await.unwrap(),
        Err(RuntimeError::Driver(error)) if error.to_string().to_lowercase().contains("timeout")
    ));
    assert!(
        runtime
            .store()
            .unwrap()
            .pending_sandboxes()
            .unwrap()
            .is_empty()
    );
    assert!(!artifacts.path().join(id.to_string()).exists());

    spawn_blocking(move || {
        let client = client(address);
        assert!(matches!(
            client.call(NodeRequest::Create {
                id,
                profile: Box::new(profile.clone()),
                expires_at_us: client.create_deadline_us(),
            }),
            Err(VmmError::Driver(error)) if error.contains("cancelled")
        ));
        let orphan = Uuid::new_v4();
        assert!(matches!(
            client
                .call(NodeRequest::Create {
                    id: orphan,
                    profile: Box::new(profile),
                    expires_at_us: client.create_deadline_us(),
                })
                .unwrap(),
            NodeReply::Ok
        ));
        let orphan_disk_id = Uuid::new_v4();
        let orphan_jail = artifacts.path().join(orphan_disk_id.to_string());
        fs::create_dir(&orphan_jail).unwrap();
        fs::write(orphan_jail.join("disk"), b"kept").unwrap();
        assert!(matches!(
            client.call(NodeRequest::Inventory).unwrap(),
            NodeReply::Inventory { machines, .. } if machines == vec![orphan]
        ));
        runtime.reconcile_node().unwrap();
        assert!(matches!(
            client.call(NodeRequest::Inventory).unwrap(),
            NodeReply::Inventory { machines, untracked_jails, .. }
                if machines == vec![orphan] && untracked_jails.contains(&orphan_disk_id)
        ));
        let health = runtime.recovery_health();
        assert_eq!(health.missing_sandbox_records, 2);
        assert!(health.degraded);
        assert_eq!(fs::read(orphan_jail.join("disk")).unwrap(), b"kept");
        // Exercise the next reservation after explicitly cleaning up the test artifacts.
        client.call(NodeRequest::Delete { id: orphan }).unwrap();
        client
            .call(NodeRequest::Delete { id: orphan_disk_id })
            .unwrap();
        let Ok(CreateOutcome::Ready(replacement, _)) =
            runtime.create(&request, None, Instant::now(), Instant::now())
        else {
            panic!("capacity was not returned");
        };
        assert!(matches!(
            runtime.create(&request, None, Instant::now(), Instant::now()),
            Err(RuntimeError::Capacity(_))
        ));
        runtime.delete(replacement.id).unwrap();
        assert!(fs::read_dir(artifacts.path()).unwrap().next().is_none());
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_create_cannot_start_after_its_launch_deadline() {
    check_expired_create(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vm_started_during_an_expired_claim_is_cleaned_up_before_ack() {
    check_expired_create(true).await;
}

// Long enough for a busy machine to reach the launch before it ends.
const FIRST_CREATE_WINDOW: Duration = Duration::from_secs(4);

async fn check_expired_create(started_before_cleanup: bool) {
    let artifacts = tempfile::tempdir().unwrap();
    let fixture = TestVmm::new(artifacts.path().to_owned());
    fixture
        .delay_launch_once
        .store(!started_before_cleanup, Ordering::Relaxed);
    fixture
        .delay_after_launch_once
        .store(started_before_cleanup, Ordering::Relaxed);
    let starts = Arc::clone(&fixture.starts);
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.start = StartMode::Cold;
        let request = CreateSandbox {
            profile_id: profile.id.clone(),
            labels: Default::default(),
            on_wake: None,
        };
        let mut node = client_with_timeout(address, Duration::from_secs(60));
        // Only the first create has to run out of time.
        *node.first_create_window.get_mut().unwrap() = Some(FIRST_CREATE_WINDOW);
        let runtime = Runtime::new(
            Store::in_memory("expire-launch").unwrap(),
            &[profile],
            Some(node),
            NonZeroU32::MIN,
        )
        .unwrap();
        assert!(matches!(
            runtime.create(&request, None, Instant::now(), Instant::now()),
            Err(RuntimeError::Driver(error)) if error.to_string().contains("deadline expired")
        ));
        assert_eq!(
            starts.load(Ordering::Relaxed),
            usize::from(started_before_cleanup)
        );
        assert!(
            runtime
                .store()
                .unwrap()
                .pending_sandboxes()
                .unwrap()
                .is_empty()
        );
        assert!(fs::read_dir(artifacts.path()).unwrap().next().is_none());
        let Ok(CreateOutcome::Ready(replacement, _)) =
            runtime.create(&request, None, Instant::now(), Instant::now())
        else {
            panic!("expired launch did not return capacity");
        };
        assert!(matches!(
            runtime.create(&request, None, Instant::now(), Instant::now()),
            Err(RuntimeError::Capacity(_))
        ));
        assert_eq!(
            starts.load(Ordering::Relaxed),
            usize::from(started_before_cleanup) + 1
        );
        runtime.delete(replacement.id).unwrap();
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_warm_template_cleanup_keeps_the_public_reservation_until_it_is_reaped() {
    let artifacts = tempfile::tempdir().unwrap();
    let fail_cleanup = Arc::new(AtomicBool::new(true));
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.fail_template_cleanup = Some(Arc::clone(&fail_cleanup));
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.start = StartMode::Warm { pool_size: None, warmup: Vec::new() };
        let request = CreateSandbox { profile_id: profile.id.clone(), labels: Default::default(), on_wake: None };
        let runtime = Runtime::new(
            Store::in_memory("warm-template-cleanup").unwrap(), &[profile],
            Some(client(address)), NonZeroU32::MIN,
        ).unwrap();
        assert!(matches!(
            runtime.create(&request, None, Instant::now(), Instant::now()),
            Err(RuntimeError::Driver(error)) if error.to_string().contains("template cleanup failure")
        ));
        let pending = runtime.store().unwrap().pending_sandboxes().unwrap();
        assert_eq!(pending.len(), 1);
        let template = artifacts.path().join(pending[0].id.to_string());
        assert!(template.join("jail").exists());
        runtime.reconcile_node().unwrap();
        assert_eq!(runtime.store().unwrap().pending_sandboxes().unwrap().len(), 1);
        assert!(matches!(
            runtime.create(&request, None, Instant::now(), Instant::now()),
            Err(RuntimeError::Capacity(_))
        ));
        fail_cleanup.store(false, Ordering::Release);
        runtime.reconcile_node().unwrap();
        assert!(!template.exists());
        assert!(runtime.store().unwrap().pending_sandboxes().unwrap().is_empty());
        let Ok(CreateOutcome::Ready(replacement, _)) =
            runtime.create(&request, None, Instant::now(), Instant::now()) else {
                panic!("reaping the template did not return capacity");
        };
        runtime.delete(replacement.id).unwrap();
    }).await.unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_vm_whose_cleanup_failed_is_removed_without_a_catalog_record() {
    let artifacts = tempfile::tempdir().unwrap();
    let [pool, unknown] = [(); 2].map(|()| Uuid::new_v4());
    for id in [pool, unknown] {
        fs::create_dir(artifacts.path().join(id.to_string())).unwrap();
    }
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.unused_pool_vm = Some(pool);
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let runtime = Runtime::new(
            Store::in_memory("unused-pool-vm").unwrap(),
            &[],
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap();
        runtime.reconcile_node().unwrap();
        assert!(!artifacts.path().join(pool.to_string()).exists());
        assert!(artifacts.path().join(unknown.to_string()).exists());
        assert_eq!(runtime.recovery_health().missing_sandbox_records, 1);
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciliation_overlaps_deletes_and_preserves_capacity_until_cleanup() {
    let artifacts = tempfile::tempdir().unwrap();
    let failed = Uuid::from_u128(1);
    let healthy = Uuid::from_u128(2);
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.fail_delete = Some(failed);
    let (entered, cleanup_started) = mpsc::channel();
    let gate = Arc::new(DeleteGate {
        entered,
        released: AtomicBool::new(false),
    });
    fixture.delete_gate = Some(Arc::clone(&gate));
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let request = CreateSandbox {
            profile_id: profile.id.clone(),
            labels: Default::default(),
            on_wake: None,
        };
        let mut store = Store::in_memory("continue-reconciliation").unwrap();
        store
            .register_catalog(
                std::slice::from_ref(&profile),
                &Node {
                    id: REMOTE_NODE.into(),
                    state: ApiNodeState::Ready,
                    protocol_version: NODE_PROTOCOL_VERSION.into(),
                },
            )
            .unwrap();
        for id in [failed, healthy] {
            fs::create_dir(artifacts.path().join(id.to_string())).unwrap();
            let sandbox = Sandbox {
                id,
                template_id: profile.id.clone(),
                profile_id: profile.id.clone(),
                node_id: REMOTE_NODE.into(),
                state: SandboxState::Running,
                labels: Default::default(),
                created_at_ms: 1,
            };
            let result = store
                .reserve_sandbox(&PreparedReservation::new(&sandbox).unwrap(), None, 2, 2)
                .unwrap();
            assert!(matches!(result, Reservation::New));
        }
        let runtime = Runtime::new(
            store,
            &[profile],
            Some(client(address)),
            NonZeroU32::new(3).unwrap(),
        )
        .unwrap();
        assert_eq!(
            runtime.store().unwrap().pending_sandboxes().unwrap().len(),
            2
        );
        thread::scope(|scope| {
            let recovery = scope.spawn(|| runtime.reconcile_node());
            let first = cleanup_started
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            let second = cleanup_started
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            assert_eq!(
                std::collections::HashSet::from([first, second]),
                std::collections::HashSet::from([failed, healthy])
            );
            let create = || runtime.create(&request, None, Instant::now(), Instant::now());
            let CreateOutcome::Ready(fresh, lease) = create().unwrap() else {
                panic!("expected fresh work during cleanup")
            };
            assert!(matches!(create(), Err(RuntimeError::Capacity(_))));
            runtime.publish_sandbox(fresh.id).unwrap();
            drop(lease);
            gate.released.store(true, Ordering::Release);
            assert_eq!(
                recovery.join().unwrap().unwrap(),
                Some(RecoveryErrorClass::Node)
            );
            runtime.delete(fresh.id).unwrap();
        });
        let pending = runtime.store().unwrap().pending_sandboxes().unwrap();
        assert_eq!(
            pending.iter().map(|sandbox| sandbox.id).collect::<Vec<_>>(),
            [failed]
        );
        assert!(artifacts.path().join(failed.to_string()).exists());
        assert!(!artifacts.path().join(healthy.to_string()).exists());
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_data_wake_without_a_hosted_record_never_starts_from_disk() {
    let artifacts = tempfile::tempdir().unwrap();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    let accepted = Arc::new(AtomicBool::new(false));
    fixture.accepted_disk_wake = Some(Arc::clone(&accepted));
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let runtime = Runtime::new(
            Store::in_memory("hosted-wake").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap();
        // Without a hosted record, nobody agreed to lose the memory.
        assert!(matches!(
            runtime.wake_for_request(Uuid::new_v4(), 1),
            Err(RuntimeError::Driver(VmmError::WakeMemoryLossRequired))
        ));
        assert!(!accepted.load(Ordering::Acquire));
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciliation_rechecks_a_sandbox_that_woke_during_inventory() {
    let artifacts = tempfile::tempdir().unwrap();
    let fixture = TestVmm::new(artifacts.path().to_owned());
    let gap = Arc::clone(&fixture.inventory_gap);
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let request = CreateSandbox {
            profile_id: profile.id.clone(),
            labels: Default::default(),
            on_wake: None,
        };
        let runtime = Runtime::new(
            Store::in_memory("inventory-race").unwrap(),
            &[profile],
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap();
        let CreateOutcome::Ready(sandbox, lease) = runtime
            .create(&request, None, Instant::now(), Instant::now())
            .unwrap()
        else {
            panic!("expected new sandbox")
        };
        runtime.publish_sandbox(sandbox.id).unwrap();
        drop(lease);
        gap.store(true, Ordering::Release);
        runtime.reconcile_node().unwrap();
        assert!(
            matches!(client(address).call(NodeRequest::Inventory).unwrap(),
            NodeReply::Inventory { machines, .. } if machines.contains(&sandbox.id))
        );
        assert!(artifacts.path().join(sandbox.id.to_string()).is_dir());
        assert_eq!(
            runtime.read_store().unwrap().published_sandboxes().unwrap(),
            [sandbox]
        );
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciliation_preserves_owned_creates_and_keyed_replays() {
    let artifacts = tempfile::tempdir().unwrap();
    let (address, server) = serve_fixture(TestVmm::new(artifacts.path().to_owned())).await;
    spawn_blocking(move || {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let request = CreateSandbox {
            profile_id: profile.id.clone(),
            labels: Default::default(),
            on_wake: None,
        };
        let runtime = Runtime::new(
            Store::in_memory("unpublished").unwrap(),
            &[profile],
            Some(client(address)),
            NonZeroU32::MIN,
        )
        .unwrap();
        let create = |key| runtime.create(&request, key, Instant::now(), Instant::now()).unwrap();

        let CreateOutcome::Ready(first, lease) = create(None) else {
            panic!("expected a fresh create");
        };
        runtime.reconcile_node().unwrap();
        assert!(artifacts.path().join(first.id.to_string()).is_dir());
        drop(lease);
        runtime.reconcile_node().unwrap();
        assert!(!artifacts.path().join(first.id.to_string()).exists());
        assert!(runtime.reservation_result(first.id).unwrap().is_none());

        let CreateOutcome::Ready(keyed, lease) = create(Some("retry")) else {
            panic!("expected a fresh keyed create");
        };
        drop(lease);
        runtime.reconcile_node().unwrap();
        assert!(matches!(create(Some("retry")), CreateOutcome::Replay(sandbox) if sandbox.id == keyed.id));
        runtime.publish_sandbox(keyed.id).unwrap();
        runtime.reconcile_node().unwrap();
        assert_eq!(runtime.read_store().unwrap().published_sandboxes().unwrap(), [keyed]);
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_create_that_runs_out_of_time_reports_its_deadline() {
    for (slow, expected) in [(true, "deadline_exceeded"), (false, "readiness_failed")] {
        let artifacts = tempfile::tempdir().unwrap();
        let mut fixture = TestVmm::new(artifacts.path().to_owned());
        *fixture.delay_launch_once.get_mut() = slow;
        let (address, server) = serve_fixture(fixture).await;
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.start = StartMode::Cold;
        let outcome = spawn_blocking(move || {
            let enrollment = HostedEnrollment {
                account_id: "acct".into(),
                host_id: "host".into(),
                data_origin: "https://host.example".into(),
                trust_root_id: "root".into(),
                profiles: BTreeMap::from([(
                    profile.id.clone(),
                    HostedProfile {
                        revision: "1".into(),
                        lease: hosted::LeasePolicy {
                            default_seconds: 60,
                            maximum_seconds: 60,
                        },
                    },
                )]),
                retained_disk_limit_mib: NonZeroU32::MAX,
                release_finished_disks: false,
            };
            let request = hosted::Create {
                attempt: hosted::Attempt {
                    account_id: "acct".into(),
                    host_id: "host".into(),
                    operation_id: "op".into(),
                    attempt_key: "key".into(),
                },
                budget: hosted::Budget {
                    deadline_ms: 1,
                    remaining_ms: 1,
                },
                profile_id: profile.id.clone(),
                profile_revision: "1".into(),
                metadata: BTreeMap::new(),
                timeout_seconds: None,
                binding: None,
            };
            let store = Store::in_memory("hosted-deadline").unwrap();
            assert!(
                store
                    .pin_hosted_enrollment("acct", "host", &enrollment.data_origin)
                    .unwrap()
            );
            let runtime = Runtime::new(
                store,
                &[profile],
                Some(client_with_timeout(address, Duration::from_secs(60))),
                NonZeroU32::MIN,
            )
            .unwrap();
            // The slow launch sleeps past this deadline. The other launch fails
            // at once because the fixture cannot install a lease.
            let budget = Duration::from_secs(if slow { 2 } else { 30 });
            let outcome = runtime
                .hosted_create(&enrollment, request, None, Instant::now() + budget)
                .unwrap();
            assert!(
                runtime
                    .store()
                    .unwrap()
                    .pending_sandboxes()
                    .unwrap()
                    .is_empty()
            );
            outcome
        })
        .await
        .unwrap();
        assert!(
            matches!(&outcome, hosted::CreateOutcome::Failed { reason, released_at: Some(_), .. } if reason == expected),
            "expected {expected}, got {outcome:?}"
        );
        server.abort();
    }
}

#[test]
fn an_ownerless_jail_does_not_block_concurrent_hosted_creates() {
    let artifacts = tempfile::tempdir().unwrap();
    fs::create_dir(artifacts.path().join("ownerless-jail")).unwrap();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.allow_hosted_leases = true;
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    let concurrent = 24;
    let barrier = std::sync::Barrier::new(concurrent);
    let id = Uuid::new_v4();
    assert!(matches!(
        apply(
            &fixture,
            NodeRequest::HostedLeaseStatus { id },
            CreateCheck::default()
        )
        .unwrap(),
        NodeReply::LeaseStatus(LeaseStatus::Missing)
    ));
    assert!(matches!(
        apply(
            &fixture,
            NodeRequest::ConfirmHostedDiskMissing { id },
            CreateCheck::default()
        )
        .unwrap(),
        NodeReply::HostedDiskMissing(false)
    ));
    thread::scope(|scope| {
        let creates: Vec<_> = (0..concurrent)
            .map(|_| {
                scope.spawn(|| {
                    let request = NodeRequest::HostedCreate {
                        id: Uuid::new_v4(),
                        profile: Box::new(profile.clone()),
                        lease_seconds: 60,
                        maximum_lease_seconds: 120,
                        expires_at_us: 0,
                    };
                    barrier.wait();
                    assert!(matches!(
                        apply(&fixture, request, CreateCheck::default()).unwrap(),
                        NodeReply::HostedReady { .. }
                    ));
                })
            })
            .collect();
        for create in creates {
            create.join().unwrap();
        }
    });
    assert_eq!(fixture.starts.load(Ordering::Relaxed), concurrent);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_sleep_runtime_restarts_tracks_requests_and_bypasses_a_slow_probe() {
    use axum::{body::Body, http::Request};
    use pp_api::power::IdleSleepRefusal;
    use tower::ServiceExt;

    let artifacts = tempfile::tempdir().unwrap();
    let control = Arc::new(IdleSleepFixture::default());
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.idle_sleep = Some(Arc::clone(&control));
    let (address, server) = serve_fixture(fixture).await;
    let database = artifacts.path().join("idle.sqlite");
    let mut profiles = pp_profile::built_in_profiles().unwrap();
    profiles[0].start = StartMode::Cold;
    let mut disabled = profiles[0].clone();
    disabled.id = "idle-off".into();
    let policy = pp_profile::SleepPolicy {
        enabled: true,
        idle_seconds: NonZeroU32::MIN,
        allow_background: false,
        allow_connections: false,
        max_sleep_seconds: NonZeroU32::new(3600).unwrap(),
    };
    profiles[0].sleep = Some(policy);
    disabled.sleep = Some(pp_profile::SleepPolicy {
        enabled: false,
        ..policy
    });
    let profile = profiles[0].id.clone();
    let disabled_profile = disabled.id.clone();
    profiles.push(disabled);

    // Leave the clock under test control by constructing the runtime outside Tokio.
    let open = move || {
        crate::runtime_state(
            Store::open(&database, "idle-test").unwrap(),
            &profiles,
            Some(client(address)),
            NonZeroU32::new(3).unwrap(),
        )
        .unwrap()
    };
    let (state, oldest, newer, disabled) = thread::spawn(move || {
        let state = open();
        let create = |profile_id: String, labels| {
            let request = CreateSandbox {
                profile_id,
                labels,
                on_wake: None,
            };
            let CreateOutcome::Ready(sandbox, _) = state
                .runtime
                .create(&request, None, Instant::now(), Instant::now())
                .unwrap()
            else {
                panic!("expected a new sandbox");
            };
            state.runtime.publish_sandbox(sandbox.id).unwrap();
            sandbox.id
        };
        let oldest = create(profile.clone(), Default::default());
        let newer = create(profile.clone(), Default::default());
        let disabled = create(disabled_profile, Default::default());
        let extra = CreateSandbox {
            profile_id: profile,
            labels: Default::default(),
            on_wake: None,
        };
        assert!(matches!(
            state
                .runtime
                .create(&extra, None, Instant::now(), Instant::now()),
            Err(RuntimeError::Capacity(_))
        ));
        drop(state);
        (open(), oldest, newer, disabled)
    })
    .join()
    .unwrap();

    let runtime = Arc::clone(&state.runtime);
    let select = |at| {
        let runtime = Arc::clone(&runtime);
        spawn_blocking(move || runtime.select_idle_sleep(at).unwrap())
    };
    let run = |(id, candidate, attempt)| {
        let runtime = Arc::clone(&runtime);
        spawn_blocking(move || runtime.run_idle_sleep(id, candidate, attempt, None))
    };
    assert!(
        select(Instant::now()).await.unwrap().is_none(),
        "restart must reset idle"
    );
    assert!(runtime.track_idle_request(disabled, false).is_none());
    assert!(
        control.probes.lock().unwrap().is_empty(),
        "admission pressure cannot trigger sleep"
    );

    let active = runtime.track_idle_request(newer, false).unwrap();
    *control.refuse.lock().unwrap() = Some(oldest);
    let future = || Instant::now() + Duration::from_secs(10);
    let first = select(future()).await.unwrap().unwrap();
    assert_eq!(first.0, oldest);
    run(first).await.unwrap();
    let idle_boundary = Duration::from_millis(1100 + u64::from(oldest.as_bytes()[15]) * 12);
    assert!(
        select(Instant::now() + idle_boundary)
            .await
            .unwrap()
            .is_none(),
        "refusal must back off"
    );
    assert_eq!(
        runtime.recovery_health().idle_sleep.unwrap().refusals
            [IdleSleepRefusal::DiskSpace.as_str()],
        1
    );

    drop(active);
    let second = select(future()).await.unwrap().unwrap();
    assert_eq!(second.0, oldest, "the oldest due sandbox goes first");
    let (entered, wait_for_probe) = oneshot::channel();
    let (release, probe_gate) = mpsc::channel();
    *control.hold.lock().unwrap() = Some(IdleSleepGate {
        id: oldest,
        entered,
        release: probe_gate,
    });
    let slow = run(second);
    tokio::time::timeout(Duration::from_secs(3), wait_for_probe)
        .await
        .unwrap()
        .unwrap();
    let third = select(future()).await.unwrap().unwrap();
    assert_eq!(third.0, newer);
    run(third).await.unwrap();
    assert!(control.parked.lock().unwrap().contains_key(&newer));
    assert!(!slow.is_finished(), "the slow probe must still be waiting");

    let app = crate::v0_router(state, RuntimeToken::new(TOKEN).unwrap());
    for suffix in ["", "/power"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/v0/sandboxes/{oldest}{suffix}"))
                    .header("authorization", format!("Bearer {TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert!(control.cancelled.lock().unwrap().is_empty());
    let file_read = tokio::spawn(
        app.clone().oneshot(
            Request::builder()
                .uri(format!("/v0/sandboxes/{oldest}/files?path=/test"))
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(3), control.cancellation.notified())
        .await
        .unwrap();
    release.send(()).unwrap();
    slow.await.unwrap();
    assert_eq!(file_read.await.unwrap().unwrap().status(), StatusCode::OK);
    let health = runtime.recovery_health().idle_sleep.unwrap();
    assert_eq!(health.sleeps, 1);
    assert_eq!(health.refusals[IdleSleepRefusal::Request.as_str()], 1);
    assert!(!control.parked.lock().unwrap().contains_key(&oldest));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v0/sandboxes/{newer}/files?path=/test"))
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!control.parked.lock().unwrap().contains_key(&newer));
    assert_eq!(runtime.recovery_health().idle_sleep.unwrap().wakes, 1);
    assert!(
        select(Instant::now()).await.unwrap().is_none(),
        "wake restarts the idle interval"
    );
    let (id, candidate, attempt) = select(future()).await.unwrap().unwrap();
    let marker = artifacts.path().join("upgrade");
    fs::write(&marker, b"").unwrap();
    spawn_blocking(move || runtime.run_idle_sleep(id, candidate, attempt, Some(&marker)))
        .await
        .unwrap();
    assert_eq!(
        *control.probes.lock().unwrap(),
        [oldest, oldest, newer],
        "an upgrade blocks capture"
    );
    server.abort();
}

pub(crate) struct IdleTestRuntime {
    pub(crate) state: crate::AppState,
    pub(crate) control: Arc<IdleSleepFixture>,
    pub(crate) profile_id: String,
    server: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Drop for IdleTestRuntime {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl IdleTestRuntime {
    pub(crate) async fn new(policy: Option<backup::Policy>, retry_support: bool) -> Self {
        Self::with_support(policy, retry_support, FixtureSleepSupport::Enabled).await
    }

    pub(crate) async fn with_support(
        policy: Option<backup::Policy>,
        retry_support: bool,
        sleep_support: FixtureSleepSupport,
    ) -> Self {
        Self::with_profile_limit(policy, retry_support, sleep_support, None).await
    }

    async fn with_profile_limit(
        policy: Option<backup::Policy>,
        retry_support: bool,
        sleep_support: FixtureSleepSupport,
        admission_limit: Option<NonZeroU32>,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let control = Arc::new(IdleSleepFixture {
            sleep_support,
            ..Default::default()
        });
        *control.backup_policy.lock().unwrap() = policy;
        control.fail_begin.store(retry_support, Ordering::Release);
        let mut fixture = TestVmm::new(directory.path().to_owned());
        fixture.idle_sleep = Some(Arc::clone(&control));
        fixture.allow_hosted_leases = true;
        let (address, server) = serve_fixture(fixture).await;
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.start = StartMode::Cold;
        if let Some(admission_limit) = admission_limit {
            profile.admission.max_per_node = admission_limit;
        }
        profile.sleep = Some(pp_profile::SleepPolicy {
            enabled: true,
            idle_seconds: NonZeroU32::MIN,
            allow_background: false,
            allow_connections: false,
            max_sleep_seconds: NonZeroU32::new(3600).unwrap(),
        });
        let profile_id = profile.id.clone();
        let open = move || {
            let state = crate::runtime_state(
                Store::in_memory("idle-review").unwrap(),
                &[profile],
                // Tests hold a save or a wake open, also on a busy machine.
                Some(client_with_timeout(address, Duration::from_secs(20))),
                NonZeroU32::new(32).unwrap(),
            )
            .unwrap();
            if policy.is_some() {
                state.runtime.reconcile_node().unwrap();
            }
            state
        };
        let state = if retry_support {
            // The production scheduler starts inside a Tokio runtime.
            spawn_blocking(open).await.unwrap()
        } else {
            thread::spawn(open).join().unwrap()
        };
        Self {
            state,
            control,
            profile_id,
            server,
            _directory: directory,
        }
    }

    pub(crate) async fn create(&self) -> Uuid {
        let runtime = Arc::clone(&self.state.runtime);
        let profile_id = self.profile_id.clone();
        spawn_blocking(move || {
            let CreateOutcome::Ready(sandbox, _) = runtime
                .create(
                    &CreateSandbox {
                        profile_id,
                        labels: Default::default(),
                        on_wake: None,
                    },
                    None,
                    Instant::now(),
                    Instant::now(),
                )
                .unwrap()
            else {
                panic!("expected fresh sandbox");
            };
            runtime.publish_sandbox(sandbox.id).unwrap();
            sandbox.id
        })
        .await
        .unwrap()
    }

    fn call(
        &self,
        method: &'static str,
        id: Uuid,
        suffix: &str,
    ) -> tokio::task::JoinHandle<StatusCode> {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let app = crate::v0_router(self.state.clone(), RuntimeToken::new(TOKEN).unwrap());
        let request = Request::builder()
            .method(method)
            .uri(format!("/v0/sandboxes/{id}{suffix}"))
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        tokio::spawn(async move { app.oneshot(request).await.unwrap().status() })
    }

    pub(crate) async fn claim(
        &self,
    ) -> (Uuid, pp_store::IdleSleepCandidate, pp_vmm::IdleSleepAttempt) {
        let runtime = Arc::clone(&self.state.runtime);
        spawn_blocking(move || {
            runtime
                .select_idle_sleep(Instant::now() + Duration::from_secs(3700))
                .unwrap()
                .unwrap()
        })
        .await
        .unwrap()
    }

    pub(crate) fn run(
        &self,
        (id, candidate, attempt): (Uuid, pp_store::IdleSleepCandidate, pp_vmm::IdleSleepAttempt),
    ) -> tokio::task::JoinHandle<()> {
        let runtime = Arc::clone(&self.state.runtime);
        spawn_blocking(move || runtime.run_idle_sleep(id, candidate, attempt, None))
    }

    async fn prepare(&self, id: Uuid) -> (tokio::task::JoinHandle<()>, mpsc::Sender<()>) {
        let claim = self.claim().await;
        assert_eq!(claim.0, id);
        let (entered, release) = self.control.hold(id);
        let sleep = self.run(claim);
        tokio::time::timeout(Duration::from_secs(2), entered)
            .await
            .unwrap()
            .unwrap();
        (sleep, release)
    }

    async fn cancellation(&self) {
        tokio::time::timeout(Duration::from_secs(2), self.control.cancellation.notified())
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_pause_wakes_the_vm_and_delete_waits_before_final_backup() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    fixture.run(fixture.claim().await).await.unwrap();
    assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
    assert_eq!(
        fixture.call("POST", id, "/pause").await.unwrap(),
        StatusCode::OK
    );
    assert!(!fixture.control.parked.lock().unwrap().contains_key(&id));
    assert_eq!(
        fixture.call("POST", id, "/resume").await.unwrap(),
        StatusCode::OK
    );

    let (sleep, release) = fixture.prepare(id).await;
    let delete = fixture.call("DELETE", id, "");
    fixture.cancellation().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let before_release = fixture.control.events.lock().unwrap().clone();
    release.send(()).unwrap();
    sleep.await.unwrap();
    assert!(before_release.is_empty(), "{before_release:?}");
    assert_eq!(delete.await.unwrap(), StatusCode::NO_CONTENT);
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "attempt_finished"), (id, "backup"), (id, "delete"),]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_snapshots_wait_and_scheduled_backup_retries_soon() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            schedule_seconds: NonZeroU32::new(3600),
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    let (sleep, release) = fixture.prepare(id).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || runtime.tick_backup())
        .await
        .unwrap()
        .unwrap();
    assert!(fixture.control.events.lock().unwrap().is_empty());
    let capture = fixture.call("POST", id, "/snapshots");
    fixture.cancellation().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let before_release = fixture.control.events.lock().unwrap().clone();
    release.send(()).unwrap();
    sleep.await.unwrap();
    assert!(before_release.is_empty(), "{before_release:?}");
    assert_eq!(capture.await.unwrap(), StatusCode::ACCEPTED);
    fixture.run(fixture.claim().await).await.unwrap();
    assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
    tokio::time::sleep(Duration::from_secs(2)).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || runtime.tick_backup())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "attempt_finished"), (id, "backup"), (id, "backup"),]
    );
    assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
    assert_eq!(
        fixture.call("POST", id, "/snapshots").await.unwrap(),
        StatusCode::ACCEPTED
    );
    assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sleeping_sandbox_is_not_backed_up_when_every_backup_is_off() {
    for (on_pause, on_stop) in [(false, false), (true, false), (false, true)] {
        let fixture = IdleTestRuntime::new(
            Some(backup::Policy {
                on_pause,
                on_stop,
                // Always set, whatever else is on.
                retention_days: NonZeroU16::new(7),
                ..Default::default()
            }),
            false,
        )
        .await;
        let id = fixture.create().await;
        fixture.run(fixture.claim().await).await.unwrap();
        assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || runtime.tick_backup())
            .await
            .unwrap()
            .unwrap();
        let events = fixture.control.events.lock().unwrap();
        let backups = events.iter().filter(|event| **event == (id, "backup"));
        let expected = usize::from(on_pause || on_stop);
        assert_eq!(backups.count(), expected, "{on_pause} {on_stop}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_restore_goes_before_the_next_scheduled_backup() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            schedule_seconds: NonZeroU32::new(3600),
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let events = Arc::clone(&fixture.control);
    spawn_blocking(move || {
        let events = || events.events.lock().unwrap().clone();
        runtime
            .let_restore_go_first(Duration::from_millis(500))
            .unwrap();
        runtime.tick_backup().unwrap();
        assert!(events().is_empty(), "{:?}", events());
        // The client went away, so the backups go on.
        std::thread::sleep(Duration::from_millis(600));
        runtime.tick_backup().unwrap();
        assert_eq!(events(), [(id, "backup")]);
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restores_that_keep_coming_cannot_hold_a_backup_back() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            schedule_seconds: NonZeroU32::new(3600),
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let control = Arc::clone(&fixture.control);
    spawn_blocking(move || {
        let events = || control.events.lock().unwrap().clone();
        // Every refused restore asks for the next turn.
        let wait_for = |event| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !events().contains(&(id, event)) {
                assert!(Instant::now() < deadline, "{:?}", events());
                runtime
                    .let_restore_go_first(Duration::from_secs(60))
                    .unwrap();
                runtime.tick_backup().unwrap();
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let started = Instant::now();
        // In tests, the pauses may last one second in total. A backup that finds the
        // slot taken did not have its turn, so it does not have to wait again.
        control.upload_busy.store(true, Ordering::Release);
        wait_for("upload_busy");
        assert!(started.elapsed() >= Duration::from_secs(1));
        control.upload_busy.store(false, Ordering::Release);
        wait_for("backup");
        // Now restores go first again.
        let before = events();
        runtime
            .let_restore_go_first(Duration::from_secs(60))
            .unwrap();
        runtime.tick_backup().unwrap();
        assert_eq!(events(), before);
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_guest_wakes_after_a_lost_sleep_response() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    assert_eq!(
        fixture.call("GET", id, "/files?path=/test").await.unwrap(),
        StatusCode::OK
    );
    fixture
        .control
        .fail_after_commit
        .store(true, Ordering::Release);
    fixture.run(fixture.claim().await).await.unwrap();
    assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
    assert_eq!(
        fixture.call("GET", id, "/files?path=/test").await.unwrap(),
        StatusCode::OK
    );
    assert!(!fixture.control.parked.lock().unwrap().contains_key(&id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_sleep_sends_the_command_from_create() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let fixture = IdleTestRuntime::new(None, false).await;
    let create = |key: &'static str, on_wake: serde_json::Value| {
        let app = crate::v0_router(fixture.state.clone(), RuntimeToken::new(TOKEN).unwrap());
        let mut body = serde_json::json!({ "profile_id": fixture.profile_id });
        if !on_wake.is_null() {
            body["on_wake"] = on_wake;
        }
        let request = Request::builder()
            .method("POST")
            .uri("/v0/sandboxes")
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .header("idempotency-key", key)
            .body(Body::from(body.to_string()))
            .unwrap();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            (status, body["id"].as_str().map(|id| id.parse().unwrap()))
        }
    };
    let command = serde_json::json!({"argv": ["/bin/refresh"], "wait_ms": 250});
    let (status, id) = create("same", command.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    let id: Uuid = id.unwrap();
    assert_eq!(create("same", command).await.1, Some(id));
    assert_eq!(
        create("same", serde_json::Value::Null).await.0,
        StatusCode::CONFLICT
    );
    for invalid in [
        serde_json::json!({"argv": []}),
        serde_json::json!({"argv": ["sh"], "wait_ms": 10_001}),
        serde_json::json!({"argv": ["sh"], "shell": true}),
    ] {
        assert_eq!(create("bad", invalid).await.0, StatusCode::BAD_REQUEST);
    }
    let expected = Some(pp_profile::OnWake {
        argv: vec!["/bin/refresh".into()],
        timeout_ms: 30_000,
        wait_ms: 250,
    });
    fixture.run(fixture.claim().await).await.unwrap();
    assert_eq!(
        fixture.control.on_wake.lock().unwrap().remove(&id),
        Some(expected.clone())
    );
    assert_eq!(
        fixture.call("GET", id, "/files?path=/test").await.unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        fixture.call("POST", id, "/sleep").await.unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        fixture.control.on_wake.lock().unwrap().remove(&id),
        Some(expected)
    );
    let plain = fixture.create().await;
    assert_eq!(
        fixture.call("POST", plain, "/sleep").await.unwrap(),
        StatusCode::OK
    );
    assert_eq!(
        fixture.control.on_wake.lock().unwrap().remove(&plain),
        Some(None)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_scheduler_starts_after_a_missed_support_check() {
    let fixture = IdleTestRuntime::new(None, true).await;
    let id = fixture.create().await;
    assert_eq!(
        fixture
            .state
            .runtime
            .recovery_health()
            .idle_sleep
            .unwrap()
            .status,
        pp_api::power::IdleSleepStatus::Starting
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fixture.control.parked.lock().unwrap().contains_key(&id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fixture
            .state
            .runtime
            .recovery_health()
            .idle_sleep
            .unwrap()
            .status,
        pp_api::power::IdleSleepStatus::Ready
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_create_tracks_activity_and_rechecks_a_claim() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    let token = fixture
        .state
        .runtime
        .track_idle_request(id, false)
        .expect("tracked before the first scan");
    let start = fixture.state.runtime.idle_last_activity(id);
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(token);
    assert!(fixture.state.runtime.idle_last_activity(id) > start);
    let claim = fixture.claim().await;
    let active = fixture.state.runtime.track_idle_request(id, false).unwrap();
    fixture.run(claim).await.unwrap();
    assert!(fixture.control.probes.lock().unwrap().is_empty());
    drop(active);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_already_asleep_does_not_keep_retrying() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    fixture
        .control
        .fail_after_commit
        .store(true, Ordering::Release);
    fixture.run(fixture.claim().await).await.unwrap();
    assert!(fixture.control.parked.lock().unwrap().contains_key(&id));
    fixture.run(fixture.claim().await).await.unwrap();
    let runtime = Arc::clone(&fixture.state.runtime);
    assert!(
        spawn_blocking(
            move || runtime.select_idle_sleep(Instant::now() + Duration::from_secs(7500))
        )
        .await
        .unwrap()
        .unwrap()
        .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_hosted_publish_drain_and_delete_keep_final_backup() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    assert!(fixture.state.runtime.track_idle_request(id, true).is_some());
    assert!(
        fixture
            .state
            .runtime
            .track_idle_request(id, false)
            .is_none()
    );

    let (sleep, release) = fixture.prepare(id).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || {
        runtime.hosted_drain(hosted::SetDrain {
            account_id: "acct".into(),
            host_id: "host".into(),
            mutation_id: "drain".into(),
            draining: true,
            budget: idle_request_budget(),
        })
    })
    .await
    .unwrap()
    .unwrap();
    fixture.cancellation().await;
    release.send(()).unwrap();
    sleep.await.unwrap();
    assert!(!fixture.control.parked.lock().unwrap().contains_key(&id));
    fixture.control.events.lock().unwrap().clear();
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || {
        runtime.hosted_drain(hosted::SetDrain {
            account_id: "acct".into(),
            host_id: "host".into(),
            mutation_id: "undrain".into(),
            draining: false,
            budget: idle_request_budget(),
        })
    })
    .await
    .unwrap()
    .unwrap();

    let (sleep, release) = fixture.prepare(id).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let delete = spawn_blocking(move || {
        runtime.hosted_delete(hosted::Delete {
            target,
            operation_id: "delete".into(),
            originating_key_id: "key".into(),
            budget: idle_request_budget(),
        })
    });
    fixture.cancellation().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let before_release = fixture.control.events.lock().unwrap().clone();
    release.send(()).unwrap();
    sleep.await.unwrap();
    assert!(before_release.is_empty(), "{before_release:?}");
    assert!(matches!(
        delete.await.unwrap().unwrap(),
        hosted::DeleteOutcome::Absent { .. }
    ));
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "attempt_finished"), (id, "backup"), (id, "delete"),]
    );
}

async fn create_idle_hosted(fixture: &IdleTestRuntime) -> hosted::Target {
    create_idle_hosted_attempt(fixture, "op".into()).await
}

pub(crate) async fn create_idle_hosted_attempt(
    fixture: &IdleTestRuntime,
    operation: String,
) -> hosted::Target {
    let hosted::CreateOutcome::Ready { sandbox, .. } =
        try_create_idle_hosted(fixture, operation).await
    else {
        panic!("expected hosted sandbox");
    };
    sandbox.target
}

async fn try_create_idle_hosted(
    fixture: &IdleTestRuntime,
    operation: String,
) -> hosted::CreateOutcome {
    try_create_idle_hosted_with_timeout(
        Arc::clone(&fixture.state.runtime),
        fixture.profile_id.clone(),
        operation,
        None,
    )
    .await
}

async fn create_idle_hosted_with_timeout(
    runtime: Arc<Runtime>,
    profile_id: String,
    operation: String,
    timeout_seconds: Option<u32>,
) -> hosted::Target {
    let hosted::CreateOutcome::Ready { sandbox, .. } =
        try_create_idle_hosted_with_timeout(runtime, profile_id, operation, timeout_seconds).await
    else {
        panic!("expected hosted sandbox");
    };
    sandbox.target
}

async fn try_create_idle_hosted_with_timeout(
    runtime: Arc<Runtime>,
    profile_id: String,
    operation: String,
    timeout_seconds: Option<u32>,
) -> hosted::CreateOutcome {
    try_create_idle_hosted_bound(runtime, profile_id, operation, timeout_seconds, None).await
}

pub(crate) fn idle_enrollment(profile_id: &str) -> HostedEnrollment {
    HostedEnrollment {
        account_id: "acct".into(),
        host_id: "host".into(),
        data_origin: "https://host.example".into(),
        trust_root_id: "root".into(),
        profiles: BTreeMap::from([(
            profile_id.to_owned(),
            HostedProfile {
                revision: "1".into(),
                lease: hosted::LeasePolicy {
                    default_seconds: 120,
                    maximum_seconds: 120,
                },
            },
        )]),
        retained_disk_limit_mib: NonZeroU32::MAX,
        release_finished_disks: false,
    }
}

pub(crate) async fn try_create_idle_hosted_bound(
    runtime: Arc<Runtime>,
    profile_id: String,
    operation: String,
    timeout_seconds: Option<u32>,
    binding: Option<hosted::BindingRequest>,
) -> hosted::CreateOutcome {
    spawn_blocking(move || {
        let enrollment = idle_enrollment(&profile_id);
        runtime.pin_hosted(&enrollment).unwrap();
        runtime
            .hosted_create(
                &enrollment,
                hosted::Create {
                    attempt: hosted::Attempt {
                        account_id: enrollment.account_id.clone(),
                        host_id: enrollment.host_id.clone(),
                        attempt_key: operation.clone(),
                        operation_id: operation,
                    },
                    budget: idle_request_budget(),
                    profile_id,
                    profile_revision: "1".into(),
                    metadata: BTreeMap::new(),
                    timeout_seconds,
                    binding,
                },
                None,
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_hosted_delete_rechecks_the_cutover_hold_after_waiting() {
    const HOLD: &str = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
    const CHILD: &str = "PP_IDLE_DELETE_HOLD_TEST";
    const CASE: &str =
        "node::lifecycle_tests::idle_hosted_delete_rechecks_the_cutover_hold_after_waiting";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        let report = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CASE, "--nocapture"])
            .env(CHILD, "1")
            .env(HOLD, directory.path().join("hold"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&report.stdout);
        assert!(
            report.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}{}",
            String::from_utf8_lossy(&report.stderr),
        );
        return;
    }
    let marker = PathBuf::from(std::env::var_os(HOLD).unwrap());
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    let delete = || {
        let runtime = Arc::clone(&fixture.state.runtime);
        let request = hosted::Delete {
            target: target.clone(),
            operation_id: "cutover-delete".into(),
            originating_key_id: "key".into(),
            budget: idle_request_budget(),
        };
        spawn_blocking(move || runtime.hosted_delete(request))
    };

    let (sleep, resume) = fixture.prepare(id).await;
    fs::write(&marker, b"cutover").unwrap();
    let rejected = tokio::time::timeout(Duration::from_secs(2), delete())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        rejected,
        Err(RuntimeError::Conflict(
            "retained disk cutover hold is active"
        ))
    ));
    assert!(fixture.control.cancelled.lock().unwrap().is_empty());
    assert!(fixture.control.preparing.lock().unwrap().contains(&id));

    fs::remove_file(&marker).unwrap();
    let rejected = delete();
    fixture.cancellation().await;
    fs::write(&marker, b"cutover").unwrap();
    resume.send(()).unwrap();
    sleep.await.unwrap();
    assert!(matches!(
        rejected.await.unwrap(),
        Err(RuntimeError::Conflict(
            "retained disk cutover hold is active"
        ))
    ));
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "attempt_finished")]
    );
    let assert_no_delete = || {
        let runtime = Arc::clone(&fixture.state.runtime);
        let lookup = target.clone();
        spawn_blocking(move || {
            let store = runtime.read_store().unwrap();
            assert!(store.hosted_record(&lookup).unwrap().is_some());
            let (_, deleted) = store.sandbox(id).unwrap().unwrap();
            assert!(!deleted);
            let receipt = store
                .hosted_receipt::<hosted::DeleteOutcome>(pp_store::HostedMutation {
                    account_id: &lookup.account_id,
                    host_id: &lookup.host_id,
                    purpose: "delete",
                    resource: "",
                    id: "cutover-delete",
                    fingerprint: &[0; 32],
                })
                .unwrap();
            assert!(matches!(receipt, pp_store::HostedReceipt::Missing));
        })
    };
    assert_no_delete().await.unwrap();

    // Repeat with an already-committed checkpoint. Pause the node's
    // quiescence reply until the operation hold appears.
    fs::remove_file(&marker).unwrap();
    fixture.control.events.lock().unwrap().clear();
    fixture.run(fixture.claim().await).await.unwrap();
    let parked_at = fixture.control.parked.lock().unwrap()[&id];
    let jail = fixture._directory.path().join(id.to_string()).join("jail");
    let disk = jail.join("rootfs-upper.ext4");
    let checkpoint = jail.join("sleep-memory");
    fs::write(&disk, b"writable disk contents").unwrap();
    fs::write(&checkpoint, b"saved memory contents").unwrap();

    let (waiting, finish) = IdleSleepFixture::hold_next(&fixture.control.quiescence_gate, id);
    let rejected = delete();
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    fs::write(&marker, b"cutover").unwrap();
    finish.send(()).unwrap();
    assert!(matches!(
        rejected.await.unwrap(),
        Err(RuntimeError::Conflict(
            "retained disk cutover hold is active"
        ))
    ));
    assert!(fixture.control.events.lock().unwrap().is_empty());
    assert_eq!(fixture.control.parked.lock().unwrap()[&id], parked_at);
    assert_eq!(fs::read(&disk).unwrap(), b"writable disk contents");
    assert_eq!(fs::read(&checkpoint).unwrap(), b"saved memory contents");
    assert_no_delete().await.unwrap();

    fs::remove_file(&marker).unwrap();
    assert!(matches!(
        delete().await.unwrap().unwrap(),
        hosted::DeleteOutcome::Absent { .. }
    ));
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "backup"), (id, "delete")]
    );
    assert!(!disk.exists() && !checkpoint.exists());
}

fn idle_request_budget() -> hosted::Budget {
    hosted::Budget {
        deadline_ms: crate::runtime::now_ms().unwrap() + 10_000,
        remaining_ms: 10_000,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_delete_after_api_restart_waits_for_the_node_before_backup() {
    let policy = Some(backup::Policy {
        on_stop: true,
        ..Default::default()
    });
    let directory = tempfile::tempdir().unwrap();
    let artifacts = directory.path().join("vms");
    fs::create_dir(&artifacts).unwrap();
    let control = Arc::new(IdleSleepFixture::default());
    *control.backup_policy.lock().unwrap() = policy;
    let mut vmm = TestVmm::new(artifacts);
    vmm.idle_sleep = Some(Arc::clone(&control));
    let (address, server) = serve_fixture(vmm).await;
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.start = StartMode::Cold;
    profile.sleep = Some(pp_profile::SleepPolicy {
        enabled: true,
        idle_seconds: NonZeroU32::MIN,
        allow_background: false,
        allow_connections: false,
        max_sleep_seconds: NonZeroU32::new(3600).unwrap(),
    });
    let profile_id = profile.id.clone();
    let source = directory.path().join("idle.sqlite");
    let database = source.clone();
    let open = move |database: PathBuf| {
        let state = crate::runtime_state(
            Store::open(&database, "idle-review").unwrap(),
            std::slice::from_ref(&profile),
            Some(client(address)),
            NonZeroU32::new(16).unwrap(),
        )
        .unwrap();
        state.runtime.reconcile_node().unwrap();
        state
    };
    let (first, open) = thread::spawn(move || (open(database), open))
        .join()
        .unwrap();
    let fixture = IdleTestRuntime {
        state: first,
        control,
        profile_id,
        server,
        _directory: directory,
    };
    let id = fixture.create().await;
    let (sleep, release) = fixture.prepare(id).await;

    // The live worker in the old API still owns its store lock. The second
    // runtime gets the durable catalog and has no in-memory idle attempt.
    let copy = source.with_file_name("restarted.sqlite");
    for suffix in ["", "-wal"] {
        let from = PathBuf::from(format!("{}{suffix}", source.display()));
        if from.exists() {
            fs::copy(from, format!("{}{suffix}", copy.display())).unwrap();
        }
    }
    let second = thread::spawn(move || open(copy)).join().unwrap();
    let delete = spawn_blocking(move || second.runtime.delete(id));
    wait_for_fixture_join(&fixture.control).await;
    assert!(fixture.control.events.lock().unwrap().is_empty());
    release.send(()).unwrap();
    sleep.await.unwrap();
    delete.await.unwrap().unwrap();
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "attempt_finished"), (id, "backup"), (id, "delete")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_hosted_delete_waits_for_the_request_wake_before_backup() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    fixture.run(fixture.claim().await).await.unwrap();
    let (started, release) = IdleSleepFixture::hold_next(&fixture.control.wake_gate, id);
    let runtime = Arc::clone(&fixture.state.runtime);
    let wake = spawn_blocking(move || runtime.wake_for_request(id, 1));
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    let runtime = Arc::clone(&fixture.state.runtime);
    let delete = spawn_blocking(move || {
        runtime.hosted_delete(hosted::Delete {
            target,
            operation_id: "wake-delete".into(),
            originating_key_id: "key".into(),
            budget: idle_request_budget(),
        })
    });
    wait_for_fixture_join(&fixture.control).await;
    assert!(fixture.control.events.lock().unwrap().is_empty());
    release.send(()).unwrap();
    wake.await.unwrap().unwrap();
    assert!(matches!(
        delete.await.unwrap().unwrap(),
        hosted::DeleteOutcome::Absent { .. }
    ));
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "wake_finished"), (id, "backup"), (id, "delete")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_sleep_requests_join_and_a_sandbox_in_use_stays_awake() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = create_idle_hosted(&fixture).await.sandbox_id;
    let sleep = |wait| {
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || runtime.sleep_when_settled(id, true, wait))
    };
    let long = Duration::from_secs(10);

    fixture.control.in_use.store(true, Ordering::Release);
    assert!(sleep(long).await.unwrap().unwrap().is_none());
    assert!(!fixture.control.parked.lock().unwrap().contains_key(&id));
    fixture.control.in_use.store(false, Ordering::Release);

    let (started, release) = IdleSleepFixture::hold_next(&fixture.control.explicit_sleep_gate, id);
    let first = sleep(long);
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    // One caller gives up while the save runs. Another waits for it.
    assert!(matches!(
        sleep(Duration::from_millis(300)).await.unwrap(),
        Err(RuntimeError::Driver(VmmError::SleepBusy))
    ));
    let second = sleep(long);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished());
    release.send(()).unwrap();
    let asleep = |power: Option<pp_api::power::SandboxPower>| {
        let power = power.unwrap();
        assert_eq!(power.power, pp_api::power::SleepState::Asleep);
        power.parked_at_ms
    };
    let parked = asleep(first.await.unwrap().unwrap());
    assert_eq!(asleep(second.await.unwrap().unwrap()), parked);
    assert_eq!(asleep(sleep(long).await.unwrap().unwrap()), parked);

    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || {
        let woke = runtime.wake_for_request(id, 1).unwrap();
        assert!(woke.memory_restored && !woke.cold_boot);
        assert_eq!(runtime.wake_for_request(id, 1).unwrap(), woke);
    })
    .await
    .unwrap();
    assert!(!fixture.control.parked.lock().unwrap().contains_key(&id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_of_a_busy_sandbox_says_when_to_try_again() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use tower::ServiceExt;
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    let delete = || {
        let app = crate::v0_router(fixture.state.clone(), RuntimeToken::new(TOKEN).unwrap());
        let request = Request::delete(format!("/v0/sandboxes/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        async move { app.oneshot(request).await.unwrap() }
    };
    fixture.control.delete_busy.store(true, Ordering::Release);
    for _ in 0..2 {
        let response = delete().await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "conflict");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("try the delete again"), "{message}");
    }
    fixture.control.delete_busy.store(false, Ordering::Release);
    assert_eq!(delete().await.status(), StatusCode::NO_CONTENT);
    assert_eq!(delete().await.status(), StatusCode::NO_CONTENT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_delete_cancels_explicit_sleep_before_final_backup() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    let (started, release) = IdleSleepFixture::hold_next(&fixture.control.explicit_sleep_gate, id);
    let sleep = fixture.call("POST", id, "/sleep");
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    let delete = fixture.call("DELETE", id, "");
    fixture.cancellation().await;
    assert!(fixture.control.events.lock().unwrap().is_empty());
    release.send(()).unwrap();
    assert_eq!(sleep.await.unwrap(), StatusCode::CONFLICT);
    assert_eq!(delete.await.unwrap(), StatusCode::NO_CONTENT);
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [
            (id, "explicit_sleep_finished"),
            (id, "backup"),
            (id, "delete")
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_confirmed_reboot_keeps_sleepers_and_retires_awake_sandboxes() {
    let fixture = IdleTestRuntime::new(None, false).await;
    for asleep in [true, false] {
        let target = create_idle_hosted_attempt(&fixture, format!("reboot-asleep-{asleep}")).await;
        let runtime = Arc::clone(&fixture.state.runtime);
        let retired = Arc::clone(&fixture.control);
        spawn_blocking(move || {
            let id = target.sandbox_id;
            let boot = crate::machine_boot_id().unwrap();
            if asleep {
                runtime.sleep(id, true).unwrap();
            }
            runtime
                .store()
                .unwrap()
                .confirm_placement(&target, Uuid::new_v4())
                .unwrap();
            assert!(matches!(
                runtime.wake_hosted(&target, true),
                Err(RuntimeError::Driver(VmmError::BootConfirmationRequired))
            ));
            // From here on only the signed confirmation may move it.
            runtime
                .store()
                .unwrap()
                .require_boot_confirmation(&target.account_id, &target.host_id)
                .unwrap();
            *retired.operations.lock().unwrap() = Some(Vec::new());
            let confirmed = runtime.confirm_placement(&target, boot, None);
            let operations = retired.operations.lock().unwrap().take().unwrap();
            let record = runtime
                .read_store()
                .unwrap()
                .hosted_record(&target)
                .unwrap()
                .unwrap();
            if asleep {
                confirmed.unwrap();
                assert_eq!(
                    operations,
                    ["placement_given_up", "keep_sleeping_placement"]
                );
                assert_eq!(record.sandbox.state, hosted::SandboxState::Running);
                assert_eq!(record.boot_id, Some(boot));
                runtime.confirm_placement(&target, boot, None).unwrap();
                runtime.wake_hosted(&target, true).unwrap();
            } else {
                // This driver cannot retire a placement, so nothing is confirmed.
                confirmed.unwrap_err();
                assert_eq!(
                    operations,
                    [
                        "placement_given_up",
                        "keep_sleeping_placement",
                        "supersede_placement"
                    ]
                );
                assert_ne!(record.boot_id, Some(boot));
            }
        })
        .await
        .unwrap();
    }
}

/// As if its signer was revoked after the order came in, and nobody was told yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_without_a_valid_signer_changes_nothing_unless_it_took_effect() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let target = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let control = Arc::clone(&fixture.control);
    spawn_blocking(move || {
        let revoked = pp_store::OrderSigner {
            trust_root: "root".into(),
            kid: "revoked".into(),
        };
        let revoked = Some(&revoked);
        let store = runtime.store().unwrap();
        store.confirm_placement(&target, Uuid::new_v4()).unwrap();
        drop(store);
        *control.operations.lock().unwrap() = Some(Vec::new());
        let operations = || {
            let mut operations = control.operations.lock().unwrap();
            operations.replace(Vec::new()).unwrap()
        };
        let confirmed =
            runtime.confirm_placement(&target, crate::machine_boot_id().unwrap(), revoked);
        assert!(matches!(confirmed, Err(RuntimeError::Forbidden(_))));
        // It only asked if the sandbox is still here.
        assert_eq!(operations(), ["placement_given_up"]);
        let successor = hosted::Target {
            generation: target.generation + 1,
            host_id: "elsewhere".into(),
            ..target.clone()
        };
        let release = |signer| {
            let deadline = Instant::now() + Duration::from_secs(5);
            runtime.supersede_placement(&target, &successor, None, deadline, signer)
        };
        assert!(matches!(release(revoked), Err(RuntimeError::Forbidden(_))));
        assert!(operations().is_empty());
        let fenced = || {
            let store = runtime.read_store().unwrap();
            store.placement_fenced(&target).unwrap()
        };
        assert!(!fenced());
        // This driver cannot retire a placement. Without its answer the release has not
        // taken effect, so its repeat still needs a valid signer.
        assert!(!matches!(
            release(None),
            Ok(crate::runtime::Released::To(_))
        ));
        assert!(!fenced());
        operations();
        assert!(matches!(release(revoked), Err(RuntimeError::Forbidden(_))));
        assert!(operations().is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_node_blocks_the_confirmation_instead_of_losing_a_sleeper() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let target = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let control = Arc::clone(&fixture.control);
    spawn_blocking(move || {
        let id = target.sandbox_id;
        let boot = crate::machine_boot_id().unwrap();
        let earlier = Uuid::new_v4();
        runtime.sleep(id, true).unwrap();
        runtime
            .store()
            .unwrap()
            .confirm_placement(&target, earlier)
            .unwrap();
        control.before_kept_sleepers.store(true, Ordering::Release);
        *control.operations.lock().unwrap() = Some(Vec::new());
        for _ in 0..2 {
            let error = runtime.confirm_placement(&target, boot, None).unwrap_err();
            assert!(matches!(error, RuntimeError::NodeOutdated));
            let response =
                axum::response::IntoResponse::into_response(crate::HttpError::from(error));
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(response.headers().contains_key("retry-after"));
        }
        // Nothing asked the node to stop it, and nothing was confirmed.
        assert_eq!(
            control.operations.lock().unwrap().take().unwrap(),
            [
                "placement_given_up",
                "keep_sleeping_placement",
                "placement_given_up",
                "keep_sleeping_placement"
            ]
        );
        let record = |runtime: &Runtime| {
            let store = runtime.read_store().unwrap();
            store.hosted_record(&target).unwrap().unwrap()
        };
        assert_eq!(record(&runtime).boot_id, Some(earlier));
        assert_eq!(
            record(&runtime).sandbox.state,
            hosted::SandboxState::Running
        );
        assert!(control.parked.lock().unwrap().contains_key(&id));

        // The node restarts on the new release, and the same request works.
        control.before_kept_sleepers.store(false, Ordering::Release);
        runtime.confirm_placement(&target, boot, None).unwrap();
        assert_eq!(record(&runtime).boot_id, Some(boot));
        assert_eq!(
            runtime.power(id).unwrap().power,
            pp_api::power::SleepState::Asleep
        );
        runtime.wake_hosted(&target, true).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_standalone_sandbox_starts_from_disk_only_with_consent() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    let send = |method: &'static str, suffix: &'static str, body: &'static str| {
        let app = crate::v0_router(fixture.state.clone(), RuntimeToken::new(TOKEN).unwrap());
        let request = Request::builder()
            .method(method)
            .uri(format!("/v0/sandboxes/{id}{suffix}"))
            .header("authorization", format!("Bearer {TOKEN}"))
            .header(
                "content-type",
                if method == "PUT" {
                    "application/octet-stream"
                } else {
                    "application/json"
                },
            )
            .body(Body::from(body))
            .unwrap();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    assert_eq!(send("POST", "/sleep", "").await.0, StatusCode::OK);
    // What a reboot leaves behind: a sleeper whose memory cannot be used.
    fixture.control.lost_memory.lock().unwrap().insert(id);
    for (method, suffix, body) in [
        ("POST", "/wake", "{}"),
        ("POST", "/wake", r#"{"allow_memory_loss":false}"#),
        ("POST", "/exec", r#"{"argv":["true"]}"#),
        ("GET", "/files?path=/test", ""),
        ("PUT", "/files?path=/test", "text"),
    ] {
        let (status, body) = send(method, suffix, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {suffix}: {body}");
        assert!(body.contains("allow_memory_loss"), "{body}");
    }
    let runtime = Arc::clone(&fixture.state.runtime);
    let power = move || {
        let runtime = Arc::clone(&runtime);
        spawn_blocking(move || runtime.standalone_power(id).unwrap())
    };
    let asleep = power().await.unwrap();
    assert_eq!(
        (asleep.power, asleep.boot),
        (pp_api::power::SleepState::Asleep, 1)
    );

    let (status, woke) = send("POST", "/wake", r#"{"allow_memory_loss":true}"#).await;
    assert_eq!(status, StatusCode::OK, "{woke}");
    let woke: serde_json::Value = serde_json::from_str(&woke).unwrap();
    assert_eq!(
        (&woke["memory_restored"], &woke["boot"]),
        (&false.into(), &2.into())
    );
    assert_eq!(send("GET", "/files?path=/test", "").await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_control_plane_that_sent_an_order_has_to_confirm_a_reboot() {
    let fixture = IdleTestRuntime::new(None, false).await;
    for ordered in [false, true] {
        let target = create_idle_hosted_attempt(&fixture, format!("ordered-{ordered}")).await;
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || {
            let boot = crate::machine_boot_id().unwrap();
            runtime.sleep(target.sandbox_id, true).unwrap();
            let earlier = Uuid::new_v4();
            {
                let store = runtime.store().unwrap();
                if ordered {
                    store
                        .require_boot_confirmation(&target.account_id, &target.host_id)
                        .unwrap();
                }
                store.confirm_placement(&target, earlier).unwrap();
            }
            runtime.confirm_unordered_placements().unwrap();
            let store = runtime.read_store().unwrap();
            let record = store.hosted_record(&target).unwrap().unwrap();
            assert_eq!(record.boot_id, Some(if ordered { earlier } else { boot }));
            assert_eq!(record.sandbox.state, hosted::SandboxState::Running);
            drop(store);
            // Nothing woke by itself.
            assert_eq!(
                runtime.power(target.sandbox_id).unwrap().power,
                pp_api::power::SleepState::Asleep
            );
            if ordered {
                assert!(matches!(
                    runtime.wake_hosted(&target, true),
                    Err(RuntimeError::Driver(VmmError::BootConfirmationRequired))
                ));
            } else {
                runtime.wake_hosted(&target, true).unwrap();
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_needs_no_confirmation_from_a_control_plane_without_orders() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let id = target.sandbox_id;
    spawn_blocking(move || {
        runtime
            .store()
            .unwrap()
            .confirm_placement(&target, Uuid::new_v4())
            .unwrap();
        let request = hosted::Delete {
            target,
            operation_id: "unordered-delete".into(),
            originating_key_id: "key".into(),
            budget: idle_request_budget(),
        };
        assert!(matches!(
            runtime.hosted_delete(request).unwrap(),
            hosted::DeleteOutcome::Absent { .. }
        ));
    })
    .await
    .unwrap();
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "backup"), (id, "delete")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_that_a_power_cut_interrupted_is_not_undone_by_the_reboot() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let target = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let control = Arc::clone(&fixture.control);
    spawn_blocking(move || {
        let id = target.sandbox_id;
        let earlier = Uuid::new_v4();
        runtime.sleep(id, true).unwrap();
        runtime
            .store()
            .unwrap()
            .confirm_placement(&target, earlier)
            .unwrap();
        let delete = || {
            runtime.hosted_delete(hosted::Delete {
                target: target.clone(),
                operation_id: "interrupted".into(),
                originating_key_id: "key".into(),
                budget: idle_request_budget(),
            })
        };
        // The node still has the sandbox when the power goes.
        control.delete_busy.store(true, Ordering::Release);
        delete().unwrap_err();
        control.delete_busy.store(false, Ordering::Release);
        assert!(control.parked.lock().unwrap().contains_key(&id));

        for _ in 0..2 {
            runtime.confirm_unordered_placements().unwrap();
            let store = runtime.read_store().unwrap();
            let record = store.hosted_record(&target).unwrap().unwrap();
            assert_eq!(record.boot_id, Some(earlier));
            drop(store);
            runtime.wake_hosted(&target, true).unwrap_err();
        }
        assert!(control.parked.lock().unwrap().contains_key(&id));
        assert!(matches!(
            delete().unwrap(),
            hosted::DeleteOutcome::Absent { .. }
        ));
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_sleeper_frees_its_slot_and_is_counted_once() {
    let fixture = IdleTestRuntime::with_profile_limit(
        None,
        false,
        FixtureSleepSupport::Enabled,
        Some(NonZeroU32::MIN),
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let kept = target.clone();
    spawn_blocking(move || {
        runtime.sleep(kept.sandbox_id, true).unwrap();
        let store = runtime.store().unwrap();
        store.confirm_placement(&kept, Uuid::new_v4()).unwrap();
        drop(store);
        let counts = || {
            let power = runtime.power_capacity().unwrap();
            (power.active, power.asleep)
        };
        assert_eq!(counts(), (0, 1));
        let boot = crate::machine_boot_id().unwrap();
        runtime.confirm_placement(&kept, boot, None).unwrap();
        runtime.confirm_placement(&kept, boot, None).unwrap();
        assert_eq!(counts(), (0, 1));
    })
    .await
    .unwrap();
    // The type allows one running sandbox. The sleeper does not use that place.
    let next = create_idle_hosted_attempt(&fixture, "next".into()).await;
    assert_ne!(next.sandbox_id, target.sandbox_id);
    assert!(matches!(
        try_create_idle_hosted(&fixture, "over".into()).await,
        hosted::CreateOutcome::Rejected {
            reason: hosted::RejectionReason::Capacity,
            ..
        }
    ));
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || {
        let power = runtime.power_capacity().unwrap();
        assert_eq!((power.active, power.asleep), (1, 1));
        runtime.wake_hosted(&target, true).unwrap();
        let power = runtime.power_capacity().unwrap();
        assert_eq!((power.active, power.asleep), (2, 0));
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_delete_preserves_a_final_capture_owed_on_an_unconfirmed_boot() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let id = target.sandbox_id;
    spawn_blocking(move || {
        runtime
            .store()
            .unwrap()
            .confirm_placement(&target, Uuid::new_v4())
            .unwrap();
        let request = hosted::Delete {
            target: target.clone(),
            operation_id: "boot-delete".into(),
            originating_key_id: "key".into(),
            budget: idle_request_budget(),
        };
        runtime
            .store()
            .unwrap()
            .require_boot_confirmation(&target.account_id, &target.host_id)
            .unwrap();
        assert!(matches!(
            runtime.hosted_delete(request.clone()),
            Err(RuntimeError::Driver(VmmError::BootConfirmationRequired))
        ));
        assert!(
            runtime
                .read_store()
                .unwrap()
                .hosted_record(&target)
                .unwrap()
                .is_some()
        );
        runtime
            .store()
            .unwrap()
            .confirm_placement(&target, crate::machine_boot_id().unwrap())
            .unwrap();
        assert!(matches!(
            runtime.hosted_delete(request).unwrap(),
            hosted::DeleteOutcome::Absent { .. }
        ));
    })
    .await
    .unwrap();
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "backup"), (id, "delete")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_delete_reaches_node_when_final_backup_stays_busy_until_deadline() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    let delete = |budget| {
        let runtime = Arc::clone(&fixture.state.runtime);
        let target = target.clone();
        spawn_blocking(move || {
            runtime.hosted_delete(hosted::Delete {
                target,
                operation_id: "busy-delete".into(),
                originating_key_id: "key".into(),
                budget,
            })
        })
    };
    fixture
        .control
        .busy_backups
        .store(usize::MAX, Ordering::Release);
    fixture.control.delete_busy.store(true, Ordering::Release);
    let result = delete(hosted::Budget {
        deadline_ms: crate::runtime::now_ms().unwrap() + 250,
        remaining_ms: 250,
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(RuntimeError::Backup(BackupError::Busy))
    ));
    let events = fixture.control.events.lock().unwrap().clone();
    assert!(events.len() > 1);
    assert_eq!(events.last(), Some(&(id, "delete_refused")));
    assert!(
        events[..events.len() - 1]
            .iter()
            .all(|event| *event == (id, "backup_busy"))
    );
    assert!(fixture._directory.path().join(id.to_string()).is_dir());
    fixture.control.delete_busy.store(false, Ordering::Release);
    fixture.control.busy_backups.store(2, Ordering::Release);
    fixture.control.events.lock().unwrap().clear();
    assert!(matches!(
        delete(idle_request_budget()).await.unwrap().unwrap(),
        hosted::DeleteOutcome::Absent { .. }
    ));
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [
            (id, "backup_busy"),
            (id, "backup_busy"),
            (id, "backup"),
            (id, "delete")
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_pause_and_snapshot_wait_for_parked_backup_and_wake_slots() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            retention_days: NonZeroU16::new(7),
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    for action in ["/snapshots", "/pause"] {
        let (started, release) = fixture.control.hold_backup();
        let sleep = fixture.run(fixture.claim().await);
        tokio::time::timeout(Duration::from_secs(2), started)
            .await
            .unwrap()
            .unwrap();
        if action == "/pause" {
            fixture.control.busy_wakes.store(2, Ordering::Release);
        }
        let operation = fixture.call("POST", id, action);
        tokio::time::sleep(Duration::from_millis(75)).await;
        let waited = !operation.is_finished();
        release.send(()).unwrap();
        sleep.await.unwrap();
        let status = operation.await.unwrap();
        assert!(waited, "{action} returned before the backup with {status}");
        if action == "/snapshots" {
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(
                fixture.call("GET", id, "/files?path=/test").await.unwrap(),
                StatusCode::OK
            );
        } else {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(fixture.control.busy_wakes.load(Ordering::Acquire), 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_teardown_fence_cancels_capture() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    let (sleep, release) = fixture.prepare(id).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || {
        runtime.acquire_teardown_fence(pp_api::TeardownFenceAcquire {
            operation_id: "idle-teardown".into(),
            lease_ms: 30_000,
        })
    })
    .await
    .unwrap()
    .unwrap();
    fixture.cancellation().await;
    release.send(()).unwrap();
    sleep.await.unwrap();
    assert!(!fixture.control.parked.lock().unwrap().contains_key(&id));
    assert!(fixture.control.cancelled.lock().unwrap().contains_key(&id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_hosted_lease_expiry_waits_for_final_backup() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    let (sleep, release) = fixture.prepare(id).await;
    fixture.control.retired.lock().unwrap().insert(id);
    let runtime = Arc::clone(&fixture.state.runtime);
    let reconcile = spawn_blocking(move || runtime.reconcile_node());
    wait_for_fixture_join(&fixture.control).await;
    assert!(fixture.control.events.lock().unwrap().is_empty());
    release.send(()).unwrap();
    sleep.await.unwrap();
    assert!(reconcile.await.unwrap().unwrap().is_none());
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "attempt_finished"), (id, "backup")]
    );
    let store = fixture.state.runtime.read_store().unwrap();
    let record = store.hosted_record(&target).unwrap().unwrap();
    assert_eq!(record.sandbox.state, hosted::SandboxState::Expired);
}

async fn wait_for_fixture_join(control: &IdleSleepFixture) {
    tokio::time::timeout(Duration::from_secs(2), control.waiter.notified())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_delete_allows_a_slow_final_capture_and_keeps_an_unconfirmed_disk() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    fixture
        .control
        .unconfirmed_backup
        .store(true, Ordering::Release);
    assert_eq!(
        fixture.call("DELETE", id, "").await.unwrap(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "backup_unconfirmed")]
    );

    let (started, release) = fixture.control.hold_backup();
    let delete = fixture.call("DELETE", id, "");
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    let returned = delete.is_finished();
    release.send(()).unwrap();
    assert_eq!(delete.await.unwrap(), StatusCode::NO_CONTENT);
    assert!(
        !returned,
        "delete returned while the final capture was still running"
    );
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "backup_unconfirmed"), (id, "backup"), (id, "delete"),]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_delete_does_not_wait_for_an_unrelated_upload() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let id = fixture.create().await;
    fixture.control.upload_busy.store(true, Ordering::Release);
    let status = tokio::time::timeout(Duration::from_secs(2), fixture.call("DELETE", id, ""))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "upload_busy"), (id, "delete")]
    );
    assert_eq!(
        fixture.control.reported_upload_busy.load(Ordering::Acquire),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_twenty_expired_leases_do_not_wait_for_an_unrelated_upload() {
    let fixture = IdleTestRuntime::new(
        Some(backup::Policy {
            on_stop: true,
            hosted: true,
            ..Default::default()
        }),
        false,
    )
    .await;
    let mut targets = Vec::new();
    for n in 0..20 {
        targets.push(create_idle_hosted_attempt(&fixture, format!("op-{n}")).await);
    }
    fixture
        .control
        .retired
        .lock()
        .unwrap()
        .extend(targets.iter().map(|target| target.sandbox_id));
    fixture.control.upload_busy.store(true, Ordering::Release);
    let runtime = Arc::clone(&fixture.state.runtime);
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        spawn_blocking(move || runtime.reconcile_node()),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(result, None);
    {
        let store = fixture.state.runtime.read_store().unwrap();
        for target in &targets {
            assert_eq!(
                store.hosted_record(target).unwrap().unwrap().sandbox.state,
                hosted::SandboxState::Expired
            );
            assert_eq!(
                store.hosted_disk(target).unwrap(),
                pp_store::HostedDisk::Capture(None)
            );
        }
    }
    let mut events = fixture.control.events.lock().unwrap().clone();
    events.sort_unstable();
    let mut expected: Vec<_> = targets
        .iter()
        .map(|target| (target.sandbox_id, "upload_busy"))
        .collect();
    expected.sort_unstable();
    assert_eq!(events, expected);

    fixture.control.upload_busy.store(false, Ordering::Release);
    let runtime = Arc::clone(&fixture.state.runtime);
    assert_eq!(
        spawn_blocking(move || runtime.release_finished_hosted_disks())
            .await
            .unwrap()
            .unwrap(),
        0
    );
    let store = fixture.state.runtime.read_store().unwrap();
    for target in targets {
        assert!(matches!(
            store.hosted_disk(&target).unwrap(),
            pp_store::HostedDisk::Capture(Some(_))
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standalone_wakes_at_once_both_succeed_and_a_busy_node_is_asked_again() {
    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    let wake = || {
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || runtime.wake(id, false, false))
    };
    let sleep = || async {
        assert_eq!(
            fixture.call("POST", id, "/sleep").await.unwrap(),
            StatusCode::OK
        );
    };
    sleep().await;
    let (started, release) = IdleSleepFixture::hold_next(&fixture.control.wake_gate, id);
    let first = wake();
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    let second = wake();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!first.is_finished() && !second.is_finished());
    release.send(()).unwrap();
    for woke in [first.await.unwrap(), second.await.unwrap()] {
        assert_eq!(woke.unwrap().boot, 1);
    }

    // Other wakes take the slots of the node for a moment.
    sleep().await;
    fixture.control.busy_wakes.store(3, Ordering::Release);
    assert!(wake().await.unwrap().unwrap().memory_restored);
    // They keep them, so the caller hears about it.
    sleep().await;
    fixture
        .control
        .busy_wakes
        .store(1_000_000, Ordering::Release);
    let started = Instant::now();
    assert!(matches!(
        wake().await.unwrap(),
        Err(RuntimeError::Driver(VmmError::SleepBusy))
    ));
    assert!(started.elapsed() >= Duration::from_secs(2));
    fixture.control.busy_wakes.store(0, Ordering::Release);
    assert!(wake().await.unwrap().unwrap().memory_restored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_sleep_requires_an_acknowledgement_and_maps_disk_capacity() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    let fixture = IdleTestRuntime::new(None, false).await;
    let id = fixture.create().await;
    let app = crate::v0_router(fixture.state.clone(), RuntimeToken::new(TOKEN).unwrap());
    for (reply, expected) in [
        // Too many other sandboxes are waiting to be saved.
        (NodeReply::SleepStorageBusy, StatusCode::SERVICE_UNAVAILABLE),
        (
            NodeReply::HostCapacity {
                resource: Some("disk".into()),
                limit: 1024,
                current: 1024,
            },
            StatusCode::CONFLICT,
        ),
        (
            NodeReply::SleepSupported(true),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        *fixture.control.sleep_reply.lock().unwrap() = Some(reply);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v0/sandboxes/{id}/sleep"))
                    .header("authorization", format!("Bearer {TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::CONFLICT {
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["code"], "capacity_exceeded");
            assert_eq!(body["error"]["details"]["scope"], "host");
            assert_eq!(body["error"]["details"]["resource"], "disk");
        }
        let runtime = Arc::clone(&fixture.state.runtime);
        let power = spawn_blocking(move || runtime.power(id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(power.power, pp_api::power::SleepState::Awake);
    }
    assert_eq!(
        fixture.call("POST", id, "/sleep").await.unwrap(),
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sleep_disabled_and_legacy_nodes_follow_main_lifecycle_calls() {
    for support in [FixtureSleepSupport::Disabled, FixtureSleepSupport::Legacy] {
        let fixture = IdleTestRuntime::with_support(
            Some(backup::Policy {
                on_stop: true,
                ..Default::default()
            }),
            false,
            support,
        )
        .await;
        let id = fixture.create().await;
        *fixture.control.operations.lock().unwrap() = Some(Vec::new());
        for (method, path, status) in [
            ("POST", "/pause", StatusCode::OK),
            ("POST", "/snapshots", StatusCode::ACCEPTED),
            ("POST", "/resume", StatusCode::OK),
            ("DELETE", "", StatusCode::NO_CONTENT),
        ] {
            assert_eq!(
                fixture.call(method, id, path).await.unwrap(),
                status,
                "{path}"
            );
        }
        let mut calls = fixture.control.operations.lock().unwrap().take().unwrap();
        // Snapshot capability negotiation may already be cached by create on main.
        calls.retain(|operation| operation != "sleep_supported");
        assert_eq!(
            calls,
            [
                "set_paused",
                "backup/capture",
                "set_paused",
                "backup/capture",
                "delete"
            ]
        );

        for (expired, state) in [
            (true, hosted::SandboxState::Expired),
            (false, hosted::SandboxState::Stopped),
        ] {
            let fixture = IdleTestRuntime::with_support(
                Some(backup::Policy {
                    on_stop: true,
                    hosted: true,
                    ..Default::default()
                }),
                false,
                support,
            )
            .await;
            let target = create_idle_hosted(&fixture).await;
            fixture
                .control
                .retired
                .lock()
                .unwrap()
                .insert(target.sandbox_id);
            fixture.control.stopped.store(!expired, Ordering::Release);
            *fixture.control.operations.lock().unwrap() = Some(Vec::new());
            let runtime = Arc::clone(&fixture.state.runtime);
            spawn_blocking(move || runtime.reconcile_node())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                fixture.control.operations.lock().unwrap().take().unwrap(),
                ["inventory", "hosted_lease_status", "backup/capture",]
            );
            assert_eq!(
                fixture
                    .state
                    .runtime
                    .read_store()
                    .unwrap()
                    .hosted_record(&target)
                    .unwrap()
                    .unwrap()
                    .sandbox
                    .state,
                state
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_node_checks_each_type_resource_against_empty_host_capacity() {
    use crate::runtime::sandbox_types::TypeError;

    const MIB: u64 = 1024 * 1024;
    let artifacts = tempfile::tempdir().unwrap();
    let image = artifacts.path().join("image.ext4");
    fs::write(&image, b"configured image").unwrap();
    let mut profiles = pp_profile::built_in_profiles().unwrap();
    let mut good = profiles.remove(0);
    good.guest.image_ref = image.to_str().unwrap().into();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.type_capacity = Some(hosted::Resources {
        slots: 1,
        cpu_millis: 1000,
        memory_bytes: 2048 * MIB,
        disk_bytes: (4096 + pp_profile::HOSTED_DISK_OVERHEAD_MIB) * MIB,
    });
    let (address, server) = serve_fixture(fixture).await;
    tokio::task::block_in_place(|| {
        let runtime = Runtime::new(
            Store::in_memory("capacity").unwrap(),
            std::slice::from_ref(&good),
            Some(client(address)),
            NonZeroU32::new(4).unwrap(),
        )
        .unwrap();
        runtime.check_hosted_type_profile(&good, false).unwrap();

        let mut cpu = good.clone();
        cpu.resources.vcpu = 2.try_into().unwrap();
        let mut memory = good.clone();
        memory.resources.memory_mb = 2048.try_into().unwrap();
        let mut disk = good.clone();
        disk.resources.disk_mb = 5120.try_into().unwrap();
        for (profile, resource) in [(cpu, "vcpu"), (memory, "memory_mb"), (disk, "disk_mb")] {
            let result = runtime.check_hosted_type_profile(&profile, false);
            assert!(
                matches!(result, Err(RuntimeError::SandboxType(TypeError::TooLarge {
                resource: reported, ..
            })) if reported == resource),
                "{result:?}"
            );
        }
    });
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_before_the_image_is_checked_can_be_sent_again() {
    let artifacts = tempfile::tempdir().unwrap();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.allow_hosted_leases = true;
    fixture.type_capacity = Some(hosted::Resources {
        slots: 4,
        cpu_millis: 4000,
        memory_bytes: 1 << 40,
        disk_bytes: 1 << 40,
    });
    let unchecked = Arc::clone(&fixture.image_unchecked);
    unchecked.store(true, Ordering::Release);
    let damaged = Arc::clone(&fixture.image_damaged);
    let starts = Arc::clone(&fixture.starts);
    let (address, server) = serve_fixture(fixture).await;
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.start = StartMode::Cold;
    spawn_blocking(move || {
        let enrollment = idle_enrollment(&profile.id);
        let runtime = Runtime::new(
            Store::in_memory("image-check").unwrap(),
            std::slice::from_ref(&profile),
            Some(client(address)),
            NonZeroU32::new(4).unwrap(),
        )
        .unwrap();
        runtime.pin_hosted(&enrollment).unwrap();
        let attempt = hosted::Attempt {
            account_id: "acct".into(),
            host_id: "host".into(),
            operation_id: "op".into(),
            attempt_key: "key".into(),
        };
        let create = |seconds| {
            let request = hosted::Create {
                attempt: attempt.clone(),
                budget: idle_request_budget(),
                profile_id: profile.id.clone(),
                profile_revision: "1".into(),
                metadata: BTreeMap::new(),
                timeout_seconds: None,
                binding: None,
            };
            let deadline = Instant::now() + Duration::from_secs(seconds);
            runtime.hosted_create(&enrollment, request, None, deadline)
        };
        let slots = || {
            let report = runtime
                .hosted_capacity(&enrollment, &profile.id, false)
                .unwrap();
            report.unwrap().capacity.headroom.slots
        };
        let image = || runtime.hosted_image_check(&profile.id).unwrap().unwrap();
        assert_eq!((slots(), image()), (0, hosted::ImageCheck::Checking));
        let error = create(1).unwrap_err();
        assert!(matches!(error, RuntimeError::ImageUnchecked), "{error:?}");
        let answer = crate::HttpError::from(error).api_error();
        assert_eq!(answer.code, pp_api::ErrorCode::LifecycleBusy);
        // Nothing is left of it: no failed attempt and no used place.
        assert!(matches!(
            runtime
                .read_store()
                .unwrap()
                .hosted_attempt(&attempt)
                .unwrap(),
            hosted::CreateOutcome::Unknown { .. }
        ));
        unchecked.store(false, Ordering::Release);
        assert_eq!((slots(), image()), (4, hosted::ImageCheck::Ready));
        assert!(matches!(
            create(10).unwrap(),
            hosted::CreateOutcome::Ready { .. }
        ));

        // A check that ends in time costs the caller nothing but the wait.
        unchecked.store(true, Ordering::Release);
        let ends = Arc::clone(&unchecked);
        let check = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            ends.store(false, Ordering::Release);
        });
        let other = |key: &str, snapshot| {
            let request = hosted::Create {
                attempt: hosted::Attempt {
                    attempt_key: key.into(),
                    operation_id: key.into(),
                    ..attempt.clone()
                },
                budget: idle_request_budget(),
                profile_id: profile.id.clone(),
                profile_revision: "1".into(),
                metadata: BTreeMap::new(),
                timeout_seconds: None,
                binding: None,
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            runtime.hosted_create(&enrollment, request, snapshot, deadline)
        };
        assert!(matches!(
            other("second", None).unwrap(),
            hosted::CreateOutcome::Ready { .. }
        ));
        check.join().unwrap();

        // A failed check is final for a create, and nothing starts.
        damaged.store(true, Ordering::Release);
        assert_eq!((slots(), image()), (0, hosted::ImageCheck::Failed));
        let before = starts.load(Ordering::Relaxed);
        for _ in 0..2 {
            let outcome = other("third", None).unwrap();
            assert!(
                matches!(&outcome, hosted::CreateOutcome::Failed { reason, released_at: Some(_), .. }
                    if reason == "image_unusable"),
                "{outcome:?}"
            );
        }
        let restored = other(
            "restore",
            Some(crate::runtime::backup::SnapshotSource {
                sandbox_id: Uuid::new_v4(),
                snapshot_id: Uuid::new_v4(),
                profile_revision: None,
            }),
        )
        .unwrap();
        assert!(
            matches!(&restored, hosted::CreateOutcome::Failed { reason, released_at: Some(_), .. }
                if reason == "image_unusable"),
            "{restored:?}"
        );
        assert_eq!(starts.load(Ordering::Relaxed), before);
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_restore_reports_an_expired_registration_as_a_deadline() {
    let artifacts = tempfile::tempdir().unwrap();
    let (address, server) = serve_fixture(TestVmm::new(artifacts.path().to_owned())).await;
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    spawn_blocking(move || {
        let enrollment = idle_enrollment(&profile.id);
        let mut node = client(address);
        *node.first_create_window.get_mut().unwrap() = Some(Duration::ZERO);
        let runtime = Runtime::new(
            Store::in_memory("restore-registration").unwrap(),
            std::slice::from_ref(&profile),
            Some(node),
            NonZeroU32::new(4).unwrap(),
        )
        .unwrap();
        runtime.pin_hosted(&enrollment).unwrap();

        let restore = |key: &str| {
            let request = hosted::Create {
                attempt: hosted::Attempt {
                    account_id: "acct".into(),
                    host_id: "host".into(),
                    operation_id: key.into(),
                    attempt_key: key.into(),
                },
                budget: idle_request_budget(),
                profile_id: profile.id.clone(),
                profile_revision: "1".into(),
                metadata: BTreeMap::new(),
                timeout_seconds: None,
                binding: None,
            };
            let snapshot = crate::runtime::backup::SnapshotSource {
                sandbox_id: Uuid::new_v4(),
                snapshot_id: Uuid::new_v4(),
                profile_revision: None,
            };
            let deadline = Instant::now() + Duration::from_secs(30);
            let outcome = runtime
                .hosted_create(&enrollment, request, Some(snapshot), deadline)
                .unwrap();
            assert!(Instant::now() < deadline);
            outcome
        };

        let expired = restore("expired");
        assert!(
            matches!(&expired, hosted::CreateOutcome::Failed { reason, released_at: Some(_), .. }
                if reason == "deadline_exceeded"),
            "{expired:?}"
        );
        let registered = restore("registered");
        assert!(
            matches!(&registered, hosted::CreateOutcome::Failed { reason, .. }
                if reason == "backups_disabled"),
            "{registered:?}"
        );
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_or_a_move_before_the_image_is_checked_can_be_sent_again() {
    let artifacts = tempfile::tempdir().unwrap();
    let steps = Arc::<Mutex<Vec<&'static str>>>::default();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.placement_steps = Some(Arc::clone(&steps));
    let unchecked = Arc::clone(&fixture.image_unchecked);
    unchecked.store(true, Ordering::Release);
    let damaged = Arc::clone(&fixture.image_damaged);
    let (address, server) = serve_fixture(fixture).await;
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    spawn_blocking(move || {
        let node = client(address);
        let restore = |seconds| {
            node.call(NodeRequest::RestoreDisk {
                id: Uuid::new_v4(),
                snapshot: Uuid::new_v4(),
                hosted: None,
                lease: Some((60, 60)),
                profile: Box::new(profile.clone()),
                register_by_us: node.create_deadline_us(),
                expires_at_us: node.bounded_restore_deadline_us(Duration::from_secs(seconds)),
            })
        };
        let id = Uuid::new_v4();
        let place = |seconds| {
            node.call(NodeRequest::StartPlacement {
                id,
                order: Uuid::new_v4(),
                source: PlacementSource::RetainedDisk,
                lease: pp_vmm::PlacementLease {
                    generation: 2,
                    boot_id: Uuid::nil(),
                    lease: pp_vmm::VmLease {
                        revision: 1,
                        expires_at_ms: u64::MAX,
                    },
                    maximum_expires_at_ms: u64::MAX,
                },
                profile: Box::new(profile.clone()),
                register_by_us: node.create_deadline_us(),
                expires_at_us: node.bounded_restore_deadline_us(Duration::from_secs(seconds)),
            })
        };
        assert!(matches!(restore(1), Ok(NodeReply::ImageUnchecked)));
        // The generation is given back, and the API reports the order as pending.
        assert!(matches!(place(1), Ok(NodeReply::PlacementWaits { reason }) if reason.contains("image")));
        assert_eq!(*steps.lock().unwrap(), ["prepare", "retry"]);

        unchecked.store(false, Ordering::Release);
        damaged.store(true, Ordering::Release);
        steps.lock().unwrap().clear();
        assert!(matches!(restore(10), Ok(NodeReply::ImageUnusable)));
        assert!(matches!(place(10), Ok(NodeReply::PlacementStopped { reason: Some(reason), .. }) if reason == "image_unusable"));
        assert_eq!(*steps.lock().unwrap(), ["prepare", "failed"]);
        damaged.store(false, Ordering::Release);
        assert!(matches!(
            restore(10),
            Ok(NodeReply::Backup(backup::Reply::Error(
                BackupError::Disabled
            )))
        ));
        steps.lock().unwrap().clear();
        assert!(matches!(place(10), Ok(NodeReply::HostedReady { .. })));
        assert_eq!(
            *steps.lock().unwrap(),
            ["prepare", "stage", "boot", "ready"]
        );
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn a_release_is_refused_while_a_wake_or_a_command_holds_the_sandbox() {
    let artifacts = tempfile::tempdir().unwrap();
    let mut vmm = TestVmm::new(artifacts.path().to_owned());
    let id = Uuid::new_v4();
    let lock_for_release = |vmm: &TestVmm, lock| super::lock_for_release(vmm, id, 1, lock);
    let lock = Arc::new(tokio::sync::RwLock::new(()));
    let wake = Arc::clone(&lock).try_read_owned().unwrap();
    assert!(matches!(
        lock_for_release(&vmm, Arc::clone(&lock)),
        Err(VmmError::PlacementAwake)
    ));
    // An earlier release went through, but its answer got lost. The late wake or command
    // does not mean that the sandbox runs.
    vmm.given_up = Some(pp_vmm::GivenUp::default());
    assert!(matches!(
        lock_for_release(&vmm, Arc::clone(&lock)),
        Err(VmmError::SleepBusy)
    ));
    vmm.given_up = None;
    drop(wake);
    // A release that goes on after its caller stopped waiting has no known result yet.
    let release = lock_for_release(&vmm, Arc::clone(&lock)).unwrap();
    assert!(matches!(
        lock_for_release(&vmm, Arc::clone(&lock)),
        Err(VmmError::SleepBusy)
    ));
    assert!(Arc::clone(&lock).try_read_owned().is_err());
    drop(release);
    lock_for_release(&vmm, lock).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_that_arrives_after_its_deadline_does_nothing() {
    let artifacts = tempfile::tempdir().unwrap();
    let steps = Arc::<Mutex<Vec<&'static str>>>::default();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.placement_steps = Some(Arc::clone(&steps));
    let (address, server) = serve_fixture(fixture).await;
    spawn_blocking(move || {
        let node = client(address);
        let release = |deadline_us| {
            node.call(NodeRequest::SupersedePlacement {
                id: Uuid::new_v4(),
                generation: 1,
                deadline_us,
                release: None,
            })
        };
        let now = pp_vmm::create_clock_us();
        assert!(matches!(release(now), Err(VmmError::SleepBusy)));
        assert!(steps.lock().unwrap().is_empty());
        assert!(matches!(
            release(now + 30_000_000),
            Ok(NodeReply::PlacementRetired {
                stopped_current: true,
                ..
            })
        ));
        assert_eq!(*steps.lock().unwrap(), ["retire"]);
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawn_order_ends_its_start_for_good() {
    let artifacts = tempfile::tempdir().unwrap();
    let steps = Arc::<Mutex<Vec<&'static str>>>::default();
    let mut fixture = TestVmm::new(artifacts.path().to_owned());
    fixture.placement_steps = Some(Arc::clone(&steps));
    // The start waits for it.
    fixture.image_unchecked.store(true, Ordering::Release);
    let (address, server) = serve_fixture(fixture).await;
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    spawn_blocking(move || {
        let node = client(address);
        let register_by_us = node.create_deadline_us();
        let place = |id, order| {
            node.call(NodeRequest::StartPlacement {
                id,
                order,
                source: PlacementSource::RetainedDisk,
                lease: pp_vmm::PlacementLease {
                    generation: 2,
                    boot_id: Uuid::nil(),
                    lease: pp_vmm::VmLease {
                        revision: 1,
                        expires_at_ms: u64::MAX,
                    },
                    maximum_expires_at_ms: u64::MAX,
                },
                profile: Box::new(profile.clone()),
                register_by_us,
                expires_at_us: node.bounded_restore_deadline_us(Duration::from_secs(60)),
            })
        };
        let withdraw = |id, order| {
            let reply = node.call(NodeRequest::WithdrawStart {
                id,
                order,
                register_by_us,
            });
            assert!(matches!(reply, Ok(NodeReply::Ok)));
        };
        let (id, order) = (Uuid::new_v4(), Uuid::new_v4());
        std::thread::scope(|scope| {
            let start = scope.spawn(|| place(id, order));
            let deadline = Instant::now() + Duration::from_secs(5);
            while steps.lock().unwrap().is_empty() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            // An order of somebody else for the same sandbox does not touch it.
            withdraw(id, Uuid::new_v4());
            std::thread::sleep(Duration::from_millis(300));
            assert!(!start.is_finished());
            withdraw(id, order);
            let reply = start.join().unwrap();
            assert!(
                matches!(reply, Ok(NodeReply::PlacementStopped { reason: Some(reason), .. })
                if reason == "order_withdrawn")
            );
        });
        assert_eq!(*steps.lock().unwrap(), ["prepare", "failed"]);

        // It overtook the start.
        steps.lock().unwrap().clear();
        let (id, order) = (Uuid::new_v4(), Uuid::new_v4());
        withdraw(id, order);
        assert!(place(id, order).is_err());
        assert!(steps.lock().unwrap().is_empty());
    })
    .await
    .unwrap();
    server.abort();
}

#[test]
fn a_withdrawal_holds_for_as_long_as_its_start_can_arrive() {
    let claims = Arc::new(Mutex::new(CreateClaims::default()));
    let (withdrawn, other) = (Uuid::new_v4(), Uuid::new_v4());
    let now = create_clock_us();
    let by = now + REQUEST_WINDOW_US;
    {
        let mut claims = claims.lock().unwrap();
        claims.withdrawn.insert(withdrawn, by);
        claims.prune(by - 1);
        assert!(claims.withdrawn.contains_key(&withdrawn));
    }
    let register = |order, register_by_us| {
        let order = Some((order, register_by_us));
        ClaimGuard::register(
            &claims,
            Uuid::new_v4(),
            order,
            now + 60_000_000,
            REQUEST_WINDOW_US,
        )
    };
    assert!(register(withdrawn, by).is_err());
    assert!(register(other, by).is_ok());
    // One that comes too late does not need the withdrawal any more.
    assert!(register(other, now).is_err());
    let mut claims = claims.lock().unwrap();
    claims.prune_after_us = 0;
    claims.prune(by);
    assert!(claims.withdrawn.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parked_sandboxes_free_type_slots_across_revisions() {
    use sha2::{Digest, Sha256};

    let fixture = IdleTestRuntime::new(None, false).await;
    let baseline = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let control = Arc::clone(&fixture.control);
    spawn_blocking(move || {
        assert_eq!(runtime.sleep(baseline.sandbox_id, true).unwrap().power, pp_api::power::SleepState::Asleep);
        let enrolled: HostedEnrollment = serde_json::from_value(serde_json::json!({
            "account_id":"acct","host_id":"host","data_origin":"https://host.example","trust_root_id":"root",
            "profiles":{"agent":{"revision":"1","lease":{"default_seconds":120,"maximum_seconds":120}}}
        })).unwrap();
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
        )).unwrap();
        let install = |type_id: &str, version: u64, lease: u64| {
            let mut spec = fixtures["presets"]["agent"]["spec"].clone();
            spec["max_per_server"] = serde_json::json!(1);
            spec["lease"]["default_seconds"] = serde_json::json!(lease);
            let revision = format!("sha256-{:x}", Sha256::digest(spec.to_string()));
            let body = serde_json::json!({
                "account_id":"acct","host_id":"host","type_id":type_id,"version":version,
                "revision":revision,"spec":spec,"active":true,"retain_only":false
            });
            runtime.put_hosted_type(&enrolled, serde_json::from_value(body).unwrap(),
                |_, _| panic!("a blocked type needs no approval")).unwrap();
            revision
        };
        let create = |type_id: &str, revision: &str, key: &str| {
            runtime.hosted_create(&enrolled, hosted::Create {
                attempt: hosted::Attempt { account_id: "acct".into(), host_id: "host".into(),
                    attempt_key: key.into(), operation_id: key.into() },
                budget: idle_request_budget(), profile_id: type_id.into(),
                profile_revision: revision.into(), metadata: Default::default(),
                timeout_seconds: None, binding: None,
            }, None, Instant::now() + Duration::from_secs(10)).unwrap()
        };
        let agent = install("agent", 2, 900);
        assert!(matches!(create("agent", &agent, "agent-edit"), hosted::CreateOutcome::Ready { .. }));
        assert!(matches!(create("agent", &agent, "agent-full"), hosted::CreateOutcome::Rejected { reason: hosted::RejectionReason::Capacity, .. }));

        let first = install("alias", 1, 900);
        let hosted::CreateOutcome::Ready { sandbox, .. } = create("alias", &first, "alias-before-edit")
        else { panic!("first alias must start"); };
        // A parked machine reported by the node may predate this revision.
        control.parked.lock().unwrap().insert(sandbox.target.sandbox_id, pp_vmm::unix_millis().unwrap());
        let alias = install("alias", 2, 1000);
        assert!(matches!(create("alias", &alias, "alias-after-edit"), hosted::CreateOutcome::Ready { .. }));
        assert!(matches!(create("alias", &alias, "alias-full"), hosted::CreateOutcome::Rejected { reason: hosted::RejectionReason::Capacity, .. }));
    }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_original_agent_counts_parked_slot_credit_only_once() {
    let fixture = IdleTestRuntime::with_profile_limit(
        None,
        false,
        FixtureSleepSupport::Enabled,
        Some(NonZeroU32::MIN),
    )
    .await;
    let baseline = create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || {
        assert_eq!(
            runtime.sleep(baseline.sandbox_id, true).unwrap().power,
            pp_api::power::SleepState::Asleep
        );
    })
    .await
    .unwrap();
    create_idle_hosted_attempt(&fixture, "replacement".into()).await;
    assert!(matches!(
        try_create_idle_hosted(&fixture, "exceeds-agent-limit".into()).await,
        hosted::CreateOutcome::Rejected {
            reason: hosted::RejectionReason::Capacity,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn customer_delete_attempts_the_owed_backup_of_an_expired_sandbox() {
    for support in [FixtureSleepSupport::Enabled, FixtureSleepSupport::Disabled] {
        let fixture = IdleTestRuntime::with_support(
            Some(backup::Policy {
                hosted: true,
                on_stop: true,
                ..Default::default()
            }),
            false,
            support,
        )
        .await;
        let target = create_idle_hosted(&fixture).await;
        let id = target.sandbox_id;
        fixture.control.retired.lock().unwrap().insert(id);
        fixture.control.upload_busy.store(true, Ordering::Release);
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || runtime.reconcile_node())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fixture
                .state
                .runtime
                .read_store()
                .unwrap()
                .hosted_disk(&target)
                .unwrap(),
            pp_store::HostedDisk::Capture(None)
        );

        *fixture.control.backup_policy.lock().unwrap() = Some(backup::Policy {
            hosted: true,
            ..Default::default()
        });
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || runtime.reconcile_node())
            .await
            .unwrap()
            .unwrap();
        fixture.control.upload_busy.store(false, Ordering::Release);
        let runtime = Arc::clone(&fixture.state.runtime);
        let deleted = spawn_blocking(move || {
            runtime.hosted_delete(hosted::Delete {
                target,
                operation_id: "owed-delete".into(),
                originating_key_id: "key".into(),
                budget: idle_request_budget(),
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(deleted, hosted::DeleteOutcome::Absent { .. }));
        assert_eq!(
            *fixture.control.events.lock().unwrap(),
            [(id, "upload_busy"), (id, "backup"), (id, "delete")]
        );
        let snapshots = fixture.control.snapshots.lock().unwrap();
        assert_eq!(
            snapshots.values().next().unwrap().source.state,
            SandboxState::Dead
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_expired_disk_retries_failed_upload_without_sleep_or_disk_release() {
    use pp_api::{BackupStatus, StateSnapshot};
    use pp_store::HostedDisk;

    let fixture = IdleTestRuntime::with_support(
        Some(backup::Policy {
            hosted: true,
            ..Default::default()
        }),
        false,
        FixtureSleepSupport::Disabled,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    fixture.control.retired.lock().unwrap().insert(id);
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || runtime.reconcile_node())
        .await
        .unwrap()
        .unwrap();

    // Emulate the receipt and failed upload left by an earlier capture.
    let failed = Uuid::new_v4();
    let sandbox = {
        let store = fixture.state.runtime.store().unwrap();
        store
            .set_hosted_final_capture(&target, Some(failed))
            .unwrap();
        store.sandbox(id).unwrap().unwrap().0
    };
    fixture.control.snapshots.lock().unwrap().insert(
        failed,
        StateSnapshot {
            id: failed,
            status: BackupStatus::Failed,
            source: sandbox,
            captured_at_ms: 1,
            checked_at_ms: None,
            uploaded_bytes: None,
            restore_bytes: None,
            generation: None,
            error: Some(BackupError::Unavailable),
        },
    );

    let sweep = || {
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || runtime.release_finished_hosted_disks().unwrap())
    };
    assert_eq!(sweep().await.unwrap(), 0);
    assert!(fixture.control.events.lock().unwrap().is_empty());
    fixture
        .state
        .runtime
        .advance_stop_retry_for_test(id, Duration::from_secs(31));
    assert_eq!(sweep().await.unwrap(), 0);
    let pending = {
        let store = fixture.state.runtime.read_store().unwrap();
        let receipt = store.hosted_disk(&target).unwrap();
        let HostedDisk::Capture(Some(pending)) = receipt else {
            panic!("retry did not save a new capture: {receipt:?}");
        };
        assert_ne!(pending, failed);
        assert!(
            !store
                .hosted_disk_backup_confirmed(&target, receipt)
                .unwrap()
        );
        pending
    };
    assert_eq!(sweep().await.unwrap(), 0);
    assert!(
        !fixture
            .state
            .runtime
            .read_store()
            .unwrap()
            .hosted_disk_backup_confirmed(&target, HostedDisk::Capture(Some(pending)))
            .unwrap()
    );

    fixture
        .control
        .snapshots
        .lock()
        .unwrap()
        .get_mut(&pending)
        .unwrap()
        .status = BackupStatus::Complete;
    assert_eq!(sweep().await.unwrap(), 0);
    {
        let store = fixture.state.runtime.read_store().unwrap();
        let receipt = store.hosted_disk(&target).unwrap();
        assert_eq!(receipt, HostedDisk::Capture(Some(pending)));
        assert!(
            store
                .hosted_disk_backup_confirmed(&target, receipt)
                .unwrap()
        );
    }
    *fixture.control.operations.lock().unwrap() = Some(Vec::new());
    assert_eq!(sweep().await.unwrap(), 0);
    assert!(
        fixture
            .control
            .operations
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .is_empty()
    );
    assert_eq!(*fixture.control.events.lock().unwrap(), [(id, "backup")]);

    let runtime = Arc::clone(&fixture.state.runtime);
    let deleted = spawn_blocking(move || {
        runtime.hosted_delete(hosted::Delete {
            target,
            operation_id: "delete-confirmed".into(),
            originating_key_id: "key".into(),
            budget: idle_request_budget(),
        })
    })
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(deleted, hosted::DeleteOutcome::Absent { .. }));
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "backup"), (id, "delete")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unconfirmed_expiry_capture_keeps_its_retry_delay_with_sleep_disabled() {
    let fixture = IdleTestRuntime::with_support(
        Some(backup::Policy {
            hosted: true,
            on_stop: true,
            ..Default::default()
        }),
        false,
        FixtureSleepSupport::Disabled,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    fixture.control.retired.lock().unwrap().insert(id);
    fixture
        .control
        .unconfirmed_backup
        .store(true, Ordering::Release);
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || runtime.enable_hosted_disk_release())
        .await
        .unwrap()
        .unwrap();

    for _ in 0..2 {
        let runtime = Arc::clone(&fixture.state.runtime);
        assert_eq!(
            spawn_blocking(move || runtime.release_finished_hosted_disks())
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(id, "backup_unconfirmed")]
    );
    assert_eq!(
        fixture
            .state
            .runtime
            .read_store()
            .unwrap()
            .hosted_disk(&target)
            .unwrap(),
        pp_store::HostedDisk::Capture(None)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_capture_does_not_create_a_final_backup_obligation_when_on_stop_is_off() {
    for expired in [false, true] {
        let fixture = IdleTestRuntime::with_support(
            Some(backup::Policy {
                hosted: true,
                ..Default::default()
            }),
            false,
            FixtureSleepSupport::Disabled,
        )
        .await;
        let target = create_idle_hosted(&fixture).await;
        let id = target.sandbox_id;
        let runtime = Arc::clone(&fixture.state.runtime);
        let account = target.account_id.clone();
        spawn_blocking(move || runtime.capture_scoped(id, Some(account)))
            .await
            .unwrap()
            .unwrap();
        // A spurious final capture would also make the explicit delete fail.
        fixture
            .control
            .unconfirmed_backup
            .store(true, Ordering::Release);
        if expired {
            fixture.control.retired.lock().unwrap().insert(id);
            let runtime = Arc::clone(&fixture.state.runtime);
            spawn_blocking(move || {
                runtime.reconcile_node().unwrap();
                assert_eq!(runtime.release_finished_hosted_disks().unwrap(), 0);
            })
            .await
            .unwrap();
            assert_eq!(*fixture.control.events.lock().unwrap(), [(id, "backup")]);
        }
        let runtime = Arc::clone(&fixture.state.runtime);
        let deleted = spawn_blocking(move || {
            runtime.hosted_delete(hosted::Delete {
                target,
                operation_id: "live-backup-delete".into(),
                originating_key_id: "key".into(),
                budget: idle_request_budget(),
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(deleted, hosted::DeleteOutcome::Absent { .. }));
        assert_eq!(
            *fixture.control.events.lock().unwrap(),
            [(id, "backup"), (id, "delete")]
        );
        assert!(fixture.control.unconfirmed_backup.load(Ordering::Acquire));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_backups_off_an_expired_sandbox_gets_no_last_backup() {
    for schedule_seconds in [None, std::num::NonZeroU32::new(300)] {
        let fixture = IdleTestRuntime::with_support(
            Some(backup::Policy {
                hosted: true,
                schedule_seconds,
                ..Default::default()
            }),
            false,
            FixtureSleepSupport::Disabled,
        )
        .await;
        let target = create_idle_hosted(&fixture).await;
        let id = target.sandbox_id;
        let runtime = Arc::clone(&fixture.state.runtime);
        let account = target.account_id.clone();
        // Someone asked for this one.
        spawn_blocking(move || runtime.capture_scoped(id, Some(account)))
            .await
            .unwrap()
            .unwrap();
        for snapshot in fixture.control.snapshots.lock().unwrap().values_mut() {
            snapshot.status = pp_api::BackupStatus::Complete;
            snapshot.source.state = SandboxState::Running;
        }
        fixture.control.retired.lock().unwrap().insert(id);
        *fixture.control.operations.lock().unwrap() = Some(Vec::new());
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || {
            runtime.enable_hosted_disk_release().unwrap();
            runtime.reconcile_node().unwrap();
            for _ in 0..2 {
                runtime.release_finished_hosted_disks().unwrap();
            }
        })
        .await
        .unwrap();
        let backups = fixture.control.events.lock().unwrap().len();
        let operations = fixture.control.operations.lock().unwrap().take().unwrap();
        let releases = operations
            .iter()
            .filter(|operation| *operation == "release_hosted_disk")
            .count();
        // The disk may go at once, or only after one more backup.
        let expected = if schedule_seconds.is_none() {
            (1, 3)
        } else {
            (2, 0)
        };
        assert_eq!((backups, releases), expected, "{operations:?}");
    }
}

async fn stopped_disk_with_owed_backup() -> (IdleTestRuntime, hosted::Target, Sandbox) {
    let fixture = IdleTestRuntime::with_support(
        Some(backup::Policy {
            hosted: true,
            ..Default::default()
        }),
        false,
        FixtureSleepSupport::Disabled,
    )
    .await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    fixture.control.retired.lock().unwrap().insert(id);
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || runtime.reconcile_node())
        .await
        .unwrap()
        .unwrap();
    let source = {
        let store = fixture.state.runtime.store().unwrap();
        store.set_hosted_final_capture(&target, None).unwrap();
        store.sandbox(id).unwrap().unwrap().0
    };
    (fixture, target, source)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_reports_upload_contention() {
    let (fixture, target, _) = stopped_disk_with_owed_backup().await;
    fixture.control.upload_busy.store(true, Ordering::Release);
    let runtime = Arc::clone(&fixture.state.runtime);
    assert_eq!(
        spawn_blocking(move || runtime.release_finished_hosted_disks().unwrap())
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        fixture.control.reported_upload_busy.load(Ordering::Acquire),
        1
    );
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [(target.sandbox_id, "upload_busy")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_recovers_an_already_completed_final_upload() {
    use pp_api::BackupStatus;
    use pp_store::HostedDisk;
    let (fixture, target, source) = stopped_disk_with_owed_backup().await;
    let sweep = || {
        let runtime = Arc::clone(&fixture.state.runtime);
        spawn_blocking(move || runtime.release_finished_hosted_disks().unwrap())
    };

    let saved = Uuid::new_v4();
    fixture.control.snapshots.lock().unwrap().insert(
        saved,
        pp_api::StateSnapshot {
            id: saved,
            status: BackupStatus::Complete,
            source,
            captured_at_ms: crate::runtime::now_ms().unwrap(),
            checked_at_ms: None,
            uploaded_bytes: None,
            restore_bytes: None,
            generation: None,
            error: None,
        },
    );
    *fixture.control.completed_probe.lock().unwrap() = Some(saved);
    assert_eq!(sweep().await.unwrap(), 0);
    assert_eq!(sweep().await.unwrap(), 0);
    let store = fixture.state.runtime.read_store().unwrap();
    let receipt = HostedDisk::Capture(Some(saved));
    assert_eq!(store.hosted_disk(&target).unwrap(), receipt);
    assert!(
        store
            .hosted_disk_backup_confirmed(&target, receipt)
            .unwrap()
    );
    assert!(fixture.control.events.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_expiry_after_restart_waits_for_backup_policy() {
    const CHILD: &str = "PP_TEST_HOSTED_EXPIRY_POLICY_HOLD";
    const HOLD: &str = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
    if std::env::var_os(CHILD).is_none() {
        let dir = tempfile::tempdir().unwrap();
        let report = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "node::lifecycle_tests::background_expiry_after_restart_waits_for_backup_policy",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(HOLD, dir.path().join("hold"))
            .output()
            .unwrap();
        assert!(
            report.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&report.stdout),
            String::from_utf8_lossy(&report.stderr)
        );
        return;
    }
    let hold = PathBuf::from(std::env::var_os(HOLD).unwrap());
    for sleeping in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("runtime.sqlite");
        let control = Arc::new(IdleSleepFixture::default());
        *control.backup_policy.lock().unwrap() = Some(backup::Policy {
            hosted: true,
            on_stop: true,
            ..Default::default()
        });
        let mut vmm = TestVmm::new(directory.path().to_owned());
        vmm.idle_sleep = Some(Arc::clone(&control));
        vmm.allow_hosted_leases = true;
        let (address, server) = serve_fixture(vmm).await;
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.start = StartMode::Cold;
        let policy = pp_profile::SleepPolicy {
            enabled: true,
            idle_seconds: NonZeroU32::MIN,
            allow_background: false,
            allow_connections: false,
            max_sleep_seconds: NonZeroU32::new(3600).unwrap(),
        };
        profile.sleep = Some(policy);
        let profile_id = profile.id.clone();
        let open = move || {
            crate::runtime_state(
                Store::open(&source, "expiry-restart").unwrap(),
                std::slice::from_ref(&profile),
                Some(client(address)),
                NonZeroU32::new(16).unwrap(),
            )
            .unwrap()
        };
        let (first, open) = thread::spawn(move || (open(), open)).join().unwrap();
        let target = create_idle_hosted_with_timeout(
            Arc::clone(&first.runtime),
            profile_id,
            "restart-expiry".into(),
            Some(1),
        )
        .await;
        let id = target.sandbox_id;
        if sleeping {
            spawn_blocking(move || {
                client(address).call(NodeRequest::Sleep {
                    id,
                    policy,
                    on_wake: None,
                    keep_memory: true,
                })
            })
            .await
            .unwrap()
            .unwrap();
            assert!(control.parked.lock().unwrap().contains_key(&id));
            fs::write(&hold, b"cutover").unwrap();
        } else {
            control.retired.lock().unwrap().insert(id);
        }
        control.inventory_unavailable.store(true, Ordering::Release);
        drop(first);
        // Opening from Tokio starts the real expiry and disk sweep loops.
        let state = spawn_blocking(open).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let undecided = state
                    .runtime
                    .read_store()
                    .unwrap()
                    .hosted_backup_undecided(&target)
                    .unwrap();
                if undecided {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert!(control.events.lock().unwrap().is_empty());
        if sleeping {
            fs::remove_file(&hold).unwrap();
            control.retired.lock().unwrap().insert(id);
        }
        control
            .inventory_unavailable
            .store(false, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if control.events.lock().unwrap().contains(&(id, "backup")) {
                    let store = state.runtime.read_store().unwrap();
                    if !store.hosted_backup_undecided(&target).unwrap() {
                        assert!(store.has_hosted_final_capture(&target).unwrap());
                        assert_eq!(
                            store.hosted_record(&target).unwrap().unwrap().sandbox.state,
                            hosted::SandboxState::Expired
                        );
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_sweep_uses_current_policy_for_an_undecided_backup() {
    let fixture = IdleTestRuntime::with_support(
        Some(backup::Policy {
            hosted: true,
            on_stop: true,
            ..Default::default()
        }),
        false,
        FixtureSleepSupport::Disabled,
    )
    .await;
    let target = create_idle_hosted_with_timeout(
        Arc::clone(&fixture.state.runtime),
        fixture.profile_id.clone(),
        "policy-undecided".into(),
        Some(1),
    )
    .await;
    let id = target.sandbox_id;
    // A hold can leave an undecided marker before the node finishes retirement.
    fixture
        .state
        .runtime
        .store()
        .unwrap()
        .defer_hosted_backup_policy(&target)
        .unwrap();
    fixture.control.retired.lock().unwrap().insert(id);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    spawn_blocking(move || runtime.expire_hosted())
        .await
        .unwrap()
        .unwrap();
    assert!(
        fixture
            .state
            .runtime
            .read_store()
            .unwrap()
            .hosted_backup_undecided(&target)
            .unwrap()
    );
    assert!(fixture.control.events.lock().unwrap().is_empty());
    fixture
        .control
        .backup_policy
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .on_stop = false;
    let runtime = Arc::clone(&fixture.state.runtime);
    assert_eq!(
        spawn_blocking(move || runtime.release_finished_hosted_disks())
            .await
            .unwrap()
            .unwrap(),
        0
    );
    let store = fixture.state.runtime.read_store().unwrap();
    assert!(!store.hosted_backup_undecided(&target).unwrap());
    assert!(!store.has_hosted_final_capture(&target).unwrap());
    assert_eq!(
        store.hosted_disk(&target).unwrap(),
        pp_store::HostedDisk::Retained
    );
    assert!(fixture.control.events.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_delete_reaches_node_without_loaded_backup_policy() {
    let fixture = IdleTestRuntime::with_support(None, false, FixtureSleepSupport::Disabled).await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    fixture
        .control
        .inventory_unavailable
        .store(true, Ordering::Release);
    let runtime = Arc::clone(&fixture.state.runtime);
    let result = spawn_blocking(move || {
        let mut store = runtime.store().unwrap();
        store.defer_hosted_backup_policy(&target).unwrap();
        store.finish_hosted_expiry(id).unwrap();
        drop(store);
        runtime.hosted_delete(hosted::Delete {
            target,
            operation_id: "delete-undecided".into(),
            originating_key_id: "key".into(),
            budget: idle_request_budget(),
        })
    })
    .await
    .unwrap();
    assert!(
        matches!(result, Ok(hosted::DeleteOutcome::Absent { .. })),
        "{result:?}"
    );
    assert_eq!(*fixture.control.events.lock().unwrap(), [(id, "delete")]);
    assert!(!fixture._directory.path().join(id.to_string()).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_hosted_delete_probes_once_after_an_unconfirmed_capture() {
    for reading in [false, true] {
        let fixture = IdleTestRuntime::with_support(
            Some(backup::Policy {
                hosted: true,
                on_stop: true,
                ..Default::default()
            }),
            false,
            FixtureSleepSupport::Disabled,
        )
        .await;
        let target = create_idle_hosted(&fixture).await;
        let id = target.sandbox_id;
        let disk = fixture._directory.path().join(id.to_string());
        assert!(disk.is_dir());
        fixture
            .control
            .unconfirmed_backup
            .store(true, Ordering::Release);
        fixture
            .control
            .probe_active
            .store(reading, Ordering::Release);
        fixture
            .control
            .probe_unknown
            .store(!reading, Ordering::Release);
        fixture
            .control
            .delete_busy
            .store(reading, Ordering::Release);
        *fixture.control.operations.lock().unwrap() = Some(Vec::new());
        let runtime = Arc::clone(&fixture.state.runtime);
        let result = spawn_blocking(move || {
            runtime.hosted_delete(hosted::Delete {
                target,
                operation_id: "delete-live-with-lost-reply".into(),
                originating_key_id: "key".into(),
                budget: idle_request_budget(),
            })
        })
        .await
        .unwrap();
        if reading {
            assert!(
                matches!(result, Err(RuntimeError::Backup(BackupError::Busy))),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(result, Ok(hosted::DeleteOutcome::Absent { .. })),
                "{result:?}"
            );
        }
        assert_eq!(disk.exists(), reading);
        let operations = fixture.control.operations.lock().unwrap();
        let actions: Vec<_> = operations
            .as_ref()
            .unwrap()
            .iter()
            .map(String::as_str)
            .filter(|op| matches!(*op, "backup/capture" | "release_hosted_disk" | "delete"))
            .collect();
        assert_eq!(actions, ["backup/capture", "release_hosted_disk", "delete"]);
        assert_eq!(
            *fixture.control.events.lock().unwrap(),
            [
                (id, "backup_unconfirmed"),
                (id, if reading { "delete_refused" } else { "delete" }),
            ]
        );
    }
}

struct BackupWarningWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for BackupWarningWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_delete_joins_an_owned_capture_or_uses_the_nodes_guard() {
    use pp_api::BackupStatus;
    for case in [
        "missing",
        "unknown",
        "refused",
        "reading",
        "pending",
        "disappeared",
        "scheduled",
        "complete",
        "indexed",
        "earlier_copy",
        "earlier_indexed",
        "stale_index",
        "unknown_store",
    ] {
        let (fixture, target, source) = stopped_disk_with_owed_backup().await;
        let id = target.sandbox_id;
        let disk = fixture._directory.path().join(id.to_string());
        assert!(disk.is_dir());
        if matches!(
            case,
            "pending"
                | "disappeared"
                | "scheduled"
                | "complete"
                | "indexed"
                | "earlier_copy"
                | "earlier_indexed"
                | "stale_index"
                | "unknown_store"
        ) {
            let snapshot = pp_api::StateSnapshot {
                id: Uuid::new_v4(),
                source: if case == "scheduled" {
                    Sandbox {
                        state: SandboxState::Running,
                        ..source
                    }
                } else {
                    source
                },
                // Before this copy of the sandbox ran, or after it stopped.
                captured_at_ms: if case.starts_with("earlier") {
                    1
                } else {
                    crate::runtime::now_ms().unwrap()
                },
                checked_at_ms: None,
                uploaded_bytes: None,
                restore_bytes: None,
                generation: None,
                error: None,
                status: if matches!(case, "pending" | "disappeared" | "scheduled") {
                    BackupStatus::Pending
                } else {
                    BackupStatus::Complete
                },
            };
            if matches!(
                case,
                "pending" | "disappeared" | "complete" | "earlier_copy"
            ) {
                fixture
                    .state
                    .runtime
                    .store()
                    .unwrap()
                    .set_hosted_final_capture(&target, Some(snapshot.id))
                    .unwrap();
            } else {
                *fixture.control.indexed_probe.lock().unwrap() = Some(snapshot.clone());
            }
            if matches!(case, "disappeared" | "scheduled") {
                let next = (case == "scheduled").then_some(BackupStatus::Complete);
                *fixture.control.after_pending_lookup.lock().unwrap() = Some((snapshot.id, next));
            }
            if matches!(
                case,
                "pending"
                    | "disappeared"
                    | "scheduled"
                    | "complete"
                    | "indexed"
                    | "earlier_copy"
                    | "earlier_indexed"
            ) {
                fixture
                    .control
                    .snapshots
                    .lock()
                    .unwrap()
                    .insert(snapshot.id, snapshot);
            }
            fixture
                .control
                .backup_lookup_unavailable
                .store(case == "unknown_store", Ordering::Release);
            // A second capture tries once, and does not hold up the delete.
            fixture.control.upload_busy.store(
                !matches!(case, "disappeared" | "scheduled"),
                Ordering::Release,
            );
        } else {
            fixture
                .control
                .unconfirmed_backup
                .store(true, Ordering::Release);
            fixture
                .control
                .probe_unknown
                .store(matches!(case, "unknown" | "refused"), Ordering::Release);
            fixture
                .control
                .probe_active
                .store(case == "reading", Ordering::Release);
            fixture
                .control
                .delete_busy
                .store(matches!(case, "reading" | "refused"), Ordering::Release);
        }
        *fixture.control.operations.lock().unwrap() = Some(Vec::new());
        let runtime = Arc::clone(&fixture.state.runtime);
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::clone(&warnings);
        let result = spawn_blocking(move || {
            let collector = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .with_writer(move || BackupWarningWriter(Arc::clone(&output)))
                .finish();
            tracing::subscriber::with_default(collector, || {
                runtime.hosted_delete(hosted::Delete {
                    target,
                    operation_id: "join-final-capture".into(),
                    originating_key_id: "key".into(),
                    budget: if case == "pending" {
                        hosted::Budget {
                            deadline_ms: crate::runtime::now_ms().unwrap() + 500,
                            remaining_ms: 500,
                        }
                    } else {
                        idle_request_budget()
                    },
                })
            })
        })
        .await
        .unwrap();
        let warnings = warnings.lock().unwrap();
        let warnings = std::str::from_utf8(&warnings).unwrap();
        if case == "stale_index" {
            assert!(
                warnings.contains("final backup missing before delete"),
                "{warnings}"
            );
        }
        if matches!(case, "disappeared" | "unknown_store") {
            assert!(
                warnings.contains("could not verify final backup before delete"),
                "{warnings}"
            );
        }
        let events = fixture.control.events.lock().unwrap().clone();
        if case == "disappeared" {
            assert_eq!(events, [(id, "backup"), (id, "delete")]);
        }
        if case == "scheduled" {
            assert_eq!(events, [(id, "backup"), (id, "delete")]);
        }
        let retained = matches!(case, "refused" | "reading");
        assert_eq!(disk.exists(), retained, "{case}");
        if retained {
            assert!(
                matches!(result, Err(RuntimeError::Backup(BackupError::Busy))),
                "{case}: {result:?}"
            );
            assert_eq!(events, [(id, "backup_unconfirmed"), (id, "delete_refused")]);
        } else {
            assert!(
                matches!(result, Ok(hosted::DeleteOutcome::Absent { .. })),
                "{case}: {result:?}"
            );
            assert_eq!(events.last(), Some(&(id, "delete")));
        }
        // A backup that is stored or still being read is enough.
        let again = matches!(
            case,
            "pending" | "earlier_copy" | "earlier_indexed" | "stale_index" | "unknown_store"
        );
        let tries = events.iter().filter(|event| event.1 == "upload_busy");
        assert_eq!(tries.count(), usize::from(again), "{case}");
        let operations = fixture.control.operations.lock().unwrap();
        let operations = operations.as_ref().unwrap();
        assert_eq!(
            operations.iter().filter(|op| *op == "delete").count(),
            1,
            "{case}"
        );
        if matches!(case, "indexed" | "stale_index" | "unknown_store") {
            let actions: Vec<_> = operations
                .iter()
                .map(String::as_str)
                .filter(|op| {
                    matches!(
                        *op,
                        "release_hosted_disk" | "backup/get" | "backup/capture" | "delete"
                    )
                })
                .collect();
            let capture = (case != "indexed").then_some("backup/capture");
            let expected = ["release_hosted_disk", "backup/get"].into_iter();
            let expected: Vec<_> = expected.chain(capture).chain(["delete"]).collect();
            assert_eq!(actions, expected, "{case}");
        }
        if case == "pending" {
            assert!(operations.iter().filter(|op| *op == "backup/get").count() > 1);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_capture_backoff_counts_actual_attempts_and_late_upload_failure() {
    use pp_api::BackupStatus;
    use pp_store::HostedDisk;
    let (fixture, target, _) = stopped_disk_with_owed_backup().await;
    let id = target.sandbox_id;
    let runtime = &fixture.state.runtime;
    let sweep = || {
        let runtime = Arc::clone(runtime);
        spawn_blocking(move || runtime.release_finished_hosted_disks().unwrap())
    };
    let capture_id = || {
        let store = runtime.read_store().unwrap();
        let HostedDisk::Capture(Some(id)) = store.hosted_disk(&target).unwrap() else {
            panic!("expected an accepted final capture");
        };
        id
    };
    let retry = |count, min| {
        let (attempts, delay) = runtime.stop_retry_for_test(id).unwrap();
        assert_eq!(attempts, count);
        assert!(delay > Duration::from_secs(min), "{delay:?}");
    };

    assert_eq!(sweep().await.unwrap(), 0);
    retry(1, 28);
    let first = capture_id();
    // The upload fails long after the original 30-second submission window.
    runtime.advance_stop_retry_for_test(id, Duration::from_secs(900));
    fixture
        .control
        .snapshots
        .lock()
        .unwrap()
        .get_mut(&first)
        .unwrap()
        .status = BackupStatus::Failed;
    assert_eq!(sweep().await.unwrap(), 0);
    retry(1, 28);
    assert_eq!(*fixture.control.events.lock().unwrap(), [(id, "backup")]);

    runtime.advance_stop_retry_for_test(id, Duration::from_secs(31));
    fixture
        .control
        .unconfirmed_backup
        .store(true, Ordering::Release);
    assert_eq!(sweep().await.unwrap(), 0);
    retry(2, 58);
    let mut failed = fixture.control.snapshots.lock().unwrap()[&first].clone();
    failed.id = Uuid::new_v4();
    let probe = failed.id;
    fixture
        .control
        .snapshots
        .lock()
        .unwrap()
        .insert(probe, failed);
    *fixture.control.completed_probe.lock().unwrap() = Some(probe);
    runtime.advance_stop_retry_for_test(id, Duration::from_secs(900));
    assert_eq!(sweep().await.unwrap(), 0);
    retry(2, 58);
    runtime.advance_stop_retry_for_test(id, Duration::from_secs(15));
    assert_eq!(sweep().await.unwrap(), 0);
    let (attempts, delay) = runtime.stop_retry_for_test(id).unwrap();
    assert_eq!(attempts, 2);
    assert!(delay < Duration::from_secs(58), "{delay:?}");

    runtime.advance_stop_retry_for_test(id, Duration::from_secs(76));
    fixture.control.capture_error.store(true, Ordering::Release);
    assert_eq!(sweep().await.unwrap(), 0);
    retry(3, 118);
    runtime.advance_stop_retry_for_test(id, Duration::from_secs(131));
    *fixture.control.completed_probe.lock().unwrap() = None;
    assert_eq!(sweep().await.unwrap(), 0);
    let last = capture_id();
    fixture
        .control
        .snapshots
        .lock()
        .unwrap()
        .get_mut(&last)
        .unwrap()
        .status = BackupStatus::Complete;
    assert_eq!(sweep().await.unwrap(), 0);
    assert!(runtime.stop_retry_for_test(id).is_none());
    assert_eq!(
        *fixture.control.events.lock().unwrap(),
        [
            (id, "backup"),
            (id, "backup_unconfirmed"),
            (id, "backup_error"),
            (id, "backup"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_owed_backup_and_retry_keep_the_sandboxes_original_type_revision() {
    use sha2::{Digest, Sha256};

    let fixture = IdleTestRuntime::with_support(
        Some(backup::Policy {
            hosted: true,
            on_stop: true,
            ..Default::default()
        }),
        false,
        FixtureSleepSupport::Disabled,
    )
    .await;
    create_idle_hosted(&fixture).await;
    let runtime = Arc::clone(&fixture.state.runtime);
    let control = Arc::clone(&fixture.control);
    spawn_blocking(move || {
        let enrollment: HostedEnrollment = serde_json::from_value(serde_json::json!({
            "account_id": "acct", "host_id": "host", "data_origin": "https://host.example",
            "trust_root_id": "root",
            "profiles": {"agent": {"revision": "1", "lease": {"default_seconds": 120, "maximum_seconds": 120}}}
        }))
        .unwrap();
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
        ))
        .unwrap();
        let type_id = "backup-alias";
        let install = |version: u64, lease: u64| {
            let mut spec = fixtures["presets"]["agent"]["spec"].clone();
            spec["lease"]["default_seconds"] = lease.into();
            let revision = format!("sha256-{:x}", Sha256::digest(spec.to_string()));
            let request = serde_json::from_value(serde_json::json!({
                "account_id": "acct", "host_id": "host", "type_id": type_id,
                "version": version, "revision": revision, "spec": spec,
                "active": true, "retain_only": false
            }))
            .unwrap();
            runtime
                .put_hosted_type(&enrollment, request, |_, _| panic!("type needs no approval"))
                .unwrap();
            revision
        };
        let original = install(1, 900);
        let hosted::CreateOutcome::Ready { sandbox, .. } = runtime
            .hosted_create(
                &enrollment,
                hosted::Create {
                    attempt: hosted::Attempt {
                        account_id: "acct".into(),
                        host_id: "host".into(),
                        attempt_key: "typed-owed-backup".into(),
                        operation_id: "typed-owed-backup".into(),
                    },
                    budget: idle_request_budget(),
                    profile_id: type_id.into(),
                    profile_revision: original.clone(),
                    metadata: Default::default(),
                    timeout_seconds: None,
                    binding: None,
                },
                None,
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
        else {
            panic!("expected a sandbox with the versioned type");
        };
        let id = sandbox.target.sandbox_id;
        let new_revision = install(2, 1000);
        assert_ne!(original, new_revision);
        runtime
            .store()
            .unwrap()
            .defer_hosted_backup_policy(&sandbox.target)
            .unwrap();
        control.retired.lock().unwrap().insert(id);
        runtime.reconcile_node().unwrap();
        assert!(control.captured_types.lock().unwrap().is_empty());
        control.capture_error.store(true, Ordering::Release);
        assert_eq!(runtime.release_finished_hosted_disks().unwrap(), 0);
        runtime.advance_stop_retry_for_test(id, Duration::from_secs(301));
        assert_eq!(runtime.release_finished_hosted_disks().unwrap(), 0);

        let original = backup::SnapshotType {
            id: type_id.into(),
            revision: original,
        };
        assert_eq!(*control.captured_types.lock().unwrap(), [original.clone(), original]);
        assert_eq!(
            *control.events.lock().unwrap(),
            [(id, "backup_error"), (id, "backup")]
        );
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_keeps_backup_undecided_until_policy_loads() {
    let fixture = IdleTestRuntime::with_support(None, false, FixtureSleepSupport::Disabled).await;
    let target = create_idle_hosted(&fixture).await;
    let id = target.sandbox_id;
    fixture.control.retired.lock().unwrap().insert(id);
    fixture
        .control
        .inventory_unavailable
        .store(true, Ordering::Release);
    {
        let mut store = fixture.state.runtime.store().unwrap();
        store.defer_hosted_backup_policy(&target).unwrap();
        store.finish_hosted_expiry(id).unwrap();
    }
    let runtime = &fixture.state.runtime;
    let sweep = || {
        let runtime = Arc::clone(runtime);
        spawn_blocking(move || runtime.release_finished_hosted_disks().unwrap())
    };
    assert_eq!(sweep().await.unwrap(), 0);
    assert!(
        runtime
            .read_store()
            .unwrap()
            .hosted_backup_undecided(&target)
            .unwrap()
    );
    assert!(fixture.control.events.lock().unwrap().is_empty());

    *fixture.control.backup_policy.lock().unwrap() = Some(backup::Policy {
        hosted: true,
        on_stop: true,
        ..Default::default()
    });
    fixture
        .control
        .inventory_unavailable
        .store(false, Ordering::Release);
    assert_eq!(sweep().await.unwrap(), 0);
    let store = runtime.read_store().unwrap();
    assert!(!store.hosted_backup_undecided(&target).unwrap());
    assert!(store.has_hosted_final_capture(&target).unwrap());
    assert!(matches!(
        store.hosted_disk(&target).unwrap(),
        pp_store::HostedDisk::Capture(Some(_))
    ));
    assert_eq!(*fixture.control.events.lock().unwrap(), [(id, "backup")]);
}

fn fixture_disk(root: &std::path::Path, id: Uuid) -> PathBuf {
    let sandbox = root.join(id.to_string());
    fs::create_dir(&sandbox).unwrap();
    fs::write(sandbox.join("disk"), b"backup staging fixture").unwrap();
    sandbox
}

fn call_backup_node(
    address: std::net::SocketAddr,
    request: NodeRequest,
) -> tokio::task::JoinHandle<Result<NodeReply, VmmError>> {
    spawn_blocking(move || client(address).call_with_timeout(request, Some(Duration::from_secs(5))))
}

fn fixture_disk_capture(id: Uuid) -> NodeRequest {
    let profile = pp_profile::built_in_profiles().unwrap().remove(0);
    NodeRequest::Backup {
        request: backup::Request::Capture {
            sandbox: Sandbox {
                id,
                profile_id: profile.id.clone(),
                template_id: profile.id,
                node_id: "node".into(),
                state: SandboxState::Running,
                labels: Default::default(),
                created_at_ms: 1,
            },
            sandbox_type: None,
            guest: profile.guest,
            report_busy: true,
            distinguish_capture_busy: true,
            account: None,
            placement: None,
            reuse_unchanged: false,
            remember: false,
            last: false,
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_node_deletes_wait_and_keep_captures_out() {
    let directory = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let sandbox = fixture_disk(directory.path(), id);
    let (entered, started) = mpsc::channel();
    let gate = Arc::new(DeleteGate {
        entered,
        released: AtomicBool::new(false),
    });
    let control = Arc::new(IdleSleepFixture::default());
    *control.operations.lock().unwrap() = Some(Vec::new());
    let mut vmm = TestVmm::new(directory.path().to_owned());
    vmm.delete_gate = Some(Arc::clone(&gate));
    vmm.idle_sleep = Some(Arc::clone(&control));
    let service = backup::BackupService::with_test_store("127.0.0.1:0".parse().unwrap());
    let (address, server) = serve_fixture_with_backup(vmm, Some(Arc::new(service))).await;

    let first = call_backup_node(address, NodeRequest::Delete { id });
    assert_eq!(
        spawn_blocking(move || started.recv_timeout(Duration::from_secs(2)))
            .await
            .unwrap()
            .unwrap(),
        id
    );
    let second = call_backup_node(address, NodeRequest::Delete { id });
    let reached = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if control
                .operations
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .filter(|op| *op == "delete")
                .count()
                == 2
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let capture = call_backup_node(address, fixture_disk_capture(id))
        .await
        .unwrap();
    let second_finished = second.is_finished();
    let disk_kept = sandbox.is_dir();
    gate.released.store(true, Ordering::Release);

    reached.unwrap();
    assert!(
        !second_finished,
        "the second delete did not wait for the first"
    );
    assert!(disk_kept);
    assert!(
        matches!(capture, Ok(NodeReply::Backup(backup::Reply::CaptureBusy))),
        "unexpected capture reply"
    );
    assert!(matches!(first.await.unwrap(), Ok(NodeReply::Ok)));
    assert!(matches!(second.await.unwrap(), Ok(NodeReply::Ok)));
    assert!(!sandbox.exists());
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_can_delete_while_the_staged_copy_is_uploading() {
    let directory = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let sandbox = fixture_disk(directory.path(), id);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let storage = listener.local_addr().unwrap();
    let reached = Arc::new(tokio::sync::Notify::new());
    let held = Arc::new(tokio::sync::Semaphore::new(0));
    let upload = axum::Router::new().fallback({
        let reached = Arc::clone(&reached);
        let held = Arc::clone(&held);
        move || {
            let reached = Arc::clone(&reached);
            let held = Arc::clone(&held);
            async move {
                reached.notify_one();
                let _ = held.acquire().await;
                StatusCode::FORBIDDEN
            }
        }
    });
    let object_store = tokio::spawn(async move { axum::serve(listener, upload).await.unwrap() });
    let service = backup::BackupService::with_test_store(storage);
    let vmm = TestVmm::new(directory.path().to_owned());
    let (address, server) = serve_fixture_with_backup(vmm, Some(Arc::new(service))).await;
    let capture = call_backup_node(address, fixture_disk_capture(id))
        .await
        .unwrap();
    let uploading = tokio::time::timeout(Duration::from_secs(2), reached.notified()).await;
    let deleted = call_backup_node(address, NodeRequest::Delete { id })
        .await
        .unwrap();
    held.close();

    assert!(
        matches!(capture, Ok(NodeReply::Backup(backup::Reply::Snapshot(_)))),
        "unexpected capture reply"
    );
    uploading.unwrap();
    assert!(
        matches!(deleted, Ok(NodeReply::Ok)),
        "delete was refused during staged upload"
    );
    assert!(!sandbox.exists());
    server.abort();
    object_store.abort();
}
