#!/usr/bin/env bash
set -eEuo pipefail
umask 077

# Explain a failed setup in the log. Cloud-init itself only says that a script failed.
step='prepare the setup' failed_line='' finished='' stage=''
trap 'note_line "$LINENO"' ERR
trap explain_exit EXIT

# Keep the first line of this script that failed, also if a function failed inside it.
note_line() {
    local calls=$(( ${#BASH_LINENO[@]} - 2 ))
    (( calls == 0 )) || set -- "${BASH_LINENO[calls]}"
    failed_line="${failed_line:-$1}"
}

fail() {
    note_line 0
    printf '%s\n' "$1" >&2
    exit 1
}

# Service logs can hold text from elsewhere, so hide anything that looks like a secret.
hide_secrets() {
    LC_ALL=C sed -E \
        -e 's/[[:cntrl:]]/ /g' \
        -e '/-----BEGIN /,/-----END /c\[hidden]' \
        -e 's#(https?://)[^/@[:space:]]+@#\1[hidden]@#Ig' \
        -e 's#(https?://[^?[:space:]"]+)\?[^[:space:]"]+#\1?[hidden]#Ig' \
        -e 's/\b(bearer|basic)[[:space:]]+[^[:space:]"]+/\1 [hidden]/Ig' \
        -e 's/((token|secret|passw(or)?d|credentials?|signature|api_?-?key|access_?-?key(_?id)?|private_?-?key)[^[:space:]:=]{0,20}[:=][[:space:]]*)("[^"]*"|[^[:space:],]+)/\1[hidden]/Ig' \
        -e 's/\b(AKIA|ASIA)[A-Z0-9]{12,}|\beyJ[A-Za-z0-9_.-]{20,}|[A-Za-z0-9+=_-]{48,}|[A-Za-z0-9+/=_-]{100,}/[hidden]/g' \
        -e 's#(^|[[:space:]"])[A-Za-z0-9+/]{40,}={0,2}($|[[:space:]",])#\1[hidden]\2#g'
}

explain_exit() {
    local status=$? unit units='paperplanes-node paperplanes-server'
    trap - EXIT ERR
    set +eE
    [[ -z "$stage" ]] || rm -rf -- "$stage"
    [[ -z "$finished" ]] || exit "$status"
    # Inside this service the same lines are already in this log.
    grep -qs cloud-final /proc/self/cgroup || units+=' cloud-final'
    {
        echo '--- Setup failed. State of this server:'
        timeout 1 df -h -x tmpfs -x devtmpfs -x squashfs
        free -m
        timeout 1 systemctl --failed --plain --no-legend --no-pager
        for unit in $units; do
            echo "--- Last log lines of $unit:"
            timeout 2 journalctl -b -u "$unit" -n 200 --no-pager -q | hide_secrets | tail -n 15 | cut -c 1-250
        done
        (( status )) || echo 'The setup was stopped before it finished.'
        # Keep this line last. The fleet manager reads the step from it.
        printf 'Setup failed at step "%s" (line %s, exit %s).\n' "$step" "${failed_line:-unknown}" "$status"
    } >&2
    exit "$(( status ? status : 1 ))"
}

config=/etc/paperplanes-bootstrap.json
credentials=/var/lib/paperplanes-bootstrap
mountpoint=/var/lib/paperplanes-sandboxes
# shellcheck source=deploy/terraform/aws/host/durable_files.sh
source /usr/local/lib/paperplanes/durable_files.sh
# shellcheck source=deploy/terraform/aws/host/ebs-device.sh
source /usr/local/lib/paperplanes/ebs-device.sh

# Apt waits for dpkg locks itself. Retry its separate package archive lock here.
install_packages() {
    local deadline=$((SECONDS + 600)) output remaining
    while :; do
        remaining=$((deadline - SECONDS))
        if output="$(LC_ALL=C DEBIAN_FRONTEND=noninteractive apt-get \
            -o DPkg::Lock::Timeout="$((remaining > 0 ? remaining : 0))" install -y --no-install-recommends "$@" 2>&1)"; then
            [[ -z "$output" ]] || printf '%s\n' "$output"
            return 0
        fi
        remaining=$((deadline - SECONDS))
        if [[ "$output" != *"E: Could not get lock /var/cache/apt/archives/lock. It is held by process "* ]] ||
            (( remaining <= 0 )); then
            printf '%s\n' "$output" "Could not install the packages." >&2
            return 1
        fi
        sleep "$((remaining < 3 ? remaining : 3))"
    done
}

step='install packages'
# Use the signed Ubuntu archives over HTTPS in both guest egress modes.
apt_sources=/etc/apt/sources.list.d/ubuntu.sources
durable_write preserve "$apt_sources" sed -E \
    -e 's#http://([a-z0-9-]+\.)?ec2\.archive\.ubuntu\.com/#https://archive.ubuntu.com/#g' \
    -e 's#http://(archive|security)\.ubuntu\.com/#https://\1.ubuntu.com/#g' \
    "$apt_sources"
# A new private subnet starts with local routes only. Terraform can launch
# this instance while AWS provisions NAT and associates its route table.
# Allow the provider's ten-minute NAT creation timeout and route association.
apt_deadline=$((SECONDS + 660))
until apt-get update -qq -o APT::Update::Error-Mode=any -o Acquire::Retries=0 -o Acquire::https::Timeout=10; do
    if (( SECONDS >= apt_deadline )); then
        fail 'Could not refresh the signed Ubuntu package index during host bootstrap.'
    fi
    sleep 3
done
install_packages ca-certificates curl git jq nginx nvme-cli openssl xfsprogs
step='start the AWS agent'
if systemctl cat snap.amazon-ssm-agent.amazon-ssm-agent.service >/dev/null 2>&1; then
    systemctl enable --now snap.amazon-ssm-agent.amazon-ssm-agent.service
else
    systemctl enable --now amazon-ssm-agent.service
fi
sync

step='set up Spot notices'
if jq -e '.spot_log_group != null' "$config" >/dev/null; then
    install_packages unzip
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

step='prepare the sandbox volume'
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
    [[ -b "$disk" && "$(lsblk -nr -o TYPE "$disk")" == disk ]] ||
        fail 'The EC2 sandbox volume did not appear within a minute.'
    actual_bytes="$(blockdev --getsize64 "$disk")"
    expected_bytes=$(( $(jq -er .sandbox_gib "$config") * 1024 * 1024 * 1024 ))
    [[ "$actual_bytes" == "$expected_bytes" ]] ||
        fail "The EC2 sandbox volume has $actual_bytes bytes instead of $expected_bytes."
    signature="$(wipefs --noheadings --output TYPE "$disk")"
    if [[ -z "$signature" ]]; then
        mkfs.xfs -m reflink=1 "$disk"
    elif [[ "$signature" != xfs ]]; then
        fail 'The EC2 sandbox volume has an unexpected filesystem signature.'
    fi
    install -d -m 0755 "$mountpoint"
    sync -- "${mountpoint%/*}"
    uuid="$(blkid -s UUID -o value "$disk")"
    entry="UUID=$uuid $mountpoint xfs defaults 0 0"
    if grep -qF " $mountpoint " /etc/fstab; then
        grep -qxF "$entry" /etc/fstab || fail "/etc/fstab has another entry for $mountpoint."
    else
        durable_write preserve /etc/fstab append_fstab_entry "$entry"
    fi
    mount "$mountpoint"
fi

step='download Pilot'
stage="$(mktemp -d)"
pilot_tag="$(jq -er .pilot.tag "$config")"
pilot_sha="$(jq -er .pilot.archive_sha256 "$config")"
runtime_tag="$(jq -er .runtime.tag "$config")"
runtime_commit="$(jq -er .runtime.commit "$config")"
installer_commit="$(jq -er '.runtime.installer_commit // .runtime.commit' "$config")"
runtime_sha="$(jq -er .runtime.checksums_sha256 "$config")"
archive="$stage/pilot-linux-x86_64.tar.gz"
curl -fsSL --retry 3 --proto '=https' \
    "https://github.com/Lasdw6/paperplanes-pilot/releases/download/$pilot_tag/pilot-linux-x86_64.tar.gz" -o "$archive"
printf '%s  %s\n' "$pilot_sha" "$archive" | sha256sum --check --status ||
    fail 'The Pilot archive does not match its pinned digest.'
tar -xzf "$archive" -C "$stage"
"$stage/pilot-linux-x86_64/pilot" setup --help | grep -F -- --hosted-enrollment-sha256 >/dev/null ||
    fail 'This Pilot release does not run here or is too old for hosted enrollment.'

step='download the runtime'
git -c advice.detachedHead=false clone --depth 1 --branch "$runtime_tag" \
    https://github.com/Lasdw6/Paperplanes.git "$stage/runtime"
test "$(git -C "$stage/runtime" rev-parse HEAD)" = "$runtime_commit" ||
    fail 'The runtime tag does not point to its pinned commit.'
guest_egress="$(jq -er '.guest_egress // "runtime-profile"' "$config")"
case "$guest_egress" in
    runtime-profile) ;;
    internet)
        if ! git -C "$stage/runtime" show "$runtime_commit:contracts/profile/v0/profile.schema.json" |
            jq -e '."$defs".EgressMode.enum | index("internet") != null' >/dev/null; then
            fail 'Sandbox internet requires a runtime release that supports internet profiles.'
        fi
        # Verify the bundled image before the installer can save profiles or start the runtime.
        release_url="https://github.com/Lasdw6/Paperplanes/releases/download/$runtime_tag"
        curl -fsSL --retry 3 --proto '=https' "$release_url/SHA256SUMS" -o "$stage/SHA256SUMS"
        if ! printf '%s  %s\n' "$runtime_sha" "$stage/SHA256SUMS" | sha256sum --check --strict --status; then
            fail 'The runtime release checksums do not match the pinned digest.'
        fi
        if ! curl -fsSL --retry 3 --proto '=https' "$release_url/guest-protocol" -o "$stage/guest-protocol" ||
            ! awk '$2 == "guest-protocol" {print; n++} END {if (n != 1) exit 1}' "$stage/SHA256SUMS" |
                (cd "$stage" && sha256sum --check --strict --status -) ||
            ! [[ $(<"$stage/guest-protocol") =~ ^([7-9]|[1-9][0-9]+)$ ]]; then
            fail 'Sandbox internet requires a verified guest image that supports public DNS.'
        fi
        ;;
    *) fail 'Unknown sandbox egress mode.' ;;
esac
if [[ "$installer_commit" != "$runtime_commit" ]]; then
    git -C "$stage/runtime" fetch --depth 1 origin "$installer_commit"
    git -C "$stage/runtime" checkout --detach FETCH_HEAD
    test "$(git -C "$stage/runtime" rev-parse HEAD)" = "$installer_commit" ||
        fail 'The downloaded installer is not at its pinned commit.'
fi

step='prepare the settings'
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
slots="$(jq -er .max_sandboxes "$config")"
# The API stores the profiles at its first start and refuses changed ones later.
# So they must be complete before the installer starts it.
profile_dir="$stage/host-profiles"
install -d -m 0700 "$profile_dir"
cp -- "$stage/runtime/profiles/"*.json "$profile_dir/"
if [[ "$guest_egress" = internet ]]; then
    jq '.egress = {"mode":"internet","allowlist":[]}' "$stage/runtime/profiles/agent.json" > "$profile_dir/agent.json"
fi
if [[ "$(jq -r '.pin_agent_capacity // false' "$config")" == true ]]; then
    jq -e --argjson slots "$slots" '
      if .id == "agent" and .start.mode == "warm" and
        .resources.vcpu == 1 and .resources.memory_mb == 1024 and .resources.disk_mb == 4096
      then .admission.max_per_node = $slots | .start.pool_size = ([$slots, 2] | min)
      else error("the pinned agent profile differs from the capacity catalog")
      end
    ' "$profile_dir/agent.json" > "$stage/agent.json"
    mv -- "$stage/agent.json" "$profile_dir/agent.json"
fi
step='install the runtime'
bash "$stage/runtime/install/install.sh" --release "$runtime_tag" \
    --release-checksums-sha256 "$runtime_sha" --token-config "$stage/tokens.json" \
    --max-sandboxes "$slots" --profiles-dir "$profile_dir"
paperplanes server --help | grep -F -- --hosted-config >/dev/null ||
    fail 'This runtime release does not run here or has no hosted mode.'
step='finish the setup'
durable_install 0755 "$stage/pilot-linux-x86_64/pilot" /usr/local/bin/pilot
durable_remove /etc/nginx/sites-enabled/default
systemctl disable --now nginx
sync
durable_write preserve "$credentials/ready" :
finished=1
