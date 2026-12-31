#!/bin/sh
# Run on the dedicated benchmark host. Return only counters and a process epoch.
set -eu
epoch=$(systemctl show paperplanes-server --property=InvocationID --value)
response=$(curl -fsS --max-time 5 http://127.0.0.1:8080/v0/healthz)
# Fail if the service restarted between the epoch read and the sample.
test "$epoch" = "$(systemctl show paperplanes-server --property=InvocationID --value)"
printf '%s\n' "$response" | jq -ce --arg epoch "$epoch" '
  .recovery.idle_sleep | select(.status == "ready") |
  {status, sleeps, wakes, refusals, epoch: $epoch}
'
