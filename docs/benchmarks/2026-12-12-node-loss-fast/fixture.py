#!/usr/bin/env python3
"""Provision the December 9 fixture with the rerun's pinned build and AMI."""

from pathlib import Path
import sys


BASELINE = Path(__file__).resolve().parent.parent / "2026-12-09-node-loss"
sys.path.insert(0, str(BASELINE))
import aws_fixture as baseline


REVISION = "577ac6e18f12f926130e196aee01518ac4df73d3"
AMI = "ami-05ae021d2a6f8d5a2"


class Fixture(baseline.Fixture):
    def remember(self, key, value):
        return super().remember(key, AMI if key == "ami" else value)

    def launch(self, spot_fallback=False):
        bootstrap = self.work / "bootstrap.sh"
        bootstrap.write_text(
            BASELINE_BOOTSTRAP.replace("c09c3028368884f33ef0784ff1101f66d0fcaa41", REVISION),
            encoding="utf-8",
        )
        baseline.BOOTSTRAP = bootstrap
        super().launch(spot_fallback=spot_fallback or "replacement" in self.state)


BASELINE_BOOTSTRAP = baseline.BOOTSTRAP.read_text(encoding="utf-8")
baseline.Fixture = Fixture


if __name__ == "__main__":
    if sys.argv[1:2] == ["measure"]:
        import measure

        sys.argv.pop(1)
        measure.main()
    else:
        baseline.main()
