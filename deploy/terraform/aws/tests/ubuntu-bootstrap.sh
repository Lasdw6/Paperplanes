#!/usr/bin/env bash
# Run only inside a disposable Ubuntu 24.04 container.
set -euo pipefail
[[ $EUID == 0 && -f /.dockerenv ]]
. /etc/os-release
[[ "$ID" == ubuntu && "$VERSION_ID" == 24.04 && "$(uname -m)" == x86_64 ]]
host_dir=$1

# The cloud image already has CA roots, Python for cloud-init, and a deb822 regional mirror config.
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates python3
cat > /etc/apt/sources.list.d/ubuntu.sources <<'EOF'
Types: deb
URIs: http://us-east-2.ec2.archive.ubuntu.com/ubuntu/
Suites: noble noble-updates
Components: main universe
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
EOF
printf '#!/bin/sh\nexit 101\n' > /usr/sbin/policy-rc.d
chmod +x /usr/sbin/policy-rc.d
install -d /usr/local/lib/paperplanes /fixture/bin /fixture/pilot-linux-x86_64
install -m 0644 "$host_dir/ebs-device.sh" "$host_dir/aws-cli.sh" \
    "$host_dir/durable_files.sh" /usr/local/lib/paperplanes/
install -d -m 0755 /etc/systemd/system
install -m 0644 "$host_dir"/paperplanes-spot.{service,timer} /etc/systemd/system/
export FIXTURE_LOG=/fixture/systemctl.log
export PATH="/fixture/bin:$PATH"

# Exercise the initial retry when the private subnet has yet to receive its NAT route.
cat > /fixture/bin/apt-get <<'EOF'
#!/bin/bash
if [[ "$1" == update && ! -e /fixture/apt-egress-pending ]]; then
    touch /fixture/apt-egress-pending
    exit 100
fi
exec /usr/bin/apt-get "$@"
EOF

# Infrastructure interfaces and unreleased Paperplanes binaries are fixtures.
# Apt, the AWS artifact download, digest check and CLI installer run normally.
cat > /fixture/bin/systemctl <<'EOF'
#!/bin/bash
printf '%s\n' "$*" >> "$FIXTURE_LOG"
if [[ "$*" == "enable --now paperplanes-spot.timer" ]]; then
    /usr/local/bin/aws --version | grep -F 'aws-cli/2.34.0 ' >/dev/null || exit 1
    mkdir -p /etc/systemd/system/timers.target.wants
    ln -sfn ../paperplanes-spot.timer /etc/systemd/system/timers.target.wants/paperplanes-spot.timer
fi
EOF
printf '#!/bin/bash\n[[ "$*" == "-q /var/lib/paperplanes-sandboxes" ]]\n' > /fixture/bin/mountpoint
cat > /fixture/pilot-linux-x86_64/pilot <<'EOF'
#!/bin/bash
[[ "$*" == "setup --help" ]]
echo --hosted-enrollment-sha256
EOF
chmod +x /fixture/pilot-linux-x86_64/pilot
tar -C /fixture -czf /fixture/pilot.tar.gz pilot-linux-x86_64
cat > /fixture/bin/curl <<'EOF'
#!/bin/bash
for arg; do
    if [[ "$arg" == https://github.com/Lasdw6/paperplanes-pilot/releases/download/* ]]; then
        cp /fixture/pilot.tar.gz "${!#}"
        exit
    fi
done
exec /usr/bin/curl "$@"
EOF
cat > /fixture/bin/git <<'EOF'
#!/bin/bash
if [[ "$*" == *"rev-parse HEAD" ]]; then
    echo fixture-commit
else
    mkdir -p "${!#}/install"
    cat > "${!#}/install/install.sh" <<'SCRIPT'
set -e
grep -qx 'enable --now paperplanes-spot.timer' "$FIXTURE_LOG"
test -s /etc/systemd/system/paperplanes-node.service.d/20-fd-budget.conf
printf 'runtime installer ran\n' >> "$FIXTURE_LOG"
cat > /fixture/bin/paperplanes <<'BINARY'
#!/bin/bash
[[ "$*" == "server --help" ]]
echo --hosted-config
BINARY
chmod +x /fixture/bin/paperplanes
SCRIPT
fi
EOF
chmod +x /fixture/bin/*
pilot_digest=$(sha256sum /fixture/pilot.tar.gz | cut -d ' ' -f 1)
cat > /etc/paperplanes-bootstrap.json <<EOF
{"spot_log_group":"/paperplanes/bootstrap-fixture/spot","sandbox_gib":128,"max_sandboxes":1,"runtime":{"tag":"v0.0.1","commit":"fixture-commit","checksums_sha256":"fixture"},"pilot":{"tag":"v0.0.1","archive_sha256":"$pilot_digest"}}
EOF
bash "$host_dir/bootstrap.sh"
test -f /fixture/apt-egress-pending
test -f /var/lib/paperplanes-bootstrap/ready
test -x /usr/local/bin/pilot
grep -qx 'runtime installer ran' "$FIXTURE_LOG"
unit_limit=$(grep '^LimitNOFILE=' "$host_dir/../../../../install/paperplanes-node.service")
bootstrap_limit=$(grep '^LimitNOFILE=' /etc/systemd/system/paperplanes-node.service.d/20-fd-budget.conf)
[[ "$bootstrap_limit" == "$unit_limit" ]]

# The baked path succeeds with apt, Git and downloads disabled. A cache mismatch fails closed.
image=/opt/paperplanes-image
mkdir -p "$image/release" /fixture/baked-src/install /fixture/no-network
cp /fixture/pilot.tar.gz "$image/pilot-linux-x86_64.tar.gz"
cat >/fixture/baked-src/install/install.sh <<'EOF'
#!/bin/bash
[[ "$*" == *"--offline --release-artifacts-dir /opt/paperplanes-image/release" ]] || exit 1
printf 'offline installer ran\n' >> "$FIXTURE_LOG"
EOF
tar -cf "$image/installer.tar" -C /fixture/baked-src install
installer_digest=$(sha256sum "$image/installer.tar" | cut -d ' ' -f 1)
jq -cS --arg installer "$installer_digest" '
    {format:"paperplanes.runtime-image.v1",runtime,pilot,installer_sha256:$installer}
' /etc/paperplanes-bootstrap.json > "$image/manifest.json"
image_digest=$(sha256sum "$image/manifest.json" | cut -d ' ' -f 1)
jq --arg image "$image_digest" '
    .spot_log_group = null | .runtime_image = {manifest_sha256:$image,owner_id:"123456789012"}
' /etc/paperplanes-bootstrap.json > /fixture/baked-config.json
cp /fixture/baked-config.json /etc/paperplanes-bootstrap.json
for command in apt-get git curl; do
    printf '#!/bin/bash\nexit 91\n' > "/fixture/no-network/$command"
    chmod +x "/fixture/no-network/$command"
done
PATH="/fixture/no-network:$PATH" bash "$host_dir/bootstrap.sh"
grep -qx 'offline installer ran' "$FIXTURE_LOG"
printf 'altered installer archive' > "$image/installer.tar"
if PATH="/fixture/no-network:$PATH" bash "$host_dir/bootstrap.sh"; then
    echo "Bootstrap accepted an altered baked installer archive." >&2
    exit 1
fi

# Check that an altered archive is rejected before unzip or installation.
mkdir -p /fixture/bad-download
cat > /fixture/bad-download/curl <<'EOF'
#!/bin/bash
printf 'altered archive' > "${!#}"
EOF
chmod +x /fixture/bad-download/curl
if PATH="/fixture/bad-download:$PATH" bash -c 'source /usr/local/lib/paperplanes/aws-cli.sh; install_aws_cli_v2'; then
    echo "Bootstrap accepted an altered AWS CLI archive." >&2
    exit 1
fi
echo "Ubuntu 24.04 Spot bootstrap and archive verification passed."
