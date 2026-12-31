#!/usr/bin/env bash
# Run only inside a disposable Ubuntu 24.04 container.
set -euo pipefail
[[ $EUID == 0 && -f /.dockerenv ]]
. /etc/os-release
[[ "$ID" == ubuntu && "$VERSION_ID" == 24.04 && "$(uname -m)" == x86_64 ]]
host_dir=$1

# The cloud image already has CA roots and a deb822 regional mirror config.
apt-get update -qq
DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates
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
{"spot_log_group":"/paperplanes/bootstrap-fixture/spot","sandbox_gib":128,"sandbox_disk":{"mib_per_sec":267,"iops":3200},"max_sandboxes":1,"runtime":{"tag":"v0.0.1","commit":"fixture-commit","checksums_sha256":"fixture"},"pilot":{"tag":"v0.0.1","archive_sha256":"$pilot_digest"}}
EOF
bash "$host_dir/bootstrap.sh"
test -f /fixture/apt-egress-pending
test -f /var/lib/paperplanes-bootstrap/ready
test -x /usr/local/bin/pilot
grep -qx 'runtime installer ran' "$FIXTURE_LOG"
unit_limit=$(grep '^LimitNOFILE=' "$host_dir/../../../../install/paperplanes-node.service")
bootstrap_limit=$(grep '^LimitNOFILE=' /etc/systemd/system/paperplanes-node.service.d/20-fd-budget.conf)
[[ "$bootstrap_limit" == "$unit_limit" ]]
cat > /fixture/disk-limits <<'EOF'
[Service]
Environment=PP_NODE_DISK_READ_MIB_PER_SEC=267
Environment=PP_NODE_DISK_WRITE_MIB_PER_SEC=213
Environment=PP_NODE_DISK_WRITE_IOPS=2560
EOF
cmp /fixture/disk-limits /etc/systemd/system/paperplanes-node.service.d/30-disk-limits.conf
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
