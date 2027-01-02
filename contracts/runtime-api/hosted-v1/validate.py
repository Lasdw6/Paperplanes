"""Validate hosted v1 wire examples and lifecycle invariants."""
import json
from datetime import datetime, timedelta
from pathlib import Path
from urllib.parse import urljoin

from jsonschema import Draft202012Validator, FormatChecker
from referencing import Registry, Resource


ROOT = Path(__file__).resolve().parent
schema = json.loads((ROOT / "schema.json").read_text(encoding="utf-8"))
power_path = "hosted-power-v1/power.schema.json"
power_schema = json.loads((ROOT.parent / power_path).read_text(encoding="utf-8"))
fixture = json.loads((ROOT / "conformance.json").read_text(encoding="utf-8"))
Draft202012Validator.check_schema(schema)
registry = Registry().with_resource(schema["$id"], Resource.from_contents(schema))
registry = registry.with_resource(urljoin(schema["$id"], power_path), Resource.from_contents(power_schema))


def validator(name):
    return Draft202012Validator(
        {"$ref": f"{schema['$id']}#/$defs/{name}"},
        registry=registry,
        format_checker=FormatChecker(),
    )


cases = fixture["cases"]
for case, steps in cases.items():
    for index, step in enumerate(steps):
        for example in (step["request"], step["response"]):
            if example is not None:
                errors = list(validator(example["schema"]).iter_errors(example["value"]))
                assert not errors, (case, index, errors)
for example in fixture["samples"]:
    validator(example["schema"]).validate(example["value"])
for example in fixture["invalid"]:
    assert not validator(example["schema"]).is_valid(example["value"]), example


def outcomes(case):
    return [
        None if step["response"] is None else step["response"]["value"]
        for step in cases[case]
    ]


lost, pending, ready, replay, conflict = outcomes("lost_reply")
assert lost is None and pending["state"] == "pending" and ready["state"] == "ready"
assert ready == replay and conflict["reason"] == "idempotency_conflict"
assert all(step["request"]["value"]["attempt"] == ready["attempt"] for step in cases["lost_reply"])
lease_policy = next(sample["value"] for sample in fixture["samples"] if sample["schema"] == "LeasePolicy")
initial_lease = {key: datetime.fromisoformat(value) for key, value in ready["sandbox"]["lease"].items()}
initial_create = cases["lost_reply"][0]["request"]["value"]
assert initial_lease["expires_at"] == initial_lease["ready_at"] + timedelta(seconds=initial_create["timeout_seconds"])
assert initial_lease["maximum_expires_at"] == initial_lease["ready_at"] + timedelta(seconds=lease_policy["maximum_seconds"])
full, failed, unknown, fenced, fence_replay = outcomes("outcome_branches")
assert (full["state"], full["reason"], failed["state"]) == ("rejected", "capacity", "failed")
assert datetime.fromisoformat(failed["released_at"]).tzinfo is not None
assert unknown["state"] == "unknown" and fenced == fence_replay
assert fenced["state"] == "fenced_no_effect"
updated, stale, expired, late, renewal, absent, repeat, hidden = outcomes("lease_expiry")
assert stale["reason"] == "revision_mismatch" and late["reason"] == "invalid_state"
assert expired["state"] == "expired" and expired["lease"] == updated["sandbox"]["lease"]
assert datetime.fromisoformat(expired["lease"]["expires_at"]) <= initial_lease["maximum_expires_at"]
assert datetime.fromisoformat(expired["lease"]["maximum_expires_at"]) == initial_lease["maximum_expires_at"]
assert expired["observed_at"] == expired["lease"]["expires_at"]
assert renewal["code"] == "lease_expired" and absent == repeat and absent["state"] == "absent"
assert hidden["reason"] == "not_found"
challenge, session, replayed, revoked, ack, denied = outcomes("local_renewal_and_revocation")
assert challenge["nonce"] and session["token_type"] == "DPoP"
assert replayed["code"] == "invalid_dpop_proof" and revoked == ack
assert denied["code"] == "grant_revoked"
accepted, reused, wrong_host, changed_profile, signed_replay = outcomes("customer_signed_binding")
assert accepted["state"] == "ready" and accepted == signed_replay
assert all(step["reason"] == "policy_denied" for step in (reused, wrong_host, changed_profile))
assert wrong_host["attempt"]["host_id"] != accepted["attempt"]["host_id"]
assert all(
    step["request"]["value"]["binding"]["customer_intent"] == fixture["signed_examples"]["customer_intent"]
    for step in cases["customer_signed_binding"]
)
for case in fixture["access_cases"]:
    validator("Target").validate(case["request"]["target"])
    validator("DataOperation").validate(case["request"]["operation"])
    if case["code"] is not None:
        validator("DataError").validate({"code": case["code"], "message": "Fixture rejection"})
