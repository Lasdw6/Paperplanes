"""Validate signed placement claims and retirement responses."""
import copy
import json
from pathlib import Path

from jsonschema import Draft202012Validator, FormatChecker


SCHEMA = json.loads(Path(__file__).with_name("schema.json").read_text(encoding="utf-8"))
Draft202012Validator.check_schema(SCHEMA)


def validate(name, value, expected=True):
    validator = Draft202012Validator(
        {**SCHEMA, "$ref": f"#/$defs/{name}"},
        format_checker=FormatChecker(),
    )
    errors = list(validator.iter_errors(value))
    assert (not errors) == expected, (name, value, errors)


sandbox = "00000000-0000-4000-8000-000000000001"
snapshot = "00000000-0000-4000-8000-000000000002"
boot = "00000000-0000-4000-8000-000000000003"
base = {"account_id": "account", "sandbox_id": sandbox}
origin = {**base, "host_id": "original", "generation": 1}
predecessor = {**base, "host_id": "previous", "generation": 2}
target = {**base, "host_id": "destination", "generation": 3}
fence = {"kind": "runtime_released", "evidence_id": "receipt"}
proof = {
    "latest_confirmed_snapshot_id": snapshot,
    "snapshot_release": {"target": origin, "fence": fence},
    "superseded": [
        {"target": predecessor, "started_from": {"kind": "retained_disk"}, "fence": fence}
    ],
}
claims = {
    "iss": "https://console.example",
    "aud": "paperplanes-runtime-placement",
    "iat": 1000,
    "exp": 1300,
    "target": target,
    "boot_id": boot,
    "order": {
        "operation_id": "place",
        "profile_id": "agent",
        "profile_revision": "rev-1",
        "source": {"kind": "snapshot", "snapshot_id": snapshot, "generation": 1},
        "predecessor": predecessor,
        "fence": fence,
        "fallback": proof,
        "revision_floor": 4,
        "lease_expires_at": "2026-12-28T16:00:00Z",
        "lease_maximum_at": "2026-12-28T16:05:00Z",
        "metadata": {},
    },
}
validate("PlaceClaims", claims)
validate("ConfirmClaims", {**claims, "order": {}})
validate("SupersedeClaims", {**claims, "target": predecessor, "order": {"successor": target}})
validate("Acknowledged", {"target": target, "boot_id": boot})
for final in (snapshot, None):
    validate("Superseded", {"target": predecessor, "boot_id": boot, "final_snapshot_id": final})
validate("Superseded", {"target": predecessor, "boot_id": boot}, expected=False)
for invalid in (
    {k: v for k, v in proof.items() if k != "snapshot_release"},
    {**proof, "superseded": []},
    {**proof, "snapshot_release": {"target": origin, "fence": {"kind": "local_retained_disk"}}},
):
    validate("SnapshotFallback", invalid, expected=False)
bad = copy.deepcopy(proof)
bad["superseded"][0]["started_from"] = snapshot
validate("SnapshotFallback", bad, expected=False)
print("Hosted placement contract validated.")
