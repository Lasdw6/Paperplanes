# Migrate a workload to Paperplanes

Use this guide for workloads from any sandbox provider. Migrate one workload
at a time and keep a route back to the source during the rollout.

## Inventory the workload

Record the repository commit, launcher call sites, SDK versions, source image
or template revision, CPU, memory, disk, lease and network configuration.
Capture how the workload uses commands, files, ports, credentials, volumes,
snapshots and cleanup. Flag unknowns and preserve references to the source
lines and configuration. Exclude sandboxes marked `ppr.ignore`.

Measure concurrent sandboxes, create and command latency, timeouts, errors,
cleanup and cost. Use a comparable 30-day billing window where available.
Record the traffic and concurrency used to collect the baseline.

## Build a portable template and map a profile

Build from a pinned Dockerfile, dependency lock or another portable recipe.
Record the destination image digest, SBOM and checks for architecture, guest
user, entrypoint and permissions. Export needed durable data through a
customer-approved process, verify counts or checksums, and rehearse restoring
that data into the destination. Keep protected and shared data out of the trial.
Source-only images or snapshots require a portable recipe and approved data
export before the workload can move.

Map each source selector to an enrolled profile revision, resource limits,
lease policy, direct data operations, placement and egress. Verify the
runtime's DNS, TLS and reachability from the real client network. Set up a
scoped Paperplanes account key and workload secrets through your credential
store. Keep the source keys and templates available for rollback.

## Change the client

If the workload uses ComputeSDK, switch its provider configuration to the
Paperplanes adapter and map template selectors to enrolled profiles. For
direct SDK calls, use the native Paperplanes client and bind create requests
to the customer-pinned runtime origin. The control API is
`https://api.paperplanes.sh/v1`. The SDK sends guest commands and files directly
to the runtime origin returned for the sandbox.

- Commands take an argv array and return buffered stdout, stderr and exit
  code. Audit commands that depend on a particular shell, working directory,
  environment, streaming or provider exception behavior.
- Files use absolute guest paths and binary transfers up to 1 MiB. Check how
  the launcher selects paths, encodes text and handles larger files.
- Set a create lease in seconds and use an absolute UTC expiry with the current
  strong ETag for updates. Review idle shutdown timers and other lifecycle
  behaviors before choosing a profile lease. Command timeouts are separate
  from sandbox leases and are expressed in milliseconds.
- Port previews, PTYs, persistent mounts and provider-specific runtime services
  require customer review. Keep dependencies on them in the source route until
  the workload has an approved replacement.
- Use an explicit customer delete with a `sandboxes:delete` key or the team's
  human-approved delete workflow. Confirm the sandbox is gone and retain any
  required data before retiring the source.

The [TypeScript and ComputeSDK quickstarts](../packages/sdk/README.md) and
[Python quickstart](../packages/sdk-python/README.md) show runnable clients.
The [versioned compatibility fixtures](../contracts/sdk-migration/v1/README.md)
identify the managed E2B and Daytona call shapes. Workloads on other providers
use the inventory and this guide for a customer-led migration. Use a reviewed
pull request for SDK, profile and configuration changes in the workload repo.

## Validate and canary

Test create, readiness, first direct command, expected nonzero exit behavior,
file reads and writes, lease expiry and explicit cleanup. Check expected network
access and denial, state restoration, compatibility gaps, output and cost.
Use representative sanitized inputs and set minimum sample sizes, time windows
and rollback thresholds before exposing the workload to production traffic.

Keep the source primary during the default seven-day trial. Use side-effect-free
shadow inputs or a small cohort of new placements. Keep irreversible writes
single-writer. Keep active sessions pinned to their original provider until
they finish or you drain them. Pause promotion when a gate fails.

## Cut over or roll back

After owner approval, route new launches through the reviewed configuration
and verify commands, telemetry, error rates and costs from the production client
network. End concurrent operation once the trial is over. Start the default
14-day rollback window at cutover. Keep the prior route, credentials, templates
and required data usable for the duration of that window.

To roll back, stop new Paperplanes placements before restoring source
placements. Drain or finish existing sessions, reconcile single-writer state,
and confirm production health on the restored route. Keep retained resources
and their costs visible until the customer approves retirement and verifies
teardown.
