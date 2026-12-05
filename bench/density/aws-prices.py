#!/usr/bin/env python3
"""Fetch Ohio public AWS rates with read-only calls. Prices are USD."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
import json
import subprocess
from urllib.request import urlopen

REGION = "us-east-2"
METAL = (
    "r7iz.metal-16xl", "m5n.metal", "m7i.metal-24xl", "m7i.metal-48xl",
    "c7i.metal-24xl", "c7i.metal-48xl", "m8i.metal-48xl", "m8i.metal-96xl",
    "c8i.metal-48xl", "c8i.metal-96xl", "m7a.metal-48xl",
)
ADVISOR = "https://spot-bid-advisor.s3.amazonaws.com/spot-advisor-data.json"
YEAR = 365 * 86400


def aws(profile, service, operation, *args, region=REGION):
    return json.loads(subprocess.check_output([
        "aws", service, operation, *args, "--profile", profile,
        "--region", region, "--output", "json", "--no-cli-pager",
    ]))


def products(profile, **filters):
    result = aws(profile, "pricing", "get-products", "--service-code", "AmazonEC2",
                 "--filters", *(f"Type=TERM_MATCH,Field={k},Value={v}"
                                for k, v in filters.items()), region="us-east-1")
    return [json.loads(item) for item in result["PriceList"]]


def price(items, unit):
    rates = {(float(d["pricePerUnit"]["USD"]), item["product"]["sku"])
             for item in items for term in item["terms"]["OnDemand"].values()
             for d in term["priceDimensions"].values() if d["unit"] == unit}
    if not rates:
        return None, None
    if len(rates) != 1:
        raise ValueError(f"Ambiguous rates for {unit}: {rates}")
    return rates.pop()


def on_demand(profile, instance):
    return price(products(profile, regionCode=REGION, instanceType=instance,
                          operatingSystem="Linux", tenancy="Shared", capacitystatus="Used",
                          preInstalledSw="NA", operation="RunInstances"), "Hrs")


def savings_plans(profile):
    results = aws(profile, "savingsplans", "describe-savings-plans-offerings",
                  "--plan-types", "Compute", "--payment-options", "No Upfront")
    return {row["durationSeconds"] // YEAR: row["offeringId"]
            for row in results["searchResults"] if row["currency"] == "USD"}


def savings_rates(profile, plans, instance):
    # Each exact usage type + operation currently fits in the first result page.
    # Follow a continuation if a term is missing before marking it unavailable.
    rates = {}
    continuation = []
    while True:
        result = aws(profile, "savingsplans", "describe-savings-plans-offering-rates",
                     "--savings-plan-offering-ids", *plans.values(), "--products", "EC2",
                     "--usage-types", f"USE2-BoxUsage:{instance}", "--operations",
                     "RunInstances", *continuation)
        for row in result["searchResults"]:
            properties = {p["name"]: p["value"] for p in row["properties"]}
            if (properties.get("tenancy") == "shared" and row["unit"] == "Hrs"
                    and properties.get("productDescription") == "Linux/UNIX"):
                rates[row["savingsPlanOffering"]["durationSeconds"] // YEAR] = float(row["rate"])
        token = result.get("nextToken")
        if len(rates) == len(plans) or not token:
            return rates.get(1), rates.get(3)
        continuation = ["--next-token", token]


def spot_stats(rows, start, end, instance):
    # Price changes are irregular. Weight by time within each AZ, and combine
    # the equal-length AZ histories. The API includes the last pre-start rate.
    zones = {}
    for row in rows:
        if row["InstanceType"] == instance:
            stamp = datetime.fromisoformat(row["Timestamp"].replace("Z", "+00:00"))
            zones.setdefault(row["AvailabilityZone"], []).append((stamp, float(row["SpotPrice"])))
    intervals = []
    coverage = {}
    for zone, changes in sorted(zones.items()):
        changes = sorted(set(changes))
        for i, (stamp, rate) in enumerate(changes):
            next_stamp = changes[i + 1][0] if i + 1 < len(changes) else end
            seconds = (min(end, next_stamp) - max(start, stamp)).total_seconds()
            if seconds > 0:
                intervals.append((rate, seconds))
                coverage[zone] = coverage.get(zone, 0) + seconds / 3600
    if not intervals:
        return {"spot_median": None, "spot_max": None, "spot_zone_hours": coverage}
    half = sum(seconds for _, seconds in intervals) / 2
    running = 0
    for rate, seconds in sorted(intervals):
        running += seconds
        if running >= half:
            return {"spot_median": rate, "spot_max": max(r for r, _ in intervals),
                    "spot_zone_hours": {k: round(v, 2) for k, v in coverage.items()}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", default="baselayer")
    parser.add_argument("--instance-type", action="append", help="metal type to price instead of the default set")
    args = parser.parse_args()
    profile = args.profile
    metal = tuple(dict.fromkeys(args.instance_type or METAL))
    end = datetime.now(timezone.utc).replace(microsecond=0)
    start = end - timedelta(days=30)
    plans = savings_plans(profile)
    if plans.keys() != {1, 3}:
        raise ValueError(f"Expected 1- and 3-year offerings, got {sorted(plans)}")

    def instance_rates(instance):
        od, sku = on_demand(profile, instance)
        one, three = savings_rates(profile, plans, instance) if od is not None else (None, None)
        return {"on_demand": od, "sku": sku, "compute_sp_1y": one, "compute_sp_3y": three}

    with ThreadPoolExecutor(max_workers=8) as pool:
        instances = {name: pool.submit(instance_rates, name) for name in (*metal, "t3.medium")}
        spot = pool.submit(aws, profile, "ec2", "describe-spot-price-history",
                           "--instance-types", *metal, "--product-descriptions", "Linux/UNIX",
                           "--start-time", start.isoformat(), "--end-time", end.isoformat())
        volumes = pool.submit(products, profile, regionCode=REGION, volumeApiName="gp3",
                              ebsAzConfiguration="single-az")
        with urlopen(ADVISOR, timeout=30) as response:
            advisor = json.load(response)
        prices = {name: task.result() for name, task in instances.items()}
        rows = spot.result()["SpotPriceHistory"]
        gp3 = volumes.result()

    ranges = {row["index"]: row["label"] for row in advisor["ranges"]}
    linux = advisor["spot_advisor"][REGION]["Linux"]
    for name in metal:
        prices[name].update(spot_stats(rows, start, end, name))
        prices[name]["spot_advisor"] = ranges[linux[name]["r"]] if name in linux else None

    gp3_rates = {}
    for field, unit, scale in [("gib_month", "GB-Mo", 1), ("iops_month", "IOPS-Mo", 1),
                               ("mibps_month", "GiBps-mo", 1024)]:
        rate, sku = price(gp3, unit)
        gp3_rates[field] = {"usd": rate / scale, "sku": sku}
    print(json.dumps({
        "date": end.date().isoformat(), "region": REGION,
        "spot_start": start.isoformat(), "spot_end": end.isoformat(),
        "compute_sp_no_upfront_offerings": plans, "instances": prices, "gp3": gp3_rates,
    }, indent=2))


if __name__ == "__main__":
    main()
