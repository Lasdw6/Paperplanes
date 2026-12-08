"""December 2026 Paperplanes sandbox cost scenarios, in USD."""

import argparse
from dataclasses import dataclass
from decimal import Decimal


MONEY = Decimal
MONTH_HOURS = 30 * 24
PURCHASES = ("On-Demand", "1-year SP", "3-year SP", "Spot")

# Pinned rate and density sources are linked in the report's "Model inputs".
E2B_CPU = MONEY("0.05040")
E2B_RAM = MONEY("0.01620")
E2B_PRO = 150
E2B_INCLUDED = 100
E2B_PACK_SLOTS = 500
E2B_PACK_FEE = 500
E2B_MAX_PRO = 1100
DAYTONA_CPU = MONEY("0.101")
DAYTONA_RAM = MONEY("0.01620")
DAYTONA_TEAM = 250
DAYTONA_CREDIT = 100
DAYTONA_MAX_TEAM = 5000
RUNNER = MONEY("0.04160")


@dataclass(frozen=True)
class Workload:
    name: str
    peak: int
    ram: int
    hours: int
    tier: str = "small"
    vcpus: int = 2

    @property
    def vm_hours(self):
        return self.peak * self.hours


WORKLOADS = (
    Workload("Coding agents", 50, 4, 10 * 22),
    Workload("CI bursts", 500, 2, 40 * 30 // 4),
    Workload("RL / eval", 1000, 2, 4 * 30),
    Workload("Always-on", 20, 2, MONTH_HOURS, "idle"),
    Workload("Small team", 5, 2, 4 * 30),
)


@dataclass(frozen=True)
class Host:
    idle: int
    small: int
    compute: tuple[Decimal, ...]
    overhead: Decimal
    uses_gp3: bool


HOSTS = {
    "m7i.metal-24xl": Host(
        50, 60, tuple(map(MONEY, ("4.83840", "3.55470", "2.45378", "1.26670"))),
        MONEY("0.15283"), True,
    ),
    "c5d.metal": Host(
        60, 47, tuple(map(MONEY, ("4.60800", "3.34200", "2.22500", "0.90850"))),
        RUNNER, False,
    ),
    "r7iz.metal-16xl": Host(
        16, 16, tuple(map(MONEY, ("5.95200", "4.33047", "2.82800", "1.63490"))),
        MONEY("0.15283"), True,
    ),
}


def ceil_div(numerator, divisor):
    return -(-numerator // divisor)


@dataclass(frozen=True)
class Managed:
    rate: Decimal
    fee: int
    credit: int = 0

    def cost(self, vm_hours):
        return self.fee + max(0, self.rate * vm_hours - self.credit)

    def break_even(self, fleet_cost, available_vm_hours):
        # Below the plan floor, the fleet wins even with zero billed usage.
        if fleet_cost < self.fee:
            return MONEY(0)
        # At the plan floor, the fleet first becomes strictly cheaper once
        # usage consumes the full credit.
        return (fleet_cost - self.fee + self.credit) / (
            self.rate * available_vm_hours
        )


def managed_plans(workload):
    if workload.peak > E2B_MAX_PRO or workload.peak > DAYTONA_MAX_TEAM:
        raise ValueError("Workload exceeds the modeled plans' public concurrency")
    packs = ceil_div(max(0, workload.peak - E2B_INCLUDED), E2B_PACK_SLOTS)
    e2b = Managed(
        E2B_CPU * workload.vcpus + E2B_RAM * workload.ram,
        E2B_PRO + E2B_PACK_FEE * packs,
    )
    daytona = tuple(
        Managed(DAYTONA_CPU * workload.vcpus / threads + DAYTONA_RAM * workload.ram,
                DAYTONA_TEAM, DAYTONA_CREDIT)
        for threads in (2, 1)
    )
    return (e2b, *daytona)


@dataclass(frozen=True)
class Fleet:
    host: Host
    slots_per_host: int
    peak: int
    hours_per_host: int

    @property
    def hosts(self):
        return ceil_div(self.peak, self.slots_per_host)

    @property
    def host_hours(self):
        return self.hosts * self.hours_per_host

    @property
    def available_vm_hours(self):
        return self.host_hours * self.slots_per_host

    def costs(self):
        return tuple((rate + self.host.overhead) * self.host_hours
                     for rate in self.host.compute)

    def dedicated_plan_costs(self):
        # The full peak compute commitment is paid in every hour of the month.
        # Runners follow compute hours. A gp3 volume per host is kept all month.
        overhead = RUNNER * self.host_hours
        if self.host.uses_gp3:
            overhead += (self.host.overhead - RUNNER) * self.hosts * MONTH_HOURS
        return tuple(rate * self.hosts * MONTH_HOURS + overhead
                     for rate in self.host.compute[1:3])


def table(headers, rows):
    def row(cells):
        return "| " + " | ".join(map(str, cells)) + " |"

    return "\n".join([row(headers), row(["---"] * len(headers)),
                      *(row(cells) for cells in rows)])


def usd(value):
    return f"${value:,.2f}"


def percent(ratio):
    return f"{ratio:.1%}"


def render(host, coding_density=None):
    summary, capacity, warm, breaks, byoc = [], [], [], [], []
    for workload in WORKLOADS:
        slots = host.idle if workload.tier == "idle" else host.small
        if workload.ram == 4 and coding_density is not None:
            slots = coding_density
        scheduled = Fleet(host, slots, workload.peak, workload.hours)
        always = Fleet(host, slots, workload.peak, MONTH_HOURS)
        managed = managed_plans(workload)
        vm_hours = workload.vm_hours
        summary.append([
            workload.name, f"{vm_hours:,}", *map(usd, (p.cost(vm_hours) for p in managed)),
            *map(usd, scheduled.costs()),
        ])
        capacity.append([
            workload.name, slots, scheduled.hosts, workload.hours,
            f"{scheduled.host_hours:,}", f"{always.host_hours:,}",
            percent(MONEY(vm_hours) / scheduled.available_vm_hours),
            percent(MONEY(vm_hours) / always.available_vm_hours),
        ])
        warm.append([workload.name, *map(usd, always.costs()),
                     *map(usd, scheduled.dedicated_plan_costs())])
        for schedule, fleet in (("Scheduled", scheduled), ("Warm", always)):
            thresholds = [
                " / ".join(percent(plan.break_even(cost, fleet.available_vm_hours))
                           for plan in managed)
                for cost in fleet.costs()
            ]
            breaks.append([workload.name, schedule, *thresholds])
        byoc.append([workload.name, scheduled.hosts,
                     usd(host.compute[0] * scheduled.host_hours),
                     usd(host.compute[0] * always.host_hours)])

    return "\n\n".join([
        table(("Workload", "VM-hours", "E2B Pro", "Daytona Team SMT",
               "Daytona Team 1:1", *PURCHASES), summary),
        table(("Workload", "Slots/host", "Peak hosts", "Scheduled h/host",
               "Scheduled host-h", "Warm host-h", "Scheduled utilisation",
               "Warm utilisation"), capacity),
        table(("Workload", *(f"Warm {name}" for name in PURCHASES),
               "Scheduled, dedicated 1-year SP", "Scheduled, dedicated 3-year SP"), warm),
        table(("Workload", "Schedule", *PURCHASES), breaks),
        table(("Workload", "Reference hosts", "Scheduled EC2 compute",
               "Warm EC2 compute"), byoc),
    ])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", choices=HOSTS, default="m7i.metal-24xl")
    parser.add_argument("--coding-density", type=int,
                        help="Assumed 4 GiB coding slots per host, for sensitivity")
    args = parser.parse_args()
    if args.coding_density is not None and args.coding_density < 1:
        parser.error("--coding-density must be positive")
    print(render(HOSTS[args.host], args.coding_density))


if __name__ == "__main__":
    main()
