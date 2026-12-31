"""Runs the data center host steps as root of a private filesystem and network namespace."""

from pathlib import Path
import subprocess
import tempfile
import unittest


REPO = Path(__file__).resolve().parent.parent
UUID = "0f2b8c1e-1111-4222-8333-444455556666"
ENTER = """
set -eu
root="$1/root"; mkdir "$root"
mount -t tmpfs -o mode=755 none "$root"
cd "$root"
mkdir -p usr proc dev src stub run tmp etc/paperplanes etc/systemd/system etc/pilot usr \\
    var/lib/pilot-assess-install var/lib/paperplanes/{server,node} var/lib/paperplanes-sandboxes
for name in bin sbin lib lib64; do ln -s "usr/$name" "$name"; done
mount --rbind /usr usr; mount --rbind /dev dev
mount -t proc proc proc 2>/dev/null || mount --rbind /proc proc
mount --bind "$2" src; mount --bind "$1/stub" stub
echo root:x:0:0::/root:/bin/bash >etc/passwd; echo root:x:0: >etc/group
chmod 700 var/lib/pilot-assess-install
cp "$1/case.sh" case.sh
exec chroot . /bin/bash -eu /case.sh
"""
# The mount unit "mounts" by describing itself to findmnt, on the device the folder really has.
SYSTEMCTL = r"""#!/bin/bash
echo "$*" >>/run/systemctl
case "$*" in
    'start var-lib-paperplanes\x2dsandboxes.mount')
        [[ ! -e /run/no-disk && -e '/etc/systemd/system/var-lib-paperplanes\x2dsandboxes.mount' ]] || exit 1
        [[ -e /run/mounted ]] || echo "$(stat -c %Hd:%Ld /var/lib/paperplanes-sandboxes) xfs UUID /" >/run/mounted ;;
    'stop var-lib-paperplanes\x2dsandboxes.mount') rm -f /run/mounted ;;
    'disable --now paperplanes-server.service') if [[ -e /run/late-create ]]; then bash /run/late-create; fi ;;
    'is-active'*) exit 3 ;;
esac
"""
SETUP = """
export PATH=/stub:/usr/sbin:/usr/bin
state=/var/lib/pilot-assess-install data=/var/lib/paperplanes disk=/var/lib/paperplanes-sandboxes
host() { bash /src/install/datacenter-host.sh "$@" 2>/run/stderr || echo "exit $?"; }
drain() { host drain UUID; }
# One line for everything that holds the runtime's virtual machines, as the kernel shows it.
vms() { mkdir -p /sys/fs/cgroup/paperplanes-vms; printf 'populated %s\nfrozen 0\n' "$1" >/sys/fs/cgroup/paperplanes-vms/cgroup.events; }
own() { echo "$2" >"$1.new"; python3 /src/install/managed-ownership.py publish "$1.new" "$1"; rm "$1.new"; }
sandbox() { python3 -c 'import sqlite3; c=sqlite3.connect("/var/lib/paperplanes/server/runtime.sqlite3"); c.execute("insert into hosted_sandboxes values(1, json_object(\\"state\\", ?))", ["'"$1"'"]); c.commit()'; }
rmdir $data/server $data/node $data $disk
host baseline
mkdir -p $data/server $data/node $disk/snapshots; echo customer >$disk/snapshots/image
own '/etc/systemd/system/var-lib-paperplanes\\x2dsandboxes.mount' unit
own /etc/paperplanes/server.env MAX_SANDBOXES=1
own /etc/paperplanes/node.env SANDBOX_DIR=/x
python3 -c 'import sqlite3; c=sqlite3.connect("/var/lib/paperplanes/server/runtime.sqlite3"); c.execute("create table sandboxes(id,deleted,dead,labels)"); c.execute("create table hosted_sandboxes(id,summary)"); c.commit()'
""".replace("UUID", UUID)


def namespaces():
    return subprocess.run(["unshare", "-rmn", "true"], capture_output=True, check=False).returncode == 0


@unittest.skipUnless(namespaces(), "needs unprivileged user namespaces or root")
class DatacenterHostTest(unittest.TestCase):
    def run_case(self, case):
        with tempfile.TemporaryDirectory() as folder:
            stub = Path(folder) / "stub"
            stub.mkdir()
            for name, body in {
                "systemctl": SYSTEMCTL.replace("UUID", UUID),
                "findmnt": "#!/bin/bash\ncat /run/mounted 2>/dev/null\n",
                "mountpoint": "#!/bin/bash\n[[ -e /run/mounted ]]\n",
            }.items():
                (stub / name).write_text(body)
                (stub / name).chmod(0o755)
            (Path(folder) / "case.sh").write_text(SETUP + case)
            result = subprocess.run(
                ["unshare", "-rmn", "bash", "-c", ENTER, "bash", folder, REPO],
                capture_output=True, text=True, timeout=60, check=False,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()

    def test_a_sandbox_created_during_the_drain_is_never_deleted(self):
        lines = self.run_case("""
            declare -f sandbox >/run/late-create; echo 'sandbox running; rm /run/late-create' >>/run/late-create
            drain; cat $disk/snapshots/image; ls $data/server
            tail -n 1 /run/systemctl
            drain""")
        self.assertEqual(lines[:3], ["exit 3", "customer", "runtime.sqlite3"])
        # The owner can only delete it while the runtime runs.
        self.assertTrue(lines[3].startswith("start ") and "paperplanes-server.service" in lines[3], lines)
        self.assertEqual(lines[4:], ["exit 3"])

    def test_a_count_that_fails_after_the_stop_ends_the_drain(self):
        lines = self.run_case("""
            echo "echo damaged >$data/server/runtime.sqlite3" >/run/late-create
            drain; cat $disk/snapshots/image; tail -n 1 /run/systemctl""")
        self.assertEqual(lines[:2], ["exit 1", "customer"])
        # The owner needs the runtime to find out what is wrong.
        self.assertTrue(lines[2].startswith("start "), lines)

    def test_a_leftover_jail_stops_the_drain(self):
        lines = self.run_case("""
            mkdir -p $disk/jails/firecracker/one; drain; ls $data/server
            rm -r $disk/jails; drain; echo done""")
        self.assertEqual(lines, ["exit 3", "runtime.sqlite3", "done"])

    def test_prepared_sandboxes_left_by_a_power_cut_do_not_stop_the_drain(self):
        lines = self.run_case("""
            mkdir -p $disk/jails/firecracker/{one,two}
            echo '{"owner":"internal"}' | tee $disk/jails/firecracker/{one,two}/vm.json >/dev/null
            drain; echo drained
            echo '{"owner":{"sandbox":"two"}}' >$disk/jails/firecracker/two/vm.json; drain""")
        self.assertEqual(lines, ["drained", "exit 3"])

    def test_a_prepared_sandbox_that_still_runs_stops_the_drain(self):
        lines = self.run_case("""
            mkdir -p $disk/jails/firecracker/one; echo '{"owner":"internal"}' >$disk/jails/firecracker/one/vm.json
            vms 1; drain; grep -o 'restart the server' /run/stderr; ls $disk/jails/firecracker/one; tail -n 1 /run/systemctl
            vms 0; drain; echo drained""")
        self.assertEqual(lines[:3], ["exit 3", "restart the server", "vm.json"])
        # The runtime ends it when it starts again.
        self.assertTrue(lines[3].startswith("start ") and "paperplanes-node.service" in lines[3], lines)
        self.assertEqual(lines[4:], ["drained"])

    def test_a_virtual_machine_that_is_just_ending_does_not_stop_the_drain(self):
        lines = self.run_case("""
            vms 1; (sleep 1; vms 0) & drain; echo drained""")
        self.assertEqual(lines, ["drained"])

    def test_a_drain_that_cannot_look_at_the_disk_refuses(self):
        lines = self.run_case("""
            touch /run/no-disk; drain; grep -c -- --now /run/systemctl || :
            rm /run/no-disk; echo "$(stat -c %Hd:%Ld $disk) xfs 99999999-1111-4222-8333-444455556666 /" >/run/mounted
            drain; rm /run/mounted; drain; echo drained""")
        # It never even stopped the runtime.
        self.assertEqual(lines, ["exit 4", "0", "exit 4", "drained"])

    def test_a_search_that_fails_is_never_an_empty_disk(self):
        lines = self.run_case("""
            printf '#!/bin/bash\\n/usr/bin/find "$@"; exit 1\\n' >/run/find; chmod 755 /run/find
            PATH=/run:$PATH; drain; tail -n 1 /run/systemctl""")
        self.assertEqual(lines[0], "exit 1")
        self.assertTrue(lines[1].startswith("start "), lines)

    def test_a_drain_before_the_first_mount_needs_no_disk(self):
        lines = self.run_case("""
            unit='/etc/systemd/system/var-lib-paperplanes\\x2dsandboxes.mount'
            rm "$unit"; sed -i '/x2dsandboxes/s/"state":"owned"}}/"state":"publishing"}}/' $state/runtime-ownership.json
            touch /run/no-disk; drain; echo drained""")
        self.assertEqual(lines, ["drained"])

    def test_removal_finishes_and_lists_an_edited_file(self):
        lines = self.run_case("""
            sed -i s/1/2/ /etc/paperplanes/server.env
            host remove-runtime; host remove-runtime; cat /etc/paperplanes/server.env
            ls /etc/paperplanes $data/server""")
        kept = "/etc/paperplanes/server.env"
        self.assertEqual(lines[:3], [kept, kept, "MAX_SANDBOXES=2"])
        self.assertNotIn("node.env", lines)
        self.assertNotIn("runtime.sqlite3", lines)

    def test_the_hosted_pilot_can_still_start_after_the_runtime_is_removed(self):
        lines = self.run_case("""
            own /etc/pilot/hosted-lifecycle.token secret
            host remove-runtime; ls /etc/paperplanes; cat /etc/pilot/hosted-lifecycle.token""")
        self.assertEqual(lines, ["secret"])

    def test_a_changed_file_of_the_hosted_pilot_is_listed(self):
        lines = self.run_case("""
            own /etc/pilot/hosted-lifecycle.token secret; own /etc/pilot/datacenter-host v1
            host remove-runtime; echo changed | tee -a /etc/pilot/* >/dev/null
            host remove-runtime; rm /etc/pilot/*; host remove-runtime""")
        # A token is deleted with the Pilot that uses it, even when someone changed it.
        self.assertEqual(lines, ["/etc/pilot/datacenter-host"])

    def test_only_the_approved_filesystem_is_cleared(self):
        lines = self.run_case(f"""
            echo "$(stat -c %Hd:%Ld $disk) xfs 99999999-1111-4222-8333-444455556666 /" >/run/mounted
            host clear-disk {UUID}; cat $disk/snapshots/image
            echo "1:99 xfs {UUID} /" >/run/mounted
            host clear-disk {UUID}; cat $disk/snapshots/image
            rm /run/mounted; touch /run/no-disk
            host clear-disk {UUID}; cat $disk/snapshots/image
            rm /run/no-disk
            host clear-disk {UUID}; ls -A $disk; echo cleared""")
        self.assertEqual(lines, ["exit 1", "customer"] * 3 + ["cleared"])

    def test_a_disk_that_cannot_be_mounted_is_never_reported_as_empty(self):
        lines = self.run_case("""
            host remove-runtime; rm -f /run/mounted; host clear-disk {uuid}; cat $disk/snapshots/image
            """.replace("{uuid}", UUID))
        self.assertEqual(lines, ["exit 1", "customer"])

    def test_a_stop_before_the_first_mount_leaves_nothing_to_clear(self):
        lines = self.run_case(f"""
            unit='/etc/systemd/system/var-lib-paperplanes\\x2dsandboxes.mount'
            rm "$unit"; sed -i '/x2dsandboxes/s/"state":"owned"}}}}/"state":"publishing"}}}}/' $state/runtime-ownership.json
            touch /run/no-disk; host clear-disk {UUID}; echo skipped""")
        self.assertEqual(lines, ["skipped"])

    def test_forwarding_and_redirects_return_to_their_values(self):
        lines = self.run_case("""
            values() { sysctl -n net.ipv4.ip_forward net.ipv4.conf.all.accept_redirects | xargs; }
            sysctl -qw net.ipv4.ip_forward=0 net.ipv4.conf.all.accept_redirects=0
            rm $state/baseline.json; host baseline
            sysctl -qw net.ipv4.ip_forward=1; host remove-runtime; values
            sysctl -qw net.ipv4.ip_forward=1
            nft 'add table ip nat; add chain ip nat POSTROUTING { type nat hook postrouting priority 100; }'
            host remove-runtime; values; nft flush ruleset
            sysctl -qw net.ipv4.ip_forward=1; ip link add br0 type bridge
            host remove-runtime; values; ip link delete br0
            nft 'add table ip filter; add chain ip filter FORWARD { type filter hook forward priority 0; policy drop; }'
            host remove-runtime; values
            mkdir /etc/ufw /etc/default; echo ENABLED=yes >/etc/ufw/ufw.conf
            for used in 'net/ipv4/ip_forward=1 /etc/ufw/sysctl.conf' '-A_ufw-user-forward_-j_ACCEPT /etc/ufw/user.rules' \\
                'DEFAULT_FORWARD_POLICY="ACCEPT" /etc/default/ufw'; do
                set -- $used; echo "${1//_-/ -}" | sed 's/^-A_/-A /' >$2; host remove-runtime; values; rm $2
            done
            nft 'add table inet mine; add chain inet mine routes { type filter hook forward priority 0; }'
            host remove-runtime; values; nft delete table inet mine
            echo '#net/ipv4/ip_forward=1' >/etc/ufw/sysctl.conf
            printf '#!/bin/bash\\n[[ $* != "list ruleset" ]] || exit 1; exec /usr/sbin/nft "$@"\\n' >/run/nft; chmod 755 /run/nft
            PATH=/run:$PATH host remove-runtime; values; rm /run/nft
            host remove-runtime; values""")
        self.assertEqual(lines[0], "0 0")
        for kept in range(1, 17, 2):
            self.assertIn("forwarding stays on", lines[kept])
            self.assertEqual(lines[kept + 1], "1 0")
        # ufw alone does not route anything.
        self.assertEqual(lines[17:], ["0 0"])

    def test_folders_from_a_power_cut_are_removed(self):
        lines = self.run_case("""
            for path in /etc/pilot /etc/paperplanes /etc/systemd/system; do
                mkdir "$path/.paperplanes-managed.aB12cd"; echo key >"$path/.paperplanes-managed.aB12cd/payload"
            done
            host remove-runtime; find /etc -name '.paperplanes-managed*'; echo done""")
        self.assertEqual(lines, ["done"])

    def test_accounts_that_a_power_cut_removed_only_in_part_are_removed(self):
        # `paperplanes` and its group are gone from the first file but not from the shadow file.
        lines = self.run_case("""
            echo nogroup:x:65534: >>/etc/group
            printf '%s:!:20000::::::\n' root paperplanes paperplanes-owner >/etc/shadow
            printf '%s:!::\n' root nogroup paperplanes paperplanes-node paperplanes-owner >/etc/gshadow
            echo paperplanes-build:x:997:997::/:/usr/sbin/nologin >>/etc/passwd
            printf 'paperplanes-build:!:20000::::::\n' >>/etc/shadow
            printf 'paperplanes-build:x:997:\n' >>/etc/group; printf 'paperplanes-build:!::\n' >>/etc/gshadow
            touch /etc/gshadow+; rm -f /run/mounted
            host hand-back-disk >/dev/null; host hand-back-disk >/dev/null; cat /run/stderr
            cut -d: -f1 /etc/passwd /etc/group /etc/shadow /etc/gshadow | xargs; ls /etc | grep -- + || echo none""")
        self.assertEqual(lines, ["root root nogroup root paperplanes-owner root nogroup paperplanes-owner", "none"])

    def test_the_stock_scripts_refuse_a_data_center_host(self):
        lines = self.run_case("""
            for args in 'install.sh --release v9' 'install.sh --recover' 'uninstall.sh --approved --enrollment-revoked'; do
                bash /src/install/$args 2>&1 || echo "exit $?"
            done; cat /etc/paperplanes/server.env""")
        self.assertEqual([line for line in lines if line.startswith("exit")], ["exit 2", "exit 2", "exit 1"])
        self.assertEqual(sum("This is a data center install." in line for line in lines), 3)
        self.assertEqual(lines[-1], "MAX_SANDBOXES=1")

    def test_a_server_with_its_own_proxy_gets_no_second_one(self):
        lines = self.run_case("""
            host managed-address; host no-such-step
            mkdir /work /inputs; echo '{}' >/inputs/hosted-trust.json; config=/etc/paperplanes unit_dir=/etc/systemd/system
            work=/work max_sandboxes=7 disk_reserve=1 sandbox_dir=$disk
            mkdir $unit_dir/paperplanes-server.service.d; echo 'pilot:x:0:' >>/etc/group; echo 'paperplanes:x:0:' >>/etc/group
            source_dir=/src; source /src/deploy/terraform/aws/host/durable_files.sh
            source /src/install/managed-staging.sh; source /src/install/datacenter-hosted.sh
            paperplanes_render_hosted_config() { echo '{}'; }
            paperplanes_data_proxy_location() { echo; }
            python3 - <<'PY' >/inputs/hosted-trust.json
import json
print(json.dumps({"data_origin": "https://p-1.example.test", "data_listener_enabled": True, "max_sandboxes": 7,
    "management_url": "http://127.0.0.1:8081", "lifecycle_token_file": "/etc/pilot/hosted-lifecycle.token",
    "customer_delete_token_file": "/etc/pilot/hosted-customer-delete.token",
    "trust_admin_token_file": "/etc/pilot/hosted-trust-admin.token",
    "state_file": "/var/lib/pilot/hosted-state.json", "profiles": [{}]}))
PY
            sha="$(sha256sum /inputs/hosted-trust.json | cut -d ' ' -f 1)"
            settings() { jq -n --arg sha "$sha" --arg hex "$(printf 'a%.0s' {1..64})" "$1"' + {hosted_trust_sha256:$sha,
                console_origin:"https://console.example.test", probe_token:$hex, probe_digest:$hex}' >/inputs/stage.json; }
            settings '{managed_address: true}'; stage_managed_hosted /inputs/stage.json
            ls /etc/paperplanes /etc/pilot; ls $unit_dir | grep -c proxy || :
            settings '{}'; stage_managed_hosted /inputs/stage.json; ls $unit_dir | grep proxy""")
        self.assertEqual(lines[0], "exit 2")
        managed = lines[1:lines.index("0")]
        self.assertIn("hosted.json", managed)
        self.assertIn("datacenter-host", managed)
        self.assertFalse([name for name in managed if "proxy" in name or "probe" in name], managed)
        self.assertEqual(lines[-1], "paperplanes-datacenter-proxy.service")

    def test_ipv6_listener_follows_the_kernel(self):
        lines = self.run_case("""
            source /src/install/datacenter-hosted.sh
            ipv6_listener; mount -t tmpfs none /proc; ipv6_listener; echo end""")
        self.assertEqual([line.strip() for line in lines], ["listen [::]:443 ssl;", "end"])


if __name__ == "__main__":
    unittest.main()
