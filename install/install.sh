#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    echo "Usage: $0 --recover"
    echo "       $0 --managed-staging STAGE.json --release vVERSION --release-checksums-sha256 SHA256 --release-artifacts-dir DIRECTORY --token-config HASHES.json --profiles-dir DIRECTORY [--sleep-enabled]"
    echo "       $0 [--token-config HASHES.json] [--max-sandboxes LIMIT] [--profiles-dir DIRECTORY] [--rootfs IMAGE] [--sandbox-dir DIRECTORY] [--memory-reserve-mib MIB] [--disk-reserve-mib MIB] [--network-pool-size COUNT] [--network-setup-concurrency COUNT] [--sleep-enabled] [--release vVERSION] [--release-checksums-sha256 SHA256] [--release-artifacts-dir DIRECTORY]"
}

# Share one deadline across the index, package archive and dpkg locks.
install_packages() {
    local deadline=$((SECONDS + 600)) output remaining
    until output="$(LC_ALL=C apt-get update -qq -o APT::Update::Error-Mode=any 2>&1)"; do
        remaining=$((deadline - SECONDS))
        if [[ "$output" != *"E: Could not get lock /var/lib/apt/lists/lock. It is held by process "* ]] ||
            (( remaining <= 0 )); then
            printf '%s\n' "$output" "Could not update the package index." >&2
            return 1
        fi
        sleep "$((remaining < 3 ? remaining : 3))"
    done
    [[ -z "$output" ]] || printf '%s\n' "$output"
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

install_storage_dropins() {
    local unit_dir="$1" sandbox_dir="$2" state_dir="$3"
    local node_dropin="$unit_dir/paperplanes-node.service.d"
    local server_dropin="$unit_dir/paperplanes-server.service.d"
    install -d -m 0755 "$node_dropin" "$server_dropin"
    if [[ -n "${managed_staging:-}" ]]; then
        local sandbox_mount_unit
        sandbox_mount_unit="$(systemd-escape --path --suffix=mount "$sandbox_dir")"
        durable_write preserve "$node_dropin/storage.conf" \
            printf '[Unit]\nBindsTo=%s\nAfter=%s\n\n[Service]\nReadWritePaths=%s\n' \
            "$sandbox_mount_unit" "$sandbox_mount_unit" "$sandbox_dir" || return 1
        durable_write preserve "$server_dropin/storage.conf" \
            printf '[Unit]\nBindsTo=%s\nAfter=%s\nRequiresMountsFor=%s\n' \
            "$sandbox_mount_unit" "$sandbox_mount_unit" "$state_dir" || return 1
        sync -- "$unit_dir"
        return
    fi
    durable_write preserve "$node_dropin/storage.conf" \
        printf '[Unit]\nRequiresMountsFor=%s\n\n[Service]\nReadWritePaths=%s\n' "$sandbox_dir" "$sandbox_dir" || return 1
    local state_uuid="${4:-}"
    if [[ -z "$state_uuid" ]]; then
        durable_write preserve "$server_dropin/storage.conf" printf '[Unit]\nRequiresMountsFor=%s\n' "$state_dir" || return 1
    else
        # The state mount itself is started inside ExecStartPre so mount failures
        # count as service failures and use systemd's restart policy.
        durable_write preserve "$server_dropin/storage.conf" cat <<EOF || return 1
[Unit]
RequiresMountsFor=${state_dir%/*}
StartLimitIntervalSec=0

[Service]
Environment=PP_STATE_MOUNT_UUID=$state_uuid
ExecStartPre=+/usr/local/sbin/paperplanes-state-mount $state_dir $state_uuid
RestartSec=5s
TimeoutStartSec=35s
EOF
    fi
    sync -- "$unit_dir"
}

configured_state_uuid() {
    local entry
    entry="$(findmnt --fstab --raw --noheadings --mountpoint "$1" --output SOURCE,FSTYPE)" || return 0
    if [[ "$entry" =~ ^UUID=([[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12})[[:blank:]]ext4$ ]]; then
        printf '%s\n' "${BASH_REMATCH[1],,}"
    fi
}

install_state_mount_check() {
    local unit_dir="$1" state_dir="$2" state_uuid="$3" mount_unit device dropin
    mount_unit="$(systemd-escape --path --suffix=mount "$state_dir")"
    dropin="$unit_dir/$mount_unit.d"
    if [[ -z "$state_uuid" ]]; then
        durable_remove "$dropin/paperplanes-state-fsck.conf"
        return
    fi
    device="$(systemd-escape --path "/dev/disk/by-uuid/$state_uuid")"
    install -d -m 0755 "$dropin"
    # The stock fsck service can ignore an I/O error. Gate this mount on a
    # successful, noninteractive ext4 check, ordered after any fstab check.
    durable_write preserve "$dropin/paperplanes-state-fsck.conf" \
        printf '[Unit]\nRequires=paperplanes-state-fsck@%s.service\nAfter=paperplanes-state-fsck@%s.service\n' \
        "$device" "$device" || return 1
    sync -- "$unit_dir"
}

# shellcheck source=install/live_upgrade_helpers.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/live_upgrade_helpers.sh"

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then return 0; fi

source_dir="$(dirname -- "$(dirname -- "$(realpath -- "$0")")")"
config=/etc/paperplanes
data=/var/lib/paperplanes
state_dir="$data/server"
bin_dir=/usr/local/bin
sbin_dir=/usr/local/sbin
unit_dir=/etc/systemd/system
sysctl_dir=/etc/sysctl.d
tmpfiles_dir=/etc/tmpfiles.d
live_upgrade=0
live_upgrade_operation_id=
live_upgrade_boot_id=
live_upgrade_survivors=
live_upgrade_recovery=0
live_upgrade_swap_started=0
upgrade_backup_created=0
upgrade_backup="$data/node/upgrade-backup"
upgrade_gate="$state_dir/.paperplanes-upgrade"
upgrade_degraded="$state_dir/.paperplanes-upgrade-degraded"
handoff="$data/node/upgrade-handoff.json"

node_lock_fd=

if [[ "${1:-}" != --managed-staging && "${1:-}" != --help ]]; then
    for record in /var/lib/pilot-assess-install/{baseline,runtime-ownership}.json; do
        if [[ -e "$record" ]]; then
            echo "This is a data center install. Change it from the Console. Running this installer here would break its disk and network protection." >&2
            exit 2
        fi
    done
fi

if [[ "${1:-}" == --recover ]]; then
    if (( $# != 1 )); then usage >&2; exit 2; fi
    if (( EUID != 0 )); then echo "Run the installer as root." >&2; exit 1; fi
    if [[ ! -d "$data/node" ]]; then
        echo "No interrupted live upgrade to recover."
        exit 0
    fi
    exec {installer_lock_fd}<>"$data/node/installer.lock"
    flock "$installer_lock_fd"
    recover_interrupted_upgrade || exit $?
    exit 0
fi

rootfs=
release_artifacts_dir=
token_config=
profiles_dir=
max_sandboxes=64
sandbox_dir=
memory_reserve=
disk_reserve=
network_pool_size=
network_setup_concurrency=
sleep_enabled=
release=
release_checksums_sha256=
host_options=0
managed_staging=
while (( $# )); do
    case "$1" in
        --managed-staging)
            if (( $# < 2 )) || [[ -n "$managed_staging" || ! -f "$2" || -L "$2" ]]; then usage >&2; exit 2; fi
            managed_staging="$2"
            shift 2
            ;;
        --sleep-enabled) sleep_enabled=true; host_options=1; shift ;;
        --rootfs|--token-config|--max-sandboxes|--profiles-dir|--sandbox-dir|--memory-reserve-mib|--disk-reserve-mib|--network-pool-size|--network-setup-concurrency|--release|--release-checksums-sha256|--release-artifacts-dir)
            if (( $# < 2 )); then usage >&2; exit 2; fi
            case "$1" in
                --token-config|--max-sandboxes|--profiles-dir|--memory-reserve-mib|--disk-reserve-mib|--network-pool-size|--network-setup-concurrency)
                    host_options=1 ;;
            esac
            case "$1" in
                --rootfs) rootfs="$2" ;;
                --release-artifacts-dir) release_artifacts_dir="$2" ;;
                --token-config) token_config="$2" ;;
                --max-sandboxes) max_sandboxes="$2" ;;
                --profiles-dir) profiles_dir="$2" ;;
                --sandbox-dir) sandbox_dir="$2" ;;
                --memory-reserve-mib) memory_reserve="$2" ;;
                --disk-reserve-mib) disk_reserve="$2" ;;
                --network-pool-size) network_pool_size="$2" ;;
                --network-setup-concurrency) network_setup_concurrency="$2" ;;
                --release) release="$2" ;;
                --release-checksums-sha256) release_checksums_sha256="$2" ;;
            esac
            shift 2 ;;
        --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
if [[ -n "$release_checksums_sha256" && ( -z "$release" || ! "$release_checksums_sha256" =~ ^[0-9a-f]{64}$ ) ]]; then
    echo "Pass a lowercase SHA-256 digest with --release-checksums-sha256 and --release." >&2
    exit 2
fi
if [[ -n "$release_artifacts_dir" ]]; then
    if [[ -z "$release" || -z "$release_checksums_sha256" || ! -d "$release_artifacts_dir" || -n "$rootfs" ]]; then
        echo "Use a verified checksum digest, --release, and the bundled root filesystem with --release-artifacts-dir." >&2
        exit 2
    fi
    release_artifacts_dir="$(realpath -- "$release_artifacts_dir")"
fi
if [[ -n "$managed_staging" ]]; then
    # shellcheck source=install/managed-staging.sh
    source "$source_dir/install/managed-staging.sh"
    if [[ ! -d /var/lib/pilot-assess-install || -L /var/lib/pilot-assess-install ||
          "$(stat -c '%u:%a' /var/lib/pilot-assess-install)" != 0:700 ]]; then
        echo "Managed staging requires the root worker's protected state directory." >&2
        exit 2
    fi
    if [[ -z "$release_artifacts_dir" || -z "$token_config" || -z "$profiles_dir" ||
          ( -n "$sandbox_dir" && "$sandbox_dir" != /var/lib/paperplanes-sandboxes ) ]]; then
        echo "Managed staging requires pinned local artifacts, tokens, profiles and the standard sandbox mount." >&2
        exit 2
    fi
    clean_managed_staging
fi
managed_image=false
if [[ -z "$rootfs" ]]; then managed_image=true; fi

if [[ $EUID -ne 0 ]]; then echo "Run the installer as root." >&2; exit 1; fi
if [[ "$(uname -s):$(uname -m)" != Linux:x86_64 || ! -c /dev/kvm ]]; then
    echo "An x86-64 Linux host with usable /dev/kvm is required. Use AWS bare metal or Hetzner dedicated. Hetzner Cloud and other hosts without KVM are unsupported." >&2
    exit 1
fi
if ! python3 - <<'PY'
import fcntl
import os
with open("/dev/kvm", "rb+", buffering=0) as kvm:
    if fcntl.ioctl(kvm, 0xAE00, 0) != 12:
        raise SystemExit("unexpected KVM API version")
    os.close(fcntl.ioctl(kvm, 0xAE01, 0))
PY
then
    echo "KVM preflight failed. Check /dev/kvm access and CPU virtualization support." >&2
    exit 1
fi
if [[ ! "$max_sandboxes" =~ ^[1-9][0-9]{0,9}$ ]] || (( max_sandboxes > 4294967295 )); then
    echo "The sandbox limit must be a positive 32-bit integer." >&2
    exit 2
fi

manifest="$source_dir/images/manifest.json"
profiles_dir="${profiles_dir:-$source_dir/profiles}"
previous() {
    if [[ -f "$config/node.env" ]]; then sed -n "s/^$1=//p" "$config/node.env"; fi
}
sandbox_dir="${sandbox_dir:-$(previous SANDBOX_DIR)}"
sandbox_dir="${sandbox_dir:-/var/lib/paperplanes-sandboxes}"
memory_reserve="${memory_reserve:-$(previous MEMORY_RESERVE_MIB)}"
memory_reserve="${memory_reserve:-2048}"
disk_reserve="${disk_reserve:-$(previous DISK_RESERVE_MIB)}"
disk_reserve="${disk_reserve:-1024}"
network_pool_size="${network_pool_size:-$(previous NETWORK_POOL_SIZE)}"
network_setup_concurrency="${network_setup_concurrency:-$(previous NETWORK_SETUP_CONCURRENCY)}"
sleep_enabled="${sleep_enabled:-$(previous PP_NODE_SLEEP_ENABLED)}"
if [[ ! "$sleep_enabled" =~ ^(true|false)?$ ]]; then
    echo "PP_NODE_SLEEP_ENABLED in $config/node.env must be true or false." >&2
    exit 2
fi
if [[ -n "$network_pool_size" ]] &&
   { [[ ! "$network_pool_size" =~ ^(0|[1-9][0-9]{0,3})$ ]] || (( network_pool_size > 1024 )); }; then
    echo "Set the network pool size to an integer from 0 to 1024." >&2
    exit 2
fi
if [[ -n "$network_setup_concurrency" && ! "$network_setup_concurrency" =~ ^[1-9][0-9]{0,8}$ ]]; then
    echo "Set network setup concurrency to a positive integer of up to nine digits." >&2
    exit 2
fi
if [[ ! "$sandbox_dir" =~ ^/[a-zA-Z0-9_./-]+$ || ! -d "$sandbox_dir" ||
      ! "$memory_reserve" =~ ^[0-9]{1,9}$ || ! "$disk_reserve" =~ ^[0-9]{1,9}$ ||
      ( -n "$release" && ! "$release" =~ ^v[0-9][0-9A-Za-z.-]*$ ) ]]; then
    echo "Provide an existing absolute sandbox directory, numeric reserves in MiB, and a v* tag for release installs." >&2
    exit 2
fi
sandbox_dir="$(realpath -- "$sandbox_dir")"
if [[ -n "$managed_staging" ]] &&
   { [[ "$sandbox_dir" != /var/lib/paperplanes-sandboxes ]] ||
     ! (cd -- "$sandbox_dir" && on_approved_filesystem "$(jq -er .filesystem_uuid "$managed_staging")") ||
     ! xfs_info "$sandbox_dir" | grep -Ew 'reflink=1' >/dev/null; }; then
    echo "Stage only on the approved, directly mounted XFS filesystem with reflink enabled." >&2
    exit 2
fi
if [[ ! "$sandbox_dir" =~ ^/[a-zA-Z0-9_./-]+$ || "$(stat -c %u "$sandbox_dir")" != 0 ||
      "$(stat -c %d "$sandbox_dir")" == "$(stat -c %d "$state_dir" 2>/dev/null || stat -c %d /var/lib)" ]]; then
    echo "Mount a root-owned sandbox directory on a filesystem separate from SQLite." >&2
    exit 2
fi
if [[ ! -f "$source_dir/Cargo.lock" || ! -d "$profiles_dir" || ( -n "$rootfs" && ! -f "$rootfs" ) ]]; then
    echo "Run the installer from a complete source checkout and provide existing profile and image paths." >&2
    exit 2
fi
if [[ ! -f "$config/runtime-tokens.json" && ! -f "$token_config" ]]; then
    echo "Provide a file of runtime bearer-token hashes with --token-config." >&2
    exit 2
fi

if [[ ! -d "$data/node" ]]; then
    install -d -m 0755 "$data"
    install -d -m 0700 "$data/node"
fi
exec {installer_lock_fd}<>"$data/node/installer.lock"
flock "$installer_lock_fd"
sync -- "$data/node" "$data" "${data%/*}"
if [[ -e "$upgrade_gate" || -L "$upgrade_gate" || -e "$upgrade_backup" || -L "$upgrade_backup" ]]; then
    printf 'An unfinished live upgrade needs recovery. Run sudo bash %q --recover.\n' "$0" >&2
    exit 2
fi
for directory in "$sandbox_dir/jails" "$sandbox_dir/base-images"; do
    if [[ -L "$directory" ]]; then
        echo "Use real jail and base-image directories on the sandbox filesystem." >&2
        exit 2
    fi
done
active_jails() {
    local found
    if [[ -d "$data/node/jails/firecracker" ]]; then
        found="$(find "$data/node/jails/firecracker" -mindepth 1 -maxdepth 1 -print -quit)" || exit 2
        if [[ -n "$found" ]]; then return 0; fi
    fi
    if [[ -d "$sandbox_dir/jails" ]]; then
        found="$(find "$sandbox_dir/jails" -mindepth 2 -maxdepth 2 -type d -print -quit)" || exit 2
        [[ -n "$found" ]]
    else
        return 1
    fi
}
if [[ -n "$managed_staging" ]]; then
    for unit in paperplanes-server.service paperplanes-node.service paperplanes-node.socket; do
        state="$(systemctl show --property=ActiveState --value "$unit")" || exit 2
        if [[ "$state" != inactive && "$state" != failed ]]; then
            echo "Managed staging requires stopped runtime units." >&2
            exit 2
        fi
    done
    if active_jails; then
        echo "Managed staging requires an empty runtime." >&2
        exit 2
    fi
fi
if active_jails; then
    if [[ -z "$release" || -n "$rootfs" || "$host_options" == 1 ||
          ! -f "$data/sandbox-dir" || "$(cat -- "$data/sandbox-dir")" != "$sandbox_dir" ]]; then
        echo "Drain sandboxes before changing the host configuration or installing without a bundled release." >&2
        exit 2
    fi
    for tool in curl jq python3 zstd; do
        if ! command -v "$tool" >/dev/null; then
            echo "Install $tool before a live runtime upgrade." >&2
            exit 2
        fi
    done
    systemctl is-active --quiet paperplanes-node.service
    systemctl is-active --quiet paperplanes-server.service
    live_upgrade=1
else
    acquire_node_lock || exit 2
    if active_jails; then
        echo "Drain sandboxes with the previous runtime before upgrading a stopped node." >&2
        exit 2
    fi
fi

packages=(ca-certificates conntrack curl e2fsprogs ethtool iproute2 jq nftables openssl util-linux)
if [[ -n "$release" ]]; then
    packages+=(zstd)
else
    packages+=(build-essential musl-tools)
    if [[ -z "$rootfs" ]]; then packages+=(skopeo umoci xz-utils); fi
fi
if [[ -n "$managed_staging" ]]; then
    for package in "${packages[@]}" xfsprogs; do
        if [[ "$(dpkg-query -W -f='${db:Status-Status}' "$package" 2>/dev/null)" != installed ]]; then
            echo "Install the approved package closure before staging the runtime." >&2
            exit 2
        fi
    done
elif (( ! live_upgrade )); then
    install_packages "${packages[@]}"
fi

work="$(mktemp -d)"
staged_rootfs=
trap finish_install EXIT
trap 'echo "The installer stopped at line $LINENO." >&2 || :' ERR
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
if (( live_upgrade )); then
    id paperplanes-build >/dev/null
fi
if ! id paperplanes-build >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --shell /usr/sbin/nologin paperplanes-build
fi
chmod 0711 "$work"
build="$work/build"
install -d -m 0700 -o paperplanes-build -g paperplanes-build "$build"
as_builder() (
    cd "$build"
    runuser -u paperplanes-build -- env -i HOME="$build" PATH=/usr/bin:/bin "$@"
)
checksum_failed() {
    echo "Checksum mismatch: $1." >&2
    exit 1
}
fetch() {
    local part="$1" path="$2" url sum
    url="$(jq -er ".$part.url" "$manifest")"
    sum="$(jq -er ".$part.sha256" "$manifest")"
    as_builder curl -fsSL --retry 3 --proto '=https' "$url" -o "$path"
    printf '%s  %s\n' "$sum" "$path" | sha256sum --check --status ||
        checksum_failed "$part does not match images/manifest.json"
}
version="$(jq -er .firecracker.version "$manifest")"
if (( ! live_upgrade )); then
    if [[ -n "$managed_staging" ]]; then
        file=firecracker.tgz
        install -o paperplanes-build -g paperplanes-build -m 0600 -- "$release_artifacts_dir/$file" "$build/$file"
        sum="$(jq -er '.firecracker.sha256' "$manifest")"
        printf '%s  %s\n' "$sum" "$build/firecracker.tgz" | sha256sum --check --strict --status ||
            checksum_failed "Firecracker does not match images/manifest.json"
    else
        fetch firecracker "$build/firecracker.tgz"
    fi
    as_builder tar -xzf "$build/firecracker.tgz" -C "$build"
fi
if [[ -n "$release" ]]; then
    bin="$build"
    release_url="https://github.com/Lasdw6/Paperplanes/releases/download/$release"
    files=(paperplanes pp-guest vmlinux rootfs.ext4.zst)
    release_file() {
        local file="$1"
        if [[ -n "$release_artifacts_dir" ]]; then
            install -o paperplanes-build -g paperplanes-build -m 0600 -- "$release_artifacts_dir/$file" "$build/$file"
        else
            as_builder curl -fsSL --retry 3 --proto '=https' "$release_url/$file" -o "$build/$file"
        fi
    }
    release_file SHA256SUMS
    if [[ -n "$release_checksums_sha256" ]]; then
        printf '%s  %s\n' "$release_checksums_sha256" SHA256SUMS | as_builder sha256sum --check --strict --status - ||
            checksum_failed "SHA256SUMS for $release does not match --release-checksums-sha256"
    fi
    if grep -q '  guest-protocol$' "$build/SHA256SUMS"; then files+=(guest-protocol); fi
    if grep -q '  upgrade-compat.json$' "$build/SHA256SUMS"; then files+=(upgrade-compat.json); fi
    for file in "${files[@]}"; do
        release_file "$file"
    done
    for file in "${files[@]}"; do
        awk -v file="$file" '$2 == file {print; n++} END {if (n != 1) exit 1}' "$build/SHA256SUMS" |
            as_builder sha256sum --check --strict --status - ||
            checksum_failed "$file does not match SHA256SUMS for $release"
    done
    if [[ -z "$rootfs" ]]; then
        as_builder zstd --decompress --no-progress -o "$build/rootfs.ext4" "$build/rootfs.ext4.zst"
        rootfs="$build/rootfs.ext4"
    fi
else
    rust_toolchain="$(jq -er .rustup.toolchain "$manifest")"
    target=x86_64-unknown-linux-musl
    fetch rustup "$build/rustup-init"
    chmod 0700 "$build/rustup-init"
    mkdir "$build/source"
    cp -R -- "$source_dir/Cargo.toml" "$source_dir/Cargo.lock" "$source_dir/rust-toolchain.toml" \
        "$source_dir/crates" "$source_dir/profiles" "$build/source"
    chown -R paperplanes-build:paperplanes-build "$build/source"
    echo "Building static runtime and guest binaries with Rust $rust_toolchain"
    builder_home="$(getent passwd paperplanes-build | cut -d: -f6)"
    rust_env=("HOME=$builder_home" "CARGO_HOME=$build/cargo" "RUSTUP_HOME=$build/rustup")
    as_builder env "${rust_env[@]}" "$build/rustup-init" -y --no-modify-path --profile minimal \
        --default-toolchain "$rust_toolchain" --target "$target"
    as_builder env "${rust_env[@]}" CC_x86_64_unknown_linux_musl=musl-gcc \
        "$build/cargo/bin/cargo" +"$rust_toolchain" build --locked --release \
        --manifest-path "$build/source/Cargo.toml" --target-dir "$build/target" \
        --target "$target" -p paperplanes -p pp-guest
    bin="$build/target/$target/release"
    fetch kernel "$build/vmlinux"
    if [[ -z "$rootfs" ]]; then
        image="$(jq -er .rootfs.oci "$manifest")"
        as_builder skopeo --override-os linux --override-arch amd64 copy "docker://$image" "oci:$build/image:rootfs"
        fetch nodejs "$build/node.tar.xz"
        PAPERPLANES_OCI_LAYOUT="$build/image" bash "$source_dir/images/build-rootfs.sh" \
            "$bin/pp-guest" "$work/rootfs.ext4" "$build/node.tar.xz"
        rootfs="$work/rootfs.ext4"
    fi
fi

if "$managed_image"; then
    if [[ -f "$build/guest-protocol" ]]; then
        guest_protocol="$(cat "$build/guest-protocol")"
    elif [[ -z "$release" ]]; then
        guest_protocol="$(as_builder "$bin/pp-guest" --protocol-version)"
    else
        # Legacy releases bundled generation 4 before publishing the marker.
        guest_protocol=4
    fi
    if [[ ! "$guest_protocol" =~ ^[1-9][0-9]*$ ]]; then
        echo "The bundled guest image needs a valid protocol generation." >&2
        exit 2
    fi
fi

if (( live_upgrade )); then
    # Use the same root-owned runtime for the probe and the eventual swap.
    candidate="$work/candidate"
    install -d -m 0711 "$candidate"
    install -m 0555 "$bin/paperplanes" "$bin/pp-guest" "$candidate/"
    install -m 0600 "$build/vmlinux" "$build/guest-protocol" "$build/upgrade-compat.json" "$candidate/"
    for file in paperplanes pp-guest vmlinux guest-protocol upgrade-compat.json; do
        awk -v file="$file" '$2 == file {print; n++} END {if (n != 1) exit 1}' "$build/SHA256SUMS" |
            (cd "$candidate" && sha256sum --check --strict --status -) ||
            checksum_failed "$file does not match SHA256SUMS for $release"
    done
    bin="$candidate"
    verify_live_compat
else
    if ! id paperplanes >/dev/null 2>&1; then
        useradd --system --user-group --no-create-home --shell /usr/sbin/nologin paperplanes
    fi
    if ! getent group paperplanes-node >/dev/null; then
        groupadd --system paperplanes-node
    fi
    install -d -m 0755 "$data" "$data/assets" "$sandbox_dir/base-images"
    install -d -m 0700 "$data/node"
    sync -- "$data" "$sandbox_dir"
    state_uuid=
    if [[ -z "$managed_staging" ]]; then
        state_uuid="$(configured_state_uuid "$state_dir")"
        durable_install 0750 "$source_dir/install/state-mount.sh" "$sbin_dir/paperplanes-state-mount"
        install_state_mount_check "$unit_dir" "$state_dir" "$state_uuid"
    fi
    if [[ -n "$state_uuid" ]]; then
        # Prepare and verify the dedicated filesystem before changing ownership.
        durable_install 0644 "$source_dir/install/paperplanes-state-fsck@.service" "$unit_dir/paperplanes-state-fsck@.service"
        systemctl daemon-reload
        bash "$source_dir/install/state-mount.sh" "$state_dir" "$state_uuid"
    fi
    if [[ -n "$managed_staging" && -L "$config" ]]; then
        echo "Managed staging requires a real configuration directory." >&2
        exit 2
    fi
    if [[ -n "$managed_staging" && -d "$config" ]]; then
        install -d -m 0750 -o paperplanes -g paperplanes "$state_dir"
        managed_config_profiles "$config"
        sync -- "$state_dir" "$data" "$config" "${config%/*}"
    else
        install -d -m 0750 -o paperplanes -g paperplanes "$state_dir"
        install -d -m 0750 -g paperplanes "$config" "$config/profiles"
        sync -- "$state_dir" "$data" "$config" "${config%/*}"
    fi
    durable_install 0755 "$bin/paperplanes" "$bin_dir/paperplanes"
    durable_install 0755 "$build/release-$version-x86_64/firecracker-$version-x86_64" "$bin_dir/firecracker"
    durable_install 0755 "$build/release-$version-x86_64/jailer-$version-x86_64" "$bin_dir/jailer"
    durable_install 0644 "$build/vmlinux" "$data/assets/linux-x86_64.vmlinux"
    if [[ -z "$managed_staging" ]]; then
        find "$sandbox_dir/base-images" -maxdepth 1 -type f -uid 0 -name '.rootfs.??????' -delete
    fi
fi
staged_rootfs="$(mktemp -- "$sandbox_dir/base-images/.rootfs.XXXXXX")"
cp --reflink=auto --sparse=always -- "$rootfs" "$staged_rootfs"
chmod 0444 "$staged_rootfs"
sync -- "$staged_rootfs"
read -r base_digest _ < <(sha256sum -- "$staged_rootfs")
if [[ ! "$base_digest" =~ ^[0-9a-f]{64}$ ]]; then
    echo "Could not compute the base image SHA-256." >&2
    exit 1
fi
base_image="$sandbox_dir/base-images/agent-rootfs-$base_digest.ext4"
verified_base=
if (( live_upgrade )); then
    upgrade_paths=(
        "$state_dir/runtime.sqlite3"
        "$bin_dir/paperplanes"
        "$data/assets/agent-rootfs.ext4"
        "$data/assets/upgrade-compat.json"
        "$data/release"
    )
    if [[ ! -e "$base_image" && ! -L "$base_image" ]]; then
        upgrade_paths+=("$base_image")
    else
        if ! verified_base="$(verify_rootfs_base "$base_image" "$base_digest" while-serving)"; then
            echo "The existing content-addressed base image failed validation." >&2
            exit 1
        fi
    fi
    prepare_live_upgrade_swap
fi
if [[ -n "$managed_staging" ]]; then
    managed_ownership publish "$staged_rootfs" "$base_image"
elif [[ -e "$base_image" || -L "$base_image" ]]; then
    if ! validate_rootfs_base "$base_image" "$base_digest" "$verified_base"; then
        echo "The existing content-addressed base image failed validation." >&2
        exit 1
    fi
    sync -- "$base_image"
elif [[ -n "$verified_base" ]]; then
    # The backup was planned for an existing base. Do not create an untracked path.
    echo "The verified content-addressed base image disappeared during the upgrade." >&2
    exit 1
else
    # Publish without overwriting a content-addressed file.
    ln -- "$staged_rootfs" "$base_image"
fi
rm -f -- "$staged_rootfs"
staged_rootfs=
sync -- "$sandbox_dir/base-images"
if [[ -n "$managed_staging" ]]; then
    managed_publish "$data/assets/agent-rootfs.ext4" stage_managed_symlink "$base_image"
else
    # GNU ln replaces an existing destination with an atomic rename.
    ln -sfnT -- "$base_image" "$data/assets/agent-rootfs.ext4"
    sync -- "$data/assets"
fi
if [[ -f "${candidate:-$build}/upgrade-compat.json" ]]; then
    durable_install 0644 "${candidate:-$build}/upgrade-compat.json" "$data/assets/upgrade-compat.json"
else
    durable_remove "$data/assets/upgrade-compat.json"
fi
if (( live_upgrade )); then
    durable_write 0644 "$data/release" printf '%s\n' "$release"
    durable_install 0755 "$bin/paperplanes" "$bin_dir/paperplanes"
    release_node_lock
    systemctl start --no-block paperplanes-node.socket paperplanes-node.service paperplanes-server.service
    commit_live_upgrade
    exit 0
fi
if "$managed_image"; then
    durable_write preserve "$data/assets/agent-rootfs.pp-guest" printf '%s\n' "$guest_protocol"
else
    durable_remove "$data/assets/agent-rootfs.pp-guest"
fi

if [[ -n "$token_config" ]]; then
    jq -e 'type == "array" and length > 0 and all(.[]; (keys == ["scope","sha256"]) and (.scope | IN("read","operate","admin")) and (.sha256 | test("^[[:xdigit:]]{64}$"))) and ([.[].sha256 | ascii_downcase] | length == (unique | length))' \
        "$token_config" >/dev/null || { echo "The token file is not a valid list of scopes and hashes." >&2; exit 2; }
    durable_install 0640 "$token_config" "$config/runtime-tokens.json" -g paperplanes
fi
if [[ ! -f "$config/node.token" ]]; then
    openssl rand -hex 32 > "$work/node.token"
    durable_install 0640 "$work/node.token" "$config/node.token" -g paperplanes
fi
if [[ ! -f "$config/server.env" ]]; then
    durable_write preserve "$config/server.env" printf 'MAX_SANDBOXES=%s\n' "$max_sandboxes"
fi
node_network_args=()
if [[ -n "$network_pool_size" ]]; then
    node_network_args+=("--network-pool-size=$network_pool_size")
fi
if [[ -n "$network_setup_concurrency" ]]; then
    node_network_args+=("--network-setup-concurrency=$network_setup_concurrency")
fi
write_node_env() {
    printf 'SANDBOX_DIR=%s\nMEMORY_RESERVE_MIB=%s\nDISK_RESERVE_MIB=%s\n' \
        "$sandbox_dir" "$memory_reserve" "$disk_reserve" &&
    printf 'NETWORK_POOL_SIZE=%s\nNETWORK_SETUP_CONCURRENCY=%s\n' \
        "$network_pool_size" "$network_setup_concurrency" &&
    printf 'NODE_NETWORK_ARGS="%s"\n' "${node_network_args[*]}" &&
    if [[ -n "$sleep_enabled" ]]; then printf 'PP_NODE_SLEEP_ENABLED=%s\n' "$sleep_enabled"; fi
}
durable_write preserve "$config/node.env" write_node_env
install_storage_dropins "$unit_dir" "$sandbox_dir" "$state_dir" "$state_uuid"
for profile in "$profiles_dir"/*.json; do
    target="$config/profiles/$(basename -- "$profile")"
    if [[ ! -e "$target" ]]; then durable_install 0640 "$profile" "$target" -g paperplanes; fi
done

if [[ -n "$managed_staging" ]]; then
    for unit in paperplanes-server.service paperplanes-node.service paperplanes-node.socket; do
        durable_install 0644 "$source_dir/install/$unit" "$unit_dir/$unit"
    done
else
    install -d -m 0755 "$sysctl_dir"
    durable_write preserve "$sysctl_dir/90-paperplanes-forwarding.conf" printf 'net.ipv4.ip_forward = 1\n'
    sync -- "${sysctl_dir%/*}"
    sysctl -q -p "$sysctl_dir/90-paperplanes-forwarding.conf"
    for unit in "$source_dir"/install/*.service "$source_dir/install/paperplanes-node.socket" \
        "$source_dir/install/paperplanes-host-ops.timer" "$source_dir"/deploy/terraform/aws/host/paperplanes-spot.{service,timer}; do
        durable_install 0644 "$unit" "$unit_dir/${unit##*/}"
    done
    durable_install 0750 "$source_dir/deploy/terraform/aws/host/spot.sh" "$sbin_dir/paperplanes-spot"
fi
durable_install 0644 "$source_dir/install/paperplanes-tmpfiles.conf" "$tmpfiles_dir/paperplanes.conf"
durable_write 0644 "$data/sandbox-dir" printf '%s\n' "$sandbox_dir"
if [[ -n "$release" ]]; then
    durable_write 0644 "$data/release" printf '%s\n' "$release"
else
    durable_remove "$data/release"
fi
if [[ -n "$managed_staging" ]]; then
    # shellcheck source=install/hosted-config.sh
    source "$source_dir/install/hosted-config.sh"
    # shellcheck source=install/datacenter-hosted.sh
    source "$source_dir/install/datacenter-hosted.sh"
    stage_managed_hosted "$managed_staging"
    release_node_lock
    exit 0
fi
durable_install 0750 "$source_dir/install/uninstall.sh" "$sbin_dir/paperplanes-uninstall"
durable_install 0750 "$source_dir/install/host-ops.py" "$sbin_dir/paperplanes-host-ops"
for helper in upgrade_compat.py upgrade_node.py release_statement.py; do
    durable_install 0644 "$source_dir/install/$helper" "$sbin_dir/$helper"
done
systemd-tmpfiles --create "$tmpfiles_dir/paperplanes.conf"
systemctl daemon-reload
with_handoff_lock durable_remove "$handoff"
release_node_lock
systemctl enable --now paperplanes-node.socket paperplanes-node.service paperplanes-server.service
# Persist the symlinks systemctl enable creates for boot.
sync -- "$unit_dir/multi-user.target.wants" "$unit_dir/sockets.target.wants" "$unit_dir"
