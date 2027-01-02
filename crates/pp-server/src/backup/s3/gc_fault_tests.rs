use super::{
    gc::{CleanupPolicy, CleanupResult, CleanupStatus, CleanupStopReason, CleanupTiming},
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
use std::{num::NonZeroU16, ops::Bound, sync::Mutex, time::Instant};
use tokio::sync::Notify;

const DATE: &str = "Wed, 21 Oct 2015 07:28:00 GMT";
const RECENT_HTTP_DATE: &str = "Thu, 29 Oct 2015 07:28:00 GMT";
const RECENT_DATE: &str = "2015-10-29T07:28:00.000Z";
const LIST_DATE: &str = "2015-10-21T07:28:00.000Z";
pub(in crate::backup) const NOW: i64 = 1_445_412_480_000 + 8 * ORPHAN_GRACE_MS;
pub(in crate::backup) const ACCOUNT: &str = "fault-fixture";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::backup) enum Write {
    Lock,
    Transfer,
    Started,
    Policy,
    Journal,
    Snapshot,
    ManifestPut,
    Chunk,
    ClearJournal,
    Release,
    Health,
    Waiting,
    SleepFile,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::backup) enum Fault {
    SlowDown,
    LoseReply,
    LoseBeforeCommit,
    ReleaseNeverConfirmed,
    RefuseFor(Duration),
    RefuseWithHealth,
}

#[derive(Default)]
pub(super) struct ScanPause {
    pub(super) reached: Notify,
    pub(super) resume: Notify,
}

pub(in crate::backup) struct MemoryBucket {
    target: Write,
    fault: Fault,
    hits: usize,
    pub(in crate::backup) writes: Vec<Write>,
    pub(in crate::backup) objects: BTreeMap<String, (String, Vec<u8>)>,
    first_refusal: Option<Instant>,
    list_delay: Duration,
    chunk_scans: usize,
    locked_inventory_pages: usize,
    list_pages: usize,
    pub(in crate::backup) storage_date: &'static str,
    recent_manifests: std::collections::HashSet<String>,
    /// The checksums that came with uploads, as S3 keeps them.
    pub(in crate::backup) checksums: BTreeMap<String, String>,
    pub(in crate::backup) list_dates: BTreeMap<String, &'static str>,
    pause_chunks: Option<Arc<ScanPause>>,
    /// Holds the first delete of data, before it takes effect.
    pub(super) pause_delete: Option<Arc<ScanPause>>,
    /// A method and the start of the keys for which the role has no right.
    pub(in crate::backup) deny: Option<(&'static str, &'static str)>,
    drop_on_get: Option<String>,
    /// A file, and the content that it has after the next read.
    pub(in crate::backup) changes_after_get: Option<(String, Vec<u8>)>,
    /// Holds the next delete of data until it arrives much later.
    pub(super) hold_delete: Option<Arc<Notify>>,
    pub(super) held: Vec<HeldDelete>,
    /// As an S3-compatible store might do it.
    pub(super) ignores_signing_time: bool,
    /// What it answers to requests that are signed with an old time, instead of a check.
    pub(super) old_request_error: Option<&'static str>,
    /// The signing times of all deletes.
    pub(super) signing_times: Vec<i64>,
    /// Data that went although it was not on the list of the cleanup with the lock.
    pub(super) unlisted: Vec<String>,
    refused_coordination_reads: usize,
    refuse_reads: Option<(StatusCode, Instant, usize)>,
    /// Writes until S3 cannot be reached any more, and whether it still stores the last.
    pub(in crate::backup) gone_after: Option<(usize, bool)>,
    gone: bool,
    /// Reads of data, but not of marks, that fail as if S3 had a problem.
    pub(in crate::backup) failing_reads: usize,
    /// Also those that only ask whether the data is there.
    pub(in crate::backup) failing_lookups: bool,
}

pub(super) struct HeldDelete {
    key: String,
    etag: String,
    signed_at_ms: i64,
}

pub(super) fn millis(date: &str) -> i64 {
    let date = DateTime::from_str(date, DateTimeFormat::HttpDate).unwrap();
    date.to_millis().unwrap()
}

/// What S3 reads from `X-Amz-Date`.
fn signing_time(headers: &header::HeaderMap) -> i64 {
    let date = headers["x-amz-date"].to_str().unwrap();
    let part = |range: std::ops::Range<usize>| &date[range];
    let (day, time) = (
        [part(0..4), part(4..6), part(6..8)].join("-"),
        [part(9..11), part(11..13), part(13..15)].join(":"),
    );
    let date = DateTime::from_str(&format!("{day}T{time}Z"), DateTimeFormat::DateTime).unwrap();
    date.to_millis().unwrap()
}

impl MemoryBucket {
    pub(in crate::backup) fn writes(&self) -> &[Write] {
        &self.writes
    }

    pub(in crate::backup) fn come_back(&mut self) {
        self.gone = false;
        self.gone_after = None;
    }

    fn lock_lists(&self, key: &str) -> bool {
        let Some((_, data)) = self.objects.get("test/coordination.json") else {
            return false;
        };
        serde_json::from_slice::<Coordination>(data)
            .unwrap()
            .lock_lists(key)
    }

    /// S3 compares the signing time with its own clock when a request arrives.
    fn refuses_signing_time(&self, signed_at_ms: i64) -> bool {
        !self.ignores_signing_time
            && (millis(self.storage_date) - signed_at_ms).abs() > 15 * 60 * 1000
    }

    /// The held deletes reach S3 now. Returns how many of them remove something.
    pub(in crate::backup) fn deliver_held(&mut self) -> usize {
        let held = std::mem::take(&mut self.held);
        held.into_iter()
            .filter(|delete| {
                let matches = !self.refuses_signing_time(delete.signed_at_ms)
                    && self
                        .objects
                        .get(&delete.key)
                        .is_some_and(|(etag, _)| *etag == delete.etag);
                matches && self.objects.remove(&delete.key).is_some()
            })
            .count()
    }

    pub(super) fn put(&mut self, key: String, data: Vec<u8>) {
        if key.starts_with("test/manifests/")
            && serde_json::from_slice::<Manifest>(&data)
                .is_ok_and(|snapshot| snapshot.captured_at_ms == NOW as u64)
        {
            self.recent_manifests.insert(key.clone());
        }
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
                } else if next["transfers"].as_array().map_or(0, Vec::len)
                    > old["transfers"].as_array().map_or(0, Vec::len)
                {
                    Write::Transfer
                } else {
                    Write::Other
                }
            }
            (&Method::PUT, "test/maintenance/cleanup-started") => Write::Started,
            (&Method::PUT, "test/maintenance/cleanup-policy.json") => Write::Policy,
            (&Method::PUT, "test/maintenance/cleanup-chunks-v1.json") => Write::Journal,
            (&Method::DELETE, "test/maintenance/cleanup-chunks-v1.json") => Write::ClearJournal,
            (&Method::PUT, key) if key.starts_with("test/manifests/") => Write::ManifestPut,
            (&Method::PUT, key) if key.starts_with("test/sleep/") => Write::SleepFile,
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
    let body = to_bytes(body, 36 * 1024 * 1024).await.unwrap();
    let path = request.uri.path();
    let deny = state.lock().unwrap().deny;
    if deny.is_some_and(|(method, prefix)| match method {
        "LIST" => request.uri.query().is_some_and(|query| {
            query.contains("list-type=2") && query.replace("%2F", "/").contains(prefix)
        }),
        method => request.method == method && path.contains(prefix),
    }) {
        return error(StatusCode::FORBIDDEN, "AccessDenied");
    }
    if state.lock().unwrap().gone {
        return error(StatusCode::FORBIDDEN, "AccessDenied");
    }
    if let Some(query) = request
        .uri
        .query()
        .filter(|query| query.contains("list-type=2"))
    {
        let delay = state.lock().unwrap().list_delay;
        tokio::time::sleep(delay).await;
        let parameter = |name: &str| {
            query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                (key == name).then(|| value.replace("%2F", "/"))
            })
        };
        let prefix = parameter("prefix").unwrap_or_default();
        let token = parameter("continuation-token");
        let max = parameter("max-keys")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1000)
            .min(1000);
        if prefix == "test/chunks/" && token.is_none() {
            let pause = state.lock().unwrap().pause_chunks.take();
            if let Some(pause) = pause {
                pause.reached.notify_one();
                pause.resume.notified().await;
            }
        }
        let mut bucket = state.lock().unwrap();
        if max > 1 {
            bucket.list_pages += 1;
            if prefix == "test/chunks/" && token.is_none() {
                bucket.chunk_scans += 1;
            }
            if bucket
                .objects
                .get("test/coordination.json")
                .is_some_and(|(_, data)| {
                    !serde_json::from_slice::<serde_json::Value>(data).unwrap()["gc"].is_null()
                })
            {
                bucket.locked_inventory_pages += 1;
            }
        }
        let start = token
            .as_ref()
            .map_or(Bound::Included(&prefix), Bound::Excluded);
        let mut page = bucket
            .objects
            .range::<String, _>((start, Bound::Unbounded))
            .take_while(|(key, _)| key.starts_with(&prefix))
            .peekable();
        let mut contents = String::new();
        let mut last = None;
        for (key, (etag, data)) in page.by_ref().take(max) {
            use std::fmt::Write as _;
            let modified = if let Some(date) = bucket.list_dates.get(key) {
                date
            } else if key.starts_with("test/chunks/ffffffff")
                || bucket.recent_manifests.contains(key)
            {
                RECENT_DATE
            } else {
                LIST_DATE
            };
            write!(
                contents,
                "<Contents><Key>{key}</Key><ETag>{etag}</ETag><LastModified>{modified}</LastModified><Size>{}</Size></Contents>",
                data.len()
            ).unwrap();
            last = Some(key);
        }
        let truncated = page.peek().is_some();
        if let Some(last) = last.filter(|_| truncated) {
            use std::fmt::Write as _;
            write!(
                contents,
                "<NextContinuationToken>{last}</NextContinuationToken>"
            )
            .unwrap();
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::DATE, bucket.storage_date)
            .body(Body::from(format!(
                "<ListBucketResult><IsTruncated>{truncated}</IsTruncated>{contents}</ListBucketResult>"
            )))
            .unwrap();
    }
    let key = path.strip_prefix("/local-bucket/").unwrap();
    let signed_at_ms = signing_time(&request.headers);
    // The bucket is years behind, which only matters for requests with a signing time of
    // their own. A read has one if it asks for a proof, and then it asks for one byte.
    if request.method == Method::DELETE || request.headers.contains_key(header::RANGE) {
        let bucket = state.lock().unwrap();
        if let Some(code) = bucket.old_request_error {
            return error(StatusCode::SERVICE_UNAVAILABLE, code);
        }
        if bucket.refuses_signing_time(signed_at_ms) {
            return error(StatusCode::FORBIDDEN, "RequestTimeTooSkewed");
        }
    }
    if request.method == Method::DELETE {
        state.lock().unwrap().signing_times.push(signed_at_ms);
    }
    if request.method == Method::DELETE && !key.starts_with("test/maintenance/cleanup-") {
        let hold = {
            let mut bucket = state.lock().unwrap();
            let hold = bucket.hold_delete.take();
            if hold.is_some() {
                bucket.held.push(HeldDelete {
                    key: key.to_owned(),
                    etag: request.headers[header::IF_MATCH].to_str().unwrap().into(),
                    signed_at_ms,
                });
            }
            hold
        };
        if let Some(hold) = hold {
            hold.notify_one();
            return std::future::pending().await;
        }
        let pause = state.lock().unwrap().pause_delete.take();
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.resume.notified().await;
            if state.lock().unwrap().refuses_signing_time(signed_at_ms) {
                return error(StatusCode::FORBIDDEN, "RequestTimeTooSkewed");
            }
        }
    }
    let mut bucket = state.lock().unwrap();
    if request.method == Method::GET {
        if bucket.drop_on_get.as_deref() == Some(key) {
            bucket.drop_on_get = None;
            bucket.objects.remove(key);
        }
        if key == "test/coordination.json"
            && let Some((status, until, minimum)) = bucket.refuse_reads
            && (Instant::now() < until || bucket.refused_coordination_reads < minimum)
        {
            bucket.refused_coordination_reads += 1;
            let code = if status == StatusCode::FORBIDDEN {
                "AccessDenied"
            } else {
                "SlowDown"
            };
            return error(status, code);
        }
    }
    if (request.method == Method::GET || request.method == Method::HEAD && bucket.failing_lookups)
        && bucket.failing_reads != 0
        && (key.contains("/memory/") || key.contains("/chunks/"))
    {
        bucket.failing_reads -= 1;
        return error(StatusCode::INTERNAL_SERVER_ERROR, "InternalError");
    }
    let existing = bucket.objects.get(key);
    if matches!(request.method, Method::GET | Method::HEAD) {
        let modified = if bucket.recent_manifests.contains(key) {
            RECENT_HTTP_DATE
        } else {
            DATE
        };
        let Some((etag, data)) = existing.cloned() else {
            return error(StatusCode::NOT_FOUND, "NoSuchKey");
        };
        if request.method == Method::GET
            && let Some((key, next)) = bucket.changes_after_get.take_if(|next| next.0 == key)
        {
            bucket.put(key, next);
        }
        let mut response = Response::builder();
        if request.method == Method::HEAD
            && request.headers.contains_key("x-amz-checksum-mode")
            && let Some(checksum) = bucket.checksums.get(key)
        {
            response = response.header("x-amz-checksum-sha256", checksum);
        }
        return response
            .status(StatusCode::OK)
            .header(header::ETAG, etag)
            .header(header::LAST_MODIFIED, modified)
            .header(header::DATE, bucket.storage_date)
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
    if let Some((left, stored)) = &mut bucket.gone_after {
        if *left == 0 {
            fault = Some(if *stored {
                Fault::LoseReply
            } else {
                Fault::LoseBeforeCommit
            });
            bucket.gone = true;
        } else {
            *left -= 1;
        }
    }
    if write == bucket.target {
        match bucket.fault {
            Fault::RefuseFor(duration) => {
                let since = bucket.first_refusal.get_or_insert_with(Instant::now);
                if since.elapsed() < duration {
                    fault = Some(Fault::SlowDown);
                }
            }
            Fault::RefuseWithHealth => fault = Some(Fault::SlowDown),
            other if bucket.hits == 0 || other == Fault::ReleaseNeverConfirmed => {
                fault = Some(other);
            }
            _ => {}
        }
    }
    if write == Write::Health && bucket.fault == Fault::RefuseWithHealth {
        fault = Some(Fault::SlowDown);
    }
    if fault.is_some() {
        bucket.hits += 1;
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
        bucket.checksums.remove(key);
        if let Some(checksum) = request.headers.get("x-amz-checksum-sha256") {
            let checksum = checksum.to_str().unwrap().to_owned();
            bucket.checksums.insert(key.to_owned(), checksum);
        }
        bucket.put(key.to_owned(), body.to_vec());
    } else if request.method == Method::DELETE {
        bucket.objects.remove(key);
        if !key.starts_with("test/maintenance/") && !bucket.lock_lists(key) {
            bucket.unlisted.push(key.to_owned());
        }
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

pub(in crate::backup) async fn bucket(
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
        first_refusal: None,
        list_delay: Duration::ZERO,
        chunk_scans: 0,
        locked_inventory_pages: 0,
        list_pages: 0,
        storage_date: DATE,
        recent_manifests: std::collections::HashSet::new(),
        checksums: BTreeMap::new(),
        list_dates: BTreeMap::new(),
        pause_chunks: None,
        pause_delete: None,
        deny: None,
        drop_on_get: None,
        changes_after_get: None,
        hold_delete: None,
        held: Vec::new(),
        ignores_signing_time: false,
        old_request_error: None,
        signing_times: Vec::new(),
        unlisted: Vec::new(),
        refused_coordination_reads: 0,
        refuse_reads: None,
        gone_after: None,
        gone: false,
        failing_reads: 0,
        failing_lookups: false,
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

pub(super) fn policy() -> CleanupPolicy {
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
        let report = store
            .apply_gc(
                NOW,
                preview,
                CleanupTiming {
                    lock_limit: Duration::from_secs(4),
                    run_limit: Duration::from_secs(15),
                },
            )
            .await;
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

#[tokio::test]
async fn cleanup_release_survives_three_seconds_of_confirmed_throttling() {
    let (store, state, server) =
        bucket(Write::Release, Fault::RefuseFor(Duration::from_secs(3))).await;
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    let report = store
        .apply_gc(
            NOW,
            preview,
            CleanupTiming {
                lock_limit: Duration::from_secs(15),
                run_limit: Duration::from_secs(25),
            },
        )
        .await;
    assert_eq!(
        report.status,
        CleanupStatus::Complete,
        "{:?}",
        report.reason
    );
    assert!(state.lock().unwrap().hits > 1);
    assert!(store.registrations().await.unwrap().gc.is_none());
    server.abort();
}

#[tokio::test]
async fn lock_deadline_reports_failed_release_even_when_health_write_is_refused() {
    let (store, state, server) = bucket(Write::Release, Fault::RefuseWithHealth).await;
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    let report = store
        .apply_gc(
            NOW,
            preview,
            CleanupTiming {
                lock_limit: Duration::from_secs(3),
                run_limit: Duration::from_secs(10),
            },
        )
        .await;
    assert_eq!(report.status, CleanupStatus::Unconfirmed);
    assert_eq!(report.reason, Some(CleanupStopReason::UnconfirmedLock));
    {
        let mut state = state.lock().unwrap();
        assert!(state.writes.contains(&Write::Health));
        let (_, body) = &state.objects["test/coordination.json"];
        let body: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert!(body["gc"]["unconfirmed_write"].is_null());
        assert_eq!(body["gc"]["cleanup_deadline_ms"], 1_445_412_483_000u64);
        state.storage_date = "Wed, 21 Oct 2015 07:28:04 GMT";
    }
    assert!(!store.registrations().await.unwrap().unconfirmed_gc);
    state.lock().unwrap().storage_date = "Wed, 21 Oct 2015 07:28:06 GMT";
    assert!(store.registrations().await.unwrap().unconfirmed_gc);
    server.abort();
}

#[tokio::test]
async fn a_lost_lock_cannot_flag_a_new_holder_as_unconfirmed() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let guard = store.acquire(true, None).await.unwrap();
    let stranger = Uuid::new_v4();
    {
        let mut state = state.lock().unwrap();
        let (_, body) = &state.objects["test/coordination.json"];
        let mut body: serde_json::Value = serde_json::from_slice(body).unwrap();
        body["gc"]["holder"] = serde_json::json!(stranger);
        body["revision"] = serde_json::json!(Uuid::new_v4());
        state.put(
            "test/coordination.json".into(),
            serde_json::to_vec(&body).unwrap(),
        );
    }
    assert_eq!(guard.release().await, Err(BackupError::Unavailable));
    let registrations = store.registrations().await.unwrap();
    assert!(registrations.gc.is_some());
    assert!(!registrations.unconfirmed_gc);
    assert!(!state.lock().unwrap().writes.contains(&Write::Health));
    server.abort();
}

#[tokio::test]
async fn retiring_an_uncertain_transfer_requires_a_fresh_inventory() {
    for fault in [Fault::LoseBeforeCommit, Fault::LoseReply] {
        let (store, _state, server) = bucket(Write::ManifestPut, fault).await;
        let key = "test/coordination.json";
        let mut transfer = store.transfer().await.unwrap();
        let holder = transfer.id;
        let before = store
            .read_coordination(key)
            .await
            .unwrap()
            .0
            .history()
            .unwrap()
            .watermark();
        let mut snapshot = manifest();
        snapshot.account_id = Some(ACCOUNT.to_owned());
        let committed = transfer.commit(&snapshot, INITIAL_GENERATION).await;
        match fault {
            Fault::LoseBeforeCommit => {
                assert_eq!(committed, Err(BackupError::Unavailable));
                assert_eq!(transfer.release().await, Err(BackupError::Unavailable));
                assert!(matches!(
                    store.acquire(true, None).await,
                    Err(BackupError::Busy)
                ));
                store.clear_holder(holder, false, |_| Ok(())).await.unwrap();
                let history = store
                    .read_coordination(key)
                    .await
                    .unwrap()
                    .0
                    .history()
                    .unwrap();
                assert!(history.since(before).is_none());
            }
            Fault::LoseReply => {
                committed.unwrap();
                transfer.release().await.unwrap();
                let history = store
                    .read_coordination(key)
                    .await
                    .unwrap()
                    .0
                    .history()
                    .unwrap();
                let recorded = history.since(before).unwrap();
                assert_eq!(recorded.len(), 1);
                assert_eq!(
                    recorded[0],
                    InventoryChange::Published {
                        id: snapshot.id,
                        source: Some(snapshot.source.id)
                    }
                );
            }
            _ => unreachable!(),
        }
        server.abort();
    }
}

#[tokio::test]
async fn a_backup_after_the_inventory_can_reuse_a_chunk_without_uploading_it() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    // Initialize the coordination format before the scan.
    store.transfer().await.unwrap().release().await.unwrap();
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    assert_eq!(preview.totals.chunks, 1);
    let mut upload = store.transfer().await.unwrap();
    let scans = state.lock().unwrap().chunk_scans;
    let result = tokio::spawn({
        let store = store.clone();
        async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.lock().unwrap().writes.contains(&Write::Waiting) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!state.lock().unwrap().writes.contains(&Write::Lock));

    let mut snapshot = manifest();
    snapshot.account_id = Some(ACCOUNT.to_owned());
    let digest = "b".repeat(64);
    snapshot.chunks = vec![Chunk {
        index: 0,
        sha256: digest.clone(),
    }];
    upload.commit(&snapshot, INITIAL_GENERATION).await.unwrap();
    assert!(!state.lock().unwrap().writes.contains(&Write::Lock));
    upload.release().await.unwrap();

    let report = result.await.unwrap();
    assert_eq!(
        report.status,
        CleanupStatus::Complete,
        "{:?}",
        report.reason
    );
    assert_eq!(report.deleted.snapshots, 1);
    assert_eq!(report.deleted.chunks, 0);
    let state = state.lock().unwrap();
    assert!(state.objects.contains_key(&store.chunk_key(&digest)));
    assert_eq!(state.chunk_scans, scans + 1);
    assert_eq!(state.locked_inventory_pages, 0);
    server.abort();
}

#[tokio::test]
async fn an_upload_retries_registration_when_a_cleanup_batch_is_in_progress() {
    use crate::backup::{
        BackupService, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, MIB, Policy,
    };
    let (store, _state, server) =
        bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let service = BackupService::new(
        Some(store.clone()),
        Policy::default(),
        MIB,
        MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    );
    let cleanup = store.acquire(true, None).await.unwrap();
    let upload = service.register_upload(&store, None);
    tokio::pin!(upload);
    assert!(
        tokio::time::timeout(Duration::from_millis(125), &mut upload)
            .await
            .is_err()
    );
    cleanup.release().await.unwrap();
    let registered = tokio::time::timeout(Duration::from_secs(2), &mut upload)
        .await
        .expect("retry before the scheduled interval")
        .unwrap();
    registered.release().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn cleanup_and_transfer_release_retry_refused_reads() {
    for status in [StatusCode::SERVICE_UNAVAILABLE, StatusCode::FORBIDDEN] {
        for gc in [true, false] {
            let (store, state, server) =
                bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
            let guard = store.acquire(gc, None).await.unwrap();
            // Refuse more than one standard SDK retry group before accepting
            // the read. AccessDenied is not retried by the SDK itself.
            state.lock().unwrap().refuse_reads =
                Some((status, Instant::now() + Duration::from_secs(1), 4));
            guard.release().await.unwrap();
            let registrations = store.registrations().await.unwrap();
            assert!(registrations.gc.is_none());
            assert!(registrations.transfers.is_empty());
            assert!(state.lock().unwrap().refused_coordination_reads >= 4);
            server.abort();
        }
    }
}

#[tokio::test]
async fn persistent_read_denial_leaves_the_registration_and_reports_failure_at_the_deadline() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let guard = store.transfer().await.unwrap();
    let holder = guard.id;
    state.lock().unwrap().refuse_reads = Some((StatusCode::FORBIDDEN, Instant::now(), usize::MAX));
    let begin = tokio::time::Instant::now();
    let deadline = begin + Duration::from_millis(250);
    assert_eq!(
        guard.release_revision_until(deadline).await,
        Err(BackupError::Unavailable)
    );
    assert!(tokio::time::Instant::now() >= deadline);
    {
        let mut bucket = state.lock().unwrap();
        assert!(bucket.refused_coordination_reads > 1);
        bucket.refuse_reads = None;
    }
    assert_eq!(
        store.registrations().await.unwrap().transfers[0].holder,
        holder
    );
    server.abort();
}

fn fixture_snapshot(bucket: &MemoryBucket) -> Manifest {
    let (_, body) = bucket
        .objects
        .iter()
        .find_map(|(key, value)| key.starts_with("test/manifests/").then_some(value))
        .unwrap();
    serde_json::from_slice(body).unwrap()
}

pub(super) async fn pause_after_reading_manifests(
    store: &S3,
    state: &Arc<Mutex<MemoryBucket>>,
) -> (Arc<ScanPause>, tokio::task::JoinHandle<CleanupResult>) {
    // Starting with a valid watermark distinguishes an incremental check
    // from initializing the history format after the first scan.
    store.transfer().await.unwrap().release().await.unwrap();
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    let pause = Arc::new(ScanPause::default());
    state.lock().unwrap().pause_chunks = Some(pause.clone());
    let store = store.clone();
    let apply =
        tokio::spawn(async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await });
    tokio::time::timeout(Duration::from_secs(5), pause.reached.notified())
        .await
        .unwrap();
    (pause, apply)
}

#[tokio::test]
async fn incremental_pin_keeps_the_approved_snapshot_and_its_chunks() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let snapshot = fixture_snapshot(&state.lock().unwrap());
    let (pause, apply) = pause_after_reading_manifests(&store, &state).await;
    let mut transfer = store.transfer().await.unwrap();
    transfer
        .pin_source(
            &Placement {
                sandbox_id: Uuid::new_v4(),
                generation: INITIAL_GENERATION,
            },
            snapshot.source.id,
            snapshot.id,
        )
        .await
        .unwrap();
    transfer.release().await.unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.snapshots, 0);
    assert_eq!(result.deleted.chunks, 0);
    let state = state.lock().unwrap();
    assert_eq!(state.chunk_scans, 2);
    assert!(
        state
            .objects
            .contains_key(&store.manifest_key(snapshot.id, Some(snapshot.source.id)))
    );
    assert!(
        state
            .objects
            .contains_key(&store.chunk_key(&snapshot.chunks[0].sha256))
    );
    server.abort();
}

#[tokio::test]
async fn unmarking_a_deleted_sandbox_rechecks_its_latest_snapshot() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let snapshot = fixture_snapshot(&state.lock().unwrap());
    let (pause, apply) = pause_after_reading_manifests(&store, &state).await;
    store
        .unmark_deleted(&Placement {
            sandbox_id: snapshot.source.id,
            generation: INITIAL_GENERATION,
        })
        .await
        .unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.snapshots, 0);
    assert_eq!(result.deleted.chunks, 0);
    assert_eq!(state.lock().unwrap().chunk_scans, 3);
    server.abort();
}

fn expired_fixture(store: &S3, state: &mut MemoryBucket) -> Manifest {
    let mut snapshot = fixture_snapshot(state);
    snapshot.captured_at_ms = 200;
    state.put(
        store.manifest_key(snapshot.id, Some(snapshot.source.id)),
        serde_json::to_vec(&snapshot).unwrap(),
    );
    let placement = Placement {
        sandbox_id: snapshot.source.id,
        generation: INITIAL_GENERATION,
    };
    state
        .objects
        .remove(&store.placement_key(DELETIONS, &placement));
    let key = format!(
        "{}/{}",
        store.placement_key(EXPIRATIONS, &placement),
        NOW - 8 * ORPHAN_GRACE_MS
    );
    state.put(key.clone(), Vec::new());
    state.list_dates.insert(key, "2015-10-21T07:28:00.250Z");
    snapshot
}

#[tokio::test]
async fn a_publication_in_the_expiry_markers_second_rechecks_older_snapshot_protection() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let old = expired_fixture(&store, &mut state.lock().unwrap());
    let (pause, apply) = pause_after_reading_manifests(&store, &state).await;
    let mut new = old.clone();
    new.id = Uuid::new_v4();
    new.captured_at_ms = 1;
    new.chunks.clear();
    let mut transfer = store.transfer().await.unwrap();
    transfer.commit(&new, INITIAL_GENERATION).await.unwrap();
    state.lock().unwrap().list_dates.insert(
        store.manifest_key(new.id, Some(new.source.id)),
        "2015-10-21T07:28:00.800Z",
    );
    transfer.release().await.unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.snapshots, 0);
    assert_eq!(result.deleted.chunks, 0);
    assert_eq!(state.lock().unwrap().chunk_scans, 3);
    server.abort();
}

#[tokio::test]
async fn a_new_expiry_marker_rechecks_a_placement_already_eligible_for_expiry() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let old = expired_fixture(&store, &mut state.lock().unwrap());
    let (pause, apply) = pause_after_reading_manifests(&store, &state).await;
    store
        .mark_retired(
            &Placement {
                sandbox_id: old.source.id,
                generation: INITIAL_GENERATION,
            },
            Some(NOW as u64),
        )
        .await
        .unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.snapshots, 0);
    assert_eq!(result.deleted.chunks, 0);
    assert_eq!(state.lock().unwrap().chunk_scans, 3);
    server.abort();
}

#[tokio::test]
async fn a_new_expiry_for_a_live_placement_does_not_restart_the_inventory_scan() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let (pause, apply) = pause_after_reading_manifests(&store, &state).await;
    store
        .mark_retired(
            &Placement {
                sandbox_id: Uuid::new_v4(),
                generation: INITIAL_GENERATION,
            },
            Some(NOW as u64),
        )
        .await
        .unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.chunks, 1);
    assert_eq!(state.lock().unwrap().chunk_scans, 2);
    server.abort();
}

#[tokio::test]
async fn a_different_cleaners_batch_invalidates_a_previous_inventory() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let snapshot = fixture_snapshot(&state.lock().unwrap());
    let (pause, apply) = pause_after_reading_manifests(&store, &state).await;
    let mut other = store.acquire(true, None).await.unwrap();
    other
        .delete(&store.manifest_key(snapshot.id, Some(snapshot.source.id)))
        .await
        .unwrap();
    other.release().await.unwrap();
    pause.resume.notify_one();
    let result = apply.await.unwrap();
    assert_eq!(
        result.status,
        CleanupStatus::Complete,
        "{:?}",
        result.reason
    );
    assert_eq!(result.deleted.snapshots, 0);
    assert_eq!(result.deleted.chunks, 1);
    assert_eq!(state.lock().unwrap().chunk_scans, 3);
    server.abort();
}

#[tokio::test]
async fn cleanup_restarts_an_inventory_when_a_listed_manifest_disappears_before_get() {
    for during_preview in [true, false] {
        let (store, state, server) =
            bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
        let snapshot = fixture_snapshot(&state.lock().unwrap());
        let key = store.manifest_key(snapshot.id, Some(snapshot.source.id));
        if during_preview {
            state.lock().unwrap().drop_on_get = Some(key.clone());
        }
        let preview = store.preview_gc(NOW, policy()).await.unwrap();
        if !during_preview {
            state.lock().unwrap().drop_on_get = Some(key);
        }
        let result = store.apply_gc(NOW, preview, CleanupTiming::default()).await;
        assert_eq!(
            result.status,
            CleanupStatus::Complete,
            "{:?}",
            result.reason
        );
        assert_eq!(result.deleted.snapshots, 0);
        assert_eq!(result.deleted.chunks, 1);
        server.abort();
    }
}

#[tokio::test]
async fn history_overflow_during_cleanup_costs_one_unlocked_rescan() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let transfer = store.transfer().await.unwrap();
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    let apply = tokio::spawn({
        let store = store.clone();
        async move { store.apply_gc(NOW, preview, CleanupTiming::default()).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !state.lock().unwrap().writes.contains(&Write::Waiting) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    store
        .update_coordination::<BackupError>(|state| {
            // The log deliberately omits a prefix. The consumer must fetch no
            // individual entries from it, even if the remaining entries are valid.
            for _ in 0..513 {
                state.record_inventory_change(InventoryChange::Published {
                    id: Uuid::new_v4(),
                    source: None,
                });
            }
            Ok(())
        })
        .await
        .unwrap();
    transfer.release().await.unwrap();
    let result = apply.await.unwrap();
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.chunks, 1);
    let state = state.lock().unwrap();
    assert_eq!(state.chunk_scans, 3);
    assert_eq!(state.locked_inventory_pages, 0);
    server.abort();
}
#[tokio::test]
async fn cleanup_persists_the_policy_before_the_started_marker_and_recovers_after_either_write() {
    let (store, state, server) = bucket(Write::Policy, Fault::RefuseFor(Duration::ZERO)).await;
    state.lock().unwrap().fault = Fault::RefuseWithHealth;
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    let blocked = store
        .apply_gc(
            NOW,
            preview,
            CleanupTiming {
                lock_limit: Duration::from_secs(6),
                run_limit: Duration::from_secs(2),
            },
        )
        .await;
    assert_eq!(blocked.deleted.snapshots, 0);
    {
        let mut state = state.lock().unwrap();
        assert!(state.writes.contains(&Write::Policy));
        assert!(!state.writes.contains(&Write::Started));
        assert!(
            !state
                .objects
                .contains_key("test/maintenance/cleanup-policy.json")
        );
        // This is the state left by a crash after the policy write and before
        // the marker. The same policy can resume without a new approval.
        state.put(
            "test/maintenance/cleanup-policy.json".into(),
            serde_json::to_vec(&policy()).unwrap(),
        );
        state.fault = Fault::RefuseFor(Duration::ZERO);
    }
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    assert_eq!(preview.safety_stop, None);
    let report = store.apply_gc(NOW, preview, CleanupTiming::default()).await;
    assert_eq!(report.status, CleanupStatus::Complete);
    let state = state.lock().unwrap();
    let marker = state
        .writes
        .iter()
        .position(|&write| write == Write::Started)
        .unwrap();
    let snapshot = state
        .writes
        .iter()
        .position(|&write| write == Write::Snapshot)
        .unwrap();
    assert!(marker < snapshot);
    assert!(
        state
            .objects
            .contains_key("test/maintenance/cleanup-started")
    );
    server.abort();
}

#[tokio::test]
async fn a_lost_policy_requires_review_with_only_the_cleanup_proof_as_evidence() {
    missing_policy_requires_approval("cleanup_retirement_proofs", serde_json::json!(["a-review"]))
        .await;
}

#[tokio::test]
async fn a_lost_policy_requires_review_with_only_the_legacy_policy_as_evidence() {
    missing_policy_requires_approval(
        "last_cleanup_policy",
        serde_json::to_value(policy()).unwrap(),
    )
    .await;
}

async fn missing_policy_requires_approval(field: &str, evidence: serde_json::Value) {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    store
        .update_coordination::<BackupError>(|state| {
            state.extra.insert(field.to_owned(), evidence.clone());
            Ok(())
        })
        .await
        .unwrap();
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    assert_eq!(
        preview.safety_stop,
        Some(CleanupStopReason::RetentionPolicyChanged)
    );
    let report = store.apply_gc(NOW, preview, CleanupTiming::default()).await;
    assert_eq!(report.status, CleanupStatus::SafetyStop);
    assert!(!state.lock().unwrap().writes.contains(&Write::Snapshot));
    server.abort();
}

#[tokio::test]
async fn cleanup_result_preserves_an_approved_previews_backlog() {
    let (store, _state, server) =
        bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let mut preview = store.preview_gc(NOW, policy()).await.unwrap();
    assert!(!preview.more_remaining);
    // This preview describes a page the operator approved out of an earlier,
    // larger inventory. Current selection finds no other work.
    preview.more_remaining = true;
    let report = store.apply_gc(NOW, preview, CleanupTiming::default()).await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.deleted.snapshots, 1);
    assert_eq!(report.deleted.chunks, 1);
    assert!(report.more_remaining);
    server.abort();
}

#[tokio::test]
async fn cleanup_reports_a_scan_timeout_before_taking_any_lock() {
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    state.lock().unwrap().list_delay = Duration::from_millis(250);
    let report = store
        .apply_gc(
            NOW,
            preview,
            CleanupTiming {
                lock_limit: Duration::from_secs(3),
                run_limit: Duration::from_millis(100),
            },
        )
        .await;
    assert_eq!(report.status, CleanupStatus::TimeLimit);
    assert_eq!(report.reason, Some(CleanupStopReason::InventoryScanTimeout));
    assert!(!state.lock().unwrap().writes.contains(&Write::Lock));
    server.abort();
}

fn seed_fleet(
    store: &S3,
    state: &mut MemoryBucket,
    sandboxes: usize,
    expired_days: usize,
    changes: usize,
    other_keys: usize,
    orphans: usize,
) -> Vec<Manifest> {
    let mut published = Vec::new();
    state.objects.clear();
    state.list_delay = Duration::from_millis(50);
    let mut chunk_id = 0;
    for sandbox in 0..sandboxes {
        let mut expired = manifest();
        expired.account_id = Some(ACCOUNT.to_owned());
        let mut running = expired.clone();
        running.source.id = Uuid::new_v4();
        running.captured_at_ms = NOW as u64;
        let protected = format!("{:064x}", (1u64 << 60) + sandbox as u64);
        state.put(store.chunk_key(&protected), vec![1]);
        running.chunks = vec![Chunk {
            index: 0,
            sha256: protected,
        }];
        published.push(running);
        state.put(
            store.placement_key(
                DELETIONS,
                &Placement {
                    sandbox_id: expired.source.id,
                    generation: INITIAL_GENERATION,
                },
            ),
            Vec::new(),
        );
        expired.disk.bytes = changes as u64 * crate::backup::CHUNK;
        for _ in 0..expired_days {
            expired.id = Uuid::new_v4();
            expired.chunks = (0..changes)
                .map(|index| {
                    chunk_id += 1;
                    let sha256 = format!("{chunk_id:064x}");
                    state.put(store.chunk_key(&sha256), vec![1]);
                    Chunk {
                        index: index.try_into().unwrap(),
                        sha256,
                    }
                })
                .collect();
            state.put(
                store.manifest_key(expired.id, Some(expired.source.id)),
                serde_json::to_vec(&expired).unwrap(),
            );
        }
    }
    for _ in 0..orphans {
        chunk_id += 1;
        state.put(store.chunk_key(&format!("{chunk_id:064x}")), vec![1]);
    }
    for index in 0..other_keys {
        state.objects.insert(
            store.chunk_key(&format!("ffffffff{index:056x}")),
            ("\"recent\"".into(), Vec::new()),
        );
    }
    published
}

#[derive(Clone, Copy, Debug)]
enum MarkerTraffic {
    RegularDeletes,
    RandomDeletes,
    Pins,
}

async fn mutate_inventory(
    store: &S3,
    traffic: MarkerTraffic,
    kept: &Manifest,
) -> Result<(), BackupError> {
    let placement = Placement {
        sandbox_id: Uuid::new_v4(),
        generation: INITIAL_GENERATION,
    };
    match traffic {
        MarkerTraffic::RegularDeletes | MarkerTraffic::RandomDeletes => {
            store.mark_retired(&placement, None).await
        }
        MarkerTraffic::Pins => {
            let mut transfer = store.transfer().await?;
            let result = transfer
                .pin_source(&placement, kept.source.id, kept.id)
                .await;
            let released = transfer.release().await;
            result.and(released)
        }
    }
}

async fn cleanup_during_marker_traffic(traffic: MarkerTraffic) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let kept = {
        let mut bucket = state.lock().unwrap();
        let kept = seed_fleet(&store, &mut bucket, 1, 1, 1500, 0, 0)
            .pop()
            .unwrap();
        bucket.list_delay = Duration::from_millis(270);
        kept
    };
    let mut transfer = store.transfer().await.unwrap();
    transfer.commit(&kept, INITIAL_GENERATION).await.unwrap();
    transfer.release().await.unwrap();

    let preview = store.preview_gc(NOW, policy()).await.unwrap();
    assert_eq!(preview.totals.chunks, 1500);
    let working = Arc::new(AtomicBool::new(true));
    let writer = tokio::spawn({
        let store = store.clone();
        let working = working.clone();
        async move {
            let mut completed = 0;
            while working.load(Ordering::Acquire) {
                let interval = match traffic {
                    MarkerTraffic::RegularDeletes => 500,
                    MarkerTraffic::RandomDeletes => 250 + (Uuid::new_v4().as_u128() % 1501) as u64,
                    MarkerTraffic::Pins => 250,
                };
                tokio::time::sleep(Duration::from_millis(interval)).await;
                while working.load(Ordering::Acquire) {
                    match mutate_inventory(&store, traffic, &kept).await {
                        Ok(()) => {
                            completed += 1;
                            break;
                        }
                        Err(BackupError::Busy) => {
                            tokio::time::sleep(Duration::from_millis(30)).await
                        }
                        Err(error) => panic!("inventory change failed: {error:?}"),
                    }
                }
            }
            completed
        }
    });
    let begin = Instant::now();
    let result = store
        .apply_gc(
            NOW,
            preview,
            CleanupTiming {
                lock_limit: Duration::from_secs(10),
                run_limit: Duration::from_secs(20),
            },
        )
        .await;
    working.store(false, Ordering::Release);
    let completed = writer.await.unwrap();
    let state = state.lock().unwrap();
    eprintln!(
        "{traffic:?}: {} chunks and {completed} marker writes in {:?}; {} inventory scans",
        result.deleted.chunks,
        begin.elapsed(),
        state.chunk_scans
    );
    assert_eq!(
        result.status,
        CleanupStatus::Complete,
        "{:?}",
        result.reason
    );
    assert_eq!(result.deleted.chunks, 1500);
    assert_eq!(state.chunk_scans, 2);
    assert_eq!(state.locked_inventory_pages, 0);
    assert!(completed >= 2, "expected overlapping marker writes");
    server.abort();
}

#[tokio::test]
async fn cleanup_drains_1500_chunks_with_a_hosted_delete_every_half_second() {
    cleanup_during_marker_traffic(MarkerTraffic::RegularDeletes).await;
}

#[tokio::test]
async fn cleanup_drains_1500_chunks_with_random_hosted_deletion_intervals() {
    cleanup_during_marker_traffic(MarkerTraffic::RandomDeletes).await;
}

#[tokio::test]
async fn cleanup_drains_1500_chunks_with_frequent_restore_pins() {
    cleanup_during_marker_traffic(MarkerTraffic::Pins).await;
}

#[tokio::test]
async fn registration_recovers_a_lost_conditional_write_without_creating_a_second_holder() {
    for (gc, target) in [(false, Write::Transfer), (true, Write::Lock)] {
        for fault in [Fault::LoseReply, Fault::LoseBeforeCommit] {
            let (store, fixture, server) = bucket(target, fault).await;
            let key = format!("{}{COORDINATION}", store.prefix);
            let mut initial = Coordination::default();
            fixture
                .lock()
                .unwrap()
                .put(key.clone(), initial.encode_next_revision().unwrap());

            let guard = store.acquire(gc, None).await.unwrap();
            let (state, _) = store.read_coordination(&key).await.unwrap();
            let entries = state.entries(gc);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].holder(), guard.id);
            assert!(state.entries(!gc).is_empty());
            {
                let fixture = fixture.lock().unwrap();
                assert_eq!(fixture.hits, 1);
                assert_eq!(
                    fixture
                        .writes
                        .iter()
                        .filter(|&&write| write == target)
                        .count(),
                    if fault == Fault::LoseReply { 1 } else { 2 }
                );
            }
            guard.release().await.unwrap();
            let (state, _) = store.read_coordination(&key).await.unwrap();
            assert!(state.entries(gc).is_empty());
            server.abort();
        }
    }
}

async fn publish_during_cleanup(store: &S3, mut snapshot: Manifest) -> (bool, usize) {
    snapshot.id = Uuid::new_v4();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut busy = 0;
    loop {
        match store.transfer().await {
            Ok(mut guard) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
                guard.commit(&snapshot, INITIAL_GENERATION).await.unwrap();
                guard.release().await.unwrap();
                return (true, busy);
            }
            Err(BackupError::Busy) if tokio::time::Instant::now() < deadline => {
                busy += 1;
                let delay = 35 + u64::from(Uuid::new_v4().as_bytes()[0]) / 3;
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Err(BackupError::Busy) => return (false, busy + 1),
            Err(error) => panic!("fleet registration failed: {error:?}"),
        }
    }
}

async fn run_cleanup_fleet(
    sandboxes: usize,
    expired_days: usize,
    changes: usize,
    recent_keys: usize,
    orphans: usize,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let fleet = seed_fleet(
        &store,
        &mut state.lock().unwrap(),
        sandboxes,
        expired_days,
        changes,
        recent_keys,
        orphans,
    );
    for snapshot in &fleet {
        let mut guard = store.transfer().await.unwrap();
        guard.commit(snapshot, INITIAL_GENERATION).await.unwrap();
        guard.release().await.unwrap();
    }
    let mut remaining = sandboxes * expired_days * changes + orphans;
    let begin = Instant::now();
    for round in 0..if orphans > 8192 { 2 } else { 1 } {
        let mut publications = tokio::task::JoinSet::new();
        let working = Arc::new(AtomicBool::new(true));
        let pace = if recent_keys > 10_000 {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(350)
        };
        for (worker, seeds) in fleet.chunks(fleet.len().div_ceil(6)).enumerate() {
            let seeds = seeds.to_vec();
            let store = store.clone();
            let working = working.clone();
            publications.spawn(async move {
                tokio::time::sleep(Duration::from_millis(worker as u64 * 65)).await;
                let mut done = 0;
                let mut busy = 0;
                let mut due = 0;
                while working.load(Ordering::Acquire) {
                    let (completed, retries) =
                        publish_during_cleanup(&store, seeds[due % seeds.len()].clone()).await;
                    due += 1;
                    done += usize::from(completed);
                    busy += retries;
                    tokio::time::sleep(pace).await;
                }
                (due, done, busy)
            });
        }
        let preview = store.preview_gc(NOW, policy()).await.unwrap();
        assert_eq!(
            preview.totals.chunks,
            if round == 0 {
                sandboxes * expired_days * changes + orphans.min(8192)
            } else {
                remaining
            } as u64
        );
        let hold = if sandboxes == 100 {
            // Keep one export in flight until cleanup asks for a turn. The
            // other publishers continue submitting while that one drains.
            Some(store.transfer().await.unwrap())
        } else {
            None
        };
        let drain = async {
            if let Some(hold) = hold {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !state.lock().unwrap().writes.contains(&Write::Waiting) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("cleanup signaled waiting with an active publisher");
                hold.release().await.unwrap();
            }
        };
        let apply = store.apply_gc(
            NOW,
            preview,
            CleanupTiming {
                lock_limit: Duration::from_secs(30),
                run_limit: Duration::from_secs(480),
            },
        );
        let (report, ()) = tokio::join!(apply, drain);
        working.store(false, Ordering::Release);
        let mut totals = (0, 0, 0);
        while let Some(counts) = publications.join_next().await {
            let (due, done, busy) = counts.unwrap();
            totals.0 += due;
            totals.1 += done;
            totals.2 += busy;
        }
        let state = state.lock().unwrap();
        eprintln!(
            "fleet {sandboxes}, backlog {expired_days} days, round {} in {:?}: deleted {} chunks and {} snapshots, {}/{} due publications completed, {} busy retries, {} list pages, {} full chunk scans",
            round + 1,
            begin.elapsed(),
            report.deleted.chunks,
            report.deleted.snapshots,
            totals.1,
            totals.0,
            totals.2,
            state.list_pages,
            state.chunk_scans
        );
        assert_eq!(
            report.status,
            CleanupStatus::Complete,
            "{:?}",
            report.reason
        );
        let deleted = usize::try_from(report.deleted.chunks).unwrap();
        assert!(deleted > 0 && deleted <= remaining);
        remaining -= deleted;
        assert_eq!(report.more_remaining, remaining != 0);
        assert!(totals.0 > 0 && totals.1 * 4 >= totals.0 * 3);
        assert_eq!(state.locked_inventory_pages, 0);
        assert_eq!(
            state.chunk_scans,
            2 * (round + 1),
            "should only scan in preview and initial apply"
        );
        assert!(state.list_pages > state.chunk_scans);
        assert!(
            state
                .writes
                .iter()
                .filter(|&&write| write == Write::Lock)
                .count()
                > 1
        );
    }
    assert_eq!(remaining, 0);
    assert!(fleet.iter().all(|snapshot| {
        let state = state.lock().unwrap();
        state
            .objects
            .contains_key(&store.manifest_key(snapshot.id, Some(snapshot.source.id)))
            && state
                .objects
                .contains_key(&store.chunk_key(&snapshot.chunks[0].sha256))
    }));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cleanup_fleet_progress_with_paged_listings() {
    run_cleanup_fleet(3, 1, 360, 0, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "timed local S3 fleet exercise"]
async fn cleanup_fleet_twelve_sandboxes() {
    run_cleanup_fleet(12, 1, 1000, 0, 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "timed local S3 fleet exercise with one million keys"]
async fn cleanup_fleet_fifty_sandboxes_after_fourteen_days() {
    run_cleanup_fleet(50, 14, 18, 975_000, 8193).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "timed local S3 fleet exercise"]
async fn cleanup_fleet_one_hundred_sandboxes() {
    run_cleanup_fleet(100, 1, 24, 0, 0).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_type_snapshot_restores_on_either_host_and_checks_the_saved_public_revision() {
    use super::recovery_tests::RetainedCaptureNode;
    use crate::backup::{
        BackupService, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, HostedSource, MIB,
        Policy, RestoreError, SnapshotType, checksum,
    };

    let (store, state, server) = bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let mut snapshot = manifest();
    snapshot.id = Uuid::new_v4();
    snapshot.source.id = Uuid::new_v4();
    snapshot.source.profile_id = "tv-source".into();
    snapshot.source.template_id = "tv-source".into();
    snapshot.account_id = Some(ACCOUNT.into());
    let sandbox_type = SnapshotType {
        id: "browser".into(),
        revision: format!("sha256-{}", "1".repeat(64)),
    };
    snapshot.sandbox_type = Some(sandbox_type.clone());
    let mut data = vec![0; crate::backup::CHUNK as usize];
    data[..12].copy_from_slice(b"restored-moi");
    let digest = checksum(&data);
    snapshot.chunks = vec![Chunk {
        index: 0,
        sha256: digest.clone(),
    }];
    {
        let mut state = state.lock().unwrap();
        state.put(store.chunk_key(&digest), data);
        state.put(
            store.manifest_key(snapshot.id, Some(snapshot.source.id)),
            serde_json::to_vec(&snapshot).unwrap(),
        );
    }
    let service = BackupService::new(
        Some(store),
        Policy::default(),
        64 * MIB,
        64 * MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    );
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.resources.disk_mb = (snapshot.disk.bytes / MIB)
        .try_into()
        .ok()
        .and_then(std::num::NonZeroU32::new)
        .unwrap();
    let node = RetainedCaptureNode::default();
    for (host, catalog) in [("source-host", "tv-source"), ("second-host", "tv-second")] {
        profile.id = catalog.into();
        let mut source = HostedSource {
            account_id: ACCOUNT.into(),
            sandbox_id: snapshot.source.id,
            host_id: Some(host.into()),
            revision_switch: None,
            sandbox_type: Some(sandbox_type.clone()),
        };
        let id = Uuid::new_v4();
        let summary = snapshot.clone().summary(INITIAL_GENERATION);
        assert_eq!(summary.source.profile_id, "browser");
        assert_eq!(summary.source.template_id, "browser");
        let perform = |source: &HostedSource| {
            tokio::task::block_in_place(|| {
                service.restore(
                    &node,
                    id,
                    snapshot.id,
                    Some(source),
                    profile.clone(),
                    pp_vmm::CreateCheck::default(),
                )
            })
        };
        source.sandbox_type.as_mut().unwrap().revision = format!("sha256-{}", "2".repeat(64));
        assert!(matches!(
            perform(&source),
            Err(RestoreError::Backup(BackupError::Incompatible))
        ));
        source.sandbox_type = Some(sandbox_type.clone());
        assert!(perform(&source).is_ok());
    }
    server.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_type_restores_an_open_snapshot_under_its_current_blocked_revision() {
    use super::recovery_tests::RetainedCaptureNode;
    use crate::{
        HostedEnrollment, RuntimeToken,
        backup::{
            BackupService, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, MIB, Policy,
            SnapshotType, checksum,
        },
        node::{NodeClient, node_router_with_backup},
        runtime::{Runtime, backup::SnapshotSource, sandbox_types::TypePut},
    };
    use pp_api::hosted::{Create, CreateOutcome, RejectionReason};
    use pp_store::Store;
    use serde_json::{Value, json};
    use std::{num::NonZeroU32, os::unix::fs::MetadataExt};

    let fixtures: Value = serde_json::from_str(include_str!(
        "../../../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
    ))
    .unwrap();
    let case = &fixtures["restore_under_current"];
    let mut request = case["runtime_request"].clone();
    let saved_revision = request["source"]["profile_revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let target_revision = request["create"]["profile_revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let (bucket, objects, bucket_server) =
        bucket(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let mut archived = manifest();
    archived.source.id = serde_json::from_value(request["source"]["sandbox_id"].clone()).unwrap();
    archived.id = serde_json::from_value(request["source"]["snapshot_id"].clone()).unwrap();
    archived.account_id = Some(ACCOUNT.into());
    archived.source.profile_id = "tv-old-open-browser".into();
    archived.source.template_id = archived.source.profile_id.clone();
    archived.sandbox_type = Some(SnapshotType {
        id: "browser".into(),
        revision: saved_revision.clone(),
    });
    archived.disk.bytes = 8192 * MIB;
    let mut data = vec![0; crate::backup::CHUNK as usize];
    data[..12].copy_from_slice(b"restored-moi");
    let digest = checksum(&data);
    archived.chunks = vec![Chunk {
        index: 0,
        sha256: digest.clone(),
    }];
    let oversized_id = Uuid::new_v4();
    let old_blocked_id = Uuid::new_v4();
    let oversized_key = bucket.manifest_key(oversized_id, Some(archived.source.id));
    {
        let mut objects = objects.lock().unwrap();
        objects.put(bucket.chunk_key(&digest), data);
        objects.put(
            bucket.manifest_key(archived.id, Some(archived.source.id)),
            serde_json::to_vec(&archived).unwrap(),
        );
        let mut oversized = archived.clone();
        oversized.id = oversized_id;
        oversized.disk.bytes += MIB;
        objects.put(
            oversized_key.clone(),
            serde_json::to_vec(&oversized).unwrap(),
        );
        let mut old_blocked = archived.clone();
        old_blocked.id = old_blocked_id;
        old_blocked.sandbox_type.as_mut().unwrap().revision = target_revision.clone();
        objects.put(
            bucket.manifest_key(old_blocked_id, Some(archived.source.id)),
            serde_json::to_vec(&old_blocked).unwrap(),
        );
    }
    let backup = Arc::new(BackupService::new(
        Some(bucket),
        Policy::default(),
        64 * MIB,
        64 * MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    ));
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("node.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let uid = std::fs::metadata(&socket).unwrap().uid();
    let node_token = "test-type-restore";
    let driver = Arc::new(RetainedCaptureNode::default());
    let router = node_router_with_backup(
        driver.clone(),
        RuntimeToken::new(node_token).unwrap(),
        Some(backup),
    );
    let node = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let enrollment: HostedEnrollment = serde_json::from_value(json!({
        "account_id": ACCOUNT, "host_id": "test-host", "data_origin": "https://test-host.example.test",
        "trust_root_id": "test-root", "profiles":{"agent":{"revision":"enrolled-agent-r1",
            "lease":{"default_seconds":1800,"maximum_seconds":86400}}}
    })).unwrap();
    request["create"]["attempt"]["account_id"] = json!(ACCOUNT);
    let mut stopped = case["current_stopped_type"].clone();
    stopped["account_id"] = json!(ACCOUNT);
    tokio::task::block_in_place(|| {
        let runtime = Runtime::new(
            Store::open(&directory.path().join("runtime.sqlite3"), "local").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            Some(NodeClient::new(socket, uid, node_token.into()).unwrap()),
            NonZeroU32::new(4).unwrap(),
        )
        .unwrap();
        runtime.pin_hosted(&enrollment).unwrap();
        let mut open_type = fixtures["runtime_put_open"].clone();
        assert_eq!(open_type["revision"], saved_revision);
        open_type["account_id"] = json!(ACCOUNT);
        runtime
            .put_hosted_type(
                &enrollment,
                serde_json::from_value(open_type).unwrap(),
                |proof, closed| {
                    assert!(proof.is_some());
                    assert_eq!(closed, 0);
                    Ok(4)
                },
            )
            .unwrap();
        let body: TypePut = serde_json::from_value(stopped.clone()).unwrap();
        runtime
            .put_hosted_type(&enrollment, body, |_, _| {
                panic!("blocking internet should require no proof")
            })
            .unwrap();

        let attempt = |name: &str, snapshot: Uuid, target: &str, saved: Option<&str>| {
            let mut body = request.clone();
            body["create"]["attempt"]["attempt_key"] = json!(name);
            body["create"]["attempt"]["operation_id"] = json!(name);
            body["create"]["profile_revision"] = json!(target);
            body["source"]["snapshot_id"] = json!(snapshot);
            if let Some(saved) = saved {
                body["source"]["profile_revision"] = json!(saved);
            } else {
                body["source"]
                    .as_object_mut()
                    .unwrap()
                    .remove("profile_revision");
            }
            let create: Create = serde_json::from_value(body["create"].clone()).unwrap();
            let source: SnapshotSource = serde_json::from_value(body["source"].clone()).unwrap();
            runtime
                .hosted_create(
                    &enrollment,
                    create,
                    Some(source),
                    Instant::now() + Duration::from_secs(10),
                )
                .unwrap()
        };
        let alternate = attempt(
            "unknown-target-version",
            archived.id,
            &saved_revision,
            Some(&target_revision),
        );
        assert!(matches!(
            alternate,
            CreateOutcome::Rejected {
                reason: RejectionReason::ProfileUnavailable,
                ..
            }
        ));
        let exact = attempt(
            "would-use-old-open-settings",
            archived.id,
            &saved_revision,
            None,
        );
        assert!(matches!(
            exact,
            CreateOutcome::Rejected {
                reason: RejectionReason::ProfileUnavailable,
                ..
            }
        ));
        let wrong_source = attempt(
            "wrong-saved-type-version",
            archived.id,
            &target_revision,
            Some("wrong-version"),
        );
        assert!(
            matches!(&wrong_source, CreateOutcome::Failed { reason, .. } if reason == "snapshot_incompatible"),
            "{wrong_source:?}"
        );
        let original_backup = objects.lock().unwrap().objects[&oversized_key].clone();
        let oversized = attempt(
            "would-shrink-the-disk",
            oversized_id,
            &target_revision,
            Some(&saved_revision),
        );
        assert!(
            matches!(oversized, CreateOutcome::Failed { reason, .. } if reason == "restore_disk_size_mismatch")
        );
        assert_eq!(driver.restore_stages.load(Ordering::Acquire), 0);
        assert_eq!(
            objects.lock().unwrap().objects[&oversized_key],
            original_backup
        );
        let restored = attempt(
            "recover-under-blocked-settings",
            archived.id,
            &target_revision,
            Some(&saved_revision),
        );
        assert!(matches!(restored, CreateOutcome::Ready { sandbox, .. } if
            sandbox.profile_id == "browser" && sandbox.profile_revision == target_revision));
        use sha2::{Digest, Sha256};
        let mut resized = stopped;
        resized["version"] = json!(6);
        resized["spec"]["resources"]["disk_mb"] = json!(12 * 1024);
        let canonical = serde_json::to_string(&resized["spec"]).unwrap();
        resized["revision"] = json!(format!("sha256-{:x}", Sha256::digest(canonical)));
        runtime
            .put_hosted_type(
                &enrollment,
                serde_json::from_value(resized).unwrap(),
                |_, _| panic!("blocking internet should require no proof"),
            )
            .unwrap();
        let original = attempt(
            "restore-original-disk-size",
            old_blocked_id,
            &target_revision,
            None,
        );
        assert!(matches!(original, CreateOutcome::Ready { sandbox, .. } if
            sandbox.profile_id == "browser" && sandbox.profile_revision == target_revision));
    });
    bucket_server.abort();
    node.abort();
}

/// A real node, store and runtime with one hosted snapshot to restore.
#[cfg(target_os = "linux")]
struct RestoreHost {
    runtime: crate::runtime::Runtime,
    enrollment: crate::HostedEnrollment,
    backup: Arc<crate::backup::BackupService>,
    driver: Arc<super::recovery_tests::RetainedCaptureNode>,
    objects: Arc<Mutex<MemoryBucket>>,
    source: (Uuid, Uuid),
    servers: [tokio::task::JoinHandle<()>; 2],
    _directory: tempfile::TempDir,
}

#[cfg(target_os = "linux")]
impl RestoreHost {
    async fn new(target: Write, fault: Fault) -> Self {
        use crate::{
            RuntimeToken,
            backup::{
                BackupService, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, MIB,
                Policy, checksum,
            },
            node::{NodeClient, node_router_with_backup},
            runtime::Runtime,
        };
        use std::os::unix::fs::MetadataExt;

        let (store, objects, bucket) = bucket(target, fault).await;
        let mut snapshot = manifest();
        snapshot.account_id = Some(ACCOUNT.into());
        let mut data = vec![0; crate::backup::CHUNK as usize];
        data[..12].copy_from_slice(b"restored-moi");
        let digest = checksum(&data);
        snapshot.chunks = vec![Chunk {
            index: 0,
            sha256: digest.clone(),
        }];
        {
            let mut objects = objects.lock().unwrap();
            objects.put(store.chunk_key(&digest), data);
            objects.put(
                store.manifest_key(snapshot.id, Some(snapshot.source.id)),
                serde_json::to_vec(&snapshot).unwrap(),
            );
        }
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.resources.disk_mb = u32::try_from(snapshot.disk.bytes / MIB)
            .unwrap()
            .try_into()
            .unwrap();
        let backup = Arc::new(BackupService::new(
            Some(store),
            Policy::default(),
            64 * MIB,
            64 * MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        ));
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("node.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let uid = std::fs::metadata(&socket).unwrap().uid();
        let driver = Arc::new(super::recovery_tests::RetainedCaptureNode::default());
        let router = node_router_with_backup(
            driver.clone(),
            RuntimeToken::new("test-restore").unwrap(),
            Some(Arc::clone(&backup)),
        );
        let node = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let enrollment: crate::HostedEnrollment = serde_json::from_value(serde_json::json!({
            "account_id": ACCOUNT, "host_id": "test-host",
            "data_origin": "https://test-host.example.test", "trust_root_id": "test-root",
            "profiles": {profile.id.clone(): {"revision": "1",
                "lease": {"default_seconds": 60, "maximum_seconds": 60}}}
        }))
        .unwrap();
        let runtime = tokio::task::block_in_place(|| {
            Runtime::new(
                pp_store::Store::open(&directory.path().join("runtime.sqlite3"), "local").unwrap(),
                std::slice::from_ref(&profile),
                Some(NodeClient::new(socket, uid, "test-restore".into()).unwrap()),
                4.try_into().unwrap(),
            )
            .unwrap()
        });
        runtime.pin_hosted(&enrollment).unwrap();
        runtime
            .store()
            .unwrap()
            .pin_hosted_data(ACCOUNT, "test-host", b"fixture")
            .unwrap();
        Self {
            runtime,
            enrollment,
            backup,
            driver,
            objects,
            source: (snapshot.source.id, snapshot.id),
            servers: [bucket, node],
            _directory: directory,
        }
    }

    fn attempt(name: &str) -> pp_api::hosted::Attempt {
        pp_api::hosted::Attempt {
            account_id: ACCOUNT.into(),
            host_id: "test-host".into(),
            operation_id: name.into(),
            attempt_key: name.into(),
        }
    }

    /// Every attempt carries a key named after it, so a test can revoke one.
    fn restore_within(
        &self,
        name: &str,
        limit: Duration,
    ) -> Result<pp_api::hosted::CreateOutcome, crate::runtime::RuntimeError> {
        let request = serde_json::from_value(serde_json::json!({
            "attempt": Self::attempt(name),
            "budget": {"deadline_ms": 1, "remaining_ms": 1},
            "profile_id": self.enrollment.profiles.keys().next().unwrap(),
            "profile_revision": "1",
            "metadata": {},
            "binding": {"grant_id": name, "originating_key_id": "key",
                "client_key_thumbprint": "A".repeat(43), "operations": ["exec"]},
        }))
        .unwrap();
        tokio::task::block_in_place(|| {
            self.runtime.hosted_create(
                &self.enrollment,
                request,
                Some(crate::runtime::backup::SnapshotSource {
                    sandbox_id: self.source.0,
                    snapshot_id: self.source.1,
                    profile_revision: None,
                }),
                Instant::now() + limit,
            )
        })
    }

    fn restore(
        &self,
        name: &str,
    ) -> Result<pp_api::hosted::CreateOutcome, crate::runtime::RuntimeError> {
        self.restore_within(name, Duration::from_secs(10))
    }

    /// The answer is a retryable 503 and nothing of the attempt is left.
    fn refused(&self, name: &str) {
        use pp_vmm::Vmm as _;

        let staged = self.driver.restore_stages.load(Ordering::Acquire);
        let error = self.restore(name).unwrap_err();
        assert!(
            matches!(error, crate::runtime::RuntimeError::RestoreNotStarted),
            "{error:?}"
        );
        let answer = crate::HttpError::from(error).api_error();
        assert_eq!(answer.code, pp_api::ErrorCode::LifecycleBusy);
        assert!(matches!(
            self.saved(name),
            pp_api::hosted::CreateOutcome::Unknown { .. }
        ));
        assert_eq!(self.driver.restore_stages.load(Ordering::Acquire), staged);
        assert!(self.driver.inventory().unwrap().is_empty());
    }

    fn saved(&self, name: &str) -> pp_api::hosted::CreateOutcome {
        self.runtime
            .read_store()
            .unwrap()
            .hosted_attempt(&Self::attempt(name))
            .unwrap()
    }
}

#[cfg(target_os = "linux")]
impl Drop for RestoreHost {
    fn drop(&mut self) {
        self.servers.iter().for_each(|server| server.abort());
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restore_during_a_backup_can_be_sent_again() {
    use pp_api::hosted::{CreateOutcome, RejectionReason};

    let host = RestoreHost::new(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let slot = host.backup.transfer.try_acquire().unwrap();
    for name in ["same", "same", "fenced", "revoked", "late"] {
        host.refused(name);
    }
    // The slot is checked before the storage hears of the restore.
    assert!(host.objects.lock().unwrap().writes.is_empty());

    // What happens to an attempt between two tries counts at the next one.
    {
        let mut store = host.runtime.store().unwrap();
        let fenced = RestoreHost::attempt("fenced");
        store
            .fence_missing_hosted_attempt(&fenced, "2026-01-01T00:00:00Z".into())
            .unwrap();
        store
            .revoke_hosted(
                ACCOUNT,
                "test-host",
                "grant",
                "revoked",
                "2026-01-01T00:00:00Z",
                None,
            )
            .unwrap();
    }
    drop(slot);
    assert!(matches!(
        host.restore("fenced").unwrap(),
        CreateOutcome::FencedNoEffect { .. }
    ));
    assert!(matches!(
        host.restore("revoked").unwrap(),
        CreateOutcome::Rejected {
            reason: RejectionReason::PolicyDenied,
            ..
        }
    ));
    assert!(matches!(
        host.restore_within("late", Duration::ZERO).unwrap(),
        CreateOutcome::Rejected {
            reason: RejectionReason::DeadlineExceeded,
            ..
        }
    ));
    assert_eq!(host.driver.restore_stages.load(Ordering::Acquire), 0);

    let restored = host.restore("same").unwrap();
    let CreateOutcome::Ready { sandbox, .. } = &restored else {
        panic!("{restored:?}");
    };
    let CreateOutcome::Ready { sandbox: again, .. } = host.restore("same").unwrap() else {
        panic!("a repeat has to find the sandbox");
    };
    assert_eq!(again.target, sandbox.target);
    assert_eq!(host.driver.restore_stages.load(Ordering::Acquire), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restore_during_a_cleanup_can_be_sent_again() {
    let host = RestoreHost::new(Write::ManifestPut, Fault::RefuseFor(Duration::ZERO)).await;
    let cleanup = host
        .backup
        .store()
        .unwrap()
        .acquire(true, None)
        .await
        .unwrap();
    let before = host.objects.lock().unwrap().writes.len();
    host.refused("same");
    assert_eq!(host.objects.lock().unwrap().writes.len(), before);
    cleanup.release().await.unwrap();
    assert!(matches!(
        host.restore("same").unwrap(),
        pp_api::hosted::CreateOutcome::Ready { .. }
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_restore_that_is_throttled_after_its_download_stays_failed() {
    use pp_api::hosted::CreateOutcome;
    use pp_vmm::Vmm as _;

    // The storage refuses the write that follows the download.
    let host = RestoreHost::new(Write::Other, Fault::RefuseFor(Duration::from_millis(600))).await;
    for outcome in [
        host.restore("same").unwrap(),
        host.saved("same"),
        host.restore("same").unwrap(),
    ] {
        assert!(
            matches!(&outcome, CreateOutcome::Failed { reason, .. } if reason == "backup_busy"),
            "{outcome:?}"
        );
    }
    assert!(host.objects.lock().unwrap().hits > 1);
    assert_eq!(host.driver.restore_stages.load(Ordering::Acquire), 1);
    assert!(host.driver.inventory().unwrap().is_empty());
    assert!(host.backup.transfer.try_acquire().is_ok());
}
