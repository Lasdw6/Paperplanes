use super::*;
use crate::{HostedEnrollment, HostedProfile, RuntimeToken, node::NodeClient, runtime::Runtime};
use pp_api::{hosted as wire, placement as order};
use pp_store::Store;
use pp_vmm::{
    Vmm,
    firecracker::{DiskBudget, Firecracker, HostLimits},
};
use std::{
    collections::BTreeMap,
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

fn exec(vmm: &dyn Vmm, id: Uuid, script: &str) -> String {
    let pp_guest::Reply::Exec(reply) = vmm
        .guest(
            id,
            pp_guest::Request::exec(pp_api::ExecRequest {
                argv: vec!["/bin/sh".into(), "-ec".into(), script.into()],
                timeout_ms: Some(5_000),
            }),
        )
        .unwrap()
    else {
        panic!("expected guest result")
    };
    assert_eq!(reply.result.exit_code, 0, "{}", reply.result.stderr);
    reply.result.stdout
}

/// A stopped sandbox starts again with its last changes while its disk is here. After that,
/// the order is refused.
fn start_again_from_the_disk_that_stayed(
    runtime: &Arc<Runtime>,
    vmm: &Firecracker,
    enrollment: &HostedEnrollment,
    snapshot: Uuid,
    source: Uuid,
) {
    let wait = || Instant::now() + Duration::from_secs(120);
    let budget = || wire::Budget {
        deadline_ms: crate::runtime::now_ms().unwrap() + 120_000,
        remaining_ms: 120_000,
    };
    let ready = |outcome| match outcome {
        wire::CreateOutcome::Ready { sandbox, .. } => sandbox,
        other => panic!("{other:?}"),
    };
    let profile_id = enrollment.profiles.keys().next().unwrap().clone();
    let create = wire::Create {
        attempt: wire::Attempt {
            account_id: ACCOUNT.into(),
            host_id: "replacement".into(),
            attempt_key: "starts-again".into(),
            operation_id: "starts-again".into(),
        },
        profile_id: profile_id.clone(),
        profile_revision: "rev-1".into(),
        budget: budget(),
        metadata: BTreeMap::new(),
        timeout_seconds: None,
        binding: None,
    };
    let from = crate::runtime::backup::SnapshotSource {
        snapshot_id: snapshot,
        sandbox_id: source,
        profile_revision: None,
    };
    let first = ready(
        runtime
            .hosted_create(enrollment, create, Some(from), wait())
            .unwrap(),
    );
    let id = first.target.sandbox_id;
    let start = |previous: &wire::Sandbox| {
        let now = crate::runtime::now_ms().unwrap();
        let generation = previous.target.generation + 1;
        let claims = order::Claims {
            iss: "https://authority.example".into(),
            aud: order::AUDIENCE.into(),
            iat: now / 1000,
            exp: now / 1000 + 180,
            target: wire::Target {
                generation,
                ..previous.target.clone()
            },
            boot_id: crate::machine_boot_id().unwrap(),
            order: order::Place {
                operation_id: format!("start-{generation}"),
                profile_id: profile_id.clone(),
                profile_revision: "rev-1".into(),
                source: order::Source::RetainedDisk,
                predecessor: previous.target.clone(),
                fence: order::Fence::LocalRetainedDisk,
                fallback: None,
                revision_floor: previous.revision,
                lease_expires_at: previous.lease.expires_at.clone(),
                lease_maximum_at: previous.lease.maximum_expires_at.clone(),
                metadata: BTreeMap::new(),
                binding: None,
            },
        };
        runtime.place(enrollment, claims, budget(), wait(), None)
    };
    let stop = |target: &wire::Target| {
        vmm.retire(id).unwrap();
        runtime.reconcile_node().unwrap();
        let record = runtime.read_store().unwrap().hosted_record(target).unwrap();
        let stopped = record.unwrap().sandbox;
        assert_eq!(stopped.state, wire::SandboxState::Stopped);
        stopped
    };
    let mut previous = first;
    for content in ["first", "second"] {
        let write = format!("printf {content} > /root/placement-file; sync");
        exec(vmm, id, &write);
        let stopped = stop(&previous.target);
        let running = ready(start(&stopped).unwrap());
        assert_eq!(running.target.generation, stopped.target.generation + 1);
        assert_eq!(running.state, wire::SandboxState::Running);
        assert_eq!(running.lease.expires_at, stopped.lease.expires_at);
        assert_eq!(exec(vmm, id, "cat /root/placement-file"), content);
        // The same order again starts nothing. It says what became of that start.
        assert_eq!(
            ready(start(&stopped).unwrap()).state,
            wire::SandboxState::Running
        );
        assert_eq!(exec(vmm, id, "cat /root/placement-file"), content);
        previous = running;
    }
    let stopped = stop(&previous.target);
    runtime.enable_hosted_disk_release().unwrap();
    let until = wait();
    loop {
        runtime.release_finished_hosted_disks().unwrap();
        let store = runtime.read_store().unwrap();
        if store.hosted_disk(&stopped.target).unwrap().is_released() {
            break;
        }
        drop(store);
        assert!(Instant::now() < until, "the disk was not released");
        std::thread::sleep(Duration::from_millis(200));
    }
    for _ in 0..2 {
        assert!(matches!(
            start(&stopped),
            Err(crate::runtime::RuntimeError::Conflict(_))
        ));
    }
    assert!(!matches!(
        vmm.hosted_lease_status(id).unwrap(),
        pp_vmm::LeaseStatus::Live
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires local MinIO, Firecracker, KVM and an isolated root-owned test fixture"]
async fn minio_same_id_restore_from_committed_snapshot() {
    use std::os::unix::fs::MetadataExt;

    let directory =
        PathBuf::from(std::env::var_os("PP_WARM_POOL_TEST_DIR").expect("isolated fixture"));
    let store = create_bucket().await;
    let service = Arc::new(BackupService::new(
        Some(store.clone()),
        Policy::default(),
        500 * crate::backup::MIB,
        500 * crate::backup::MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    ));
    let mut vmm = Arc::new(
        Firecracker::open(
            &directory.join("assets"),
            &directory.join("state"),
            &directory.join("s"),
            &directory.join("db"),
            &PathBuf::from(std::env::var_os("PP_WARM_POOL_TEST_JAILER").unwrap()),
            &PathBuf::from(std::env::var_os("PP_WARM_POOL_TEST_FIRECRACKER").unwrap()),
            HostLimits {
                max_sandboxes: NonZeroU32::new(2).unwrap(),
                oversubscription: Default::default(),
                memory_reserve_mib: 0,
                disk_reserve_mib: 0,
                disk_budget: DiskBudget {
                    bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
                    read_mib_per_sec: None,
                    write_mib_per_sec: None,
                    read_iops: None,
                    write_iops: None,
                    burst_credit_mib: 3_072,
                    peak_mib_per_sec: None,
                    ops_per_sec: None,
                    active_sandboxes: NonZeroU32::new(2).unwrap(),
                    max_weight_vcpus: NonZeroU16::MIN,
                },
                network_setup_concurrency: NonZeroUsize::MIN,
            },
        )
        .unwrap(),
    );
    Arc::get_mut(&mut vmm).unwrap().set_sleep_options(true, 1);
    let mut profile = pp_profile::built_in_profiles()
        .unwrap()
        .into_iter()
        .find(|p| p.id == "agent")
        .unwrap();
    profile.start = pp_profile::StartMode::Cold;
    profile.resources.memory_mb = NonZeroU32::new(512).unwrap();
    let image_mib = std::fs::metadata(directory.join("assets/agent-rootfs.ext4"))
        .unwrap()
        .len()
        .div_ceil(crate::backup::MIB);
    profile.resources.disk_mb = NonZeroU32::new(u32::try_from(image_mib).unwrap()).unwrap();
    let id = Uuid::new_v4();
    let (snapshot, profile) = tokio::task::spawn_blocking({
        let vmm = Arc::clone(&vmm);
        let service = Arc::clone(&service);
        move || {
            let config = crate::node::machine_config(vmm.as_ref(), &profile).unwrap();
            vmm.create(id, &config).unwrap();
            vmm.start(id).unwrap();
            exec(
                vmm.as_ref(),
                id,
                "printf from-snapshot > /root/placement-file; sync",
            );
            let (mut disk, layout, captured_at_ms) = vmm.capture_disk(id).unwrap();
            let mut manifest = manifest();
            manifest.account_id = Some(ACCOUNT.into());
            manifest.source.id = id;
            manifest.source.profile_id = profile.id.clone();
            manifest.guest = profile.guest.clone();
            manifest.disk = layout;
            manifest.captured_at_ms = captured_at_ms;
            manifest.chunks.clear();
            service
                .upload(
                    &|| Ok(()),
                    crate::backup::Disk::File(disk.file.as_file_mut()),
                    &mut manifest,
                    None,
                    Some(&crate::backup::CapturePlacement {
                        generation: NonZeroU64::new(2).unwrap(),
                        host_id: DEAD_HOST.into(),
                    }),
                    &mut Ok(()),
                )
                .unwrap();
            vmm.delete(id).unwrap();
            (manifest.id, profile)
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        store
            .manifest_for_generation(snapshot, Some(id), NonZeroU64::MIN)
            .await,
        Err(BackupError::Missing)
    ));
    let (saved, _) = store
        .manifest_for_generation(snapshot, Some(id), NonZeroU64::new(2).unwrap())
        .await
        .unwrap();
    assert!(!saved.chunks.is_empty());

    let path = directory.join("node.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let busy = service.transfer.clone().try_acquire_owned().unwrap();
    let router = crate::node::node_router_with_backup(
        vmm.clone(),
        RuntimeToken::new("node-fixture").unwrap(),
        Some(service),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    tokio::task::spawn_blocking(move || {
        let command_node =
            Arc::new(NodeClient::new(path.clone(), uid, "node-fixture".into()).unwrap());
        let node = NodeClient::new(path, uid, "node-fixture".into()).unwrap();
        let command_config = crate::node::machine_config(vmm.as_ref(), &profile).unwrap();
        let profile_id = profile.id.clone();
        let runtime = Arc::new(
            Runtime::new(
                Store::open(&directory.join("db/placements.sqlite"), "local").unwrap(),
                &[profile],
                Some(node),
                NonZeroU32::new(2).unwrap(),
            )
            .unwrap(),
        );
        let enrollment = HostedEnrollment {
            account_id: ACCOUNT.into(),
            host_id: "replacement".into(),
            data_origin: "https://host.example".into(),
            trust_root_id: "root".into(),
            profiles: BTreeMap::from([(
                profile_id.clone(),
                HostedProfile {
                    revision: "rev-1".into(),
                    lease: wire::LeasePolicy {
                        default_seconds: 120,
                        maximum_seconds: 300,
                    },
                },
            )]),
            retained_disk_limit_mib: NonZeroU32::MAX,
            release_finished_disks: false,
        };
        runtime.pin_hosted(&enrollment).unwrap();
        let target = wire::Target {
            account_id: ACCOUNT.into(),
            host_id: "replacement".into(),
            sandbox_id: id,
            generation: 4,
        };
        let now = crate::runtime::now_ms().unwrap();
        let timestamp = crate::runtime::hosted::from_ms;
        let predecessor = wire::Target {
            host_id: DEAD_HOST.into(),
            generation: 3,
            ..target.clone()
        };
        let evidence = order::Fence::RuntimeReleased {
            evidence_id: "retired-receipt".into(),
        };
        let claims = order::Claims {
            iss: "https://authority.example".into(),
            aud: order::AUDIENCE.into(),
            iat: now / 1000,
            exp: now / 1000 + 180,
            target: target.clone(),
            boot_id: crate::machine_boot_id().unwrap(),
            order: order::Place {
                operation_id: "restore-snapshot".into(),
                profile_id: profile_id.clone(),
                profile_revision: "rev-1".into(),
                source: order::Source::Snapshot {
                    snapshot_id: snapshot,
                    generation: 2,
                },
                predecessor: predecessor.clone(),
                fence: evidence.clone(),
                fallback: Some(order::SnapshotFallback {
                    latest_confirmed_snapshot_id: snapshot,
                    snapshot_release: order::SnapshotRelease {
                        target: wire::Target {
                            generation: 2,
                            host_id: "old".into(),
                            ..target.clone()
                        },
                        fence: order::Fence::InstanceTerminated {
                            evidence_id: "fixture".into(),
                        },
                    },
                    superseded: vec![order::SupersededSource {
                        target: predecessor,
                        started_from: order::Origin::Snapshot {
                            snapshot_id: snapshot,
                        },
                        fence: evidence,
                    }],
                }),
                revision_floor: 8,
                lease_expires_at: timestamp(now + 180_000).unwrap(),
                lease_maximum_at: timestamp(now + 240_000).unwrap(),
                metadata: BTreeMap::new(),
                binding: None,
            },
        };
        let run = |claims| {
            runtime
                .place(
                    &enrollment,
                    claims,
                    wire::Budget {
                        deadline_ms: now + 120_000,
                        remaining_ms: 120_000,
                    },
                    Instant::now() + Duration::from_secs(120),
                    None,
                )
                .unwrap()
        };
        assert!(matches!(
            run(claims.clone()),
            wire::CreateOutcome::Pending { .. }
        ));
        drop(busy);
        // The first order on a server waits for the check of its image, and says so
        // after a few seconds. The same order is then sent again.
        let checked_by = Instant::now() + Duration::from_secs(120);
        let first = loop {
            match run(claims.clone()) {
                wire::CreateOutcome::Pending { .. } if Instant::now() < checked_by => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                outcome => break outcome,
            }
        };
        assert!(
            matches!(&first, wire::CreateOutcome::Ready { sandbox, .. }
            if sandbox.target == target && sandbox.revision == 9),
            "{first:?}"
        );
        assert_eq!(run(claims), first);
        assert_eq!(
            exec(vmm.as_ref(), id, "cat /root/placement-file"),
            "from-snapshot"
        );
        assert!(vmm.check_placement_guest(id, 2).is_err());
        let sleep = |id| {
            let sleep_deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let result = vmm.sleep(
                    id,
                    pp_profile::SleepPolicy {
                        enabled: true,
                        idle_seconds: NonZeroU32::MIN,
                        allow_background: false,
                        allow_connections: false,
                        max_sleep_seconds: NonZeroU32::new(900).unwrap(),
                    },
                );
                match result {
                    Ok(()) => break,
                    Err(pp_vmm::VmmError::SleepBusy | pp_vmm::VmmError::IdleSleepRefused(_))
                        if Instant::now() < sleep_deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    error => panic!("could not sleep restored sandbox: {error:?}"),
                }
            }
        };
        sleep(id);
        assert_eq!(
            vmm.sandbox_power(id).unwrap().power,
            pp_api::power::SleepState::Asleep
        );
        let released = |released| match released {
            crate::runtime::Released::To(found) => found,
            crate::runtime::Released::NotBackedUp(refusal) => {
                panic!("refused: {:?}", refusal.reason)
            }
        };
        // Nobody backed this sandbox up since it slept, and the owner gives that up.
        let without_changes = order::FinalSnapshot::Known {
            snapshot_id: snapshot,
            generation: 2,
            disk: Some(order::FinalDisk {
                covered: false,
                captured_at: Some(timestamp(saved.captured_at_ms).unwrap()),
                reason: Some(order::DiskGap::NotBackedUp),
            }),
        };
        let superseded = wire::Target {
            generation: 5,
            ..target.clone()
        };
        let parked_at_ms = vmm.sandbox_power(id).unwrap().parked_at_ms;
        let final_snapshot = runtime
            .supersede_placement(
                &superseded,
                &wire::Target {
                    host_id: "next-host".into(),
                    generation: 6,
                    ..target.clone()
                },
                // The order names a generation that never came here. The disk is the one
                // of the copy that did.
                Some(crate::runtime::disk_state(&target, parked_at_ms)),
                Instant::now() + Duration::from_secs(30),
                None,
            )
            .unwrap();
        assert_eq!(released(final_snapshot), without_changes);
        assert!(matches!(
            vmm.hosted_lease_status(id).unwrap(),
            pp_vmm::LeaseStatus::Retired { .. }
        ));
        let kept = directory
            .join("s/retained")
            .join(id.to_string())
            .join("root");
        assert!(kept.is_dir());
        assert!(!kept.join("sleep-memory").exists());
        assert!(!kept.join("sleep-vmstate").exists());
        assert!(vmm.wake(id, true).is_err());
        let actual_successor = wire::Target {
            host_id: "actual-successor".into(),
            generation: 5,
            ..target.clone()
        };
        for _ in 0..2 {
            let found = runtime
                .supersede_placement(
                    &target,
                    &actual_successor,
                    None,
                    Instant::now() + Duration::from_secs(30),
                    None,
                )
                .unwrap();
            assert!(
                matches!(released(found), order::FinalSnapshot::Known { snapshot_id, .. }
                    if snapshot_id == snapshot)
            );
        }

        let budget = wire::Budget {
            deadline_ms: crate::runtime::now_ms().unwrap() + 120_000,
            remaining_ms: 120_000,
        };
        assert!(matches!(runtime.hosted_delete(wire::Delete {
            target: target.clone(), operation_id: "delete-placement".into(),
            originating_key_id: "fixture-key".into(), budget: budget.clone(),
        }).unwrap(), wire::DeleteOutcome::Absent { target: deleted, .. } if deleted == target));
        assert!(
            vmm.pending_placement_prunes()
                .unwrap()
                .iter()
                .any(|(expired, _)| *expired == id)
        );
        let copy = runtime
            .hosted_create(
                &enrollment,
                wire::Create {
                    attempt: wire::Attempt {
                        account_id: ACCOUNT.into(),
                        host_id: "replacement".into(),
                        attempt_key: "copy-snapshot".into(),
                        operation_id: "copy-snapshot".into(),
                    },
                    profile_id,
                    profile_revision: "rev-1".into(),
                    budget,
                    metadata: BTreeMap::new(),
                    timeout_seconds: None,
                    binding: None,
                },
                Some(crate::runtime::backup::SnapshotSource {
                    snapshot_id: snapshot,
                    sandbox_id: id,
                    profile_revision: None,
                }),
                Instant::now() + Duration::from_secs(120),
            )
            .unwrap();
        let wire::CreateOutcome::Ready { sandbox, .. } = copy else {
            panic!("copy failed: {copy:?}")
        };
        assert_ne!(sandbox.target.sandbox_id, id);
        assert_eq!(sandbox.target.generation, 1);
        assert_eq!(
            exec(
                vmm.as_ref(),
                sandbox.target.sandbox_id,
                "cat /root/placement-file"
            ),
            "from-snapshot"
        );
        let legacy = sandbox.target;
        let release = || {
            runtime.supersede_placement(
                &legacy,
                &wire::Target {
                    generation: 2,
                    host_id: "next-host".into(),
                    ..legacy.clone()
                },
                None,
                Instant::now() + Duration::from_secs(30),
                None,
            )
        };
        assert!(matches!(
            release(),
            Err(crate::runtime::RuntimeError::Driver(
                pp_vmm::VmmError::PlacementAwake
            ))
        ));
        assert_eq!(
            exec(vmm.as_ref(), legacy.sandbox_id, "cat /root/placement-file"),
            "from-snapshot"
        );
        sleep(legacy.sandbox_id);
        // It has no backup of its own yet, so the release makes one.
        let saved_by = Instant::now() + Duration::from_secs(120);
        let found = loop {
            match release().unwrap() {
                crate::runtime::Released::NotBackedUp(refusal)
                    if refusal.reason == order::DiskGap::InProgress
                        && Instant::now() < saved_by => {}
                found => break released(found),
            }
        };
        let order::FinalSnapshot::Known {
            snapshot_id,
            disk: Some(disk),
            ..
        } = found
        else {
            panic!("the release names no backup with its disk");
        };
        assert_ne!(snapshot_id, snapshot);
        assert!(disk.covered, "{disk:?}");
        assert!(matches!(runtime.hosted_delete(wire::Delete {
            target: legacy.clone(), operation_id: "delete-moved-copy".into(),
            originating_key_id: "fixture-key".into(), budget: wire::Budget {
                deadline_ms: crate::runtime::now_ms().unwrap() + 15_000,
                remaining_ms: 15_000,
            },
        }).unwrap(), wire::DeleteOutcome::Absent { target: deleted, .. } if deleted == legacy));
        assert!(
            vmm.pending_placement_prunes()
                .unwrap()
                .iter()
                .any(|(expired, _)| *expired == legacy.sandbox_id)
        );
        start_again_from_the_disk_that_stayed(&runtime, vmm.as_ref(), &enrollment, snapshot, id);
        let command_id = Uuid::new_v4();
        vmm.create(command_id, &command_config).unwrap();
        vmm.start(command_id).unwrap();
        let guest_node = command_node.clone();
        let command = tokio::runtime::Handle::current().spawn(async move {
            guest_node
                .call_guest(
                    command_id,
                    pp_guest::Request::exec(pp_api::ExecRequest {
                        argv: vec![
                            "/bin/sh".into(),
                            "-ec".into(),
                            "touch /tmp/placement-delete-exec; sleep 90".into(),
                        ],
                        timeout_ms: Some(100_000),
                    }),
                    None,
                    pp_vmm::create_clock_us() + 5_000_000,
                )
                .await
        });
        let waiting = Instant::now() + Duration::from_secs(10);
        loop {
            if exec(
                vmm.as_ref(),
                command_id,
                "if test -e /tmp/placement-delete-exec; then echo started; fi",
            )
            .trim()
                == "started"
            {
                break;
            }
            assert!(Instant::now() < waiting && !command.is_finished());
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!command.is_finished());
        assert!(matches!(
            command_node
                .call_with_timeout(
                    crate::node::NodeRequest::Delete { id: command_id },
                    Some(Duration::from_secs(10))
                )
                .unwrap(),
            crate::node::NodeReply::Ok
        ));
        assert!(vmm.confirm_hosted_disk_missing(command_id).unwrap());
        let _ = tokio::runtime::Handle::current().block_on(command).unwrap();
    })
    .await
    .unwrap();
    let pin = format!(
        "{}/{id}/{snapshot}",
        store.placement_key(PINS, &placement(id, 4))
    );
    assert!(
        store.get(&pin, 1).await.is_ok(),
        "source is pinned by the restored generation"
    );
    server.abort();
}
