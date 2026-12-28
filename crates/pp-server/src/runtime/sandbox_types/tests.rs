use super::*;
use crate::runtime::hosted::HostedProfile;
use pp_api::hosted::{Attempt, Budget, Create, CreateOutcome, RejectionReason};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Barrier,
    time::{Duration, Instant},
};

const MAX: NonZeroU32 = NonZeroU32::new(240).unwrap();

fn fixtures() -> Value {
    serde_json::from_str(include_str!(
        "../../../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
    ))
    .unwrap()
}

fn enrollment() -> HostedEnrollment {
    HostedEnrollment {
        account_id: "test-account".into(),
        host_id: "test-host".into(),
        data_origin: "https://sandbox.example.test".into(),
        trust_root_id: "test-root".into(),
        profiles: BTreeMap::from([(
            "agent".into(),
            HostedProfile {
                revision: "enrolled-agent-r1".into(),
                lease: LeasePolicy {
                    default_seconds: 1800,
                    maximum_seconds: 86400,
                },
            },
        )]),
        retained_disk_limit_mib: NonZeroU32::new(4 * 1024 * 1024).unwrap(),
        release_finished_disks: false,
    }
}

fn runtime(store: Store, enrollment: &HostedEnrollment) -> Runtime {
    let runtime =
        Runtime::new(store, &pp_profile::built_in_profiles().unwrap(), None, MAX).unwrap();
    runtime.pin_hosted(enrollment).unwrap();
    runtime
}

fn put(
    runtime: &Runtime,
    enrollment: &HostedEnrollment,
    request: Value,
) -> Result<TypePutResult, RuntimeError> {
    runtime.put_hosted_type(
        enrollment,
        serde_json::from_value(request).unwrap(),
        |_, _| Err(TypeError::ApprovalRequired),
    )
}

fn type_request(spec: Value, id: &str, version: u64) -> Value {
    let spec_value: TypeSpec = serde_json::from_value(spec.clone()).unwrap();
    let revision = format!(
        "sha256-{:x}",
        Sha256::digest(spec_value.canonical().unwrap())
    );
    json!({
        "account_id": "test-account", "host_id": "test-host",
        "type_id": id, "version": version, "revision": revision, "spec": spec,
        "active": true, "retain_only": false,
    })
}

fn create(
    runtime: &Runtime,
    enrollment: &HostedEnrollment,
    id: &str,
    revision: &str,
    index: usize,
) -> CreateOutcome {
    runtime
        .hosted_create(
            enrollment,
            Create {
                attempt: Attempt {
                    account_id: enrollment.account_id.clone(),
                    host_id: enrollment.host_id.clone(),
                    attempt_key: format!("attempt-{index}"),
                    operation_id: format!("operation-{index}"),
                },
                profile_id: id.into(),
                profile_revision: revision.into(),
                timeout_seconds: None,
                metadata: BTreeMap::new(),
                binding: None,
                budget: Budget {
                    deadline_ms: 0,
                    remaining_ms: 0,
                },
            },
            None,
            Instant::now() + Duration::from_secs(30),
        )
        .unwrap()
}

#[test]
fn canonical_preset_fixtures_compile_with_the_expected_warm_and_cold_profiles() {
    let fixture = fixtures();
    let base = pp_profile::built_in_profiles().unwrap().remove(0);
    for (name, expected) in fixture["presets"].as_object().unwrap() {
        let spec: TypeSpec = serde_json::from_value(expected["spec"].clone()).unwrap();
        let revision = expected["revision"].as_str().unwrap();
        assert_eq!(spec.verify(revision).unwrap(), expected["canonical"]);
        let profile = spec.compile(name, revision, &base, MAX).unwrap();
        assert_eq!(profile.resources.vcpu.get(), spec.resources.vcpu.get());
        assert_eq!(profile.resources.memory_mb, spec.resources.memory_mb);
        assert_eq!(profile.resources.disk_mb, spec.resources.disk_mb);
        assert_eq!(profile.resources.shm_mb, spec.resources.shm_mb);
        assert_eq!(profile.egress.mode, EgressMode::DenyByDefault);
        if name == "agent" {
            assert_eq!(profile, base);
        } else {
            assert_eq!(profile.start, StartMode::Cold);
            assert!(profile.id.starts_with("tv-"));
        }
    }
}

#[test]
fn type_admission_counts_across_edits_and_does_not_count_other_warm_aliases() {
    let enrollment = enrollment();
    let runtime = runtime(Store::in_memory("local").unwrap(), &enrollment);
    let mut spec = fixtures()["presets"]["agent"]["spec"].clone();
    spec["max_per_server"] = json!(2);
    let first = type_request(spec.clone(), "agent", 2);
    let first_revision = first["revision"].as_str().unwrap().to_owned();
    put(&runtime, &enrollment, first).unwrap();
    let alias = type_request(spec.clone(), "extra", 1);
    let alias_revision = alias["revision"].as_str().unwrap().to_owned();
    put(&runtime, &enrollment, alias).unwrap();
    let first = create(&runtime, &enrollment, "agent", &first_revision, 1);
    assert!(matches!(first, CreateOutcome::Ready { .. }), "{first:?}");
    spec["lease"]["default_seconds"] = json!(120);
    let second = type_request(spec.clone(), "agent", 3);
    let second_revision = second["revision"].as_str().unwrap().to_owned();
    put(&runtime, &enrollment, second).unwrap();
    let second = create(&runtime, &enrollment, "agent", &second_revision, 2);
    assert!(matches!(second, CreateOutcome::Ready { .. }), "{second:?}");
    spec["lease"]["default_seconds"] = json!(240);
    let third = type_request(spec, "agent", 4);
    let third_revision = third["revision"].as_str().unwrap().to_owned();
    put(&runtime, &enrollment, third).unwrap();
    let third = create(&runtime, &enrollment, "agent", &third_revision, 3);
    assert!(
        matches!(
            third,
            CreateOutcome::Rejected {
                reason: RejectionReason::Capacity,
                ..
            }
        ),
        "{third:?}"
    );
    for index in 4..=5 {
        let alias = create(&runtime, &enrollment, "extra", &alias_revision, index);
        assert!(matches!(alias, CreateOutcome::Ready { .. }), "{alias:?}");
    }
    let store = runtime.read_store().unwrap();
    let versions = store.hosted_type_versions(&enrollment.account_id).unwrap();
    assert!(versions.iter().all(|version| version.catalog_id == "agent"));
    assert!(matches!(
        runtime.profile("agent").unwrap().unwrap().start,
        StartMode::Warm { .. }
    ));
}

#[test]
fn one_hundred_creates_racing_an_edit_use_one_complete_revision() {
    let enrollment = enrollment();
    let runtime = runtime(Store::in_memory("local").unwrap(), &enrollment);
    let mut spec = fixtures()["presets"]["browser"]["spec"].clone();
    let first = type_request(spec.clone(), "browser", 1);
    let revision_one = first["revision"].as_str().unwrap().to_owned();
    put(&runtime, &enrollment, first).unwrap();
    spec["resources"]["memory_mb"] = json!(4096);
    spec["lease"]["default_seconds"] = json!(120);
    let second = type_request(spec, "browser", 2);
    let revision_two = second["revision"].as_str().unwrap().to_owned();
    let barrier = Barrier::new(11);
    let results = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..10)
            .map(|worker| {
                let barrier = &barrier;
                let runtime = &runtime;
                let enrollment = &enrollment;
                let revision_one = &revision_one;
                let revision_two = &revision_two;
                scope.spawn(move || {
                    barrier.wait();
                    (0..10)
                        .map(|offset| {
                            let revision = if offset % 2 == 0 {
                                revision_one
                            } else {
                                revision_two
                            };
                            create(
                                runtime,
                                enrollment,
                                "browser",
                                revision,
                                worker * 10 + offset,
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        barrier.wait();
        put(&runtime, &enrollment, second).unwrap();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.len(), 100);
    let mut ready = 0;
    let store = runtime.read_store().unwrap();
    for result in results {
        match result {
            CreateOutcome::Ready { sandbox, .. } => {
                ready += 1;
                assert_eq!(sandbox.profile_id, "browser");
                let (type_id, revision) = store
                    .hosted_sandbox_type(sandbox.target.sandbox_id)
                    .unwrap()
                    .unwrap();
                assert_eq!(type_id, "browser");
                assert_eq!(revision, sandbox.profile_revision);
                let local = store.sandbox(sandbox.target.sandbox_id).unwrap().unwrap().0;
                let definition = runtime.profile(&local.profile_id).unwrap().unwrap();
                let seconds = super::super::hosted::parse_ms(&sandbox.lease.expires_at).unwrap()
                    - super::super::hosted::parse_ms(&sandbox.lease.ready_at).unwrap();
                if revision == revision_one {
                    assert_eq!(definition.resources.memory_mb.get(), 2048);
                    assert_eq!(seconds, 3_600_000);
                } else {
                    assert_eq!(revision, revision_two);
                    assert_eq!(definition.resources.memory_mb.get(), 4096);
                    assert_eq!(seconds, 120_000);
                }
            }
            CreateOutcome::Rejected {
                reason: RejectionReason::ProfileUnavailable,
                ..
            } => {}
            unexpected => panic!("{unexpected:?}"),
        }
    }
    assert!(ready >= 50);
}

#[test]
fn restart_recovers_a_commit_before_the_api_updates_its_profiles() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("runtime.sqlite");
    let enrollment = enrollment();
    let original = runtime(Store::open(&database, "local").unwrap(), &enrollment);
    let spec: TypeSpec =
        serde_json::from_value(fixtures()["presets"]["browser"]["spec"].clone()).unwrap();
    let canonical = spec.canonical().unwrap();
    let revision = format!("sha256-{:x}", Sha256::digest(&canonical));
    let base = original.profile("agent").unwrap().unwrap();
    let profile = spec.compile("browser", &revision, &base, MAX).unwrap();
    original
        .store()
        .unwrap()
        .update_hosted_type(HostedTypeUpdate {
            account: &enrollment.account_id,
            current: Some(&HostedTypeState {
                type_id: "browser".into(),
                revision: revision.clone(),
                version: 1,
                active: true,
                baseline: false,
                internet_closed_version: 1,
            }),
            retained: Some(&HostedTypeVersion {
                type_id: "browser".into(),
                revision: revision.clone(),
                catalog_id: profile.id.clone(),
                spec: canonical,
                internet_authorized_version: 0,
            }),
            stop_fallback: None,
            profile: Some(&profile),
            now_ms: 1,
            enrolled_agent: true,
        })
        .unwrap();
    assert!(original.profile(&profile.id).unwrap().is_none());
    drop(original);
    let reopened = runtime(Store::open(&database, "local").unwrap(), &enrollment);
    let recovered = create(&reopened, &enrollment, "browser", &revision, 1);
    assert!(
        matches!(recovered, CreateOutcome::Ready { .. }),
        "{recovered:?}"
    );
}

#[test]
fn retained_revision_resolves_for_restore_on_both_hosts_without_accepting_new_creates() {
    let mut enrolled = enrollment();
    let source = runtime(Store::in_memory("local").unwrap(), &enrolled);
    let mut spec = fixtures()["presets"]["browser"]["spec"].clone();
    let original = type_request(spec.clone(), "browser", 1);
    let revision = original["revision"].as_str().unwrap().to_owned();
    put(&source, &enrolled, original.clone()).unwrap();
    spec["resources"]["memory_mb"] = json!(4096);
    put(&source, &enrolled, type_request(spec, "browser", 2)).unwrap();
    let old_catalog = {
        let store = source.read_store().unwrap();
        let selected = source
            .select_hosted_type(&store, &enrolled, "browser", &revision, true)
            .unwrap()
            .unwrap();
        assert_eq!(selected.profile.resources.memory_mb.get(), 2048);
        assert!(
            source
                .select_hosted_type(&store, &enrolled, "browser", &revision, false)
                .unwrap()
                .is_none()
        );
        selected.profile.id.clone()
    };

    enrolled.host_id = "replacement-host".into();
    let replacement = runtime(Store::in_memory("local").unwrap(), &enrolled);
    let mut install = original;
    install["host_id"] = json!("replacement-host");
    install["retain_only"] = json!(true);
    put(&replacement, &enrolled, install).unwrap();
    let store = replacement.read_store().unwrap();
    let selected = replacement
        .select_hosted_type(&store, &enrolled, "browser", &revision, true)
        .unwrap()
        .unwrap();
    assert_eq!(selected.profile.id, old_catalog);
    assert!(
        replacement
            .select_hosted_type(&store, &enrolled, "browser", &revision, false)
            .unwrap()
            .is_none()
    );
}

#[test]
fn excess_active_types_fail_atomically_without_replacing_the_implicit_agent() {
    let enrolled = enrollment();
    let runtime = runtime(Store::in_memory("local").unwrap(), &enrolled);
    let spec = fixtures()["presets"]["agent"]["spec"].clone();
    for index in 0..49 {
        put(
            &runtime,
            &enrolled,
            type_request(spec.clone(), &format!("type-{index}"), 1),
        )
        .unwrap();
    }
    let error = put(&runtime, &enrolled, type_request(spec, "overflow", 1))
        .err()
        .unwrap();
    assert!(
        matches!(error, RuntimeError::SandboxType(TypeError::TooMany)),
        "{error}"
    );
    let store = runtime.read_store().unwrap();
    assert_eq!(
        store
            .hosted_type_versions(&enrolled.account_id)
            .unwrap()
            .len(),
        49
    );
    assert!(
        store
            .hosted_type(&enrolled.account_id, "agent")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .hosted_type(&enrolled.account_id, "overflow")
            .unwrap()
            .is_none()
    );
}

#[test]
fn stopped_records_share_the_revision_budget_and_the_baseline_has_one_extra_record() {
    let enrolled = enrollment();
    let runtime = runtime(Store::in_memory("local").unwrap(), &enrolled);
    let mut baseline = fixtures()["baseline"]["stop"].clone();
    baseline["account_id"] = json!(enrolled.account_id);
    baseline["host_id"] = json!(enrolled.host_id);
    put(&runtime, &enrolled, baseline).unwrap();
    let spec = fixtures()["presets"]["agent"]["spec"].clone();
    for index in 0..200 {
        let mut request = type_request(spec.clone(), &format!("type-{index:03}"), 1);
        request["active"] = json!(index < 50);
        put(&runtime, &enrolled, request).unwrap();
    }
    let mut extra = type_request(spec, "overflow", 1);
    extra["active"] = json!(false);
    assert!(matches!(
        put(&runtime, &enrolled, extra),
        Err(RuntimeError::SandboxType(TypeError::TooMany))
    ));
    let catalog = runtime.list_hosted_types(&enrolled.account_id).unwrap();
    assert_eq!(catalog["types"].as_array().unwrap().len(), 201);
    assert_eq!(catalog["versions"].as_array().unwrap().len(), 200);
    assert_eq!(catalog["types"][0]["baseline"], true);
    assert_eq!(catalog["types"][200]["active"], false);
}

#[test]
fn retaining_or_preparing_to_offer_an_open_revision_does_not_grant_approval() {
    let enrolled = enrollment();
    let runtime = runtime(Store::in_memory("local").unwrap(), &enrolled);
    let fixtures = fixtures();
    let mut open = fixtures["runtime_put_open"].clone();
    open.as_object_mut().unwrap().remove("approval");
    let revision = open["revision"].as_str().unwrap().to_owned();
    let mut retained = open.clone();
    retained["retain_only"] = json!(true);
    assert!(matches!(
        put(&runtime, &enrolled, retained),
        Err(RuntimeError::SandboxType(TypeError::ApprovalRequired))
    ));

    put(&runtime, &enrolled, fixtures["runtime_put"].clone()).unwrap();
    let mut stopped = open.clone();
    stopped["active"] = json!(false);
    put(&runtime, &enrolled, stopped).unwrap();
    {
        let store = runtime.read_store().unwrap();
        assert!(
            runtime
                .select_hosted_type(&store, &enrolled, "browser", &revision, true)
                .unwrap()
                .is_none()
        );
    }
    open["version"] = json!(5);
    assert!(matches!(
        put(&runtime, &enrolled, open),
        Err(RuntimeError::SandboxType(TypeError::ApprovalRequired))
    ));
}

#[test]
fn a_closed_agent_cannot_reopen_or_restore_its_open_baseline() {
    let enrolled = enrollment();
    let mut profiles = pp_profile::built_in_profiles().unwrap();
    profiles[0].egress.mode = EgressMode::Internet;
    let runtime = Runtime::new(Store::in_memory("local").unwrap(), &profiles, None, MAX).unwrap();
    runtime.pin_hosted(&enrolled).unwrap();
    let spec = fixtures()["presets"]["agent"]["spec"].clone();
    let mut open_spec = spec.clone();
    open_spec["internet"] = json!("open");
    let original = type_request(open_spec.clone(), "agent", 2);
    put(&runtime, &enrolled, original.clone()).unwrap();
    put(&runtime, &enrolled, type_request(spec, "agent", 3)).unwrap();
    assert!(matches!(
        put(&runtime, &enrolled, original),
        Err(RuntimeError::SandboxType(TypeError::Stale))
    ));
    assert!(matches!(
        put(&runtime, &enrolled, type_request(open_spec, "agent", 4)),
        Err(RuntimeError::SandboxType(TypeError::ApprovalRequired))
    ));

    let mut baseline = fixtures()["baseline"]["offer"].clone();
    baseline["account_id"] = json!(enrolled.account_id);
    baseline["host_id"] = json!(enrolled.host_id);
    baseline["version"] = json!(5);
    assert!(matches!(
        put(&runtime, &enrolled, baseline),
        Err(RuntimeError::SandboxType(TypeError::Stale))
    ));
    let store = runtime.read_store().unwrap();
    assert!(
        runtime
            .hosted_baseline(&store, &enrolled, "agent", "enrolled-agent-r1", true)
            .unwrap()
            .is_none()
    );
}

#[test]
fn matching_a_warm_profile_never_inherits_its_sleep_policy_for_a_versioned_create() {
    let enrolled = enrollment();
    let mut profiles = pp_profile::built_in_profiles().unwrap();
    let sleep = pp_profile::SleepPolicy {
        enabled: true,
        idle_seconds: NonZeroU32::MIN,
        allow_background: false,
        allow_connections: false,
        max_sleep_seconds: NonZeroU32::new(3600).unwrap(),
    };
    profiles[0].sleep = Some(sleep);
    let runtime = Runtime::new(Store::in_memory("local").unwrap(), &profiles, None, MAX).unwrap();
    runtime.pin_hosted(&enrolled).unwrap();
    let request = type_request(fixtures()["presets"]["agent"]["spec"].clone(), "alias", 1);
    let revision = request["revision"].as_str().unwrap().to_owned();
    put(&runtime, &enrolled, request).unwrap();
    let verify = |outcome, expected| {
        let CreateOutcome::Ready { sandbox, .. } = outcome else {
            panic!("create failed: {outcome:?}")
        };
        let store = runtime.read_store().unwrap();
        let id = sandbox.target.sandbox_id;
        assert_eq!(store.sandbox(id).unwrap().unwrap().0.profile_id, "agent");
        assert_eq!(store.sandbox_sleep_policy(id).unwrap(), expected);
    };
    verify(
        create(&runtime, &enrolled, "agent", "enrolled-agent-r1", 1),
        Some(sleep),
    );
    verify(create(&runtime, &enrolled, "alias", &revision, 2), None);
}

#[test]
fn blocking_an_open_warm_agent_is_cold_and_a_type_cap_cannot_raise_the_disk_share() {
    let mut base = pp_profile::built_in_profiles().unwrap().remove(0);
    base.egress.mode = EgressMode::Internet;
    assert!(matches!(base.start, StartMode::Warm { .. }));
    let mut spec = fixtures()["presets"]["agent"]["spec"].clone();
    spec["max_per_server"] = json!(1);
    let request = type_request(spec, "blocked", 1);
    let request: TypePut = serde_json::from_value(request).unwrap();
    let profile = request
        .spec
        .unwrap()
        .compile("blocked", &request.revision, &base, MAX)
        .unwrap();
    assert_eq!(profile.resources, base.resources);
    assert_eq!(profile.start, StartMode::Cold);
    assert_eq!(profile.egress.mode, EgressMode::DenyByDefault);
    assert_ne!(profile.id, base.id);
    assert_eq!(profile.admission.max_per_node, MAX);
}

#[test]
fn a_stop_ignores_smaller_host_ceilings_and_does_not_approve_an_unknown_open_type() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("state.sqlite3");
    let mut enrolled = enrollment();
    let original = runtime(Store::open(&database, "local").unwrap(), &enrolled);
    let mut spec = fixtures()["presets"]["browser"]["spec"].clone();
    spec["max_per_server"] = json!(16);
    let offered = type_request(spec.clone(), "browser", 1);
    put(&original, &enrolled, offered.clone()).unwrap();
    drop(original);

    let open = |enrolled: &HostedEnrollment, cap| {
        let runtime = Runtime::new(
            Store::open(&database, "local").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            None,
            NonZeroU32::new(cap).unwrap(),
        )
        .unwrap();
        runtime.pin_hosted(enrolled).unwrap();
        runtime
    };
    {
        let runtime = open(&enrolled, 2);
        let mut stop = offered;
        stop["version"] = json!(2);
        stop["active"] = json!(false);
        put(&runtime, &enrolled, stop.clone()).unwrap();
        stop["version"] = json!(3);
        stop["active"] = json!(true);
        assert!(matches!(
            put(&runtime, &enrolled, stop),
            Err(RuntimeError::SandboxType(TypeError::LimitExceeded))
        ));
    }
    enrolled.retained_disk_limit_mib = NonZeroU32::new(4096).unwrap();
    {
        let runtime = open(&enrolled, 20);
        let mut stop = type_request(spec.clone(), "browser", 3);
        stop["active"] = json!(false);
        put(&runtime, &enrolled, stop.clone()).unwrap();
        stop["active"] = json!(true);
        stop["version"] = json!(4);
        assert!(matches!(
            put(&runtime, &enrolled, stop),
            Err(RuntimeError::SandboxType(TypeError::TooLarge {
                resource: "disk_mb",
                ..
            }))
        ));
    }
    enrolled.retained_disk_limit_mib = NonZeroU32::MAX;
    let runtime = open(&enrolled, 20);
    spec["internet"] = json!("open");
    let mut stop = type_request(spec, "unseen", 4);
    stop["active"] = json!(false);
    let revision = stop["revision"].as_str().unwrap().to_owned();
    put(&runtime, &enrolled, stop.clone()).unwrap();
    let catalog = runtime.list_hosted_types(&enrolled.account_id).unwrap();
    assert_eq!(catalog["types"][1]["active"], false);
    let store = runtime.read_store().unwrap();
    assert!(
        runtime
            .select_hosted_type(&store, &enrolled, "unseen", &revision, true)
            .unwrap()
            .is_none()
    );
    drop(store);
    stop["active"] = json!(true);
    stop["version"] = json!(5);
    assert!(matches!(
        put(&runtime, &enrolled, stop),
        Err(RuntimeError::SandboxType(TypeError::ApprovalRequired))
    ));
}

#[test]
fn full_catalog_stops_an_existing_type_without_claiming_the_unseen_revision() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("state.sqlite3");
    let enrolled = enrollment();
    let mut profiles = pp_profile::built_in_profiles().unwrap();
    profiles[0].egress.mode = EgressMode::Internet;
    let open = || {
        let runtime = Runtime::new(
            Store::open(&database, "local").unwrap(),
            &profiles,
            None,
            MAX,
        )
        .unwrap();
        runtime.pin_hosted(&enrolled).unwrap();
        runtime
    };
    let runtime = open();
    let spec = fixtures()["presets"]["browser"]["spec"].clone();
    let mut open_spec = spec.clone();
    open_spec["internet"] = json!("open");
    let offer = type_request(open_spec, "browser", 1);
    let old_revision = offer["revision"].as_str().unwrap();
    runtime
        .put_hosted_type(
            &enrolled,
            serde_json::from_value(offer.clone()).unwrap(),
            |_, _| Ok(1),
        )
        .unwrap();
    assert!(matches!(
        create(&runtime, &enrolled, "browser", old_revision, 1),
        CreateOutcome::Ready { .. }
    ));
    for index in 0..199 {
        let mut stopped = type_request(spec.clone(), &format!("reserved-{index:03}"), 1);
        stopped["active"] = json!(false);
        put(&runtime, &enrolled, stopped).unwrap();
    }

    let mut stop = type_request(spec.clone(), "browser", 2);
    stop["active"] = json!(false);
    let unseen_revision = stop["revision"].as_str().unwrap();
    let result = put(&runtime, &enrolled, stop.clone()).unwrap();
    assert_eq!(result.result, "applied");
    assert_eq!(result.revision, unseen_revision);
    let mut agent_stop = type_request(spec, "agent", 2);
    agent_stop["active"] = json!(false);
    put(&runtime, &enrolled, agent_stop).unwrap();

    let assert_stopped = |runtime: &Runtime| {
        let catalog = runtime.list_hosted_types(&enrolled.account_id).unwrap();
        let rows = catalog["types"].as_array().unwrap();
        let browser = rows.iter().find(|row| row["type_id"] == "browser").unwrap();
        let agent = rows.iter().find(|row| row["type_id"] == "agent").unwrap();
        assert_eq!(browser["revision"], old_revision);
        assert_eq!(browser["version"], 2);
        assert_eq!(browser["active"], false);
        assert_eq!(agent["baseline"], true);
        assert_eq!(agent["active"], false);
        assert_eq!(agent["revision"], "enrolled-agent-r1");
        assert_eq!(catalog["versions"].as_array().unwrap().len(), 200);
        assert!(
            !catalog["versions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["revision"] == unseen_revision && row["type_id"] == "browser")
        );
        assert!(matches!(
            create(runtime, &enrolled, "browser", unseen_revision, 2),
            CreateOutcome::Rejected {
                reason: RejectionReason::ProfileUnavailable,
                ..
            }
        ));
        let store = runtime.read_store().unwrap();
        assert!(
            runtime
                .select_hosted_type(&store, &enrolled, "browser", unseen_revision, true)
                .unwrap()
                .is_none()
        );
        assert!(
            runtime
                .select_hosted_type(&store, &enrolled, "browser", old_revision, true)
                .unwrap()
                .is_none()
        );
        assert!(
            runtime
                .hosted_baseline(&store, &enrolled, "agent", "enrolled-agent-r1", true)
                .unwrap()
                .is_none()
        );
    };
    assert_stopped(&runtime);
    drop(runtime);

    let runtime = open();
    assert_stopped(&runtime);
    assert_eq!(put(&runtime, &enrolled, stop).unwrap().result, "unchanged");
    assert!(matches!(
        put(&runtime, &enrolled, offer),
        Err(RuntimeError::SandboxType(TypeError::Stale))
    ));
    let mut baseline_offer = fixtures()["baseline"]["offer"].clone();
    baseline_offer["account_id"] = json!(enrolled.account_id);
    baseline_offer["host_id"] = json!(enrolled.host_id);
    baseline_offer["version"] = json!(3);
    assert!(matches!(
        put(&runtime, &enrolled, baseline_offer),
        Err(RuntimeError::SandboxType(TypeError::ApprovalRequired))
    ));
}

#[test]
fn an_inactive_retain_only_put_still_checks_host_limits() {
    let mut enrolled = enrollment();
    enrolled.retained_disk_limit_mib = NonZeroU32::new(4096).unwrap();
    let runtime = runtime(Store::in_memory("local").unwrap(), &enrolled);
    let mut retain = fixtures()["runtime_put"].clone();
    retain["active"] = json!(false);
    retain["retain_only"] = json!(true);
    assert!(matches!(
        put(&runtime, &enrolled, retain),
        Err(RuntimeError::SandboxType(TypeError::TooLarge {
            resource: "disk_mb",
            ..
        }))
    ));
    let catalog = runtime.list_hosted_types(&enrolled.account_id).unwrap();
    assert_eq!(catalog, json!({"types": [], "versions": []}));
}

#[test]
fn an_old_approval_on_a_stopped_revision_cannot_carry_forward_after_a_close() {
    let enrolled = enrollment();
    let runtime = runtime(Store::in_memory("local").unwrap(), &enrolled);
    let blocked = fixtures()["presets"]["browser"]["spec"].clone();
    let mut open = blocked.clone();
    open["internet"] = json!("open");
    let initial = type_request(open.clone(), "browser", 1);
    runtime
        .put_hosted_type(
            &enrolled,
            serde_json::from_value(initial).unwrap(),
            |_, _| Ok(1),
        )
        .unwrap();
    put(&runtime, &enrolled, type_request(blocked, "browser", 2)).unwrap();
    let mut stop = type_request(open.clone(), "browser", 3);
    stop["active"] = json!(false);
    put(&runtime, &enrolled, stop.clone()).unwrap();
    let catalog = runtime.list_hosted_types(&enrolled.account_id).unwrap();
    assert_eq!(catalog["types"][0]["revision"], stop["revision"]);
    assert_eq!(catalog["types"][0]["internet_closed_version"], 2);
    open["lease"]["default_seconds"] = json!(900);
    let edit = type_request(open, "browser", 4);
    assert!(matches!(
        put(&runtime, &enrolled, edit),
        Err(RuntimeError::SandboxType(TypeError::ApprovalRequired))
    ));
}
