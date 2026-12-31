#!/usr/bin/env python3
"""Enforce the private benchmark receipt and approval on Ohio AWS operations."""

import argparse
from datetime import datetime
from decimal import Decimal, InvalidOperation
from hashlib import sha256
import json
from math import ceil
import os
from pathlib import Path
import re
import runpy
import subprocess
import time

from budget import CAP, MATRIX, quote
from timeline import SHARED_SETUP_MINUTES, minutes as timeline_minutes, unsupported_cells


REGION = "us-east-2"
HERE = Path(__file__).resolve().parent
READ = {
    ("ec2", op) for op in (
        "describe-instance-type-offerings", "describe-vpcs", "describe-regions",
        "describe-instances", "describe-volumes", "describe-network-interfaces",
        "describe-addresses", "describe-nat-gateways", "describe-spot-instance-requests",
        "describe-spot-price-history", "describe-security-groups", "describe-subnets",
        "describe-route-tables", "describe-internet-gateways", "describe-launch-templates",
    )
} | {
    ("service-quotas", "get-service-quota"), ("ssm", "get-parameter"),
    ("cloudformation", "describe-stacks"), ("cloudformation", "list-stack-resources"),
    ("resourcegroupstaggingapi", "get-resources"), ("logs", "describe-log-groups"),
    ("iam", "get-role"), ("iam", "get-role-policy"), ("iam", "get-instance-profile"),
    ("route53", "get-hosted-zone"), ("ec2", "describe-key-pairs"), ("ec2", "describe-security-group-rules"),
    ("route53", "list-resource-record-sets"), ("events", "describe-rule"),
    ("lambda", "get-function"), ("ssm", "describe-instance-information"),
}
HOST_RESOURCES = {
    "aws_cloudwatch_log_group", "aws_cloudwatch_log_stream", "aws_iam_instance_profile",
    "aws_iam_role", "aws_iam_role_policy", "aws_instance", "aws_key_pair",
    "aws_launch_template", "aws_security_group",
    "aws_vpc_security_group_egress_rule", "aws_vpc_security_group_ingress_rule",
}


class AwsError(SystemExit):
    def __init__(self, message, code=None):
        super().__init__(message)
        self.code = code

def locked_run(command, timeout=120, interactive=False, env=None):
    import msvcrt

    lock = Path(os.environ["USERPROFILE"]) / ".t3" / "aws-serial.lock"
    try:
        with lock.open("a+b") as stream:
            stream.seek(0)
            while True:
                try:
                    msvcrt.locking(stream.fileno(), msvcrt.LK_NBLCK, 1)
                    break
                except OSError:
                    time.sleep(1)
            try:
                result = subprocess.run(
                    command, check=False, capture_output=not interactive,
                    text=True, encoding="utf-8", timeout=timeout, env=env,
                )
            finally:
                stream.seek(0)
                msvcrt.locking(stream.fileno(), msvcrt.LK_UNLCK, 1)
    finally:
        time.sleep(3)
    if result.returncode:
        # AWS diagnostics can contain private identifiers. Preserve an error code but no raw body.
        error = re.search(r"An error occurred \(([A-Za-z0-9.]+)\)", result.stderr or "")
        suffix = " (" + error[1] + ")" if error else ""
        raise AwsError(f"Command exited {result.returncode}{suffix}", error[1] if error else None)
    return result.stdout or ""


def aws(args, region=REGION, interactive=False):
    return locked_run(
        ["aws", "--profile", "pprplanes", "--region", region, "--no-cli-pager", "--output", "json", *args],
        interactive=interactive, timeout=600 if interactive else 120,
    )


def aws_json(*args):
    return json.loads(aws(list(args)))


def document(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def save(path, value):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(value, indent=2, default=str) + "\n", encoding="utf-8")
    temporary.replace(path)


def exact_path(root, value):
    path = Path(value).resolve()
    if not path.is_relative_to(root) or path == root:
        raise SystemExit("Expected a file or subdirectory of the private run directory")
    return path


class Run:
    def __init__(self):
        self.run = os.environ.get("BENCH_RUN", "")
        if not re.fullmatch(r"ppbench-[a-z0-9-]{8,9}", self.run):
            raise SystemExit("Set BENCH_RUN to the private receipt's unique benchmark identifier")
        self.directory = Path(os.environ["BENCH_PRIVATE_DIR"]).resolve()
        if not self.directory.is_dir() or self.directory.name != self.run:
            raise SystemExit("Use a dedicated existing BENCH_PRIVATE_DIR named for this run")
        self.receipt_path = self.directory / "receipt.json"
        self.receipt = document(self.receipt_path) if self.receipt_path.exists() else {"run": self.run, "hosts": []}
        if self.receipt["run"] != self.run:
            raise SystemExit("Receipt run identifier differs")
        self.zone = os.environ["BENCH_ZONE"]
        if not re.fullmatch(r"us-east-2[a-z]", self.zone):
            raise SystemExit("Expected the dedicated Ohio benchmark AZ")

    def budget(self):
        timeline = self.directory / "rehearsal-timeline.json"
        approved = os.environ.get("BENCH_APPROVED_TIMELINE_SHA", "")
        if not re.fullmatch(r"[0-9a-f]{64}", approved) or not timeline.is_file():
            raise SystemExit("A reviewed dry timeline and its SHA-256 are required before launch")
        raw = timeline.read_bytes()
        digest = sha256(raw).hexdigest()
        if digest != approved or self.receipt.get("timelineSha256", approved) != digest:
            raise SystemExit("Dry timeline digest differs from approval or the benchmark receipt")
        try:
            report = json.loads(raw)
            windows = timeline_minutes(report)
            hours = {kind: Decimal(window) / 60 for kind, window in windows.items()}
            bound = quote(hours, Decimal(os.environ.get("BENCH_PRIOR_SPEND", "0")))
        except (AttributeError, InvalidOperation, KeyError, TypeError, ValueError) as error:
            raise SystemExit(str(error)) from None
        client_minutes = SHARED_SETUP_MINUTES + sum(window for kind, window in windows.items()
                                                    if kind not in bound["dropped"])
        self.receipt.update(timelineSha256=digest, hostMinutes=windows, clientMinutes=client_minutes,
                            unsupportedCells=unsupported_cells(report))
        save(self.receipt_path, self.receipt)
        save(self.directory / "budget.json", bound)
        return windows, bound

    def network_create(self):
        self.budget()
        deadline = int(os.environ["BENCH_DEADLINE_EPOCH"])
        expected_seconds = self.receipt["clientMinutes"] * 60
        if not expected_seconds - 240 <= deadline - time.time() <= expected_seconds:
            raise SystemExit("The shared deadline must match the timeline and costed client allocation")
        stack = aws_json(
            "cloudformation", "create-stack", "--stack-name", self.run, "--template-body", "file://" + str(HERE / "network.yml"),
            "--capabilities", "CAPABILITY_IAM", "--tags", "Key=BenchmarkRun,Value=" + self.run,
            "--parameters", "ParameterKey=Run,ParameterValue=" + self.run,
            "ParameterKey=Zone,ParameterValue=" + self.zone, "ParameterKey=Deadline,ParameterValue=" + str(deadline),
        )
        self.receipt.update(stack=stack["StackId"], deadline=deadline)
        save(self.receipt_path, self.receipt)
        print("Network creation submitted. Discover its exact receipt when the stack is ready.")

    def stack(self):
        result = aws_json("cloudformation", "describe-stacks", "--stack-name", self.receipt.get("stack", self.run))
        stack, = result["Stacks"]
        tags = {tag["Key"]: tag["Value"] for tag in stack.get("Tags", ())}
        if stack["StackName"] != self.run or tags.get("BenchmarkRun") != self.run:
            raise SystemExit("CloudFormation stack is outside the benchmark receipt")
        return stack

    def network_discover(self):
        stack = self.stack()
        if stack["StackStatus"] != "CREATE_COMPLETE":
            raise SystemExit("Network stack is not ready")
        outputs = {item["OutputKey"]: item["OutputValue"] for item in stack["Outputs"]}
        parameters = {item["ParameterKey"]: item["ParameterValue"] for item in stack["Parameters"]}
        if parameters["Zone"] != self.zone:
            raise SystemExit("Network stack zone does not match the benchmark zone")
        self.receipt.update(
            stack=stack["StackId"], deadline=int(parameters["Deadline"]), network=outputs,
            networkResources=aws_json("cloudformation", "list-stack-resources", "--stack-name", stack["StackId"])["StackResourceSummaries"],
        )
        save(self.receipt_path, self.receipt)
        print("VPC, subnet, security group, Session Manager role and watchdog recorded.")

    def network(self):
        network = self.receipt["network"]
        current = {item["OutputKey"]: item["OutputValue"] for item in self.stack()["Outputs"]}
        if network != current:
            raise SystemExit("Network receipt differs from the run's CloudFormation outputs")
        subnet, = aws_json("ec2", "describe-subnets", "--subnet-ids", network["BenchmarkSubnet"])["Subnets"]
        group, = aws_json("ec2", "describe-security-groups", "--group-ids", network["BenchmarkClientGroup"])["SecurityGroups"]
        if (subnet["VpcId"] != network["BenchmarkVpc"] or group["VpcId"] != network["BenchmarkVpc"] or
                subnet["AvailabilityZone"] != self.zone or
                not any(tag["Key"] == "BenchmarkRun" and tag["Value"] == self.run for tag in subnet.get("Tags", ()))):
            raise SystemExit("Client subnet or security group is outside the owned benchmark VPC")
        return network

    def client(self):
        self.budget()
        if "client" in self.receipt or self.receipt.get("clientIntent"):
            raise SystemExit("The shared client is already recorded")
        network = self.network()
        launch = runpy.run_path(str(HERE / "launch-runner.py"))["launch_request"]
        minutes = ceil((self.receipt["deadline"] - time.time()) / 60)
        if not 0 < minutes <= self.receipt["clientMinutes"]:
            raise SystemExit("The shared client deadline is missing or expired")
        candidate = launch(self.run, network["BenchmarkSubnet"], network["BenchmarkClientGroup"],
                           network["BenchmarkClientProfile"], minutes)
        self.receipt["clientIntent"] = True
        save(self.receipt_path, self.receipt)
        result = aws_json("ec2", "run-instances", "--cli-input-json", json.dumps(candidate))
        client, = result["Instances"]
        self.receipt["client"] = client["InstanceId"]
        self.receipt["clientVolumes"] = [entry["Ebs"]["VolumeId"] for entry in client.get("BlockDeviceMappings", ())]
        self.receipt["clientInterfaces"] = [entry["NetworkInterfaceId"] for entry in client.get("NetworkInterfaces", ())]
        save(self.receipt_path, self.receipt)
        print("Client launched and its instance ID recorded.")

    def owned_instance(self, identifier):
        instances = {host["instance"] for host in self.receipt["hosts"]}
        instances.add(self.receipt.get("client"))
        if identifier not in instances or not re.fullmatch(r"i-[0-9a-f]+", identifier):
            raise SystemExit("Instance ID is absent from the benchmark receipt")
        response = aws_json("ec2", "describe-instances", "--instance-ids", identifier)
        reserved, = response["Reservations"]
        instance, = reserved["Instances"]
        if (instance["VpcId"] != self.receipt["network"]["BenchmarkVpc"] or
                not any(tag["Key"] == "BenchmarkRun" and tag["Value"] == self.run for tag in instance["Tags"])):
            raise SystemExit("Refusing to operate on an instance outside the owned VPC and benchmark tag")
        return instance

    def audit(self):
        receipt = self.receipt
        hosts = receipt["hosts"]
        findings = []

        def absent(service, operation, key, identifier, *, flags=(), codes=()):
            try:
                aws_json(service, operation, key, identifier, *flags)
            except AwsError as error:
                if error.code in codes:
                    return True
                findings.append({"resource": key, "status": "unverified"})
                return False
            findings.append({"resource": key, "status": "present"})
            return False

        def inspect(service, operation, output, key, identifiers, terminal=()):
            if not identifiers:
                return
            result = aws_json(service, operation, "--filters", f"Name={key},Values={','.join(identifiers)}")
            for item in result[output]:
                status = item.get("State", "")
                if isinstance(status, dict):
                    status = status.get("Name")
                if status not in terminal:
                    findings.append({"resource": key, "status": status or "present"})

        ids = [host["instance"] for host in hosts if host["instance"]]
        if receipt.get("client"):
            ids.append(receipt["client"])
        elif receipt.get("clientIntent"):
            findings.append({"resource": "client", "status": "launch-receipt-incomplete"})
        if any(not host["ids"] for host in hosts):
            findings.append({"resource": "terraform", "status": "apply-receipt-incomplete"})
        if ids:
            result = aws_json("ec2", "describe-instances", "--filters", f"Name=instance-id,Values={','.join(ids)}")
            count = sum(instance["State"]["Name"] != "terminated"
                        for row in result["Reservations"] for instance in row["Instances"])
            if count:
                findings.append({"resource": "instance", "count": count})
        volumes = [volume for host in hosts for volume in host.get("volumes", [])]
        interfaces = [host["interface"] for host in hosts if host.get("interface")]
        spots = [host["spotRequest"] for host in hosts if host.get("spotRequest")]
        inspect("ec2", "describe-volumes", "Volumes", "volume-id", volumes + receipt.get("clientVolumes", []))
        inspect("ec2", "describe-network-interfaces", "NetworkInterfaces", "network-interface-id",
                interfaces + receipt.get("clientInterfaces", []))
        inspect("ec2", "describe-spot-instance-requests", "SpotInstanceRequests", "spot-instance-request-id",
                spots, ("closed", "cancelled", "failed"))
        for host in hosts:
            checked_zones = {}
            for item in host.get("inventory", []):
                kind, identifier = item["type"], item["id"]
                if kind == "aws_iam_role":
                    absent("iam", "get-role", "--role-name", identifier, codes=("NoSuchEntity",))
                elif kind == "aws_iam_instance_profile":
                    absent("iam", "get-instance-profile", "--instance-profile-name", identifier, codes=("NoSuchEntity",))
                elif kind == "aws_iam_role_policy":
                    absent("iam", "get-role-policy", "--role-name", item["role"],
                           flags=("--policy-name", item["name"]), codes=("NoSuchEntity",))
                elif kind in {"aws_route53_zone", "aws_route53_record"}:
                    zone = identifier if kind == "aws_route53_zone" else item["zone_id"]
                    if zone not in checked_zones:
                        checked_zones[zone] = absent("route53", "get-hosted-zone", "--id", zone, codes=("NoSuchHostedZone",))
                elif kind == "aws_security_group":
                    inspect("ec2", "describe-security-groups", "SecurityGroups", "group-id", [identifier])
                elif kind in {"aws_vpc_security_group_ingress_rule", "aws_vpc_security_group_egress_rule"}:
                    inspect("ec2", "describe-security-group-rules", "SecurityGroupRules", "security-group-rule-id", [identifier])
                elif kind == "aws_launch_template":
                    inspect("ec2", "describe-launch-templates", "LaunchTemplates", "launch-template-id", [identifier])
                elif kind == "aws_key_pair":
                    inspect("ec2", "describe-key-pairs", "KeyPairs", "key-name", [identifier])
            if host["ids"] and not host.get("inventory"):
                findings.append({"resource": "terraform", "status": "exact-inventory-missing"})
        if receipt.get("network"):
            network = receipt["network"]
            inspect("ec2", "describe-vpcs", "Vpcs", "vpc-id", [network["BenchmarkVpc"]])
            inspect("ec2", "describe-subnets", "Subnets", "subnet-id", [network["BenchmarkSubnet"]])
            inspect("ec2", "describe-security-groups", "SecurityGroups", "group-id", [network["BenchmarkClientGroup"]])
        if receipt.get("stack") and self.stack()["StackStatus"] != "DELETE_COMPLETE":
            findings.append({"resource": "network-stack", "status": "not-deleted"})
        for suffix in ("small", "large", "metal"):
            name = f"/paperplanes/{self.run}-{suffix}/spot"
            logs = aws_json("logs", "describe-log-groups", "--log-group-name-prefix", name)["logGroups"]
            if any(group["logGroupName"] == name for group in logs):
                findings.append({"resource": "runtime-log-group", "status": "present"})
        regions = aws_json("ec2", "describe-regions", "--filters",
                           "Name=opt-in-status,Values=opt-in-not-required,opted-in")["Regions"]
        for region in regions:
            result = json.loads(aws(["resourcegroupstaggingapi", "get-resources", "--tag-filters",
                                     "Key=BenchmarkRun,Values=" + self.run], region["RegionName"]))
            if result["ResourceTagMappingList"]:
                findings.append({"resource": "tag-inventory", "region": region["RegionName"],
                                 "count": len(result["ResourceTagMappingList"])})
        record = {"clear": not findings, "regionsChecked": len(regions), "findings": findings}
        save(self.directory / "aws-audit.json", record)
        print(json.dumps(record))
        if findings:
            raise SystemExit(1)
    def state(self, root):
        output = subprocess.run(["terraform", "-chdir=" + str(root), "show", "-json"], check=True, capture_output=True)
        return resources(json.loads(output.stdout).get("values", {}).get("root_module", {}))

    def check_apply(self, root, plan_path):
        view = subprocess.run(["terraform", "-chdir=" + str(root), "show", "-json", str(plan_path)],
                              check=True, capture_output=True)
        plan = json.loads(view.stdout)
        changes = [row for row in plan["resource_changes"] if row["mode"] == "managed" and
                   row["change"]["actions"] != ["no-op"]]
        if not changes or any(row["type"] not in HOST_RESOURCES for row in changes):
            raise SystemExit("Unexpected managed Terraform resources")
        recorded = next((host for host in self.receipt["hosts"] if host["root"] == str(root)), None)
        if all(row["change"]["actions"] == ["delete"] for row in changes):
            if not recorded or any(recorded["ids"].get(row["address"]) != row["change"]["before"].get("id")
                                   for row in changes):
                raise SystemExit("Terraform destroy contains a resource absent from the benchmark receipt")
            return None
        if recorded or any(row["change"]["actions"] != ["create"] for row in changes):
            raise SystemExit("Only a fresh runtime plan or an exact receipt-scoped destroy can be applied")
        if any(not row["address"].startswith("module.host.") for row in changes):
            raise SystemExit("Runtime plan includes resources outside the public host module")
        network = self.network()
        manifest = plan["variables"]["deployment"]["value"]
        if manifest.get("account_id") != os.environ["BENCH_AWS_ACCOUNT"] or manifest.get("region") != REGION:
            raise SystemExit("Terraform plan points outside the verified AWS account or region")
        if manifest.get("existing_network", {}).get("vpc_id") != network["BenchmarkVpc"]:
            raise SystemExit("Terraform plan points outside the benchmark VPC")
        hosts = [row for row in changes if row["type"] == "aws_instance"]
        host, = hosts
        kind = host["change"]["after"]["instance_type"]
        windows, bound = self.budget()
        if (bound["total"] > CAP or kind not in bound["runtimeIncludingDiskAndAddress"] or
                any(entry["kind"] == kind for entry in self.receipt["hosts"])):
            raise SystemExit("This runtime row is outside the approved whole-run budget")
        response = aws_json("ec2", "describe-instances", "--filters",
                            f"Name=tag:BenchmarkRun,Values={self.run}",
                            "Name=instance-state-name,Values=pending,running,stopping,stopped,shutting-down")
        active = [instance for row in response["Reservations"] for instance in row["Instances"]
                  if instance["InstanceId"] != self.receipt.get("client")]
        if active:
            raise SystemExit("A previous runtime is still live or terminating")
        if kind == "c7i.metal-24xl" and len(self.receipt["hosts"]) != 2:
            raise SystemExit("Schedule metal only after the required nested rows")
        ceiling, disk, iops, throughput = MATRIX[kind]
        verify = runpy.run_path(str(HERE / "spot-cap.py"))["verify"]
        values = verify(plan, kind, ceiling, expected_subnet=network["BenchmarkSubnet"], expected_run=self.run,
                        expected_client_group=network["BenchmarkClientGroup"], shutdown_minutes=windows[kind])
        suffix = dict(zip(MATRIX, ("small", "large", "metal"), strict=True))[kind]
        name = self.run + "-" + suffix
        logs = [row["change"]["after"].get("name") for row in changes if row["type"] == "aws_cloudwatch_log_group"]
        if logs != [f"/paperplanes/{name}/spot"]:
            raise SystemExit("Terraform log inventory differs from the watchdog's exact scope")
        if values["tags"].get("PaperplanesDeployment") != name:
            raise SystemExit("Runtime deployment name is outside the expiry schedule")
        volume_tags = values.get("volume_tags", {})
        if any(volume_tags.get(key) != values["tags"].get(key)
               for key in ("BenchmarkRun", "PaperplanesTestExpiresAt")):
            raise SystemExit("The watchdog requires the exact run and host expiry on both volumes")
        expires = datetime.fromisoformat(values["tags"]["PaperplanesTestExpiresAt"]).timestamp()
        remaining_seconds = expires - time.time()
        window_seconds = windows[kind] * 60
        if not window_seconds - 240 <= remaining_seconds <= window_seconds or expires > self.receipt["deadline"]:
            raise SystemExit("Runtime expiry must fit the reviewed window and shared deadline")
        data, = values["ebs_block_device"]
        operating_system, = values["root_block_device"]
        if (data["volume_size"] != disk or data["iops"] != iops or data["throughput"] != throughput or
                operating_system["volume_size"] != 24 or
                any(not block.get("delete_on_termination") or not block.get("encrypted") or block.get("volume_type") != "gp3"
                    for block in [data, operating_system])):
            raise SystemExit("Planned disks differ from the costed delete-on-termination gp3 layout")
        return kind

    def terraform(self, command):
        if len(command) < 2 or not command[0].startswith("-chdir="):
            raise SystemExit("Use terraform -chdir=PRIVATE_ROOT init|plan|apply")
        root = exact_path(self.directory, command[0].split("=", 1)[1])
        operation = command[1]
        if operation not in {"init", "plan", "apply"} or 'backend "local"' not in (root / "main.tf").read_text():
            raise SystemExit("Use dedicated local-state Terraform for this benchmark")
        if any(token.startswith(("-var=aws_profile=", "-backend-config", "-state=")) for token in command):
            raise SystemExit("The Terraform state and operator profile are fixed")
        kind = None
        entry = None
        if operation == "apply":
            if len(command) != 3:
                raise SystemExit("Apply requires one reviewed saved plan")
            plan_path = exact_path(self.directory, command[2])
            digest = sha256(plan_path.read_bytes()).hexdigest()
            if not re.fullmatch(r"[0-9a-f]{64}", os.environ.get("BENCH_APPROVED_PLAN_SHA", "")) or digest != os.environ["BENCH_APPROVED_PLAN_SHA"]:
                raise SystemExit("The saved plan digest differs from the approved plan")
            kind = self.check_apply(root, plan_path)
            if kind is not None:
                entry = {"kind": kind, "root": str(root), "planSha256": digest, "instance": None, "ids": {}}
                self.receipt["hosts"].append(entry)
                save(self.receipt_path, self.receipt)
        credentials = {"AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_SECURITY_TOKEN"}
        env = {**{key: value for key, value in os.environ.items() if key not in credentials},
               "AWS_PROFILE": "pprplanes", "AWS_REGION": REGION,
               "AWS_DEFAULT_REGION": REGION, "TF_VAR_aws_profile": "pprplanes"}
        error = None
        try:
            locked_run(["terraform", *command], timeout=2400, interactive=True, env=env)
        except SystemExit as failure:
            error = failure
        finally:
            if entry is not None:
                found = list(self.state(root))
                host = next((row["values"] for row in found if row["type"] == "aws_instance"), None)
                if host is not None:
                    entry.update(
                        instance=host["id"],
                        volumes=[block["volume_id"] for block in host["root_block_device"] + host["ebs_block_device"]],
                        interface=host["primary_network_interface_id"], privateIp=host["private_ip"],
                        spotRequest=host.get("spot_instance_request_id"),
                    )
                entry["ids"] = {row["address"]: row["values"]["id"] for row in found if row["values"].get("id")}
                entry["inventory"] = [
                    {"type": row["type"], **{key: row["values"][key] for key in ("id", "name", "role", "zone_id")
                                            if row["values"].get(key)}}
                    for row in found if row["values"].get("id")
                ]
                save(self.receipt_path, self.receipt)
        if error is not None:
            raise error


def resources(module):
    yield from (resource for resource in module.get("resources", ()) if resource["mode"] == "managed")
    for child in module.get("child_modules", ()):
        yield from resources(child)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--region", default=REGION)
    parser.add_argument("--terraform", action="store_true")
    parser.add_argument("--network", choices=("create", "discover", "delete"))
    parser.add_argument("--client", action="store_true")
    parser.add_argument("--audit-receipt", action="store_true")
    parser.add_argument("--terminate")
    parser.add_argument("--session")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    mutate = args.terraform or args.network or args.client or args.terminate or args.session or args.audit_receipt
    reserved = {"--profile", "--region", "--endpoint-url", "--no-sign-request", "--no-verify-ssl", "--debug"}
    if (not mutate and tuple(command[:2]) not in READ or args.region != REGION or
            any(word.split("=")[0] in reserved for word in command)):
        parser.error("Only the benchmark's explicit AWS operations are allowed")
    if tuple(command[:2]) == ("ssm", "get-parameter") and command[2:] != [
        "--name", "/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id",
    ]:
        parser.error("The only allowed SSM parameter is the public Ubuntu AMI reference")
    if os.environ.get("BENCH_AWS_GO") != "1" or os.environ.get("BENCH_ONBOARDING_CLEAR") != "1":
        parser.error("Wait for Phase 2 approval and Ohio onboarding clearance")
    expected = os.environ.get("BENCH_AWS_ACCOUNT", "")
    if not re.fullmatch(r"[0-9]{12}", expected):
        parser.error("Set BENCH_AWS_ACCOUNT from the private worklist rules")
    run = Run()
    if args.network == "create" or args.client or (not mutate and "stack" not in run.receipt):
        run.budget()
    identity = aws_json("sts", "get-caller-identity")
    if identity.get("Account") != expected:
        raise SystemExit("AWS account check failed")
    if not mutate:
        print(aws(command, args.region), end="")
        return
    if args.network == "create":
        run.network_create()
    elif args.network == "discover":
        run.network_discover()
    elif args.network == "delete":
        stack = run.stack()
        aws(["cloudformation", "delete-stack", "--stack-name", stack["StackId"]])
    elif args.audit_receipt:
        run.audit()
    elif args.client:
        run.client()
    elif args.terminate:
        run.owned_instance(args.terminate)
        aws_json("ec2", "terminate-instances", "--instance-ids", args.terminate)
    elif args.session:
        run.owned_instance(args.session)
        aws(["ssm", "start-session", "--target", args.session], interactive=True)
    else:
        run.terraform(command)


if __name__ == "__main__":
    main()
