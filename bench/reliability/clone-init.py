#!/usr/bin/env python3
"""Run the isolated Firecracker clone-init test in a delegated fixture cgroup."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile


HERE = Path(__file__).resolve()
INSTALLED = Path('/usr/local/libexec/paperplanes-bench/reliability/clone-init.py')
TEST = INSTALLED.with_name('clone-stress')
TEST_CASE = 'firecracker::warm::metal_tests::concurrent_pool_adoption_stress'
UNIT = 'paperplanes-reliability-clone-init.service'
UNIT_GROUP = f'0::/system.slice/{UNIT}'
CGROUP = Path('/sys/fs/cgroup')


def run(*argv, **kwargs):
    return subprocess.run(argv, check=True, **kwargs)


def enter_leaf(root):
    members = root / 'cgroup.procs'
    pids = {int(pid) for pid in members.read_text().split()}
    if os.getpid() not in pids or not pids <= {os.getpid(), os.getppid()}:
        raise RuntimeError('The delegated clone cgroup contains unrelated processes')
    leaf = root / 'driver'
    leaf.mkdir()
    for pid in sorted(pids):
        (leaf / 'cgroup.procs').write_text(str(pid))
    if members.read_text().strip():
        raise RuntimeError('The delegated clone cgroup root still contains processes')


def run_isolated(work, check_only):
    if os.geteuid() != 0 or os.stat('/proc/self/ns/cgroup').st_ino == os.stat('/proc/1/ns/cgroup').st_ino:
        raise RuntimeError('Clone-init needs a private cgroup namespace')
    run('mount', '-t', 'tmpfs', 'tmpfs', '/run')
    run('mount', '-t', 'sysfs', 'sysfs', '/sys')
    run('mount', '-t', 'cgroup2', 'cgroup2', str(CGROUP))
    enter_leaf(CGROUP)
    if check_only:
        (CGROUP / 'cgroup.subtree_control').write_text('+io')
        if 'io' not in (CGROUP / 'cgroup.subtree_control').read_text().split():
            raise RuntimeError('The isolated clone cgroup cannot enable the I/O controller')
        return
    run('ip', 'link', 'set', 'lo', 'up')
    run('sysctl', '-qw', 'net.ipv4.ip_forward=1')
    env = {**os.environ, 'PP_WARM_POOL_TEST_DIR': str(work),
           'PP_WARM_POOL_TEST_FIRECRACKER': '/usr/local/bin/firecracker',
           'PP_WARM_POOL_TEST_JAILER': '/usr/local/bin/jailer',
           'PP_WARM_POOL_TEST_WIDTH': '1', 'PP_WARM_POOL_TEST_ROUNDS': '10'}
    run(str(TEST), '--ignored', '--exact', TEST_CASE,
        '--nocapture', env=env, stdout=sys.stderr)


def run_fixture(storage, check_only):
    if os.geteuid() != 0 or Path('/proc/self/cgroup').read_text().strip() != UNIT_GROUP:
        raise RuntimeError('Launch clone-init through its delegated systemd unit')
    for tool in (TEST, Path('/usr/local/bin/firecracker'), Path('/usr/local/bin/jailer')):
        if not tool.is_file() or not os.access(tool, os.X_OK):
            raise RuntimeError(f'Missing clone fixture executable {tool.name}')
    if not Path('/dev/kvm').is_char_device():
        raise RuntimeError('Clone-init needs KVM')
    listed = run(str(TEST), '--ignored', '--exact', TEST_CASE, '--list', capture_output=True, text=True).stdout
    if f'{TEST_CASE}: test' not in listed.splitlines():
        raise RuntimeError('The clone fixture executable does not contain the required test')
    assets = Path('/var/lib/paperplanes/assets')
    base = (assets / 'agent-rootfs.ext4').resolve(strict=True)
    if not re.fullmatch(r'agent-rootfs-[a-f0-9]{64}\.ext4', base.name):
        raise RuntimeError('Clone-init needs the verified guest image')
    with (tempfile.TemporaryDirectory(prefix='ppcl.', dir='/srv') as working,
          tempfile.TemporaryDirectory(prefix='.ppcl.', dir=storage) as disk):
        work = Path(working)
        for directory in ('assets', 'state', 's'):
            (work / directory).mkdir()
        run('mount', '--bind', disk, str(work / 's'))
        try:
            for name in ('linux-x86_64.vmlinux', 'agent-rootfs.pp-guest'):
                (work / 'assets' / name).symlink_to((assets / name).resolve(strict=True))
            image = work / 's' / 'base-images' / base.name
            image.parent.mkdir()
            run('cp', '--reflink=always', '--preserve=mode', str(base), str(image))
            (work / 'assets' / 'agent-rootfs.ext4').symlink_to(image)
            run('unshare', '--mount', '--net', '--cgroup', '--propagation', 'private',
                sys.executable, '-B', str(HERE), '--namespace', str(work),
                *(['--check-only'] if check_only else []))
        finally:
            run('umount', str(work / 's'))
    print(json.dumps({'passed': True, 'check_only': check_only,
                      'evidence': {'fixture': 'concurrent_pool_adoption_stress', 'rounds': 10, 'width': 1}}))


def run_remote(host, storage, check_only):
    if not re.fullmatch(r'[a-zA-Z0-9_.@:-]+', host or '') or not Path(storage or '').is_absolute():
        raise ValueError('Provide the fixture SSH host and absolute sandbox directory')
    ssh = ('ssh', '-nT', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=5', '--', host)
    digest = run(*ssh, shlex.join(('sudo', '-n', 'sha256sum', '--', str(INSTALLED))),
                 capture_output=True, text=True, timeout=15).stdout.split()[0]
    if digest != hashlib.sha256(HERE.read_bytes()).hexdigest():
        raise RuntimeError('The installed clone fixture script does not match the runner')
    command = ('sudo', '-n', 'systemd-run', '--quiet', '--wait', '--pipe', '--collect', f'--unit={UNIT}',
               '--slice=system.slice', '--property=Delegate=yes', '/usr/bin/python3', '-B', str(INSTALLED),
               '--fixture', storage, *(['--check-only'] if check_only else []))
    run(*ssh, shlex.join(command))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check-only', action='store_true')
    parser.add_argument('--host')
    parser.add_argument('--storage')
    local = parser.add_mutually_exclusive_group()
    local.add_argument('--fixture', type=Path, help=argparse.SUPPRESS)
    local.add_argument('--namespace', type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.namespace:
        run_isolated(args.namespace, args.check_only)
    elif args.fixture:
        run_fixture(args.fixture, args.check_only)
    else:
        context = json.loads(os.environ.get('PP_RELIABILITY_CONTEXT', '{}'))
        run_remote(args.host or context.get('fixture_host'), args.storage or context.get('storage_dir'), args.check_only)


if __name__ == '__main__':
    try:
        main()
    except subprocess.CalledProcessError as error:
        # Commands already reported their own diagnostics.
        raise SystemExit(error.returncode if error.returncode > 0 else 128 - error.returncode) from None
