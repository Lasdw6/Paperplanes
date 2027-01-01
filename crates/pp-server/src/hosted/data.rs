mod auth;
mod jws;
mod management;
#[cfg(test)]
mod tests;

pub use auth::DataTrust;

use super::*;
use auth::{Access, DataProof, Destination, Verifier, live_record, renewal_grant};
use axum::{
    extract::{FromRequest, Request},
    http::HeaderValue,
    middleware::Next,
};
use pp_api::power::{SandboxPower, SleepState};
use pp_vmm::{ReturnFailure, VmmError, create_clock_us};
use runtime::{elastic::ElasticSwitch, hosted::from_ms};
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::watch;

pub struct HostedDataCredentials {
    pub trust_admin: RuntimeToken,
    pub local_operator: RuntimeToken,
}

pub struct HostedOptions {
    pub enrollment: HostedEnrollment,
    pub management: HostedManagementCredentials,
    pub data: HostedDataCredentials,
    pub trust: DataTrust,
}

pub struct HostedRouters {
    pub standalone: Router,
    pub management: Router,
    pub data: Router,
}

#[derive(Clone)]
struct DataState {
    host: HostedState,
    verifier: Arc<Verifier>,
    active: Arc<Mutex<Vec<Active>>>,
    wake_holds: Arc<Mutex<WakeHolds>>,
    upload_bodies: Arc<Mutex<WakeHolds>>,
    sleep_requests: Arc<Mutex<WakeHolds>>,
    credentials: Arc<HostedDataCredentials>,
}

struct Active {
    access: Arc<Access>,
    cancel: watch::Sender<bool>,
}

struct ActiveRegistration {
    active: Arc<Mutex<Vec<Active>>>,
    access: Arc<Access>,
}

impl Drop for ActiveRegistration {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.retain(|request| !Arc::ptr_eq(&request.access, &self.access));
        }
    }
}

#[derive(Clone)]
struct RequestAccess {
    access: Arc<Access>,
    revoked: watch::Receiver<bool>,
    wake: Option<Arc<RequestWake>>,
}

#[derive(Default)]
struct WakeHolds {
    total: usize,
    per_sandbox: HashMap<Uuid, usize>,
}

struct WakeHold {
    holds: Arc<Mutex<WakeHolds>>,
    id: Uuid,
}

impl WakeHold {
    const SANDBOX_LIMIT: usize = 8;

    fn acquire(
        holds: &Arc<Mutex<WakeHolds>>,
        id: Uuid,
        sandbox_limit: usize,
    ) -> Result<Self, DataFailure> {
        const HOST_LIMIT: usize = 64;
        let mut count = holds
            .lock()
            .map_err(|_| DataFailure::wake_queue("hold_unavailable"))?;
        if count.total >= HOST_LIMIT
            || count.per_sandbox.get(&id).copied().unwrap_or(0) >= sandbox_limit
        {
            return Err(DataFailure::wake_queue("hold_limit"));
        }
        *count.per_sandbox.entry(id).or_default() += 1;
        count.total += 1;
        Ok(Self {
            holds: holds.clone(),
            id,
        })
    }
}

impl Drop for WakeHold {
    fn drop(&mut self) {
        let mut count = self.holds.lock().unwrap_or_else(|error| error.into_inner());
        count.total -= 1;
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            count.per_sandbox.entry(self.id)
        {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

struct RequestWake {
    until: tokio::time::Instant,
    permit: Mutex<Option<WakeHold>>,
    // The boot and state this request found, if the sandbox was not awake.
    found: Mutex<Option<(u64, SleepState)>>,
    ready: Mutex<Option<Ready>>,
}

#[derive(Clone, Copy)]
struct Ready {
    boot: u64,
    /// The boot started from disk, now or before an earlier request.
    cold_boot: bool,
    /// It started from disk while this request waited.
    started_from_disk: bool,
}

impl RequestWake {
    fn hold_for_power(
        &self,
        power: SleepState,
        holds: &Arc<Mutex<WakeHolds>>,
        id: Uuid,
    ) -> Result<bool, DataFailure> {
        if power == SleepState::Awake {
            return Ok(false);
        }
        let mut permit = self
            .permit
            .lock()
            .map_err(|_| DataFailure::wake_queue("hold_unavailable"))?;
        if permit.is_none() {
            *permit = Some(WakeHold::acquire(holds, id, WakeHold::SANDBOX_LIMIT)?);
        }
        Ok(true)
    }

    fn found(&self, power: &SandboxPower) -> Result<Option<(u64, SleepState)>, DataFailure> {
        let mut found = self
            .found
            .lock()
            .map_err(|_| DataFailure::wake_queue("hold_unavailable"))?;
        if found.is_none() && power.power != SleepState::Awake {
            *found = Some((power.boot, power.power));
        }
        Ok(*found)
    }
}

// Every start from disk raises the boot number first. A request that arrives
// after that, while the sandbox is still waking, needs the node's own answer.
fn started_from_disk(found: Option<(u64, SleepState)>, boot: u64, memory_restored: bool) -> bool {
    found.is_some_and(|(before, state)| {
        boot != before || (state == SleepState::Waking && !memory_restored)
    })
}

const PREFIX: &str = "/data/v1/sandboxes/";
const DPOP: &str = "dpop";
const DPOP_NONCE: &str = "dpop-nonce";

pub fn hosted_routers(
    store: Store,
    standalone: RuntimeToken,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
    config: HostedOptions,
) -> Result<HostedRouters, RuntimeError> {
    hosted_routers_with_elastic(
        store,
        standalone,
        profiles,
        node,
        max_sandboxes,
        config,
        ElasticSwitch::from_env()?,
    )
}

pub fn hosted_routers_with_elastic(
    store: Store,
    standalone: RuntimeToken,
    profiles: &[Profile],
    node: Option<NodeClient>,
    max_sandboxes: NonZeroU32,
    config: HostedOptions,
    elastic: ElasticSwitch,
) -> Result<HostedRouters, RuntimeError> {
    let credentials = [
        &standalone,
        &config.management.lifecycle,
        &config.management.customer_delete,
        &config.data.trust_admin,
        &config.data.local_operator,
    ];
    if credentials
        .iter()
        .enumerate()
        .any(|(i, token)| credentials[..i].iter().any(|other| token.overlaps(other)))
    {
        return Err(RuntimeError::BadRequest(
            "hosted credentials must be purpose scoped and distinct",
        ));
    }
    let verifier = Verifier::new(config.trust)?;
    let mut state = lifecycle_state(
        store,
        profiles,
        node,
        max_sandboxes,
        config.enrollment,
        config.management,
    )?;
    state.placements = true;
    let pin = runtime::hosted::fingerprint(&(
        &state.enrollment.trust_root_id,
        &verifier.bootstrap_issuer,
        jws::digest(verifier.root),
    ))?;
    if !state.app.runtime.store()?.pin_hosted_data(
        &state.enrollment.account_id,
        &state.enrollment.host_id,
        &pin,
    )? {
        return Err(RuntimeError::Conflict(
            "hosted signing root differs from the pinned enrollment",
        ));
    }
    if elastic.enabled {
        state
            .app
            .runtime
            .enable_elastic(&state.enrollment, elastic)?;
        state.elastic = Some(Uuid::new_v4());
    }
    let data = DataState {
        host: state.clone(),
        verifier: Arc::new(verifier),
        active: Arc::new(Mutex::new(Vec::new())),
        wake_holds: Arc::new(Mutex::new(WakeHolds::default())),
        upload_bodies: Arc::new(Mutex::new(WakeHolds::default())),
        sleep_requests: Arc::new(Mutex::new(WakeHolds::default())),
        credentials: Arc::new(config.data),
    };
    Ok(HostedRouters {
        standalone: v0_router(state.app.clone(), standalone),
        management: management_router(state).merge(management::router(data.clone())),
        data: data_router(data),
    })
}

fn data_router(state: DataState) -> Router {
    Router::new()
        .route("/data/v1/sandboxes/{id}/exec", post(exec))
        .route(
            "/data/v1/sandboxes/{id}/files",
            get(read_file)
                .put(write_file)
                .layer(DefaultBodyLimit::max(MAX_FILE_BYTES)),
        )
        .route("/data/v1/sandboxes/{id}/sleep", post(sleep))
        .route("/data/v1/sandboxes/{id}/wake", post(wake))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_data_proof,
        ))
        .route(
            "/data/v1/sandboxes/{id}/session-challenges",
            post(challenge),
        )
        .route("/data/v1/sandboxes/{id}/sessions", post(session))
        .fallback(|| async { DataFailure::HIDDEN })
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                let mut response = next.run(request).await;
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                response
            },
        ))
        .with_state(state)
}

impl DataState {
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T, DataFailure> + Send + 'static,
    ) -> Result<T, DataFailure> {
        let state = self.clone();
        tokio::task::spawn_blocking(move || {
            state
                .host
                .app
                .runtime
                .require_storage()
                .map_err(DataFailure::from)?;
            operation(&state)
        })
        .await
        .map_err(|_| DataFailure::UNAVAILABLE)?
    }

    async fn hold_for_wake(
        &self,
        request: &RequestAccess,
        timeout: Duration,
    ) -> Result<(), DataFailure> {
        let Some(wake_state) = request.wake.as_ref() else {
            return Ok(());
        };
        let id = request.access.grant.target.sandbox_id;
        let initial = Arc::clone(&request.access);
        let lease_ms = self
            .run(move |state| {
                let store = state.host.app.runtime.read_store()?;
                check_live_access(&store, &initial, now_ms()?, true)
            })
            .await?;
        let until = tokio::time::Instant::now()
            + timeout.min(Duration::from_millis(
                request
                    .access
                    .expires_at_ms
                    .min(lease_ms)
                    .saturating_sub(now_ms()?),
            ));
        let until = until.min(wake_state.until);
        let mut revoked = request.revoked.clone();
        let mut reason = "waking";
        loop {
            if tokio::time::Instant::now() >= until {
                return Err(DataFailure::wake_queue(reason));
            }
            let access = Arc::clone(&request.access);
            let revoked_now = revoked.clone();
            let waiting = wake_state.clone();
            let wake = self.run(move |state| {
                if *revoked_now.borrow() {
                    return Err(DataFailure::REVOKED);
                }
                let runtime = &state.host.app.runtime;
                {
                    let store = runtime.read_store()?;
                    check_live_access(&store, &access, now_ms()?, true)?;
                }
                let power = runtime
                    .power(id)
                    .map_err(|_| DataFailure::wake_queue("wake_unavailable"))?;
                let found = waiting.found(&power)?;
                let joined =
                    matches!(found, Some((boot, SleepState::Waking)) if boot == power.boot);
                if !waiting.hold_for_power(power.power, &state.wake_holds, id)? && !joined {
                    return Ok(Ok(Ready {
                        boot: power.boot,
                        cold_boot: power.wake_reason.is_some(),
                        started_from_disk: started_from_disk(found, power.boot, true),
                    }));
                }
                if pp_vmm::retained_cutover_held() {
                    return Err(DataFailure::wake_queue("runtime_upgrade"));
                }
                match runtime.wake_for_request(id, access.grant.target.generation) {
                    Ok(woke) => Ok(Ok(Ready {
                        boot: woke.boot,
                        cold_boot: woke.cold_boot,
                        started_from_disk: started_from_disk(
                            found,
                            woke.boot,
                            woke.memory_restored,
                        ),
                    })),
                    Err(RuntimeError::Driver(VmmError::SleepBusy)) => Ok(Err("waking")),
                    Err(RuntimeError::WakeCapacity) => Ok(Err("no_room")),
                    Err(RuntimeError::Driver(VmmError::BootConfirmationRequired)) => {
                        Err(DataFailure::wake_queue("waiting_for_boot_confirmation"))
                    }
                    Err(RuntimeError::Driver(
                        error @ (VmmError::DiskStartResting { .. } | VmmError::SleepReturn(_)),
                    )) => Err(error.into()),
                    Err(_) => Err(DataFailure::wake_queue("wake_unavailable")),
                }
            });
            let ready = tokio::select! {
                biased;
                _ = revoked.changed() => return Err(DataFailure::REVOKED),
                ready = tokio::time::timeout_at(until, wake) => {
                    ready.map_err(|_| DataFailure::wake_queue(reason))??
                }
            };
            match ready {
                Ok(mut ready) => {
                    let mut observed = wake_state
                        .ready
                        .lock()
                        .map_err(|_| DataFailure::wake_queue("hold_unavailable"))?;
                    if let Some(earlier) = *observed {
                        ready.cold_boot |= earlier.boot == ready.boot && earlier.cold_boot;
                    }
                    *observed = Some(ready);
                    return Ok(());
                }
                Err(wait) => reason = wait,
            }
            tokio::time::sleep_until(
                (tokio::time::Instant::now() + Duration::from_millis(50)).min(until),
            )
            .await;
        }
    }

    async fn guest(
        &self,
        request_access: RequestAccess,
        request: GuestRequest,
    ) -> Result<Reply, DataFailure> {
        let Some(wake) = request_access.wake.as_ref() else {
            return self
                .dispatch_guest(request_access, request, Duration::ZERO)
                .await;
        };
        retry_sleep_dispatch(wake.until, request, |request, remaining| {
            self.dispatch_guest(request_access.clone(), request, remaining)
        })
        .await
    }

    async fn dispatch_guest(
        &self,
        request_access: RequestAccess,
        mut request: GuestRequest,
        hold: Duration,
    ) -> Result<Reply, DataFailure> {
        self.hold_for_wake(&request_access, hold).await?;
        let RequestAccess {
            access,
            revoked,
            wake,
        } = request_access;
        let id = access.grant.target.sandbox_id;
        let exec = matches!(request, GuestRequest::Exec { .. });
        let token_deadline = access.expires_at_ms;
        let generation = access.grant.target.generation;
        let token_until = tokio::time::Instant::now()
            + Duration::from_millis(token_deadline.saturating_sub(now_ms()?));
        let dispatch_by = wake
            .as_ref()
            .map_or(token_until, |wake| wake.until.min(token_until));
        let dispatch_expired = || {
            if dispatch_by < token_until {
                DataFailure::wake_queue("dispatch_wait")
            } else {
                DataFailure::TOKEN
            }
        };
        let admission_failed = |error| {
            if wake.is_some() {
                DataFailure::wake_queue("dispatch_unavailable")
            } else {
                DataFailure::from(error)
            }
        };
        let permit = tokio::time::timeout_at(
            dispatch_by,
            self.host
                .app
                .admit_guest(id, &request, std::future::ready(Ok(()))),
        )
        .await
        .map_err(|_| dispatch_expired())?
        .map_err(admission_failed)?;
        let (mut permit, deadline) = tokio::time::timeout_at(
            dispatch_by,
            self.run(move |state| {
                let now = now_ms()?;
                let store = state.host.app.runtime.read_store()?;
                let deadline = check_live_access(&store, &access, now, true)?;
                Ok((permit, deadline))
            }),
        )
        .await
        .map_err(|_| dispatch_expired())??;
        if *revoked.borrow() {
            return Err(DataFailure::REVOKED);
        }
        // Token expiry gates admission and dispatch. Once dispatched, an
        // exec can run to its guest timeout, subject to the lease and grant.
        let deadline = if exec {
            deadline
        } else {
            deadline.min(token_deadline)
        };
        let expired = || {
            if !exec && deadline == token_deadline {
                DataFailure::TOKEN
            } else {
                DataFailure::EXPIRED
            }
        };
        // Capture the shared monotonic clock before sampling wall time, so
        // scheduling delays cannot extend the credential's dispatch window.
        let clock_us = create_clock_us();
        let now = now_ms()?;
        if now >= token_deadline {
            return Err(DataFailure::TOKEN);
        }
        let remaining = deadline.saturating_sub(now);
        if remaining == 0 {
            return Err(expired());
        }
        if let GuestRequest::Exec { timeout_ms, .. } = &mut request {
            *timeout_ms =
                Some(u64::from(pp_guest::exec_timeout(*timeout_ms)).min(remaining) as u32);
        }
        // The node already carries this pre-dispatch deadline through worker
        // admission and the vsock handshake, including with older nodes.
        // now_ms rounds wall time down. Round the remaining token budget
        // down too, so the monotonic deadline cannot grant a fractional ms.
        let dispatch_ms = remaining.min((token_deadline - now).saturating_sub(1));
        let dispatch_deadline_us = clock_us.saturating_add(dispatch_ms.saturating_mul(1000));
        permit
            .dispatch()
            .map_err(|error| admission_failed(error.into()))?;
        if let Some(wake) = &wake {
            wake.permit
                .lock()
                .map_err(|_| DataFailure::wake_queue("hold_unavailable"))?
                .take();
        }
        tokio::time::timeout(
            Duration::from_millis(remaining),
            self.host.app.runtime.authorized_guest(
                id,
                request,
                generation,
                permit.deadline_us.min(dispatch_deadline_us),
            ),
        )
        .await
        .map_err(|_| expired())?
        .map_err(|error| match error {
            RuntimeError::NotFound(_) => DataFailure::HIDDEN,
            RuntimeError::BadRequest(_) => DataFailure::INVALID,
            RuntimeError::Driver(VmmError::GuestQueueTimeout)
                if now_ms().is_ok_and(|now| now >= token_deadline) =>
            {
                DataFailure::TOKEN
            }
            other => DataFailure::from(other),
        })
    }
}

async fn retry_sleep_dispatch<T, F: std::future::Future<Output = Result<T, DataFailure>>>(
    until: tokio::time::Instant,
    request: GuestRequest,
    mut dispatch: impl FnMut(GuestRequest, Duration) -> F,
) -> Result<T, DataFailure> {
    loop {
        let remaining = until.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(DataFailure::wake_queue("waking"));
        }
        // SleepBusy is returned by the node before the guest call is sent.
        match dispatch(request.clone(), remaining).await {
            Err(DataFailure(_, _, _, Some(reason), _)) if reason == "sleep_transition" => {}
            result => return result,
        }
    }
}

fn check_live_access(
    store: &Store,
    access: &Access,
    now: u64,
    require_token: bool,
) -> Result<u64, DataFailure> {
    if require_token && now >= access.expires_at_ms {
        return Err(DataFailure::TOKEN);
    }
    if store.placement_superseded(&access.grant.target)? {
        return Err(DataFailure::MOVED);
    }
    let record = live_record(store, &access.grant.target, now)?;
    if store.hosted_grant_revoked(&access.grant, access.signer.as_deref())? {
        return Err(DataFailure::REVOKED);
    }
    Ok(record.expires_at_ms)
}

async fn require_data_proof(
    State(state): State<DataState>,
    mut request: Request,
    next: Next,
) -> Result<Response, DataFailure> {
    let (id, route) = request
        .uri()
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .ok_or(DataFailure::HIDDEN)?;
    let id = canonical_id(id)?;
    let operation = match (request.method().as_str(), route) {
        // Running a command already wakes a sandbox, so the same grant covers
        // asking for sleep or wake directly.
        ("POST", "exec" | "sleep" | "wake") => wire::DataOperation::Exec,
        ("GET", "files") => wire::DataOperation::FilesRead,
        ("PUT", "files") => wire::DataOperation::FilesWrite,
        _ => return Err(DataFailure::HIDDEN),
    };
    let require_token_at_completion = operation != wire::DataOperation::Exec;
    let auth = single_header(request.headers(), header::AUTHORIZATION.as_str())
        .ok_or(DataFailure::TOKEN)?;
    let (scheme, token) = auth.split_once(' ').ok_or(DataFailure::TOKEN)?;
    if !scheme.eq_ignore_ascii_case("DPoP") {
        return Err(DataFailure::TOKEN);
    }
    let token = token.to_owned();
    let proof = single_header(request.headers(), DPOP)
        .ok_or(DataFailure::PROOF)?
        .to_owned();
    let htu = format!(
        "{}{}",
        state.host.enrollment.data_origin,
        request.uri().path()
    );
    let method = request.method().clone();
    let (access, mut revoked, registration, _activity) = state
        .run(move |state| {
            let mut active = state.active.lock().map_err(|_| DataFailure::UNAVAILABLE)?;
            let mut store = state.host.app.runtime.store()?;
            let target = state.host.enrollment.stored_target(&store, id)?;
            let access = Arc::new(state.verifier.authorize(
                &mut store,
                &target,
                DataProof {
                    token: &token,
                    proof: &proof,
                    destination: Destination {
                        method: method.as_str(),
                        htu: &htu,
                    },
                    operation,
                    nonce: None,
                },
                now_ms()?,
            )?);
            let (cancel, revoked) = watch::channel(false);
            active.push(Active {
                access: access.clone(),
                cancel,
            });
            let registration = Arc::new(ActiveRegistration {
                active: Arc::clone(&state.active),
                access: Arc::clone(&access),
            });
            drop(store);
            let activity = state.host.app.runtime.track_idle_request(id, true);
            Ok((access, revoked, registration, activity))
        })
        .await?;
    // Keep the cancellation sender registered until the final access check.
    let _registration = registration;
    let wake = if state
        .run(|state| Ok(state.host.app.runtime.sleep_enabled()))
        .await?
    {
        Some(Arc::new(RequestWake {
            until: tokio::time::Instant::now() + Duration::from_secs(30),
            permit: Mutex::new(None),
            found: Mutex::new(None),
            ready: Mutex::new(None),
        }))
    } else {
        None
    };
    request.extensions_mut().insert(RequestAccess {
        access: access.clone(),
        revoked: revoked.clone(),
        wake: wake.clone(),
    });
    let mut response = tokio::select! {
        biased;
        _ = revoked.changed() => return Err(DataFailure::REVOKED),
        _ = tokio::time::sleep(Duration::from_millis(access.expires_at_ms.saturating_sub(now_ms()?))), if require_token_at_completion => {
            return Err(DataFailure::TOKEN);
        }
        response = next.run(request) => response,
    };
    if let Some(wake) = wake
        && let Some(ready) = *wake.ready.lock().map_err(|_| DataFailure::UNAVAILABLE)?
    {
        report_boot(response.headers_mut(), ready.boot, ready.cold_boot);
    }
    let check = state.run(move |state| {
        let store = state.host.app.runtime.read_store()?;
        check_live_access(&store, &access, now_ms()?, require_token_at_completion).map(drop)
    });
    tokio::select! {
        biased;
        _ = revoked.changed() => Err(DataFailure::REVOKED),
        result = check => result.map(|()| response),
    }
}

// Repeated for the whole boot, so a client that missed one reply still learns
// that running processes were lost.
fn report_boot(headers: &mut HeaderMap, boot: u64, cold: bool) {
    headers.insert("paperplanes-boot", HeaderValue::from(boot));
    if cold {
        headers.insert(
            "paperplanes-wake-reason",
            HeaderValue::from_static("memory_checkpoint_unavailable"),
        );
    }
}

async fn challenge(
    State(state): State<DataState>,
    Path(id): Path<String>,
    uri: axum::http::Uri,
    request: Payload<wire::SessionChallengeRequest>,
) -> Result<
    (
        [(axum::http::HeaderName, HeaderValue); 1],
        Json<wire::SessionChallenge>,
    ),
    DataFailure,
> {
    let id = canonical_id(&id)?;
    let Json(request) = request.map_err(|_| DataFailure::INVALID)?;
    if uri.path() != format!("{PREFIX}{id}/session-challenges") || !identifier(&request.grant_id) {
        return Err(DataFailure::INVALID);
    }
    let challenge = state
        .run(move |state| {
            let store = state.host.app.runtime.store()?;
            let target = state.host.enrollment.stored_target(&store, id)?;
            let now = now_ms()?;
            let (grant, expiry) = renewal_grant(&store, &target, &request.grant_id, now)?;
            let seconds = now / 1000;
            let expires_at = (seconds + 60).min(expiry);
            if expires_at <= seconds {
                return Err(DataFailure::EXPIRED);
            }
            let nonce = jws::opaque_nonce().ok_or(DataFailure::UNAVAILABLE)?;
            let (nonce, expires) = store.hosted_challenge(
                &target,
                &grant,
                seconds as i64,
                &nonce,
                expires_at as i64,
            )?;
            Ok(wire::SessionChallenge {
                nonce,
                expires_at: from_ms(expires as u64 * 1000)?,
            })
        })
        .await?;
    let nonce = HeaderValue::from_str(&challenge.nonce).map_err(|_| DataFailure::UNAVAILABLE)?;
    Ok((
        [(axum::http::HeaderName::from_static(DPOP_NONCE), nonce)],
        Json(challenge),
    ))
}

async fn session(
    State(state): State<DataState>,
    Path(id): Path<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    request: Payload<wire::SessionRequest>,
) -> Result<Json<wire::Credential>, DataFailure> {
    let id = canonical_id(&id)?;
    let Json(request) = request.map_err(|_| DataFailure::INVALID)?;
    if uri.path() != format!("{PREFIX}{id}/sessions") || !identifier(&request.grant_id) {
        return Err(DataFailure::INVALID);
    }
    let htu = format!("{}{}", state.host.enrollment.data_origin, uri.path());
    let proof = single_header(&headers, DPOP)
        .ok_or(DataFailure::PROOF)?
        .to_owned();
    Ok(Json(
        state
            .run(move |state| {
                let mut store = state.host.app.runtime.store()?;
                let target = state.host.enrollment.stored_target(&store, id)?;
                state.verifier.session(
                    &mut store,
                    &target,
                    &request.grant_id,
                    &proof,
                    Destination {
                        method: "POST",
                        htu: &htu,
                    },
                    now_ms()?,
                )
            })
            .await?,
    ))
}

async fn exec(
    State(state): State<DataState>,
    Extension(access): Extension<RequestAccess>,
    request: Request,
) -> Result<Json<ExecResult>, DataFailure> {
    let request = read_exec_request(request, access.access.expires_at_ms).await?;
    validate_exec(&request).map_err(|_| DataFailure::INVALID)?;
    match state.guest(access, GuestRequest::exec(request)).await? {
        Reply::Exec(reply) => Ok(Json(reply.result)),
        _ => Err(DataFailure::UNAVAILABLE),
    }
}

// Longer than the 120 seconds a save may take, so a repeated request can wait
// for the first one to finish.
const SLEEP_WAIT: Duration = Duration::from_secs(150);
const SLEEP_REQUESTS_PER_SANDBOX: usize = 2;

async fn sleep(
    State(state): State<DataState>,
    Extension(access): Extension<RequestAccess>,
) -> Result<Json<SleepReply>, DataFailure> {
    if pp_vmm::retained_cutover_held() {
        return Err(DataFailure::wake_queue("runtime_upgrade"));
    }
    let id = access.access.grant.target.sandbox_id;
    let hold = WakeHold::acquire(&state.sleep_requests, id, SLEEP_REQUESTS_PER_SANDBOX)?;
    let access = Arc::clone(&access.access);
    let power = state
        .run(move |state| {
            let _hold = hold;
            let runtime = &state.host.app.runtime;
            check_live_access(&*runtime.read_store()?, &access, now_ms()?, true)?;
            runtime
                .sleep_when_settled(id, true, SLEEP_WAIT)
                .map_err(sleep_failure)
        })
        .await?
        .ok_or(DataFailure::IN_USE)?;
    Ok(Json(SleepReply {
        state: power.power,
        boot: power.boot,
    }))
}

async fn wake(
    State(state): State<DataState>,
    Extension(access): Extension<RequestAccess>,
) -> Result<Json<WakeReply>, DataFailure> {
    let Some(waiting) = access.wake.clone() else {
        // Sleep is off on this server. A running sandbox is already awake.
        let id = access.access.grant.target.sandbox_id;
        let power = state
            .run(move |state| state.host.app.runtime.power(id).map_err(sleep_failure))
            .await?;
        if power.power != SleepState::Awake {
            return Err(DataFailure::NO_SLEEP);
        }
        return Ok(Json(WakeReply::new(power.boot, false)));
    };
    state
        .hold_for_wake(&access, Duration::from_secs(30))
        .await?;
    waiting
        .permit
        .lock()
        .map_err(|_| DataFailure::wake_queue("hold_unavailable"))?
        .take();
    let ready = *waiting
        .ready
        .lock()
        .map_err(|_| DataFailure::wake_queue("hold_unavailable"))?;
    let ready = ready.ok_or(DataFailure::UNAVAILABLE)?;
    Ok(Json(WakeReply::new(ready.boot, ready.started_from_disk)))
}

#[derive(serde::Serialize)]
struct SleepReply {
    /// `awake` when another request woke the sandbox right after it slept.
    state: SleepState,
    boot: u64,
}

#[derive(serde::Serialize)]
struct WakeReply {
    state: SleepState,
    boot: u64,
    /// The sandbox started from disk while this request waited, so programs that
    /// were running before are gone. False if it was already awake.
    started_from_disk: bool,
}

impl WakeReply {
    fn new(boot: u64, started_from_disk: bool) -> Self {
        Self {
            state: SleepState::Awake,
            boot,
            started_from_disk,
        }
    }
}

fn sleep_failure(error: RuntimeError) -> DataFailure {
    match error {
        RuntimeError::Driver(VmmError::SleepUnavailable) => DataFailure::NO_SLEEP,
        RuntimeError::Driver(VmmError::SleepTooSlow { .. }) => DataFailure::SLEEP_TOO_SLOW,
        RuntimeError::Driver(VmmError::SleepStorageBusy) => {
            DataFailure::wake_queue("sleep_storage")
        }
        RuntimeError::Driver(VmmError::BootConfirmationRequired) => {
            DataFailure::wake_queue("waiting_for_boot_confirmation")
        }
        RuntimeError::SandboxDead | RuntimeError::NotFound(_) => DataFailure::HIDDEN,
        other => other.into(),
    }
}

async fn read_exec_request(
    request: Request,
    token_deadline: u64,
) -> Result<ExecRequest, DataFailure> {
    let remaining = Duration::from_millis(token_deadline.saturating_sub(now_ms()?));
    if remaining.is_zero() {
        return Err(DataFailure::TOKEN);
    }
    let budget = remaining.min(Duration::from_secs(15));
    let input = tokio::time::timeout(budget, Json::<ExecRequest>::from_request(request, &()))
        .await
        .map_err(|_| {
            if budget == remaining {
                DataFailure::TOKEN
            } else {
                DataFailure::INVALID
            }
        })?;
    if now_ms()? >= token_deadline {
        return Err(DataFailure::TOKEN);
    }
    input
        .map(|Json(request)| request)
        .map_err(|_| DataFailure::INVALID)
}

async fn read_file(
    State(state): State<DataState>,
    Extension(access): Extension<RequestAccess>,
    query: Result<Query<FileQuery>, QueryRejection>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], Vec<u8>), DataFailure> {
    let path = hosted_path(query)?;
    match state
        .guest(access, GuestRequest::ReadHostedFile { path })
        .await?
    {
        Reply::File(file) => Ok((
            [(header::CONTENT_TYPE, "application/octet-stream")],
            file.decode().map_err(|_| DataFailure::UNAVAILABLE)?,
        )),
        _ => Err(DataFailure::UNAVAILABLE),
    }
}

async fn write_file(
    State(state): State<DataState>,
    Extension(access): Extension<RequestAccess>,
    query: Result<Query<FileQuery>, QueryRejection>,
    request: Request,
) -> Result<StatusCode, DataFailure> {
    let path = hosted_path(query)?;
    if !single_header(request.headers(), header::CONTENT_TYPE.as_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("application/octet-stream"))
    {
        return Err(DataFailure::INVALID);
    }
    let _upload = upload_hold(
        &state.upload_bodies,
        access.access.grant.target.sandbox_id,
        access
            .wake
            .is_some()
            .then(|| state.host.app.guests.sandbox_capacity()),
    )?;
    let body = Bytes::from_request(request, &());
    let body = match access.wake.as_ref() {
        Some(wake) => tokio::time::timeout_at(wake.until, body)
            .await
            .map_err(|_| DataFailure::wake_queue("upload_wait"))?,
        None => body.await,
    }
    .map_err(|_| DataFailure::INVALID)?;
    match state
        .guest(
            access,
            GuestRequest::WriteHostedFile {
                path,
                data: FileData::encode(&body),
            },
        )
        .await?
    {
        Reply::Ok => Ok(StatusCode::NO_CONTENT),
        _ => Err(DataFailure::UNAVAILABLE),
    }
}

// Bounds the bodies buffered while sandboxes wake, in total and for each
// sandbox up to what the guest queue accepts. Without sleep, uploads reach guest admission directly and a
// stalled client cannot block others.
fn upload_hold(
    holds: &Arc<Mutex<WakeHolds>>,
    id: Uuid,
    sandbox_limit: Option<usize>,
) -> Result<Option<WakeHold>, DataFailure> {
    sandbox_limit
        .map(|limit| WakeHold::acquire(holds, id, limit))
        .transpose()
        .map_err(|_| VmmError::GuestQueueFull.into())
}

fn hosted_path(query: Result<Query<FileQuery>, QueryRejection>) -> Result<String, DataFailure> {
    let Query(query) = query.map_err(|_| DataFailure::INVALID)?;
    pp_guest::valid_hosted_file_path(&query.path)
        .then_some(query.path)
        .ok_or(DataFailure::INVALID)
}

fn canonical_id(value: &str) -> Result<Uuid, DataFailure> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| id.to_string() == value)
        .ok_or(DataFailure::HIDDEN)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    (values.next().is_none()).then_some(value)
}

#[derive(Debug)]
/// Status, code, message, a value for a header, and how long to wait before the next try.
struct DataFailure(
    StatusCode,
    &'static str,
    &'static str,
    Option<String>,
    Option<Duration>,
);

impl DataFailure {
    const TOKEN: Self = Self(
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "Invalid data credential",
        None,
        None,
    );
    const PROOF: Self = Self(
        StatusCode::UNAUTHORIZED,
        "invalid_dpop_proof",
        "Invalid DPoP proof",
        None,
        None,
    );
    const SCOPE: Self = Self(
        StatusCode::FORBIDDEN,
        "insufficient_scope",
        "Operation is outside the grant",
        None,
        None,
    );
    const REVOKED: Self = Self(
        StatusCode::FORBIDDEN,
        "grant_revoked",
        "Grant revoked",
        None,
        None,
    );
    const HIDDEN: Self = Self(
        StatusCode::NOT_FOUND,
        "not_found",
        "Resource not found",
        None,
        None,
    );
    const MOVED: Self = Self(
        StatusCode::GONE,
        "sandbox_moved",
        "Sandbox moved",
        None,
        None,
    );
    const EXPIRED: Self = Self(
        StatusCode::GONE,
        "lease_expired",
        "Lease expired",
        None,
        None,
    );
    const INVALID: Self = Self(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "Invalid data request",
        None,
        None,
    );
    const NO_SLEEP: Self = Self(
        StatusCode::CONFLICT,
        "sleep_unavailable",
        "Sleep is off for this sandbox",
        None,
        None,
    );
    const SLEEP_TOO_SLOW: Self = Self(
        StatusCode::CONFLICT,
        "sleep_unavailable",
        "This sandbox has too much memory to save quickly enough on this server",
        None,
        None,
    );
    const IN_USE: Self = Self(
        StatusCode::CONFLICT,
        "sandbox_in_use",
        "The sandbox is in use and stayed awake",
        None,
        None,
    );
    const UNAVAILABLE: Self = Self(
        StatusCode::SERVICE_UNAVAILABLE,
        "result_unavailable",
        "Result unavailable",
        None,
        None,
    );

    fn wake_queue(reason: &str) -> Self {
        Self(
            StatusCode::SERVICE_UNAVAILABLE,
            "guest_queue_timeout",
            "Waiting for sandbox wake",
            Some(reason.into()),
            None,
        )
    }

    /// Another try would end in the same way.
    fn cannot_wake(message: &'static str) -> Self {
        Self(StatusCode::CONFLICT, "conflict", message, None, None)
    }

    fn nonce(value: &str) -> Self {
        Self(
            StatusCode::UNAUTHORIZED,
            "use_dpop_nonce",
            "Use the runtime nonce",
            Some(value.to_owned()),
            None,
        )
    }
}

impl From<RuntimeError> for DataFailure {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::Driver(error) => Self::from(error),
            _ => Self::UNAVAILABLE,
        }
    }
}

impl From<VmmError> for DataFailure {
    fn from(error: VmmError) -> Self {
        match error {
            VmmError::SleepBusy => Self::wake_queue("sleep_transition"),
            VmmError::DiskStartResting { left } => Self {
                4: Some(left),
                ..Self::wake_queue("disk_start_failed")
            },
            VmmError::SleepReturn(failure) => match failure {
                ReturnFailure::StorageUnavailable => Self(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "backup_unavailable",
                    "The storage of this sleeping sandbox did not answer. Nothing is lost",
                    None,
                    None,
                ),
                ReturnFailure::Claimed => {
                    Self::cannot_wake("Another server already woke this sandbox")
                }
                ReturnFailure::Damaged => {
                    Self::cannot_wake("A part of the sandbox's disk is missing or damaged")
                }
            },
            VmmError::GuestBusy => Self(
                StatusCode::CONFLICT,
                "guest_busy",
                "Sandbox guest operation limit reached",
                None,
                None,
            ),
            VmmError::GuestQueueFull => Self(
                StatusCode::TOO_MANY_REQUESTS,
                "guest_queue_full",
                "Guest operation queue is full",
                None,
                None,
            ),
            VmmError::GuestQueueTimeout => Self(
                StatusCode::SERVICE_UNAVAILABLE,
                "guest_queue_timeout",
                "Guest operation worker wait expired",
                None,
                None,
            ),
            _ => Self::UNAVAILABLE,
        }
    }
}

impl From<pp_store::StoreError> for DataFailure {
    fn from(_: pp_store::StoreError) -> Self {
        Self::UNAVAILABLE
    }
}

impl IntoResponse for DataFailure {
    fn into_response(self) -> Response {
        let mut response = (
            self.0,
            Json(wire::DataError {
                code: self.1.into(),
                message: self.2.into(),
            }),
        )
            .into_response();
        if self.0 == StatusCode::UNAUTHORIZED {
            if let Ok(header) = HeaderValue::from_str(&format!("DPoP error=\"{}\"", self.1)) {
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, header);
            }
            if let Some(value) = &self.3
                && let Ok(header) = HeaderValue::from_str(value)
            {
                response.headers_mut().insert(DPOP_NONCE, header);
            }
        }
        if matches!(self.1, "guest_queue_full" | "guest_queue_timeout") {
            http_error::set_retry_after(&mut response, self.4);
            if let Some(reason) = self.3
                && let Ok(value) = HeaderValue::from_str(&reason)
            {
                response
                    .headers_mut()
                    .insert("x-paperplanes-queue-reason", value);
            }
        }
        response
    }
}
