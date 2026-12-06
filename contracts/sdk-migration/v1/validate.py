"""Validate the v1 SDK migration fixture with its published JSON Schema."""

import json
from pathlib import Path

from jsonschema import Draft202012Validator


root = Path(__file__).resolve().parent
schema = json.loads((root / "schema.json").read_text(encoding="utf-8"))
fixture = json.loads((root / "compatibility.json").read_text(encoding="utf-8"))
Draft202012Validator.check_schema(schema)
Draft202012Validator(schema).validate(fixture)
print("SDK migration v1 compatibility fixture validated.")
