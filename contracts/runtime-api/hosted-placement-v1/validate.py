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
for accept, expected in ((boot, True), (True, False), (False, False), ("yes", False)):
    validate("SupersedeClaims", {
        **claims, "target": predecessor, "order": {"successor": target, "accept_disk_gap": accept},
    }, expected)
validate("Acknowledged", {"target": target, "boot_id": boot})
retired = {"target": predecessor, "boot_id": boot}
for final in (
    {"state": "known", "snapshot_id": snapshot, "generation": 1},
    {"state": "none"},
    *({"state": "unknown", "reason": reason} for reason in (
        "upload_pending", "deadline", "storage_unavailable", "backups_disabled", f"unreadable_snapshot:{snapshot}",
    )),
):
    validate("Superseded", {**retired, "final_snapshot": final})
validate("Superseded", retired, expected=False)
known = {"state": "known", "snapshot_id": snapshot, "generation": 1}
captured = "2027-01-02T07:00:00Z"
for disk, expected in (
    ({"covered": True}, True),
    *(({"covered": False, "reason": reason}, True) for reason in (
        "crashed", "backup_failed", "not_backed_up", "unknown",
    )),
    ({"covered": False, "reason": "crashed", "captured_at": captured}, True),
    ({"covered": False}, False),
    ({"covered": False, "reason": "in_progress"}, False),
    ({"covered": True, "reason": "crashed"}, False),
    ({"covered": False, "reason": "crashed", "captured_at": "yesterday"}, False),
):
    validate("Superseded", {**retired, "final_snapshot": {**known, "disk": disk}}, expected)
for invalid in (
    None,
    {"state": "known"},
    {"state": "known", "snapshot_id": snapshot},
    {"state": "known", "snapshot_id": snapshot, "generation": 0},
    {"state": "none", "snapshot_id": snapshot},
    {"state": "unknown"},
    {"state": "unknown", "reason": "storage_unavailable", "snapshot_id": snapshot},
    {"state": "unknown", "reason": "unreadable_snapshot:note.txt"},
):
    validate("Superseded", {**retired, "final_snapshot": invalid}, expected=False)
for invalid in (
    {k: v for k, v in proof.items() if k != "snapshot_release"},
    {**proof, "superseded": []},
    {**proof, "snapshot_release": {"target": origin, "fence": {"kind": "local_retained_disk"}}},
):
    validate("SnapshotFallback", invalid, expected=False)
bad = copy.deepcopy(proof)
bad["superseded"][0]["started_from"] = snapshot
validate("SnapshotFallback", bad, expected=False)
hosted = json.loads(
    (Path(__file__).resolve().parent.parent / "hosted-v1" / "schema.json").read_text(encoding="utf-8")
)
create_outcome = Draft202012Validator(
    {**hosted, "$ref": "#/$defs/CreateOutcome"},
    format_checker=FormatChecker(),
)
failure = {
    "state": "failed",
    "attempt": {"account_id": "account", "host_id": "destination",
                "attempt_key": "place", "operation_id": "place"},
    "released_at": "2026-12-28T16:00:00Z",
}
for reason, message in (
    ("order_withdrawn", "The order was withdrawn."),
    ("image_unusable", "The server cannot use this sandbox image."),
    (f"newer_snapshot:{snapshot}", "A newer backup is available."),
    (f"unreadable_snapshot:{snapshot}", "The selected backup could not be read."),
    ("restore_disk_size_mismatch", "The backup does not fit the requested disk."),
):
    create_outcome.validate({**failure, "reason": reason, "message": message})
for malformed in ("newer_snapshot:", "unreadable_snapshot:not-a-uuid"):
    assert not create_outcome.is_valid({**failure, "reason": malformed, "message": "Backup error."})
hosted_error = Draft202012Validator(
    {**hosted, "$ref": "#/$defs/HostedError"},
    format_checker=FormatChecker(),
)
bare = {"code": "sandbox_not_backed_up", "message": "The last changes are not backed up."}
gap = {**bare, "disk_state": boot}
for error, expected in (
    *(({**gap, "reason": reason}, True) for reason in (
        "in_progress", "crashed", "backup_failed", "not_backed_up", "unknown",
    )),
    ({**gap, "reason": "crashed", "captured_at": captured}, True),
    (gap, False),
    ({**bare, "reason": "unknown"}, True),
    ({**bare, "reason": "crashed"}, False),
    ({**bare, "reason": "crashed", "disk_state": "stopped"}, False),
    ({"code": "sandbox_awake", "message": "Awake.", "disk_state": boot}, False),
    ({**gap, "reason": "busy"}, False),
    ({"code": "sandbox_in_use", "message": "In use.", "reason": "busy"}, True),
    ({"code": "sandbox_in_use", "message": "In use.", "reason": "crashed"}, False),
    ({"code": "sandbox_awake", "message": "Awake.", "captured_at": captured}, False),
):
    assert hosted_error.is_valid(error) == expected, error
print("Hosted placement contract validated.")
