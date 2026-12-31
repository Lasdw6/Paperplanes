#!/usr/bin/env python3
"""Render the customer-side backend, review a saved plan, or verify teardown."""
import argparse
import hashlib
import ipaddress
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from decimal import Decimal, ROUND_HALF_UP
from pathlib import Path
from fleet_contract import describe_drift, fleet_instances, fleet_nodes, fleet_reduction, fleet_retry
from provisioning_policy import policies, workspace_key_prefix

TAG = "PaperplanesDeployment"
AWS_PROFILE = None
TEST_EXPIRY_TAG = "PaperplanesTestExpiresAt"
NO_BASE_CHARGE = {
    "aws_acm_certificate", "aws_acm_certificate_validation",
    "aws_cloudwatch_log_group", "aws_cloudwatch_log_stream",
    "aws_iam_instance_profile", "aws_iam_role", "aws_iam_role_policy",
    "aws_internet_gateway", "aws_key_pair", "aws_launch_template", "aws_lb_listener",
    "aws_lb_listener_rule", "aws_lb_target_group", "aws_lb_target_group_attachment",
    "aws_route53_record", "aws_route_table", "aws_route_table_association",
    "aws_security_group", "aws_subnet", "aws_vpc",
    "aws_vpc_security_group_egress_rule", "aws_vpc_security_group_ingress_rule",
}
PRICES = json.loads(Path(__file__).with_name("prices.json").read_text(), parse_float=Decimal)


def command(*argv):
    return subprocess.check_output(argv, encoding="utf-8")


def terraform(*argv):
    return command("terraform", *argv)


def aws_cli(region):
    profile = ("--profile", AWS_PROFILE) if AWS_PROFILE else ()
    return ("aws", "--no-cli-pager", "--region", region, *profile)


def aws(region, *argv):
    return json.loads(command(*aws_cli(region), "--output", "json", *argv))


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def backend_config(state):
    fields = {name: state[name] for name in ("bucket", "key", "region")}
    if not all(isinstance(value, str) and value.strip() for value in fields.values()):
        raise ValueError("The S3 backend requires bucket, key and region.")
    for name in ("kms_key_id", "use_lockfile", "dynamodb_table"):
        if state.get(name):
            fields[name] = state[name]
    if not fields.get("use_lockfile") and not fields.get("dynamodb_table"):
        raise ValueError("The S3 backend requires locking.")
    return {**fields, "workspace_key_prefix": workspace_key_prefix(fields["key"])}


def strict_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"Duplicate JSON field: {key}")
        result[key] = value
    return result


def compile_manifest(args):
    from jsonschema import Draft202012Validator, FormatChecker, ValidationError

    manifest = json.loads(args.manifest.read_text(encoding="utf-8"), object_pairs_hook=strict_object)
    schema = read_json(Path(__file__).with_name("deployment-v1.schema.json"))
    deployment = manifest.get("deployment") if isinstance(manifest, dict) else None
    version = deployment.get("contract_version") if isinstance(deployment, dict) else None
    if version == 2:
        # Keep the shared constraints in the v1 schema. The fleet validator
        # checks the changed fields and every additional node independently.
        fleet_nodes(deployment)
        shared = {key: value for key, value in deployment.items() if key not in ("fleet_identity", "additional_nodes", "fleet_active_nodes")}
        candidate = {**manifest, "deployment": {**shared, "contract_version": 1, "host_count": 1}}
    else:
        candidate = manifest
    try:
        Draft202012Validator(schema, format_checker=FormatChecker()).validate(candidate)
    except ValidationError as error:
        field = ".".join(map(str, error.absolute_path)) or "manifest"
        raise ValueError(f"Invalid deployment manifest field {field} ({error.validator}).") from None
    deployment = manifest["deployment"]
    state = deployment["state"]
    if state["key"] != f"installations/{deployment['name']}/terraform.tfstate":
        raise ValueError("The state key must match the installation name.")
    for zone in deployment.get("availability_zones", []):
        if zone[:-1] != deployment["region"]:
            raise ValueError("Every availability zone must be in the deployment region.")
    if "vpc_cidr" in deployment:
        ipaddress.IPv4Network(deployment["vpc_cidr"], strict=True)
    if deployment["guest_egress"] == "internet" or deployment.get("managed_guest_egress"):
        vpc = ipaddress.IPv4Network(deployment.get("vpc_cidr", "10.74.0.0/16"))
        if deployment.get("existing_network") or not any(vpc.subnet_of(ipaddress.IPv4Network(cidr))
                for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")):
            raise ValueError("Sandbox internet requires a new VPC with a private RFC 1918 IPv4 range.")
    if "existing_network" in deployment:
        network = deployment["existing_network"]
        if network["host_subnet_id"] in network.get("public_subnet_ids", []):
            raise ValueError("The host subnet must be separate from the public subnets.")
    for arn, region in (
        (state.get("kms_key_id"), state["region"]),
        (deployment["endpoint"].get("public_certificate_arn"), deployment["region"]),
        (deployment.get("runtime_permissions_boundary_arn"), ""),
    ):
        if arn and arn.split(":")[3:5] != [region, deployment["account_id"]]:
            raise ValueError("The certificate, KMS key and runtime boundary must match the approved AWS scope.")
    print(json.dumps(manifest, indent=2, sort_keys=True))


def backend_account(deployment):
    account_id = deployment["account_id"]
    if not (isinstance(account_id, str) and account_id.isascii() and account_id.isdigit() and len(account_id) == 12):
        raise ValueError("The deployment must identify a 12-digit customer AWS account ID.")
    return account_id


def backend(args):
    deployment = read_json(args.manifest)["deployment"]
    fields = backend_config(deployment["state"])
    account_id = backend_account(deployment)
    if args.verify_owner:
        region = fields["region"]
        aws(region, "s3api", "list-objects-v2", "--bucket", fields["bucket"], "--prefix", fields["key"],
            "--max-keys", "1", "--no-paginate", "--expected-bucket-owner", account_id)
        if "dynamodb_table" in fields:
            table = aws(region, "dynamodb", "describe-table", "--table-name", fields["dynamodb_table"])
            if table["Table"]["TableArn"].split(":")[4] != account_id:
                raise ValueError("The DynamoDB lock table belongs to a different AWS account.")
    for name, value in fields.items():
        print(f"{name} = {json.dumps(value)}")
    print(f"allowed_account_ids = [{json.dumps(account_id)}]")
    if AWS_PROFILE:
        print(f"profile = {json.dumps(AWS_PROFILE)}")


def aws_error(stderr, operation):
    match = re.search(r"An error occurred \(([^)]+)\) when calling the " + operation + " operation", stderr)
    return match.group(1) if match else None


def seed_state(args):
    deployment = read_json(args.manifest)["deployment"]
    state = backend_config(deployment["state"])
    account = backend_account(deployment)
    # In a bucket with prefix-scoped ListBucket, an absent object can return
    # AccessDenied. Give a fleet a pinned lineage before its first plan.
    with tempfile.TemporaryDirectory(prefix="paperplanes-state-seed-") as scratch:
        empty = Path(scratch) / "empty-state"
        if deployment.get("contract_version") == 2:
            fleet_nodes(deployment)
            empty.write_text(json.dumps({"version": 4, "terraform_version": "1.14.3", "serial": 0,
                                         "lineage": deployment["fleet_identity"], "outputs": {}, "resources": []}), encoding="utf-8")
        else:
            empty.touch()
        command_line = [
            *aws_cli(state["region"]), "s3api", "put-object",
            "--bucket", state["bucket"], "--key", state["key"], "--body", str(empty),
            "--expected-bucket-owner", account, "--if-none-match", "*",
        ]
        if state.get("kms_key_id"):
            command_line.extend(("--server-side-encryption", "aws:kms", "--ssekms-key-id", state["kms_key_id"]))
        else:
            command_line.extend(("--server-side-encryption", "AES256"))
        for attempt in range(3):
            result = subprocess.run(command_line, capture_output=True, encoding="utf-8")
            if result.returncode == 0:
                print(json.dumps({"state_key": state["key"], "created": True}))
                return
            error = aws_error(result.stderr, "PutObject")
            if error in {"PreconditionFailed", "412"}:
                print(json.dumps({"state_key": state["key"], "created": False}))
                return
            if error not in {"ConditionalRequestConflict", "409"} or attempt == 2:
                raise ValueError(result.stderr.strip() or "S3 rejected the conditional state write.")
            time.sleep(0.25 * (attempt + 1))


def usd(value):
    return None if value is None else float(value.quantize(Decimal("0.01"), rounding=ROUND_HALF_UP))


def costs(plan):
    deployment = plan["variables"]["deployment"]["value"]
    rates = PRICES["regions"].get(deployment["region"], {})
    hours = PRICES["hours_per_month"]
    by_type = {
        "aws_eip": ("ipv4_hour", hours),
        "aws_nat_gateway": ("nat_hour", hours),
        "aws_route53_zone": ("zone_month", 1),
    }
    total = {"on_demand": Decimal(0), "spot": Decimal(0)}
    unknown = set()
    resources = []

    def add(address, kind, actions, demand, spot):
        row = {
            "address": address, "type": kind, "actions": actions,
            "monthly_usd": {"on_demand": usd(demand), "spot": usd(spot)},
        }
        resources.append(row)
        for mode, price in row["monthly_usd"].items():
            if price is None:
                unknown.add(mode)
            else:
                total[mode] += Decimal(str(price))

    def rate(key, quantity):
        return rates[key] * quantity if key in rates else None

    for resource in plan.get("resource_changes", []):
        if resource["mode"] != "managed":
            continue
        kind, address = resource["type"], resource["address"]
        change = resource["change"]
        actions = change["actions"]
        if change.get("after") is None:
            resources.append({"address": address, "type": kind, "actions": actions, "monthly_usd": None})
            if kind == "aws_instance":
                for device in ("root_block_device", "ebs_block_device"):
                    resources.append({"address": f"{address}.{device}", "type": "ebs_gp3",
                                      "actions": actions, "monthly_usd": None})
            continue
        if kind == "aws_instance":
            after = change["after"]
            instance = rates.get("instances", {}).get(after["instance_type"], {})
            add(address, kind, actions,
                hours * instance["on_demand"] if "on_demand" in instance else None,
                hours * instance["spot"] if "spot" in instance else None)
            for device in ("root_block_device", "ebs_block_device"):
                volume = after[device][0]
                price = rate("gp3_gib_month", volume["volume_size"])
                if price is not None:
                    for field, baseline, price_key in (
                        ("iops", 3000, "gp3_iops_month"),
                        ("throughput", 125, "gp3_throughput_month"),
                    ):
                        extra = (volume.get(field) or baseline) - baseline
                        if extra > 0:
                            charge = rate(price_key, extra)
                            if charge is None:
                                price = None
                                break
                            price += charge
                add(f"{address}.{device}", "ebs_gp3", actions, price, price)
        elif kind == "aws_lb":
            hourly = rate("alb_hour", hours)
            # Two enabled AZs, one baseline public address per AZ.
            addresses = rate("ipv4_hour", 2 * hours)
            price = None if hourly is None or addresses is None else hourly + addresses
            add(address, kind, actions, price, price)
        elif kind in by_type:
            price = rate(*by_type[kind])
            add(address, kind, actions, price, price)
        elif kind in NO_BASE_CHARGE:
            add(address, kind, actions, Decimal(0), Decimal(0))
        else:
            add(address, kind, actions, None, None)

    return {
        "schema_version": 1,
        "deployment": deployment["name"],
        "account_id": deployment["account_id"],
        "region": deployment["region"],
        "instance_type": deployment.get("instance_type", "c5n.metal"),
        "purchase": deployment.get("purchase", "on-demand"),
        "endpoint": deployment["endpoint"]["mode"],
        "data_origin": f"https://{deployment['endpoint']['hostname']}",
        "currency": PRICES["currency"],
        "rates_as_of": (PRICES["guided_on_demand_as_of"] if deployment.get("pin_agent_capacity")
                        and deployment["region"] == "us-east-2" and deployment.get("purchase") == "on-demand"
                        else PRICES["as_of"]),
        "price_sources": PRICES["sources"],
        "hours_per_month": hours,
        "monthly_known_subtotal_usd": {mode: usd(price) for mode, price in total.items()},
        "monthly_base_estimate_usd": {
            mode: None if mode in unknown else usd(price) for mode, price in total.items()
        },
        "exclusions": [
            "Data transfer, NAT processing, ALB capacity units and addresses above the two-AZ baseline",
            "DNS queries, log ingestion and storage, shared state infrastructure, taxes, credits and discounts",
            "Spot capacity and price vary by availability zone and time",
        ],
        "resources": sorted(resources, key=lambda row: row["address"]),
    }


def summary(args):
    plan_hash = hashlib.sha256(args.plan.read_bytes()).hexdigest()
    plan = json.loads(terraform("show", "-json", str(args.plan.absolute())))
    if plan.get("errored") or not plan.get("complete", True):
        raise ValueError("Review a complete, successful saved plan.")
    if hashlib.sha256(args.plan.read_bytes()).hexdigest() != plan_hash:
        raise ValueError("The saved plan changed during review.")
    report = {"plan_sha256": plan_hash, **costs(plan)}
    deployment = plan["variables"]["deployment"]["value"]
    if (version := deployment.get("contract_version")) in (1, 2):
        report["contract_version"] = version
        report["deployment_sha256"] = deployment_digest(deployment)
        report["delete_targets"] = [
            {"address": row["address"], "id": row["change"]["before"]["id"]}
            for row in plan.get("resource_changes", [])
            if row["mode"] == "managed" and "delete" in row["change"]["actions"]
        ]
        if version == 2:
            report["nodes"] = fleet_nodes(deployment)
            report["observed_drift"] = describe_drift(plan)
    print(json.dumps(report, indent=2))


def review_fleet_retry(args):
    approved_digest = args.approved_sha256
    retry_digest = args.retry_sha256
    with tempfile.TemporaryDirectory(prefix="paperplanes-fleet-review-") as scratch:
        plans = []
        for name, source, expected in (("approved", args.approved, approved_digest), ("retry", args.retry, retry_digest)):
            data = source.read_bytes()
            if hashlib.sha256(data).hexdigest() != expected:
                raise ValueError(f"The {name} plan does not match its supplied SHA-256.")
            path = Path(scratch) / f"{name}.tfplan"
            path.write_bytes(data)
            plans.append(json.loads(terraform("show", "-json", str(path))))
        changes = fleet_retry(*plans, active_nodes=getattr(args, "active_node", None))
    print(json.dumps({"schema_version": 1, "approved_plan_sha256": approved_digest,
                      "retry_plan_sha256": retry_digest, "nodes": changes,
                      "observed_drift": describe_drift(plans[1])}, indent=2))


def review_fleet_reduction(args):
    plan_hash = hashlib.sha256(args.plan.read_bytes()).hexdigest()
    plan = json.loads(terraform("show", "-json", str(args.plan.absolute())))
    if hashlib.sha256(args.plan.read_bytes()).hexdigest() != plan_hash:
        raise ValueError("The saved fleet reduction changed during review.")
    before = read_json(args.before)["deployment"]
    print(json.dumps({"schema_version": 1, "plan_sha256": plan_hash,
                      "deployment_sha256": deployment_digest(before), "observed_drift": describe_drift(plan),
                      **fleet_reduction(before, plan)}, indent=2))


def has_managed_resources(module):
    return any(resource["mode"] == "managed" for resource in module.get("resources", [])) or any(
        has_managed_resources(child) for child in module.get("child_modules", [])
    )


def deployment_digest(deployment):
    return hashlib.sha256(json.dumps(deployment, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()).hexdigest()


def fleet_approval(args):
    manifest_path = getattr(args, "approval_manifest", None)
    if not manifest_path:
        raise ValueError("A fleet operation requires its exact approval manifest.")
    exact = manifest_path.read_bytes()
    if hashlib.sha256(exact).hexdigest() != args.approval_sha256:
        raise ValueError("The fleet approval manifest does not match its SHA-256.")
    return json.loads(exact, object_pairs_hook=strict_object)


def apply_fleet_reduction(args):
    approved = fleet_approval(args)
    original = read_json(args.before)["deployment"]
    data = args.plan.read_bytes()
    resumed = args.dispatch is not None
    if (approved.get("format") != "paperplanes.fleet.node-removal.v1" or approved.get("action") != "reduce"
            or approved.get("deployment_sha256") != deployment_digest(original)
            or (approved.get("aws_account_id"), approved.get("region"), approved.get("installation"))
               != (original["account_id"], original["region"], original["name"])
            or hashlib.sha256(data).hexdigest() != args.sha256
            or type(approved.get("state_serial")) is not int
            or (resumed and read_json(args.dispatch) != args.approval_sha256)
            or (not resumed and (approved.get("plan_sha256") != args.sha256
                or approved["expires_at_ms"] <= int(time.time() * 1000)))):
        raise ValueError("The node removal does not match its passkey approval.")
    with tempfile.TemporaryDirectory(prefix="paperplanes-node-removal-") as scratch:
        saved = Path(scratch) / "approved.tfplan"
        saved.write_bytes(data)
        plan = json.loads(terraform("show", "-json", str(saved)))
        reviewed = fleet_reduction(original, plan)
        targets = {(row["address"], row["id"]) for row in approved["delete_targets"]}
        remaining = {(row["address"], row["id"]) for row in reviewed["delete_targets"]}
        if (reviewed["removed_nodes"] != [approved["node"]]
                or len(targets) != len(approved["delete_targets"])
                or (not resumed and targets != remaining)
                or not remaining <= targets):
            raise ValueError("The saved plan deletes resources outside the approved node.")
        state = deployed_state()
        if (current_backend() != backend_config(original["state"]) or state["lineage"] != approved["state_lineage"]
                or state["serial"] < approved["state_serial"]
                or (not resumed and state["serial"] != approved["state_serial"])):
            raise ValueError("The backend or state version differs from the approved node removal.")
        if aws(original["region"], "sts", "get-caller-identity")["Account"] != original["account_id"]:
            raise ValueError("AWS credentials do not match the saved plan account.")
        if remaining:
            subprocess.run(["terraform", "apply", "-input=false", "-lock-timeout=5m", "-no-color", str(saved)],
                           stdout=sys.stderr, check=True)
        after = deployed_state()
        if after["lineage"] != state["lineage"] or after["serial"] < state["serial"]:
            raise ValueError("The node removal state lineage changed.")
        reduced = plan["variables"]["deployment"]["value"]
        fleet_instances(reduced, [values for kind, values in state_instances(after) if kind == "aws_instance"])
        if any(values.get("id") in {value for _, value in targets}
               for _, values in state_instances(after)):
            raise ValueError("Terraform still tracks resources for the removed node.")
        instance = next((value for address, value in targets if address == approved["node"]["address"]), None)
        if instance:
            live = aws(original["region"], "ec2", "describe-instances", "--filters", f"Name=instance-id,Values={instance}")
            if live.get("NextToken") or any(row.get("State", {}).get("Name") != "terminated"
                    for reservation in live["Reservations"] for row in reservation["Instances"]):
                raise ValueError("EC2 still reports the removed node.")
        volumes = aws(original["region"], "ec2", "describe-volumes", "--filters",
                      f"Name=tag:PaperplanesHost,Values={approved['node']['host_id']}",
                      f"Name=tag:PaperplanesDeployment,Values={original['name']}")
        if volumes.get("NextToken") or volumes["Volumes"]:
            raise ValueError("EC2 still reports disks owned by the removed node.")
    print(json.dumps({"schema_version": 1, "removed_node": approved["node"]["node_id"],
                      "state_lineage": after["lineage"], "state_serial": after["serial"]}))


def fleet_approval_matches(approved, deployment, nodes):
    return (approved.get("format") == "paperplanes.fleet.execution.v2" and approved.get("nodes") == nodes
            and approved.get("deployment_sha256") == deployment_digest(deployment)
            and (approved.get("aws_account_id"), approved.get("region"), approved.get("installation"))
            == (deployment["account_id"], deployment["region"], deployment["name"]))


def check_fleet_apply(args, plan, deployment, *, resume=False):
    approved = fleet_approval(args)
    nodes = fleet_nodes(deployment)
    if (not fleet_approval_matches(approved, deployment, nodes) or approved.get("action") != "apply"
            or approved.get("plan_sha256") != args.sha256 or approved.get("delete_targets") != []
            or approved.get("receipt_sha256") is not None
            or (approved.get("state_lineage"), approved.get("state_serial")) != (deployment["fleet_identity"], 0)
            or type(approved.get("expires_at_ms")) is not int or not resume and approved["expires_at_ms"] <= int(time.time() * 1000)
            or "fleet_active_nodes" in deployment):
        raise ValueError("The fleet approval does not match the saved initial apply.")
    planned = [row for row in plan["resource_changes"] if row["mode"] == "managed"
               and row["change"]["actions"] != ["no-op"]]
    by_address = {node["address"]: node for node in nodes}
    launches = [row for row in planned if row["type"] == "aws_instance"]
    if len(launches) != len(nodes) or {row["address"] for row in launches} != set(by_address) or any(
            row["change"]["actions"] != ["create"]
            or row["change"]["after"]["instance_type"] != by_address[row["address"]]["instance_type"] for row in launches):
        raise ValueError("The approved plan must launch each pinned fleet node once.")
    if approved.get("changes") != [{"address": row["address"], "action": row["change"]["actions"][0]} for row in planned]:
        raise ValueError("The fleet approval's infrastructure changes differ from the saved plan.")
    return approved


def check_fleet_destroy(args, plan, deployment, receipt):
    approved = fleet_approval(args)
    nodes = fleet_nodes(deployment)
    original_nodes = fleet_nodes({key: value for key, value in deployment.items() if key != "fleet_active_nodes"})
    if (not fleet_approval_matches(approved, deployment, original_nodes) or approved.get("action") != "teardown"
            or approved.get("receipt_sha256") != args.receipt_sha256 or receipt.get("schema_version") != 3
            or (approved.get("state_lineage"), approved.get("state_serial")) != (receipt["lineage"], receipt["serial"])):
        raise ValueError("The fleet removal approval does not match its original receipt.")
    by_key = {node["node_id"]: node for node in nodes}
    expected = {}
    for key, runtime in receipt["nodes"].items():
        node = by_key.get(key)
        if not node or runtime["host_id"] != node["host_id"] or runtime["hostname"] != node["hostname"]:
            raise ValueError("The cleanup receipt contains a node outside the approved fleet.")
        expected[node["address"]] = runtime["instance_id"]
    targets = {row["address"]: row["id"] for row in approved["delete_targets"]}
    if len(targets) != len(approved["delete_targets"]) or any(targets.get(address) != instance for address, instance in expected.items()):
        raise ValueError("The approval must identify every instance in the original fleet cleanup receipt.")
    for row in plan["resource_changes"]:
        if row["mode"] != "managed" or row["change"]["actions"] == ["no-op"]:
            continue
        address = row["address"]
        instance = row["change"].get("before") or {}
        if (row["change"]["actions"] != ["delete"] or not isinstance(instance.get("id"), str) or targets.get(address) != instance["id"]
                or row["type"] == "aws_instance" and expected.get(address) != instance.get("id")):
            raise ValueError("The residual destroy exceeds the original approved fleet inventory.")


def apply_approved(args):
    data = args.plan.read_bytes()
    if hashlib.sha256(data).hexdigest() != args.sha256:
        raise ValueError("The saved plan does not match the approved SHA-256.")
    before = None
    if args.receipt:
        receipt_data = args.receipt.read_bytes()
        if hashlib.sha256(receipt_data).hexdigest() != args.receipt_sha256:
            raise ValueError("The teardown receipt does not match the approved SHA-256.")
        before = json.loads(receipt_data)
    # Allow Terraform to execute only the bytes that were verified above.
    with tempfile.TemporaryDirectory(prefix="paperplanes-approved-plan-") as scratch:
        plan_path = Path(scratch) / "approved.tfplan"
        plan_path.write_bytes(data)
        plan = json.loads(terraform("show", "-json", str(plan_path)))
        deployment = plan["variables"]["deployment"]["value"]
        version = deployment.get("contract_version")
        if version not in (1, 2) or plan.get("errored") or not plan.get("complete"):
            raise ValueError("Expected a complete, successful guided plan.")
        fleet = None
        if version == 2:
            if before is None:
                fleet = check_fleet_apply(args, plan, deployment)
            else:
                check_fleet_destroy(args, plan, deployment, before)
        expected_backend = backend_config(deployment["state"])
        if current_backend() != expected_backend:
            raise ValueError("The saved plan and initialized state backend differ.")
        if aws(deployment["region"], "sts", "get-caller-identity")["Account"] != deployment["account_id"]:
            raise ValueError("AWS credentials do not match the saved plan account.")
        changes = [
            row["change"]["actions"] for row in plan.get("resource_changes", [])
            if row["mode"] == "managed" and row["change"]["actions"] != ["no-op"]
        ]
        if before is not None:
            state = deployed_state()
            if (before["name"], before["account_id"], before["region"], before["backend"]) != (
                deployment["name"], deployment["account_id"], deployment["region"], expected_backend
            ) or state["lineage"] != before["lineage"]:
                raise ValueError("Capture a receipt for the exact installation and state before destroying.")
            if (not changes or any(actions != ["delete"] for actions in changes) or
                    has_managed_resources(plan.get("planned_values", {}).get("root_module", {}))):
                raise ValueError("The teardown requires a full saved destroy plan.")
            if state["serial"] > before["serial"] and not state_instances(state):
                verify_empty(args, before)
                return
            if state["serial"] < before["serial"] or (version == 1 and state["serial"] != before["serial"]):
                raise ValueError("State changed since receipt capture. Reconcile before approving another delete.")
            # Terraform itself rejects stale plans under the backend lock.
        elif any("delete" in actions for actions in changes):
            raise ValueError("Any deletion or replacement requires the separate destructive approval path.")
        if fleet is not None:
            state = deployed_state()
            lineage = state["lineage"] or None
            if (lineage, state["serial"]) != (fleet.get("state_lineage"), fleet["state_serial"]):
                raise ValueError("The runtime state changed after the fleet approval was prepared.")
        # Stdout is reserved for the bounded result.
        subprocess.run(["terraform", "apply", "-input=false", "-lock-timeout=5m", "-no-color",
                        str(plan_path)], stdout=sys.stderr, check=True)
    if before is not None:
        verify_empty(args, before)
    else:
        print(json.dumps({"schema_version": 1, "plan_sha256": args.sha256, "applied": True}))


def apply_fleet_retry(args):
    if read_json(args.dispatch) != args.approval_sha256:
        raise ValueError("A retry requires the original dispatched fleet approval.")
    with tempfile.TemporaryDirectory(prefix="paperplanes-approved-retry-") as scratch:
        original_path, retry_path = (Path(scratch) / name for name in ("original.tfplan", "retry.tfplan"))
        for path, source, expected in ((original_path, args.original, args.original_sha256),
                                       (retry_path, args.plan, args.sha256)):
            data = source.read_bytes()
            if hashlib.sha256(data).hexdigest() != expected:
                raise ValueError("The fleet retry plans do not match their supplied fingerprints.")
            path.write_bytes(data)
        original = json.loads(terraform("show", "-json", str(original_path)))
        retry = json.loads(terraform("show", "-json", str(retry_path)))
        deployment = original["variables"]["deployment"]["value"]
        approval = check_fleet_apply(argparse.Namespace(**{**vars(args), "sha256": args.original_sha256}),
                                     original, deployment, resume=True)
        pending = fleet_retry(original, retry, active_nodes=getattr(args, "active_node", None))
        if not pending or any(node["replaces"] is not None for node in pending):
            raise ValueError("This retry requires missing instances. A tainted instance must be fenced and verified absent first.")
        state = deployed_state()
        if (current_backend() != backend_config(deployment["state"])
                or state["lineage"] != approval["state_lineage"]
                or state["serial"] < approval["state_serial"]):
            raise ValueError("The runtime backend or state lineage no longer matches the original fleet approval.")
        if aws(deployment["region"], "sts", "get-caller-identity")["Account"] != deployment["account_id"]:
            raise ValueError("AWS credentials do not match the saved fleet account.")
        subprocess.run(["terraform", "apply", "-input=false", "-lock-timeout=5m", "-no-color", str(retry_path)],
                       stdout=sys.stderr, check=True)
    print(json.dumps({"schema_version": 1, "plan_sha256": args.sha256, "applied": True, "nodes": pending}))



EC2_INVENTORY = {
    "aws_instance": ("describe-instances", "Instances", "InstanceId", "instance-id"),
    "aws_ebs_volume": ("describe-volumes", "Volumes", "VolumeId", "volume-id"),
    "aws_nat_gateway": ("describe-nat-gateways", "NatGateways", "NatGatewayId", "nat-gateway-id"),
    "aws_eip": ("describe-addresses", "Addresses", "AllocationId", "allocation-id"),
    "aws_network_interface": ("describe-network-interfaces", "NetworkInterfaces", "NetworkInterfaceId", "network-interface-id"),
    "aws_security_group": ("describe-security-groups", "SecurityGroups", "GroupId", "group-id"),
    "aws_route_table": ("describe-route-tables", "RouteTables", "RouteTableId", "route-table-id"),
    "aws_internet_gateway": ("describe-internet-gateways", "InternetGateways", "InternetGatewayId", "internet-gateway-id"),
    "aws_subnet": ("describe-subnets", "Subnets", "SubnetId", "subnet-id"),
    "aws_vpc": ("describe-vpcs", "Vpcs", "VpcId", "vpc-id"),
    "aws_key_pair": ("describe-key-pairs", "KeyPairs", "KeyPairId", "key-pair-id"),
}
NON_OBJECT_RESOURCES = {
    "aws_acm_certificate_validation", "aws_iam_role_policy",
    "aws_lb_target_group_attachment", "aws_route53_record",
}
# EC2 Describe APIs below verify these resource kinds directly. Resource
# Groups Tagging can retain deleted resource ARNs after EC2 reports absence.
EC2_NATIVE_TAG_TYPES = {
    "elastic-ip", "instance", "internet-gateway", "key-pair", "launch-template",
    "natgateway", "network-interface", "route-table", "security-group",
    "security-group-rule", "spot-instances-request", "subnet", "volume", "vpc",
}


def current_backend():
    if terraform("workspace", "show").strip() != "default":
        raise ValueError("Teardown verification requires the default Terraform workspace.")
    local = read_json(Path(os.environ.get("TF_DATA_DIR", ".terraform")) / "terraform.tfstate")
    backend = local["backend"]
    if backend["type"] != "s3" or not backend["config"]["encrypt"]:
        raise ValueError("Teardown verification requires the encrypted S3 backend.")
    config = backend["config"]
    return backend_config(config) | {"workspace_key_prefix": config["workspace_key_prefix"]}


def deployed_state():
    state = json.loads(terraform("state", "pull"))
    if state.get("version") != 4 or not state.get("lineage") or not isinstance(state.get("serial"), int):
        raise ValueError("Expected an initialized Terraform state with lineage and serial.")
    return state


def state_instances(state):
    return [
        (resource["type"], instance["attributes"])
        for resource in state["resources"] if resource["mode"] == "managed"
        for instance in resource["instances"]
    ]


def test_expiry(args):
    deployment = read_json(args.manifest)["deployment"]
    expires = deployment.get("test_expires_at")
    if not expires:
        print(json.dumps({"expired": False}))
        return
    expires_at = datetime.strptime(expires, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)
    if current_backend() != backend_config(deployment["state"]):
        raise ValueError("The test manifest does not match the initialized state backend.")
    resources = state_instances(deployed_state())
    if not resources:
        print(json.dumps({"expired": False}))
        return
    tags = [values["tags"] for _, values in resources if values.get("tags")]
    if not tags or any(tag.get(TAG) != deployment["name"] or tag.get(TEST_EXPIRY_TAG) != expires for tag in tags):
        raise ValueError("The deployed resources do not have the manifest's test expiry.")
    print(json.dumps({"deployment": deployment["name"], "expires_at": expires,
                      "expired": expires_at <= datetime.now(timezone.utc)}))


def receipt(args):
    deployment = read_json(args.manifest)["deployment"]
    backend = current_backend()
    if backend != backend_config(deployment["state"]):
        raise ValueError("The manifest does not match the initialized state backend.")
    state = deployed_state()
    resources = state_instances(state)
    hosts = [values for kind, values in resources if kind == "aws_instance"]
    region, account, name = (deployment[key] for key in ("region", "account_id", "name"))
    version = deployment.get("contract_version")
    guided = version in (1, 2)
    if guided:
        identity = aws(region, "sts", "get-caller-identity")
        if identity["Account"] != account:
            raise ValueError("AWS credentials do not match the manifest account.")
        partition = identity["Arn"].split(":")[1]
        tagged = [values["tags"] for _, values in resources if "tags" in values]
        if not tagged or any(tags.get(TAG) != name or tags.get("ppr.owner") != deployment["owner"] for tags in tagged):
            raise ValueError("The Terraform state does not have this installation's ownership tags.")
    if version == 2:
        nodes = fleet_instances(deployment, hosts)
        tainted = fleet_instances(deployment, [instance["attributes"] for resource in state["resources"]
            if resource["mode"] == "managed" and resource["type"] == "aws_instance"
            for instance in resource["instances"] if instance.get("status") == "tainted"])
    else:
        if len(hosts) > 1 or (not hosts and not guided):
            raise ValueError("Expected at most one host owned by this installation.")
        host = next(iter(hosts), None)
        if host:
            arn = host["arn"].split(":", 5)
            partition = arn[1]
            if host["tags"][TAG] != name or arn[2:] != ["ec2", region, account, f"instance/{host['id']}"]:
                raise ValueError("The deployed instance does not match the manifest.")
    records = [
        {key: values[key] for key in ("zone_id", "fqdn", "type")}
        for kind, values in resources if kind == "aws_route53_record"
    ]
    ids = {}
    for kind, values in resources:
        if kind not in NON_OBJECT_RESOURCES:
            ids.setdefault(kind, []).append(values["key_pair_id"] if kind == "aws_key_pair" else values["id"])
    if hosts:
        ids["aws_ebs_volume"] = [
            block["volume_id"] for instance in hosts
            for key in ("root_block_device", "ebs_block_device") for block in instance[key]
        ]
        ids["aws_network_interface"] = [instance["primary_network_interface_id"] for instance in hosts]
    certificate = deployment["endpoint"].get("public_certificate_arn")
    if certificate:
        attached = {values["certificate_arn"] for kind, values in resources if kind == "aws_lb_listener"}
        if attached and attached != {certificate}:
            raise ValueError("The deployed listener certificate does not match the manifest.")
        certificates = ids.setdefault("aws_acm_certificate", [])
        if certificate not in certificates:
            certificates.append(certificate)
    print(json.dumps({
        "schema_version": 3 if version == 2 else 2, "name": deployment["name"], "region": region,
        "account_id": account, "partition": partition,
        **({"nodes": nodes, "tainted_nodes": sorted(tainted)} if version == 2 else {"instance_id": host["id"] if host else None}),
        "backend": backend, "lineage": state["lineage"], "serial": state["serial"],
        "records": records, "ids": ids,
    }, indent=2))


def aws_exists(region, service, action, operation, missing, *arguments):
    result = subprocess.run([
        *aws_cli(region), service, action, *arguments,
    ], capture_output=True, encoding="utf-8")
    if result.returncode == 0:
        return True
    if aws_error(result.stderr, operation) in missing:
        return False
    raise ValueError(result.stderr.strip() or f"Could not verify {service} {action}.")


def certificate_exists(region, arn):
    return aws_exists(region, "acm", "describe-certificate", "DescribeCertificate",
                      {"ResourceNotFoundException"}, "--certificate-arn", arn)


def verify_empty(args, before=None):
    if before is None:
        before = read_json(args.receipt)
    if before.get("schema_version") not in (2, 3) or current_backend() != before["backend"]:
        raise ValueError("The cleanup receipt does not match the current state backend.")
    state = deployed_state()
    if state["lineage"] != before["lineage"] or state["serial"] <= before["serial"]:
        raise ValueError("Expected a post-destroy state with the same lineage and a newer serial.")
    if any(resource["instances"] for resource in state["resources"] if resource["mode"] == "managed"):
        raise ValueError("Terraform still tracks resources in this deployment.")
    name, region, account = (before[key] for key in ("name", "region", "account_id"))
    if aws(region, "sts", "get-caller-identity")["Account"] != account:
        raise ValueError("AWS credentials do not match the receipt account.")
    ids = dict(before["ids"])
    vpc_ids = ids.get("aws_vpc", [])
    remaining = {
        row["ResourceARN"]
        for row in aws(region, "resourcegroupstaggingapi", "get-resources",
                       "--tag-filters", f"Key={TAG},Values={name}")["ResourceTagMappingList"]
        if not (row["ResourceARN"].split(":")[2] == "ec2" and
                row["ResourceARN"].split(":", 5)[-1].split("/", 1)[0] in EC2_NATIVE_TAG_TYPES)
    }

    def collect(kind, rows, key):
        recorded = ids.pop(kind, [])
        remaining.update(row[key] for row in rows if row[key] in recorded)

    for kind, (operation, items, id_key, id_filter) in EC2_INVENTORY.items():
        recorded = ids.pop(kind, [])
        flag = "--filter" if kind == "aws_nat_gateway" else "--filters"
        # Query the IDs separately so an untagged leak can't pass verification.
        filters = [f"Name=tag:{TAG},Values={name}"]
        if recorded:
            filters.append(f"Name={id_filter},Values={','.join(recorded)}")
        if kind == "aws_route_table":
            recorded_associations = set(ids.pop("aws_route_table_association", []))
        for query in filters:
            result = aws(region, "ec2", operation, flag, query)
            rows = result.get(items, [])
            if kind == "aws_instance":
                rows = [row for reservation in result["Reservations"] for row in reservation[items]
                        if row["State"]["Name"] != "terminated"]
            remaining.update(row[id_key] for row in rows if row.get("State") != "deleted")
            if kind == "aws_route_table":
                remaining.update(
                    entry["RouteTableAssociationId"] for row in rows for entry in row["Associations"]
                    if entry["RouteTableAssociationId"] in recorded_associations
                )
        if kind == "aws_route_table" and recorded_associations:
            result = aws(region, "ec2", operation, flag,
                         f"Name=association.route-table-association-id,Values={','.join(recorded_associations)}")
            remaining.update(
                entry["RouteTableAssociationId"] for row in result[items] for entry in row["Associations"]
                if entry["RouteTableAssociationId"] in recorded_associations
            )
    rule_ids = ids.pop("aws_vpc_security_group_egress_rule", []) + ids.pop("aws_vpc_security_group_ingress_rule", [])
    tag_filter = f"Name=tag:{TAG},Values={name}"
    rule_filters = [tag_filter]
    if rule_ids:
        rule_filters.append(f"Name=security-group-rule-id,Values={','.join(rule_ids)}")
    for query in rule_filters:
        rows = aws(region, "ec2", "describe-security-group-rules", "--filters", query)["SecurityGroupRules"]
        remaining.update(row["SecurityGroupRuleId"] for row in rows)
    spot_filters = [tag_filter]
    if before["schema_version"] == 3 and (instances := before["ids"].get("aws_instance")):
        spot_filters.append(f"Name=instance-id,Values={','.join(instances)}")
    elif before.get("instance_id"):
        spot_filters.append(f"Name=instance-id,Values={before['instance_id']}")
    for query in spot_filters:
        spot = aws(region, "ec2", "describe-spot-instance-requests", "--filters", query, "Name=state,Values=open,active")
        remaining.update(row["SpotInstanceRequestId"] for row in spot["SpotInstanceRequests"])
    if vpc_ids:
        # Service-created NAT and load balancer ENIs do not inherit our tags.
        interfaces = aws(region, "ec2", "describe-network-interfaces", "--filters",
                         f"Name=vpc-id,Values={','.join(vpc_ids)}")["NetworkInterfaces"]
        remaining.update(row["NetworkInterfaceId"] for row in interfaces)

    for kind, operation, items, key in (
        ("aws_iam_role", "list-roles", "Roles", "RoleName"),
        ("aws_iam_instance_profile", "list-instance-profiles", "InstanceProfiles", "InstanceProfileName"),
    ):
        if kind in ids:
            collect(kind, aws(region, "iam", operation)[items], key)
    templates = aws(region, "ec2", "describe-launch-templates")["LaunchTemplates"]
    tagged_templates = [
        row["LaunchTemplateId"] for row in templates
        if any(tag["Key"] == TAG and tag["Value"] == name for tag in row.get("Tags", []))
    ]
    remaining.update(tagged_templates)
    collect("aws_launch_template", templates, "LaunchTemplateId")
    for arn in ids.pop("aws_acm_certificate", []):
        if certificate_exists(region, arn):
            remaining.add(arn)

    if "aws_lb" in ids:
        lbs = aws(region, "elbv2", "describe-load-balancers")["LoadBalancers"]
        # Listeners and rules cannot survive their parent load balancer.
        for lb in lbs:
            if lb["LoadBalancerArn"] not in ids["aws_lb"]:
                continue
            listeners = aws(region, "elbv2", "describe-listeners",
                            "--load-balancer-arn", lb["LoadBalancerArn"])["Listeners"]
            listeners_by_id = {row["ListenerArn"] for row in listeners}
            remaining.update(listeners_by_id.intersection(ids.get("aws_lb_listener", [])))
            for listener in listeners_by_id:
                rules = aws(region, "elbv2", "describe-rules", "--listener-arn", listener)["Rules"]
                remaining.update(row["RuleArn"] for row in rules if row["RuleArn"] in ids.get("aws_lb_listener_rule", []))
        ids.pop("aws_lb_listener", None)
        ids.pop("aws_lb_listener_rule", None)
        collect("aws_lb", lbs, "LoadBalancerArn")
        collect("aws_lb_target_group", aws(region, "elbv2", "describe-target-groups")["TargetGroups"], "TargetGroupArn")
    for group in ids.pop("aws_cloudwatch_log_group", []):
        logs = aws(region, "logs", "describe-log-groups", "--log-group-name-prefix", group)["logGroups"]
        remaining.update(row["logGroupName"] for row in logs if row["logGroupName"] == group)
    ids.pop("aws_cloudwatch_log_stream", None)  # Streams are deleted with their group.

    zone_ids = {zone["Id"].split("/")[-1] for zone in aws(region, "route53", "list-hosted-zones")["HostedZones"]}
    remaining.update(f"route53:{zone}" for zone in ids.pop("aws_route53_zone", []) if zone in zone_ids)
    for record in before["records"]:
        zone, fqdn, kind = (record[key] for key in ("zone_id", "fqdn", "type"))
        if zone not in zone_ids:
            continue
        candidates = aws(region, "route53", "list-resource-record-sets", "--hosted-zone-id", zone,
                         "--start-record-name", fqdn, "--start-record-type", kind, "--max-items", "1")
        if any(row["Name"].rstrip(".") == fqdn.rstrip(".") and row["Type"] == kind
               for row in candidates["ResourceRecordSets"]):
            remaining.add(f"route53:{zone}:{fqdn}:{kind}")
    if ids:
        raise ValueError(f"No exact inventory check for resource kinds: {', '.join(sorted(ids))}.")
    print(json.dumps({"deployment": name, "empty": not remaining, "remaining": sorted(remaining)}, indent=2))
    if remaining:
        raise SystemExit(1)


def verify_backend_removed(args):
    before = read_json(args.receipt)
    if before.get("schema_version") not in (2, 3):
        raise ValueError("Expected a teardown receipt with a recorded backend.")
    backend = before["backend"]
    region, bucket = (backend[key] for key in ("region", "bucket"))
    table = backend.get("dynamodb_table")
    account = before["account_id"]
    if aws(region, "sts", "get-caller-identity")["Account"] != account:
        raise ValueError("AWS credentials do not match the receipt account.")
    remaining = []
    if aws_exists(region, "s3api", "head-bucket", "HeadBucket", {"404", "NotFound", "NoSuchBucket"},
                  "--bucket", bucket, "--expected-bucket-owner", account):
        remaining.append(bucket)
    if table and aws_exists(region, "dynamodb", "describe-table", "DescribeTable", {"ResourceNotFoundException"},
                  "--table-name", table):
        remaining.append(table)
    report = {"deployment": before["name"], "empty": not remaining, "remaining": remaining}
    if backend.get("kms_key_id"):
        report["customer_managed_kms_key_arn"] = backend["kms_key_id"]
    print(json.dumps(report, indent=2))
    if remaining:
        raise SystemExit(1)



def provisioning_policy(args):
    deployment = read_json(args.manifest)["deployment"]
    managed_resources = None
    if args.receipt:
        before = read_json(args.receipt)
        if (before.get("schema_version") != (3 if deployment.get("contract_version") == 2 else 2) or
                any(before[key] != deployment[key] for key in ("name", "account_id", "region")) or
                before["backend"] != backend_config(deployment["state"]) or
                not isinstance(before.get("ids"), dict)):
            raise ValueError("The ownership receipt must match the deployment and state backend.")
        managed_resources = before["ids"]
    rendered = policies(deployment, managed_resources=managed_resources, phase=args.phase).get(args.kind)
    if not rendered or not rendered["Statement"]:
        raise ValueError("The selected policy does not apply to this endpoint mode.")
    limit = 10240 if args.kind == "provisioner" else 6144
    if len(json.dumps(rendered, separators=(",", ":"))) > limit:
        raise ValueError(f"The generated policy exceeds the IAM {limit}-character limit.")
    print(json.dumps(rendered, indent=2))


def main():
    global AWS_PROFILE
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", help="AWS CLI profile for customer-side operations.")
    subcommands = parser.add_subparsers(required=True)
    for handler, argument in (
        (compile_manifest, "manifest"), (backend, "manifest"), (seed_state, "manifest"),
        (summary, "plan"), (provisioning_policy, "manifest"), (test_expiry, "manifest"),
        (receipt, "manifest"), (verify_empty, "receipt"), (verify_backend_removed, "receipt"),
    ):
        subparser = subcommands.add_parser(handler.__name__.replace("_", "-"))
        subparser.add_argument(argument, type=Path)
        if handler is backend:
            subparser.add_argument("--verify-owner", action="store_true",
                                   help="Verify the state bucket and lock table belong to the selected account.")
        if handler is provisioning_policy:
            subparser.add_argument("--kind", choices=("provisioner", "backend", "public_endpoint", "runtime_boundary"),
                                   default="provisioner")
            subparser.add_argument("--receipt", type=Path,
                                   help="Scope endpoint permissions to the IDs in the ownership receipt.")
            subparser.add_argument("--phase", choices=("provision", "teardown"),
                                   help="With a receipt, defaults to teardown. Use provision to refresh the apply policy.")
        subparser.set_defaults(handler=handler)
    retry = subcommands.add_parser("review-fleet-retry")
    retry.add_argument("approved", type=Path)
    retry.add_argument("retry", type=Path)
    retry.add_argument("--approved-sha256", required=True)
    retry.add_argument("--retry-sha256", required=True)
    retry.add_argument("--active-node", action="append", help="A surviving node from the verified fleet membership.")
    retry.set_defaults(handler=review_fleet_retry)
    reduction = subcommands.add_parser("review-fleet-reduction")
    reduction.add_argument("before", type=Path)
    reduction.add_argument("plan", type=Path)
    reduction.set_defaults(handler=review_fleet_reduction)
    remove_node = subcommands.add_parser("apply-fleet-reduction")
    remove_node.add_argument("before", type=Path)
    remove_node.add_argument("plan", type=Path)
    remove_node.add_argument("--sha256", required=True)
    remove_node.add_argument("--approval-manifest", type=Path, required=True)
    remove_node.add_argument("--approval-sha256", required=True)
    remove_node.add_argument("--dispatch", type=Path, help="The original dispatch receipt for a residual plan.")
    remove_node.set_defaults(handler=apply_fleet_reduction)
    retry_apply = subcommands.add_parser("apply-fleet-retry")
    retry_apply.add_argument("original", type=Path)
    retry_apply.add_argument("plan", type=Path)
    retry_apply.add_argument("--original-sha256", required=True)
    retry_apply.add_argument("--sha256", required=True)
    retry_apply.add_argument("--active-node", action="append", help="A surviving node from the verified fleet membership.")
    retry_apply.add_argument("--approval-manifest", type=Path, required=True)
    retry_apply.add_argument("--approval-sha256", required=True)
    retry_apply.add_argument("--dispatch", type=Path, required=True, help="The controller's durable original dispatch receipt.")
    retry_apply.set_defaults(handler=apply_fleet_retry)
    for action in ("apply-approved", "destroy"):
        subparser = subcommands.add_parser(action)
        subparser.add_argument("plan", type=Path)
        subparser.add_argument("--sha256", required=True, help="SHA-256 from the approved saved plan summary.")
        subparser.add_argument("--approval-manifest", type=Path, help="The exact approved manifest for contract v2.")
        subparser.add_argument("--approval-sha256", help="SHA-256 of the approved fleet manifest.")
        subparser.set_defaults(handler=apply_approved, receipt=None)
        if action == "destroy":
            subparser.add_argument("--receipt", type=Path, required=True)
            subparser.add_argument("--receipt-sha256", required=True, help="SHA-256 of the approved teardown receipt.")
    args = parser.parse_args()
    AWS_PROFILE = args.profile
    try:
        args.handler(args)
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
