#!/usr/bin/env python3
"""Compare completed bare-metal samples with the December 9 AWS benchmark."""

import argparse
from pathlib import Path
import sys


BASELINE = Path(__file__).resolve().parent.parent / "2026-12-09-node-loss"
sys.path.insert(0, str(BASELINE))
from summarize import KINDS, MIB, lost_after_manifest, neighbours, quantified, result_files


def completed(records, kind):
    manual = [record for _, record in records if record.get("kind") == kind
              and record.get("configured_cap_mib_s") == 16 and "full" in record]
    recovery = [record for _, record in records if record.get("kind") == kind
                and record.get("mode") == "scheduled" and record.get("payload_integrity_verified")
                and record.get("source_state_verified") in ("terminated", "shutting-down")]
    return manual, recovery


def row(*cells):
    return "| " + " | ".join(cells) + " |"


def export_summary(records, phase):
    snapshots = [record[phase]["snapshot"] for record in records if phase in record]
    return (quantified([snap["observed_ms"] / 1000 for snap in snapshots]),
            quantified([snap["uploaded_bytes"] / MIB for snap in snapshots]))


def recovery_summary(records, field, scale, places):
    return quantified([field(record) / scale for record in records], places)


def request_through_exec(record):
    return (record["restore_api_ms"] + record["rto_fault_request_to_exec_ms"]
            - record["rto_fault_request_to_running_ms"])


def render(before, after):
    groups = {kind: (completed(before, kind), completed(after, kind)) for kind in ("dev", "10g")}
    lines = [
        "## Export at 16 MiB/s",
        "",
        "Cells give the median and observed range in seconds or MiB. A dash indicates missing data.",
        "",
        "| Payload | Export | Dec 9 time (s) | Dec 12 time (s) | Dec 9 upload (MiB) | Dec 12 upload (MiB) |",
        "| --- | --- | ---: | ---: | ---: | ---: |",
    ]
    for kind, ((old, _), (new, _)) in groups.items():
        for phase, label in (("full", "Full"), ("incremental", "After 1 MiB write"),
                             ("churn", "After 5% overwrite")):
            old_time, old_mib = export_summary(old, phase)
            new_time, new_mib = export_summary(new, phase)
            lines.append(row(KINDS[kind], label, old_time, new_time, old_mib, new_mib))

    lines.extend([
        "",
        "## Scheduled recovery after source termination",
        "",
        "RPO is the age of the last recovered acknowledged write at the fault request. RTO runs",
        "from the fault request to the first guest exec. Both include the controller path.",
        "",
        "| Payload | Measurement | Dec 9 | Dec 12 |",
        "| --- | --- | ---: | ---: |",
    ])
    recovery_fields = (
        ("RPO (s)", lambda rec: rec["restored_marker_age_at_fault_ms"], 1000, 2),
        ("Acknowledged bytes lost", lambda rec: rec["lost_acknowledged_marker_bytes"], 1, 0),
        ("Bytes lost with ack after manifest publication", lost_after_manifest, 1, 0),
        ("RTO to first guest exec (s)", lambda rec: rec["rto_fault_request_to_exec_ms"], 1000, 2),
        ("Restore request to first guest exec (s)", request_through_exec, 1000, 2),
    )
    for kind, ((_, old), (_, new)) in groups.items():
        for label, field, scale, places in recovery_fields:
            lines.append(row(KINDS[kind], label, recovery_summary(old, field, scale, places),
                             recovery_summary(new, field, scale, places)))

    lines.extend([
        "",
        "## Co-located create and exec latency",
        "",
        "The cells show pooled nearest-rank p50 and p99 in milliseconds, the successful sample count,",
        "and errors. Successes completed inside the measured window. Recovery uses the replacement's",
        "tunnel and neighbors. Export uses the source's tunnel and neighbors.",
        "",
        "| Payload | Window | Dec 9 create | Dec 12 create | Dec 9 exec | Dec 12 exec |",
        "| --- | --- | ---: | ---: | ---: | ---: |",
    ])
    for kind, ((old, _), (new, recovery)) in groups.items():
        restore = [{"baseline": record["restore_baseline"], "restore": {"neighbours": record["restore_neighbours"]}}
                   for record in recovery]
        for window, label, previous, current in (
            ("baseline", "Source idle", old, new),
            ("full", "Full export", old, new),
            ("incremental", "Export after 1 MiB write", [rec for rec in old if "incremental" in rec],
             [rec for rec in new if "incremental" in rec]),
            ("churn", "Export after 5% overwrite", [], [rec for rec in new if "churn" in rec]),
            ("baseline", "Replacement idle", [], restore),
            ("restore", "Restore through first exec", [], restore),
        ):
            lines.append(row(KINDS[kind], label, *(neighbours(records, window, lane)
                             for lane in ("create", "exec") for records in (previous, current))))
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("raw", type=Path)
    args = parser.parse_args()
    print(render(list(result_files(BASELINE / "raw")), list(result_files(args.raw))), end="")


if __name__ == "__main__":
    main()
