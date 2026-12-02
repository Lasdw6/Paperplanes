# Burst create benchmark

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
service journals. The client matches structured phase events to successful
sandbox IDs and includes sample counts for each phase. The phases cover API
admission, node admission, disk staging, cgroup preparation, network setup,
jailer spawn through Firecracker API readiness, Firecracker configuration
and `InstanceStart`, and guest health and clock synchronization. The jailer's
own cgroup setup falls inside jailer spawn. Kernel and guest initialization
after `InstanceStart` fall inside guest readiness. Disk staging and networking
can overlap, so phase durations should be read individually.

For a cold-cache run, sync and drop the kernel's page, dentry, and inode
caches on the dedicated host immediately before launching the benchmark.
Run the warm-cache trial immediately afterward on the same host with the
same settings and fresh sandboxes. Record both configurations, the host
resources, and all attempts when comparing runtime revisions.
