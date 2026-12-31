# shellcheck shell=bash
# Provider-neutral staging for the managed runtime and its customer TLS endpoint.

stage_managed_hosted() {
    local settings="$1" trust trust_sha origin probe_token probe_digest
    local host stage purpose bearer digest disk_mib
    trust="$(dirname -- "$settings")/hosted-trust.json"
    trust_sha="$(jq -er .hosted_trust_sha256 "$settings")" || return 1
    origin="$(jq -er .console_origin "$settings")" || return 1
    probe_token="$(jq -er .probe_token "$settings")" || return 1
    probe_digest="$(jq -er .probe_digest "$settings")" || return 1
    [[ "$trust_sha" =~ ^[a-f0-9]{64}$ && "$probe_token" =~ ^[a-f0-9]{64}$ &&
       "$probe_digest" =~ ^[a-f0-9]{64}$ && "$origin" =~ ^https://[a-z0-9.-]+(:[0-9]+)?$ ]] || return 1
    printf '%s  %s\n' "$trust_sha" "$trust" | sha256sum --check --strict --status || return 1
    host="$(jq -er '.data_origin | capture("^https://(?<name>[a-z0-9][a-z0-9.-]*[a-z0-9])$").name' "$trust")" ||
        return 1
    jq -e --argjson slots "$max_sandboxes" '
        .data_listener_enabled == true and .management_url == "http://127.0.0.1:8081" and
        .max_sandboxes == $slots and .lifecycle_token_file == "/etc/pilot/hosted-lifecycle.token" and
        .customer_delete_token_file == "/etc/pilot/hosted-customer-delete.token" and
        .trust_admin_token_file == "/etc/pilot/hosted-trust-admin.token" and
        .state_file == "/var/lib/pilot/hosted-state.json" and
        (.profiles | length > 0 and length <= 16)
    ' "$trust" >/dev/null || return 1
    local credentials=/var/lib/pilot-assess-install
    local pilot_dir=/etc/pilot
    install -d -m 0750 -o root -g pilot "$pilot_dir"
    stage="$(mktemp -d -- "$work/managed-hosted.XXXXXX")"
    for purpose in lifecycle customer-delete trust-admin operator; do
        bearer="$credentials/runtime-$purpose"
        if [[ ! -e "$bearer" ]]; then
            durable_write 0600 "$bearer" openssl rand -hex 32 || return 1
        fi
        [[ -f "$bearer" && ! -L "$bearer" && "$(stat -c '%u:%a' -- "$bearer")" == 0:600 ]] ||
            return 1
        digest="$(tr -d '\n' < "$bearer" | sha256sum | cut -d ' ' -f 1)"
        jq -n --arg sha "$digest" '[{scope:"admin",sha256:$sha}]' |
            managed_publish "$config/$purpose.tokens.json" stage_stdin_file 0640 paperplanes || return 1
        if [[ "$purpose" != operator ]]; then
            durable_install 0640 "$bearer" "$pilot_dir/hosted-$purpose.token" -g pilot || return 1
        fi
    done
    if [[ ! -e "$config/session.pkcs8" ]]; then
        openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 |
            openssl pkcs8 -topk8 -nocrypt -outform DER -out "$stage/session.pkcs8" || return 1
        durable_install 0640 "$stage/session.pkcs8" "$config/session.pkcs8" -g paperplanes || return 1
    fi

    # The runtime management API and data API stay on loopback.
    # Customer sandboxes may use the approved disk except the reserve.
    disk_mib="$(df --block-size=1M --output=size "$sandbox_dir" | tail -n 1 | tr -d ' ')" || return 1
    (( disk_mib > disk_reserve )) || return 1
    paperplanes_render_hosted_config "$trust" "$((disk_mib - disk_reserve))" |
        managed_publish "$config/hosted.json" stage_stdin_file 0640 paperplanes || return 1
    durable_write 0644 "$unit_dir/paperplanes-server.service.d/10-hosted.conf" cat <<'EOF' || return 1
[Service]
ExecStart=
ExecStart=/usr/local/bin/paperplanes server --database /var/lib/paperplanes/server/runtime.sqlite3 --token-file /etc/paperplanes/runtime-tokens.json --profiles-dir /etc/paperplanes/profiles --max-sandboxes ${MAX_SANDBOXES} --hosted-config /etc/paperplanes/hosted.json
EOF

    # Pilot refuses customer creates on a host with this file until activation.
    durable_write 0644 "$pilot_dir/datacenter-host" printf 'paperplanes.datacenter-host.v1\n' || return 1
    # A server with a Paperplanes address already runs its own proxy, which also answers the probe.
    if jq -e '.managed_address == true' "$settings" >/dev/null; then return 0; fi
    durable_write 0644 "$config/datacenter-probe.conf" cat <<EOF || return 1
location = /.well-known/paperplanes-install/$probe_token {
    default_type text/plain;
    add_header Cache-Control no-store always;
    add_header Access-Control-Allow-Origin "$origin" always;
    return 200 "$probe_digest";
}
EOF
    durable_write 0644 "$config/datacenter-proxy.conf" cat <<EOF || return 1
user www-data;
worker_processes 1;
pid /run/paperplanes-datacenter-proxy/nginx.pid;
error_log stderr warn;
events { worker_connections 256; }
http {
    client_body_temp_path /run/paperplanes-datacenter-proxy/client;
    proxy_temp_path /run/paperplanes-datacenter-proxy/proxy;
    fastcgi_temp_path /run/paperplanes-datacenter-proxy/fastcgi;
    uwsgi_temp_path /run/paperplanes-datacenter-proxy/uwsgi;
    scgi_temp_path /run/paperplanes-datacenter-proxy/scgi;
    server {
        listen 443 ssl;
$(ipv6_listener)
        server_name $host;
        if (\$host != "$host") { return 404; }
        ssl_certificate /etc/paperplanes/datacenter-tls/fullchain.pem;
        ssl_certificate_key /etc/paperplanes/datacenter-tls/privkey.pem;
        ssl_protocols TLSv1.2 TLSv1.3;
        server_tokens off;
        access_log off;
        client_max_body_size 1m;
        keepalive_requests 1000;
        keepalive_timeout 370s;
$(paperplanes_data_proxy_location)
        include /etc/paperplanes/datacenter-probe*.conf;
        location / { return 404; }
    }
}
EOF
    durable_write 0644 "$unit_dir/paperplanes-datacenter-proxy.service" cat <<'EOF' || return 1
[Unit]
Description=Paperplanes data center HTTPS proxy
After=paperplanes-server.service
Requires=paperplanes-server.service

[Service]
Type=simple
RuntimeDirectory=paperplanes-datacenter-proxy
RuntimeDirectoryMode=0755
ExecStart=/usr/sbin/nginx -c /etc/paperplanes/datacenter-proxy.conf -g 'daemon off;'
ExecReload=/usr/sbin/nginx -c /etc/paperplanes/datacenter-proxy.conf -s reload
Restart=on-failure
NoNewPrivileges=yes
LockPersonality=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes

[Install]
WantedBy=multi-user.target
EOF
}

# nginx does not start with an IPv6 listener when the kernel has IPv6 turned off.
ipv6_listener() {
    if [[ -e /proc/net/if_inet6 ]]; then echo '        listen [::]:443 ssl;'; fi
}

stage_stdin_file() {
    local staged="$1" mode="$3" group="$4"
    cat >"$staged" || return 1
    chmod "$mode" "$staged" && chgrp "$group" "$staged"
}
