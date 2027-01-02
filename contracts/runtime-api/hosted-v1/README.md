# Runtime hosted v1 contract

The hosted extension specifies a separate private management interface and direct data authorization. The standalone [v0 management API](../v0/openapi.yaml) keeps its existing behavior. Every shape below refers to a definition in [schema.json](schema.json). The [conformance traces](conformance.json) describe intended wire behavior. A null response in a trace represents a lost reply, with the request potentially already committed.

## Private management

Use JSON on the private management listener. Bind the local credential to enrollment and authorize the account and host in each payload. Hosted management, signing trust administration and direct customer delete use purpose-scoped credentials. The direct-delete credential stays with Pilot and is distinct from the human-approved admin credential. Account keys and data-plane proofs stay off this listener.

| Method and path | Request | Successful protocol reply |
| --- | --- | --- |
| POST /hosted/v1/sandboxes | Create | CreateOutcome |
| POST /hosted/v1/create-status | CreateStatus | CreateOutcome |
| POST /hosted/v1/sandboxes/get | Get | Sandbox |
| POST /hosted/v1/sandboxes/list | List | InventoryPage |
| PATCH /hosted/v1/sandboxes | Patch | PatchOutcome |
| POST /hosted/v1/sandboxes/delete | Delete | DeleteOutcome |
| PUT /hosted/v1/drain | SetDrain | DrainState |
| POST /hosted/v1/final-backups | FinalBackupsRequest | FinalBackups |
| POST /v0/admission/teardown-fence | TeardownFenceAcquire | TeardownFenceView |
| PUT /v0/admission/teardown-fence | TeardownFenceToken | TeardownFenceView |
| DELETE /v0/admission/teardown-fence | TeardownFenceToken | 204 |
| POST /v0/admission/teardown-fence/destroy-started | TeardownFenceToken | TeardownFenceView |
| POST /hosted/v1/revocations | RevokeAccess | RevocationApplied |
| PUT /hosted/v1/signer-set | InstallSignerSet | SignerSetApplied |

Fleet teardown uses the v0 admin routes in the table above. While a teardown
fence is active, local and hosted create admission returns `teardown_draining`,
and label updates that would add `ppr.ignore` are rejected.

The lifecycle credential also authorizes read-only `GET /hosted/v1/capacity`
on the management listener. Its `AdmissionCapacity` response includes total
`capacity` and remaining `headroom` in slots, CPU millicores, memory bytes, and
disk bytes. Slots use the sole enrolled profile, or the profile named
`default` when several are enrolled. Both slot counts honor runtime server,
profile, and resource limits. Host commitments include prepared warm clones,
VM memory overhead, and retained disk. An adoptable default-profile warm clone
can supply one slot without a new CPU, memory, or VMM disk commitment.
An idle warm clone that the runtime can evict can also make space for a
new default-profile VM, including after its template changes. The slot
estimate credits measured resident anonymous memory from evictable clones. Headroom in CPU, memory, and disk continues to
charge live warm clones until eviction. Hosted disk quota still applies to
the new reservation. During a hosted drain or teardown fence, slot headroom
is zero while the capacity totals remain measured.

With `?image=1` the `HostedCapacity` response also has `image`, the state of the
sandbox image. After a start, a server reads that image once before it takes
new sandboxes.

| `image` | Meaning |
|---|---|
| `checking` | New sandboxes have to wait. Slot headroom is zero. |
| `ready` | The image is good. |
| `failed` | A required launch file is missing, damaged or unreadable, so no new sandbox can start. Files are looked up on each poll. A replacement managed image is checked again. Verification of the same failed file is retried after five minutes. |
| `timed_out` | The check has run for five minutes, so the disk may hang. No new sandbox can start until it ends. |

Sandboxes that are already on the server are not affected. The field is missing
when the node does not know the state. It describes the image of the same profile
as the slots.

For a missing or unusable launch file, the opted-in response is HTTP 200 with `image: "failed"`,
measured CPU, memory and disk totals, and zero slots and headroom. Restoring
the image lets a later poll report readiness and available capacity without a
restart. Where `power=1` is supported and requested, the response still reports
the power counts of existing sandboxes.

Measurements reflect a point in time. Admission can change while a request
is in flight, and idle pool eviction can free additional capacity. The
endpoint returns 503 when capacity is unavailable. If multiple profiles are
enrolled without a profile named `default`, the error names the missing
enrollment. Runtime builds from before this endpoint return 404.

Use 200 with a typed outcome for processed requests, including a definitive refusal. Use HostedError for malformed requests (400), denied caller credentials (403), hidden get targets (404), conflicts outside the outcome envelope (409), uninstalled create images (422), or unavailable management state (503). A transport failure or untyped error after dispatch is ambiguous. The runtime exposes only hosted-owned, visible sandboxes through these routes. An account or host mismatch, a local sandbox or a sandbox marked `ppr.ignore` is hidden. Recheck protection in the same local mutation boundary.

The hosted credentials authorize only their hosted management routes. Keep v0
standalone behavior on standalone targets. Hosted guest access always uses the
scoped data listener, even when a caller can reach v0. Allow legacy Pilot get
and human-approved delete only after resolving the target to the enrolled
account and its current hosted generation. A hosted ID is never reassigned
within an enrollment, including after deletion or restart.

### Create and retries

The installed profile selected by `profile_id` and `profile_revision` supplies
the vCPU count. Set `resources.vcpu` to 1 or an even integer from 2 through 32
when installing a profile. A create payload containing a vCPU override or a
request to create from a previously registered profile with an invalid count
returns HTTP 400 `invalid_request` before reserving resources. A valid count
is still subject to the profile and host capacity limits. If the selected
profile requires an image that is not installed, the first create returns HTTP
422 `image_not_installed` with the profile and image names. The runtime releases
the reservation and records a `profile_unavailable` rejection. Replays and
status lookups return that rejection. Use a new attempt key after installing
the image. Pilot reports non-retryable `invalid_params` without the names, which
are available in the runtime error response and server log.

While the sandbox image on the server is damaged, or its check does not finish, a
create starts nothing. It answers HTTP 200 with the terminal state `failed`, the
reason `readiness_failed` and `released_at`. Use a new attempt key after the repair.

The account, host and attempt key identify one local create. Operation ID and the normalized create content are immutable for that key. Exclude the dispatch budget from the request fingerprint. Serialize admission against the local runtime's durable store. Apply the selected immutable profile revision, metadata, lease and optional continuation grant in the same durable lifecycle. Return ready only when the guest and enrolled data listener are ready. Convert the remaining dispatch budget to a local monotonic deadline bounded by deadline_ms. Once dispatch has happened, losing the caller or crossing its deadline does not establish the outcome.

- **pending** means the runtime has a live attempt. Hold the account reservation.
- **ready** identifies the committed sandbox generation. Replays return that identity without creating another sandbox. Use get to confirm current state before issuing credentials.
- **rejected** is a refusal of this request before admission. Only a capacity refusal or other definitive no-admission outcome eligible under scheduler policy permits trying another host. Before returning any refusal usable for cross-host retry, durably record the terminal result under the original attempt and fence late dispatches of that attempt. An idempotency conflict says nothing about the original attempt.
- **failed** is terminal and durable. Emit it only after ruling out a published or runnable sandbox for the attempt. Account quota continues to include any retained resources until verified release.
- **unknown** cannot establish that there was no effect. Missing inventory, journal rotation and network failure can all leave an unknown outcome.
- **fenced_no_effect** is a durable guarantee that the attempt cannot publish or run a sandbox, including after restart and after a late retry. Emit it only after coordinating with all in-flight admission and publication for that key. Status lookup is read-only by default. After the original dispatch budget expires, reconciliation may set `fence_if_missing: true` on the original host. This atomically stores a no-effect fence if the key is absent and preserves any existing outcome. Keep the fence while any retry of the original attempt is possible.
- **failed** with `released_at` is a durable receipt for an admitted attempt whose backend cleanup completed. The runtime commits the terminal attempt and removes its resource reservation in the same transaction. Status and retries return the recorded receipt. A legacy failure without `released_at` carries no release evidence for the caller.

The local keyed replay window applies within one runtime store. Past that window
inspect or fence the attempt before redispatch. Hosted retries to the same host
retain the attempt key, original deadline and request content. Dispatch can only
reduce remaining budget. Commit an admission or fence before reporting a terminal
result, preserve the refusal or fence for as long as any late dispatch can be
accepted, and reject initial admission at or after the original deadline. A
different host receives a distinct key only after definitive rejection or
explicit fencing. A customer-signed request also requires a new customer
authorization for that specific host.

### Lease and mutations

The profile supplies default_seconds and maximum_seconds. Require a positive default no greater than the maximum. Omission of timeout_seconds selects the configured default. Reject requests outside the local policy. Start the lease on readiness and anchor maximum_expires_at there. Lease deadlines use UTC and no token clock leeway. At expiry, stop execution, disable direct access and close sessions. Retain the disk until an authorized explicit delete. An expired lease cannot be extended.

Replace metadata and update an absolute expiry atomically under expected_revision.
An updated expiry must be later than the current runtime time and at or before
the immutable maximum_expires_at. Store the mutation ID and its outcome under
the enrolled account, host, sandbox and generation. A same-content replay
returns that outcome before testing the current revision or lease, after the
visibility and protection checks. A different mutation using that ID is a
conflict. Increment the resource revision for lease and lifecycle changes.
Drain rejects new placements and preserves access and lifecycle control for
existing guests.

For direct deletion Pilot verifies an exact-target ES256 JWS with type
pp-customer-delete+jwt and DeleteAuthorizationClaims. Check the pinned ingress
issuer and exact audience paperplanes.pilot.customer-delete.v1. Allow up to five
seconds of future iat skew, require iat < exp and exp - iat <= 30 seconds, and
reject at exp. Pilot durably consumes the signed UUID jti before forwarding
Delete via the scoped local credential. The proof identifies the authorizing key
and the original operation key separately. Authorize against the enrolled
account, host and generation. Deduplicate by account, host
and operation ID and bind the receipt to the complete target and originating key
ID. Reject conflicting replays. Unknown and protected targets return not_found.
Delegated deletes use the existing human-approved path.

## Signed envelopes

Pin ES256 for every JWS in this contract, including DPoP. Accept compact JWS with
exactly three segments, the expected protected typ and a valid signature from a
P-256 public key. Reject duplicate JSON members, unexpected protected header
parameters and algorithm or curve mismatches before accepting claims.
For kid-based envelopes, resolve kid only in the locally configured trust bundle
for the verified enrollment account and the expected credential purpose. Use the
local account and route or authenticated enrollment to choose the trust context.
Never choose a key source from token claims or header URLs. Use separate keys for
bootstrap, local sessions, signer-set roots, customer intents and customer
delete. DPoP uses its embedded public JWK only after validating it and matching
its thumbprint to the expected binding. See [RFC 8725](https://www.rfc-editor.org/rfc/rfc8725).

## Direct data authentication

An explicitly enabled, customer-controlled HTTPS origin serves /data/v1/sandboxes/{id}. The hosted API, gateway and Pilot exchange lifecycle metadata only. Requests for exec, files, previews and PTYs carry Authorization: DPoP plus a DPoP header. The runtime selects the operation by method and route. Exec is full guest control. Files use files:read for GET and files:write for PUT. Preview creation uses ports. PTY allocation and WebSocket upgrade use pty. The access check also applies to streamed exec, binary transfers and preview sessions. Reauthorize locally for long-lived sessions and close them at session expiry, lease expiry or revocation.

- Hosted bootstrap uses BootstrapHeader and TokenClaims. The runtime-local
  credential uses SessionHeader and a separately trusted local issuer and key.
  Require the exact configured issuer and audience paperplanes.runtime.data.v1.
  NumericDates use Unix seconds. Require iat <= nbf < exp and cap exp at
  min(iat + 300 seconds, local lease deadline). Allow at most 30 seconds of
  future iat/nbf skew. Require an unexpired token when accepting a request
  and dispatching guest work. An exec that has been dispatched can finish
  after token expiry. The lease and revocations still apply. File operations
  remain subject to token expiry through completion.
  Match account, host, sandbox, generation, grant and cnf.jkt to live local
  state. Require operations to be a subset of the grant and the selected route
  to be allowed by both the credential and current local policy. Protection,
  termination and revocation take precedence over the credential.
- Verify the [RFC 9449 proof](https://www.rfc-editor.org/rfc/rfc9449) using
  DpopHeader and DpopClaims. Match the actual method and the enrolled HTTPS
  origin plus the validated request path, omitting query and fragment from htu.
  Use forwarding metadata only from an explicitly trusted customer proxy.
  Require ath to equal the base64url SHA-256 of the presented compact token.
  Match the [RFC 7638 thumbprint](https://www.rfc-editor.org/rfc/rfc7638) against
  cnf.jkt and the immutable local binding. Require now - 60 <= iat <= now + 30.
  Atomically insert (account, host, jkt, proof jti) before acting. All verifier
  processes serving that origin share replay state and retain entries through
  iat + 60, including over restart, or refuse proof-based access until that
  window has elapsed. If a nonce challenge is outstanding for the binding and
  route, require the correct unexpired nonce. A challenge uses DPoP-Nonce and
  use_dpop_nonce. Never log tokens, proofs or guest payloads.
- POST /session-challenges takes SessionChallengeRequest and returns
  SessionChallenge for the selected sandbox and grant. Generate an unpredictable
  single-use nonce with a lifetime of at most 60 seconds. Bind it to the account,
  host, sandbox generation, grant, key thumbprint and /sessions route. POST
  /sessions takes SessionRequest and a fresh DPoP proof with that nonce and
  without ath. It needs no bootstrap token. Atomically consume the nonce and
  check the live grant and lease before issuing Credential with Cache-Control:
  no-store. Persist the grant with the surviving generation. Renewal issues
  only operations in the original grant and current policy and ends at local
  revoke, termination or lease expiry. Only independent customer administration
  can replace the client key.
- Pick BindingTier from local enrollment policy. Customer-signed admission is
  specified below. Hosted requests cannot change the binding, enrollment origin,
  profile contents, trust pins or tier of an existing sandbox.

### Customer-signed binding

For customer_signed, verify the intent against the independently pinned customer
key and issuer with typ pp-customer-intent+jwt and exact audience
paperplanes.runtime.create.v1. Require iat < exp, exp - iat <= 300 seconds,
iat <= now + 30 and now < exp for new admission. The customer chooses one host
from its independently authenticated enrollment manifest. Match the signed
account, host, profile ID and revision, metadata, optional timeout, operation
set and client thumbprint against the incoming create. Compare metadata as a
map, and preserve omission of timeout so the signed profile revision supplies
the default. No hosted field can override those choices.

Use a fresh random 128-bit create_nonce encoded as 22 unpadded base64url
characters. On admission, atomically consume (account_id, host_id, create_nonce)
alongside the original operation ID, attempt key and request fingerprint in the
host's durable store. Retain the binding through intent expiry and preserve
keyed outcomes according to the create replay rules. Only an exact same-attempt
lookup or replay can return the existing outcome, including after intent expiry.
A second admission using the nonce fails. Reserve any one host identity for one
authoritative admission store. Preserve the nonce journal across restart. If
the journal is lost or rolled back, disable admission for that identity and
have a customer operator re-enroll with a fresh host ID.

Other hosts reject the signed host mismatch before admission, even when they
trust the same customer key. This needs no customer-run coordination service.
Failover requires definite no-effect evidence plus a fresh customer signature
and nonce for the replacement host. Never translate an existing intent into a
new host request.

Auth failures use DataError. Use 400 for invalid_request, 401 for invalid token/proof or nonce challenge, 403 for insufficient scope or revoked grant, 404 for hidden targets, 410 for lease_expired and 503 for result_unavailable. These wire definitions do not promise replay of guest mutations after a lost reply.

Guest work allows up to four active operations per sandbox by default with guest
protocol 5 or later. Older guests and guests without protocol metadata allow
one active or pending operation per sandbox. When a sandbox reaches its combined
active and pending limit, additional requests return 409 `guest_busy`. Await a file write before starting a command
that depends on it. Shared backpressure returns
429 `guest_queue_full` or 503 `guest_queue_timeout` with `Retry-After` in seconds.
These two errors occur before dispatch, and a client can retry with a fresh
DPoP proof. The TypeScript and Python SDKs honor `Retry-After` for up to three
retries within the request deadline. A 503 `result_unavailable` leaves the
operation outcome unknown.

## Signers, revocation and usage

Signer sets are compact ES256 JWS documents with typ pp-signers+jwt, a kid for the
independently pinned account root, and SignerSetClaims. Verify the signed account
and root against enrollment. The set updates only that account's delegated
bootstrap signers. Require unique kids and a strictly increasing durable version
for changes. Preserve revoked key identities and never allow a kid to be reused
for a different key. An exact replay keeps its original acknowledgment. Activate
a new signer after durable acknowledgment and allow planned overlap up to the
maximum bootstrap lifetime, subject to immediate revocation. Only local operator
authorization can replace the root, customer keys or delete-authorizer trust.
The host validates offline.

Resolve subject_id as the grant ID, account key ID, signing kid, client JWK thumbprint, or trust root ID, according to kind. A binding subject uses the full 43-character base64url thumbprint and can start with a hyphen or underscore. Scope the lookup to the authenticated account and host. Deliver strictly increasing, contiguous per-account/per-host revocation sequences. Reject gaps and conflicting reuse of a sequence. Acknowledge an exact replay without reapplying it. Apply each revocation durably, deny affected grants and sessions, and close affected streams and previews before replying. Grant/account-key/binding revocation blocks renewal. Signer revocation invalidates that hosted signer. A trust-root revocation invalidates signers and continuation grants associated with the root. Keep local operator revocation usable during a partition. An undelivered hosted revoke cannot change a partitioned host until reconnection, so catch up before admitting hosted creates.

Store revocations even when the subject is absent and apply them before
registering a grant or activating signers. After persistence, a replay
acknowledgment still waits for all affected sessions to be closed. While
disconnected, an otherwise valid local grant can renew until its lease ends.
The maximum credential TTL bounds each credential, and the local lease bounds
renewal. Local revocation remains authoritative throughout.

UsageEvent records durable lifecycle facts per host incarnation and sequence. Capture resource quantities after the event. An expired sandbox releases active slots, CPU and memory while disk stays allocated until deletion. The event carries no credential, preview URL or guest data.

## Validation

Run python contracts/runtime-api/hosted-v1/validate.py with jsonschema 4.26.0,
node --test contracts/runtime-api/hosted-v1/auth.test.cjs, and cargo test -p pp-api --locked.
The samples contain signed, synthetic examples and public keys for offline verification.
