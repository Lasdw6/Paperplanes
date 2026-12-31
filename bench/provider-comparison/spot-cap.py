#!/usr/bin/env python3
"""Pin a Spot maximum in a scratch copy of the manual deployment module."""

import argparse
from decimal import Decimal, InvalidOperation
import json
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


def verify(plan, kind, ceiling):
    candidates = list(instances(plan["planned_values"]["root_module"]))
    if len(candidates) != 1:
        raise SystemExit("Expected one runtime instance in the manual plan")
    values = candidates[0]["values"]
    market = values["instance_market_options"]
    if values["instance_type"] != kind or len(market) != 1 or market[0]["market_type"] != "spot":
        raise SystemExit("Planned instance type or market did not match")
    options, = market[0]["spot_options"]
    if (options["spot_instance_type"] != "one-time" or
            options["instance_interruption_behavior"] != "terminate" or
            decimal_price(options.get("max_price")) != ceiling):
        raise SystemExit("One-time Spot with termination and exact ceiling required")
    print(f"Verified {kind} with explicit Spot maximum USD {ceiling}/hour")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("stage", "verify"))
    parser.add_argument("kind", choices=LIMITS)
    parser.add_argument("ceiling", type=decimal_price)
    parser.add_argument("path", type=Path,
                        help="compute.tf in the scratch deployment, or terraform show -json output")
    args = parser.parse_args()
    if args.ceiling > LIMITS[args.kind]:
        parser.error("price exceeds the runbook's per-host ceiling")
    if args.action == "verify":
        verify(json.loads(args.path.read_text()), args.kind, args.ceiling)
        return
    marker = '        spot_instance_type             = "one-time"\n'
    original = args.path.read_text()
    if original.count(marker) != 1 or "max_price" in original:
        raise SystemExit("Expected one uncapped published Spot block")
    addition = f'        max_price                      = "{args.ceiling:f}"\n'
    args.path.write_text(original.replace(marker, marker + addition))


if __name__ == "__main__":
    main()
