"""Bake an account-private runtime AMI and emit a region-keyed release pin."""
import argparse
import base64
import gzip
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import time


class Aws:
    def __init__(self, account, region, profile):
        self.account = account
        self.options = ["--region", region, "--no-cli-pager", "--output", "json"]
        if profile:
            self.options += ["--profile", profile]

    def call(self, *args):
        result = subprocess.run(["aws", *self.options, *args], check=True, capture_output=True, encoding="utf-8",
                                env={**os.environ, "AWS_CLI_OUTPUT_ENCODING": "utf-8"})
        return json.loads(result.stdout) if result.stdout.strip() else None

    def verify_identity(self):
        if self.call("sts", "get-caller-identity")["Account"] != self.account:
            raise ValueError("AWS credentials do not match the requested image owner account")


def wait_for(check, seconds, message):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(5)
    raise TimeoutError(message)


def tags(name, *kinds):
    return json.dumps([{"ResourceType": kind, "Tags": [{"Key": "Name", "Value": name},
                       {"Key": "ppr.test", "Value": name}]} for kind in kinds])


def bake(args, aws):
    inputs = json.loads(args.inputs.read_bytes())
    ami = inputs["base_ami"]
    base, = aws.call("ec2", "describe-images", "--image-ids", ami)["Images"]
    if (base["ImageId"] != ami or base["OwnerId"] != "099720109477" or base["State"] != "available"
            or base["Architecture"] != "x86_64" or base["RootDeviceType"] != "ebs"
            or not base["Name"].startswith("ubuntu/images/hvm-ssd-gp3/ubuntu-noble-24.04-amd64-server-")):
        raise ValueError("use a reviewed Canonical Ubuntu 24.04 amd64 base AMI for this region")
    subnet, = aws.call("ec2", "describe-subnets", "--subnet-ids", args.subnet)["Subnets"]

    script = Path(__file__).with_name("host").joinpath("bake-runtime.sh").read_text()
    config = {key: inputs[key] for key in ("base_ami", "ubuntu_snapshot", "runtime", "pilot")}
    payload = gzip.compress(("#!/bin/bash\nset -eu\n" +
        "cat >/run/paperplanes-image-input.json <<'PAPERPLANES_INPUT'\n" + json.dumps(config) + "\nPAPERPLANES_INPUT\n" +
        "bash -s -- /run/paperplanes-image-input.json <<'PAPERPLANES_BAKE'\n" + script + "\nPAPERPLANES_BAKE\n").encode(), mtime=0)
    if len(payload) > 16384:
        raise ValueError("image bootstrap exceeds EC2 user data size")

    filters = ["--filters", f"Name=tag:ppr.test,Values={args.name}",
               "Name=instance-state-name,Values=pending,running,stopping,stopped"]
    group = instance = None
    complete = False
    aws.verify_identity()
    try:
        group = aws.call("ec2", "create-security-group", "--group-name", args.name, "--description", "Paperplanes AMI builder",
                         "--vpc-id", subnet["VpcId"], "--tag-specifications", tags(args.name, "security-group"))["GroupId"]
        with tempfile.TemporaryDirectory(prefix="paperplanes-image-") as temp:
            user_data = Path(temp) / "user-data.gz"
            user_data.write_bytes(payload)
            instance = aws.call("ec2", "run-instances", "--image-id", ami, "--instance-type", "m6i.large",
                                "--subnet-id", args.subnet, "--security-group-ids", group, "--associate-public-ip-address",
                                "--metadata-options", "HttpTokens=required,HttpPutResponseHopLimit=1", "--count", "1",
                                "--block-device-mappings", json.dumps([{"DeviceName": base["RootDeviceName"],
                                    "Ebs": {"VolumeSize": 24, "VolumeType": "gp3", "DeleteOnTermination": True}}]),
                                "--user-data", f"fileb://{user_data}", "--client-token", args.name,
                                "--tag-specifications", tags(args.name, "instance", "volume", "network-interface"))["Instances"][0]["InstanceId"]

        def manifest():
            output = aws.call("ec2", "get-console-output", "--instance-id", instance, "--latest").get("Output") or ""
            if re.fullmatch(r"[A-Za-z0-9+/=\r\n]+", output):
                output = base64.b64decode(output).decode(errors="replace")
            match = re.search(r"PAPERPLANES_IMAGE_MANIFEST_SHA256=([a-f0-9]{64})\b", output)
            return match[1] if match else None

        digest = wait_for(manifest, 600, "runtime image bake did not emit a manifest digest")
        aws.verify_identity()
        aws.call("ec2", "stop-instances", "--instance-ids", instance)
        aws.call("ec2", "wait", "instance-stopped", "--instance-ids", instance)
        image = aws.call("ec2", "create-image", "--instance-id", instance, "--name", args.name, "--no-reboot",
                         "--description", f"paperplanes-runtime-v1 sha256:{digest}",
                         "--tag-specifications", tags(args.name, "image", "snapshot"))["ImageId"]
        aws.call("ec2", "wait", "image-available", "--image-ids", image)
        args.output.write_text(json.dumps({args.region: {"image_id": image, "owner_id": args.account,
                                                         "manifest_sha256": digest}}, indent=2) + "\n")
        complete = True
    finally:
        aws.verify_identity()
        # A successful build hands its private AMI and snapshot to the caller.
        # Discover tagged resources to cover requests AWS accepted before a client interruption.
        cleaned = False
        try:
            reservations = aws.call("ec2", "describe-instances", *filters)["Reservations"]
            instances = {node["InstanceId"] for row in reservations for node in row["Instances"]}
            if instance:
                instances.add(instance)
            if instances:
                aws.call("ec2", "terminate-instances", "--instance-ids", *sorted(instances))
                aws.call("ec2", "wait", "instance-terminated", "--instance-ids", *sorted(instances))
            groups = aws.call("ec2", "describe-security-groups", "--filters", f"Name=tag:ppr.test,Values={args.name}")["SecurityGroups"]
            for security_group in {row["GroupId"] for row in groups} | ({group} if group else set()):
                aws.call("ec2", "delete-security-group", "--group-id", security_group)
            cleaned = True
        finally:
            if not complete or not cleaned:
                remove_images(aws, args.name)


def remove_images(aws, name):
    aws.verify_identity()
    filters = ["--filters", f"Name=tag:ppr.test,Values={name}"]
    for image in aws.call("ec2", "describe-images", "--owners", "self", *filters)["Images"]:
        if image["Name"] != name:
            raise ValueError("tagged AMI does not match the requested build")
        aws.call("ec2", "deregister-image", "--image-id", image["ImageId"], "--delete-associated-snapshots")
    def delete_snapshots():
        pending = False
        for snapshot in aws.call("ec2", "describe-snapshots", "--owner-ids", "self", *filters)["Snapshots"]:
            try:
                aws.call("ec2", "delete-snapshot", "--snapshot-id", snapshot["SnapshotId"])
            except subprocess.CalledProcessError as error:
                if "InvalidSnapshot.InUse" in error.stderr:
                    pending = True
                elif "InvalidSnapshot.NotFound" not in error.stderr:
                    raise
        return not pending

    wait_for(delete_snapshots, 120, "tagged snapshots are still in use after AMI deregistration")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--account", required=True)
    parser.add_argument("--region", required=True)
    parser.add_argument("--profile")
    parser.add_argument("--name", required=True)
    parser.add_argument("--subnet")
    parser.add_argument("--inputs", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--remove-images", action="store_true")
    args = parser.parse_args()
    if not re.fullmatch(r"[0-9]{12}", args.account) or not re.fullmatch(r"[a-z][a-z0-9-]{5,59}", args.name):
        parser.error("use a 12-digit AWS account and a unique lowercase build name")
    aws = Aws(args.account, args.region, args.profile)
    aws.verify_identity()
    if args.remove_images:
        remove_images(aws, args.name)
    else:
        if not args.subnet or not args.inputs or not args.output:
            parser.error("building requires subnet, inputs and output")
        if (aws.call("ec2", "describe-images", "--owners", "self", "--filters", f"Name=name,Values={args.name}")["Images"]
                or aws.call("ec2", "describe-security-groups", "--filters", f"Name=tag:ppr.test,Values={args.name}")["SecurityGroups"]):
            raise ValueError("the image build name is already in use")
        bake(args, aws)


def terminate(_signal, _frame):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    try:
        main()
    except subprocess.CalledProcessError as error:
        raise SystemExit(error.stderr.strip() or str(error)) from error
