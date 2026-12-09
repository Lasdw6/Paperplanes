# Paperplanes

Paperplanes is an Apache-2.0 sandbox runtime for teams that want to run
Firecracker microVMs on their own servers and tune them per workload. It uses
local SQLite state and runs without a hosted Paperplanes account.

**Status · pre-alpha.** The <code>agent</code> workload boots on a single x86-64
Linux KVM host. The API creates, pauses, resumes, and deletes sandboxes.
It also executes commands and transfers files inside them.

## Install on a KVM host

Follow the [Ubuntu 24.04 installation guide](docs/install.md) to build and
install from the public checkout, configure token scopes, and verify a sandbox
through the runtime API.

For a hosted runtime in your own AWS account, follow the [Terraform and
hosted enrollment guide](docs/aws-hosted.md).

## Run without KVM for API development

Use the token hash file format in the install guide on Windows or Linux with
Rust 1.96 or later. The development driver serves inventory and lifecycle
requests and returns HTTP 501 for guest operations.

~~~sh
cargo run -p paperplanes -- server --fake --token-file /path/to/runtime-tokens.json
curl --fail http://127.0.0.1:8080/healthz
~~~

See the [HTTP contract](contracts/runtime-api/v0/openapi.yaml) and
[profile schema](contracts/profile/v0/profile.schema.json). The installer reads
workload profiles from <code>/etc/paperplanes/profiles</code>. Use a new profile
ID for a changed definition. See [disk I/O settings](docs/install.md#disk-io)
for profile bandwidth, burst credits, and peak overrides. The browser,
desktop, and CI examples remain declarative in this release.

## Back up standalone sandboxes

Enable [S3 state backup](docs/state-backup.md) to retain sandbox files and
recovery metadata after node or disk loss. An admin can export on demand,
list committed snapshots, and create a sandbox from a snapshot on a
replacement Firecracker node.

## Use the hosted sandbox API

For sandboxes on a Paperplanes-enrolled host, use the
[TypeScript SDK quickstart](packages/sdk/README.md). It covers account keys,
E2B and Daytona migration, direct runtime access, and the ComputeSDK provider.
The [Python SDK quickstart](packages/sdk-python/README.md) covers the same
hosted migration operations. See the [migration guide](docs/migration.md)
for workload validation, cutover and rollback.

## Architecture

~~~text
Local API client ──► paperplanes server ── SQLite
                             │
                             └── paperplanes node ── jailed microVM ── guest agent
~~~

The server and node are subcommands of the same binary. The
[architecture notes](docs/architecture.md) describe admission, networking,
images, snapshots, and recovery. See [CONTRIBUTING.md](CONTRIBUTING.md) for
development and [SECURITY.md](SECURITY.md) for vulnerability reporting.
