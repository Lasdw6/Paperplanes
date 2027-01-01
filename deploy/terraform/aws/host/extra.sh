#!/usr/bin/env bash
# An extra server ends itself. The manager normally ends it earlier. This is for the
# case that the manager or the Console is gone.
set -Eeuo pipefail
umask 077

imds=${PP_EXTRA_IMDS:-http://169.254.169.254}/latest
root=${PP_EXTRA_ROOT:-}
runtime=${PP_EXTRA_RUNTIME:-http://127.0.0.1:8081}
saved=$root/var/lib/paperplanes-extra

power_off() {
    echo "$1"
    # EC2 terminates this server when it powers off.
    systemctl poweroff
    exit 0
}

launch_tag() {
    local token
    token="$(curl -fsS --noproxy '*' --max-time 3 -X PUT "$imds/api/token" -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')" &&
        curl -fsS --noproxy '*' --max-time 3 -H "X-aws-ec2-metadata-token: $token" "$imds/meta-data/tags/instance/$1"
}

seconds() {
    [[ "$1" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]] && date -u -d "$1" +%s
}

# Runs before the runtime is installed. The times come from the launch and are saved,
# so changing a tag later does not extend the server.
prepare() {
    local lease='' stop='' now
    for _ in $(seq 1 20); do
        if lease="$(launch_tag PaperplanesLeaseDeadline)" && stop="$(launch_tag PaperplanesStopAt)"; then break; fi
        sleep "${PP_EXTRA_RETRY:-3}"
    done
    now="$(date +%s)"
    if ! lease_at="$(seconds "$lease")" || ! stop_at="$(seconds "$stop")" ||
        (( now >= lease_at || lease_at >= stop_at || stop_at > now + 73 * 3600 )); then
        return 1
    fi
    install -d -m 0755 "$root/etc/systemd/system/paperplanes-server.service.d"
    cat > "$root/etc/systemd/system/paperplanes-server.service.d/30-extra.conf" <<EOF
[Service]
Environment=PP_HOSTED_ELASTIC=1
Environment=PP_HOSTED_LEASE_DEADLINE=$lease
Environment=PP_HOSTED_RECLAIM_FINISHED=1
EOF
    chmod 0644 "$root/etc/systemd/system/paperplanes-server.service.d/30-extra.conf"
    install -d -m 0700 "$saved"
    printf '%s\n' "$stop_at" > "$saved/stop-at"
    sync
    systemctl daemon-reload
    systemctl enable --now paperplanes-extra.timer
    sync
}

# Prints why the server cannot end yet. Every sandbox lease ended before the stop time.
# What can remain is data that must not be lost, such as a protected sandbox or an
# unfinished backup.
blockers() {
    local hosted=$root/etc/paperplanes/hosted.json bearer=$root/var/lib/paperplanes-bootstrap/lifecycle
    local status body answer
    # Joining writes both files. Without either, the server never joined, so it never had a sandbox.
    # One missing file proves nothing.
    [[ -e "$hosted" || -e "$bearer" ]] || return 0
    [[ -r "$hosted" && -r "$bearer" ]] || { echo unknown; return 0; }
    ask() {
        printf 'header = "Authorization: Bearer %s"\n' "$(cat "$bearer")" |
            curl --config - -fsS --noproxy '*' --max-time 25 -H 'Content-Type: application/json' "$@"
    }
    status="$(ask "$runtime/hosted/v1/elastic")" || { echo unknown; return 0; }
    body="$(jq -c --argjson status "$status" --arg nonce "$(openssl rand -hex 16)" \
        --argjson deadline "$(( ($(date +%s) + 20) * 1000 ))" '.enrollment | {account_id, host_id,
            boot_id: $status.boot_id, epoch: $status.state.epoch, nonce: $nonce,
            budget: {deadline_ms: $deadline, remaining_ms: 20000}}' "$hosted")" || { echo unknown; return 0; }
    answer="$(ask --data "$body" "$runtime/hosted/v1/elastic/inventory")" || { echo unknown; return 0; }
    # An open server is fine here: it cannot take a sandbox after its lease deadline.
    jq -er .receipt <<<"$answer" |
        cut -d . -f 2 | tr '_-' '/+' | awk '{ while (length($0) % 4) $0 = $0 "="; print }' | base64 -d |
        jq -r 'if (.blockers | type) != "array" then error("no blockers") else
            [.blockers[].reason | select(. != "admission_open")] | join(" ") end' || echo unknown
}

finish() {
    local stop_at left
    stop_at="$(cat "$saved/stop-at" 2>/dev/null)" || stop_at=
    if [[ ! "$stop_at" =~ ^[0-9]+$ ]]; then
        echo "The saved end of this server is missing, so it cannot end itself. It stays." >&2
        return 0
    fi
    (( $(date +%s) >= stop_at )) || return 0
    left="$(blockers)"
    [[ -z "$left" ]] || { echo "The server is past its end and stays. It still has: $left"; return 0; }
    power_off "The server is past its end and empty."
}

case "${1:-}" in
    prepare)
        trap 'power_off "The end of this server could not be set, so it cannot take work."' ERR
        prepare
        ;;
    finish) finish ;;
    *) echo "Usage: paperplanes-extra prepare|finish" >&2; exit 2 ;;
esac
