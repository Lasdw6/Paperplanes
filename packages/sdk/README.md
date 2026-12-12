# Paperplanes Node SDK

The hosted API manages sandboxes on your enrolled hosts. Guest commands and
files go directly to your runtime over HTTPS.

Install on Node.js 22.19 or newer. Build the npm tarball from the pinned
public source archive and keep it with your app so its local dependency
can be installed again.

```sh
commit=bdb5d5a399aaeefcf7b84c2d117142dc5536a4ef
src=$(mktemp -d)
app_dir=$PWD
curl -fsSL "https://codeload.github.com/Lasdw6/Paperplanes/tar.gz/$commit" -o "$src/source.tar.gz"
tar -xzf "$src/source.tar.gz" -C "$src" --strip-components=1
npm --prefix "$src/packages/sdk" ci --ignore-scripts
(cd "$src/packages/sdk" && npm pack --pack-destination "$app_dir")
npm install ./paperplanes-sdk-0.1.0.tgz
```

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
the create. If the operation reports that capacity was exhausted, an explicit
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

The SDK renews direct credentials with the customer runtime as needed. To
reconnect during a control API outage, save the runtime's `getBinding()` fields
alongside the original persisted key. After restarting, load the key and use
`client.openRuntime()` with the restored binding. The customer runtime enforces
the existing lease and local revocations throughout. `client.exchangeAccess()`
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
npm install ./paperplanes-sdk-0.1.0.tgz @computesdk/provider@2.1.34 computesdk@4.1.28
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

If ComputeSDK create returns a `CreateRecoveryError`, resume the same create with
`compute.instances.create({ paperplanesCreate: error.handle })`. The referenced
handle supplies the original profile, metadata, lease, idempotency key, and DPoP
binding. Cancellation after dispatch can return this recovery error because
the control API may have accepted the request.

ComputeSDK get and list can inspect sandboxes visible to the account key.
Commands and file access require the original runtime binding. It is
available automatically for sandboxes created with the same client and can
be reopened with `openRuntime` after restart. Port URLs and previews are
unsupported in this release. Directory listings that exceed the runtime's
128 KiB output cap return an incomplete-listing error.

## Development

Run `npm run check` and `npm test` with Node.js, OpenSSL, and the
[Python SDK](../sdk-python/README.md) installed in the Python 3 environment.
The tests exercise the [managed migration fixtures](../../contracts/sdk-migration/v1/README.md).
The unit tests use the [public OpenAPI snapshot](test/fixtures/openapi.json)
and the repository's [runtime conformance fixtures](../../contracts/runtime-api/hosted-v1/conformance.json).
CI also runs `PP_SDK_RUNTIME=/path/to/paperplanes npm run test:integration`
against the runtime's local development driver and a loopback control API.
