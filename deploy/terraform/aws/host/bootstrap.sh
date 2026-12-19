#!/usr/bin/env bash
set -euo pipefail
umask 077

config=/etc/paperplanes-bootstrap.json
credentials=/var/lib/paperplanes-bootstrap
mountpoint=/var/lib/paperplanes-sandboxes
# shellcheck source=deploy/terraform/aws/host/durable_files.sh
source /usr/local/lib/paperplanes/durable_files.sh
# shellcheck source=deploy/terraform/aws/host/ebs-device.sh
source /usr/local/lib/paperplanes/ebs-device.sh

image_cache=/opt/paperplanes-image
image_manifest_sha=$(python3 -c 'import json, sys; print((json.load(open(sys.argv[1])).get("runtime_image") or {}).get("manifest_sha256", ""))' "$config")
if [[ -n "$image_manifest_sha" ]]; then
    printf '%s  %s\n' "$image_manifest_sha" "$image_cache/manifest.json" | sha256sum --check --strict --status
    jq -e --slurpfile configuration "$config" '
        .format == "paperplanes.runtime-image.v1" and .runtime == $configuration[0].runtime and .pilot == $configuration[0].pilot
        and $configuration[0].spot_log_group == null
    ' "$image_cache/manifest.json" >/dev/null
else
    # The security group allows only outbound TLS. Use the signed Ubuntu archives over HTTPS.
    apt_sources=/etc/apt/sources.list.d/ubuntu.sources
    durable_write preserve "$apt_sources" sed -E \
        -e 's#http://([a-z0-9-]+\.)?ec2\.archive\.ubuntu\.com/#https://archive.ubuntu.com/#g' \
        -e 's#http://(archive|security)\.ubuntu\.com/#https://\1.ubuntu.com/#g' \
        "$apt_sources"
    # A new private subnet starts with local routes only. Terraform can launch
    # this instance while AWS provisions NAT and associates its route table.
    apt_deadline=$((SECONDS + 660))
    until apt-get update -qq -o APT::Update::Error-Mode=any -o Acquire::Retries=0 -o Acquire::https::Timeout=10; do
        if (( SECONDS >= apt_deadline )); then
            echo 'Could not refresh the signed Ubuntu package index during host bootstrap.' >&2
            exit 1
        fi
        sleep 3
    done
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl git jq nginx nvme-cli openssl xfsprogs
fi
if systemctl cat snap.amazon-ssm-agent.amazon-ssm-agent.service >/dev/null 2>&1; then
    systemctl enable --now snap.amazon-ssm-agent.amazon-ssm-agent.service
else
    systemctl enable --now amazon-ssm-agent.service
fi
sync

if jq -e '.spot_log_group != null' "$config" >/dev/null; then
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends unzip
    # shellcheck source=deploy/terraform/aws/host/aws-cli.sh
    source /usr/local/lib/paperplanes/aws-cli.sh
    install_aws_cli_v2
    # Cloud-init provides the Spot units before running the bootstrap.
    sync -- /etc/systemd/system/paperplanes-spot.{service,timer} /etc/systemd/system
    systemctl daemon-reload
    systemctl enable --now paperplanes-spot.timer
    sync -- /etc/systemd/system/timers.target.wants /etc/systemd/system
fi

append_fstab_entry() {
    cat /etc/fstab && printf '%s\n' "$1"
}

if ! mountpoint -q "$mountpoint"; then
    disk=
    # Nitro enumerates disks in arbitrary order. Match the EBS mapping, not the Linux name.
    for _ in $(seq 1 30); do
        for node in /dev/nvme*n1; do
            [[ -b "$node" && "$(lsblk -dn -o MODEL "$node")" == "Amazon Elastic Block Store"* ]] || continue
            if nvme id-ctrl --raw-binary "$node" | is_sandbox_ebs; then
                disk="$node"
                break
            fi
        done
        [[ -z "$disk" ]] || break
        sleep 2
    done
    [[ -b "$disk" && "$(lsblk -nr -o TYPE "$disk")" == disk ]]
    expected_bytes=$(( $(jq -er .sandbox_gib "$config") * 1024 * 1024 * 1024 ))
    [[ "$(blockdev --getsize64 "$disk")" == "$expected_bytes" ]]
    signature="$(wipefs --noheadings --output TYPE "$disk")"
    if [[ -z "$signature" ]]; then
        mkfs.xfs -m reflink=1 "$disk"
    elif [[ "$signature" != xfs ]]; then
        echo "The EC2 sandbox volume has an unexpected filesystem signature." >&2
        exit 1
    fi
    install -d -m 0755 "$mountpoint"
    sync -- "${mountpoint%/*}"
    uuid="$(blkid -s UUID -o value "$disk")"
    entry="UUID=$uuid $mountpoint xfs defaults 0 0"
    if grep -qF " $mountpoint " /etc/fstab; then
        grep -qxF "$entry" /etc/fstab
    else
        durable_write preserve /etc/fstab append_fstab_entry "$entry"
    fi
    mount "$mountpoint"
fi

stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
pilot_tag="$(jq -er .pilot.tag "$config")"
pilot_sha="$(jq -er .pilot.archive_sha256 "$config")"
runtime_tag="$(jq -er .runtime.tag "$config")"
runtime_commit="$(jq -er .runtime.commit "$config")"
installer_commit="$(jq -er '.runtime.installer_commit // .runtime.commit' "$config")"
runtime_sha="$(jq -er .runtime.checksums_sha256 "$config")"
archive="$stage/pilot-linux-x86_64.tar.gz"
installer_args=()
if [[ -n "$image_manifest_sha" ]]; then
    archive="$image_cache/pilot-linux-x86_64.tar.gz"
    source_archive="$image_cache/installer.tar"
    printf '%s  %s\n' "$(jq -er .installer_sha256 "$image_cache/manifest.json")" "$source_archive" |
        sha256sum --check --strict --status
    mkdir "$stage/runtime"
    tar -xf "$source_archive" -C "$stage/runtime"
    installer_args=(--offline --release-artifacts-dir "$image_cache/release")
else
    curl -fsSL --retry 3 --proto '=https' \
        "https://github.com/Lasdw6/paperplanes-pilot/releases/download/$pilot_tag/pilot-linux-x86_64.tar.gz" -o "$archive"
    git -c advice.detachedHead=false clone --depth 1 --branch "$runtime_tag" \
        https://github.com/Lasdw6/Paperplanes.git "$stage/runtime"
    test "$(git -C "$stage/runtime" rev-parse HEAD)" = "$runtime_commit"
    if [[ "$installer_commit" != "$runtime_commit" ]]; then
        git -C "$stage/runtime" fetch --depth 1 origin "$installer_commit"
        git -C "$stage/runtime" checkout --detach FETCH_HEAD
        test "$(git -C "$stage/runtime" rev-parse HEAD)" = "$installer_commit"
    fi
fi
printf '%s  %s\n' "$pilot_sha" "$archive" | sha256sum --check --status
tar -xzf "$archive" -C "$stage"
"$stage/pilot-linux-x86_64/pilot" setup --help | grep -F -- --hosted-enrollment-sha256 >/dev/null

install -d -m 0700 "$credentials"
sync -- "${credentials%/*}"
for scope in operate admin; do
    if [[ ! -s "$credentials/$scope" ]]; then
        durable_write 0600 "$credentials/$scope" openssl rand -hex 32
    fi
done
token_digest() {
    tr -d '\n' < "$1" | sha256sum | cut -d ' ' -f 1
}
jq -n --arg operate "$(token_digest "$credentials/operate")" \
    --arg admin "$(token_digest "$credentials/admin")" \
    '[{scope:"operate",sha256:$operate},{scope:"admin",sha256:$admin}]' > "$stage/tokens.json"

# Also make systemd refuse to start the node if the separate mount is unavailable.
node_dropin=/etc/systemd/system/paperplanes-node.service.d
install -d -m 0755 "$node_dropin"
durable_write preserve "$node_dropin/10-sandbox-mount.conf" printf '[Unit]\nRequiresMountsFor=%s\n' "$mountpoint"
# Apply the node FD budget even when the runtime release predates the unit setting.
durable_write preserve "$node_dropin/20-fd-budget.conf" printf '[Service]\nLimitNOFILE=65536\n'
sync -- /etc/systemd/system
bash "$stage/runtime/install/install.sh" --release "$runtime_tag" \
    --release-checksums-sha256 "$runtime_sha" --token-config "$stage/tokens.json" \
    --max-sandboxes "$(jq -er .max_sandboxes "$config")" "${installer_args[@]}"
paperplanes server --help | grep -F -- --hosted-config >/dev/null
durable_install 0755 "$stage/pilot-linux-x86_64/pilot" /usr/local/bin/pilot
durable_remove /etc/nginx/sites-enabled/default
systemctl disable --now nginx
sync
durable_write preserve "$credentials/ready" :
