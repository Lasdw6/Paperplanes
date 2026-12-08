#!/usr/bin/env python3
"""Observe metal recovery beyond the gate without changing pass thresholds."""
from pathlib import Path

ROOT = Path.home() / "pp-test/source/bench/reliability"


def replace(path, before, after):
    original = path.read_text()
    if original.count(before) != 1:
        raise ValueError(f"Candidate harness changed: {path.name}")
    path.write_text(original.replace(before, after))


run = ROOT / "run.mjs"
replace(run,
        "if (hook) fault.injection = await runHook(hook, context(scheduled, candidate), (hold + 210) * 1000);",
        "if (hook) fault.injection = await runHook(hook, context(scheduled, candidate),\n"
        "      name === 'crash-host' ? 1_950_000 : (hold + 210) * 1000);")
replace(run,
        "    const stopBy = recoveryOrigin + spec.max_ms;\n"
        "    const rebooted = name === 'reboot' || name === 'crash-host';",
        "    const rebooted = name === 'reboot' || name === 'crash-host';\n"
        "    const stopBy = recoveryOrigin + (rebooted ? 1_800_000 : spec.max_ms);")
replace(ROOT / "hooks.py", "end = time.monotonic() + 145", "end = time.monotonic() + 1800")
