#!/usr/bin/env python3
"""Emit stock-image Agent profiles for one-at-a-time staging on a disposable host."""

import argparse
import json
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("agent_profile", type=Path, help="The installed agent.json on the test host")
    parser.add_argument("output", type=Path, help="An empty staging directory")
    parser.add_argument("--pool-size", type=int, required=True, choices=(0, 1, 2),
                        help="Use the installed warm pool size, or 0 for a template-only rehearsal")
    args = parser.parse_args()
    if args.output.exists() and any(args.output.iterdir()):
        parser.error("the staging directory must be empty")
    source = json.loads(args.agent_profile.read_text())
    if source.get("id") != "agent" or source.get("guest", {}).get("image_ref") != "agent-rootfs":
        parser.error("expected the released Agent profile")
    args.output.mkdir(exist_ok=True, parents=True)
    for size, vcpu, memory in (("small", 1, 1024), ("standard", 2, 4096), ("density", 2, 2048)):
        variants = ("sleep-off", "sleep-on") if size == "density" else ("cold", "warm")
        for start in variants:
            profile = {
                **source,
                "id": f"ppbench-{size}-{start}",
                "resources": {**source["resources"], "vcpu": vcpu, "memory_mb": memory},
                "start": ({"mode": "cold"} if start == "cold" else
                          {**source["start"], "mode": "warm", "pool_size": args.pool_size}),
                "sleep": {
                    "enabled": start != "sleep-off",
                    "idle_seconds": 30,
                    "allow_background": True,
                    "allow_connections": False,
                    "max_sleep_seconds": 600,
                },
            }
            (args.output / f"{size}-{start}.json").write_text(
                json.dumps(profile, indent=2) + "\n"
            )


if __name__ == "__main__":
    main()
