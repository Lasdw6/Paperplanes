#!/usr/bin/env python3
"""Render the customer-side backend, review a saved plan, or verify teardown."""
import argparse
import hashlib
import json
import subprocess
from decimal import Decimal
from pathlib import Path

TAG = "PaperplanesDeployment"
NO_BASE_CHARGE = {
    "aws_acm_certificate", "aws_acm_certificate_validation",
    "aws_iam_instance_profile", "aws_iam_role", "aws_iam_role_policy",
    "aws_internet_gateway", "aws_key_pair", "aws_lb_listener",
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


def backend(args):
    deployment = read_json(args.manifest)["deployment"]
    state = deployment["state"]
    fields = {name: state[name] for name in ("bucket", "key", "region", "dynamodb_table")}
    if not all(isinstance(value, str) and value.strip() for value in fields.values()):
        raise ValueError("The S3 backend requires bucket, key, region, and dynamodb_table.")
    account_id = deployment["account_id"]
    if not (isinstance(account_id, str) and account_id.isascii() and account_id.isdigit() and len(account_id) == 12):
        raise ValueError("The deployment must identify a 12-digit customer AWS account ID.")
    if args.verify_owner:
        region = fields["region"]
        command("aws", "--no-cli-pager", "--region", region, "s3api", "head-bucket",
                "--bucket", fields["bucket"], "--expected-bucket-owner", account_id)
        table = aws(region, "dynamodb", "describe-table", "--table-name", fields["dynamodb_table"])
        if table["Table"]["TableArn"].split(":")[4] != account_id:
            raise ValueError("The DynamoDB lock table belongs to a different AWS account.")
    for name, value in fields.items():
        print(f"{name} = {json.dumps(value)}")
    print(f"allowed_account_ids = [{json.dumps(account_id)}]")


def usd(value):
    return None if value is None else float(value.quantize(Decimal("0.01")))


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

    def add(address, kind, actions, demand, spot, components=None):
        row = {
            "address": address, "type": kind, "actions": actions,
            "monthly_usd": {"on_demand": usd(demand), "spot": usd(spot)},
        }
        if components:
            row["components"] = components
        resources.append(row)
        for mode, price in (("on_demand", demand), ("spot", spot)):
            if price is None:
                unknown.add(mode)
            else:
                total[mode] += price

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
            continue
        if kind == "aws_instance":
            after = change["after"]
            instance = rates.get("instances", {}).get(after["instance_type"], {})
            root_cost = rate("gp3_gib_month", after["root_block_device"][0]["volume_size"])
            sandbox_cost = rate("gp3_gib_month", after["ebs_block_device"][0]["volume_size"])
            add(address, kind, actions,
                hours * instance["on_demand"] if "on_demand" in instance else None,
                hours * instance["spot"] if "spot" in instance else None,
                [
                    {"name": "EC2 root gp3", "monthly_usd": usd(root_cost)},
                    {"name": "Sandbox gp3", "monthly_usd": usd(sandbox_cost)},
                ])
            for component in (root_cost, sandbox_cost):
                if component is None:
                    unknown.update(total)
                else:
                    for mode in total:
                        total[mode] += component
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
            "DNS queries, retained shared state infrastructure, taxes, credits and discounts",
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


def managed_state(module):
    for resource in module.get("resources", []):
        if resource["mode"] == "managed":
            yield resource
    for child in module.get("child_modules", []):
        yield from managed_state(child)


def receipt(args):
    deployment = read_json(args.manifest)["deployment"]
    state = json.loads(terraform("show", "-json"))
    root = state.get("values", {}).get("root_module", {})
    resources = list(managed_state(root))
    instances = [r["values"] for r in resources if r["type"] == "aws_instance"]
    if len(instances) != 1 or instances[0]["tags"][TAG] != deployment["name"]:
        raise ValueError("The Terraform state does not contain the host from this deployment.")
    records = [
        {key: r["values"][key] for key in ("zone_id", "fqdn", "type")}
        for r in resources if r["type"] == "aws_route53_record"
    ]
    zones = [r["values"]["zone_id"] for r in resources if r["type"] == "aws_route53_zone"]
    print(json.dumps({
        "schema_version": 1, "name": deployment["name"], "region": deployment["region"],
        "account_id": deployment["account_id"], "instance_id": instances[0]["id"],
        "records": records, "private_zone_ids": zones,
    }, indent=2))


def verify_empty(args):
    before = read_json(args.receipt)
    name, region, account = (before[key] for key in ("name", "region", "account_id"))
    if aws(region, "sts", "get-caller-identity")["Account"] != account:
        raise ValueError("AWS credentials do not match the receipt account.")
    if terraform("state", "list").strip():
        raise ValueError("Terraform still tracks resources in this deployment.")
    remaining = [
        row["ResourceARN"]
        for row in aws(region, "resourcegroupstaggingapi", "get-resources",
                       "--tag-filters", f"Key={TAG},Values={name}")["ResourceTagMappingList"]
        # EC2 retains terminated instance and deleted NAT records for a while.
        # The service-specific queries below check their live states.
        if not row["ResourceARN"].split(":", 5)[-1].startswith(("instance/", "natgateway/"))
    ]
    tag_filter = f"Name=tag:{TAG},Values={name}"
    instances = aws(region, "ec2", "describe-instances", "--filters", tag_filter,
                    "Name=instance-state-name,Values=pending,running,shutting-down,stopping,stopped")
    remaining.extend(i["InstanceId"] for r in instances["Reservations"] for i in r["Instances"])
    for operation, items, id_key in (
        ("describe-volumes", "Volumes", "VolumeId"),
        ("describe-nat-gateways", "NatGateways", "NatGatewayId"),
        ("describe-addresses", "Addresses", "AllocationId"),
        ("describe-network-interfaces", "NetworkInterfaces", "NetworkInterfaceId"),
        ("describe-security-groups", "SecurityGroups", "GroupId"),
        ("describe-route-tables", "RouteTables", "RouteTableId"),
        ("describe-internet-gateways", "InternetGateways", "InternetGatewayId"),
        ("describe-subnets", "Subnets", "SubnetId"),
        ("describe-vpcs", "Vpcs", "VpcId"),
    ):
        filter_option = "--filter" if operation == "describe-nat-gateways" else "--filters"
        result = aws(region, "ec2", operation, filter_option, tag_filter)
        remaining.extend(row[id_key] for row in result[items] if row.get("State") != "deleted")
    spot = aws(region, "ec2", "describe-spot-instance-requests", "--filters",
               f"Name=instance-id,Values={before['instance_id']}", "Name=state,Values=open,active")
    remaining.extend(row["SpotInstanceRequestId"] for row in spot["SpotInstanceRequests"])
    for operation, items, id_key in (
        ("list-roles", "Roles", "RoleName"),
        ("list-instance-profiles", "InstanceProfiles", "InstanceProfileName"),
    ):
        for row in aws(region, "iam", operation)[items]:
            if row[id_key] == f"{name}-runtime":
                remaining.append(row["Arn"])

    zone_ids = {zone["Id"].split("/")[-1] for zone in aws(region, "route53", "list-hosted-zones")["HostedZones"]}
    remaining.extend(f"route53:{zone}" for zone in before["private_zone_ids"] if zone in zone_ids)
    for record in before["records"]:
        zone, fqdn, kind = (record[key] for key in ("zone_id", "fqdn", "type"))
        if zone not in zone_ids:
            continue
        candidates = aws(region, "route53", "list-resource-record-sets", "--hosted-zone-id", zone,
                         "--start-record-name", fqdn, "--start-record-type", kind, "--max-items", "1")
        if any(row["Name"].rstrip(".") == fqdn.rstrip(".") and row["Type"] == kind
               for row in candidates["ResourceRecordSets"]):
            remaining.append(f"route53:{zone}:{fqdn}:{kind}")
    remaining = sorted(set(remaining))
    print(json.dumps({"deployment": name, "empty": not remaining, "remaining": remaining}, indent=2))
    if remaining:
        raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(required=True)
    for handler, argument in (
        (backend, "manifest"), (summary, "plan"), (receipt, "manifest"), (verify_empty, "receipt"),
    ):
        subparser = subcommands.add_parser(handler.__name__.replace("_", "-"))
        subparser.add_argument(argument, type=Path)
        if handler is backend:
            subparser.add_argument("--verify-owner", action="store_true",
                                   help="Verify the state bucket and lock table belong to the selected account.")
        subparser.set_defaults(handler=handler)
    args = parser.parse_args()
    try:
        args.handler(args)
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
