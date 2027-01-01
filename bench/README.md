# Burst create benchmark

For the public Terraform deployment, see the [self-hosted comparison harness](provider-comparison/README.md).

Run the benchmark against the runtime API using the Node-enabled agent image.
The token file should contain one plain bearer token and have permissions
restricted to the operator. Use an operate token for measurement or an admin
token with `--delete-created` to clean up the sandboxes created by the burst.

```sh
python3 bench/burst-create -n 10 --token-file "$token_file" --delete-created
```

Each worker issues one create after a shared start barrier and then runs
`node -v` through the exec endpoint. A sample succeeds when the sandbox
returns a Node.js version and exit status zero. All created sandboxes stay
live until every worker finishes. Use a dedicated benchmark host with fleet
and workload admission limits at least as high as the burst size. Leave
enough capacity for the sum of all admitted guest RAM, monitor and writeback
overhead, staged disks, and host reserves.

The JSON report includes all attempts, the success rate, and nearest-rank
p50, p95, and p99 in milliseconds. Time to first successful command includes
both HTTP calls. Create latency includes successful create requests even if
the subsequent exec fails. An incomplete burst or cleanup error exits with
status one after printing the report.

On the runtime host, pass `--journal` with permission to read both Paperplanes
service journals. The client matches structured phase events to returned
sandbox IDs and includes sample counts for each phase, even if the first
command later fails. The phases cover API and node admission, disk staging,
cgroup preparation, network setup, jailer spawn through Firecracker API
readiness, Firecracker configuration and `InstanceStart`, and guest health
and clock synchronization. The jailer's own cgroup setup falls inside jailer
spawn. Kernel and guest initialization after `InstanceStart` fall inside
guest readiness.

Three timings cover the create request across both services:

- `mutate_wait` runs from the API's lifecycle gate to the start of its blocking
  worker. The gate acquires a permit immediately or rejects the request. For
  admitted requests, worker dispatch accounts for any queue time in this phase.
- `node_rpc` runs from the end of API admission to the start of the first
  node phase. It includes the local RPC, node worker dispatch, and initial
  profile preparation. Both services use the Linux host's monotonic clock.
- `critical_path` runs from entry to the API lifecycle gate through successful
  reservation completion. It measures wall time across overlapped phases.

Use `--cache cold` or `--cache warm` and `--repetition` to label each run.
Save the reports locally and compare revisions after both have run:

```sh
python3 bench/burst-create compare --before baseline-*.json --after candidate-*.json \
  --samples-jsonl create-phases.jsonl > comparison.json
```

The comparison groups reports by concurrency and cache condition and returns
sample counts and p50, p95, and p99 for each phase on each side. A phase is
absent when the source revision did not emit enough information to measure it.
The JSONL export includes the comparison side, concurrency, cache, repetition,
attempt position, outcome, and timing values. Use it for publication. Keep
original reports local because they contain sandbox IDs and can include
connection or cleanup errors.

## First-command diagnostics

Create phase logs break `admit` down into request preparation
(`admit_prepare`), the optional key lookup (`admit_idempotency_read`),
waiting for the SQLite writer (`admit_store_wait`), and the reservation
transaction (`admit_reserve`). `admit_commit` is the commit time within
`admit_reserve`.

With `--journal`, the client measures `client_after_create` from the create
response through the successful command response. The API's `exec_admit`
includes the guest slot check (`exec_guest_slot`), blocking-worker dispatch
(`exec_worker_wait`), and sandbox lookup (`exec_lookup`).
`exec_node_dispatch` covers the local node request up to the vsock call.
`rpc_total` includes the vsock handshake (`vsock_connect`) and guest reply.
`client_exec_other` is the remaining client-observed time after those three
host intervals, including HTTP and benchmark overhead.

Guest agents that emit timing metadata add `exec_received` from accepting
the connection to decoding the request, `exec_spawned` from decode through
child creation, and `exec_exited` from spawn through observed exit. These
values use the guest monotonic clock and describe work within the host RPC.
The guest also reports block read bytes from its virtio root disk when the
kernel exposes them.

On a dedicated Linux node, collect host and sandbox counters alongside the
phase logs by passing the sandbox volume mount to `--host-stats`:

```sh
sudo python3 bench/burst-create -n 100 --token-file "$token_file" --delete-created \
  --journal --host-stats /var/lib/paperplanes-sandboxes
```

The results include 100 ms host samples with CPU user, system, idle,
I/O wait, and steal percentages, runnable tasks, and sandbox-volume read
bytes. Per-attempt entries include the cgroup page-fault and read-byte
counters around the first exec and relative request and response times.
`compare` aggregates the counter deltas and includes the allowlisted
values and relative times in the sanitized export. Missing counters remain
absent. Host and guest block bytes measure different layers of the same
I/O. [Linux CPU accounting](https://docs.kernel.org/filesystems/proc.html#miscellaneous-kernel-statistics-in-proc-stat), [block I/O statistics](https://docs.kernel.org/admin-guide/iostats.html), [cgroup v2 statistics](https://docs.kernel.org/admin-guide/cgroup-v2.html)

For a cold-cache run, sync and drop the kernel's page, dentry, and inode
caches on the dedicated host immediately before launching the benchmark.
Run the warm-cache trial immediately afterward on the same host with the
same settings and fresh sandboxes. Record both configurations, the host
resources, and all attempts when comparing runtime revisions.
