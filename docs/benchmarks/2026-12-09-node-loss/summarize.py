#!/usr/bin/env python3
"""Summarize completed measured cohorts. Preflight and incomplete trials stay in raw evidence."""

import argparse
from datetime import datetime
import gzip
import json
import math
from pathlib import Path
from statistics import median


KINDS = {"1g": "1 GiB random file", "dev": "Developer checkout and Cargo target",
         "10g": "10 GiB random file"}
MIB = 1024 ** 2


def result_files(raw):
    for path in sorted(raw.iterdir()):
        name = path.name.removesuffix(".gz").removesuffix(".json")
        if not path.name.endswith((".json", ".json.gz")) or name.split("-")[0] not in KINDS:
            continue
        if path.suffix == ".gz":
            with gzip.open(path, "rt", encoding="utf-8") as file:
                yield name, json.load(file)
        else:
            yield name, json.loads(path.read_text(encoding="utf-8"))


def quantified(values, places=2):
    if not values:
        return "—"
    if len(values) == 1:
        return f"{values[0]:.{places}f} (n=1)"
    return (f"{median(values):.{places}f} "
            f"({min(values):.{places}f}–{max(values):.{places}f}, n={len(values)})")


def neighbours(records, window, lane):
    samples = []
    errors = 0
    for record in records:
        interval = record["baseline"] if window == "baseline" else record[window]["neighbours"]
        stats = interval[lane]
        errors += stats["errors"]
        samples.extend(item["latency_ms"] for item in stats["raw"] if "latency_ms" in item
                       and item["start_ms"] + item["latency_ms"] <= interval["duration_ms"])
    if not samples:
        return "—"
    samples.sort()
    p50 = samples[math.ceil(len(samples) * 0.50) - 1]
    p99 = samples[math.ceil(len(samples) * 0.99) - 1]
    error_unit = "error" if errors == 1 else "errors"
    return f"{p50:.2f} / {p99:.2f} (n={len(samples):,}, {errors} {error_unit})"


def manifest_publication_ms(record):
    return datetime.fromisoformat(record["snapshot"]["manifest_last_modified"]).timestamp() * 1000


def lost_after_manifest(record):
    publication = manifest_publication_ms(record)
    missing = record["writes"][record["restored_marker_sequence"]:]
    return sum(9 for write in missing if write["ack_unix_ms"] > publication)


def render(records):
    blocks = [
        "## Backup time and throughput",
        "",
        "Cells give the median and observed range over completed trials. Full exports use a new S3 prefix for each cap and trial.",
        "",
        "| Payload | Cap (MiB/s) | Export | Time (s) | Uploaded (MiB) | Upload rate (MiB/s) | Request cost (USD) | Added storage (USD/month) |",
        "| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    manual = {}
    recovery = {}
    for kind, label in KINDS.items():
        kind_records = [rec for _, rec in records if rec.get("kind") == kind]
        for cap, phase in ((16, "full"), (16, "incremental"), (31, "full")):
            group = [rec for rec in kind_records if rec.get("configured_cap_mib_s") == cap and phase in rec]
            manual[kind, cap, phase] = group
            snapshots = [rec[phase]["snapshot"] for rec in group]
            columns = [
                quantified([snap["observed_ms"] / 1000 for snap in snapshots]),
                quantified([snap["uploaded_bytes"] / MIB for snap in snapshots]),
                quantified([snap["uploaded_mib_s"] for snap in snapshots]),
                quantified([snap["estimated_s3_request_usd"] for snap in snapshots], 6),
                quantified([snap["estimated_s3_storage_usd_per_month"] for snap in snapshots], 6),
            ]
            blocks.append("| " + " | ".join([label, str(cap), phase, *columns]) + " |")
        for mode in ("scheduled", "on-stop"):
            recovery[kind, mode] = [rec for rec in kind_records if rec.get("mode") == mode
                                    and rec.get("payload_integrity_verified")
                                    and rec.get("source_state_verified") in ("stopped", "shutting-down", "terminated")]

    blocks += [
        "",
        "## Impact on co-located sandboxes",
        "",
        "Each latency cell gives pooled nearest-rank p50 and p99 in milliseconds. Baseline lanes ran with the same source, profile, and runner path as the full-export lanes.",
        "",
        "| Payload | Cap (MiB/s) | Create baseline | Create during full export | Exec baseline | Exec during full export |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for kind, label in KINDS.items():
        for cap in (16, 31):
            group = manual[kind, cap, "full"]
            columns = [neighbours(group, window, lane) for lane in ("create", "exec") for window in ("baseline", "full")]
            blocks.append("| " + " | ".join([label, str(cap), *columns]) + " |")

    blocks += [
        "",
        "## Recovery after abrupt EC2 stop",
        "",
        "The write span runs from the last restored acknowledgement to the final source acknowledgement. RTO from the fault request ends at HTTP 201 for running or at the first successful guest exec. The probe-to-exec column begins at the first failed source API probe.",
        "",
        "| Payload | Policy | Bytes lost | Bytes lost with ack after S3 publication | Lost write span (s) | Recovered write age at fault (s) | Request to running (s) | Request to exec (s) | Probe to exec (s) | Restore API alone (s) |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for kind, label in KINDS.items():
        for mode in ("scheduled", "on-stop"):
            group = recovery[kind, mode]
            columns = [
                quantified([item["lost_acknowledged_marker_bytes"] for item in group], 0),
                quantified([lost_after_manifest(item) for item in group], 0),
                quantified([item["lost_acknowledged_marker_span_ms"] / 1000 for item in group]),
                quantified([item["restored_marker_age_at_fault_ms"] / 1000 for item in group]),
                quantified([item["rto_fault_request_to_running_ms"] / 1000 for item in group]),
                quantified([item["rto_fault_request_to_exec_ms"] / 1000 for item in group]),
                quantified([item["rto_first_failed_probe_to_exec_ms"] / 1000 for item in group]),
                quantified([item["restore_api_ms"] / 1000 for item in group]),
            ]
            blocks.append("| " + " | ".join([label, mode, *columns]) + " |")
    blocks += [
        "",
        "| On-stop payload | Delete request to manifest publication (s) | Delete acknowledgement to publication (s) |",
        "| --- | ---: | ---: |",
    ]
    for kind, label in KINDS.items():
        group = recovery[kind, "on-stop"]
        columns = [
            quantified([(manifest_publication_ms(item) - item[field]) / 1000 for item in group])
            for field in ("delete_requested_unix_ms", "delete_ack_unix_ms")
        ]
        blocks.append("| " + " | ".join([label, *columns]) + " |")
    return "\n".join(blocks) + "\n"


def render_boot(raw):
    lines = [
        "",
        "## EC2 launch outside the recovery path",
        "",
        "| Host group | Request to SSH (s) | Request to fixture readiness (s) |",
        "| --- | ---: | ---: |",
    ]
    first_launches = raw / "fresh-ec2-launch.json"
    if first_launches.exists():
        data = json.loads(first_launches.read_text(encoding="utf-8"))
        for name, label in (("source", "Initial source"), ("replacement", "On-Demand replacement")):
            host = data[name]
            lines.append(f"| {label} | {host['request_to_ssh_service_seconds']:.2f} | "
                         f"{host['request_to_fixture_ready_seconds']:.2f} |")
    successors = [json.loads(path.read_text(encoding="utf-8")) for path in raw.glob("*-ec2-boot.json")]
    for market in ("on-demand", "spot"):
        records = [item for item in successors if item.get("purchase_option") == market]
        ssh = quantified([item["ssh_ready_ms"] / 1000 for item in records])
        api = quantified([item["api_ready_ms"] / 1000 for item in records])
        lines.append(f"| Successor source allocation ({market}) | {ssh} | {api} |")
    lines += ["", "The initial rows time guest journal events and include commissioning. "
              "Successor rows time the controller's SSH and runtime API probes from the first allocation attempt, "
              "including any retries for capacity."]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("raw", type=Path)
    args = parser.parse_args()
    print(render(list(result_files(args.raw))) + render_boot(args.raw), end="")


if __name__ == "__main__":
    main()
