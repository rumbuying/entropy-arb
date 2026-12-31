import json
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import server


class SnapshotTests(unittest.TestCase):
    def test_readers_do_not_wait_for_a_rebuild(self):
        cached = dict(ts=time.monotonic() - 3, payload=b"previous", portal=b"small")
        with patch.object(server, "_STATE_PAYLOAD_CACHE", cached), patch.object(server, "build_state") as build:
            self.assertEqual(server.state_payload(), b"previous")
            self.assertEqual(server.state_payload(portal=True), b"small")
            build.assert_not_called()
            build.return_value = dict(carry={}, service={}, us_equity_session="", daily={}, logs_tail=["test"])
            server.state_payload(refresh=True)
            self.assertNotIn("logs_tail", json.loads(server.state_payload(portal=True)))
            self.assertEqual(json.loads(server.state_payload())["logs_tail"], ["test"])
            cached["ts"] -= 15
            server.state_payload()
            self.assertEqual(build.call_count, 2)

    def test_incremental_drawdown_matches_full_recalculation(self):
        with tempfile.TemporaryDirectory() as folder, patch.multiple(
                server, LOGS_DIR=Path(folder), _JSONL_INC_CACHE={}, _EQUITY_CACHE={"sig": None}), patch.object(
                server, "_read_ledger_arb_flows", return_value=[]) as flows:
            path = Path(folder) / "equity.jsonl"
            for i, amount in enumerate((500, 585, 420, 520, 510, 600)):
                venues = {"arcus": amount}
                if i >= 2:
                    venues["bulk"] = 40
                row = dict(ts_us=(i+1)*1000000, venues=venues, total_equity_usd=sum(venues.values()))
                if i == 4:
                    flows.return_value = [(4000000.0, "arcus", 100.0)]
                if i == 5:
                    path.rename(path.with_suffix(".old"))
                with path.open("a") as f:
                    print(json.dumps(row), file=f)
                actual = server.parse_equity()
                with patch.object(server, "_EQUITY_CACHE", {"sig": None}):
                    self.assertEqual(actual, server.parse_equity())

    def test_ops_reads_units_by_id_and_retries_only_missing_units(self):
        raw = "ActiveState=inactive\nId=b.service\n\nId=a.service\nActiveState=active\nMainPID=12345\n"
        units = ["a.service", "b.service", "c.service"]
        with patch.object(server.subprocess, "check_output", side_effect=[raw, "ActiveState=failed"]) as probe:
            reports = server._unit_reports(units)
            states = [server.read_unit_status(u, reports.get(u)) for u in units]
        self.assertEqual([s["state"] for s in states], ["active", "inactive", "failed"])
        self.assertEqual(states[0]["pid"], 12345)
        self.assertEqual(probe.call_count, 2)
        self.assertIn("c.service", probe.call_args.args[0])

    def test_read_basis_observer_missing_snapshot_and_ledger_diffs(self):
        with tempfile.TemporaryDirectory() as folder, patch.multiple(
            server,
            LOGS_DIR=Path(folder),
            _JSONL_INC_CACHE={},
            _BASIS_CACHE={"sig": None, "data": None},
        ):
            empty = server.read_basis_observer({"carry": {"basis": {"mode": "off"}}})
            self.assertEqual(empty["mode"], "off")
            self.assertEqual(empty["ledger_diff_summary"]["close_count"], 0)

            snap_path = Path(folder) / "basis_observer_state.json"
            snap_path.write_text(
                json.dumps(
                    {
                        "mode": "observe",
                        "config_digest": "abcdef0123456789",
                        "updated_ts_us": 1_766_600_000_000_000,
                        "observe_interval_ms": 1000,
                        "history_groups": 3,
                        "history_samples": 120,
                        "observation_ticks": 42,
                        "last_guard_detect_gap_sec": 15.0,
                        "max_guard_detect_gap_sec": 15.4,
                        "sink": {"events_written": 100, "ledger_written": 2, "write_errors": 0},
                        "active_exit_views": [],
                        "recent_entry_views": [],
                        "ledger_positions": [],
                        "recent_legacy_diffs": [],
                    }
                ),
                encoding="utf-8",
            )
            ledger_path = Path(folder) / "basis_ledger.jsonl"
            ledger_path.write_text(
                json.dumps(
                    {
                        "event_kind": "close_legacy_diff",
                        "payload": {
                            "position_id": "pos-xten",
                            "symbol": "XTEN",
                            "close_ts_us": 1_766_600_100_000_000,
                            "matched_qty": 200.0,
                            "legacy_basis_net_usd": 0.0846,
                            "ledger_basis_net_usd": 0.0819,
                            "basis_diff_usd": -0.0027,
                            "legacy_total_pnl_usd": 0.0942,
                            "ledger_total_pnl_usd": 0.0915,
                            "total_diff_usd": -0.0027,
                            "fee_source": "estimated",
                            "funding_source": "estimated",
                            "status": "estimated",
                        },
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            obs = server.read_basis_observer({"carry": {"basis": {"mode": "observe"}}})
            self.assertEqual(obs["mode"], "observe")
            self.assertEqual(obs["observation_ticks"], 42)
            self.assertAlmostEqual(obs["last_guard_detect_gap_sec"], 15.0)
            self.assertEqual(obs["ledger_diff_summary"]["close_count"], 1)
            self.assertAlmostEqual(obs["ledger_diff_summary"]["basis_diff_usd"], -0.0027, places=6)
            self.assertEqual(len(obs["recent_legacy_diffs"]), 1)
            self.assertEqual(obs["recent_legacy_diffs"][0]["symbol"], "XTEN")

    def test_read_basis_observer_exit_live_stats_and_close_reason_label(self):
        with tempfile.TemporaryDirectory() as folder, patch.multiple(
            server,
            LOGS_DIR=Path(folder),
            _JSONL_INC_CACHE={},
            _BASIS_CACHE={"sig": None, "data": None},
            _TRADES_CACHE={"sig": None, "data": None},
        ):
            snap_path = Path(folder) / "basis_observer_state.json"
            snap_path.write_text(
                json.dumps(
                    {
                        "mode": "exit_live",
                        "config_digest": "1122334455667788",
                        "updated_ts_us": 1_766_600_200_000_000,
                        "observe_interval_ms": 1000,
                        "history_groups": 5,
                        "history_samples": 300,
                        "observation_ticks": 99,
                        "live_exit_stats": {
                            "triggered": 4,
                            "filled_full": 2,
                            "filled_partial": 1,
                            "unfilled_maker": 1,
                            "skipped_busy": 0,
                            "skipped_stale": 0,
                            "skipped_rate_limit": 0,
                            "last_exit_symbol": "KIOXIA",
                            "last_exit_ts_us": 1_766_600_190_000_000,
                            "last_exit_tier": "100pct",
                        },
                    }
                ),
                encoding="utf-8",
            )
            obs = server.read_basis_observer({"carry": {"basis": {"mode": "exit_live"}}})
            self.assertEqual(obs["mode"], "exit_live")
            self.assertEqual(obs["live_exit_stats"]["triggered"], 4)
            self.assertEqual(obs["live_exit_stats"]["filled_full"], 2)
            self.assertEqual(obs["live_exit_stats"]["filled_partial"], 1)
            self.assertEqual(obs["live_exit_stats"]["last_exit_symbol"], "KIOXIA")

            trades_path = Path(folder) / "trades.jsonl"
            trades_path.write_text(
                json.dumps(
                    {
                        "ts_us": 1_766_600_190_000_000,
                        "symbol": "KIOXIA",
                        "maker_venue": "popdex",
                        "hedge_venue": "lighter-main",
                        "maker_side": "Buy",
                        "hedge_side": "Sell",
                        "qty": 5.0,
                        "maker_px": 50.0,
                        "hedge_px": 50.1,
                        "maker_fee_usd": 0.0,
                        "hedge_fee_usd": 0.05,
                        "gross_edge_bps": 18.0,
                        "net_edge_bps": 15.0,
                        "hedge_ok": True,
                        "hedge_err": "CARRY_CLOSE(basis_convergence_tp:maker)",
                        "realized_pnl_usd": 0.45,
                        "realized_funding_usd": 0.08,
                        "realized_basis_net_usd": 0.37,
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            tr_sum, _, _ = server.parse_trades_and_markouts()
            self.assertEqual(tr_sum["recent"][0]["action_detail"], "基差收敛止盈·maker")
