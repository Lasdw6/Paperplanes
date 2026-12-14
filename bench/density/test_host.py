from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import errno
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import call, patch

from host import MIB, configured_launch_budget, drive_launch_credit, ec2_placement, ensure_empty, read, tcp_rtt


class ProcessReadTest(unittest.TestCase):
    def test_einval_during_pid_teardown_means_the_process_is_gone(self):
        path = Path('/proc/595718/mountinfo')
        with patch.object(Path, 'read_text', side_effect=OSError(errno.EINVAL, 'Invalid argument', path)):
            self.assertIsNone(read(path))

    def test_einval_outside_pid_entries_is_propagated(self):
        for path in ('/sys/fs/cgroup/cgroup.procs', '/proc/pressure/io', '/proc/595718/../../etc/hosts'):
            with self.subTest(path=path):
                error = OSError(errno.EINVAL, 'Invalid argument', path)
                with patch.object(Path, 'read_text', side_effect=error), self.assertRaises(OSError) as raised:
                    read(path)
                self.assertIs(raised.exception, error)

    @unittest.skipUnless(os.environ.get('PAPERPLANES_TEST_MOUNTINFO_CHURN') == '1', 'requires a dedicated Linux host')
    def test_read_mountinfo_while_private_mount_namespaces_exit(self):
        command = ['unshare', '--mount', '--', 'sh', '-c', 'printf ready; exec sleep 0.005']
        deadline = time.monotonic() + 180

        def churn():
            processes = samples = 0
            while time.monotonic() < deadline:
                with subprocess.Popen(command, stdout=subprocess.PIPE) as child:
                    if child.stdout.read(5) != b'ready':
                        raise RuntimeError('Could not create a private mount namespace')
                    while True:
                        read(f'/proc/{child.pid}/mountinfo')
                        samples += 1
                        if child.poll() is not None:
                            break
                        time.sleep(0.0005)
                    if child.returncode != 0:
                        raise RuntimeError(f'Mount namespace child exited {child.returncode}')
                    processes += 1
            return processes, samples

        with ThreadPoolExecutor(max_workers=4) as pool:
            totals = list(pool.map(lambda _: churn(), range(4)))
        processes, samples = map(sum, zip(*totals))
        self.assertGreater(processes, 0)
        print(f'{processes} private mount namespaces, {samples} mountinfo samples, zero errors')


class PlacementTest(unittest.TestCase):
    @patch("host.http.client.HTTPConnection")
    def test_uses_imdsv2_and_projects_instance_placement(self, connect):
        connection = connect.return_value
        response = connection.getresponse.return_value
        response.status = 200
        response.read.side_effect = [
            b"test-metadata-token",
            (b'{"instanceId":"i-0123456789abcdef0","region":"us-east-2","availabilityZone":"us-east-2c",'
             b'"privateIp":"10.0.0.12","accountId":"000000000000"}'),
            b"00:11:22:33:44:55",
            b"vpc-0123456789abcdef0",
        ]
        self.assertEqual(ec2_placement(), {
            "instance_id": "i-0123456789abcdef0", "region": "us-east-2", "availability_zone": "us-east-2c",
            "private_ip": "10.0.0.12", "vpc_id": "vpc-0123456789abcdef0",
        })
        headers = {"X-aws-ec2-metadata-token": "test-metadata-token"}
        self.assertEqual(connection.request.call_args_list, [
            call("PUT", "/latest/api/token", headers={"X-aws-ec2-metadata-token-ttl-seconds": "60"}),
            call("GET", "/latest/dynamic/instance-identity/document", headers=headers),
            call("GET", "/latest/meta-data/mac", headers=headers),
            call("GET", "/latest/meta-data/network/interfaces/macs/00:11:22:33:44:55/vpc-id", headers=headers),
        ])

    @unittest.skipUnless(hasattr(socket, "TCP_INFO"), "requires Linux TCP_INFO")
    def test_tcp_rtt_reads_fresh_kernel_samples(self):
        with closing(socket.socket(socket.AF_INET, socket.SOCK_STREAM)) as listener:
            listener.bind(("127.0.0.1", 0))
            listener.listen(32)
            samples = tcp_rtt("127.0.0.1", listener.getsockname()[1], "127.0.0.1")
        self.assertEqual(len(samples), 20)
        self.assertTrue(all(sample > 0 for sample in samples))


class LaunchCreditTest(unittest.TestCase):
    def test_drive_capacity_distinguishes_a_grant_from_the_base_bucket(self):
        bandwidth = {"size": 3072 * MIB, "refill_time": 49152}
        config = {"drives": [{"drive_id": "rootfs", "is_read_only": True},
                             {"drive_id": "upper", "is_read_only": False,
                              "rate_limiter": {"bandwidth": bandwidth}}]}
        self.assertEqual(drive_launch_credit(config)["grant_mib"], 3072)
        bandwidth.update(size=4 * MIB, refill_time=128)
        observation = drive_launch_credit(config)
        self.assertIsNone(observation["grant_mib"])
        self.assertEqual(observation["grant_upper_bound_mib"], 4)
        self.assertIsNone(drive_launch_credit({"drives": []}))

    def test_node_budget_uses_effective_flags_before_environment_defaults(self):
        node = {"flags": {"--disk-active-sandboxes": "5"},
                "disk_env": {"PP_NODE_DISK_ACTIVE_SANDBOXES": "4"}}
        self.assertEqual(configured_launch_budget(node), {
            "capacity_mib": 15360, "refill_mib_per_second": 100,
            "default_sandbox_grant_mib": 3072,
        })


class DrainCheckTest(unittest.TestCase):
    def test_only_undeleted_customer_sandboxes_block_preparation(self):
        with TemporaryDirectory() as directory:
            database = Path(directory) / "runtime.sqlite3"
            with closing(sqlite3.connect(database)) as conn, conn:
                conn.execute("CREATE TABLE sandboxes (state TEXT, deleted INTEGER)")
                conn.execute("INSERT INTO sandboxes VALUES ('running', 1)")
            ensure_empty(database)

            for state in ("running", "paused"):
                with self.subTest(state=state):
                    with closing(sqlite3.connect(database)) as conn, conn:
                        conn.execute("INSERT INTO sandboxes VALUES (?, 0)", (state,))
                    with self.assertRaisesRegex(RuntimeError, "Drain this dedicated runtime host"):
                        ensure_empty(database)
                    with closing(sqlite3.connect(database)) as conn, conn:
                        conn.execute("UPDATE sandboxes SET deleted = 1")
