# Harbor on Paperplanes

This adapter uses the versioned Paperplanes HTTP API from a separate
runner. It supports prebuilt Linux task profiles, root commands and binary
file transfers. The alpha runtime caps a command at 300 seconds and a
single transferred file or compressed directory at 1 MiB.

The subset uses `cancel-async-tasks` and `log-summary-date-ranges` from
[Terminal-Bench 2.0](https://github.com/laude-institute/terminal-bench-2/tree/69671fbaac6d67a7ef0dfec016cc38a64ef7a77c).
The oracle runs each task's reference solution and Harbor verifies its
reward. An agent model and API key are unnecessary.

On a dedicated Linux runtime host, follow the
[release installation](../../docs/install.md) for `v0.1.0-alpha.2` and
install Docker, jq and e2fsprogs. Build the task root filesystems from their
Dockerfiles. The preparation script adds the released guest init, captures
the image working directory and environment, and registers new headless
profiles. It resolves selected package endpoints to static IPv4 addresses
because this runtime release accepts TCP IPv4 egress rules. Allow at least
20 GiB of guest disk capacity in addition to the base image and reserve.

```sh
git clone https://github.com/laude-institute/terminal-bench-2.git
git -C terminal-bench checkout 69671fbaac6d67a7ef0dfec016cc38a64ef7a77c
sudo bash bench/harbor/prepare-images.sh terminal-bench "$PWD/harbor-profiles.json"
sudo systemctl restart paperplanes-node paperplanes-server
```

When endpoint addresses change on an existing host, pass a fresh third
argument such as `-r2` to create new profile IDs and regenerate the mapping.

Copy the generated profile mapping to the runner, where Harbor will resolve
task names to profile IDs. Keep the runtime API behind verified HTTPS or
an encrypted tunnel. Provide the bearer values through the runner's
secret store. The admin bearer authorizes cleanup of the temporary
sandboxes this run creates.

```sh
uv tool install --from \
  git+https://github.com/harbor-framework/harbor.git@a24266b4c248cfe73c33f9d30aa939e087e54131 harbor
git clone https://github.com/laude-institute/terminal-bench-2.git
git -C terminal-bench checkout 69671fbaac6d67a7ef0dfec016cc38a64ef7a77c
mkdir terminal-bench-subset
cp -a terminal-bench/{cancel-async-tasks,log-summary-date-ranges} terminal-bench-subset/
export PP_BENCH_URL PP_BENCH_OPERATE_TOKEN PP_BENCH_ADMIN_TOKEN
export PP_HARBOR_PROFILES="$PWD/harbor-profiles.json"
export PYTHONPATH="$PP_RUNTIME_CHECKOUT/bench/harbor${PYTHONPATH:+:$PYTHONPATH}"
# Set PP_BENCH_CA_FILE if the endpoint uses a private CA.
harbor run -p terminal-bench-subset -a oracle -n 2 \
  --environment-import-path paperplanes_environment:PaperplanesEnvironment
```

Use the trial's `environment_setup` and `verifier` time intervals for
provisioning and test wall time. The adapter also logs the runtime create
round trip separately. Record exceptions and rewards independently.
