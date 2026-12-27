"""Cross-check the published sample set and route survival without network access."""
import csv
from pathlib import Path
import unittest

REPORTS = Path(__file__).resolve().parents[1] / "reports"
EDGE = REPORTS / "2026-12-27-edge"


def read(path):
    with path.open(encoding="utf-8-sig") as f:
        return list(csv.DictReader(f))


class ArchivedBlocks(unittest.TestCase):
    def test_cbbtc_cohort(self):
        source = read(REPORTS / "2026-12-26-base-liquidation" / "samples.csv")
        blocks = {r["区块"] for r in source if r["交易对"] == "cbBTC/USDC"}
        rows = read(EDGE / "cbbtc.csv")
        self.assertEqual(blocks, {r["block"] for r in rows})
        self.assertEqual(len(rows), len(blocks))
        self.assertTrue(all(r["initial_quotes"] == "6" for r in rows))
        picked = [r for r in rows if int(r["candidate_count"])]
        self.assertEqual(len(picked), 11)
        self.assertTrue(all(float(r["scenario_net_usd"]) >= 2 for r in picked))
        for delay, count in [(1, 3), (5, 0)]:
            self.assertTrue(all(int(r[f"b{delay}_block"]) == int(r["block"]) + delay for r in rows))
            self.assertEqual(sum(r[f"b{delay}_status"] == "candidate" for r in picked), count)

    def test_psm_cohort(self):
        rows = read(EDGE / "usds.csv")
        self.assertEqual(len(rows), 33)
        self.assertEqual(len({r["block"] for r in rows}), len(rows))
        self.assertTrue(all(r["initial_quotes"] == "12" for r in rows))
        self.assertTrue(all(float(r["best_gross_usdc"]) < 0 for r in rows))
