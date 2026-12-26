import json
import tempfile
import time
import unittest
from pathlib import Path

from server import _read_reconcile_summary


class CoverageTest(unittest.TestCase):
    def test_incomplete_coverage_and_replayed_events(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "reconcile_8453.jsonl"
            cfg = {"lending": {"protocols": [
                {"kind": "morpho_blue", "pool_address": "0xAB", "name": "Morpho"},
                {"kind": "euler_v2", "pool_address": "0xcd", "name": "Monitor"},
            ]}}
            old = {"tx_hash": "0x1", "borrower": "a", "market_id": "x",
                   "classification": "missed_in_scope"}
            event = dict(old, log_index=0)
            other = dict(old, log_index=1, classification="ours_executed")
            log.write_text("".join(json.dumps(r) + "\n" for r in [old, event, other, event]))
            checkpoint = log.with_suffix(".ab.cursor.json")
            summary = lambda: _read_reconcile_summary(log, cfg)
            self.assertEqual(summary()["total"], 2)
            self.assertIsNone(summary()["capture_rate_pct"])
            checkpoint.write_text("{")
            self.assertFalse(summary()["coverage_complete"])
            progress = dict(start_block=101, next_block=151, safe_head=200,
                            updated_ms=int(time.time() * 1000))
            checkpoint.write_text(json.dumps(progress))
            self.assertEqual(summary()["coverage"][0]["pending_blocks"], 50)
            self.assertIsNone(summary()["capture_rate_pct"])
            progress["next_block"] = 201
            checkpoint.write_text(json.dumps(progress))
            self.assertEqual(summary()["capture_rate_pct"], 50)
            with log.open("a") as f:
                for idx, usd in [(2, 69.0), (3, 0.0)]:
                    f.write(json.dumps(dict(old, log_index=idx, classification="below_min_debt",
                                            repaid_usd=usd)) + "\n")
            self.assertEqual(summary()["needs_review"], 2)
            self.assertIsNone(summary()["capture_rate_pct"])
            self.assertEqual(summary()["below_threshold"], 0)
            progress["updated_ms"] -= 700_000
            checkpoint.write_text(json.dumps(progress))
            self.assertIsNone(summary()["capture_rate_pct"])


if __name__ == "__main__":
    unittest.main()
