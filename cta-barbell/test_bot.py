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
import dashboard_server as cta_dash
from strategy import compute_signals_and_targets

CONFIG_PATH = Path(__file__).resolve().parent / "config.toml"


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
        self.cfg = tomllib.loads(CONFIG_PATH.read_text())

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
            cfg = tomllib.loads(CONFIG_PATH.read_text())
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

    def _make_live_bot(self, td: str, cfg_override: dict | None = None):
        cfg = tomllib.loads(CONFIG_PATH.read_text())
        cfg["execution"]["state_path"] = f"{td}/state.json"
        cfg["execution"]["rebalance_log_path"] = f"{td}/rebal.jsonl"
        cfg["execution"]["ledger_snapshot_path"] = f"{td}/ledger.json"
        cfg["execution"]["flatten_retry_secs"] = 0
        if cfg_override:
            for k, v in cfg_override.items():
                cfg[k].update(v)
        env_path = Path(td) / ".env"
        env_path.write_text(
            "CTA_HL_PRIVATE_KEY=0x" + "11" * 32 + "\n"
            "CTA_HL_ACCOUNT_ADDRESS=0x000000000000000000000000000000000000dEaD\n"
        )
        with patch("bot.Info"), patch("bot.Exchange"), patch("bot.check_wallet_isolation"):
            bot = CtaBarbellBot(cfg, live=True, env_file=env_path)
        bot.sz_decimals["X"] = 2
        return bot, cfg

    def test_issue01_live_dd_flatten_rejection_partial_dust_timeout_and_restart(self):
        """#01: Rejected/partial/timeout/sub-$10.5 flatten MUST retain pending_flatten, keep real exposure, retry, survive restart, and block new entries."""
        with tempfile.TemporaryDirectory() as td:
            bot, cfg = self._make_live_bot(td)
            bot.state["peak_initialized"] = True
            bot.state["initial_equity_usd"] = 1800.0
            bot.state["peak_equity_usd"] = 1800.0
            info_map = {"X": {"mid_px": 100.0, "sz_decimals": 2}}

            sim = {"eq": 1540.0, "pos": {"X": 1.0}, "open_orders": [], "orders_sent": []}
            outcomes = [
                # Attempt 1: top-level ok, per-order error=rejected
                {"status": "ok", "response": {"data": {"statuses": [{"error": "rejected"}]}}},
                # Attempt 2: partial fill 0.6 -> 0.4 remaining
                {"status": "ok", "response": {"data": {"statuses": [{"filled": {"totalSz": "0.6", "avgPx": "100.0"}}]}}, "_fill": 0.6},
                # Attempt 3: timeout exception (fills 0.35 on exchange leaving 0.05 = $5 < $10.5 min_trade!)
                {"_raise": TimeoutError("ioc timeout"), "_fill": 0.35},
                # Attempt 4 (after restart): closes remaining 0.05 ($5 < $10.5!) cleanly
                {"status": "ok", "response": {"data": {"statuses": [{"filled": {"totalSz": "0.05", "avgPx": "100.0"}}]}}, "_fill": 0.05},
            ]

            def fake_user_state(_addr):
                aps = []
                for sym, q in sim["pos"].items():
                    if abs(q) > 1e-12:
                        aps.append({"position": {"coin": sym, "szi": str(q), "entryPx": "100.0", "unrealizedPnl": "0.0"}})
                return {"marginSummary": {"accountValue": str(sim["eq"])}, "assetPositions": aps}

            def fake_order(sym, is_buy, sz, px, order_type, reduce_only=False):
                sim["orders_sent"].append((sym, is_buy, sz, reduce_only))
                step = outcomes.pop(0)
                if "_fill" in step:
                    delta = step["_fill"] if is_buy else -step["_fill"]
                    new_q = round(sim["pos"].get(sym, 0.0) + delta, 8)
                    if abs(new_q) <= 1e-12:
                        sim["pos"].pop(sym, None)
                    else:
                        sim["pos"][sym] = new_q
                if "_raise" in step:
                    raise step["_raise"]
                return step

            bot.info.user_state.side_effect = fake_user_state
            bot.info.open_orders.side_effect = lambda _a: list(sim["open_orders"])
            bot.exchange.order.side_effect = fake_order

            t0 = datetime(2027, 1, 2, 10, 0, tzinfo=timezone.utc)
            with patch.object(bot, "fetch_bbo", return_value=(99.5, 100.5)):
                # Check 1: triggers HARD_DD_KILL, IOC rejected -> halted & pending_flatten=True, snapshot keeps 1 pos!
                _, pos1, killed1 = bot.check_drawdown_guard(info_map, t0)
                self.assertTrue(killed1)
                self.assertTrue(bot.state["halted"])
                self.assertTrue(bot.state["pending_flatten"])
                self.assertEqual(pos1, {"X": 1.0})
                snap1 = json.loads(Path(cfg["execution"]["ledger_snapshot_path"]).read_text())
                self.assertEqual(snap1["active_positions"], 1)
                self.assertTrue(snap1["pending_flatten"])
                self.assertIsNone(bot.run_rebalance(True, "2027-01-02T10"))

                # Check 2: retries -> partial fill leaves 0.4 -> STILL pending_flatten=True
                _, pos2, _ = bot.check_drawdown_guard(info_map, t0)
                self.assertTrue(bot.state["pending_flatten"])
                self.assertAlmostEqual(pos2["X"], 0.4, places=6)
                self.assertEqual(len(sim["orders_sent"]), 2)

                # Check 3: timeout leaves 0.05 ($5 < $10.5 min_trade) -> STILL pending_flatten=True
                _, pos3, _ = bot.check_drawdown_guard(info_map, t0)
                self.assertTrue(bot.state["pending_flatten"])
                self.assertAlmostEqual(pos3["X"], 0.05, places=6)

            # Simulate process restart mid-flatten! Reload state.json in a brand-new CtaBarbellBot instance
            bot2, _ = self._make_live_bot(td)
            self.assertTrue(bot2.state["halted"])
            self.assertTrue(bot2.state["pending_flatten"])
            bot2.info.user_state.side_effect = fake_user_state
            bot2.info.open_orders.side_effect = lambda _a: list(sim["open_orders"])
            bot2.exchange.order.side_effect = fake_order

            with patch.object(bot2, "fetch_bbo", return_value=(99.5, 100.5)):
                _, pos4, _ = bot2.check_drawdown_guard(info_map, t0)
                self.assertFalse(bot2.state["pending_flatten"])
                self.assertEqual(pos4, {})
                self.assertEqual(sim["pos"], {})
                self.assertEqual(len(sim["orders_sent"]), 4)
                self.assertAlmostEqual(sim["orders_sent"][3][2], 0.05, places=6)
                self.assertTrue(sim["orders_sent"][3][3])
                snap4 = json.loads(Path(cfg["execution"]["ledger_snapshot_path"]).read_text())
                self.assertEqual(snap4["active_positions"], 0)
                self.assertFalse(snap4["pending_flatten"])
                self.assertIsNone(bot2.run_rebalance(True, "2027-01-02T11"))

    def test_issue02_alo_fill_during_cancel_partial_and_cancel_timeout(self):
        """#02: Full fill during cancel sends 0 duplicate orders; partial fill sends only difference; cancel timeout pauses ordering."""
        info_map = {"X": {"mid_px": 100.0, "sz_decimals": 2}}

        # Case A: Full fill happens right before/during cancel -> ZERO second order!
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td, {"execution": {"alo_chase_secs": 30, "alo_reprice_secs": 5}})
            pos_seq = iter([{}, {"X": 1.0}, {"X": 1.0}])
            orders_sent = []

            bot.get_live_account_state = lambda: (1800.0, next(pos_seq))
            bot.info.open_orders.return_value = []
            bot.exchange.cancel.return_value = {"status": "ok"}

            def fake_order(sym, is_buy, sz, px, order_type, reduce_only=False):
                orders_sent.append((sym, is_buy, sz, px, order_type))
                return {"status": "ok", "response": {"data": {"statuses": [{"resting": {"oid": 101}}]}}}

            bot.exchange.order.side_effect = fake_order
            with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)), patch("bot.time.sleep"):
                bot._execute_delta_live({"X": 1.0}, info_map, reduce_only=False)
            self.assertEqual(len(orders_sent), 1, f"Expected 1 order (no duplicate!), got {orders_sent}")

        # Case B: Partial fill (0.4) during cancel -> Phase 2 IOC only orders remaining 0.6!
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td, {"execution": {"alo_chase_secs": 5, "alo_reprice_secs": 5}})
            pos_seq = iter([{}, {"X": 0.4}])
            orders_sent = []
            bot.get_live_account_state = lambda: (1800.0, next(pos_seq))
            bot.info.open_orders.return_value = []
            bot.exchange.cancel.return_value = {"status": "ok"}

            def fake_order(sym, is_buy, sz, px, order_type, reduce_only=False):
                orders_sent.append((sym, is_buy, sz, order_type["limit"]["tif"]))
                if order_type["limit"]["tif"] == "Alo":
                    return {"status": "ok", "response": {"data": {"statuses": [{"resting": {"oid": 202}}]}}}
                return {"status": "ok", "response": {"data": {"statuses": [{"filled": {"totalSz": str(sz), "avgPx": "101.0"}}]}}}

            bot.exchange.order.side_effect = fake_order
            clock = [1000.0]

            def fake_sleep(s):
                clock[0] += s + 1.0

            with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)), patch("bot.time.time", side_effect=lambda: clock[0]), patch("bot.time.sleep", side_effect=fake_sleep):
                bot._execute_delta_live({"X": 1.0}, info_map, reduce_only=False)
            self.assertEqual(len(orders_sent), 2)
            self.assertEqual(orders_sent[0], ("X", True, 1.0, "Alo"))
            self.assertAlmostEqual(orders_sent[1][2], 0.6, places=6)
            self.assertEqual(orders_sent[1][3], "Ioc")

        # Case C: Cancel timeout / order STILL open on exchange -> NEVER places a 2nd same-direction order!
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td, {"execution": {"alo_chase_secs": 15, "alo_reprice_secs": 5}})
            orders_sent = []
            open_book: list[dict] = []
            bot.get_live_account_state = lambda: (1800.0, {})
            bot.exchange.cancel.side_effect = TimeoutError("cancel timeout")
            bot.info.open_orders.side_effect = lambda _a: list(open_book)

            def fake_order(sym, is_buy, sz, px, order_type, reduce_only=False):
                orders_sent.append((sym, is_buy, sz, order_type["limit"]["tif"]))
                open_book.append({"coin": sym, "oid": 303})
                return {"status": "ok", "response": {"data": {"statuses": [{"resting": {"oid": 303}}]}}}

            bot.exchange.order.side_effect = fake_order
            clock = [1000.0]

            def fake_sleep(s):
                clock[0] += max(s, 5.0)

            with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)), patch("bot.time.time", side_effect=lambda: clock[0]), patch("bot.time.sleep", side_effect=fake_sleep):
                rep = bot._execute_delta_live({"X": 1.0}, info_map, reduce_only=False, return_report=True)
            self.assertEqual(len(orders_sent), 1, f"Must NOT place 2nd order while oid 303 is still open: {orders_sent}")
            self.assertIn("X", rep["uncertain_syms"])

    def test_issue05_live_initial_peak_decoupled_from_sizing_base(self):
        """#05: Fresh live accounts with $1,500 / $1,550 / $1,800 never false-halt; real -$250 triggers; restart keeps peak."""
        t0 = datetime(2027, 1, 2, 10, 0, tzinfo=timezone.utc)
        for start_eq in (1500.0, 1550.0, 1800.0):
            with tempfile.TemporaryDirectory() as td:
                bot, _ = self._make_live_bot(td)
                bot.info.user_state.return_value = {
                    "marginSummary": {"accountValue": str(start_eq)},
                    "assetPositions": [],
                }
                bot.info.open_orders.return_value = []
                eq, _, killed = bot.check_drawdown_guard({}, t0)
                self.assertEqual(eq, start_eq)
                self.assertFalse(killed, f"Fresh live account at ${start_eq} must NOT false-halt!")
                self.assertFalse(bot.state["halted"])
                self.assertAlmostEqual(bot.state["initial_equity_usd"], start_eq, places=2)
                self.assertAlmostEqual(bot.state["peak_equity_usd"], start_eq, places=2)

                # Rise +$100 then restart -> peak must NOT reset downward!
                bot.info.user_state.return_value = {
                    "marginSummary": {"accountValue": str(start_eq + 100.0)},
                    "assetPositions": [],
                }
                bot.check_drawdown_guard({}, t0)
                self.assertAlmostEqual(bot.state["peak_equity_usd"], start_eq + 100.0, places=2)

                bot2, _ = self._make_live_bot(td)
                bot2.info.user_state.return_value = {
                    "marginSummary": {"accountValue": str(start_eq)},
                    "assetPositions": [],
                }
                bot2.info.open_orders.return_value = []
                _, _, killed2 = bot2.check_drawdown_guard({}, t0)
                self.assertFalse(killed2)
                self.assertAlmostEqual(bot2.state["peak_equity_usd"], start_eq + 100.0, places=2)

                # Real drawdown >= $250 from peak triggers kill-switch!
                bot2.info.user_state.return_value = {
                    "marginSummary": {"accountValue": str(start_eq + 100.0 - 250.0)},
                    "assetPositions": [],
                }
                _, _, killed3 = bot2.check_drawdown_guard({}, t0)
                self.assertTrue(killed3)
                self.assertTrue(bot2.state["halted"])

    def test_issue07_cta_dashboard_live_positions_empty_shadow_missing_and_stale(self):
        """#07: Dashboard must report live per-symbol positions consistently across portal & detail, flag missing details, and detect stale snapshots."""
        now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        stale_iso = datetime(2026, 1, 1, 0, 0, tzinfo=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

        with tempfile.TemporaryDirectory() as td:
            st_p = Path(td) / "state.json"
            ld_p = Path(td) / "ledger.json"
            rb_p = Path(td) / "rebal.jsonl"
            rb_p.write_text("")

            with patch.object(cta_dash, "STATE_PATH", st_p), \
                 patch.object(cta_dash, "LEDGER_PATH", ld_p), \
                 patch.object(cta_dash, "REBAL_PATH", rb_p), \
                 patch.object(cta_dash, "_read_service_status", return_value={"active": True, "memory_mb": 12.0}), \
                 patch.object(cta_dash, "_fetch_hl_mids", return_value={"X": 105.0}):

                # 1. Live with positions
                st_p.write_text(json.dumps({"mode": "live", "halted": False, "virtual_positions": {}, "initial_equity_usd": 1500.0, "peak_equity_usd": 1520.0, "updated_at": now_iso}))
                ld_p.write_text(json.dumps({
                    "mode": "live", "halted": False, "equity_usd": 1520.0, "initial_equity_usd": 1500.0,
                    "peak_equity_usd": 1520.0, "active_positions": 1, "positions_available": True,
                    "gross_notional_usd": 100.0, "net_notional_usd": 100.0, "ts_utc": now_iso,
                    "positions": [{"symbol": "X", "role": "TS趋势", "side": "LONG", "qty": 1.0, "entry_px": 100.0, "live_px": 100.0, "notional_usd": 100.0, "upnl_usd": 0.0, "ret_pct": 0.0}],
                }))
                detail = cta_dash._build_state(portal=False)
                portal = cta_dash._build_state(portal=True)
                self.assertEqual(portal["active_positions"], 1)
                self.assertEqual(detail["active_positions"], 1)
                self.assertTrue(detail["positions_available"])
                self.assertEqual(len(detail["positions"]), 1)
                self.assertEqual(detail["positions"][0]["symbol"], "X")
                self.assertAlmostEqual(detail["positions"][0]["upnl_usd"], 5.0, places=2)
                self.assertFalse(detail["snapshot_stale"])

                # 2. Live empty
                ld_p.write_text(json.dumps({
                    "mode": "live", "halted": False, "equity_usd": 1500.0, "initial_equity_usd": 1500.0,
                    "peak_equity_usd": 1500.0, "active_positions": 0, "positions_available": True,
                    "gross_notional_usd": 0.0, "net_notional_usd": 0.0, "ts_utc": now_iso, "positions": [],
                }))
                detail_empty = cta_dash._build_state(portal=False)
                self.assertEqual(detail_empty["active_positions"], 0)
                self.assertEqual(detail_empty["positions"], [])
                self.assertTrue(detail_empty["positions_available"])

                # 3. Legacy live snapshot missing `positions` list while gross_notional > 0 -> explicitly marked unavailable!
                ld_p.write_text(json.dumps({
                    "mode": "live", "halted": False, "equity_usd": 1500.0,
                    "peak_equity_usd": 1500.0, "active_positions": 1,
                    "gross_notional_usd": 100.0, "net_notional_usd": 100.0, "ts_utc": now_iso,
                }))
                detail_missing = cta_dash._build_state(portal=False)
                portal_missing = cta_dash._build_state(portal=True)
                self.assertFalse(detail_missing["positions_available"])
                self.assertFalse(portal_missing["positions_available"])
                self.assertEqual(detail_missing["active_positions"], 1)

                # 4. Shadow mode
                st_p.write_text(json.dumps({
                    "mode": "dry_run", "halted": False, "virtual_cash_usd": 1800.0,
                    "virtual_positions": {"X": {"qty": 1.0, "entry_px": 100.0}},
                    "peak_equity_usd": 1805.0, "updated_at": now_iso,
                }))
                ld_p.write_text(json.dumps({"mode": "dry_run", "active_positions": 1, "ts_utc": now_iso}))
                detail_shadow = cta_dash._build_state(portal=False)
                self.assertEqual(detail_shadow["active_positions"], 1)
                self.assertTrue(detail_shadow["positions_available"])
                self.assertEqual(detail_shadow["positions"][0]["symbol"], "X")

                # 5. Stale snapshot
                ld_p.write_text(json.dumps({
                    "mode": "live", "halted": False, "equity_usd": 1500.0, "active_positions": 0,
                    "positions_available": True, "positions": [], "ts_utc": stale_iso,
                }))
                detail_stale = cta_dash._build_state(portal=False)
                self.assertTrue(detail_stale["snapshot_stale"])

    def test_issue01ab_cancel_fill_unknown_account_and_missing_positions(self):
        """#01a/#01b: Failed post-flatten account verification or missing `assetPositions` must NEVER clear pending_flatten."""
        info_map = {"X": {"mid_px": 100.0, "sz_decimals": 2}}
        t0 = datetime(2027, 1, 2, 10, 0, tzinfo=timezone.utc)
        t1 = datetime(2027, 1, 2, 10, 5, tzinfo=timezone.utc)

        def acct(q):
            return {
                "marginSummary": {"accountValue": "1540"},
                "assetPositions": [{"position": {"coin": "X", "szi": str(q), "entryPx": "100"}}] if q else [],
            }

        # 01a: Cancel race fills order while post-cancel user_state times out -> MUST keep pending_flatten=True & flatten next check!
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td)
            bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
            order = {"coin": "X", "oid": 7}
            oo_seq = iter([[order], [order]])
            bot.info.open_orders.side_effect = lambda _a: next(oo_seq, [])
            bot.exchange.cancel.side_effect = TimeoutError("order filled while cancelling")
            bot.info.user_state.side_effect = [
                acct(0),
                TimeoutError("post cancel account unavailable"),
                acct(1),
                acct(0),
            ]
            bot.exchange.order.return_value = {
                "status": "ok",
                "response": {"data": {"statuses": [{"filled": {"totalSz": "1.0", "avgPx": "100.0"}}]}},
            }
            with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)):
                bot.check_drawdown_guard(info_map, t0)
                self.assertTrue(bot.state["pending_flatten"])
                _, p2, _ = bot.check_drawdown_guard(info_map, t1)
                self.assertEqual(bot.exchange.order.call_count, 1)
                self.assertFalse(bot.state["pending_flatten"])
                self.assertEqual(p2, {})

        # 01b: Missing `assetPositions` after IOC rejection -> raises & keeps pending_flatten=True!
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td)
            bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
            bot.info.open_orders.return_value = []
            bot.exchange.order.return_value = {
                "status": "ok",
                "response": {"data": {"statuses": [{"error": "rejected"}]}},
            }
            bot.info.user_state.side_effect = [
                acct(1),
                {"marginSummary": {"accountValue": "1540"}},
                acct(1),
                acct(1),
            ]
            with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)):
                bot.check_drawdown_guard(info_map, t0)
                self.assertTrue(bot.state["pending_flatten"])
                bot.check_drawdown_guard(info_map, t1)
                self.assertTrue(bot.state["pending_flatten"])
                self.assertEqual(bot.exchange.order.call_count, 2)

    def test_issue02_existing_live_order_blocks_duplicate_first_order(self):
        """#02: Pre-existing uncancellable open order on target symbol must block placing any duplicate first order."""
        info_map = {"X": {"mid_px": 100.0, "sz_decimals": 2}}
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td)
            bot.get_live_account_state = lambda: (1800.0, {})
            oo = [{"coin": "X", "oid": 5, "side": "B", "sz": "1"}]
            bot.info.open_orders.side_effect = lambda _a: list(oo)
            bot.exchange.cancel.side_effect = TimeoutError("old order still open")
            calls = []

            def fake_order(*args, **kw):
                calls.append(args)
                return {"status": "ok", "response": {"data": {"statuses": [{"resting": {"oid": 6}}]}}}

            bot.exchange.order.side_effect = fake_order
            t = [1000.0]
            with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)), \
                 patch("bot.time.time", side_effect=lambda: t[0]), \
                 patch("bot.time.sleep", side_effect=lambda s: t.__setitem__(0, t[0] + 200)):
                rep = bot._execute_delta_live({"X": 1.0}, info_map, return_report=True)
            self.assertEqual(calls, [], f"Must NOT place order while prior oid=5 is open: {calls}")
            self.assertIn("X", rep["uncertain_syms"])

    def test_issue01cd_02b_halted_daemon_restart_null_open_orders_and_rebalance_preflight_fill(self):
        """#01c/#01d/#02b: Halted daemon startup reuses guard cleanly; open_orders=None stays pending; preflight fills never overshoot rebalance target."""
        from types import SimpleNamespace

        info_map = {"X": {"mid_px": 100.0, "sz_decimals": 2}}
        t0 = datetime(2027, 1, 2, 10, 0, tzinfo=timezone.utc)

        # 01c: Halted daemon with pending_flatten=False enters monitoring loop cleanly without NameError
        class _EndLoop(BaseException):
            pass

        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td)
            bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0, halted=True, pending_flatten=False)
            bot._save_state()
            bot2, _ = self._make_live_bot(td)
            bot2.info.open_orders.return_value = []
            bot2.info.user_state.return_value = {"marginSummary": {"accountValue": "1540"}, "assetPositions": []}
            bot2.fetch_meta_and_ctxs = lambda: (info_map, ["X"])
            with patch("bot.signal.signal"), patch("bot.time.sleep", side_effect=_EndLoop):
                with self.assertRaises(_EndLoop):
                    bot2.run_daemon()
            self.assertTrue(bot2.state["halted"])
            self.assertFalse(bot2.state["pending_flatten"])

        # 01d: open_orders returning None must be treated as invalid/unknown and keep pending_flatten=True
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td)
            bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
            bot.info.user_state.return_value = {"marginSummary": {"accountValue": "1540"}, "assetPositions": []}
            bot.info.open_orders.return_value = None
            bot.check_drawdown_guard(info_map, t0)
            self.assertTrue(bot.state["halted"])
            self.assertTrue(bot.state["pending_flatten"])

        # 02b: Rebalance with old order filling 1.0 / 0.4 / 0.0 during preflight cancel must end at exact net pos 1.0
        for filled, exp_new_sizes in ((1.0, []), (0.4, [0.6]), (0.0, [1.0])):
            with tempfile.TemporaryDirectory() as td:
                bot, _ = self._make_live_bot(td)
                bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
                bot.fetch_meta_and_ctxs = lambda: (info_map, ["X"])
                bot.fetch_candles_universe = lambda *a: {}
                pos = 0.0
                book = [{"coin": "X", "oid": 123, "side": "B", "sz": "1"}]
                bot.get_live_account_state = lambda: (1800.0, {"X": pos} if abs(pos) > 1e-12 else {})
                bot.info.open_orders.side_effect = lambda _a: list(book)

                def cancel(_sym, oid):
                    nonlocal pos
                    for o in book.copy():
                        if o["oid"] == oid:
                            if oid == 123:
                                pos += filled
                            book.remove(o)
                    return {"status": "ok"}

                bot.exchange.cancel.side_effect = cancel

                def order(sym, buy, sz, px, order_type, **kw):
                    nonlocal pos
                    if order_type["limit"]["tif"] == "Alo":
                        book.append({"coin": sym, "oid": 456, "side": "B" if buy else "S", "sz": str(sz)})
                        return {"status": "ok", "response": {"data": {"statuses": [{"resting": {"oid": 456}}]}}}
                    pos += sz if buy else -sz
                    return {"status": "ok", "response": {"data": {"statuses": [{"filled": {"totalSz": str(sz), "avgPx": str(px)}}]}}}

                clock = 1000.0

                def advance(sec):
                    nonlocal pos, clock
                    clock += sec
                    for o in book.copy():
                        if o["oid"] == 456:
                            pos += float(o["sz"]) * (1 if o["side"] == "B" else -1)
                            book.remove(o)

                bot.exchange.order.side_effect = order
                plan = SimpleNamespace(
                    w_net={"X": 100.0 / 1800.0}, last_close={}, new_longs=["X"],
                    new_shorts=[], eligible_symbols=["X"], gross_lev=100.0 / 1800.0, net_lev=100.0 / 1800.0,
                )
                with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)), \
                     patch("bot.compute_signals_and_targets", return_value=plan), \
                     patch("bot.time.time", side_effect=lambda: clock), \
                     patch("bot.time.sleep", side_effect=advance):
                    bot.run_rebalance(True, "test")
                new_sizes = [round(c.args[2], 6) for c in bot.exchange.order.call_args_list]
                self.assertEqual(new_sizes, exp_new_sizes, f"filled={filled}")
                self.assertAlmostEqual(pos, 1.0, places=6, msg=f"filled={filled}")
                self.assertEqual(book, [])

    def test_issue02c_rebalance_cancels_leftover_orders_even_with_zero_delta(self):
        """#02c: Rebalance MUST sweep & cancel leftover open orders even when target == cur_pos (0.0 or 1.0), and flatten if cancel triggers a fill."""
        from types import SimpleNamespace

        info_map = {"X": {"mid_px": 100.0, "sz_decimals": 2}}

        for target in (0.0, 1.0):
            with tempfile.TemporaryDirectory() as td:
                bot, _ = self._make_live_bot(td)
                bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
                bot.fetch_meta_and_ctxs = lambda: (info_map, ["X"])
                bot.fetch_candles_universe = lambda *a: {}
                bot.get_live_account_state = lambda: (1800.0, {"X": target} if target else {})
                book = [{"coin": "X", "oid": 123, "side": "B", "sz": "1"}]
                bot.info.open_orders.side_effect = lambda _a: list(book)

                def cancel(sym, oid):
                    if sym == "X" and oid == 123:
                        book.clear()
                    return {"status": "ok"}

                bot.exchange.cancel.side_effect = cancel
                plan = SimpleNamespace(
                    w_net={"X": 100.0 / 1800.0} if target else {},
                    last_close={},
                    new_longs=["X"] if target else [],
                    new_shorts=[],
                    eligible_symbols=["X"],
                    gross_lev=target * 100.0 / 1800.0,
                    net_lev=target * 100.0 / 1800.0,
                )
                with patch("bot.compute_signals_and_targets", return_value=plan):
                    bot.run_rebalance(True, "test")
                self.assertEqual(book, [], f"target={target}: leftover order must be canceled")
                self.assertEqual(bot.exchange.order.call_count, 0, f"target={target}: must place 0 new orders")
                self.assertGreaterEqual(bot.info.open_orders.call_count, 1)

        # Bonus: leftover buy order fills during pre-flight cancel when target=0.0 -> must flatten back to 0.0!
        with tempfile.TemporaryDirectory() as td:
            bot, _ = self._make_live_bot(td)
            bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
            bot.fetch_meta_and_ctxs = lambda: (info_map, ["X"])
            bot.fetch_candles_universe = lambda *a: {}
            pos = 0.0
            book = [{"coin": "X", "oid": 123, "side": "B", "sz": "1"}]
            bot.get_live_account_state = lambda: (1800.0, {"X": pos} if abs(pos) > 1e-12 else {})
            bot.info.open_orders.side_effect = lambda _a: list(book)

            def cancel_fill(sym, oid):
                nonlocal pos
                if sym == "X" and oid == 123:
                    pos += 1.0
                    book.clear()
                return {"status": "ok"}

            def order_ioc(sym, buy, sz, px, order_type, **kw):
                nonlocal pos
                if order_type["limit"]["tif"] == "Alo":
                    return {"status": "ok", "response": {"data": {"statuses": [{"error": "Post only"}]}}}
                pos += sz if buy else -sz
                return {"status": "ok", "response": {"data": {"statuses": [{"filled": {"totalSz": str(sz), "avgPx": str(px)}}]}}}

            bot.exchange.cancel.side_effect = cancel_fill
            bot.exchange.order.side_effect = order_ioc
            clock = 1000.0

            def adv(sec):
                nonlocal clock
                clock += sec

            plan = SimpleNamespace(
                w_net={}, last_close={}, new_longs=[], new_shorts=[],
                eligible_symbols=["X"], gross_lev=0.0, net_lev=0.0,
            )
            with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)), \
                 patch("bot.compute_signals_and_targets", return_value=plan), \
                 patch("bot.time.time", side_effect=lambda: clock), \
                 patch("bot.time.sleep", side_effect=adv):
                bot.run_rebalance(True, "test-fill-flat")
            self.assertEqual(book, [])
            self.assertAlmostEqual(pos, 0.0, places=6)

    def test_issue01e_rebalance_rechecks_drawdown_guard_after_preflight_cancel(self):
        """#01e: Equity reaching or breaching hard DD threshold after pre-flight cancel must halt & block opening orders."""
        from types import SimpleNamespace

        info_map = {"X": {"mid_px": 100.0, "sz_decimals": 2}}

        for equity in (1551.0, 1550.0, 1540.0):
            with tempfile.TemporaryDirectory() as td:
                bot, _ = self._make_live_bot(td)
                bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
                bot.fetch_meta_and_ctxs = lambda: (info_map, ["X"])
                bot.fetch_candles_universe = lambda *a: {}
                book = [{"coin": "X", "oid": 7, "side": "B", "sz": "1"}]
                bot.info.open_orders.side_effect = lambda _a: list(book)
                pos = 0.0
                bot.get_live_account_state = lambda: (
                    1800.0 if book else equity,
                    {"X": pos} if abs(pos) > 1e-12 else {},
                )

                def cancel(_sym, _oid):
                    book.clear()
                    return {"status": "ok"}

                def order(_sym, buy, sz, px, order_type, **kw):
                    nonlocal pos
                    if order_type["limit"]["tif"] == "Alo":
                        return {"status": "ok", "response": {"data": {"statuses": [{"error": "Post only"}]}}}
                    pos += sz if buy else -sz
                    return {"status": "ok", "response": {"data": {"statuses": [{"filled": {"totalSz": str(sz), "avgPx": str(px)}}]}}}

                bot.exchange.cancel.side_effect = cancel
                bot.exchange.order.side_effect = order
                plan = SimpleNamespace(
                    w_net={"X": 100.0 / 1800.0},
                    last_close={},
                    new_longs=["X"],
                    new_shorts=[],
                    eligible_symbols=["X"],
                    gross_lev=100.0 / 1800.0,
                    net_lev=100.0 / 1800.0,
                )
                with patch.object(bot, "fetch_bbo", return_value=(99.0, 101.0)), \
                     patch("bot.compute_signals_and_targets", return_value=plan):
                    bot.run_rebalance(True, "test")
                self.assertEqual(book, [])
                if equity <= 1550.0:
                    self.assertTrue(bot.state.get("halted"), f"equity={equity}: must halt")
                    self.assertAlmostEqual(pos, 0.0, places=6, msg=f"equity={equity}: must not open")
                    self.assertEqual(bot.exchange.order.call_count, 0)
                else:
                    self.assertFalse(bot.state.get("halted"), f"equity={equity}: must stay active")
                    self.assertAlmostEqual(pos, 1.0, places=6)

    def test_guard_checks_fresh_equity_before_first_order_and_ioc(self):
        from types import SimpleNamespace

        mi = {"X": {"mid_px": 100.0, "sz_decimals": 2}}
        for phase in ("above_limit", "before_first_order", "before_ioc", "after_ioc"):
            with self.subTest(phase=phase), tempfile.TemporaryDirectory() as td:
                bot, _ = self._make_live_bot(td)
                bot.state.update(peak_initialized=True, initial_equity_usd=1800.0, peak_equity_usd=1800.0)
                bot.fetch_bbo = lambda *args: (99.0, 101.0)
                bot.fetch_meta_and_ctxs = lambda: (mi, ["X"])
                bot.fetch_candles_universe = lambda *args: {}
                bot.info.open_orders.return_value = []
                position = 0.0
                equity = 1800.0
                readings = []
                orders = []

                def fetch_signals(*args, **kwargs):
                    nonlocal equity
                    if phase == "before_first_order":
                        equity = 1550.0
                    return SimpleNamespace(
                        w_net={"X": 100 / 1800},
                        last_close={},
                        new_longs=["X"],
                        new_shorts=[],
                        eligible_symbols=["X"],
                        gross_lev=100 / 1800,
                        net_lev=100 / 1800,
                    )

                def account():
                    readings.append(equity)
                    return equity, {"X": position} if position else {}

                def order(symbol, buy, size, px, order_type, **kw):
                    nonlocal position, equity
                    tif = order_type["limit"]["tif"]
                    orders.append((tif, readings[-1], kw.get("reduce_only", False)))
                    if tif == "Alo":
                        equity = 1551.0 if phase in ("above_limit", "after_ioc") else 1550.0
                        return {
                            "status": "ok",
                            "response": {"data": {"statuses": [{"error": "Post only"}]}},
                        }
                    position += size if buy else -size
                    if phase == "after_ioc":
                        equity = 1550.0
                    filled = {"totalSz": str(size), "avgPx": str(px)}
                    return {
                        "status": "ok",
                        "response": {"data": {"statuses": [{"filled": filled}]}},
                    }

                bot.get_live_account_state = account
                bot.exchange.order.side_effect = order
                with patch("bot.compute_signals_and_targets", side_effect=fetch_signals):
                    bot.run_rebalance(True, "test")
                if phase == "above_limit":
                    self.assertFalse(bot.state.get("halted"))
                    self.assertEqual(position, 1)
                else:
                    self.assertFalse(any(eq <= 1550 and not reduce for _, eq, reduce in orders))
                    self.assertTrue(bot.state.get("halted"))
                    self.assertEqual(position, 0)
                    self.assertNotEqual(bot.state.get("last_rebal_slot"), "test")
                    if phase == "after_ioc":
                        self.assertEqual(orders[-1], ("Ioc", 1550.0, True))
                        self.assertFalse(bot.state["pending_flatten"])


if __name__ == "__main__":
    unittest.main()
