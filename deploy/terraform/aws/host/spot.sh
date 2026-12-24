#!/usr/bin/env bash
set -euo pipefail
umask 077

endpoint=${AWS_EC2_METADATA_SERVICE_ENDPOINT:-http://169.254.169.254}
if [[ "$endpoint" != http://169.254.169.254 && ! "$endpoint" =~ ^http://127\.0\.0\.1:[0-9]+$ ]]; then
    echo "Use EC2 metadata or a loopback rehearsal endpoint." >&2
    exit 2
fi
imds=$endpoint/latest
metadata_token="$(curl -fsS --noproxy '*' --max-time 2 -X PUT "$imds/api/token" \
    -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')"
metadata() {
    curl -sS --noproxy '*' --max-time 2 -H "X-aws-ec2-metadata-token: $metadata_token" "$@"
}
notice="$(mktemp)"
trap 'rm -f -- "$notice"' EXIT
code="$(metadata -o "$notice" -w '%{http_code}' "$imds/meta-data/spot/instance-action")"
[[ "$code" != 404 ]] || exit 0
[[ "$code" == 200 ]]
jq -e '(.action | IN("terminate", "stop", "hibernate")) and (.time | type == "string")' "$notice" >/dev/null
date -u -d "$(jq -r .time "$notice")" >/dev/null
instance="$(metadata -f "$imds/meta-data/instance-id")"

# Fence new VMM admissions immediately, independently of hosted enrollment
# and the CloudWatch path. Existing guests can still serve and checkpoint.
marker=/run/paperplanes-spot-draining
if [[ "$endpoint" != http://169.254.169.254 ]]; then
    marker=${PP_SPOT_DRAIN_FILE:-$marker}
fi
# Serialize the hosted drain with the upgrade executor's reopen.
[[ ! -L "$marker.lock" ]]
exec 9<>"$marker.lock"
flock -x 9
install -m 0600 "$notice" "$marker"
status=locally-draining
# Repeat idempotently until the local runtime acknowledges the cordon. Its
# hosted data listener and active leases remain up until EC2 terminates.
if [[ -r /etc/paperplanes/hosted.json && -r /var/lib/paperplanes-bootstrap/lifecycle ]]; then
    status=pending
    deadline=$(( $(date +%s%3N) + 3000 ))
    body="$(jq -c --arg id "aws-spot-$instance" --argjson deadline "$deadline" '
        .enrollment | {account_id, host_id, mutation_id:$id, draining:true, budget:{deadline_ms:$deadline,remaining_ms:3000}}
    ' /etc/paperplanes/hosted.json)"
    if printf 'header = "Authorization: Bearer %s"\n' "$(cat /var/lib/paperplanes-bootstrap/lifecycle)" |
        curl --config - -fsS --max-time 4 -X PUT -H 'Content-Type: application/json' \
            --data "$body" http://127.0.0.1:8081/hosted/v1/drain |
        jq -e '.draining == true' >/dev/null; then
        status=cordoned
    fi
fi
flock -u 9
message="$(jq -c --arg id "$instance" --arg status "$status" \
    '{event:"spot-interruption", instance_id:$id, cordon:$status, interruption:.}' "$notice")"
reported=/run/paperplanes-spot-reported
if [[ -r "$reported" && "$(cat "$reported")" == "$message" ]]; then
    exit 0
fi
printf '%s\n' "$message"
if [[ ! -r /etc/paperplanes-bootstrap.json ]] ||
    ! group="$(jq -er '.spot_log_group // empty' /etc/paperplanes-bootstrap.json)"; then
    exit 0
fi
region="$(jq -er .region /etc/paperplanes-bootstrap.json)"
events="$(jq -cn --argjson timestamp "$(date +%s%3N)" --arg message "$message" \
    '[{timestamp:$timestamp, message:$message}]')"
AWS_MAX_ATTEMPTS=1 aws --no-cli-pager --region "$region" --cli-connect-timeout 3 \
    --cli-read-timeout 3 logs put-log-events --log-group-name "$group" \
    --log-stream-name interruptions --log-events "$events" >/dev/null
printf '%s\n' "$message" > "$reported"
