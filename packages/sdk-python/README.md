# Paperplanes Python SDK

## Installation

The SDK requires Python 3.10 or later. The first PyPI release is pending.
Install from the repository root for now.

```sh
python -m pip install ./packages/sdk-python
```

## Quickstart

Set `PAPERPLANES_API_KEY`, set `PAPERPLANES_PROFILE` to an installed profile, and
pin the HTTPS runtime origin verified from enrollment with
`PAPERPLANES_RUNTIME_ORIGIN`. Use a key with create, read, update and data
access scopes. Set `PAPERPLANES_DELETE_KEY` if cleanup requires a separate key.
Use work and delete keys from the same account. Environment keys apply to
the control endpoint selected by `PAPERPLANES_BASE_URL` or the default hosted
endpoint. To use a different endpoint, pass its `base_url`, `api_key`, and an
optional `delete_key` explicitly.

```python
from paperplanes import Sandbox

with Sandbox.create() as sandbox:
    result = sandbox.run("printf", ["hello"])
    print(result["stdout"])
```

You can also pass `profile_id` directly to `Sandbox.create()`. Set
`PAPERPLANES_BASE_URL` to your control URL, including `/v1`, for a self-hosted
install. For a private runtime CA, set `PAPERPLANES_RUNTIME_CA_FILE` to the PEM
bundle or pass a mapping of enrolled origins to CA paths in `runtime_origins`.
If the control endpoint uses a private CA, pass its PEM bundle as
`control_ca_file` to `Sandbox.create()` or `Sandbox.connect()`. Both the work
and delete clients use that bundle for control requests.

To choose an enrolled host, pass a `Placement` dictionary with any combination
of `region`, `zone`, and `host_labels`. The host must match every supplied filter.

```python
from paperplanes import Placement, Sandbox

placement: Placement = {"region": "us-east-2", "zone": "us-east-2a", "host_labels": {"pool": "build"}}
with Sandbox.create("agent", placement=placement) as sandbox:
    print(sandbox.id)
```

`run` accepts `cwd`, `env`, and `timeout_ms`. Guest failures return an
`exit_code` alongside `stdout` and `stderr`. Use `read_file` and `write_file`
with bytes, and `extend(seconds)` to add time to the current lease.

`sleep()` saves the sandbox's memory to the server's disk and frees its CPU and
memory. The sandbox keeps its ID, and its lease keeps running. The next command
or file transfer wakes it, or call `wake()` ahead of time. Both are safe to
repeat. `sleep()` fails with `sandbox_in_use` while a command or other work is
running, and with `sleep_unavailable` if sleep is off for the sandbox. If
`wake()` returns `started_from_disk` as true, this call started the sandbox from
disk: the files are there but the programs that were running before are gone. It
is false if the sandbox was already awake. Both need `exec` access and a server on
0.1.0-alpha.28 or later.

Creation and key-based reconnect request `exec`, `files:read`, and
`files:write` by default. Pass a narrower `operations` list, such as
`operations=["exec"]`, when your workload needs fewer permissions. A saved
binding retains its existing grant.

Use `sandbox.get_binding()` to obtain the runtime binding.
`Sandbox.connect(sandbox_id, binding=binding)` resumes it against the pinned
runtime. `Sandbox.connect(sandbox_id, key=original_key)` exchanges access using
the original DPoP key and requires `sandboxes:connect` plus the requested data
scopes. Keep bindings and private keys in protected storage for cross-process
use.

`close()` closes the local handle and `kill()` deletes the sandbox. On context
exit, a created sandbox is deleted automatically and a connected sandbox stays
running.
If deletion fails after a successful context body, the delete error includes
the sandbox ID. If the body already raised, its exception propagates and the
SDK logs the deletion failure with the sandbox ID.

## Low-level client

Use a Paperplanes account key with create, read, update, and the requested
data scopes. Pin the HTTPS origin from your enrollment. For a private runtime,
run the client from a network that reaches it and pass the customer CA bundle
as the origin's value. Use `None` for the operating system's trust store.

```python
import os
from datetime import datetime, timedelta

from paperplanes import PaperplanesClient

client = PaperplanesClient(
    api_key=os.environ["PAPERPLANES_API_KEY"],
    runtime_origins={"https://sandboxes.example.com": None},
)
cleanup = PaperplanesClient(api_key=os.environ["PAPERPLANES_DELETE_KEY"])
created = client.create_sandbox({
    "profile_id": "agent",
    "timeout_seconds": 60,
    "placement": {"host_labels": {"pool": "build"}},
    "access": {"operations": ["exec", "files:read", "files:write"]},
})

try:
    runtime = created.runtime
    assert runtime is not None
    result = runtime.exec(["/bin/sh", "-c", "printf hello"], timeout_ms=5000)
    assert result["exit_code"] == 0
    runtime.upload_file("/tmp/hello.txt", b"hello")
    assert runtime.download_file("/tmp/hello.txt") == b"hello"

    expiry = datetime.fromisoformat(created.sandbox["expires_at"].replace("Z", "+00:00"))
    later = (expiry + timedelta(seconds=30)).isoformat().replace("+00:00", "Z")
    created_version = client.patch_sandbox(created.sandbox["id"], {"expires_at": later}, etag=created.etag)
finally:
    # Explicit customer cleanup with a delete-scoped account key.
    cleanup.delete_sandbox(created.sandbox["id"])
```

Commands return buffered standard output, standard error and the guest exit
code. The guest command timeout is in milliseconds and is capped at five
minutes. File transfers take absolute guest paths and bytes up to 1 MiB. Hosted
port previews are report-only in the migration contract.

Choose the sandbox's vCPU count by passing `profile_id` to create. The SDK
rejects per-request CPU or resource overrides. The installed profile supplies
1 vCPU or an even count from 2 through 32, subject to the host's capacity.

If `create_sandbox` raises `CreateRecoveryError`, keep its `handle` and use
`resume_create(handle)` on the same account and control endpoint within the
24-hour replay window. The handle retains the original placement filters.
Keep the handle and DPoP key in a credential store if
you need recovery across processes. An ambiguous outcome may already have
created a sandbox. Check the existing operation or sandbox before starting a
new logical create. `PaperplanesError.code` and `.status` provide bounded
diagnostics. On `revision_mismatch`, read the current lease and strong ETag
before deciding whether to retry the change.

Placement failures report `no_eligible_host` when no host matches or
`capacity_exhausted` when the matching hosts have no room. `get_sandbox` and
`list_sandboxes` expose the region reported by the API.

If a create response or lifecycle operation confirms the sandbox ID before
recovery fails, `CreateRecoveryError.resource_id` contains that ID. Catch the
error around the entire `with Sandbox.create(...)` statement. If you want to
discard the confirmed sandbox, pass the ID to `PaperplanesClient.delete_sandbox`
with a delete-scoped key for the same account and control endpoint. Keep the
handle if you intend to resume the create.

The SDK retries a create POST once after a connection failure before response
headers, reusing its idempotency key, body and signer. An interrupted response
body raises `transport_error` with the HTTP status in `CreateRecoveryError`.

While an operation is pending, polling honors numeric `Retry-After` seconds
with the TypeScript SDK's 2,147,483,647 ms timer cap. A missing or invalid value
waits one second. A wait that would reach the operation deadline raises
`deadline_exceeded`. If a create poll receives HTTP 429, both
`PaperplanesClient.create_sandbox()` and `Sandbox.create()` return the error
to the caller with the recovery handle, `operation_id`, and
`retry_after_ms` when the server supplied a valid delay. Resume the existing
create with its handle after the delay.

### Reconnecting after a sandbox moves

Runtime handles from create and `exchange_access()` keep their DPoP key and
requested operations. A connection failure, HTTP 404 or 410, or `sandbox_moved`
prompts a lookup through the existing access-token endpoint. Concurrent calls
on the same handle share the lookup. Each operation makes at most one placement
refresh and accepts a changed origin or grant only at a higher generation.
Configure each customer-verified destination as an exact HTTPS origin in
`runtime_origins`. Listing
`https://host` also allows `https://extra.host`, the address of an extra server
that runs at busy times. A rejected destination is reported in
`PaperplanesError.runtime_origin`.

A file read can resume on the new placement. A command or file write can
resume if it had yet to be sent or if the runtime explicitly rejected it with
`410 sandbox_moved` before dispatch. If the request may have run and its result
was lost, the SDK raises `OutcomeUnknownError`. Its code is
`transport_error` for transport failures and `outcome_unknown` otherwise. Check
the sandbox before retrying the operation. A file or sandbox that is
still missing continues to return `not_found`.
A file read that returns 404 or `410 lease_expired` waits up to two seconds
for a placement lookup. After a lookup fails or confirms the same placement,
those file reads skip lookups for 30 seconds. Commands, renewals, connection
failures and explicit move responses bypass that quiet period. Other
reconnect attempts wait up to ten seconds from the failure. If the lookup
itself fails, the original runtime error carries the lookup error in `reconnect_error`. A rejected placement is reported
separately. If a write may have reached the old runtime, the SDK preserves the
unknown outcome and attaches the rejected placement error. Each direct runtime
connection attempt has a 10-second setup limit that includes TLS negotiation.


### Local credential renewal

The client refreshes direct credentials against the runtime. To continue after
a restart, restore the original `RuntimeBinding` and P-256 key from a credential
store and pass the binding to `client.open_runtime(binding)`. Save the placement
generation when present. This renews
against the pinned runtime without a control-plane request. Both the original
lease and local revocations apply.

`list_sandboxes` and `list_profiles` return cursor pages. Pass the returned
`next_cursor` as `cursor` until it is `None`. Use `get_operation` to inspect a
lifecycle operation and `exchange_access(sandbox_id, key, operations)` to obtain
runtime access for an existing sandbox.

Response dictionaries can contain additional fields and state values. An
unrecognized lifecycle operation state remains unresolved during polling, up
to the configured deadline. Unknown server error codes use the bounded
`unexpected_response` diagnostic.

See the [migration guide](https://github.com/Lasdw6/Paperplanes/blob/main/docs/migration.md)
and [migration fixture contract](https://github.com/Lasdw6/Paperplanes/blob/main/contracts/sdk-migration/v1/README.md).
The SDK follows the shared [service API compatibility policy](https://github.com/Lasdw6/Paperplanes/blob/main/packages/sdk/COMPATIBILITY.md#service-versions).
`paperplanes.__version__` reports the installed distribution version, or
`0+unknown` when the distribution metadata is unavailable.
