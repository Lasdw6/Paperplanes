"""Offline regression checks for the AWS benchmark launch fences."""

import base64
from decimal import Decimal
import gzip
from hashlib import sha256
import importlib.util
import json
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch

from budget import MATRIX, quote
from timeline import CELLS, STARTS, minutes, unsupported_cells


HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("aws_guard", HERE / "aws-guard.py")
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)
spot_verify = runpy.run_path(str(HERE / "spot-cap.py"))["verify"]


def timeline():
    cells = {cell: {"seconds": 120, "completed": True, "cleanup": True, "rawSha256": "a" * 64}
             for cell in CELLS}
    for cell in STARTS:
        cells[cell].update(serialSeconds=1, burstSeconds=1, wakeSeconds=2, observedStart=cell.split("-")[1])
    for cell in CELLS[len(STARTS):]:
        cells[cell]["cohorts"] = 2
    cells["density-on-125"].update(completed=False, refused=True)
    return {"version": 1, "cells": cells}


class BudgetTests(unittest.TestCase):
    def test_scales_the_quote_and_reserve_contains_watchdog(self):
        full = quote(dict.fromkeys(MATRIX, Decimal(2)))
        shorter = quote(dict.fromkeys(MATRIX, Decimal(1)))
        self.assertLess(shorter["total"], full["total"])
        self.assertLess(full["watchdogUpperBoundWithinReserve"], full["reserve"])

    def test_drops_metal_first(self):
        bound = quote(dict.fromkeys(MATRIX, Decimal(2)), already_spent=Decimal(5))
        self.assertEqual(bound["dropped"], ["c7i.metal-24xl"])
        self.assertLessEqual(bound["total"], bound["cap"])

    def test_refuses_required_rows_over_cap(self):
        with self.assertRaisesRegex(ValueError, "required rows exceed"):
            quote(dict.fromkeys(MATRIX, Decimal(2)), already_spent=Decimal(12))


class TimelineTests(unittest.TestCase):
    def test_missing_warm_proof_and_excessive_window_are_refused(self):
        data = timeline()
        self.assertEqual(set(minutes(data)), set(MATRIX))
        data["cells"]["standard-warm"]["observedStart"] = "cold"
        with self.assertRaisesRegex(ValueError, "observed startup"):
            minutes(data)
        data["cells"]["standard-warm"].update(observedStart="warm", serialSeconds=100)
        with self.assertRaisesRegex(ValueError, "two-hour"):
            minutes(data)

    def test_verified_automatic_refusals_remove_the_cell_from_launch_windows(self):
        data = timeline()
        self.assertEqual(set(unsupported_cells(data)), {"c8i.2xlarge"})
        before = minutes(data)
        data["cells"]["density-on"].update(completed=False, refused=True)
        self.assertEqual(set(unsupported_cells(data)), set(MATRIX))
        self.assertLess(minutes(data)["c8i.8xlarge"], before["c8i.8xlarge"])

    def test_missing_or_changed_timeline_blocks_first_aws_call(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(guard, "aws_json") as aws:
            path = Path(directory) / "ppbench-test1234"
            path.mkdir()
            environment = {"BENCH_RUN": path.name, "BENCH_PRIVATE_DIR": str(path), "BENCH_ZONE": "us-east-2a",
                           "BENCH_AWS_GO": "1", "BENCH_ONBOARDING_CLEAR": "1", "BENCH_AWS_ACCOUNT": "123456789012"}
            with patch.dict(guard.os.environ, environment, clear=True), patch.object(
                    sys, "argv", ["aws-guard", "--network", "create"]):
                with self.assertRaisesRegex(SystemExit, "reviewed dry timeline"):
                    guard.main()
                raw = json.dumps(timeline()).encode()
                file = path / "rehearsal-timeline.json"
                file.write_bytes(raw)
                guard.os.environ["BENCH_APPROVED_TIMELINE_SHA"] = sha256(raw).hexdigest()
                guard.Run().budget()
                raw += b"\n"
                file.write_bytes(raw)
                guard.os.environ["BENCH_APPROVED_TIMELINE_SHA"] = sha256(raw).hexdigest()
                with self.assertRaisesRegex(SystemExit, "differs from approval or the benchmark receipt"):
                    guard.main()
            aws.assert_not_called()

    def test_forbidden_operations_do_not_call_aws(self):
        bad_commands = [
            ["--", "ec2", "delete-volume", "--volume-id", "vol-123"],
            ["--region", "us-east-1", "--", "ec2", "describe-instances"],
            ["--", "ec2", "describe-instances", "--profile=another"],
            ["--", "ssm", "get-parameter", "--name", "/wrong"],
        ]
        with patch.object(guard, "aws_json") as aws:
            for args in bad_commands:
                with self.subTest(args=args), patch.object(sys, "argv", ["aws-guard", *args]):
                    with self.assertRaises(SystemExit):
                        guard.main()
            aws.assert_not_called()


class SpotTests(unittest.TestCase):
    def setUp(self):
        self.options = {"spot_instance_type": "one-time", "max_price": "0.30",
                        "instance_interruption_behavior": "terminate"}
        self.market = {"market_type": "spot", "spot_options": [self.options]}
        self.values = {
            "instance_type": "c8i.2xlarge", "instance_market_options": [self.market],
            "instance_initiated_shutdown_behavior": "terminate", "associate_public_ip_address": True,
            "user_data_base64": base64.b64encode(gzip.compress(b'"/usr/sbin/shutdown" "-h" "+92"')).decode(),
        }
        self.plan = {"planned_values": {"root_module": {"resources": [
            {"type": "aws_instance", "values": self.values}
        ]}}}

    def verify(self, window=92):
        return spot_verify(self.plan, "c8i.2xlarge", Decimal("0.30"), shutdown_minutes=window)

    def test_requires_exact_price_and_window(self):
        self.assertEqual(self.verify(), self.values)
        with self.assertRaisesRegex(SystemExit, "approved dry timeline"):
            self.verify(window=9)
        self.options["max_price"] = "0.31"
        with self.assertRaisesRegex(SystemExit, "exact ceiling"):
            self.verify()

    def test_rejects_on_demand_or_persistent_spot(self):
        self.market["market_type"] = "on-demand"
        with self.assertRaisesRegex(SystemExit, "type or market"):
            self.verify()
        self.market["market_type"] = "spot"
        self.options["spot_instance_type"] = "persistent"
        with self.assertRaisesRegex(SystemExit, "One-time Spot"):
            self.verify()
