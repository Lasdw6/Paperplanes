#!/usr/bin/env bash
set -Eeuo pipefail
exec > >(tee -a /var/log/node-loss-bootstrap.log) 2>&1

bucket=$1
producer=$2
token_hash=$3
region=us-east-2
revision=c09c3028368884f33ef0784ff1101f66d0fcaa41
work=/opt/node-loss
dist=$work/dist
mountpoint=/var/lib/paperplanes-sandboxes

export DEBIAN_FRONTEND=noninteractive AWS_REGION=$region
systemctl mask --now apt-daily.timer apt-daily-upgrade.timer
apt-get update -qq
apt-get install -y --no-install-recommends git curl jq unzip xfsprogs zstd
mkdir -p "$work" "$dist" "$mountpoint"
cd "$work"
git init repo
git -C repo fetch --depth=1 https://github.com/Lasdw6/Paperplanes.git "$revision"
git -C repo checkout --detach FETCH_HEAD
source repo/deploy/terraform/aws/host/aws-cli.sh
install_aws_cli_v2

# This is the new, explicitly attached sandbox EBS disk.
device=$(find /dev/disk/by-id -maxdepth 1 -name 'nvme-Amazon_Elastic_Block_Store_vol*' \
    ! -name '*-part*' -exec sh -c '[ "$(blockdev --getsize64 "$1")" = 214748364800 ] && readlink -f "$1"' sh {} \; |
    sort -u)
[[ -b "$device" ]]
if [[ -z "$(lsblk -no FSTYPE "$device")" ]]; then
    mkfs.xfs -q -m reflink=1 "$device"
    printf 'UUID=%s %s xfs defaults 0 0\n' "$(blkid -s UUID -o value "$device")" "$mountpoint" >> /etc/fstab
fi
if ! mountpoint -q "$mountpoint"; then
    mount "$mountpoint"
fi
test "$(findmnt --mountpoint "$mountpoint" --noheadings -o SOURCE,FSTYPE)" = "$device xfs"

if [[ "$producer" == yes ]]; then
    apt-get install -y --no-install-recommends build-essential musl-tools e2fsprogs skopeo umoci xz-utils
    cd "$work/repo"
    manifest=images/manifest.json
    fetch() {
        curl -fsSL --retry 4 --proto '=https' "$(jq -er ".$1.url" "$manifest")" -o "$2"
        printf '%s  %s\n' "$(jq -er ".$1.sha256" "$manifest")" "$2" | sha256sum -c
    }
    fetch rustup "$work/rustup-init"
    chmod +x "$work/rustup-init"
    export CARGO_HOME="$work/cargo" RUSTUP_HOME="$work/rustup"
    "$work/rustup-init" -y --no-modify-path --profile minimal \
        --default-toolchain "$(jq -er .rustup.toolchain "$manifest")" \
        --target x86_64-unknown-linux-musl
    export PATH="$CARGO_HOME/bin:$PATH" CC_x86_64_unknown_linux_musl=musl-gcc
    cargo build --locked --release --target x86_64-unknown-linux-musl -p paperplanes -p pp-guest --jobs 24
    cp target/x86_64-unknown-linux-musl/release/{paperplanes,pp-guest} "$dist/"
    "$dist/pp-guest" --protocol-version > "$dist/guest-protocol"
    fetch kernel "$dist/vmlinux"
    fetch nodejs "$work/node.tar.xz"
    bash images/build-rootfs.sh "$dist/pp-guest" "$work/rootfs.ext4" "$work/node.tar.xz"

    # A real checkout and the Cargo target from the runtime build. Put the
    # compressed seeding fixture on the shared base, then unpack it into the
    # writable guest filesystem before measuring.
    mkdir -p "$work/dev-fixture"
    git archive "$revision" | tar -xf - -C "$work/dev-fixture"
    mv target "$work/dev-fixture/target"
    (
        cd "$work/dev-fixture"
        find . -type f -print0 | sort -z | xargs -0 sha256sum > "$work/dev-checksums"
        du --apparent-size --block-size=1 -s . > "$dist/dev-fixture-bytes"
        mv "$work/dev-checksums" .node-loss-checksums
        tar -I 'gzip -1' -cf "$work/dev-fixture.tar.gz" .
    )
    # The guest base is ext4 and the fixture is immutable across both hosts.
    debugfs -w -R "write $work/dev-fixture.tar.gz /opt/node-loss-dev.tar.gz" "$work/rootfs.ext4"
    test "$(debugfs -R 'stat /opt/node-loss-dev.tar.gz' "$work/rootfs.ext4" 2>/dev/null | awk '/Size:/{print $NF;exit}')" \
        = "$(stat -c %s "$work/dev-fixture.tar.gz")"
    zstd -T4 --no-progress "$work/rootfs.ext4" -o "$dist/rootfs.ext4.zst"
    (
        cd "$dist"
        sha256sum paperplanes pp-guest vmlinux rootfs.ext4.zst guest-protocol dev-fixture-bytes > SHA256SUMS
    )
    aws s3 cp "$dist/" "s3://$bucket/build/" --recursive --exclude SHA256SUMS --sse AES256 --only-show-errors
    aws s3 cp "$dist/SHA256SUMS" "s3://$bucket/build/SHA256SUMS" --sse AES256 --only-show-errors
else
    for (( attempt=0; attempt<360; attempt++ )); do
        if aws s3api head-object --bucket "$bucket" --key build/SHA256SUMS > /dev/null 2>&1; then
            break
        fi
        sleep 10
    done
    aws s3 cp "s3://$bucket/build/" "$dist/" --recursive --only-show-errors
fi

cd "$work"
(cd "$dist"; sha256sum -c SHA256SUMS)
cp -R repo/profiles profiles
jq '.id="node-loss-warm" | .resources.disk_mb=16384 | .start.pool_size=1' \
    repo/profiles/agent.json > profiles/node-loss-warm.json
printf '[{"scope":"admin","sha256":"%s"}]\n' "$token_hash" > token-hashes.json
chmod 0600 token-hashes.json
bash repo/install/install.sh --sandbox-dir "$mountpoint" --profiles-dir "$work/profiles" \
    --token-config "$work/token-hashes.json" --release v0.1.0-node-loss \
    --release-artifacts-dir "$dist" --release-checksums-sha256 "$(sha256sum "$dist/SHA256SUMS" | cut -d' ' -f1)"

cat >> /etc/paperplanes/node.env <<EOF
PP_BACKUP_BUCKET=$bucket
PP_BACKUP_REGION=$region
PP_BACKUP_SSE=aes256
PP_NODE_DISK_BANDWIDTH_MIB_PER_SEC=500
PP_BACKUP_PREFIX=benchmark/preflight
EOF
systemctl restart paperplanes-node.service paperplanes-server.service
touch "$work/ready"
