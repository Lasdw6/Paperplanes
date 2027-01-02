//! Runs a sandbox's `on_wake` command, at most once for each wake.
//!
//! The command is saved with the sleep. The record that commits a wake also marks
//! the command as pending, so a node that dies right after still runs it. A second
//! record marks it as running before the guest gets it. A node that dies after
//! that cannot know what the command did, reports it as interrupted, and does not
//! run it again.
use super::*;
use pp_api::power::{OnWakeRun, OnWakeStatus, WakeSource};
use pp_profile::OnWake;

const OUTPUT_LIMIT: usize = 4 * 1024;
const POLL: Duration = Duration::from_millis(10);
// A held request keeps this much of its own time to reach the guest.
const DISPATCH_ALLOWANCE: Duration = Duration::from_secs(1);
const SAVE_TRIES: u32 = 5;

#[derive(Default)]
pub(in crate::firecracker) struct OnWakeState {
    // What the next sleep saves.
    command: Mutex<Option<OnWake>>,
    // Recorded as pending, and nothing has started it.
    due: AtomicBool,
    running: AtomicBool,
    // Requests wait until this time of the monotonic clock. 0 does not wait.
    hold_until_us: AtomicU64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct SavedCommand {
    command: OnWake,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run: Option<OnWakeRun>,
}

/// A command this version cannot read must not make the whole journal unreadable.
pub(super) fn read_saved<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SavedCommand>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match serde_json::from_value(value) {
        Ok(saved) => Some(saved),
        Err(error) => {
            tracing::warn!(%error, "ignoring an unreadable on_wake command");
            None
        }
    }))
}

impl Journal {
    /// Part of the record that commits a wake.
    pub(super) fn schedule_on_wake(&mut self) {
        let source = if self.memory_bytes != 0 {
            WakeSource::Memory
        } else {
            WakeSource::Disk
        };
        let boot = self.boot;
        if let Some(saved) = &mut self.on_wake {
            saved.run = Some(OnWakeRun {
                status: OnWakeStatus::Pending,
                source,
                boot,
                exit_code: None,
                duration_ms: None,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
    }

    /// A sandbox that was awake when the machine went down saved no command.
    pub(super) fn supply_on_wake(&mut self, command: Option<OnWake>) {
        if self.on_wake.is_none() {
            self.on_wake = command.map(|command| SavedCommand { command, run: None });
        }
    }

    fn on_wake_with(&mut self, status: OnWakeStatus) -> Option<&mut SavedCommand> {
        if self.phase != Phase::Awake {
            return None;
        }
        self.on_wake
            .as_mut()
            .filter(|saved| saved.run.as_ref().is_some_and(|run| run.status == status))
    }

    pub(super) fn on_wake_run(&self) -> Option<&OnWakeRun> {
        self.on_wake.as_ref()?.run.as_ref()
    }
}

struct Finish<'a>(&'a OnWakeState);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.hold_until_us.store(0, Ordering::Release);
        self.0.running.store(false, Ordering::Release);
    }
}

impl Machine {
    pub(in crate::firecracker) fn set_on_wake(
        &self,
        command: Option<OnWake>,
    ) -> Result<(), VmmError> {
        if let Some(command) = &command {
            command
                .validate()
                .map_err(|error| VmmError::Driver(error.to_string()))?;
        }
        *self.on_wake.command.lock().map_err(lock_error)? = command;
        Ok(())
    }

    pub(super) fn command_for_sleep(
        &self,
        previous: Option<&Journal>,
    ) -> Result<Option<SavedCommand>, VmmError> {
        let command = self.on_wake.command.lock().map_err(lock_error)?.clone();
        Ok(command.map(|command| SavedCommand {
            command,
            run: previous.and_then(|journal| journal.on_wake_run().cloned()),
        }))
    }

    /// The wake before this one still has to run its command.
    pub(super) fn on_wake_due(&self) -> bool {
        self.on_wake.due.load(Ordering::Acquire)
    }

    pub(super) fn on_wake_report(&self, journal: &Journal) -> Option<OnWakeRun> {
        let mut run = journal.on_wake_run()?.clone();
        if run.status == OnWakeStatus::Running && !self.on_wake.running.load(Ordering::Acquire) {
            run.status = OnWakeStatus::Interrupted;
        }
        Some(run)
    }

    /// Lifts the sleep block after a wake. The command counts as a guest operation
    /// from the first moment, so the sandbox cannot sleep again before it ends.
    pub(super) fn admit_guests_after_wake(self: &Arc<Self>, journal: &Journal) {
        let Some(saved) = &journal.on_wake else {
            self.admit_guests();
            return;
        };
        self.hold_requests(&saved.command);
        self.on_wake.running.store(true, Ordering::Release);
        if self
            .guest_operations
            .compare_exchange(BLOCK_GUESTS, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.guest_operations.fetch_add(1, Ordering::AcqRel);
        }
        self.launch_on_wake();
    }

    fn hold_requests(&self, command: &OnWake) {
        let until = match command.wait_ms {
            0 => 0,
            wait => crate::create_clock_us().saturating_add(u64::from(wait) * 1000),
        };
        self.on_wake.hold_until_us.store(until, Ordering::Release);
    }

    // The caller has counted one guest operation and set `running`.
    fn launch_on_wake(self: &Arc<Self>) {
        let vm = Arc::clone(self);
        let started = thread::Builder::new()
            .name("pp-vmm-on-wake".into())
            .spawn(move || {
                let _active = GuestActivity(&vm.guest_operations);
                let _finish = Finish(&vm.on_wake);
                vm.run_on_wake();
            });
        if let Err(error) = started {
            tracing::warn!(instance = %self.record.id, %error, "on_wake command will retry");
            self.on_wake.due.store(true, Ordering::Release);
            drop(Finish(&self.on_wake));
            drop(GuestActivity(&self.guest_operations));
        }
    }

    // The rest of the wake or a pause can hold this lock for a moment. It is never
    // held while the command runs.
    fn update_on_wake<T>(
        &self,
        expected: OnWakeStatus,
        update: impl FnOnce(&mut SavedCommand) -> T,
    ) -> Result<Option<T>, VmmError> {
        let _lifecycle = self.lifecycle.lock().map_err(lock_error)?;
        if self.removing.load(Ordering::Acquire)
            || self.exited.load(Ordering::Acquire)
            || self.sleep_state().is_some()
        {
            return Ok(None);
        }
        let Some(mut journal) = read_journal(&self.directory).map_err(driver_error)? else {
            return Ok(None);
        };
        let Some(saved) = journal.on_wake_with(expected) else {
            return Ok(None);
        };
        let result = update(saved);
        journal.save(&self.directory).map_err(driver_error)?;
        Ok(Some(result))
    }

    fn run_on_wake(&self) {
        let id = self.record.id;
        let begun = self.update_on_wake(OnWakeStatus::Pending, |saved| {
            let run = saved.run.as_mut().expect("a pending command has a run");
            run.status = OnWakeStatus::Running;
            (saved.command.clone(), run.clone())
        });
        let (command, mut run) = match begun {
            Ok(Some(begun)) => begun,
            // The sandbox is gone, or the command has already run.
            Ok(None) => return,
            Err(error) => {
                // Without a record, a crash could make it run twice.
                tracing::warn!(instance = %id, %error, "on_wake command will retry");
                self.on_wake.due.store(true, Ordering::Release);
                return;
            }
        };
        #[cfg(test)]
        checkpoint_test_fault("on_wake_started");
        let mut request = request(&command, &run);
        let timeout = guest_request_timeout(&mut request);
        let started = Instant::now();
        let reply = self.guest(request, timeout, None);
        run.duration_ms = Some(started.elapsed().as_millis() as u64);
        record_reply(&mut run, reply);
        // Requests need not wait for the record.
        self.on_wake.hold_until_us.store(0, Ordering::Release);
        if run.status == OnWakeStatus::Succeeded {
            tracing::info!(instance = %id, duration_ms = run.duration_ms, "on_wake command finished");
        } else {
            tracing::warn!(instance = %id, status = ?run.status, exit_code = run.exit_code, "on_wake command failed");
        }
        #[cfg(test)]
        checkpoint_test_fault("on_wake_returned");
        for attempt in 1..=SAVE_TRIES {
            let result = run.clone();
            match self.update_on_wake(OnWakeStatus::Running, |saved| saved.run = Some(result)) {
                Ok(_) => break,
                Err(error) => {
                    tracing::warn!(instance = %id, %error, "could not record the on_wake result");
                    if attempt < SAVE_TRIES {
                        thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        }
    }

    fn requests_held_for(&self, deadline_us: u64) -> Option<Duration> {
        let until = self
            .on_wake
            .hold_until_us
            .load(Ordering::Acquire)
            .min(deadline_us.saturating_sub(DISPATCH_ALLOWANCE.as_micros() as u64));
        let left = until.saturating_sub(crate::create_clock_us());
        (left > 0).then(|| Duration::from_micros(left).min(POLL))
    }

    pub(in crate::firecracker) async fn wait_for_on_wake(&self, deadline_us: u64) {
        while let Some(wait) = self.requests_held_for(deadline_us) {
            tokio::time::sleep(wait).await;
        }
    }

    pub(in crate::firecracker) fn block_for_on_wake(&self) {
        while let Some(wait) = self.requests_held_for(u64::MAX) {
            thread::sleep(wait);
        }
    }
}

impl Firecracker {
    /// Finds commands that the last node process recorded but did not start.
    pub(in crate::firecracker) fn resume_on_wake(&self) -> Result<(), VmmError> {
        let machines: Vec<_> = self.machines()?.values().cloned().collect();
        for vm in machines {
            if vm.sleep_state().is_none()
                && !vm.on_wake.running.load(Ordering::Acquire)
                && let Some(mut journal) = startup_journal(&vm.directory).map_err(driver_error)?
                && journal.on_wake_with(OnWakeStatus::Pending).is_some()
            {
                vm.on_wake.due.store(true, Ordering::Release);
                self.retry_on_wake(&vm);
            }
        }
        Ok(())
    }

    /// Returns whether a command still has to start.
    pub(in crate::firecracker) fn retry_on_wake(&self, vm: &Arc<Machine>) -> bool {
        if !vm.on_wake_due() {
            return false;
        }
        if vm.exited.load(Ordering::Acquire) || vm.removing.load(Ordering::Acquire) {
            vm.on_wake.due.store(false, Ordering::Release);
            return false;
        }
        if crate::retained_cutover_held() {
            return true;
        }
        let Ok(active) = vm.claim_guest(None) else {
            return true;
        };
        // `running` comes first, so a sleep never sees neither.
        vm.on_wake.running.store(true, Ordering::Release);
        vm.on_wake.due.store(false, Ordering::Release);
        if let Ok(Some(journal)) = read_journal(&vm.directory)
            && let Some(saved) = &journal.on_wake
        {
            vm.hold_requests(&saved.command);
        }
        // The thread takes over this count.
        std::mem::forget(active);
        vm.launch_on_wake();
        vm.on_wake_due()
    }
}

// `env` sets the variables, because older guest agents only accept arguments.
fn request(command: &OnWake, run: &OnWakeRun) -> Request {
    let mut argv = vec![
        "env".to_owned(),
        format!("PAPERPLANES_WAKE={}", run.source.as_str()),
        format!("PAPERPLANES_BOOT={}", run.boot),
    ];
    argv.extend(command.argv.iter().cloned());
    Request::Exec {
        argv,
        timeout_ms: Some(command.timeout_ms),
        vm_stats: false,
    }
}

fn record_reply(run: &mut OnWakeRun, reply: io::Result<Reply>) {
    run.status = OnWakeStatus::Failed;
    match reply {
        Ok(Reply::Exec(reply)) => {
            let result = reply.result;
            if result.timed_out == Some(true) {
                run.status = OnWakeStatus::TimedOut;
            } else if result.exit_code == 0 {
                run.status = OnWakeStatus::Succeeded;
            }
            run.exit_code = Some(result.exit_code);
            run.stdout = output_end(result.stdout);
            run.stderr = output_end(result.stderr);
        }
        reply => {
            if let Err(error) = &reply {
                tracing::warn!(%error, "on_wake command got no result");
            }
            run.stderr = "The sandbox returned no result for this command.".into();
        }
    }
}

fn output_end(output: String) -> String {
    let mut start = output.len().saturating_sub(OUTPUT_LIMIT);
    while !output.is_char_boundary(start) {
        start += 1;
    }
    output[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journal(command: OnWake) -> Journal {
        let mut journal: Journal = serde_json::from_str(include_str!("format-1.json")).unwrap();
        journal.phase = Phase::Awake;
        journal.lease = None;
        journal.on_wake = Some(SavedCommand { command, run: None });
        journal
    }

    fn command(wait_ms: u32) -> OnWake {
        OnWake {
            argv: vec!["/bin/refresh".into(), "--all".into()],
            timeout_ms: 1_000,
            wait_ms,
        }
    }

    fn machine(directory: &Path) -> Arc<Machine> {
        fs::create_dir_all(directory.join("root")).unwrap();
        let process = Process::new(Command::new("sleep").arg("30").spawn().unwrap()).unwrap();
        Arc::new(crate::firecracker::tests::test_machine_with_process(
            directory, process,
        ))
    }

    fn wait_until_done(vm: &Machine) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while vm.guest_operations.load(Ordering::Acquire) != 0 {
            assert!(Instant::now() < deadline, "the command never ended");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_command_knows_what_the_sandbox_woke_from() {
        for (memory_bytes, name) in [(1, "memory"), (0, "disk")] {
            let mut journal = journal(command(0));
            journal.memory_bytes = memory_bytes;
            journal.boot = 3;
            journal.schedule_on_wake();
            let run = journal.on_wake_run().unwrap();
            assert_eq!(run.status, OnWakeStatus::Pending);
            let Request::Exec {
                argv, timeout_ms, ..
            } = request(&command(0), run)
            else {
                panic!("expected a command");
            };
            assert_eq!(timeout_ms, Some(1_000));
            assert_eq!(
                argv,
                [
                    "env",
                    &format!("PAPERPLANES_WAKE={name}"),
                    "PAPERPLANES_BOOT=3",
                    "/bin/refresh",
                    "--all"
                ]
            );
        }
    }

    #[test]
    fn an_unreadable_command_does_not_damage_the_journal() {
        let mut value = serde_json::to_value(journal(command(0))).unwrap();
        value["on_wake"]["command"]["added_later"] = true.into();
        let read = decode_journal(serde_json::to_vec(&value).map_err(Into::into))
            .unwrap()
            .unwrap();
        assert!(read.on_wake.is_none());
        value.as_object_mut().unwrap().remove("on_wake");
        assert!(
            serde_json::from_value::<Journal>(value)
                .unwrap()
                .on_wake
                .is_none()
        );
    }

    #[test]
    fn output_keeps_its_end_and_stays_valid() {
        assert_eq!(output_end("short".into()), "short");
        let long = output_end(format!(
            "{}€{}",
            "a".repeat(10),
            "b".repeat(OUTPUT_LIMIT - 1)
        ));
        assert_eq!(long, "b".repeat(OUTPUT_LIMIT - 1));
    }

    // No guest answers here. The outcome must still be recorded, and exactly once.
    #[test]
    fn a_command_without_an_answer_fails_visibly_and_does_not_rerun() {
        let root = tempfile::tempdir().unwrap();
        let vm = machine(&root.path().join("jail"));
        let mut journal = journal(command(0));
        journal.schedule_on_wake();
        journal.save(&vm.directory).unwrap();
        vm.guest_operations.store(BLOCK_GUESTS, Ordering::Release);
        vm.admit_guests_after_wake(&journal);
        wait_until_done(&vm);
        let saved = read_journal(&vm.directory).unwrap().unwrap();
        let run = vm.on_wake_report(&saved).unwrap();
        assert_eq!(run.status, OnWakeStatus::Failed);
        assert!(!run.stderr.is_empty());
        vm.guest_operations.store(BLOCK_GUESTS, Ordering::Release);
        vm.admit_guests_after_wake(&saved);
        wait_until_done(&vm);
        let again = read_journal(&vm.directory).unwrap().unwrap();
        assert_eq!(again.on_wake_run(), saved.on_wake_run());
        vm.terminate_process().unwrap();
    }

    #[test]
    fn a_restart_runs_a_pending_command_but_never_a_started_one() {
        for status in [OnWakeStatus::Pending, OnWakeStatus::Running] {
            let root = tempfile::tempdir().unwrap();
            let node = crate::firecracker::retained::hold_tests::fixture_driver(root.path());
            let vm = machine(&root.path().join("jail"));
            let mut journal = journal(command(0));
            journal.schedule_on_wake();
            journal
                .on_wake
                .as_mut()
                .unwrap()
                .run
                .as_mut()
                .unwrap()
                .status = status;
            journal.save(&vm.directory).unwrap();
            node.machines().unwrap().insert(journal.id, Arc::clone(&vm));
            node.resume_on_wake().unwrap();
            wait_until_done(&vm);
            assert!(!vm.on_wake_due());
            let saved = read_journal(&vm.directory).unwrap().unwrap();
            let expected = if status == OnWakeStatus::Pending {
                OnWakeStatus::Failed
            } else {
                OnWakeStatus::Interrupted
            };
            assert_eq!(vm.on_wake_report(&saved).unwrap().status, expected);
            vm.terminate_process().unwrap();
        }
    }

    #[test]
    fn requests_wait_for_the_limit_and_keep_their_own_deadline() {
        let root = tempfile::tempdir().unwrap();
        let vm = machine(&root.path().join("jail"));
        assert!(vm.requests_held_for(u64::MAX).is_none());
        vm.hold_requests(&command(0));
        assert!(vm.requests_held_for(u64::MAX).is_none());
        vm.hold_requests(&command(10_000));
        assert!(vm.requests_held_for(u64::MAX).is_some());
        // Half a second is left, which the request needs to reach the guest.
        let deadline = crate::create_clock_us() + 500_000;
        assert!(vm.requests_held_for(deadline).is_none());
        vm.hold_requests(&command(50));
        let started = Instant::now();
        vm.block_for_on_wake();
        assert!(started.elapsed() >= Duration::from_millis(45));
        vm.terminate_process().unwrap();
    }
}
