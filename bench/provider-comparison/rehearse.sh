#!/usr/bin/env bash
# Run one cell per buildbox-kvm-root invocation. Keep fixture timings private.
set -euo pipefail
umask 077
bench=$(cd "$(dirname "$0")" && pwd)
binary=$(realpath "$1")
client=$(realpath "$2")
agent=$(realpath "$3")
variant=$4
fixture=${BUILDBOX_FIXTURE_DIR:?Run inside the dedicated buildbox KVM wrapper}
[[ $variant =~ ^(small-(cold|warm)|standard-(cold|warm)|density-sleep-(on|off))$ ]]
mkdir -p "$fixture/node-profiles" "$fixture/db"
python3 "$bench/profiles.py" "$agent" "$fixture/profiles" --pool-size 1
cp "$fixture/profiles/$variant.json" "$fixture/node-profiles/"
uuid=$(cat /proc/sys/kernel/random/uuid)
runtime_token=$(openssl rand -hex 32)
admin_token=$(openssl rand -hex 32)
openssl rand -hex 32 > "$fixture/node.token"
token_hash() { printf '%s' "$1" | sha256sum | cut -c1-64; }
jq -n --arg op "$(token_hash "$runtime_token")" --arg admin "$(token_hash "$admin_token")" \
  '[{scope:"operate",sha256:$op},{scope:"admin",sha256:$admin}]' > "$fixture/runtime.json"

node_pid=
server_pid=
finish() {
  local status=$?
  for pid in "$server_pid" "$node_pid"; do
    if [[ -n $pid ]]; then kill -TERM "$pid" 2>/dev/null || true; fi
  done
  for pid in "$server_pid" "$node_pid"; do
    if [[ -n $pid ]]; then wait "$pid" 2>/dev/null || true; fi
  done
  if ((status != 0)); then grep -m2 -h '^Error:' "$fixture/node.log" "$fixture/server.log" >&2 || true; fi
}
trap finish EXIT
export RUST_LOG=info,pp_create=info
python3 - "$fixture/node.sock" "$binary" node \
  --token-file "$fixture/node.token" --state "$fixture/node" --sandbox-dir "$fixture/s" \
  --database-dir "$fixture/db" --assets "$fixture/assets" --profiles-dir "$fixture/node-profiles" \
  --max-sandboxes 2 --memory-reserve-mib 1024 --disk-reserve-mib 1024 --sleep-enabled \
  > "$fixture/node.log" 2>&1 <<'PY' &
import os
import socket
import sys

address, executable, *args = sys.argv[1:]
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.bind(address)
sock.listen()
os.dup2(sock.fileno(), 3)
os.set_inheritable(3, True)
os.environ.update(LISTEN_PID=str(os.getpid()), LISTEN_FDS="1", LISTEN_FDNAMES="node")
os.execv(executable, [executable, *args])
PY
node_pid=$!
for ((attempt=0; attempt<50; attempt++)); do
  if [[ -S $fixture/node.sock ]]; then break; fi
  kill -0 "$node_pid"
  sleep 0.1
done
test -S "$fixture/node.sock"

"$binary" server --database "$fixture/db/server.sqlite3" --token-file "$fixture/runtime.json" \
  --profiles-dir "$fixture/profiles" --node-socket "$fixture/node.sock" --node-token-file "$fixture/node.token" \
  --max-sandboxes 2 > "$fixture/server.log" 2>&1 &
server_pid=$!

export BENCH_PROFILE="ppbench-$variant"
for ((attempt=0; attempt<90; attempt++)); do
  kill -0 "$node_pid"; kill -0 "$server_pid"
  health=$(curl -fsS http://127.0.0.1:8080/v0/healthz 2>/dev/null || true)
  if jq -e --arg profile "$BENCH_PROFILE" '
    .recovery | .idle_sleep.status == "ready" and
      (($profile | endswith("-cold")) or .warm_pools[$profile].status == "ready")
  ' <<<"$health" >/dev/null; then break; fi
  sleep 1
done
test "$attempt" -lt 90
curl -fsS -H "Authorization: Bearer $runtime_token" http://127.0.0.1:8080/v0/profiles |
  jq -e '(.items | map(.id) | sort) == ["ppbench-density-sleep-off","ppbench-density-sleep-on","ppbench-small-cold","ppbench-small-warm","ppbench-standard-cold","ppbench-standard-warm"]' >/dev/null
export BENCH_REHEARSAL=1 BENCH_REGION=us-east-2 BENCH_ZONE=us-east-2a
export BENCH_RUNNER_TYPE=c7i.large BENCH_HOST_TYPE=c8i.2xlarge
export PAPERPLANES_RUNTIME_ORIGIN=http://127.0.0.1:8080
export PAPERPLANES_OPERATE_TOKEN=$runtime_token PAPERPLANES_ADMIN_TOKEN=$admin_token
export BENCH_RUNTIME_CLIENT=$client BENCH_KVM_LOG="$fixture/node.log"
export BENCH_CREATE_LOG="$fixture/read-create-log"
cat >"$BENCH_CREATE_LOG" <<'SCRIPT'
#!/bin/sh
exec cat "$BENCH_KVM_LOG"
SCRIPT
chmod 0700 "$BENCH_CREATE_LOG"

# Measure nothing until the verification guest is gone.
probe=$(curl -fsS -X POST -H "Authorization: Bearer $runtime_token" -H 'Content-Type: application/json' \
  --data "$(jq -nc --arg id "$BENCH_PROFILE" '{profile_id:$id}')" http://127.0.0.1:8080/v0/sandboxes | jq -er .id)
fingerprint=$(jq -nc --arg program 'sha256sum "$(command -v node)" /bin/sh /usr/bin/dd /etc/os-release | cut -c1-64 | paste -sd: -' \
  '{argv:["/bin/sh","-c",$program],timeout_ms:20000}')
export BENCH_IMAGE_FINGERPRINTS
BENCH_IMAGE_FINGERPRINTS=$(curl -fsS -X POST -H "Authorization: Bearer $runtime_token" -H 'Content-Type: application/json' \
  --data "$fingerprint" \
  "http://127.0.0.1:8080/v0/sandboxes/$probe/exec" | jq -er 'select(.exit_code==0).stdout | rtrimstr("\n")')
curl -fsS -X DELETE -H "Authorization: Bearer $admin_token" "http://127.0.0.1:8080/v0/sandboxes/$probe" >/dev/null
if [[ $variant == density-* ]]; then
  node "$bench/density.mjs" "${variant#density-}" "ppbench-dry-$uuid" "$fixture/output"
  jq -c '{completed, sandboxCleanupVerified}' "$fixture/output/summary.json"
else
  node "$bench/run.mjs" paperplanes "${variant%-*}" "${variant#*-}" "ppbench-dry-$uuid" "$fixture/output"
  jq -c '{completed, sandboxCleanupVerified, unexpectedFailures}' "$fixture/output/summary.json"
fi
