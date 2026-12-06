#!/usr/bin/env python3
"""Calculate customer cost at a measured density knee."""
import argparse
import json
import math
from pathlib import Path

HERE = Path(__file__).resolve().parent
HOURS = 730
VCPU = {"idle": 2, "small": 2, "large": 8}
# USD before VAT. See cost.md for the dated public price sources.
HETZNER = {
    "AX102-1": (302.10, 149.00),
    "AX162-1": (722.10, 359.00),
    "EX63-1": (172.10, 84.00),
    "EX44-1-LTD": (72.10, 0.00),
}
EGRESS_PER_GB = 0.09
NAT_PER_GB = 0.045
NAT_PER_HOUR = 0.045


def gp3_hourly(rates):
    return (640 * rates["gib_month"]["usd"] + (6000 - 3000) * rates["iops_month"]["usd"]
            + (500 - 125) * rates["mibps_month"]["usd"]) / HOURS


def aws_modes(rates):
    od, one, three = (rates[k] for k in ("on_demand", "compute_sp_1y", "compute_sp_3y"))
    return {
        "On-demand": od,
        "1y Compute SP": one,
        "3y Compute SP": three,
        "Spot median": rates["spot_median"],
        "Spot max": rates["spot_max"],
        "70% 1y SP / 30% OD": None if one is None or od is None else 0.7 * one + 0.3 * od,
        "70% 3y SP / 30% OD": None if three is None or od is None else 0.7 * three + 0.3 * od,
    }


def knee_for(report, ratio, allow_lower_bound):
    knee = report.get("knee")
    if not knee or report.get("error") or report.get("cleanup_error"):
        raise ValueError("Incomplete density report cannot supply a knee")
    if ratio:
        row = next(item for item in report["overcommit"] if item["cap"] == ratio)
        if row["status"] not in {"tested and passed", "tested and degraded", "above first degradation"}:
            raise ValueError(f"No verified result for the {ratio}:1 cap")
        return row["last_pass"]
    if not knee["first_fail"] and not allow_lower_bound:
        raise ValueError("Unbracketed knee. Pass --allow-lower-bound to price the highest tested count")
    return knee["last_pass"]


def money(value):
    return "—" if value is None else f"{value:.5f}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("instance", help="AWS instance type or Hetzner server model")
    parser.add_argument("report", type=Path, nargs="*", help="JSON files produced on this instance")
    parser.add_argument("--aws-prices", type=Path, default=HERE / "aws-us-east-2.json")
    parser.add_argument("--instance-store", action="store_true", help="sandbox storage is included in the EC2 host rate")
    parser.add_argument("--ratio", type=int, choices=(1, 2, 4, 8), help="use the corresponding vCPU cap in the report")
    parser.add_argument("--allow-lower-bound", action="store_true")
    parser.add_argument("--runner-hour", type=float, help="runner/API and its storage, USD/h before sharing")
    parser.add_argument("--runner-hosts", type=int, default=1, help="hosts sharing the runner/API")
    parser.add_argument("--egress-gb", type=float, default=0, help="billable internet GB per used VM-hour")
    parser.add_argument("--egress-rate", type=float, help="marginal USD/GB override")
    parser.add_argument("--nat-gb", type=float, default=0, help="NAT-processed GB per used VM-hour")
    parser.add_argument("--nat-hosts", type=int, help="AWS hosts sharing a provisioned same-AZ NAT gateway")
    parser.add_argument("--setup-months", type=float, help="amortize Hetzner setup over this term")
    args = parser.parse_args()

    if args.runner_hosts < 1 or (args.nat_hosts is not None and args.nat_hosts < 1):
        parser.error("sharing counts must be positive")
    for value in (args.runner_hour, args.egress_gb, args.egress_rate, args.nat_gb, args.setup_months):
        if value is not None and (not math.isfinite(value) or value < 0):
            parser.error("costs and usage must be finite and nonnegative")
    if args.setup_months == 0:
        parser.error("--setup-months must be positive")
    if args.nat_gb and not args.nat_hosts:
        parser.error("NAT processing requires a provisioned gateway; provide --nat-hosts")

    aws = json.loads(args.aws_prices.read_text(encoding="utf-8"))
    dedicated = args.instance in HETZNER
    if dedicated:
        if args.instance_store:
            parser.error("--instance-store applies to Amazon EC2")
        if args.nat_hosts:
            parser.error("the AWS NAT gateway rates apply to AWS hosts")
        monthly, setup = HETZNER[args.instance]
        setup_per_month = setup / args.setup_months if args.setup_months else 0
        prices = {"Monthly dedicated": (monthly + setup_per_month) / HOURS}
    else:
        if args.instance not in aws["instances"] or "spot_median" not in aws["instances"][args.instance]:
            parser.error("unknown metal instance type")
        if args.setup_months:
            parser.error("--setup-months applies to Hetzner")
        prices = aws_modes(aws["instances"][args.instance])
    runner = args.runner_hour if args.runner_hour is not None else aws["instances"]["t3.medium"]["on_demand"]
    extras = (0 if dedicated or args.instance_store else gp3_hourly(aws["gp3"])) + runner / args.runner_hosts
    if args.nat_hosts:
        extras += NAT_PER_HOUR / args.nat_hosts
    egress = args.egress_rate if args.egress_rate is not None else (0 if dedicated else EGRESS_PER_GB)
    variable = args.egress_gb * egress + args.nat_gb * NAT_PER_GB

    knees = dict.fromkeys(VCPU)
    lower_bounds = set()
    try:
        for path in args.report:
            report = json.loads(path.read_text(encoding="utf-8"))
            tier = report["tier"]
            if tier not in knees or knees[tier] is not None:
                parser.error(f"unknown or duplicate tier: {tier}")
            knees[tier] = knee_for(report, args.ratio, args.allow_lower_bound)
            if not knees[tier]:
                parser.error(f"no passing VM for {tier}")
            if not args.ratio and not report["knee"]["first_fail"]:
                lower_bounds.add(tier)
    except (KeyError, ValueError) as error:
        parser.error(str(error))

    print(f"USD, {args.instance}. AWS price snapshot {aws['date']} ({aws['region']}).")
    if dedicated:
        print("Hetzner list rates checked 2026-12-03. See cost.md for sources and assumptions.")
    print(f"Fixed overhead {money(extras)} USD/host-hour; traffic {money(variable)} USD/used VM-hour.")
    print("\n| Tier | N | Purchase | Host $/h | VM-h at 100% | vCPU-h at 100% | Used VM-h 30% | Used VM-h 60% | Used VM-h 90% |")
    print("| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for tier, knee in knees.items():
        n = ("≥" if tier in lower_bounds else "") + str(knee) if knee else "pending"
        for name, price in prices.items():
            full, vcpu, *sensitivity = [None] * 5
            if price is not None and knee:
                fixed_vm = (price + extras) / knee
                full = fixed_vm + variable
                vcpu = full / VCPU[tier]
                sensitivity = [fixed_vm / fraction + variable for fraction in (0.3, 0.6, 0.9)]
            values = " | ".join(money(value) for value in [price, full, vcpu, *sensitivity])
            print(f"| {tier} | {n} | {name} | {values} |")


if __name__ == "__main__":
    main()
