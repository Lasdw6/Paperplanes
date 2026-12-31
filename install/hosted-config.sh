# shellcheck shell=bash
# The hosted settings of a data center server. Only defines functions.
#
# They repeat parts of deploy/terraform/aws/host/enroll.sh on purpose. That file is in
# the user data of AWS servers, and Terraform replaces a server when it changes.
# test_install.py compares the two.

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
