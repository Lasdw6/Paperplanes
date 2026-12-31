# Paperplanes Node SDK

The hosted API manages sandboxes on your enrolled hosts. Guest commands and
files go directly to your runtime over HTTPS.

Install on Node.js 22.19 or newer, or on Bun 1.3 or newer. Under Bun the SDK opens a new
connection for each request, because Bun can reuse a connection whose certificate was not checked.
The `ca` option needs Node.js, because Bun would also trust public certificate authorities.
Bun also trusts `NODE_EXTRA_CA_CERTS` and sends requests through `HTTPS_PROXY` when they are set.

```sh
npm install @paperplanes/sdk@0.3.1
```

## Quickstart

Set `PAPERPLANES_API_KEY` to an account key, `PAPERPLANES_PROFILE` to an enrolled
profile, and `PAPERPLANES_RUNTIME_ORIGIN` to the HTTPS origin verified from your
enrollment. For a private CA, set `PAPERPLANES_RUNTIME_CA_FILE` to its PEM file.
Set `PAPERPLANES_DELETE_KEY` for cleanup when the delete scope is on a separate key.

```ts
import { Sandbox } from '@paperplanes/sdk';

const sandbox = await Sandbox.create();
try {
  const result = await sandbox.run('printf', ['hello\n']);
  console.log(result.stdout, result.exit_code);
} finally {
  try {
    await sandbox.kill();
  } finally {
    await sandbox.close();
  }
}
```

The convenience layer provides `run`, `readFile`, `writeFile`, `extend` (seconds),
`sleep`, `wake`, `kill`, and `close`. A non-zero guest exit is part of the exec result.
Use `Sandbox.connect(id, { binding })` with the original runtime binding, or
`Sandbox.connect(id, { key })` with the original DPoP key and a control key
with connect and the requested data scopes. Use `getBinding()` to obtain
the binding. Keep the original private key in protected storage when reconnecting
from a different process.

### Sleep and wake

`sleep()` saves the sandbox's memory to the server's disk and frees its CPU and
memory. The sandbox keeps its ID, and its lease keeps running. The next command
or file transfer wakes it. Call `wake()` to do that ahead of time.

Both are safe to repeat. `sleep()` fails with `sandbox_in_use` while a command or
other work is running, and with `sleep_unavailable` if sleep is off for the
sandbox. If `wake()` returns `started_from_disk: true`, this call started the
sandbox from disk: the files are there but the programs that were running before
are gone. It is false if the sandbox was already awake. Both need `exec` access and a
server on 0.1.0-alpha.28 or later.

## Command line

Install globally with `npm install -g @paperplanes/sdk@0.3.1`, or run `npm exec -- ppr`
from a project with the SDK installed.

```sh
ppr login
ppr pin https://sandboxes.example.com
ppr profiles
ppr create --profile agent --lease 1m --region us-east-2 --zone us-east-2a --label pool=build
ppr list
ppr exec SANDBOX_ID -- printf 'hello\n'
ppr cp ./example.txt SANDBOX_ID:/tmp/example.txt
ppr cp SANDBOX_ID:/tmp/example.txt ./copy.txt
ppr extend SANDBOX_ID 30s
ppr sleep SANDBOX_ID
ppr wake SANDBOX_ID
ppr rm SANDBOX_ID
ppr run --profile agent --label pool=build -- printf 'hello\n'
```

- Feed a key to `ppr login --key-stdin` for automation. For a separate delete
  key, use `ppr login --delete` with the same input methods. `PAPERPLANES_API_KEY`
  and `PAPERPLANES_DELETE_KEY` override saved keys. `PAPERPLANES_BASE_URL`
  overrides the configured control endpoint. Supply credentials explicitly for
  the new endpoint. Saved credentials are scoped to the login endpoint and account.
  `whoami` displays sources and
  pins without printing credentials. `logout` removes stored API keys. Local
  bindings remain available when you log back into the same account and endpoint.
- Verify the exact runtime origin against enrollment. Use
  `ppr pin ORIGIN --ca /path/to/ca.pem` for a private CA. An explicit `--replace`
  is required to change a saved CA. An unfamiliar origin requires interactive
  confirmation or an explicit pin for a non-interactive run.
  `PAPERPLANES_RUNTIME_ORIGIN` supplies a system-CA pin for automation.
- `ppr create` keeps its idempotency key and DPoP key in memory while it
  reconciles an uncertain response. If the outcome remains unknown, a sandbox
  may exist until its lease expires. Use `ppr list` and `ppr rm ID` to find
  and remove it. After a successful create, the CLI saves the private runtime
  binding needed for `exec` and `cp`. Confirmed removal clears that binding.
- `create` and `run` accept `--region`, `--zone`, and repeatable `--label KEY=VALUE`
  filters. The enrolled host must match every supplied filter. Use up to 32
  distinct labels with values up to 256 characters. `get` and `list` show the
  region reported by the API. A placement request can fail with
  `no_eligible_host` when no host matches, or `capacity_exhausted` when the
  matching hosts have no room.
- `run` requests exec access and keeps its key in memory. It attempts removal
  on completion, guest failure, or Ctrl-C as soon as it knows the sandbox ID.
  A newly reported runtime origin must already be pinned for `run` to execute.
  Use `--keep` to keep the sandbox and save its runtime binding. A hard kill
  such as SIGKILL or power loss can leave the sandbox until the lease expires
  or you remove it with `ppr rm ID`. Use `--lease` to set a shorter lease.
- `exec` and `run` pass guest argv through. With `--cwd` or `--env` they use a fixed
  `/bin/sh` wrapper, plus `env` when setting variables. Environment values are
  visible in the guest process list. Pass a directory starting with a dash as
  `--cwd=-work`. `cp` supports one regular file and a 1 MiB
  maximum. The runtime checks download size and file type before returning bytes.
  `list` and `profiles` take `--limit` and `--cursor` for pagination.

See `ppr help` for the full command list. Every command accepts `--json` before
the command or among its options, before the guest `--` separator. Success emits
one JSON object to stdout. Exec emits `exit_code`, `stdout`, `stderr`, and optional
result fields. Run also includes `sandboxId`. Failures write an object with an
`error` field to stderr. Its fields include `code`, `message`, and available
diagnostics. `run --json` can emit two error objects to stderr when both
execution and deletion fail. Multi-sandbox `rm` can emit one error per ID and
a `deleted` list on stdout. With plain output, `exec` and `run` write guest stdout and stderr to the
corresponding streams.

The CLI exits with 0 on success, 2 for invalid arguments or configuration,
3 for API, filesystem, or cleanup failures, and 130 after Ctrl-C. A completed
exec or run returns the guest's exit code, including when run cleanup fails
after a non-zero guest exit. Guest programs can return the same numeric codes
as the CLI. Use the presence of an exec result or structured stderr error to
distinguish them in JSON mode.

## Quickstart for E2B and Daytona users

In the SDK configuration, switch the base URL to
`https://api.paperplanes.sh/v1` and use a Paperplanes account API key from
[keys.paperplanes.sh](https://keys.paperplanes.sh). Use an enrolled Paperplanes
profile in place of your E2B template or Daytona snapshot. Pin the runtime
origin from your own enrollment configuration. For a private runtime, the
caller also needs network access and can supply its CA via `{ ca: pem }`.

Use a key with `sandboxes:create`, `sandboxes:read`, `sandboxes:update`, and
the requested `data:*` scopes for this example. Use a customer-held key with
`sandboxes:delete` for the explicit cleanup call.

```ts
import { PaperplanesClient } from '@paperplanes/sdk';

const baseUrl = 'https://api.paperplanes.sh/v1';
const client = new PaperplanesClient({
  baseUrl,
  apiKey: process.env.PAPERPLANES_API_KEY!,
  runtimeOrigins: { 'https://sandboxes.example.com': {} },
});

const cleanup = new PaperplanesClient({
  baseUrl,
  apiKey: process.env.PAPERPLANES_DELETE_KEY!,
});

try {
  const { sandbox, runtime, etag } = await client.createSandbox({
    profile_id: 'agent',
    access: { operations: ['exec', 'files:read', 'files:write'] },
  });

  try {
    if (!runtime) throw new Error('Expected direct runtime access');
    console.log(await runtime.exec({ argv: ['/bin/sh', '-c', 'printf hello'] }));
    await runtime.uploadFile('/tmp/hello.txt', Buffer.from('hello'));
    console.log((await runtime.downloadFile('/tmp/hello.txt')).toString('utf8'));

    await client.patchSandbox(sandbox.id, {
      expires_at: new Date(Date.parse(sandbox.expires_at) + 60_000).toISOString(),
    }, { etag });
  } finally {
    // Explicit customer cleanup with a delete-scoped account key.
    await cleanup.deleteSandbox(sandbox.id);
  }
} finally {
  await Promise.all([client.close(), cleanup.close()]);
}
```

`listSandboxes` and `listProfiles` return cursor pages. Pass the returned
`next_cursor` as `cursor` with the same filters until it is null.
`getSandbox` returns the current observation and strong ETag. If the lease
update is confirmed via polling, its result contains the sandbox ID. Read the
sandbox again for the current ETag. If the API returns `revision_mismatch`,
re-read and decide whether to submit the change against the new revision.

## Retries and access during an outage

Choose the sandbox's vCPU count by passing `profile_id` to create. The SDK
rejects per-request CPU or resource overrides. The installed profile supplies
1 vCPU or an even count from 2 through 32, subject to the host's capacity.

The SDK generates one idempotency key per create and retains it with the original
request and DPoP key. If a dispatched create throws a `CreateRecoveryError`, use
`client.resumeCreate(error.handle)` to reconcile that logical create. Provide a
fresh signal if the previous request timed out or was cancelled. Use the same
account-key lineage and control endpoint. The SDK records the account locator
from the account key and allows replay for 24 hours from handle preparation.
When the operation ID is known, the SDK checks that operation before replaying
the create. If the operation confirms a sandbox before a later request fails,
`CreateRecoveryError.resourceId` identifies that sandbox. If the operation reports that capacity was exhausted, an explicit
resume can retry the same request within the original replay window. Treat the
handle and its snapshot as credentials.

An expired handle or one from a different account fails before replay.
Use the original account to look up the known operation with `getOperation()`
or the sandbox with `getSandbox()`. The v1 contract offers lookup by operation
or sandbox ID. It has no replay-only create or lookup by idempotency key, so
the SDK refuses a create replay after the guaranteed window.

The default DPoP signer is non-extractable. For recovery across processes,
generate a signer with `await DpopKey.generate({ extractable: true })` and pass
it to `client.prepareCreate(input, { key })`. Save the handle's `snapshot()`
fields and the key's `await key.exportPkcs8()` in a secret store before calling
`client.resumeCreate(handle)`. If recovery returns a newer handle with an
operation ID, save that snapshot. Restore the binding with
`await DpopKey.fromPkcs8(pem)`, construct a new `CreateHandle` with the saved
fields and key, and resume it from the new process.

### Reconnecting after a sandbox moves

Runtime handles from create and `exchangeAccess()` keep their DPoP key and
requested operations. A connection failure, HTTP 404 or 410, or `sandbox_moved`
prompts a lookup through the existing access-token endpoint. Concurrent calls
on the same handle share the lookup. Each operation makes at most one placement
refresh and accepts a changed origin or grant only at a higher generation.
Configure each customer-verified destination as an exact HTTPS origin in
`runtimeOrigins`. A rejected destination is reported in
`PaperplanesError.options.runtimeOrigin`.

A file read can resume on the new placement. A command or file write can
resume if it had yet to be sent or if the runtime explicitly rejected it with
`410 sandbox_moved` before dispatch. If the request may have run and its result
was lost, the SDK throws `OutcomeUnknownError`. Its code is
`transport_error` for transport failures and `outcome_unknown` otherwise. Check
the sandbox before retrying the operation. A file or sandbox that is
still missing continues to return `not_found`.
A file read that returns 404 or `410 lease_expired` waits up to two seconds
for a placement lookup. After a lookup fails or confirms the same placement,
those file reads skip lookups for 30 seconds. Commands, renewals, connection
failures and explicit move responses bypass that quiet period. Other
reconnect attempts wait up to ten seconds from the failure. If the lookup
itself fails, the original runtime error carries the lookup error in `reconnectError`. A rejected placement is reported
separately. If a write may have reached the old runtime, the SDK preserves the
unknown outcome and attaches the rejected placement error.


### Local credential renewal

The SDK renews direct credentials with the customer runtime as needed. To
reconnect during a control API outage, save the runtime's `getBinding()` fields
alongside the original persisted key. Save the placement generation when
present. After restarting, load the key and use
`client.openRuntime()` with the restored binding. The customer runtime enforces
the existing lease and local revocations throughout. Handles opened with
`openRuntime()` only use the saved runtime binding. `client.exchangeAccess()`
is available when the hosted API is reachable and your key has
`sandboxes:connect` and the requested data scopes.

API failures throw `PaperplanesError` with a stable `code` and available
request ID, HTTP status, retry interval, or operation ID under `options`.
The SDK uses its own messages and limits the fields it copies from API errors.
Keep the create handle and its snapshot out of logs.
Guest exit codes are returned in the exec result. The runtime supports command
timeouts up to five minutes, subject to the lease and credential expiry. File
transfers support up to 1 MiB at absolute guest paths.

## ComputeSDK

Install the adapter's peers on Linux or macOS.

```sh
npm install @paperplanes/sdk@0.3.1 @computesdk/provider@2.1.34 computesdk@4.1.28
```

Keep your ComputeSDK instance calls and change the configured provider,
base URL, and account key. Map existing E2B or Daytona template selectors to
the corresponding enrolled profile. Pass the template selector in
`templateId`.

```ts
import { PaperplanesClient } from '@paperplanes/sdk';
import { paperplanes } from '@paperplanes/sdk/computesdk';

const client = new PaperplanesClient({
  baseUrl: 'https://api.paperplanes.sh/v1',
  apiKey: process.env.PAPERPLANES_API_KEY!,
  runtimeOrigins: { 'https://sandboxes.example.com': {} },
});
const deleteClient = new PaperplanesClient({
  apiKey: process.env.PAPERPLANES_DELETE_KEY!,
});
const compute = paperplanes({
  client,
  deleteClient,
  profileId: 'agent',
  profiles: { 'my-e2b-template': 'agent', 'my-daytona-template': 'agent' },
  region: 'us-east-2',
  zone: 'us-east-2a',
  hostLabels: { pool: 'build' },
});

try {
  const instance = await compute.instances.create({ timeout: 30_000 });
  try {
    console.log(await instance.runCommand('printf hello'));
  } finally {
    await instance.destroy();
  }
} finally {
  await Promise.all([client.close(), deleteClient.close()]);
}
```

`region`, `zone`, and `hostLabels` are optional provider settings. Each supplied
filter must match the enrolled host.

If ComputeSDK create returns a `CreateRecoveryError`, resume the same create with
`compute.instances.create({ paperplanesCreate: error.handle })`. The referenced
handle supplies the original profile, metadata, placement, lease, idempotency key, and DPoP
binding. Cancellation after dispatch can return this recovery error because
the control API may have accepted the request.

ComputeSDK get and list can inspect sandboxes visible to the account key.
Use `client.getSandbox(instance.instanceId)` to read the region reported by the
API. Commands and file access require the original runtime binding. It is
available automatically for sandboxes created with the same client and can
be reopened with `openRuntime` after restart. Port URLs and previews are
unsupported in this release. Directory listings that exceed the runtime's
128 KiB output cap return an incomplete-listing error.

## Compatibility

See the [Node SDK and ppr compatibility policy](COMPATIBILITY.md).

## Development

Run `npm run check` and `npm test` with Node.js, OpenSSL, and the
[Python SDK](../sdk-python/README.md) installed in the Python 3 environment.
The tests exercise the [managed migration fixtures](../../contracts/sdk-migration/v1/README.md).
The unit tests use the [public OpenAPI snapshot](test/fixtures/openapi.json)
and the repository's [runtime conformance fixtures](../../contracts/runtime-api/hosted-v1/conformance.json).
CI also runs `PP_SDK_RUNTIME=/path/to/paperplanes npm run test:integration`
against the runtime's local development driver and a loopback control API.

Set `PP_CLI_LIVE=1` to exercise the CLI against a real Linux node and its guest
assets. The harness accepts `PP_SDK_NODE_SOCKET`, `PP_SDK_NODE_TOKEN_FILE` and
`PP_SDK_PROFILES_DIR` for an isolated local node.


### Wait for room

Pass `{ waitForCapacity: true }` as the second argument to `client.createSandbox`, or
set `waitForCapacity` in `Sandbox.create` options. The setup must allow waiting.
A number sets a shorter wait in milliseconds. The SDK polls the same operation
and reuses the same idempotency key. To cancel an operation that is still
waiting, call `client.cancelCapacityWait(operationId)`. If you stop polling or
exit the process, the wait remains available for recovery until its deadline.


### Named sandboxes

Use `client.createSandbox({ profile_id: 'agent', name: 'daily', ifExists: 'return' })`
or `ppr create --profile agent --name daily --if-exists return`. Names are unique
within an account and workload. Unassigned sandboxes share a separate namespace.
Reusing a compatible name keeps the existing sandbox ID and lease. A different
profile or incompatible placement returns `sandbox_name_in_use`. A sleeping sandbox stays asleep. An
expired or deleted sandbox releases its name for a new create. An ongoing
restore keeps the name. During deletion or cleanup the name stays reserved and
the request returns `invalid_state`. A lost server
keeps the name until the lease expires or deletion is confirmed. Use a fresh
idempotency key when you want a new sandbox after expiry or deletion.

The client reports `reused: true` for an existing sandbox. Its `runtime` is only
available when the supplied key matches the original binding. `Sandbox.create`
requires that binding to return a connected sandbox. The CLI keeps any original
binding it previously saved.
