use super::{
    gc::{CleanupPolicy, CleanupStatus, CleanupStopReason, CleanupTiming},
    recovery_tests::fixture_s3,
    *,
};
use crate::backup::{Chunk, tests::manifest};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::Response,
};
use std::{num::NonZeroU16, sync::Mutex};

const DATE: &str = "Wed, 21 Oct 2015 07:28:00 GMT";
const LIST_DATE: &str = "2015-10-21T07:28:00.000Z";
const NOW: i64 = 1_445_412_480_000 + 8 * ORPHAN_GRACE_MS;
const ACCOUNT: &str = "fault-fixture";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Write {
    Lock,
    Started,
    Policy,
    Journal,
    Snapshot,
    Chunk,
    ClearJournal,
    Release,
    Health,
    Waiting,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fault {
    SlowDown,
    LoseReply,
    LoseBeforeCommit,
    ReleaseNeverConfirmed,
}

struct MemoryBucket {
    target: Write,
    fault: Fault,
    hits: usize,
    writes: Vec<Write>,
    objects: BTreeMap<String, (String, Vec<u8>)>,
}

impl MemoryBucket {
    fn put(&mut self, key: String, data: Vec<u8>) {
        self.objects
            .insert(key, (format!("\"{}\"", Uuid::new_v4()), data));
    }

    fn write(&mut self, key: &str, method: &Method, data: &[u8]) -> Write {
        match (method, key) {
            (&Method::PUT, "test/coordination.json") => {
                let next = serde_json::from_slice::<serde_json::Value>(data).unwrap();
                let old = self
                    .objects
                    .get(key)
                    .map(|(_, body)| serde_json::from_slice::<serde_json::Value>(body).unwrap())
                    .unwrap_or_default();
                if next["gc"]["unconfirmed_write"] == true {
                    Write::Health
                } else if next["cleanup_waiting_until_ms"].is_number() {
                    Write::Waiting
                } else if !next["gc"].is_null() {
                    Write::Lock
                } else if !old["gc"].is_null() {
                    Write::Release
                } else {
                    Write::Other
                }
            }
            (&Method::PUT, "test/maintenance/cleanup-started") => Write::Started,
            (&Method::PUT, "test/maintenance/cleanup-policy.json") => Write::Policy,
            (&Method::PUT, "test/maintenance/cleanup-chunks-v1.json") => Write::Journal,
            (&Method::DELETE, "test/maintenance/cleanup-chunks-v1.json") => Write::ClearJournal,
            (&Method::DELETE, key) if key.starts_with("test/manifests/") => Write::Snapshot,
            (&Method::DELETE, key) if key.starts_with("test/chunks/") => Write::Chunk,
            _ => Write::Other,
        }
    }
}

fn reply(status: StatusCode, body: impl Into<Body>) -> Response {
    Response::builder()
        .status(status)
        .header(header::DATE, DATE)
        .body(body.into())
        .unwrap()
}

fn error(status: StatusCode, code: &str) -> Response {
    let mut response = reply(
        status,
        format!("<Error><Code>{code}</Code><Message>{code}</Message></Error>"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/xml".parse().unwrap());
    response
}

async fn respond(State(state): State<Arc<Mutex<MemoryBucket>>>, request: Request) -> Response {
    let (request, body) = request.into_parts();
    let body = to_bytes(body, 8 * 1024 * 1024).await.unwrap();
    let mut bucket = state.lock().unwrap();
    let path = request.uri.path();
    if let Some(query) = request
        .uri
        .query()
        .filter(|query| query.contains("list-type=2"))
    {
        let prefix = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("prefix="))
            .unwrap_or("")
            .replace("%2F", "/");
        let contents = bucket.objects.iter().filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, (etag, data))| {
                format!("<Contents><Key>{key}</Key><ETag>{etag}</ETag><LastModified>{LIST_DATE}</LastModified><Size>{}</Size></Contents>", data.len())
            }).collect::<String>();
        return reply(
            StatusCode::OK,
            format!(
                "<ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
            ),
        );
    }
    let key = path.strip_prefix("/local-bucket/").unwrap();
    let existing = bucket.objects.get(key);
    if matches!(request.method, Method::GET | Method::HEAD) {
        let Some((etag, data)) = existing else {
            return error(StatusCode::NOT_FOUND, "NoSuchKey");
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::ETAG, etag)
            .header(header::LAST_MODIFIED, DATE)
            .header(header::CONTENT_LENGTH, data.len())
            .body(if request.method == Method::HEAD {
                Body::empty()
            } else {
                Body::from(data.clone())
            })
            .unwrap();
    }
    if request.headers.contains_key(header::IF_NONE_MATCH) && existing.is_some()
        || request
            .headers
            .get(header::IF_MATCH)
            .is_some_and(|supplied| {
                existing.is_none_or(|(etag, _)| supplied.as_bytes() != etag.as_bytes())
            })
    {
        return error(StatusCode::PRECONDITION_FAILED, "PreconditionFailed");
    }
    let write = bucket.write(key, &request.method, &body);
    bucket.writes.push(write);
    let mut fault = None;
    if write == bucket.target && (bucket.hits == 0 || bucket.fault == Fault::ReleaseNeverConfirmed)
    {
        bucket.hits += 1;
        fault = Some(bucket.fault);
    }
    if fault == Some(Fault::SlowDown) {
        return error(StatusCode::SERVICE_UNAVAILABLE, "SlowDown");
    }
    if matches!(
        fault,
        Some(Fault::LoseBeforeCommit | Fault::ReleaseNeverConfirmed)
    ) {
        drop(bucket);
        std::panic::resume_unwind(Box::new("fixture dropped connection before commit"));
    }
    if request.method == Method::PUT {
        bucket.put(key.to_owned(), body.to_vec());
    } else if request.method == Method::DELETE {
        bucket.objects.remove(key);
    } else {
        panic!("unexpected method {}", request.method);
    }
    if fault == Some(Fault::LoseReply) {
        // Dropping the HTTP connection without a response exercises the real
        // SDK's ambiguous transport failure after the mutation takes effect.
        drop(bucket);
        std::panic::resume_unwind(Box::new("fixture dropped connection after commit"));
    }
    let status = if request.method == Method::PUT {
        StatusCode::OK
    } else {
        StatusCode::NO_CONTENT
    };
    reply(status, Body::empty())
}

async fn bucket(
    target: Write,
    fault: Fault,
) -> (S3, Arc<Mutex<MemoryBucket>>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut store = fixture_s3(format!("http://{}", listener.local_addr().unwrap()));
    store.account = Some(ACCOUNT.into());
    let state = Arc::new(Mutex::new(MemoryBucket {
        target,
        fault,
        hits: 0,
        writes: Vec::new(),
        objects: BTreeMap::new(),
    }));
    {
        let mut bucket = state.lock().unwrap();
        let mut snapshot = manifest();
        snapshot.account_id = Some(ACCOUNT.into());
        let digest = "b".repeat(64);
        snapshot.chunks = vec![Chunk {
            index: 0,
            sha256: digest.clone(),
        }];
        bucket.put(
            store.chunk_key(&digest),
            vec![0; crate::backup::CHUNK as usize],
        );
        bucket.put(
            store.manifest_key(snapshot.id, Some(snapshot.source.id)),
            serde_json::to_vec(&snapshot).unwrap(),
        );
        bucket.put(
            store.placement_key(
                DELETIONS,
                &Placement {
                    sandbox_id: snapshot.source.id,
                    generation: INITIAL_GENERATION,
                },
            ),
            Vec::new(),
        );
    }
    let app = Router::new().fallback(respond).with_state(state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (store, state, server)
}

fn policy() -> CleanupPolicy {
    CleanupPolicy {
        retention_days: NonZeroU16::new(7).unwrap(),
        tiered_retention: false,
    }
}

#[tokio::test]
async fn cleanup_recovers_when_each_conditional_write_is_refused_once() {
    for target in [
        Write::Lock,
        Write::Started,
        Write::Policy,
        Write::Journal,
        Write::Snapshot,
        Write::Chunk,
        Write::ClearJournal,
        Write::Release,
    ] {
        let (store, state, server) = bucket(target, Fault::SlowDown).await;
        let preview = store.preview_gc(NOW, policy()).await.unwrap();
        assert_eq!(preview.totals.snapshots, 1);
        assert_eq!(preview.totals.chunks, 1);
        let report = store.apply_gc(NOW, preview, CleanupTiming::default()).await;
        assert_eq!(
            report.status,
            CleanupStatus::Complete,
            "{target:?} {:?}",
            report.reason
        );
        assert_eq!(report.deleted.snapshots, 1, "{target:?}");
        assert_eq!(report.deleted.chunks, 1, "{target:?}");
        assert!(!report.more_remaining);
        assert_eq!(state.lock().unwrap().hits, 1, "{target:?}");
        assert!(
            store.registrations().await.unwrap().gc.is_none(),
            "{target:?}"
        );
        server.abort();
    }
    let (store, state, server) = bucket(Write::Waiting, Fault::SlowDown).await;
    store.signal_cleanup_waiting().await.unwrap();
    assert_eq!(state.lock().unwrap().hits, 1);
    server.abort();
}

#[tokio::test]
async fn cleanup_fences_each_unknown_mutation_and_reconciles_lock_replies() {
    for target in [
        Write::Lock,
        Write::Started,
        Write::Policy,
        Write::Journal,
        Write::Snapshot,
        Write::Chunk,
        Write::ClearJournal,
        Write::Release,
    ] {
        let (store, state, server) = bucket(target, Fault::LoseReply).await;
        let preview = store.preview_gc(NOW, policy()).await.unwrap();
        let report = store.apply_gc(NOW, preview, CleanupTiming::default()).await;
        assert_eq!(state.lock().unwrap().hits, 1, "{target:?}");
        let registrations = store.registrations().await.unwrap();
        if matches!(target, Write::Lock | Write::Release) {
            assert_eq!(report.status, CleanupStatus::Complete, "{target:?}");
            assert_eq!(report.deleted.chunks, 1, "{target:?}");
            assert!(registrations.gc.is_none());
        } else {
            assert_eq!(report.status, CleanupStatus::Unconfirmed, "{target:?}");
            assert!(registrations.gc.is_some(), "{target:?}");
            assert!(registrations.unconfirmed_gc, "{target:?}");
            assert!(
                matches!(store.transfer().await, Err(BackupError::Busy)),
                "{target:?}"
            );
            if matches!(target, Write::Snapshot | Write::Chunk) {
                assert_eq!(
                    report.reason,
                    Some(CleanupStopReason::UnconfirmedDelete),
                    "{target:?}"
                );
            }
            if target == Write::Snapshot {
                assert!(!state.lock().unwrap().writes.contains(&Write::Chunk));
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn cleanup_retries_a_lost_release_while_it_owns_the_lock_and_flags_exhaustion() {
    for fault in [Fault::LoseBeforeCommit, Fault::ReleaseNeverConfirmed] {
        let (store, state, server) = bucket(Write::Release, fault).await;
        let preview = store.preview_gc(NOW, policy()).await.unwrap();
        let report = store.apply_gc(NOW, preview, CleanupTiming::default()).await;
        let registrations = store.registrations().await.unwrap();
        let writes = &state.lock().unwrap().writes;
        assert!(
            writes
                .iter()
                .filter(|&&write| write == Write::Release)
                .count()
                > 1
        );
        if fault == Fault::LoseBeforeCommit {
            assert_eq!(report.status, CleanupStatus::Complete);
            assert!(registrations.gc.is_none());
        } else {
            assert_eq!(report.status, CleanupStatus::Unconfirmed);
            assert_eq!(report.reason, Some(CleanupStopReason::UnconfirmedLock));
            assert!(registrations.unconfirmed_gc);
        }
        server.abort();
    }
}
