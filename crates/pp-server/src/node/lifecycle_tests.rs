use super::*;
use crate::runtime::{CreateOutcome, Runtime, RuntimeError};
use pp_api::CreateSandbox;
use pp_store::Store;
use pp_vmm::{FakeVmm, PreparedImage};
use std::{fs, io, num::NonZeroU32, path::PathBuf, sync::mpsc, thread, time::Instant};
use tokio::{net::TcpListener, sync::oneshot, task::spawn_blocking};

struct Gate {
    entered: oneshot::Sender<Uuid>,
    cancelled: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

struct SlowWarm {
    driver: FakeVmm,
    artifacts: PathBuf,
    gate: Mutex<Option<Gate>>,
}

impl Vmm for SlowWarm {
    fn capabilities(&self) -> Capabilities {
        self.driver.capabilities()
    }

    fn prepare_image(&self, guest: &pp_profile::Guest) -> Result<PreparedImage, VmmError> {
        self.driver.prepare_image(guest)
    }

    fn create(&self, id: Uuid, config: &MachineConfig) -> Result<(), VmmError> {
        let dir = self.artifacts.join(id.to_string());
        fs::create_dir(&dir).map_err(driver_error)?;
        for name in ["jail", "netns", "tap"] {
            fs::create_dir(dir.join(name)).map_err(driver_error)?;
        }
        self.driver.create(id, config)
    }

    fn start(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.start(id)
    }

    fn start_warm(
        &self,
        id: Uuid,
        _profile: &str,
        config: &MachineConfig,
        cancelled: &AtomicBool,
    ) -> Result<(), VmmError> {
        if let Some(gate) = self.gate.lock().unwrap().take() {
            gate.entered.send(id).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancelled.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline, "Delete did not cancel the claim");
                thread::sleep(Duration::from_millis(1));
            }
            gate.cancelled.send(()).unwrap();
            gate.release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        // Simulate a launch past its last cancellation checkpoint.
        self.create(id, config)?;
        self.start(id)
    }

    fn pause(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.pause(id)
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

    fn delete(&self, id: Uuid) -> Result<(), VmmError> {
        self.driver.delete(id)?;
        match fs::remove_dir_all(self.artifacts.join(id.to_string())) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(driver_error(error)),
        }
    }

    fn inventory(&self) -> Result<Vec<Uuid>, VmmError> {
        self.driver.inventory()
    }

    fn untracked_jails(&self) -> Result<Vec<Uuid>, VmmError> {
        let live = self.inventory()?;
        Ok(fs::read_dir(&self.artifacts)
            .map_err(driver_error)?
            .map(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .filter(|id| !live.contains(id))
            .collect())
    }
}

const TOKEN: &str = "warm-lifecycle-test-token";

fn client(address: std::net::SocketAddr) -> NodeClient {
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_millis(600)))
        .build()
        .new_agent();
    NodeClient::with_agent(format!("http://{address}/node"), TOKEN.into(), agent).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_warm_create_is_joined_before_capacity_is_released() {
    let artifacts = tempfile::tempdir().unwrap();
    let (entered, saw_entered) = oneshot::channel();
    let (cancelled, saw_cancelled) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let fixture = SlowWarm {
        driver: FakeVmm::default(),
        artifacts: artifacts.path().to_owned(),
        gate: Mutex::new(Some(Gate {
            entered,
            cancelled,
            release: released,
        })),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            node_router(fixture, RuntimeToken::new(TOKEN).unwrap()),
        )
        .await
        .unwrap();
    });
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.start = StartMode::Warm { pool_size: None };
    let request = CreateSandbox {
        profile_id: profile.id.clone(),
        labels: Default::default(),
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
                expires_at_us: create_deadline_us(),
            }),
            Err(VmmError::Driver(error)) if error.contains("cancelled")
        ));
        let orphan = Uuid::new_v4();
        assert!(matches!(
            client
                .call(NodeRequest::Create {
                    id: orphan,
                    profile: Box::new(profile),
                    expires_at_us: create_deadline_us(),
                })
                .unwrap(),
            NodeReply::Ok
        ));
        let orphan_jail = artifacts.path().join(Uuid::new_v4().to_string());
        fs::create_dir(&orphan_jail).unwrap();
        assert!(matches!(
            client.call(NodeRequest::Inventory).unwrap(),
            NodeReply::Inventory { machines, .. } if machines == vec![orphan]
        ));
        runtime.reconcile_node().unwrap();
        assert!(matches!(
            client.call(NodeRequest::Inventory).unwrap(),
            NodeReply::Inventory { machines, untracked_jails }
                if machines.is_empty() && untracked_jails.is_empty()
        ));
        assert!(fs::read_dir(artifacts.path()).unwrap().next().is_none());
        let Ok(CreateOutcome::Ready(replacement)) =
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
