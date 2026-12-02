#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    echo "Usage: $0 [--token-config HASHES.json] [--max-sandboxes LIMIT] [--profiles-dir DIRECTORY] [--rootfs IMAGE]"
}

rootfs=
token_config=
profiles_dir=
max_sandboxes=64
while (( $# )); do
    case "$1" in
        --rootfs|--token-config|--max-sandboxes|--profiles-dir)
            if (( $# < 2 )); then usage >&2; exit 2; fi
            case "$1" in
                --rootfs) rootfs="$2" ;;
                --token-config) token_config="$2" ;;
                --max-sandboxes) max_sandboxes="$2" ;;
                --profiles-dir) profiles_dir="$2" ;;
            esac
            shift 2 ;;
        --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done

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

source_dir="$(dirname -- "$(dirname -- "$(realpath -- "$0")")")"
manifest="$source_dir/images/manifest.json"
profiles_dir="${profiles_dir:-$source_dir/profiles}"
config=/etc/paperplanes
data=/var/lib/paperplanes
if [[ ! -f "$source_dir/Cargo.lock" || ! -d "$profiles_dir" || ( -n "$rootfs" && ! -f "$rootfs" ) ]]; then
    echo "Run the installer from a complete source checkout and provide existing profile and image paths." >&2
    exit 2
fi
if [[ ! -f "$config/runtime-tokens.json" && ! -f "$token_config" ]]; then
    echo "Provide a file of runtime bearer-token hashes with --token-config." >&2
    exit 2
fi
packages=(build-essential ca-certificates curl e2fsprogs iproute2 jq musl-tools nftables openssl)
if [[ -z "$rootfs" ]]; then packages+=(skopeo umoci); fi
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${packages[@]}"

work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
fetch() {
    local part="$1" path="$2" url sum
    url="$(jq -er ".$part.url" "$manifest")"
    sum="$(jq -er ".$part.sha256" "$manifest")"
    curl -fsSL --retry 3 --proto '=https' "$url" -o "$path"
    printf '%s  %s\n' "$sum" "$path" | sha256sum --check --status
}
version="$(jq -er .firecracker.version "$manifest")"
rust_toolchain="$(jq -er .rustup.toolchain "$manifest")"
target=x86_64-unknown-linux-musl
fetch rustup "$work/rustup-init"
chmod 0700 "$work/rustup-init"
echo "Building static runtime and guest binaries with Rust $rust_toolchain"
rust_env=("CARGO_HOME=$work/cargo" "RUSTUP_HOME=$work/rustup")
env "${rust_env[@]}" "$work/rustup-init" -y --no-modify-path --profile minimal \
    --default-toolchain "$rust_toolchain" --target "$target"
env "${rust_env[@]}" CC_x86_64_unknown_linux_musl=musl-gcc \
    "$work/cargo/bin/cargo" +"$rust_toolchain" build --locked --release \
    --manifest-path "$source_dir/Cargo.toml" --target-dir "$work/target" \
    --target "$target" -p paperplanes -p pp-guest
bin="$work/target/$target/release"

fetch firecracker "$work/firecracker.tgz"
tar -xzf "$work/firecracker.tgz" -C "$work"
fetch kernel "$work/vmlinux"
if [[ -z "$rootfs" ]]; then
    bash "$source_dir/images/build-rootfs.sh" "$bin/pp-guest" "$work/rootfs.ext4"
    rootfs="$work/rootfs.ext4"
fi

if ! id paperplanes >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --shell /usr/sbin/nologin paperplanes
fi
install -d -m 0755 "$data" "$data/assets"
install -d -m 0700 "$data/node"
install -d -m 0750 -o paperplanes -g paperplanes "$data/server"
install -d -m 0750 -g paperplanes "$config" "$config/profiles"
install -m 0755 "$bin/paperplanes" /usr/local/bin/paperplanes
install -m 0755 "$work/release-$version-x86_64/firecracker-$version-x86_64" /usr/local/bin/firecracker
install -m 0755 "$work/release-$version-x86_64/jailer-$version-x86_64" /usr/local/bin/jailer
install -m 0644 "$work/vmlinux" "$data/assets/linux-x86_64.vmlinux"
staged="$(mktemp -- "$data/assets/.rootfs.XXXXXX")"
cp --reflink=auto --sparse=always -- "$rootfs" "$staged"
chmod 0444 "$staged"
mv -T -- "$staged" "$data/assets/agent-rootfs.ext4"

if [[ -n "$token_config" ]]; then
    jq -e 'type == "array" and length > 0 and all(.[]; (keys == ["scope","sha256"]) and (.scope | IN("read","operate","admin")) and (.sha256 | test("^[[:xdigit:]]{64}$"))) and ([.[].sha256 | ascii_downcase] | length == (unique | length))' \
        "$token_config" >/dev/null
    install -m 0640 -g paperplanes "$token_config" "$config/runtime-tokens.json"
fi
if [[ ! -f "$config/node.token" ]]; then
    openssl rand -hex 32 > "$work/node.token"
    install -m 0640 -g paperplanes "$work/node.token" "$config/node.token"
fi
if [[ ! -f "$config/server.env" ]]; then
    printf 'MAX_SANDBOXES=%s\n' "$max_sandboxes" > "$config/server.env"
fi
for profile in "$profiles_dir"/*.json; do
    target="$config/profiles/$(basename -- "$profile")"
    if [[ ! -e "$target" ]]; then install -m 0640 -g paperplanes "$profile" "$target"; fi
done

printf 'net.ipv4.ip_forward = 1\n' > /etc/sysctl.d/90-paperplanes-forwarding.conf
sysctl -q -p /etc/sysctl.d/90-paperplanes-forwarding.conf
install -m 0644 "$source_dir"/install/*.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now paperplanes-node.service paperplanes-server.service
