import unittest
from decimal import Decimal

from model import Fleet, HOSTS, MONTH_HOURS, Managed, WORKLOADS, managed_plans


class CostModelTests(unittest.TestCase):
    def test_workload_hours(self):
        self.assertEqual([w.vm_hours for w in WORKLOADS],
                         [11000, 150000, 120000, 14400, 600])

    def test_managed_fees_and_cpu_mapping(self):
        self.assertEqual([managed_plans(w)[0].fee for w in WORKLOADS],
                         [150, 650, 1150, 150, 150])
        e2b, smt, one_to_one = managed_plans(WORKLOADS[0])
        self.assertEqual(e2b.cost(11000), Decimal("1971.60"))
        self.assertEqual(smt.cost(11000), Decimal("1973.80"))
        self.assertEqual(one_to_one.cost(11000), Decimal("3084.80"))

    def test_unused_monthly_credit_cannot_reduce_team_fee(self):
        _, smt, one_to_one = managed_plans(WORKLOADS[-1])
        self.assertEqual(smt.cost(600), Decimal("250"))
        self.assertEqual(one_to_one.cost(600), Decimal("290.64"))

    def test_whole_hosts_and_overhead(self):
        host = HOSTS["m7i.metal-24xl"]
        scheduled = Fleet(host, 60, 500, 300)
        self.assertEqual(scheduled.hosts, 9)
        self.assertEqual(scheduled.host_hours, 2700)
        self.assertEqual(scheduled.available_vm_hours, 162000)
        self.assertEqual(scheduled.costs()[0], Decimal("13476.321"))

    def test_warm_and_unused_commitment(self):
        host = HOSTS["m7i.metal-24xl"]
        scheduled = Fleet(host, 60, 50, 220)
        warm = Fleet(host, 60, 50, MONTH_HOURS)
        self.assertEqual(scheduled.costs()[1], Decimal("815.65660"))
        self.assertEqual(scheduled.dedicated_plan_costs()[0], Decimal("2648.62160"))
        self.assertEqual(warm.dedicated_plan_costs(), warm.costs()[1:3])

    def test_nvme_has_no_gp3_overhead(self):
        host = HOSTS["c5d.metal"]
        fleet = Fleet(host, host.small, 50, 220)
        self.assertEqual(fleet.hosts, 2)
        self.assertEqual(fleet.costs()[0], Decimal("2045.824"))
        self.assertEqual(fleet.dedicated_plan_costs()[0], Decimal("4830.784"))

    def test_break_even_respects_floor_and_credit_plateau(self):
        plan = Managed(Decimal("0.2"), 250, 100)
        self.assertEqual(plan.break_even(240, 1000), 0)
        self.assertEqual(plan.break_even(250, 1000), Decimal("0.5"))
        self.assertEqual(plan.break_even(260, 1000), Decimal("0.55"))
        self.assertEqual(plan.cost(550), 260)
        self.assertGreater(plan.break_even(400, 1000), 1)


if __name__ == "__main__":
    unittest.main()
