# Install Paperplanes on Ubuntu 24.04

Use an x86-64 Ubuntu 24.04 host with working <code>/dev/kvm</code>, outbound
internet access, and systemd. AWS bare metal and Hetzner dedicated servers
provide KVM. The installer checks that it can create a KVM VM before making
system changes.

## Get the source

~~~bash
sudo apt-get update
sudo apt-get install -y ca-certificates git openssl
git clone https://github.com/Lasdw6/Paperplanes.git
cd Paperplanes
~~~

For a pinned deployment, check out the intended Git tag or commit before
running the installer. During review, the Phase 1 installer is on the
<code>phase1/firecracker</code> branch.

## Create runtime tokens

Run these commands in a Bash session you can use for the verification below.
Save each bearer value in the client or secret manager that will use it.
The local configuration contains only hashes.

~~~bash
umask 077
token_dir=$(mktemp -d)
read_token=$(openssl rand -hex 32)
operate_token=$(openssl rand -hex 32)
admin_token=$(openssl rand -hex 32)

hash_token() {
    printf '%s' "$1" | sha256sum | cut -d ' ' -f 1
}
printf '[{"scope":"read","sha256":"%s"},{"scope":"operate","sha256":"%s"},{"scope":"admin","sha256":"%s"}]\n' \
    "$(hash_token "$read_token")" "$(hash_token "$operate_token")" "$(hash_token "$admin_token")" \
    > "$token_dir/runtime-tokens.json"
~~~

| Scope | Access |
| --- | --- |
| <code>read</code> | Sandbox inventory, workload profiles, templates, and nodes |
| <code>operate</code> | Read access plus create, pause, resume, exec, and guest file reads and writes |
| <code>admin</code> | Operate access plus delete |

## Install and start the services

~~~bash
sudo bash install/install.sh --token-config "$token_dir/runtime-tokens.json"
~~~

The installer installs the Ubuntu build and network tools it needs. It
fetches the checksum-pinned Rust bootstrap binary, installs the pinned
toolchain in a temporary directory, and uses the checked-in
<code>Cargo.lock</code> to build static <code>paperplanes</code> and
<code>pp-guest</code> binaries from the checkout. It verifies the upstream
Firecracker archive, including jailer, and the upstream CI guest kernel.
It builds an ext4 root filesystem from the pinned Debian Bookworm Slim OCI
image with <code>pp-guest</code> installed as PID 1. The upstream downloads
and hashes are recorded in the [image manifest](../images/manifest.json).

The runtime API and node bind to loopback on ports 8080 and 8081 respectively.
The installer generates a separate server-to-node credential, installs both
systemd services, and sets the fleet limit to 64. Set a different limit on a
fresh install with <code>--max-sandboxes</code>. To change it after install,
edit <code>MAX_SANDBOXES</code> in <code>/etc/paperplanes/server.env</code>
and restart <code>paperplanes-server</code>. To supply a set of workload
profiles at install, pass <code>--profiles-dir</code>. The installed profiles
are in <code>/etc/paperplanes/profiles</code>.

## Verify the installation

Check both services and the authenticated inventory.

~~~bash
sudo systemctl is-active paperplanes-node paperplanes-server
api=http://127.0.0.1:8080/v0
curl -fsS --retry 10 --retry-connrefused "$api/healthz"
curl -fsS -H "Authorization: Bearer $read_token" "$api/nodes"
~~~

Create an <code>agent</code> sandbox, run a command, and retrieve a file.

~~~bash
sandbox_id=$(
    curl -fsS -H "Authorization: Bearer $operate_token" \
        -H 'Content-Type: application/json' -d '{"profile_id":"agent"}' \
        "$api/sandboxes" | jq -er .id
)
sandbox="$api/sandboxes/$sandbox_id"

curl -fsS -H "Authorization: Bearer $operate_token" \
    -H 'Content-Type: application/json' -d '{"argv":["uname","-a"]}' "$sandbox/exec"

printf 'Paperplanes file check\n' | curl -fsS -X PUT \
    -H "Authorization: Bearer $operate_token" -H 'Content-Type: application/octet-stream' \
    --data-binary @- "$sandbox/files?path=/root/install-check"
curl -fsS -H "Authorization: Bearer $operate_token" "$sandbox/files?path=/root/install-check"
~~~

Verify the operate token receives HTTP 403 on delete, then delete the test
sandbox with the admin token.

~~~bash
status=$(
    curl -sS -o /dev/null -w '%{http_code}' -X DELETE \
        -H "Authorization: Bearer $operate_token" "$sandbox"
)
test "$status" = 403
curl -fsS -X DELETE -H "Authorization: Bearer $admin_token" "$sandbox"
~~~

If startup fails, inspect both service logs with <code>sudo journalctl -u
paperplanes-node -u paperplanes-server</code>.
