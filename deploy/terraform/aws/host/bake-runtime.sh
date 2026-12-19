#!/usr/bin/env bash
# Runs on a clean Canonical Ubuntu 24.04 amd64 builder, without an instance role.
set -euo pipefail
umask 077

input=$1
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
image=/opt/paperplanes-image
install -d -m 0700 "$image/release"

snapshot=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["ubuntu_snapshot"])' "$input")
[[ "$snapshot" =~ ^[0-9]{8}T[0-9]{6}Z$ ]]
systemctl stop apt-daily.timer apt-daily-upgrade.timer
for agent in snap.amazon-ssm-agent.amazon-ssm-agent.service amazon-ssm-agent.service; do
    if systemctl cat "$agent" >/dev/null 2>&1; then
        systemctl disable --now "$agent"
    fi
done
sed -i -E 's#http://([a-z0-9-]+\.)?ec2\.archive\.ubuntu\.com/#https://archive.ubuntu.com/#g; s#http://(archive|security)\.ubuntu\.com/#https://\1.ubuntu.com/#g' \
    /etc/apt/sources.list.d/ubuntu.sources
apt-get -S "$snapshot" update -o APT::Update::Error-Mode=any -qq
DEBIAN_FRONTEND=noninteractive apt-get -S "$snapshot" install -y -o APT::Get::Always-Include-Phased-Updates=true --no-install-recommends \
    ca-certificates conntrack curl e2fsprogs ethtool git iproute2 jq nftables nginx nvme-cli openssl util-linux xfsprogs zstd

runtime_tag=$(jq -er .runtime.tag "$input")
runtime_commit=$(jq -er .runtime.commit "$input")
installer_commit=$(jq -er '.runtime.installer_commit // .runtime.commit' "$input")
runtime_checksums=$(jq -er .runtime.checksums_sha256 "$input")
pilot_tag=$(jq -er .pilot.tag "$input")
pilot_archive=$(jq -er .pilot.archive_sha256 "$input")
for tag in "$runtime_tag" "$pilot_tag"; do
    [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]
done
for commit in "$runtime_commit" "$installer_commit"; do
    [[ "$commit" =~ ^[0-9a-f]{40}$ ]]
done
for checksum in "$runtime_checksums" "$pilot_archive"; do
    [[ "$checksum" =~ ^[0-9a-f]{64}$ ]]
done

download() { curl -fsSL --retry 3 --proto '=https' --proto-redir '=https' "$1" -o "$2"; }
verify() { printf '%s  %s\n' "$1" "$2" | sha256sum --check --strict --status; }
git -c advice.detachedHead=false clone --depth 1 --branch "$runtime_tag" \
    https://github.com/Lasdw6/Paperplanes.git "$work/runtime"
test "$(git -C "$work/runtime" rev-parse HEAD)" = "$runtime_commit"
if [[ "$installer_commit" != "$runtime_commit" ]]; then
    git -C "$work/runtime" fetch --depth 1 origin "$installer_commit"
    test "$(git -C "$work/runtime" rev-parse FETCH_HEAD)" = "$installer_commit"
fi
git -C "$work/runtime" archive --output "$image/installer.tar" "$installer_commit" \
    Cargo.lock install profiles images/manifest.json deploy/terraform/aws/host
tar -xOf "$image/installer.tar" install/install.sh > "$work/install.sh"
grep -q -- '--offline)' "$work/install.sh"
tar -xOf "$image/installer.tar" images/manifest.json > "$work/images.json"

release="https://github.com/Lasdw6/Paperplanes/releases/download/$runtime_tag"
download "$release/SHA256SUMS" "$image/release/SHA256SUMS"
verify "$runtime_checksums" "$image/release/SHA256SUMS"
files=(paperplanes pp-guest vmlinux rootfs.ext4.zst)
for optional in guest-protocol upgrade-compat.json; do
    if grep -q "  $optional\$" "$image/release/SHA256SUMS"; then files+=("$optional"); fi
done
for file in "${files[@]}"; do
    download "$release/$file" "$image/release/$file"
    checksum=$(awk -v file="$file" '$2 == file {print $1; n++} END {if (n != 1) exit 1}' "$image/release/SHA256SUMS")
    verify "$checksum" "$image/release/$file"
done
download "$(jq -er .firecracker.url "$work/images.json")" "$image/release/firecracker.tgz"
verify "$(jq -er .firecracker.sha256 "$work/images.json")" "$image/release/firecracker.tgz"
download "https://github.com/Lasdw6/paperplanes-pilot/releases/download/$pilot_tag/pilot-linux-x86_64.tar.gz" \
    "$image/pilot-linux-x86_64.tar.gz"
verify "$pilot_archive" "$image/pilot-linux-x86_64.tar.gz"

# Include the resolved Ubuntu package inventory as well as the signed snapshot and source pins.
dpkg-query -W -f='${binary:Package}\t${Version}\n' | LC_ALL=C sort > "$image/packages.tsv"
sha() { sha256sum -- "$1" | cut -d ' ' -f 1; }
jq -cS --arg installer "$(sha "$image/installer.tar")" --arg packages "$(sha "$image/packages.tsv")" '
    {format:"paperplanes.runtime-image.v1", base_ami, ubuntu_snapshot, runtime, pilot,
     installer_sha256:$installer, packages_sha256:$packages}
' "$input" > "$image/manifest.json"
apt-get clean
systemctl disable --now nginx
rm -rf -- /var/lib/amazon/ssm /var/log/amazon/ssm
rm -f /etc/ssh/ssh_host_* /home/ubuntu/.ssh/authorized_keys
cloud-init clean --logs --machine-id --seed
sync
printf 'PAPERPLANES_IMAGE_MANIFEST_SHA256=%s\n' "$(sha "$image/manifest.json")" >/dev/console
