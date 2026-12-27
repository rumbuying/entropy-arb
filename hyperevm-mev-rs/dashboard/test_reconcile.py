import json
import tempfile
import time
import unittest
from pathlib import Path

from server import _read_reconcile_summary, _read_validation_scorecard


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


class ValidationScorecardTest(unittest.TestCase):
    def test_zero_denominator_and_metrics_accounting(self):
        with tempfile.TemporaryDirectory() as directory:
            reconcile_log = Path(directory) / "reconcile_8453.jsonl"
            exec_log = Path(directory) / "executions_8453.jsonl"
            cfg = {
                "network": {"chain_id": 8453},
                "lending": {"protocols": [
                    {"kind": "morpho_blue", "pool_address": "0xAB", "name": "Morpho"},
                ]},
            }
            checkpoint = reconcile_log.with_suffix(".ab.cursor.json")
            checkpoint.write_text(json.dumps({
                "start_block": 100, "next_block": 201, "safe_head": 200,
                "updated_ms": int(time.time() * 1000),
            }))

            # 1. Empty state -> zero denominators return None (UI displays "暂无样本")
            sc0 = _read_validation_scorecard(exec_log, reconcile_log, cfg)
            self.assertEqual(sc0["observed_opportunities"], 0)
            self.assertIsNone(sc0["overall"]["recognition_rate_pct"])
            self.assertIsNone(sc0["overall"]["fill_rate_pct"])
            self.assertEqual(sc0["overall"]["live_net_pnl_usd"], 0.0)

            # 2. Populate reconcile + executions (including retry on same intent_key, revert gas, L1 fee, consecutive-block dedup)
            now_ms = int(time.time() * 1000)
            reconcile_rows = [
                # Opportunity 1: ours_executed (block 1000) + duplicate consecutive block 1002 -> merges to 1 opp
                {"ts_ms": now_ms, "block": 1000, "tx_hash": "0xtx1", "log_index": 0, "protocol": "Morpho",
                 "market_id": "0xm1", "borrower": "0xb1", "classification": "ours_executed",
                 "recognized_before_opponent": True},
                {"ts_ms": now_ms + 1000, "block": 1002, "tx_hash": "0xtx1b", "log_index": 0, "protocol": "Morpho",
                 "market_id": "0xm1", "borrower": "0xb1", "classification": "missed_in_scope",
                 "recognized_before_opponent": False},
                # Opportunity 2: missed_in_scope, recognized via pre-opponent sim_attempt (block 2000)
                {"ts_ms": now_ms, "block": 2000, "tx_hash": "0xtx2", "log_index": 0, "protocol": "Morpho",
                 "market_id": "0xm1", "borrower": "0xb2", "classification": "missed_in_scope",
                 "recognized_before_opponent": False},
                # Opportunity 3: missed_in_scope, NOT recognized before opponent (block 3000)
                {"ts_ms": now_ms + 7_200_000, "block": 3000, "tx_hash": "0xtx3", "log_index": 0, "protocol": "Morpho",
                 "market_id": "0xm1", "borrower": "0xb3", "classification": "missed_in_scope",
                 "recognized_before_opponent": False},
                # Separate unindexed borrower (must NOT pollute in-scope denominator, reported separately)
                {"ts_ms": now_ms, "block": 4000, "tx_hash": "0xtx4", "log_index": 0, "protocol": "Morpho",
                 "market_id": "0xm1", "borrower": "0xb4", "classification": "not_indexed_borrower",
                 "recognized_before_opponent": False},
            ]
            reconcile_log.write_text("".join(json.dumps(r) + "\n" for r in reconcile_rows))

            exec_rows = [
                # Intent 1: first tx reverted, replacement tx succeeded on SAME intent_key -> 1 broadcast intent, 1 success!
                {"kind": "sim_attempt", "ts_ms": now_ms, "block": 998, "trigger_source": "shock_burst",
                 "borrower": "0xb1", "market_id": "0xm1", "outcome": "tx_sent", "tx_hash": "0xour_rev",
                 "intent_key": "intent_1", "detect_to_sim_ms": 110.0, "total_to_send_ms": 150.0},
                {"kind": "sim_attempt", "ts_ms": now_ms + 500, "block": 999, "trigger_source": "shock_burst",
                 "borrower": "0xb1", "market_id": "0xm1", "outcome": "tx_sent", "tx_hash": "0xour_ok",
                 "intent_key": "intent_1", "detect_to_sim_ms": 130.0, "total_to_send_ms": 170.0},
                {"kind": "tx_receipt", "ts_ms": now_ms + 1000, "tx_hash": "0xour_rev", "intent_key": "intent_1",
                 "status": "reverted", "exec_fee_usd": 0.40, "l1_fee_usd": 0.05, "realized_profit_usd": 0.0},
                {"kind": "tx_receipt", "ts_ms": now_ms + 1500, "tx_hash": "0xour_ok", "intent_key": "intent_1",
                 "status": "success", "exec_fee_usd": 0.50, "l1_fee_usd": 0.05, "realized_profit_usd": 12.00},
                # Intent 2: sim_attempt for 0xb2 at block 1995 (< 2000 -> counts as recognized!), reverted on-chain
                {"kind": "sim_attempt", "ts_ms": now_ms, "block": 1995, "trigger_source": "critical_1s",
                 "borrower": "0xb2", "market_id": "0xm1", "outcome": "tx_sent", "tx_hash": "0xour_rev2",
                 "intent_key": "intent_2", "detect_to_sim_ms": 95.0, "total_to_send_ms": 140.0},
                {"kind": "tx_receipt", "ts_ms": now_ms + 2000, "tx_hash": "0xour_rev2", "intent_key": "intent_2",
                 "status": "reverted", "exec_fee_usd": 0.30, "l1_fee_usd": 0.05, "realized_profit_usd": 0.0},
            ]
            exec_log.write_text("".join(json.dumps(r) + "\n" for r in exec_rows))

            sc = _read_validation_scorecard(exec_log, reconcile_log, cfg)
            self.assertEqual(sc["observed_opportunities"], 3)
            self.assertEqual(sc["not_indexed_borrowers"], 1)
            # 2 of 3 recognized before opponent (0xb1 ours_executed + 0xb2 sim_attempt block 1995 < 2000)
            self.assertEqual(sc["overall"]["recognized_before_opponent"], 2)
            self.assertEqual(sc["overall"]["recognition_rate_pct"], 66.7)
            # 2 unique intents (intent_1 deduplicated across 2 txs!), 1 success -> 50.0%
            self.assertEqual(sc["overall"]["broadcast_intents"], 2)
            self.assertEqual(sc["overall"]["confirmed_success_intents"], 1)
            self.assertEqual(sc["overall"]["reverted_intents"], 1)
            self.assertEqual(sc["overall"]["fill_rate_pct"], 50.0)
            # Live net PnL = 12.00 - 0.50 (success) - (0.40 + 0.30) (reverts) - (0.05*3) (L1) = 10.65
            self.assertAlmostEqual(sc["overall"]["realized_profit_usd"], 12.00, places=4)
            self.assertAlmostEqual(sc["overall"]["success_exec_fee_usd"], 0.50, places=4)
            self.assertAlmostEqual(sc["overall"]["revert_exec_fee_usd"], 0.70, places=4)
            self.assertAlmostEqual(sc["overall"]["l1_fee_usd"], 0.15, places=4)
            self.assertAlmostEqual(sc["overall"]["live_net_pnl_usd"], 10.65, places=4)
            # Trigger latency stats present
            trig_map = {t["trigger_source"]: t for t in sc["triggers"]}
            self.assertEqual(trig_map["shock_burst"]["detect_to_sim_p50_ms"], 120.0)
            self.assertEqual(trig_map["critical_1s"]["detect_to_sim_p50_ms"], 95.0)
            # Peak vs Quiet split: 2 opps in shock hour (peak), 1 opp +2h later (quiet)
            self.assertEqual(sc["periods"]["peak"]["in_scope_opportunities"], 2)
            self.assertEqual(sc["periods"]["quiet"]["in_scope_opportunities"], 1)

            # Incomplete coverage suppresses recognition_rate_pct
            checkpoint.write_text("{")
            sc_bad = _read_validation_scorecard(exec_log, reconcile_log, cfg)
            self.assertIsNone(sc_bad["overall"]["recognition_rate_pct"])


if __name__ == "__main__":
    unittest.main()
