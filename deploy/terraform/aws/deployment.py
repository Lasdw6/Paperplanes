#!/usr/bin/env python3
"""Render the customer-side backend, review a saved plan, or verify teardown."""
import argparse
import hashlib
import json
import os
import re
import subprocess
import tempfile
import time
from datetime import datetime, timezone
from decimal import Decimal, ROUND_HALF_UP
from pathlib import Path
from provisioning_policy import policies, workspace_key_prefix

TAG = "PaperplanesDeployment"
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


def aws(region, *argv):
    return json.loads(command("aws", "--no-cli-pager", "--output", "json", "--region", region, *argv))


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def backend_config(state):
    fields = {name: state[name] for name in ("bucket", "key", "region", "dynamodb_table")}
    if not all(isinstance(value, str) and value.strip() for value in fields.values()):
        raise ValueError("The S3 backend requires bucket, key, region, and dynamodb_table.")
    return {**fields, "workspace_key_prefix": workspace_key_prefix(fields["key"])}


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
        table = aws(region, "dynamodb", "describe-table", "--table-name", fields["dynamodb_table"])
        if table["Table"]["TableArn"].split(":")[4] != account_id:
            raise ValueError("The DynamoDB lock table belongs to a different AWS account.")
    for name, value in fields.items():
        print(f"{name} = {json.dumps(value)}")
    print(f"allowed_account_ids = [{json.dumps(account_id)}]")


def aws_error(stderr, operation):
    match = re.search(r"An error occurred \(([^)]+)\) when calling the " + operation + " operation", stderr)
    return match.group(1) if match else None


def seed_state(args):
    deployment = read_json(args.manifest)["deployment"]
    state = backend_config(deployment["state"])
    account = backend_account(deployment)
    # Terraform 1.14 treats a zero-length object as empty state. In a bucket
    # with prefix-scoped ListBucket, an absent object can return AccessDenied.
    with tempfile.TemporaryDirectory(prefix="paperplanes-state-seed-") as scratch:
        empty = Path(scratch) / "empty-state"
        empty.touch()
        command_line = [
            "aws", "--no-cli-pager", "--region", state["region"], "s3api", "put-object",
            "--bucket", state["bucket"], "--key", state["key"], "--body", str(empty),
            "--expected-bucket-owner", account, "--if-none-match", "*",
            "--server-side-encryption", "AES256",
        ]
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
                price = rate("gp3_gib_month", after[device][0]["volume_size"])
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
        "rates_as_of": PRICES["as_of"],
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
    print(json.dumps({"plan_sha256": plan_hash, **costs(plan)}, indent=2))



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


def current_backend():
    if terraform("workspace", "show").strip() != "default":
        raise ValueError("Teardown verification requires the default Terraform workspace.")
    local = read_json(Path(os.environ.get("TF_DATA_DIR", ".terraform")) / "terraform.tfstate")
    backend = local["backend"]
    if backend["type"] != "s3" or not backend["config"]["encrypt"]:
        raise ValueError("Teardown verification requires the encrypted S3 backend.")
    return {key: backend["config"][key] for key in ("bucket", "key", "region", "dynamodb_table", "workspace_key_prefix")}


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
    if len(hosts) != 1 or hosts[0]["tags"][TAG] != deployment["name"]:
        raise ValueError("The Terraform state does not contain the host from this deployment.")
    host = hosts[0]
    _, partition, service, region, account, target = host["arn"].split(":", 5)
    if (service, target, region, account) != (
        "ec2", f"instance/{host['id']}", deployment["region"], deployment["account_id"]
    ):
        raise ValueError("The deployed instance ARN does not match the manifest.")
    records = [
        {key: values[key] for key in ("zone_id", "fqdn", "type")}
        for kind, values in resources if kind == "aws_route53_record"
    ]
    ids = {}
    for kind, values in resources:
        if kind not in NON_OBJECT_RESOURCES:
            ids.setdefault(kind, []).append(values["key_pair_id"] if kind == "aws_key_pair" else values["id"])
    ids["aws_ebs_volume"] = [
        block["volume_id"] for key in ("root_block_device", "ebs_block_device") for block in host[key]
    ]
    ids["aws_network_interface"] = [host["primary_network_interface_id"]]
    certificate = deployment["endpoint"].get("public_certificate_arn")
    if certificate:
        attached = {values["certificate_arn"] for kind, values in resources if kind == "aws_lb_listener"}
        if attached and attached != {certificate}:
            raise ValueError("The deployed listener certificate does not match the manifest.")
        certificates = ids.setdefault("aws_acm_certificate", [])
        if certificate not in certificates:
            certificates.append(certificate)
    print(json.dumps({
        "schema_version": 2, "name": deployment["name"], "region": region,
        "account_id": account, "partition": partition, "instance_id": host["id"],
        "backend": backend, "lineage": state["lineage"], "serial": state["serial"],
        "records": records, "ids": ids,
    }, indent=2))


def certificate_exists(region, arn):
    result = subprocess.run([
        "aws", "--no-cli-pager", "--region", region, "acm", "describe-certificate", "--certificate-arn", arn,
    ], capture_output=True, encoding="utf-8")
    if result.returncode == 0:
        return True
    if aws_error(result.stderr, "DescribeCertificate") == "ResourceNotFoundException":
        return False
    raise ValueError(result.stderr.strip() or f"Could not verify ACM certificate {arn}.")


def verify_empty(args):
    before = read_json(args.receipt)
    if before.get("schema_version") != 2 or current_backend() != before["backend"]:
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
    remaining = {
        row["ResourceARN"]
        for row in aws(region, "resourcegroupstaggingapi", "get-resources",
                       "--tag-filters", f"Key={TAG},Values={name}")["ResourceTagMappingList"]
        # EC2 retains terminated instance and deleted NAT records temporarily.
        if not row["ResourceARN"].split(":", 5)[-1].startswith(("instance/", "natgateway/"))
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
    for kind in ("aws_vpc_security_group_egress_rule", "aws_vpc_security_group_ingress_rule"):
        keys = ids.pop(kind, [])
        if keys:
            rows = aws(region, "ec2", "describe-security-group-rules", "--filters",
                       f"Name=security-group-rule-id,Values={','.join(keys)}")["SecurityGroupRules"]
            remaining.update(row["SecurityGroupRuleId"] for row in rows)
    spot = aws(region, "ec2", "describe-spot-instance-requests", "--filters",
               f"Name=instance-id,Values={before['instance_id']}", "Name=state,Values=open,active")
    remaining.update(row["SpotInstanceRequestId"] for row in spot["SpotInstanceRequests"])

    for kind, operation, items, key in (
        ("aws_iam_role", "list-roles", "Roles", "RoleName"),
        ("aws_iam_instance_profile", "list-instance-profiles", "InstanceProfiles", "InstanceProfileName"),
    ):
        if kind in ids:
            collect(kind, aws(region, "iam", operation)[items], key)
    if "aws_launch_template" in ids:
        templates = aws(region, "ec2", "describe-launch-templates")["LaunchTemplates"]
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



def provisioning_policy(args):
    rendered = policies(read_json(args.manifest)["deployment"])[args.kind]
    if not rendered["Statement"]:
        raise ValueError("The selected policy does not apply to this endpoint mode.")
    limit = 10240 if args.kind == "provisioner" else 6144
    if len(json.dumps(rendered, separators=(",", ":"))) > limit:
        raise ValueError(f"The generated policy exceeds the IAM {limit}-character limit.")
    print(json.dumps(rendered, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(required=True)
    for handler, argument in (
        (backend, "manifest"), (seed_state, "manifest"), (summary, "plan"), (provisioning_policy, "manifest"), (test_expiry, "manifest"), (receipt, "manifest"), (verify_empty, "receipt"),
    ):
        subparser = subcommands.add_parser(handler.__name__.replace("_", "-"))
        subparser.add_argument(argument, type=Path)
        if handler is backend:
            subparser.add_argument("--verify-owner", action="store_true",
                                   help="Verify the state bucket and lock table belong to the selected account.")
        if handler is provisioning_policy:
            subparser.add_argument("--kind", choices=("provisioner", "public_endpoint", "runtime_boundary"), default="provisioner")
        subparser.set_defaults(handler=handler)
    args = parser.parse_args()
    try:
        args.handler(args)
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
