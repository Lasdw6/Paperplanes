"""Return the Route 53 zone attributes Terraform needs for a runtime endpoint."""
import json
import subprocess
import sys


def lookup(query):
    zone_id, region = query["zone_id"], query["region"]
    result = subprocess.check_output([
        "aws", "--no-cli-pager", "--output", "json", "--region", region,
        *(("--profile", query["profile"]) if query.get("profile") else ()),
        "route53", "get-hosted-zone", "--id", zone_id,
    ], encoding="utf-8")
    zone = json.loads(result)
    if zone["HostedZone"]["Id"].removeprefix("/hostedzone/") != zone_id:
        raise ValueError("Route 53 returned a different hosted zone ID.")
    associated = "vpc_id" in query and any(
        vpc["VPCId"] == query["vpc_id"] and vpc["VPCRegion"] == region
        for vpc in zone.get("VPCs", [])
    )
    return {
        "name": zone["HostedZone"]["Name"].rstrip("."),
        "private": str(zone["HostedZone"]["Config"]["PrivateZone"]).lower(),
        "associated": str(associated).lower(),
    }


if __name__ == "__main__":
    try:
        print(json.dumps(lookup(json.load(sys.stdin))))
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f"Could not verify the supplied Route 53 zone: {exc}")
