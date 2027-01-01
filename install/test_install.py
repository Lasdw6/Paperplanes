from pathlib import Path
import os
import re
import subprocess
import tempfile
import unittest
from time import time


IS_ROOT = os.name == "posix" and os.geteuid() == 0


class InstallTest(unittest.TestCase):
    root = Path(__file__).resolve().parents[1]
    helper = root / "deploy/terraform/aws/host/durable_files.sh"

    def test_disk_release_requires_explicit_guided_enrollment(self):
        script = self.root / "deploy/terraform/aws/host/enroll.sh"
        for flag, fresh, enabled in ((None, "true", False), ("0", "true", False),
                                     ("1", "false", False), ("1", "true", True)):
            with self.subTest(flag=flag, fresh=fresh):
                env = {key: value for key, value in os.environ.items() if key != "PP_GUIDED_RELEASE_FINISHED_DISKS"}
                if flag is not None:
                    env["PP_GUIDED_RELEASE_FINISHED_DISKS"] = flag
                result = subprocess.run(["bash", "-c", 'source "$1"; enable_guided_disk_release "$2"',
                                         "enrollment-fixture", str(script), fresh], env=env)
                self.assertEqual(result.returncode, 0 if enabled else 1)

    def test_data_center_and_aws_servers_get_the_same_hosted_settings(self):
        def lines(script, first, last):
            text = (self.root / script).read_text(encoding="utf-8")
            text = text[text.index(first):]
            return [line.strip().replace("\\$", "$") for line in text[:text.index(last)].split("\n") if line.strip()]

        for first, last in ((r"jq --argjson retained", "}' \"$"), ("location /data/v1/ {", "}")):
            aws = lines("deploy/terraform/aws/host/enroll.sh", first, last)
            data_center = lines("install/hosted-config.sh", first, last)
            self.assertGreater(len(aws), 5)
            self.assertEqual(aws[1:], data_center[1:])

    def test_wrong_release_checksum_is_reported(self):
        source = (self.root / "install/install.sh").read_text(encoding="utf-8")
        checks = source[source.index("checksum_failed() {"):source.index("    if grep -q '  guest-protocol$'")] + "fi\n"
        with tempfile.TemporaryDirectory() as build:
            script = """
build="$1"; release=v1; live_upgrade=1; release_artifacts_dir=; manifest=unused
release_checksums_sha256="$(printf '%064d' 0)"
jq() { echo unused; }
as_builder() { if [[ "$1" == curl ]]; then echo sums >"$build/SHA256SUMS"; else (cd "$build" && "$@"); fi; }
""" + checks + "echo installed\n"
            result = subprocess.run(["bash", "-euo", "pipefail", "-c", script, "bash", build],
                                    capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn("SHA256SUMS for v1 does not match --release-checksums-sha256", result.stderr)

    def test_persistent_writes_use_durable_helpers(self):
        # The remaining direct writes are staging files, advisory locks or
        # publications with their own directory sync (links and backup retirement).
        allowed = {
            "install/install.sh": [
                r'cp -R -- .* "\$build/source"',
                r'install -o .* "\$build/\$file"',
                r'install -m .* "\$candidate/"',
                r'cp --reflink=auto --sparse=always -- "\$rootfs" "\$staged_rootfs"',
                r'ln -- "\$staged_rootfs" "\$base_image"',
                r'ln -sfnT -- "\$base_image" "\$data/assets/agent-rootfs.ext4"',
                r'openssl rand -hex 32 > "\$work/node.token"',
                r'exec \{installer_lock_fd\}<>"\$data/node/installer.lock"',
            ],
            "install/live_upgrade_helpers.sh": [
                r'cp -a --reflink=auto -- "\$3" "\$1"',
                r'if ! mv -fT -- "\$upgrade_backup" "\$retired"; then',
                r'exec \{node_lock_fd\}<>"\$data/node/node.lock" \|\| return 1',
                r'exec \{handoff_fd\}<>"\$data/node/upgrade-handoff.lock" \|\| exit 1',
            ],
            "deploy/terraform/aws/host/bootstrap.sh": [
                r'jq -n .* > "\$stage/tokens.json"',
                # $profile_dir is inside $stage. The installer publishes its files durably.
                r'cp -- "\$stage/runtime/profiles/"\*\.json "\$profile_dir/"',
                r'jq \x27.* "\$stage/runtime/profiles/agent\.json" > "\$profile_dir/agent\.json"',
                r'\x27 "\$profile_dir/agent\.json" > "\$stage/agent\.json"',
                r'mv -- "\$stage/agent\.json" "\$profile_dir/agent\.json"',
            ],
            "deploy/terraform/aws/host/aws-cli.sh": [],
            "deploy/terraform/aws/host/enroll.sh": [
                r'install -m 0600 "\$[12]" "\$stage/(pilot.zip|trust.json)"',
                r'exec 9<>"\$credentials/enroll.lock"',
                r'jq -n .* > "\$stage/token.json"',
                r'}\x27 "\$trust" > "\$stage/hosted.json"',
            ],
        }
        raw_copy = re.compile(r'(^|[;&|!]\s*|\bthen\s+|\bdo\s+)(?:cp|install(?! -d\b)|ln|mv|tee|touch)\s')
        file_redirect = re.compile(r'(?:^|[\s\d<])>>?\s*"?(\$[\w{][^\s"]*|/[^>\s"]+)')
        for script, exceptions in allowed.items():
            for command in (self.root / script).read_text().replace("\\\n", " ").splitlines():
                command = command.strip()
                if command.startswith("#"):
                    continue
                target = file_redirect.search(command)
                if raw_copy.search(command) or (target and not target[1].startswith("/dev/")):
                    with self.subTest(script=script, command=command):
                        self.assertTrue(any(re.fullmatch(pattern, command) for pattern in exceptions), command)

    def test_directory_mutations_are_followed_by_their_syncs(self):
        required = {
            "install/install.sh": {
                'install -d -m 0755 "$node_dropin" "$server_dropin"': ('sync -- "$unit_dir"', 22),
                'install -d -m 0755 "$dropin"': ('sync -- "$unit_dir"', 7),
                'install -d -m 0755 "$data"': ('sync -- "$data/node" "$data" "${data%/*}"', 6),
                'install -d -m 0700 "$data/node"': (
                    'sync -- "$data/node" "$data" "${data%/*}"|sync -- "$data" "$sandbox_dir"', 5),
                'install -d -m 0755 "$data" "$data/assets" "$sandbox_dir/base-images"': ('sync -- "$data" "$sandbox_dir"', 3),
                'install -d -m 0750 -o paperplanes -g paperplanes "$state_dir"': (
                    'sync -- "$state_dir" "$data" "$config" "${config%/*}"', 3),
                'install -d -m 0750 -g paperplanes "$config" "$config/profiles"': (
                    'sync -- "$state_dir" "$data" "$config" "${config%/*}"', 2),
                'install -d -m 0755 "$sysctl_dir"': ('sync -- "${sysctl_dir%/*}"', 3),
                'ln -- "$staged_rootfs" "$base_image"': ('sync -- "$sandbox_dir/base-images"', 6),
                'ln -sfnT -- "$base_image" "$data/assets/agent-rootfs.ext4"': ('sync -- "$data/assets"', 2),
                'systemctl enable --now paperplanes-node.socket paperplanes-node.service paperplanes-server.service': (
                    'sync -- "$unit_dir/multi-user.target.wants" "$unit_dir/sockets.target.wants" "$unit_dir"', 3),
            },
            "deploy/terraform/aws/host/bootstrap.sh": {
                'systemctl enable --now snap.amazon-ssm-agent.amazon-ssm-agent.service': ('sync', 5),
                'systemctl enable --now amazon-ssm-agent.service': ('sync', 3),
                'systemctl enable --now paperplanes-spot.timer': (
                    'sync -- /etc/systemd/system/timers.target.wants /etc/systemd/system', 2),
                'install -d -m 0755 "$mountpoint"': ('sync -- "${mountpoint%/*}"', 2),
                'install -d -m 0700 "$credentials"': ('sync -- "${credentials%/*}"', 2),
                'install -d -m 0755 "$node_dropin"': ('sync -- /etc/systemd/system', 6),
                'systemctl disable --now nginx': ('sync', 1),
            },
            "deploy/terraform/aws/host/enroll.sh": {
                'install -d -m 0750 -o root -g pilot /etc/pilot': ('sync -- /etc/pilot /etc', 2),
                'install -d -m 0700 /etc/nginx/paperplanes-tls': ('sync -- /etc/nginx', 4),
                'install -d -m 0755 /etc/systemd/system/paperplanes-server.service.d': (
                    'sync -- /etc/systemd/system', 8),
                'systemctl enable --now nginx': ('sync', 4),
            },
            "deploy/terraform/aws/host/aws-cli.sh": {},
            "install/live_upgrade_helpers.sh": {},
        }
        work_directories = {
            'install -d -m 0700 -o paperplanes-build -g paperplanes-build "$build"',
            'install -d -m 0711 "$candidate"',
            'install -d -m 0700 "$profile_dir"',
        }
        mutation = re.compile(
            r'(?:^|[;&|!]\s*|\b(?:if|elif|then|do)\s+)(?:install\s+-d\b|'
            r'systemctl\s+(?:-\S+\s+)*(?:enable|disable)\b|sed\s+(?:-\S+\s+)*?(?:-\w*i\S*|--in-place\b)|ln\s)'
        )
        bootstrap = (self.root / "deploy/terraform/aws/host/bootstrap.sh").read_text()
        self.assertEqual(re.findall(r"^\s*profile_dir=(.*)$", bootstrap, re.M), ['"$stage/host-profiles"'])
        for script, checks in required.items():
            lines = [line.strip() for line in (self.root / script).read_text().replace("\\\n", " ").splitlines()]
            for index, command in enumerate(lines):
                if command.startswith("#") or command in work_directories or not mutation.search(command):
                    continue
                with self.subTest(script=script, command=command):
                    self.assertIn(command, checks, f"No sync specified for {command}")
                    barriers, limit = checks[command]
                    following = lines[index + 1:index + limit + 1]
                    self.assertTrue(
                        any(barrier in following for barrier in barriers.split("|")),
                        f"Missing {barriers} after {command}",
                    )

    @unittest.skipUnless(IS_ROOT, "root-owned rootfs fixture")
    def test_live_upgrade_base_reuses_only_a_current_verified_stamp(self):
        helper = self.root / "install/live_upgrade_helpers.sh"
        with tempfile.TemporaryDirectory() as folder:
            script = r'''
source "$1"
image="$2/agent-rootfs.ext4"
printf 'original' > "$image"
chmod 0444 "$image"
read -r digest _ < <(sha256sum -- "$image")
stamp="$(verify_rootfs_base "$image" "$digest")"
# An unchanged file uses its cached verification, even without a hasher.
(sha256sum() { return 1; }; validate_rootfs_base "$image" "$digest" "$stamp")
cp -p -- "$image" "$2/replacement"
mv -T -- "$2/replacement" "$image"
# A different inode is independently verified, even with the same contents.
if (sha256sum() { return 1; }; validate_rootfs_base "$image" "$digest" "$stamp"); then exit 1; fi
validate_rootfs_base "$image" "$digest" "$stamp"
stamp="$(verify_rootfs_base "$image" "$digest")"
cp -p -- "$image" "$2/saved"
printf 'tampered' > "$image"
touch -r "$2/saved" "$image"
# Matching size and mtime cannot hide an in-place change.
if validate_rootfs_base "$image" "$digest" "$stamp"; then exit 1; fi
cp -p --remove-destination -- "$2/saved" "$image"
# A node that starts a sandbox during the check adds a link to the image.
sha256sum() { ln -- "$image" "$(mktemp -u -- "${image%/*}/link.XXXXXX")"; command sha256sum "$@"; }
if verify_rootfs_base "$image" "$digest"; then exit 1; fi
stamp="$(verify_rootfs_base "$image" "$digest" while-serving)"
unset -f sha256sum
# The stamp is out of date now, so the image is hashed again once the node has stopped.
if (sha256sum() { return 1; }; validate_rootfs_base "$image" "$digest" "$stamp"); then exit 1; fi
validate_rootfs_base "$image" "$digest" "$stamp"
# A change of the contents during the check is still refused.
sha256sum() { command sha256sum "$@"; chmod 0644 "$image"; printf 'tampered' > "$image"; chmod 0444 "$image"; }
if verify_rootfs_base "$image" "$digest" while-serving; then exit 1; fi
unset -f sha256sum
rm -- "$image"
ln -s -- "$2/saved" "$image"
if validate_rootfs_base "$image" "$digest" "$stamp"; then exit 1; fi
'''
            subprocess.run(["bash", "-eu", "-c", script, "bash", str(helper), folder], check=True)

    def test_dropin_parent_is_synced_after_both_files_are_written(self):
        installer = self.root / "install/install.sh"
        with tempfile.TemporaryDirectory() as folder:
            script = r'''
source "$1"
sync() {
    if [[ "$2" == "$unit_dir" ]]; then
        [[ -s "$unit_dir/paperplanes-node.service.d/storage.conf" &&
           -s "$unit_dir/paperplanes-server.service.d/storage.conf" ]] || return 92
        printf 'parent\n'
    fi
}
unit_dir="$2"
install_storage_dropins "$unit_dir" /mnt/sandboxes /var/lib/paperplanes/server
'''
            result = subprocess.run(
                ["bash", "-eu", "-c", script, "bash", installer, folder],
                check=False, capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("parent", result.stdout.splitlines())

    def test_durable_write_refuses_a_symlink_in_the_staging_path(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            reference = directory / "reference"
            reference.write_text("original")
            reference.chmod(0o640)
            script = r'''
source "$1"
mktemp() { printf '%s\n' "$fixture/staging"; }
fixture="$2"
durable_write 0600 "$2/published" printf 'generated'
'''
            # Supply invalid staging entries in a disposable fixture.
            staging = directory / "staging"
            for link in (staging, staging / "payload"):
                with self.subTest(link=link.name):
                    if link == staging / "payload":
                        staging.unlink()
                        staging.mkdir(mode=0o700)
                    link.symlink_to(reference)
                    result = subprocess.run(
                        ["bash", "-eu", "-c", script, "bash", self.helper, directory],
                        check=False, capture_output=True, text=True,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(reference.read_text(), "original")
                    self.assertEqual(reference.stat().st_mode & 0o777, 0o640)
                    self.assertFalse((directory / "published").exists())

    @unittest.skipUnless(IS_ROOT, "uses a staging directory owned by another UID")
    def test_durable_write_refuses_a_foreign_staging_directory(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            foreign = directory / "foreign"
            foreign.mkdir(mode=0o700)
            os.chown(foreign, 65534, -1)
            link = directory / "link"
            link.symlink_to(foreign, target_is_directory=True)
            script = (
                'source "$1"; fixture="$2"; mktemp() { printf "%s\\n" "$fixture"; }; '
                'durable_write 0600 "$3" printf generated'
            )
            destination = directory / "published"
            for staging in (link, foreign):
                with self.subTest(staging=staging.name):
                    result = subprocess.run(
                        ["bash", "-eu", "-c", script, "bash", self.helper, staging, destination],
                        check=False,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(list(foreign.iterdir()), [])
                    self.assertFalse(destination.exists())

    def test_durable_write_refuses_a_staging_directory_with_wrong_mode(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            staging = directory / "staging"
            staging.mkdir()
            staging.chmod(0o755)
            script = (
                'source "$1"; fixture="$2"; mktemp() { printf "%s\\n" "$fixture/staging"; }; '
                'durable_write 0600 "$fixture/published" printf generated'
            )
            result = subprocess.run(
                ["bash", "-eu", "-c", script, "bash", self.helper, directory], check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(list(staging.iterdir()), [])
            self.assertFalse((directory / "published").exists())

    def test_durable_write_refuses_a_renamed_staging_directory(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            (directory / "staging").mkdir(mode=0o700)
            script = r"""
source "$1"
fixture="$2"
mktemp() { printf '%s\n' "$fixture/staging"; }
readlink() {
    # Simulate a name change after the private directory was opened.
    command mv -- "$fixture/staging" "$fixture/renamed"
    command readlink "$@"
}
durable_write 0600 "$fixture/published" printf generated
"""
            result = subprocess.run(
                ["bash", "-eu", "-c", script, "bash", self.helper, directory], check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(list((directory / "renamed").iterdir()), [])
            self.assertFalse((directory / "published").exists())

    def test_durable_write_replaces_a_destination_symlink_without_following_it(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            reference = directory / "reference"
            reference.write_text("original")
            reference.chmod(0o640)
            destination = directory / "published"
            destination.symlink_to(reference)
            script = 'source "$1"; durable_write preserve "$2" printf generated'
            subprocess.run(["bash", "-eu", "-c", script, "bash", self.helper, destination], check=True)
            self.assertFalse(destination.is_symlink())
            self.assertEqual(destination.read_text(), "generated")
            self.assertEqual(destination.stat().st_mode & 0o777, 0o600)
            self.assertEqual(reference.read_text(), "original")
            self.assertEqual(reference.stat().st_mode & 0o777, 0o640)

    def test_durable_write_refuses_a_destination_directory(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            reference = directory / "reference"
            reference.write_text("original")
            destination = directory / "published"
            destination.mkdir()
            (destination / "link").symlink_to(reference)
            script = 'source "$1"; durable_write 0600 "$2" printf generated'
            result = subprocess.run(
                ["bash", "-eu", "-c", script, "bash", self.helper, destination],
                check=False, capture_output=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(reference.read_text(), "original")
            self.assertEqual(list(destination.iterdir()), [destination / "link"])
            self.assertTrue((destination / "link").is_symlink())
            self.assertCountEqual(directory.iterdir(), [destination, reference])

    @unittest.skipUnless(IS_ROOT, "prunes root-owned directories")
    def test_durable_write_prunes_only_stale_private_staging_directories(self):
        with tempfile.TemporaryDirectory() as folder:
            directory = Path(folder)
            old = time() - 600
            stale = directory / ".paperplanes-write.stale"
            active = directory / ".paperplanes-write.active"
            fresh = directory / ".paperplanes-write.fresh"
            public = directory / ".paperplanes-write.public"
            foreign = directory / ".paperplanes-write.foreign"
            unrelated = directory / "unrelated"
            symlink = directory / ".paperplanes-write.link"
            for item in (stale, active, fresh, public, foreign, unrelated):
                item.mkdir(mode=0o700)
                (item / "payload").write_text("fixture")
                if item != fresh:
                    os.utime(item, (old, old))
            public.chmod(0o755)
            symlink.symlink_to(unrelated, target_is_directory=True)
            os.chown(foreign, 65534, -1)
            (stale / "payload").unlink()
            (stale / "payload").symlink_to(unrelated, target_is_directory=True)
            os.utime(stale, (old, old))
            destination = directory / "published"
            script = (
                'source "$1"; exec 9<"$2"; flock -n 9; '
                'durable_write 0600 "$3" printf generated'
            )
            subprocess.run(["bash", "-eu", "-c", script, "bash", self.helper, active, destination], check=True)
            self.assertFalse(stale.exists())
            self.assertEqual(destination.read_text(), "generated")
            for kept in (active, fresh, public, foreign, unrelated, symlink):
                with self.subTest(kept=kept.name):
                    self.assertEqual((kept / "payload").read_text(), "fixture")
            self.assertTrue(symlink.is_symlink())

    def test_aws_cli_flushes_the_install_before_checking_version(self):
        source = self.root / "deploy/terraform/aws/host/aws-cli.sh"
        with tempfile.TemporaryDirectory() as folder:
            fixture = Path(folder)
            script = r'''
source "$1"
curl() { :; }
sha256sum() { cat >/dev/null; }
unzip() {
    mkdir "$4/aws"
    printf '#!/usr/bin/env bash\nprintf "install\\n"\n' > "$4/aws/install"
    chmod +x "$4/aws/install"
}
sync() { printf 'sync\n'; }
aws_version() { printf 'aws-cli/2.34.0 fixture\n'; }
install_aws_cli_v2
'''
            helper = fixture / "aws-cli.sh"
            helper.write_text(source.read_text().replace('/usr/local/bin/aws --version', 'aws_version'))
            result = subprocess.run(
                ["bash", "-eu", "-c", script, "bash", helper], check=True, capture_output=True, text=True,
            )
            self.assertEqual(result.stdout.splitlines(), ["install", "sync", "aws-cli/2.34.0 fixture"])

    def test_durable_install_syncs_file_before_replacement_and_directory_after(self):
        with tempfile.TemporaryDirectory() as folder:
            original = Path(folder) / "source"
            destination = Path(folder) / "installed file"
            original.write_bytes(b"candidate")
            script = r'''
source "$1"
target="$3"
failure="$4"
sync() {
    if [[ -d "$2" ]]; then
        [[ "$2" == "$(dirname -- "$target")" ]] || return 91
        [[ "$(cat -- "$target")" == candidate ]] || return 92
        printf 'directory\n'
        [[ "$failure" != directory ]] || return 1
    else
        local staged_dir
        staged_dir="$(realpath -e -- "$(dirname -- "$2")")"
        [[ "$(dirname -- "$staged_dir")" == "$(dirname -- "$target")" ]] || return 93
        [[ "$(stat -c %a -- "$staged_dir")" == 700 ]] || return 93
        [[ "$(cat -- "$2")" == candidate && "$(cat -- "$target")" == previous ]] || return 94
        [[ "$(stat -c %a -- "$2")" == 751 ]] || return 95
        printf 'file\n'
        [[ "$failure" != file ]] || return 1
    fi
    command sync "$1" "$2"
}
durable_install 0751 "$2" "$3"
'''
            for failure, expected, contents, events in [
                ("", 0, b"candidate", ["file", "directory"]),
                ("file", 1, b"previous", ["file"]),
                ("directory", 1, b"candidate", ["file", "directory"]),
            ]:
                with self.subTest(failure=failure):
                    destination.write_bytes(b"previous")
                    result = subprocess.run(
                        ["bash", "-eu", "-c", script, "bash", self.helper, original, destination, failure],
                        check=False, capture_output=True, text=True,
                    )
                    self.assertEqual(result.returncode, expected, result.stderr)
                    self.assertEqual(result.stdout.splitlines(), events)
                    self.assertEqual(destination.read_bytes(), contents)
                    self.assertCountEqual(Path(folder).iterdir(), [original, destination])

    def test_failed_generator_does_not_replace_existing_file(self):
        with tempfile.TemporaryDirectory() as folder:
            destination = Path(folder) / "generated.conf"
            destination.write_text("complete")
            script = ('source "$1"; partial() { printf incomplete; return 1; }; '
                      'durable_write preserve "$2" partial')
            result = subprocess.run(["bash", "-eu", "-c", script, "bash", self.helper, destination], check=False)
            self.assertEqual(result.returncode, 1)
            self.assertEqual(destination.read_text(), "complete")
            self.assertEqual(list(Path(folder).iterdir()), [destination])

    def test_node_never_stops_trying_to_start(self):
        unit = Path(__file__).with_name("paperplanes-node.service").read_text()
        self.assertIn("\nStartLimitIntervalSec=0\n", unit.split("[Service]")[0])
        self.assertIn("\nRestart=on-failure\n", unit)

    def test_storage_dropins_are_written_on_install_and_upgrade(self):
        source = Path(__file__).with_name("install.sh").resolve()
        with tempfile.TemporaryDirectory() as folder:
            unit_dir = Path(folder)
            node_dropin = unit_dir / "paperplanes-node.service.d" / "storage.conf"
            server_dropin = unit_dir / "paperplanes-server.service.d" / "storage.conf"
            state_dir = "/var/lib/paperplanes/server"
            command = ["bash", "-ec", 'source "$1"; install_storage_dropins "$2" "$3" "$4"',
                       "bash", source, unit_dir]

            subprocess.run([*command, "/var/lib/paperplanes-sandboxes", state_dir], check=True)
            self.assertEqual(node_dropin.read_text(),
                             "[Unit]\nRequiresMountsFor=/var/lib/paperplanes-sandboxes\n\n"
                             "[Service]\nReadWritePaths=/var/lib/paperplanes-sandboxes\n")
            self.assertEqual(server_dropin.read_text(), f"[Unit]\nRequiresMountsFor={state_dir}\n")

            # Older installs already have the node drop-in.
            server_dropin.unlink()
            server_dropin.parent.rmdir()
            subprocess.run([*command, "/mnt/sandboxes", state_dir], check=True)
            self.assertEqual(node_dropin.read_text(),
                             "[Unit]\nRequiresMountsFor=/mnt/sandboxes\n\n"
                             "[Service]\nReadWritePaths=/mnt/sandboxes\n")
            self.assertEqual(server_dropin.read_text(), f"[Unit]\nRequiresMountsFor={state_dir}\n")

    def test_dedicated_ext4_mount_is_verified_inside_retryable_startup(self):
        source = Path(__file__).with_name("install.sh").resolve()
        uuid = "01234567-0123-0123-0123-0123456789ab"
        with tempfile.TemporaryDirectory() as folder:
            unit_dir = Path(folder)
            subprocess.run([
                "bash", "-ec", 'source "$1"; install_storage_dropins "$2" /mnt/sandboxes '
                '/var/lib/paperplanes/server "$3"', "bash", source, unit_dir, uuid,
            ], check=True)
            dropin = (unit_dir / "paperplanes-server.service.d/storage.conf").read_text()
            self.assertIn("RequiresMountsFor=/var/lib/paperplanes\n", dropin)
            self.assertIn("StartLimitIntervalSec=0\n", dropin)
            self.assertIn("TimeoutStartSec=35s\n", dropin)
            self.assertIn("RestartSec=5s\n", dropin)
            self.assertIn(f"ExecStartPre=+/usr/local/sbin/paperplanes-state-mount "
                          f"/var/lib/paperplanes/server {uuid}\n", dropin)
            self.assertIn(f"Environment=PP_STATE_MOUNT_UUID={uuid}\n", dropin)

    def test_mount_job_requires_the_strict_offline_check(self):
        source = Path(__file__).with_name("install.sh").resolve()
        uuid = "01234567-0123-0123-0123-0123456789ab"
        with tempfile.TemporaryDirectory() as folder:
            unit_dir = Path(folder)
            subprocess.run([
                "bash", "-ec", 'source "$1"; install_state_mount_check "$2" /var/lib/paperplanes/server "$3"',
                "bash", source, unit_dir, uuid,
            ], check=True)
            dropin = (unit_dir / "var-lib-paperplanes-server.mount.d/paperplanes-state-fsck.conf").read_text()
            instance = r"paperplanes-state-fsck@dev-disk-by\x2duuid-" + uuid.replace("-", r"\x2d") + ".service"
            self.assertEqual(dropin, f"[Unit]\nRequires={instance}\nAfter={instance}\n")

    def test_sleep_setting_is_written_only_when_chosen_and_kept_later(self):
        script = (Path(__file__).parent / "install.sh").read_text()
        cut = lambda start, end: script[script.index(start):script.index(end, script.index(start)) + len(end)]  # noqa: E731
        read = cut("previous() {", "\n}\n") + cut('sleep_enabled="${sleep_enabled:-', "\nfi\n")
        write = cut("write_node_env() {", "\n}\n")
        setup = "sandbox_dir=/s memory_reserve=1 disk_reserve=1 network_pool_size= network_setup_concurrency= node_network_args=()\n"
        for before, option, after in (
            (None, "", None), ("", "", None), (None, "true", "true"), ("true", "", "true"),
            ("false", "", "false"), ("false", "true", "true"), ("yes", "", "refused"),
        ):
            with self.subTest(before=before, option=option), tempfile.TemporaryDirectory() as directory:
                env = Path(directory, "node.env")
                if before is not None:
                    env.write_text("SANDBOX_DIR=/s\n" + (f"PP_NODE_SLEEP_ENABLED={before}\n" if before else ""))
                done = subprocess.run(
                    ["bash", "-c", f'set -euo pipefail\nconfig="$1" sleep_enabled="$2"\n{setup}{read}{write}write_node_env > "$1/new"', "_", directory, option],
                    capture_output=True, text=True,
                )
                if after == "refused":
                    self.assertEqual(done.returncode, 2)
                    self.assertIn("must be true or false", done.stderr)
                    continue
                self.assertEqual(done.returncode, 0, done.stderr)
                lines = Path(directory, "new").read_text().splitlines()
                found = [line for line in lines if "SLEEP" in line]
                self.assertEqual(found, [f"PP_NODE_SLEEP_ENABLED={after}"] if after else [])
                self.assertIn("SANDBOX_DIR=/s", lines)

    def test_recovery_checks_exact_device_and_mount_options(self):
        helper = Path(__file__).with_name("state-mount.sh").resolve()
        script = ('source "$1"; state=/var/lib/paperplanes/server; uuid=test; device_id=253:0; '
                  'verify_mount "$2"; writable_mount')
        cases = {"253:0 ext4 / rw,relatime": True, "253:1 ext4 / rw": False,
                 "253:0 ext4 /dir rw": False, "253:0 xfs / rw": False,
                 "253:0 ext4 / ro,relatime": False, "253:0 ext4 / rw,emergency_ro": False,
                 "253:0 ext4 / rw\n253:1 ext4 / rw": False}
        for record, expected in cases.items():
            with self.subTest(record=record):
                result = subprocess.run(["bash", "-ec", script, "bash", helper, record],
                                        capture_output=True)
                self.assertEqual(result.returncode == 0, expected)

    def test_offline_check_only_accepts_clean_or_corrected_ext4(self):
        helper = Path(__file__).with_name("state-mount.sh").resolve()
        script = ('source "$1"; fsck_status="$2"; '
                  'has_ext4_uuid() { return 0; }; e2fsck() { return "$fsck_status"; }; '
                  'check_filesystem /dev/disk/by-uuid/01234567-0123-0123-0123-0123456789ab')
        for status in (0, 1, 2, 4, 8):
            with self.subTest(status=status):
                result = subprocess.run(["bash", "-ec", script, "bash", helper, str(status)],
                                        capture_output=True)
                self.assertEqual(result.returncode == 0, status in (0, 1))
