#!/usr/bin/env bash
set -Eeuo pipefail
umask 077

work=/srv/upgrade-167-r3
raw=$work/raw
source=$work/source
storage=/var/lib/paperplanes-sandboxes
baseline=/srv/paperplanes-baseline
candidate=/srv/paperplanes-candidate
revision=b17a887fa5c792072e7a10fc19e93a25fc3c7270
mkdir -p "$raw"
exec >>"$raw/host-run.log" 2>&1
trap 'printf "%s host driver error at line %s, exit=%s\n" "$(date -u +%FT%TZ)" "$LINENO" "$?" >&2' ERR
trap 'code=$?; printf "%s main host exit=%s\n" "$(date -u +%FT%TZ)" "$code"; journalctl --no-pager -t paperplanes-upgrade >"$raw/main-upgrade-journal.log"; journalctl --no-pager -u paperplanes-node -u paperplanes-server >"$raw/main-systemd.log"; exit "$code"' EXIT
stage() { date -u +%FT%TZ | tee "$work/progress"; printf '%s\n' "$*"; }

stage "Check metal host and prepare the separate sandbox device"
test -c /dev/kvm
cloud-init status --wait >/dev/null
export DEBIAN_FRONTEND=noninteractive
apt-get -qq -o Acquire::Retries=3 update
apt-get -y -qq -o DPkg::Lock::Timeout=120 install \
  build-essential ca-certificates curl git jq musl-tools e2fsprogs skopeo umoci xz-utils zstd xfsprogs sqlite3
mapfile -t devices < <(lsblk -b -dnpo NAME,SIZE,TYPE | awk '$2 == 103079215104 && $3 == "disk" { print $1 }')
test "${#devices[@]}" = 1
test -z "$(lsblk -nro FSTYPE,MOUNTPOINT "${devices[0]}" | tr -d '[:space:]')"
mkdir -p "$storage"
mkfs.xfs -q -m reflink=1 "${devices[0]}"
mount "${devices[0]}" "$storage"
{
  uname -srvmo
  cat /etc/os-release /proc/sys/kernel/random/boot_id
  systemctl --version | sed -n '1p'
  stat -f -c %T /sys/fs/cgroup
  stat -c '%F %a' /dev/kvm
  lscpu | awk '/^(CPU\(s\)|Model name|Virtualization):/'
  findmnt -n -o SOURCE,FSTYPE,OPTIONS "$storage"
  xfs_info "$storage"
} >"$raw/host.txt"

stage "Fetch the exact PR revision and pinned build inputs"
git init -q "$source"
cd "$source"
git fetch --no-tags --depth=1 https://github.com/Lasdw6/Paperplanes.git "$revision"
git checkout --detach FETCH_HEAD
test "$(git rev-parse HEAD)" = "$revision"
git rev-parse HEAD >"$raw/source-revision.txt"
useradd --create-home --shell /bin/bash pp-bench-build
chown -R pp-bench-build:pp-bench-build "$source"
manifest=$source/images/manifest.json
download() {
  curl -fsSL --retry 3 --proto '=https' "$(jq -er ".$1.url" "$manifest")" -o "$2"
  printf '%s  %s\n' "$(jq -er ".$1.sha256" "$manifest")" "$2" | sha256sum --check
}
download rustup "$work/rustup-init"
download kernel "$work/vmlinux"
download nodejs "$work/node.tar.xz"
chmod 0755 "$work" "$work/rustup-init"
runuser -u pp-bench-build -- "$work/rustup-init" -y --profile minimal \
  --default-toolchain "$(jq -er .rustup.toolchain "$manifest")"
build_home=/home/pp-bench-build
export CC_x86_64_unknown_linux_musl=musl-gcc
runuser -u pp-bench-build -- "$build_home/.cargo/bin/rustc" -V >>"$raw/host.txt"

build_bundle() {
  local label=$1 directory=$2
  stage "Build bundle $label on metal"
  runuser -u pp-bench-build -- "$build_home/.cargo/bin/cargo" build --locked --release \
    --target x86_64-unknown-linux-musl -p paperplanes -p pp-guest
  mkdir -p "$directory"
  install -m 0755 target/x86_64-unknown-linux-musl/release/{paperplanes,pp-guest} "$directory/"
  "$directory/paperplanes" version >"$raw/bundle-$label-version.txt"
  "$directory/paperplanes" version --upgrade-compat | tee "$raw/bundle-$label-runtime-compat.json" \
    | jq -er '.node_protocol' >"$raw/bundle-$label-node-protocol.txt"
  test "$(cat "$raw/bundle-$label-node-protocol.txt")" = v2-reattach-7
  install -m 0644 "$work/vmlinux" "$directory/vmlinux"
  "$directory/pp-guest" --protocol-version >"$directory/guest-protocol"
  bash images/build-rootfs.sh "$directory/pp-guest" "$work/rootfs-$label.ext4" "$work/node.tar.xz"
  zstd -T0 --no-progress "$work/rootfs-$label.ext4" -o "$directory/rootfs.ext4.zst"
  rm -f -- "$work/rootfs-$label.ext4"
  PYTHONPATH=install python3 install/generate_upgrade_compat.py "$directory" "$directory/vmlinux" "$directory/guest-protocol" \
    --firecracker-version "$(jq -er .firecracker.version "$manifest")"
  (
    cd "$directory"
    sha256sum paperplanes pp-guest vmlinux rootfs.ext4.zst guest-protocol upgrade-compat.json >SHA256SUMS
    sha256sum --check SHA256SUMS
  )
  jq -e '.node_protocol == "v2-reattach-7"' "$directory/upgrade-compat.json" "$raw/bundle-$label-runtime-compat.json"
  cp "$directory/upgrade-compat.json" "$raw/bundle-$label-compat.json"
  cp "$directory/SHA256SUMS" "$raw/bundle-$label-SHA256SUMS"
}

build_bundle A "$baseline"
runuser -u pp-bench-build -- python3 - <<'PY'
from pathlib import Path
for filename, version in (("crates/paperplanes/Cargo.toml", 'version.workspace = true'),
                          ("Cargo.lock", 'version = "0.0.0"')):
    path = Path(filename)
    source = path.read_text()
    before = f'name = "paperplanes"\n{version}'
    assert source.count(before) == 1, filename
    path.write_text(source.replace(before, 'name = "paperplanes"\nversion = "0.1.0"'))
PY
runuser -u pp-bench-build -- git diff -- Cargo.lock crates/paperplanes/Cargo.toml >"$raw/bundle-B-version-only.patch"
runuser -u pp-bench-build -- git -c user.name='Paperplanes benchmark' -c user.email='bench@paperplanes.invalid' \
  commit -am 'Use local successor bundle version' --quiet
build_bundle B "$candidate"
test "$(sha256sum "$baseline/paperplanes" | cut -d ' ' -f 1)" != "$(sha256sum "$candidate/paperplanes" | cut -d ' ' -f 1)"
cmp "$baseline/upgrade-compat.json" "$candidate/upgrade-compat.json"

stage "Install baseline with the stock node unit"
python3 - "$work" <<'PY'
import hashlib
import json
from pathlib import Path
import secrets
import sys
work = Path(sys.argv[1])
tokens = {scope: secrets.token_hex(32) for scope in ("operate", "admin")}
(work / "tokens.env").write_text("".join(f"export PP_BENCH_{scope.upper()}_TOKEN={token}\n" for scope, token in tokens.items()))
(work / "token-hashes.json").write_text(json.dumps([
    {"scope": scope, "sha256": hashlib.sha256(token.encode()).hexdigest()} for scope, token in tokens.items()
]))
PY
source "$work/tokens.env"
sha() { sha256sum "$1" | cut -d ' ' -f 1; }
installer="$source/install/install.sh"
bash "$installer" --release v0.0.0 --release-artifacts-dir "$baseline" \
  --release-checksums-sha256 "$(sha "$baseline/SHA256SUMS")" --sandbox-dir "$storage" \
  --network-pool-size 16 --token-config "$work/token-hashes.json" >"$raw/baseline-install.log" 2>&1
cmp "$source/install/paperplanes-node.service" /etc/systemd/system/paperplanes-node.service
systemctl cat paperplanes-node.service >"$raw/installed-node-unit.txt"
systemctl show paperplanes-node.service -p CapabilityBoundingSet | grep -w cap_sys_ptrace
/usr/local/bin/firecracker --version >>"$raw/host.txt"
jq -n --arg installer "$installer" --arg artifacts "$candidate" --arg release v0.1.0 \
  --arg installer_sha256 "$(sha "$installer")" --arg checksums_sha256 "$(sha "$candidate/SHA256SUMS")" \
  '{installer:$installer,artifacts:$artifacts,release:$release,installer_sha256:$installer_sha256,checksums_sha256:$checksums_sha256}' \
  >"$raw/upgrade-config.json"

stage "Run documented 16-sandbox upgrade under load"
if python3 -B bench/reliability/upgrade-under-load.py --config "$raw/upgrade-config.json" \
  --sandboxes 16 --max-command-gap-ms 30000 --out "$raw/upgrade-evidence.json" \
  --approve-delete-created >"$raw/upgrade-runner.log" 2>&1; then
  code=0
else
  code=$?
fi
printf '%s\n' "$code" >"$raw/upgrade-runner-exit.txt"
exit "$code"
