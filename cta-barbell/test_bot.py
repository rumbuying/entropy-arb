#!/usr/bin/env python3
"""Unit tests for Slot 3 Dual-Engine Momentum Barbell (`strategy.py` & `bot.py`)."""
from __future__ import annotations

import json
import math
import tempfile
import tomllib
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest.mock import patch

import numpy as np

from bot import CtaBarbellBot, check_wallet_isolation, round_hl_px, round_hl_sz
from strategy import compute_signals_and_targets


def make_synthetic_candles(n_coins: int = 20, n_hours: int = 900, drift_scale: float = 0.0005):
    rng = np.random.default_rng(42)
    base_ms = 1_790_000_000_000
    candles = {}
    for j in range(n_coins):
        sym = f"C{j:02d}"
        # Monotonic drifts from strong downtrend (C00) to strong uptrend (C19)
        drift = (j - (n_coins - 1) / 2.0) * drift_scale
        px = 100.0
        bars = []
        for t in range(n_hours):
            ret = drift + rng.normal(0.0, 0.008)
            o = px
            c = max(0.1, o * math.exp(ret))
            t_open = base_ms + t * 3_600_000
            bars.append({"t": t_open, "T": t_open + 3_599_999, "o": str(o), "c": str(c), "h": str(max(o, c)), "l": str(min(o, c)), "v": "1000"})
            px = c
        candles[sym] = bars
    now_ms = base_ms + n_hours * 3_600_000 + 60_000  # all n_hours bars strictly closed
    return candles, now_ms


class TestCtaBarbell(unittest.TestCase):
    def setUp(self):
        self.cfg = tomllib.loads(Path("/root/code/entropy/cta-barbell/config.toml").read_text())

    def test_cs_neutrality_and_ts_directionality(self):
        candles, now_ms = make_synthetic_candles(n_coins=20, n_hours=900, drift_scale=0.0006)
        plan = compute_signals_and_targets(candles, [], [], self.cfg, now_ms, update_cs=True)

        self.assertEqual(len(plan.eligible_symbols), 20)
        self.assertEqual(len(plan.new_longs), 5)
        self.assertEqual(len(plan.new_shorts), 5)
        # Top drift coins must be longs, bottom drift coins must be shorts
        self.assertTrue(all(int(s[1:]) >= 13 for s in plan.new_longs), plan.new_longs)
        self.assertTrue(all(int(s[1:]) <= 6 for s in plan.new_shorts), plan.new_shorts)

        # Engine A exact dollar neutrality and configured gross weight (0.60)
        cs_sum = sum(plan.w_cs.values())
        cs_gross = sum(abs(v) for v in plan.w_cs.values())
        self.assertAlmostEqual(cs_sum, 0.0, places=6)
        self.assertAlmostEqual(cs_gross, 0.60, places=6)

        # Engine B trend signals align with monotonic coin drifts
        self.assertGreater(plan.ts_signals["C19"], 0.3)
        self.assertLess(plan.ts_signals["C00"], -0.3)
        self.assertLessEqual(plan.gross_lev, self.cfg["execution"]["max_total_gross_lev"] + 1e-9)

    def test_rank_hysteresis_keeps_rank_6_to_8_and_evicts_outside(self):
        candles, now_ms = make_synthetic_candles(n_coins=20, n_hours=900, drift_scale=0.0006)
        # First get clean ranking
        p0 = compute_signals_and_targets(candles, [], [], self.cfg, now_ms, update_cs=True)
        ranked_desc = [s for s, _ in sorted(p0.cs_scores.items(), key=lambda x: -x[1])]
        rank6 = ranked_desc[5]   # inside hold_k=8 -> MUST BE KEPT
        rank11 = ranked_desc[10] # outside hold_k=8 -> MUST BE EVICTED

        prev_longs = [ranked_desc[0], ranked_desc[1], ranked_desc[2], rank6, rank11]
        p1 = compute_signals_and_targets(candles, prev_longs, [], self.cfg, now_ms, update_cs=True)
        self.assertIn(rank6, p1.new_longs)
        self.assertNotIn(rank11, p1.new_longs)
        self.assertEqual(len(p1.new_longs), 5)

        # When update_cs=False (12:00 UTC TS-only slot), CS longs/shorts stay frozen
        p2 = compute_signals_and_targets(candles, [rank11, rank6], [], self.cfg, now_ms, update_cs=False)
        self.assertEqual(p2.new_longs, [rank11, rank6])

    def test_hl_price_and_size_rounding(self):
        self.assertEqual(round_hl_px(49265.123, sz_decimals=5, is_buy=True), 49265.0)
        self.assertEqual(round_hl_px(1.234567, sz_decimals=2, is_buy=True), 1.2345)
        self.assertEqual(round_hl_px(1.23451, sz_decimals=2, is_buy=False), 1.2346)
        self.assertEqual(round_hl_sz(12.349, sz_decimals=2), 12.34)
        self.assertEqual(round_hl_sz(0.00499, sz_decimals=4), 0.0049)

    def test_hard_dd_kill_switch_flattens_and_halts(self):
        with tempfile.TemporaryDirectory() as td:
            cfg = tomllib.loads(Path("/root/code/entropy/cta-barbell/config.toml").read_text())
            cfg["execution"]["state_path"] = f"{td}/state.json"
            cfg["execution"]["rebalance_log_path"] = f"{td}/rebal.jsonl"
            cfg["execution"]["ledger_snapshot_path"] = f"{td}/ledger.json"

            with patch("bot.Info"):
                bot = CtaBarbellBot(cfg, live=False)
            # Simulate virtual long position that dropped -$260 (>= -$250 kill-switch)
            bot.state["peak_equity_usd"] = 1800.0
            bot.state["virtual_cash_usd"] = 1800.0
            bot.state["virtual_positions"] = {"BTC": {"qty": 0.01, "entry_px": 50000.0}}
            info_map = {"BTC": {"mid_px": 24000.0, "funding": 0.0}}  # unrealized = -$260

            with patch.object(bot, "fetch_bbo", return_value=(23990.0, 24010.0)):
                eq, _, killed = bot.check_drawdown_guard(info_map, datetime.now(timezone.utc))

            self.assertTrue(killed)
            self.assertTrue(bot.state["halted"])
            self.assertEqual(bot.state["virtual_positions"], {})
            self.assertLess(eq, 1550.0)
            snap = json.loads(Path(cfg["execution"]["ledger_snapshot_path"]).read_text())
            self.assertTrue(snap["halted"])

    def test_live_refuses_without_keys_and_wallet_collision(self):
        with patch("bot.Info"):
            with self.assertRaises(RuntimeError):
                CtaBarbellBot(self.cfg, live=True, env_file=None)
        with patch("bot.load_env_file", return_value={"HL_ACCOUNT_ADDRESS": "0xAbC123"}):
            with self.assertRaises(RuntimeError):
                check_wallet_isolation("0xabc123", None)


if __name__ == "__main__":
    unittest.main()
