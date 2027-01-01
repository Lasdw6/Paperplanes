#!/usr/bin/env python3
"""Pin a Spot maximum in a scratch copy of the manual deployment module."""

import argparse
import base64
from decimal import Decimal, InvalidOperation
import gzip
import json
import re
from pathlib import Path


LIMITS = {
    "c8i.2xlarge": Decimal("0.30"),
    "c8i.8xlarge": Decimal("0.90"),
    "c7i.metal-24xl": Decimal("1.60"),
}


def decimal_price(raw):
    try:
        price = Decimal(raw)
        if price.is_finite() and price > 0:
            return price
    except (InvalidOperation, TypeError):
        pass
    raise SystemExit("Spot price must be a positive USD amount")


def instances(module):
    yield from (resource for resource in module.get("resources", ())
                if resource["type"] == "aws_instance")
    for child in module.get("child_modules", ()):
        yield from instances(child)


def verify(plan, kind, ceiling, *, shutdown_minutes, expected_subnet=None, expected_run=None,
           expected_client_group=None):
    candidates = list(instances(plan["planned_values"]["root_module"]))
    if len(candidates) != 1:
        raise SystemExit("Expected one runtime instance in the manual plan")
    values = candidates[0]["values"]
    if expected_client_group is not None:
        rules = [item["change"]["after"] for item in plan["resource_changes"]
                 if item["type"] == "aws_vpc_security_group_ingress_rule"]
        ssh_rules = [rule for rule in rules if rule.get("from_port") == 22]
        if (len(ssh_rules) != 1 or ssh_rules[0].get("to_port") != 22 or
                ssh_rules[0].get("referenced_security_group_id") != expected_client_group or
                ssh_rules[0].get("cidr_ipv4") or ssh_rules[0].get("cidr_ipv6")):
            raise SystemExit("Evidence SSH must be reachable only from the benchmark client security group")
    if expected_subnet is not None and values.get("subnet_id") != expected_subnet:
        raise SystemExit("Planned runtime is outside the benchmark subnet")
    if expected_run is not None and values.get("tags", {}).get("BenchmarkRun") != expected_run:
        raise SystemExit("Planned runtime has no matching benchmark tag")
    if values.get("associate_public_ip_address") is not True:
        raise SystemExit("Expected an ephemeral public IP for control-plane egress")
    market = values["instance_market_options"]
    if values["instance_type"] != kind or len(market) != 1 or market[0]["market_type"] != "spot":
        raise SystemExit("Planned instance type or market did not match")
    options, = market[0]["spot_options"]
    if (options["spot_instance_type"] != "one-time" or
            options["instance_interruption_behavior"] != "terminate" or
            decimal_price(options.get("max_price")) != ceiling):
        raise SystemExit("One-time Spot with termination and exact ceiling required")
    if values.get("instance_initiated_shutdown_behavior") != "terminate":
        raise SystemExit("Runtime shutdown must terminate the instance")
    try:
        cloud_init = gzip.decompress(base64.b64decode(values["user_data_base64"], validate=True))
    except (KeyError, TypeError, ValueError, OSError):
        raise SystemExit("Plan has no readable cloud-init deadline") from None
    separator = rb"""[\s,"'\[\]-]+"""
    shutdown = (rb"/usr/sbin/shutdown" + separator + rb"-h" + separator +
                rb"\+" + str(shutdown_minutes).encode() + rb"(?![0-9])")
    if not re.search(shutdown, cloud_init):
        raise SystemExit("Plan does not include the local shutdown from the approved dry timeline")
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("stage", "verify"))
    parser.add_argument("kind", choices=LIMITS)
    parser.add_argument("ceiling", type=decimal_price)
    parser.add_argument("path", type=Path,
                        help="compute.tf in the scratch deployment, or terraform show -json output")
    parser.add_argument("--client-group", help="Owned client security group from the network receipt")
    parser.add_argument("--minutes", type=int, required=True, metavar="MINUTES")
    args = parser.parse_args()
    if not 0 < args.minutes <= 120:
        parser.error("The approved runtime window must be within two hours")
    if args.ceiling > LIMITS[args.kind]:
        parser.error("price exceeds the runbook's per-host ceiling")
    if args.action == "verify":
        verify(json.loads(args.path.read_text()), args.kind, args.ceiling, shutdown_minutes=args.minutes)
        print(f"Verified {args.kind} with USD {args.ceiling}/hour Spot maximum and boot-time shutdown")
        return
    if not re.fullmatch(r"sg-[0-9a-f]+", args.client_group or ""):
        parser.error("staging requires the client security group from the network receipt")
    marker = '        spot_instance_type             = "one-time"\n'
    original = args.path.read_text()
    bootstrap = '    runcmd = [["/usr/local/sbin/paperplanes-bootstrap"]]'
    instance = "  user_data_base64 = local.cloud_init"
    address = "  associate_public_ip_address = false"
    if (any(original.count(line) != 1 for line in (marker, bootstrap, instance, address)) or
            "max_price" in original or "instance_initiated_shutdown_behavior" in original):
        raise SystemExit("Expected the released uncapped Spot and bootstrap configuration")
    addition = f'        max_price                      = "{args.ceiling:f}"\n'
    deadline = f'    runcmd = [["/usr/sbin/shutdown", "-h", "+{args.minutes}"], ["/usr/local/sbin/paperplanes-bootstrap"]]'
    shutdown = '  instance_initiated_shutdown_behavior = "terminate"\n'
    args.path.write_text(original.replace(marker, marker + addition)
                         .replace(bootstrap, deadline).replace(instance, shutdown + instance)
                         .replace(address, "  associate_public_ip_address = true"))
    network = args.path.with_name("network.tf")
    source = network.read_text()
    tag = "{ PaperplanesDeployment = local.name }"
    if source.count(tag) != 1:
        raise SystemExit("Expected the released network tags")
    source = source.replace(tag, "{ PaperplanesDeployment = local.name, BenchmarkRun = var.deployment.owner }")
    evidence_ssh = f"""
resource "aws_vpc_security_group_ingress_rule" "benchmark_evidence" {{
  security_group_id            = aws_security_group.host.id
  referenced_security_group_id = "{args.client_group}"
  ip_protocol                  = "tcp"
  from_port                    = 22
  to_port                      = 22
  tags                         = local.tags
}}
"""
    network.write_text(source + evidence_ssh)
    # Use the receipt's private IP on the one client. A hosted zone would remain billable
    # if the workstation stopped after the runtime's automatic termination.
    endpoint = args.path.with_name("endpoint.tf")
    source = endpoint.read_text()
    zone = '  count = !local.public && var.deployment.endpoint.private_zone_id == null ? 1 : 0'
    record = '  count   = local.public ? 0 : 1'
    if source.count(zone) != 1 or source.count(record) != 1:
        raise SystemExit("Expected the released private DNS resources")
    endpoint.write_text(source.replace(zone, "  count = 0").replace(record, "  count = 0"))
    outputs = args.path.with_name("outputs.tf")
    source = outputs.read_text()
    zone_id = "aws_route53_record.private[0].zone_id"
    if source.count(zone_id) != 1:
        raise SystemExit("Expected the released private zone output")
    outputs.write_text(source.replace(zone_id, "try(" + zone_id + ", null)"))

if __name__ == "__main__":
    main()
