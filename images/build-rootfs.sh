#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 3 || $# -gt 4 ]]; then
    echo "Usage: $0 GUEST_BINARY OUTPUT.ext4 NODE_ARCHIVE [OCI_IMAGE]" >&2
    exit 2
fi
if [[ $EUID -ne 0 ]]; then
    echo "Run as root to preserve OCI file ownership." >&2
    exit 1
fi

manifest="$(dirname -- "$(realpath -- "$0")")/manifest.json"
guest="$(realpath -- "$1")"
output="$(realpath -m -- "$2")"
node_archive="$(realpath -- "$3")"
default_image="$(jq -er .rootfs.oci "$manifest")"
image="${4:-$default_image}"
size="$(jq -er .rootfs.size_mib "$manifest")"
if [[ ! "$image" =~ @sha256:[[:xdigit:]]{64}$ ]]; then
    echo "Use an OCI image pinned by SHA-256 digest." >&2
    exit 2
fi
if [[ -e "$output" ]]; then
    echo "The requested image path already exists." >&2
    exit 1
fi

work="$(mktemp -d)"
staged="$(mktemp -- "${output}.XXXXXX")"
trap 'rm -rf -- "$work"; rm -f -- "$staged"' EXIT
if [[ -n "${PAPERPLANES_OCI_LAYOUT:-}" ]]; then
    oci_layout="$PAPERPLANES_OCI_LAYOUT"
else
    oci_layout="$work/image"
    skopeo --override-os linux --override-arch amd64 copy "docker://$image" "oci:$oci_layout:rootfs"
fi
umoci unpack --image "$oci_layout:rootfs" "$work/bundle"
root="$work/bundle/rootfs"
if [[ "$image" == "$default_image" ]]; then
    mapfile -t packages < <(jq -er '.rootfs.packages[]' "$manifest")
    test "${#packages[@]}" -gt 0
    mv -- "$root/etc/resolv.conf" "$work/resolv.conf"
    install -m 0644 /etc/resolv.conf "$root/etc/resolv.conf"
    mknod -m 0666 "$root/dev/null" c 1 3
    mknod -m 0666 "$root/dev/urandom" c 1 9
    chroot "$root" apt-get update -qq -o APT::Update::Error-Mode=any
    DEBIAN_FRONTEND=noninteractive chroot "$root" apt-get install -y -qq \
        -o Dpkg::Use-Pty=0 --no-install-recommends "${packages[@]}"
    chroot "$root" apt-get clean
    find "$root/var/lib/apt/lists" -type f -delete
    rm -- "$root/dev/null" "$root/dev/urandom"
    mv -- "$work/resolv.conf" "$root/etc/resolv.conf"
fi
install -Dm 0755 "$guest" "$root/sbin/pp-guest"
printf '%s  %s\n' "$(jq -er .nodejs.sha256 "$manifest")" "$node_archive" | sha256sum --check --status
node_release="node-$(jq -er .nodejs.version "$manifest")-linux-x64"
tar -xJf "$node_archive" -C "$work" "$node_release/bin/node" "$node_release/LICENSE"
install -Dm 0755 "$work/$node_release/bin/node" "$root/usr/local/bin/node"
install -Dm 0644 "$work/$node_release/LICENSE" "$root/usr/local/share/doc/nodejs/LICENSE"
mkdir -p "$root"/{dev,mnt,proc,root,sys,tmp}
chmod 1777 "$root/tmp"
# These files must never carry the image build machine's identity into a guest.
rm -f -- "$root/etc/machine-id" "$root"/etc/ssh/ssh_host_* "$root/var/lib/systemd/random-seed"
install -m 0444 /dev/null "$root/etc/machine-id"
install -d "$root/var/lib/dbus"
ln -sfn /etc/machine-id "$root/var/lib/dbus/machine-id"

epoch="${SOURCE_DATE_EPOCH:-1704067200}"
export E2FSPROGS_FAKE_TIME="$epoch"
find "$root" -xdev -print0 | xargs -0 -r touch -h -d "@$epoch" --
truncate -s "${size}M" "$staged"
uuid=00d99c6c-80fe-494a-af21-37b39dbb6870
mke2fs -q -t ext4 -m 0 -F -L paperplanes -U "$uuid" \
    -E "root_owner=0:0,lazy_itable_init=0,lazy_journal_init=0,hash_seed=$uuid" \
    -d "$root" "$staged"
e2fsck -fn "$staged"
mv -T -- "$staged" "$output"
