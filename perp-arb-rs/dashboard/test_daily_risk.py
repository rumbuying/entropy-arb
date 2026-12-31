import json
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import server


class DailyRiskTest(unittest.TestCase):
    def test_restart_transfer_and_unavailable_ledger(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ledger = root / "ledger.sqlite3"
            now = server.datetime.now(server.CST_TZ)
            ts = int(now.replace(hour=1, minute=0).timestamp() * 1e6)
            venues = {"arcus": 650, "hl-main": 0, "entropy-io": 500, "backpack": 20}
            rows = []
            for i, arcus in enumerate((650, 750, 714)):
                values = dict(venues, arcus=arcus)
                rows.append(json.dumps(dict(ts_us=ts + 1_000_000*i, venues=values,
                                            total_equity_usd=sum(values.values()))))
            (root / "equity.jsonl").write_text("\n".join(rows) + "\n")
            with sqlite3.connect(ledger) as db:
                db.execute("CREATE TABLE cash_flows(ts_ms, flow_type, category, venue, amount_usd, date_cst)")
                db.execute("INSERT INTO cash_flows VALUES (?, 'deposit', 'arb', 'arcus', 100, ?)",
                           (ts // 1000 + 1000, now.strftime("%Y-%m-%d")))
            db.close()
            with patch.multiple(server, LOGS_DIR=root, LEDGER_DB_PATH=ledger,
                                BASELINES_PATH=root / "daily_baselines.json", _DAILY_CACHE={}):
                signature = server._publish_risk_basis(None)
                target = root / "daily_risk_basis.json"
                basis = json.loads(target.read_text())
                self.assertEqual(basis["open_venues"]["arcus"], 650)
                self.assertEqual(basis["venue_deposits"], {"arcus": 100})
                self.assertNotIn("hl-main", basis["open_venues"])
                equity = {"current_total_usd": 1234, "venues": {"arcus": {"current": 714}}}
                self.assertEqual(server.parse_daily_summary(equity)["pnl_usd"], -36)
                self.assertEqual(server._publish_risk_basis(None), signature)
                ledger.unlink()
                with self.assertRaises(FileNotFoundError):
                    server._publish_risk_basis(signature)
                self.assertEqual(json.loads(target.read_text()), basis)

    def test_daily_open_chains_from_previous_day_close(self):
        """Matches entropy-ledger continuous close->open chaining so 00:00:00 funding isn't dropped."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            now = server.datetime.now(server.CST_TZ)
            midnight = now.replace(hour=0, minute=0, second=0, microsecond=0)
            prev_ts_us = int((midnight.timestamp() - 14.0) * 1e6)   # 23:59:46 yesterday
            today_ts_us = int((midnight.timestamp() + 2.0) * 1e6)   # 00:00:02 today (+$0.65 midnight funding)
            rows = [
                json.dumps(dict(
                    ts_us=prev_ts_us,
                    venues={"arcus": 819.60, "entropy-io": 1176.00, "bulk": 591.00},
                    total_equity_usd=2586.60,
                )),
                json.dumps(dict(
                    ts_us=today_ts_us,
                    venues={"arcus": 819.90, "entropy-io": 1176.10, "bulk": 591.25},
                    total_equity_usd=2587.25,
                )),
            ]
            (root / "equity.jsonl").write_text("\n".join(rows) + "\n")
            with patch.multiple(
                server,
                LOGS_DIR=root,
                LEDGER_DB_PATH=root / "missing.sqlite3",
                BASELINES_PATH=root / "daily_baselines.json",
                _DAILY_CACHE={},
            ):
                equity = {
                    "current_total_usd": 2588.00,
                    "venues": {
                        "arcus": {"current": 820.10},
                        "entropy-io": {"current": 1176.40},
                        "bulk": {"current": 591.50},
                    },
                }
                daily = server.parse_daily_summary(equity)
                self.assertAlmostEqual(daily["open_total_usd"], 2586.60, places=4)
                self.assertAlmostEqual(daily["pnl_usd"], 1.40, places=4)
                self.assertLess(daily["open_ts"], midnight.timestamp())
                self.assertEqual(daily["series"][0][2], 0.0)

    def test_daily_fees_aggregate_open_close_sniper_and_dedup_archives(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "archive-run1"
            archive.mkdir()
            now = server.datetime.now(server.CST_TZ)
            ts_open = int(now.replace(hour=1, minute=0, second=0, microsecond=0).timestamp() * 1e6)
            ts_close = ts_open + 60_000_000
            ts_sniper = ts_open + 120_000_000
            ts_prev = int((now.replace(hour=0, minute=0, second=0, microsecond=0).timestamp() - 60) * 1e6)

            open_row = {
                "ts_us": ts_open, "symbol": "AVAX", "qty": 10.0, "maker_px": 20.0,
                "maker_fee_usd": 0.05, "hedge_fee_usd": 0.12,
                "hedge_ok": True, "hedge_err": "CARRY_OPEN(maker) apr=+45.0%",
            }
            close_row = {
                "ts_us": ts_close, "symbol": "AVAX", "qty": 10.0, "maker_px": 20.1,
                "maker_fee_usd": 0.03, "hedge_fee_usd": 0.10,
                "hedge_ok": True, "hedge_err": "CARRY_CLOSE(low_apr_take_profit:maker)",
            }
            sniper_row = {
                "ts_us": ts_sniper, "symbol": "NVDA", "qty": 1.0, "maker_px": 150.0,
                "maker_fee_usd": 0.0, "hedge_fee_usd": 0.02,
                "hedge_ok": True, "hedge_err": None,
            }
            prev_day_row = {
                "ts_us": ts_prev, "symbol": "BTC", "qty": 0.1, "maker_px": 90000.0,
                "maker_fee_usd": 5.0, "hedge_fee_usd": 5.0,
                "hedge_ok": True, "hedge_err": "CARRY_OPEN(taker) apr=+30.0%",
            }
            (root / "trades.jsonl").write_text(
                "\n".join(json.dumps(r) for r in (prev_day_row, open_row, close_row, sniper_row)) + "\n",
                encoding="utf-8",
            )
            # Overlapping archive record must be deduplicated cleanly
            (archive / "trades.jsonl").write_text(json.dumps(open_row) + "\n", encoding="utf-8")

            with patch.multiple(
                server,
                LOGS_DIR=root,
                LEDGER_DB_PATH=root / "missing.sqlite3",
                BASELINES_PATH=root / "daily_baselines.json",
                _DAILY_CACHE={},
                _JSONL_INC_CACHE={},
            ):
                daily = server.parse_daily_summary({})
                self.assertEqual(daily["trades_total"], 3)
                self.assertEqual(daily["trades_ok"], 3)
                self.assertAlmostEqual(daily["open_fees_usd"], 0.17, places=4)
                self.assertAlmostEqual(daily["close_fees_usd"], 0.13, places=4)
                self.assertAlmostEqual(daily["sniper_fees_usd"], 0.02, places=4)
                self.assertAlmostEqual(daily["fees_usd"], 0.32, places=4)

                portal = server._portal_state({
                    "service": {},
                    "us_equity_session": "closed",
                    "health": {},
                    "daily": daily,
                    "carry": {},
                })
                self.assertAlmostEqual(portal["daily"]["fees_usd"], 0.32, places=4)
