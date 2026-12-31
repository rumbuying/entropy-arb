#!/usr/bin/env python3
"""Unit tests for Mode A Carry cashflow replay & A/B/C/D/E counterfactual harness."""
from __future__ import annotations

import gzip
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import basis_replay as br


class BasisReplayTest(unittest.TestCase):
    def test_xten_fixed_case_and_duplicate_out_of_order_replay(self):
        rows = [
            # Intentionally place Close 2 before Close 1 and duplicate Close 1!
            {
                "ts_us": 1798194414841608,
                "symbol": "XTEN",
                "maker_venue": "hl-main",
                "hedge_venue": "lighter-main",
                "maker_side": "buy",
                "hedge_side": "sell",
                "qty": 87.0,
                "maker_px": 0.1785,
                "hedge_px": 0.17836,
                "maker_fee_usd": 0.002329425,
                "hedge_fee_usd": 0.0043448496,
                "hedge_ok": True,
                "hedge_err": "CARRY_CLOSE(basis_take_profit:maker)",
                "realized_pnl_usd": 0.03734771908078609,
                "realized_funding_usd": 0.0041800722312781285,
                "realized_basis_net_usd": 0.03316764684950796,
            },
            {
                "ts_us": 1798194124819785,
                "symbol": "XTEN",
                "maker_venue": "hl-main",
                "hedge_venue": "lighter-main",
                "maker_side": "buy",
                "hedge_side": "sell",
                "qty": 200.0,
                "maker_px": 0.17856,
                "hedge_px": 0.17848,
                "maker_fee_usd": 0.0053568,
                "hedge_fee_usd": 0.00999488,
                "hedge_ok": True,
                "hedge_err": "CARRY_CLOSE(basis_take_profit:maker)",
                "realized_pnl_usd": 0.09790051846690406,
                "realized_funding_usd": 0.009607873779211656,
                "realized_basis_net_usd": 0.0882926446876924,
            },
            # Exact duplicate of Close 1
            {
                "ts_us": 1798194124819785,
                "symbol": "XTEN",
                "maker_venue": "hl-main",
                "hedge_venue": "lighter-main",
                "maker_side": "buy",
                "hedge_side": "sell",
                "qty": 200.0,
                "maker_px": 0.17856,
                "hedge_px": 0.17848,
                "maker_fee_usd": 0.0053568,
                "hedge_fee_usd": 0.00999488,
                "hedge_ok": True,
                "hedge_err": "CARRY_CLOSE(basis_take_profit:maker)",
                "realized_pnl_usd": 0.09790051846690406,
                "realized_funding_usd": 0.009607873779211656,
                "realized_basis_net_usd": 0.0882926446876924,
            },
            {
                "ts_us": 1798186501973343,
                "symbol": "XTEN",
                "maker_venue": "hl-main",
                "hedge_venue": "lighter-main",
                "maker_side": "sell",
                "hedge_side": "buy",
                "qty": 287.0,
                "maker_px": 0.17522,
                "hedge_px": 0.17456,
                "maker_fee_usd": 0.007543221,
                "hedge_fee_usd": 0.0140276416,
                "hedge_ok": True,
                "hedge_err": "CARRY_OPEN(maker) apr=+178.8%",
            },
        ]
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "trades.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            rep = br.replay_trades_jsonl(p)

        t = rep["totals"]
        self.assertEqual(t["matched_close_count"], 2)
        self.assertEqual(t["duplicates_skipped"], 1)
        self.assertAlmostEqual(t["gross_basis_usd"], 0.16124, places=9)
        self.assertAlmostEqual(t["total_fee_usd"], 0.0435968172, places=9)
        self.assertAlmostEqual(t["ledger_basis_net_usd"], 0.1176431828, places=9)
        self.assertAlmostEqual(t["funding_usd"], 0.0137879460, places=7)

    def test_shared_pool_margin_hours_and_counterfactual_bootstrap(self):
        # Shared pool (hl-xyz + entropy-io) held for 2 hours with $100/leg = $200 combined margin -> 400 USD-hours
        base_ts = 1_798_000_000_000_000
        mh = br.compute_shared_pool_margin_hours([
            {
                "start_ts_us": base_ts,
                "end_ts_us": base_ts + 2 * 3_600_000_000,
                "short_venue": "entropy-io",
                "long_venue": "hl-xyz",
                "margin_short_usd": 100.0,
                "margin_long_usd": 100.0,
            }
        ])
        self.assertAlmostEqual(mh, 400.0, places=6)

        # Build 30 days of synthetic cycles with spanning cycle across boundary & missing-quote cycle
        cycles = []
        day_us = 86_400 * 1_000_000
        for d in range(30):
            ts = base_ts + d * day_us
            cycles.append({
                "open_ts_us": ts,
                "close_ts_us": ts + 3_600_000_000,
                "short_venue": "popdex",
                "long_venue": "lighter-main",
                "notional_usd": 400.0,
                "margin_short_usd": 100.0,
                "margin_long_usd": 100.0,
                "baseline_net_pnl_usd": 0.20,
                "partial_sizing_delta_usd": 0.15,
                "exit_timing_delta_usd": 0.10,
                "maker_fill_prob_conservative": 0.80,
                "maker_fill_prob_optimistic": 1.0,
                "second_score_p75_positive": True,
                "has_exit_quote": (d != 20),  # Day 20 missing exit quote -> stress-valued, NOT dropped!
            })
        rep = br.evaluate_counterfactual_groups(cycles, train_frac=0.5)
        self.assertEqual(rep["validation_cycles"], 15)
        self.assertEqual(rep["groups"]["A_baseline"]["missing_exit_quote_count"], 1)
        self.assertLess(rep["groups"]["A_baseline"]["missing_exit_quote_stress_usd"], 0.0)
        # Group B outperforms baseline with 95% bootstrap CI lower bound > 0!
        self.assertGreater(rep["bootstrap_vs_baseline"]["B_partial_sizing"]["ci95_low"], 0.0)
        self.assertTrue(rep["bootstrap_vs_baseline"]["B_partial_sizing"]["passes_gate"])

    def test_summarize_events_reads_gzip_and_active_shards(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            ev1 = {
                "event_kind": "exit_observation",
                "ts_us": 1_798_560_000_000_000,
                "position_id": "pos-1",
                "payload": {
                    "result": {
                        "forecast": {"status": "ready"},
                        "decision": {"action": "recommend_reduce", "tier_label": "50pct"},
                    }
                },
            }
            ev2 = {
                "event_kind": "exit_observation",
                "ts_us": 1_798_563_600_000_000,
                "position_id": "pos-2",
                "payload": {
                    "result": {
                        "forecast": {"status": "insufficient_history"},
                        "decision": {"action": "wait", "reason": "short_book:hl-main:InsufficientDepth { x: 1.0 }"},
                    }
                },
            }
            with gzip.open(d / "basis_events.20261230-010000.jsonl.gz", "wt", encoding="utf-8") as f:
                f.write(json.dumps(ev1) + "\n")
            (d / "basis_events.jsonl").write_text(json.dumps(ev2) + "\n", encoding="utf-8")
            rep = br.summarize_basis_events([d])
        self.assertEqual(len(rep["files_read"]), 2)
        self.assertEqual(rep["unique_position_cycles"], 2)
        self.assertEqual(rep["recommended_position_cycles"], 1)
        self.assertAlmostEqual(rep["span_hours"], 1.0, places=3)
        self.assertEqual(rep["exit_tiers"]["50pct"], 1)
        self.assertEqual(rep["exit_wait_reasons_top10"][0][0], "short_book:hl-main:InsufficientDepth")


if __name__ == "__main__":
    unittest.main()
