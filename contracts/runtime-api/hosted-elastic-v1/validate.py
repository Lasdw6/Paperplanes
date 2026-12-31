"""Check the exact messages and signed examples against the schema."""
import base64
import json
from pathlib import Path

from jsonschema import Draft202012Validator, FormatChecker


HERE = Path(__file__).parent
SCHEMA = json.loads((HERE / "schema.json").read_text(encoding="utf-8"))
FIXTURES = json.loads((HERE / "fixtures.json").read_text(encoding="utf-8"))
Draft202012Validator.check_schema(SCHEMA)


def validate(name, value, expected=True):
    validator = Draft202012Validator(
        {**SCHEMA, "$ref": f"#/$defs/{name}"}, format_checker=FormatChecker()
    )
    errors = list(validator.iter_errors(value))
    assert (not errors) == expected, (name, value, errors)


def decode(part):
    return base64.urlsafe_b64decode(part + "=" * (-len(part) % 4))


exact = {}
for case in FIXTURES["exact"]:
    value = json.loads(case["bytes"])
    assert json.dumps(value, separators=(",", ":")) == case["bytes"], case["name"]
    validate(case["schema"], value)
    validate(case["schema"], {**value, "extra": True}, expected=False)
    exact[case["name"]] = case["bytes"]

for case in FIXTURES["signed"]:
    validate("Jws", case["token"])
    header, payload, _ = case["token"].split(".")
    assert json.loads(decode(header))["typ"] == case["typ"], case["name"]
    assert decode(payload).decode() == exact[case["payload"]], case["name"]

empty = json.loads(exact["empty receipt"])
for change in (
    {"node_instance": None},
    {"admission": "open"},
    {"admission": "verifying"},
    {"blockers": [{"reason": "awake", "count": 1}]},
    {"result": "not_empty"},
    {"nonce": "short"},
    {"sequence": 0},
):
    validate("Receipt", {**empty, **change}, expected=False)
blocked = {"result": "not_empty", "blockers": [{"reason": "added_later", "count": 1}]}
validate("Receipt", {**empty, **blocked})
validate("Receipt", {**empty, "blockers": blocked["blockers"]}, expected=False)
print("Hosted elastic contract validated.")
