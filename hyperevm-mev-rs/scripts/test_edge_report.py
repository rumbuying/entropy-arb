import unittest

from edge_report import summarize


def sample():
    def quote(qty, net):
        return {"route": {"buy": "Aero", "sell": "Uni", "input": qty},
                "gross_usdc": net + 1, "scenario_net_usd": net,
                "status": "candidate" if net >= 2 else "below_gate"}

    return {"mode": "replay", "trigger": {"block": 10, "market": "Btc"},
            "samples": [{"market": "Btc", "block": 10, "block_hash": "a", "quote_ms": 40,
                         "rows": [quote(500000000, 3), quote(2500000000, 5)]},
                        {"market": "Btc", "block": 11, "block_hash": "b",
                         "rows": [quote(500000000, 7), quote(2500000000, -1)]}]}


class EdgeTests(unittest.TestCase):
    def test_no_hindsight(self):
        rows, counts = summarize([sample()])
        self.assertEqual(rows[0]["input_usdc"], 2500)
        self.assertEqual(counts["initial_candidates"], 1)
        self.assertEqual(counts["b1_same_route_pass"], 0)

    def test_no_duplicates_or_invalidation_profit(self):
        with self.assertRaises(ValueError):
            summarize([sample(), sample()])
        rows, counts = summarize([sample(), {"mode": "invalidation", "hash": "a"}])
        self.assertEqual(rows, [])
        self.assertEqual(counts["candidate"], 0)

    def test_missing_is_not_a_loss(self):
        record = sample()
        record["samples"][1]["rows"].pop()
        with self.assertRaises(ValueError):
            summarize([record])
