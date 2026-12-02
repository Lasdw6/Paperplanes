# Paperplanes

Paperplanes is an Apache-2.0 sandbox runtime designed for teams that want to
run Firecracker microVMs on their own servers and tune them per workload.
It runs with local SQLite state and requires no hosted Paperplanes account.

**Status: pre-alpha (phase 0).** The server uses an in-memory fake VMM for
sandbox lifecycle operations. Guest commands and files return HTTP 501.
The node process serves health endpoints. Real isolation, guest traffic,
and host-side egress enforcement are phase 1 and later work.

## Run locally

Install Rust 1.96 or later. In a POSIX shell, generate a local API token and start
the server:

~~~sh
token_file=$(mktemp)
openssl rand -hex 32 > "$token_file"
cargo run -p paperplanes -- server --token-file "$token_file"
~~~

In another terminal:

~~~sh
curl --fail http://127.0.0.1:8080/healthz
cargo run -p paperplanes -- node
~~~

The node serves health on port 8081 by default. Both roles bind to loopback
unless configured otherwise. On Windows, pass the path to a UTF-8 file
containing a randomly generated bearer token to the same server command.

See the [v0 HTTP contract](contracts/runtime-api/v0/openapi.yaml) for API calls
and the [profile schema](contracts/profile/v0/profile.schema.json) to configure
workloads. Four [example profiles](profiles/) are built in. Pass
<code>--profiles-dir</code> to register your own JSON files.

## Architecture

~~~text
Local API client ───────► paperplanes server ─── SQLite
                               │
                               ├── FakeVmm (phase 0)
                               └── paperplanes node ─── Firecracker (planned)

Client ═════ per-host forwarder ═════ guest (planned data path)
Console ─── outbound-enrolled Pilot ─── local API (planned control path)
~~~

The server and node are subcommands of the same binary. Read
[the architecture notes](docs/architecture.md) for the control and data paths,
snapshot compatibility, and the Linux static build.

## Roadmap

1. Boot and operate real microVMs on one x86-64 Linux host with <code>/dev/kvm</code>,
   starting with AWS bare-metal instances. Integrate the guest agent and Pilot.
2. Add host-local forwarding, multi-node scheduling, object-store snapshots,
   and Hetzner dedicated-host support.
3. Validate park and wake, workload density, and rolling upgrades on KVM hosts.

See [CONTRIBUTING.md](CONTRIBUTING.md) for development and
[SECURITY.md](SECURITY.md) for vulnerability reporting.
