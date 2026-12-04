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
| POST /hosted/v1/revocations | RevokeAccess | RevocationApplied |
| PUT /hosted/v1/signer-set | InstallSignerSet | SignerSetApplied |

Use 200 with a typed outcome for processed requests, including a definitive refusal. Use HostedError for malformed requests (400), denied caller credentials (403), hidden get targets (404), conflicts outside the outcome envelope (409), or unavailable management state (503). A transport failure or untyped error after dispatch is ambiguous. The runtime exposes only hosted-owned, visible sandboxes through these routes. An account or host mismatch, a local sandbox or a sandbox marked `ppr.ignore` is hidden. Recheck protection in the same local mutation boundary.

### Create and retries

The account, host and attempt key identify one local create. Operation ID and the normalized create content are immutable for that key. Exclude the dispatch budget from the request fingerprint. Serialize admission against the local runtime's durable store. Apply the selected immutable profile revision, metadata, lease and optional continuation grant in the same durable lifecycle. Return ready only when the guest and enrolled data listener are ready. Convert the remaining dispatch budget to a local monotonic deadline bounded by deadline_ms. Once dispatch has happened, losing the caller or crossing its deadline does not establish the outcome.

- **pending** means the runtime has a live attempt. Hold the account reservation.
- **ready** identifies the committed sandbox generation. Replays return that identity without creating another sandbox. Use get to confirm current state before issuing credentials.
- **rejected** is a definitive refusal of this request before admission. Only a capacity refusal or other definitive no-admission outcome eligible under scheduler policy permits trying another host. An idempotency conflict says nothing about the original attempt.
- **failed** is terminal and durable. Emit it only after ruling out a published or runnable sandbox for the attempt. Account quota continues to include any retained resources until verified release.
- **unknown** cannot establish that there was no effect. Missing inventory, journal rotation and network failure can all leave an unknown outcome.
- **fenced_no_effect** is a durable guarantee that the attempt cannot publish or run a sandbox, including after restart and after a late retry. Emit it only after coordinating with all in-flight admission and publication for that key. A status lookup is read-only and never creates a fence from a miss. Keep the fence while any retry of the original attempt is possible.

The local keyed replay window applies within one runtime store. Past that window inspect or fence the attempt before redispatch. Hosted retries to the same host retain the attempt key and request content. A different host receives a distinct key only after definitive rejection or explicit fencing.

### Lease and mutations

The profile supplies default_seconds and maximum_seconds. Require a positive default no greater than the maximum. Omission of timeout_seconds selects the configured default. Reject requests outside the local policy. Start the lease on readiness and anchor maximum_expires_at there. Lease deadlines use UTC and no token clock leeway. At expiry, stop execution, disable direct access and close sessions. Retain the disk until an authorized explicit delete. An expired lease cannot be extended.

Replace metadata and update an absolute expiry atomically under expected_revision. Store the mutation ID and its outcome. A same-content replay returns that outcome before testing the current revision. A different mutation using that ID is a conflict. Increment the resource revision for lease and lifecycle changes. Drain rejects new placements and preserves access and lifecycle control for existing guests.

For direct deletion Pilot verifies a short-lived, exact-target ES256 JWS with type pp-customer-delete+jwt, pinned purpose-specific key selected by kid, and DeleteAuthorizationClaims. It forwards Delete only via its scoped local credential. Authorize against the enrolled account, host and generation. Deduplicate on the operation ID and retain a verified absence receipt. Unknown and protected targets return not_found. Delegated deletes use the existing human-approved path.

## Direct data authentication

An explicitly enabled, customer-controlled HTTPS origin serves /data/v1/sandboxes/{id}. The hosted API, gateway and Pilot exchange lifecycle metadata only. Requests for exec, files, previews and PTYs carry Authorization: DPoP plus a DPoP header. The runtime selects the operation by method and route. Exec is full guest control. Files use files:read for GET and files:write for PUT. Preview creation uses ports. PTY allocation and WebSocket upgrade use pty. The access check also applies to streamed exec, binary transfers and preview sessions. Reauthorize locally for long-lived sessions and close them at session expiry, lease expiry or revocation.

- Hosted bootstrap uses BootstrapHeader and TokenClaims. The runtime-local credential uses SessionHeader and the same claims with a separately trusted issuer and key. NumericDates use Unix seconds. Require iat <= nbf < exp and cap expiry at min(iat + 300 seconds, local lease deadline). Allow at most 30 seconds of timestamp skew with a hard lease cutoff. Verify the exact issuer, audience, account, host, sandbox, generation, grant and current local operation policy. Never infer the trust source from a token-supplied URL.
- Verify the [RFC 9449 proof](https://www.rfc-editor.org/rfc/rfc9449) using DpopHeader and DpopClaims. Use the canonical public origin and method, with query and fragment omitted from htu. Require ath for access-token use, equal to the base64url SHA-256 of the presented compact token. Match the [RFC 7638 thumbprint](https://www.rfc-editor.org/rfc/rfc7638) against cnf.jkt and the immutable local binding. Enforce a bounded freshness window and reject reused proof identifiers for that key. A nonce challenge uses DPoP-Nonce and use_dpop_nonce. Never log tokens, proofs or guest payloads.
- POST /session-challenges takes SessionChallengeRequest and returns SessionChallenge for the selected sandbox and grant. Bind its short-lived, single-use nonce to the grant and route. POST /sessions takes SessionRequest and a fresh DPoP proof with that nonce and without ath. It needs no bootstrap token. Consume the nonce atomically on success and return Credential with Cache-Control: no-store. The local grant persists with a surviving generation across process restarts. Renewal can only reduce operations and ends at local revoke, termination or lease expiry. Changing the client key requires independent customer administration.
- Pick BindingTier from local enrollment policy. For customer_signed, verify customer_intent using the independently pinned customer key and a compact ES256 JWS with typ pp-customer-intent+jwt and kid. Match CustomerIntentClaims against the account, profile, operations and client thumbprint. Bind the nonce to the logical operation on durable admission and reject reuse by another logical create. A retry of the same admitted attempt returns its stored outcome. Hosts in this tier accept new data-bound creates only when the customer authorization can establish freshness and prevent reuse across all eligible hosts, including failover. The key and root remain customer controlled.

Auth failures use DataError. Use 400 for invalid_request, 401 for invalid token/proof or nonce challenge, 403 for insufficient scope or revoked grant, 404 for hidden targets, 410 for lease_expired and 503 for result_unavailable. These wire definitions do not promise replay of guest mutations after a lost reply.

## Signers, revocation and usage

Signer sets are compact ES256 JWS documents with typ pp-signers+jwt, a kid for the independently pinned root, and SignerSetClaims. Require a strictly increasing version for changes. An exact replay keeps its original acknowledgment. Activate a new signer after durable acknowledgment and allow planned overlap up to the maximum bootstrap lifetime. Trust root replacement needs local operator authorization. The host validates offline.

Resolve subject_id as the grant ID, account key ID, signing kid, client JWK thumbprint, or trust root ID, according to kind. Scope the lookup to the authenticated account and host. Deliver strictly increasing, contiguous per-account/per-host revocation sequences. Reject gaps and conflicting reuse of a sequence. Acknowledge an exact replay without reapplying it. Apply each revocation durably, deny affected grants and sessions, and close affected streams and previews before replying. Grant/account-key/binding revocation blocks renewal. Signer revocation invalidates that hosted signer. A trust-root revocation invalidates signers and continuation grants associated with the root. Keep local operator revocation usable during a partition. An undelivered hosted revoke cannot change a partitioned host until reconnection, so catch up before admitting hosted creates.

UsageEvent records durable lifecycle facts per host incarnation and sequence. Capture resource quantities after the event. An expired sandbox releases active slots, CPU and memory while disk stays allocated until deletion. The event carries no credential, preview URL or guest data.

## Validation

Run python contracts/runtime-api/hosted-v1/validate.py with jsonschema 4.26.0,
node --test contracts/runtime-api/hosted-v1/auth.test.cjs, and cargo test -p pp-api --locked.
The samples contain signed, synthetic examples and public keys for offline verification.
