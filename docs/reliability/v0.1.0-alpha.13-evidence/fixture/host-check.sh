#!/usr/bin/env bash
set -euo pipefail
source "$HOME/pp-test/private/bench-tokens.env"
case "$1" in
  marker)
    [[ "$2" =~ ^[a-f0-9-]{36}$ && "$3" == /root/.paperplanes-reliability-marker ]]
    payload=$(jq -cn --arg path "$3" '{argv:["sha256sum",$path],timeout_ms:5000}')
    curl -fsS --max-time 8 -H @- -H "Content-Type: application/json" \
      --data "$payload" "http://127.0.0.1:8080/v0/sandboxes/$2/exec" \
      <<<"Authorization: Bearer $PP_BENCH_OPERATE_TOKEN"
    ;;
  sqlite-fsync)
    test "$2" -ge 5 && test "$2" -le 120
    sudo -n bash "$HOME/pp-test/sqlite-state-fault.sh" "$2"
    ;;
  *) exit 64 ;;
esac
