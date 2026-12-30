#!/usr/bin/env bash
set -euo pipefail
umask 077

setup_pilot() {
    local credentials=$1 stage=$2 trust=$3 digest=$4 authority_key=$5
    local -a authority_args=()
    if [[ -n "$authority_key" ]]; then
        authority_args=(--hosted-authority-key "$authority_key")
    fi
    cat "$credentials/operate" "$credentials/admin" | pilot setup \
        --bundle "$stage/pilot.zip" --hosted-enrollment "$trust" \
        --hosted-enrollment-sha256 "$digest" "${authority_args[@]}" --tokens-stdin --read-only
}

enable_guided_disk_release() {
    [[ "$1" == true && "${PP_GUIDED_RELEASE_FINISHED_DISKS:-0}" == 1 ]]
}

paperplanes_render_hosted_config() {
    jq --argjson retained "$2" '{
        management_bind: "127.0.0.1:8081", data_bind: "127.0.0.1:8082",
        enrollment: {
            account_id, host_id, data_origin, trust_root_id, retained_disk_limit_mib: $retained,
            profiles: (.profiles | map({key: .profile_id, value: {revision: .profile_revision, lease: .lease_policy}}) | from_entries)
        },
        bootstrap_issuer: "https://paperplanes.sh", root_public_jwk,
        session_issuer: .data_origin, session_kid: "runtime-session-1", session_key_file: "session.pkcs8",
        lifecycle_token_file: "lifecycle.tokens.json", customer_delete_token_file: "customer-delete.tokens.json",
        trust_admin_token_file: "trust-admin.tokens.json", local_operator_token_file: "operator.tokens.json"
    }' "$1"
}

paperplanes_data_proxy_location() {
    cat <<'EOF'
    location /data/v1/ {
        proxy_http_version 1.1;
        proxy_read_timeout 350s;
        proxy_set_header Host $http_host;
        proxy_set_header Connection "";
        proxy_pass http://127.0.0.1:8082;
    }
EOF
}

[[ "${BASH_SOURCE[0]}" == "$0" ]] || return 0

# shellcheck source=deploy/terraform/aws/host/durable_files.sh
source /usr/local/lib/paperplanes/durable_files.sh

if [[ $EUID != 0 || ( $# != 3 && $# != 5 ) ]]; then
    echo "Usage: sudo paperplanes-enroll PILOT_ZIP TRUST_JSON VERIFIED_SHA256 [TLS_FULLCHAIN TLS_KEY]" >&2
    exit 2
fi
config=/etc/paperplanes-bootstrap.json
credentials=/var/lib/paperplanes-bootstrap
[[ -f "$credentials/ready" ]] || { echo "Wait for cloud-init to finish successfully." >&2; exit 1; }
authority_key=
# The fleet helper already injects its own per-host key through its Pilot wrapper.
if [[ -z "${PPR_FLEET_HOST_KEY:-}" ]]; then
    authority_key=/root/pilot-host-authority.der
    [[ -s "$authority_key" ]] || {
        echo "Provision the hosted Pilot authority key at $authority_key before enrollment." >&2
        exit 1
    }
fi
exec 9<>"$credentials/enroll.lock"
flock -n 9

endpoint="$(jq -er .endpoint_mode "$config")"
origin="$(jq -er .data_origin "$config")"
hostname="$(jq -er .hostname "$config")"
slots="$(jq -er .max_sandboxes "$config")"
region="$(jq -er .region "$config")"
if [[ "$endpoint" == private && $# != 5 || "$endpoint" == public && $# != 3 ]]; then
    echo "Private mode requires a TLS chain and key. Public mode uses ACM." >&2
    exit 2
fi
[[ "$3" =~ ^[a-f0-9]{64}$ ]]
stage="$(mktemp -d "$credentials/enroll.XXXXXX")"
trap 'rm -rf -- "$stage"' EXIT
install -m 0600 "$1" "$stage/pilot.zip"
install -m 0600 "$2" "$stage/trust.json"
printf '%s  %s\n' "$3" "$stage/trust.json" | sha256sum --check --status

# Read placement from EC2 using an IMDSv2 token. This runs only on the host.
imds=http://169.254.169.254/latest
token="$(curl -fsS --max-time 3 -X PUT "$imds/api/token" -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')"
zone="$(curl -fsS --max-time 3 -H "X-aws-ec2-metadata-token: $token" "$imds/meta-data/placement/availability-zone")"
unset token
trust="$stage/trust.json"
jq -e --arg origin "$origin" --arg region "$region" --arg zone "$zone" --argjson slots "$slots" '
    .data_origin == $origin and .data_listener_enabled == true and
    .management_url == "http://127.0.0.1:8081" and .max_sandboxes == $slots and
    .placement.region == $region and .placement.zone == $zone and
    .lifecycle_token_file == "/etc/pilot/hosted-lifecycle.token" and
    .customer_delete_token_file == "/etc/pilot/hosted-customer-delete.token" and
    .trust_admin_token_file == "/etc/pilot/hosted-trust-admin.token" and
    .state_file == "/var/lib/pilot/hosted-state.json" and
    (.profiles | length == 1 and all(.[]; .profile_id == "agent"))
' "$trust" >/dev/null || {
    echo "The trust bundle does not match this host's origin, placement, agent slots, or credential paths." >&2
    exit 1
}
if [[ -e /etc/paperplanes/hosted.json ]]; then
    [[ "$(cat "$credentials/hosted-trust.sha256")" == "$3" ]] || {
        echo "Use the hosted recovery or re-enrollment procedure to change an installed trust pin." >&2
        exit 1
    }
fi

if ! id pilot >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --shell /usr/sbin/nologin pilot
fi
install -d -m 0750 -o root -g pilot /etc/pilot
sync -- /etc/pilot /etc
runtime=/etc/paperplanes
for purpose in lifecycle customer-delete trust-admin operator; do
    bearer="$credentials/$purpose"
    if [[ ! -s "$bearer" ]]; then
        durable_write 0600 "$bearer" openssl rand -hex 32
    fi
    digest="$(tr -d '\n' < "$bearer" | sha256sum | cut -d ' ' -f 1)"
    jq -n --arg sha "$digest" '[{scope:"admin",sha256:$sha}]' > "$stage/token.json"
    durable_install 0640 "$stage/token.json" "$runtime/$purpose.tokens.json" -o root -g paperplanes
    if [[ "$purpose" != operator ]]; then
        durable_install 0640 "$bearer" "/etc/pilot/hosted-$purpose.token" -o root -g pilot
    fi
done
if [[ ! -f "$runtime/session.pkcs8" ]]; then
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 |
        openssl pkcs8 -topk8 -nocrypt -outform DER -out "$stage/session.pkcs8"
    durable_install 0640 "$stage/session.pkcs8" "$runtime/session.pkcs8" -o root -g paperplanes
fi

retained_mib=$(( $(jq -er .sandbox_gib "$config") * 1024 - 8 * 1024 ))
new_hosted_config=false
[[ -f "$runtime/hosted.json" ]] || new_hosted_config=true
durable_write 0600 "$stage/hosted.json" paperplanes_render_hosted_config "$trust" "$retained_mib"

if [[ "$endpoint" == private ]]; then
    openssl x509 -in "$4" -noout -checkhost "$hostname" | grep -F 'does match certificate' >/dev/null
    install -d -m 0700 /etc/nginx/paperplanes-tls
    durable_install 0600 "$4" /etc/nginx/paperplanes-tls/fullchain.pem
    durable_install 0600 "$5" /etc/nginx/paperplanes-tls/key.pem
    sync -- /etc/nginx
    listener='listen 443 ssl;'
    tls='ssl_certificate /etc/nginx/paperplanes-tls/fullchain.pem;
    ssl_certificate_key /etc/nginx/paperplanes-tls/key.pem;
    ssl_protocols TLSv1.2 TLSv1.3;'
else
    listener='listen 8083;'
    tls=''
fi

durable_write 0644 /etc/nginx/conf.d/paperplanes-data.conf cat <<EOF
server {
    $listener
    $tls
    server_name $hostname;
    server_tokens off;
    access_log off;
    keepalive_requests 1000;
    keepalive_time 1h;
    keepalive_timeout 370s;
    client_max_body_size 1m;
$(paperplanes_data_proxy_location)
    location = /healthz {
        proxy_pass http://127.0.0.1:8080;
    }
    location / { return 404; }
}
EOF
nginx -t
durable_write preserve "$credentials/hosted-trust.sha256" printf '%s\n' "$3"
install -d -m 0755 /etc/systemd/system/paperplanes-server.service.d
sync -- /etc/systemd/system
if enable_guided_disk_release "$new_hosted_config"; then
    durable_write preserve /etc/systemd/system/paperplanes-server.service.d/20-hosted-reclaim.conf cat <<'EOF'
[Service]
Environment=PP_HOSTED_RECLAIM_FINISHED=1
EOF
fi
durable_install 0640 "$stage/hosted.json" "$runtime/hosted.json" -o root -g paperplanes
durable_write preserve /etc/systemd/system/paperplanes-server.service.d/10-hosted.conf cat <<'EOF'
[Service]
ExecStart=
ExecStart=/usr/local/bin/paperplanes server --database /var/lib/paperplanes/server/runtime.sqlite3 --token-file /etc/paperplanes/runtime-tokens.json --profiles-dir /etc/paperplanes/profiles --max-sandboxes ${MAX_SANDBOXES} --hosted-config /etc/paperplanes/hosted.json
EOF
sync -- /etc/systemd/system
systemctl daemon-reload
systemctl restart paperplanes-server
curl -fsS --retry 10 --retry-connrefused http://127.0.0.1:8080/healthz >/dev/null

setup_pilot "$credentials" "$stage" "$trust" "$3" "$authority_key"
systemctl enable --now nginx
systemctl reload nginx
# Persist nginx's enablement and the files written by Pilot setup.
sync
pilot status
