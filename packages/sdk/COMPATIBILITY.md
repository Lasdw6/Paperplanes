# Node SDK and ppr compatibility

The Node SDK and ppr ship in one npm package and can be installed or upgraded independently of a self-hosted runtime.

## Package versions

The public package entry points, exported TypeScript types and methods, documented CLI commands and flags, JSON fields, exit codes, and local storage schemas are compatibility surfaces. During 0.x, patches preserve these surfaces and minor releases may make deliberate breaking changes with release notes and migration instructions. Starting with 1.0, breaking changes require a major release. New exports, commands, flags, and optional JSON fields can be added in a compatible release. Automation should read the documented fields and allow additional fields.

The CLI reads older local configuration and writes the current schema on mutation. A CLI that encounters a newer schema fails without overwriting it. Saved runtime bindings are versioned independently from the configuration and kept with their endpoint and account. Retain local binding state if any of its sandboxes are still in use.

The SDK runs on Node.js 22.19 or newer. On an older Node.js release, importing it fails with a message that names the required version. The hosted client also runs under Bun 1.3 or newer, except with a custom `ca`, which fails with an error. CI checks its requests, redirects, and certificate checks with Bun 1.3.3. The `ppr` CLI is tested on Node.js only.

## Service versions

The hosted control plane uses `/v1` and the runtime data plane uses `/data/v1`. Changes within a version are additive. Clients must ignore fields they do not use, handle unfamiliar state and operation names, and treat unrecognized error codes as an API failure. The SDK preserves response fields used as data, treats an unfamiliar lifecycle operation state as unresolved, and continues to enforce resource IDs, ETags, TLS, customer-pinned runtime origins, and proof bindings. A breaking wire change requires a new API path and a migration plan for the existing path.

The compatibility floor covered by CI is the published Node SDK 0.1.1 against the runtime built from the repository, and the candidate SDK and CLI against the most recent published Linux runtime at the time this check was added, v0.1.0-alpha.17. Update the pinned release and digest when a new runtime is published. The runtime pairings in CI use the fake development driver for lifecycle and data authorization. Successful guest exec and file round trips are tested against a separate loopback fixture, including from the installed package on Windows. The tests also cover public declarations, CLI JSON fields, config migrations, and npm command installation. The matrix requires no enrolled host or production credentials.

**Proposed support window for owner approval.** Keep the latest published SDK minor and the preceding minor working against new releases that advertise the same API paths. Keep new SDK minor releases working against the current and previous published runtimes on those paths. Verify those versions in CI before committing to the window. Older pairings and the proposed window have no published support guarantee today.
