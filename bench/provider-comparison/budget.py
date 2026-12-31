#!/usr/bin/env python3
"""Calculate the full-run launch ceiling before accepting any paid plan."""

from decimal import Decimal as D
import json

CAP = D("15")
RESERVE = D("3")
CLIENT_HOURS = D("7")
CLIENT_RATE = D("0.10")
GP3_GIB_MONTH = D("0.10")
GP3_IOPS_MONTH = D("0.006")
GP3_MIB_MONTH = D("0.05")
PUBLIC_IPV4_HOUR = D("0.005")
EGRESS_GB = D("5")
EGRESS_GB_USD = D("0.10")
REQUESTS_AND_LOGS = D("1")
STATE_AND_SHARED = D("0.50")
WATCHDOG_HOURS = D("0.10")
MATRIX = {
    "c8i.2xlarge": (D("0.30"), 89, 3000, 125),
    "c8i.8xlarge": (D("0.90"), 289, 3200, 267),
    "c7i.metal-24xl": (D("1.60"), 801, 9600, 800),
}


def host_bound(kind, runtime_hours):
    price, data_gib, iops, throughput = MATRIX[kind]
    disk = ((D(24 + data_gib) * GP3_GIB_MONTH
             + D(max(0, iops - 3000)) * GP3_IOPS_MONTH
             + D(max(0, throughput - 125)) * GP3_MIB_MONTH) / 730)
    hours = runtime_hours + WATCHDOG_HOURS
    return hours * (price + disk + PUBLIC_IPV4_HOUR)


def quote(windows, already_spent=D(0)):
    if (set(windows) != set(MATRIX) or
            any(not hours.is_finite() or not D(0) < hours <= D(2) for hours in windows.values())):
        raise ValueError("Each reviewed runtime window must be in the range (0, 2] hours")
    if not already_spent.is_finite() or already_spent < 0:
        raise ValueError("Already-spent allowance must be nonnegative")
    client = (CLIENT_HOURS + WATCHDOG_HOURS) * (CLIENT_RATE + PUBLIC_IPV4_HOUR + 24 * GP3_GIB_MONTH / 730)
    other = EGRESS_GB * EGRESS_GB_USD + REQUESTS_AND_LOGS + STATE_AND_SHARED
    # The guest shutdown is a two-hour backup even when the earlier AWS watchdog is healthy.
    host_cost = {kind: host_bound(kind, D(2)) for kind in windows}
    total = client + other + RESERVE + already_spent + sum(host_cost.values())
    metal = "c7i.metal-24xl"
    dropped = []
    if total > CAP:
        dropped.append(metal)
        total -= host_cost.pop(metal)
    if total > CAP:
        raise ValueError("The two required rows exceed USD 15 after dropping metal")
    return {
        "cap": CAP, "reserve": RESERVE, "total": total, "alreadySpent": already_spent,
        "network": {"nat": D(0), "elasticIps": D(0), "ephemeralIPv4Included": True, "egressGb": EGRESS_GB},
        "manager": D(0), "clientIncludingDiskAndAddress": client,
        "externalDataRequestsLogsState": other, "runtimeIncludingDiskAndAddress": host_cost,
        "dropped": dropped,
    }


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hours", nargs=3, type=D, required=True, metavar=("SMALL", "LARGE", "METAL"))
    parser.add_argument("--already-spent", type=D, default=D(0))
    args = parser.parse_args()
    try:
        print(json.dumps(quote(dict(zip(MATRIX, args.hours)), args.already_spent), default=str, indent=2))
    except ValueError as error:
        parser.error(str(error))
