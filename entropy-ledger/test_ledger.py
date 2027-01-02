#!/usr/bin/env python3
"""Comprehensive accounting & aggregation unit tests for entropy-ledger."""
from __future__ import annotations

import csv
import io
import json
import sqlite3
import tempfile
import time
import unittest
from datetime import datetime
from pathlib import Path
from zoneinfo import ZoneInfo

from ledger_store import LedgerStore

CST = ZoneInfo("Asia/Shanghai")


def cst_ms(date_str: str, h: int = 12, m: int = 0) -> int:
    dt = datetime.strptime(date_str, "%Y-%m-%d").replace(hour=h, minute=m, tzinfo=CST)
    return int(dt.timestamp() * 1000)


class TestLedgerAccounting(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.arb_dir = root / "arb_logs"
        self.arb_dir.mkdir()
        self.vol_db = root / "vol.sqlite3"
        self.grid_db = root / "grid.sqlite3"
        self.ledger_db = root / "ledger.sqlite3"

        # Seed minimal vol DB schema
        vconn = sqlite3.connect(self.vol_db)
        vconn.execute(
            """
            CREATE TABLE cycles (
                cycle_id TEXT PRIMARY KEY,
                phase TEXT NOT NULL,
                started_ts_ms INTEGER NOT NULL,
                settled_ts_ms INTEGER,
                record_json TEXT NOT NULL
            )
            """
        )
        vconn.commit()
        vconn.close()

        # Seed minimal grid DB schema
        gconn = sqlite3.connect(self.grid_db)
        gconn.executescript(
            """
            CREATE TABLE fills (
                fill_id TEXT PRIMARY KEY,
                grid_id TEXT,
                venue TEXT,
                symbol TEXT,
                order_id TEXT,
                side TEXT,
                price REAL,
                qty REAL,
                fee_usd REAL,
                is_maker INTEGER,
                ts_ms INTEGER
            );
            CREATE TABLE funding_payments (
                payment_id TEXT PRIMARY KEY,
                grid_id TEXT,
                venue TEXT,
                symbol TEXT,
                amount_usd REAL,
                ts_ms INTEGER
            );
            CREATE TABLE equity_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                venue TEXT,
                equity_usd REAL,
                free_margin_usd REAL,
                margin_used_usd REAL,
                ts_ms INTEGER
            );
            """
        )
        gconn.commit()
        gconn.close()

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def _new_store(self) -> LedgerStore:
        return LedgerStore(
            db_path=self.ledger_db,
            arb_logs_dir=self.arb_dir,
            vol_db_path=self.vol_db,
            grid_db_path=self.grid_db,
            enable_kline_fetch=False,
        )

    def _write_arb_equity(self, records: list[dict]) -> None:
        with open(self.arb_dir / "equity.jsonl", "w", encoding="utf-8") as fh:
            for r in records:
                fh.write(json.dumps(r) + "\n")

    def test_midday_venue_onboarding_no_fake_pnl_and_multiperiod_rollup(self) -> None:
        """Venue joining mid-day must not produce fake PnL; day/month/year rollups must match."""
        self._write_arb_equity([
            # 2025-12-31: 2 venues, +$10 PnL
            {"ts_us": cst_ms("2025-12-31", 9) * 1000, "venues": {"arcus": 500.0, "entropy-io": 500.0}},
            {"ts_us": cst_ms("2025-12-31", 23) * 1000, "venues": {"arcus": 506.0, "entropy-io": 504.0}},
            # 2026-01-01: lighter-main onboards mid-day with $400 -> must NOT be counted as PnL!
            # Real PnL on 2026-01-01: arcus +$4, entropy-io -$1, lighter-main +$2 => +$5
            {"ts_us": cst_ms("2026-01-01", 8) * 1000, "venues": {"arcus": 507.0, "entropy-io": 503.0}},
            {"ts_us": cst_ms("2026-01-01", 14) * 1000, "venues": {"arcus": 508.0, "entropy-io": 503.0, "lighter-main": 400.0}},
            {"ts_us": cst_ms("2026-01-01", 22) * 1000, "venues": {"arcus": 510.0, "entropy-io": 503.0, "lighter-main": 402.0}},
            # 2026-01-02: -$3 PnL
            {"ts_us": cst_ms("2026-01-02", 20) * 1000, "venues": {"arcus": 508.0, "entropy-io": 502.0, "lighter-main": 402.0}},
            # 2026-02-01: +$8 PnL
            {"ts_us": cst_ms("2026-02-01", 20) * 1000, "venues": {"arcus": 513.0, "entropy-io": 505.0, "lighter-main": 402.0}},
        ])
        st = self._new_store()
        st.rebuild_daily_ledger()

        day = st.query_periods("day")
        by_d = {r["period"]: r["categories"] for r in day["periods"]}
        self.assertAlmostEqual(by_d["2025-12-31"]["arb"]["pnl_usd"], 10.0, places=4)
        self.assertAlmostEqual(by_d["2026-01-01"]["arb"]["pnl_usd"], 5.0, places=4)
        self.assertAlmostEqual(by_d["2026-01-02"]["arb"]["pnl_usd"], -3.0, places=4)
        self.assertAlmostEqual(by_d["2026-02-01"]["arb"]["pnl_usd"], 8.0, places=4)
        # Portfolio matches arb identically
        self.assertAlmostEqual(by_d["2026-01-01"]["portfolio"]["pnl_usd"], 5.0, places=4)

        # Monthly rollup
        mon = st.query_periods("month")
        by_m = {r["period"]: r["categories"] for r in mon["periods"]}
        self.assertAlmostEqual(by_m["2025-12"]["portfolio"]["pnl_usd"], 10.0, places=4)
        self.assertAlmostEqual(by_m["2026-01"]["portfolio"]["pnl_usd"], 2.0, places=4)  # +5 - 3
        self.assertAlmostEqual(by_m["2026-02"]["portfolio"]["pnl_usd"], 8.0, places=4)

        # Yearly rollup
        yr = st.query_periods("year")
        by_y = {r["period"]: r["categories"] for r in yr["periods"]}
        self.assertAlmostEqual(by_y["2025"]["portfolio"]["pnl_usd"], 10.0, places=4)
        self.assertAlmostEqual(by_y["2026"]["portfolio"]["pnl_usd"], 10.0, places=4)  # +5 - 3 + 8
        self.assertAlmostEqual(yr["totals"]["portfolio"]["pnl_usd"], 20.0, places=4)
        # Max drawdown on daily series: peak +15 -> +12 => $3 drawdown
        self.assertAlmostEqual(day["totals"]["portfolio"]["max_drawdown_usd"], 3.0, places=4)

        # CSV export sanity
        csv_txt = st.export_csv("month")
        rows = list(csv.DictReader(io.StringIO(csv_txt)))
        self.assertEqual([r["period"] for r in rows], ["2025-12", "2026-01", "2026-02"])
        self.assertAlmostEqual(float(rows[1]["portfolio_pnl_usd"]), 2.0, places=4)

    def test_deposits_withdrawals_adjustments_and_cleanup(self) -> None:
        """Deposits must NOT inflate PnL; adjustments MUST add to category & portfolio; delete cleans stale dates."""
        self._write_arb_equity([
            # Day 1: equity jumps +$510 because of $500 deposit + $10 trading profit
            {"ts_us": cst_ms("2026-03-01", 8) * 1000, "venues": {"arcus": 500.0, "entropy-io": 500.0}},
            {"ts_us": cst_ms("2026-03-01", 20) * 1000, "venues": {"arcus": 1006.0, "entropy-io": 504.0}},
            # Day 2: equity drops -$195 because of $200 withdrawal + $5 trading profit
            {"ts_us": cst_ms("2026-03-02", 20) * 1000, "venues": {"arcus": 810.0, "entropy-io": 505.0}},
        ])
        st = self._new_store()
        st.add_cash_flow("2026-03-01", "deposit", "arb", "arcus", 500.0, "USDC deposit")
        st.add_cash_flow("2026-03-02", "withdrawal", "arb", "arcus", 200.0, "USDC withdraw")
        # Rebate/airdrop adjustment credited to vol -> rolls up into portfolio too
        st.add_cash_flow("2026-03-02", "adjustment", "vol", "bulk", 12.5, "Bulk points airdrop")
        # Phantom cashflow on an otherwise empty date
        phantom = st.add_cash_flow("2026-02-15", "adjustment", "vol", "bulk", 1.0, "temp")
        st.rebuild_daily_ledger()

        by_d = {r["period"]: r["categories"] for r in st.query_periods("day")["periods"]}
        self.assertIn("2026-02-15", by_d)
        # Day 1: raw +510 - 500 deposit = +10 PnL; ROI = 10 / (1000 + 500) = 0.6667%
        self.assertAlmostEqual(by_d["2026-03-01"]["arb"]["pnl_usd"], 10.0, places=4)
        self.assertAlmostEqual(by_d["2026-03-01"]["arb"]["roi_pct"], 10.0 / 1500.0 * 100.0, places=3)
        self.assertAlmostEqual(by_d["2026-03-01"]["portfolio"]["pnl_usd"], 10.0, places=4)
        # Day 2: raw -195 - (-200 withdrawal) = +5 arb PnL; vol adjustment = +12.5; portfolio = +17.5!
        self.assertAlmostEqual(by_d["2026-03-02"]["arb"]["pnl_usd"], 5.0, places=4)
        self.assertAlmostEqual(by_d["2026-03-02"]["vol"]["pnl_usd"], 12.5, places=4)
        self.assertAlmostEqual(by_d["2026-03-02"]["portfolio"]["pnl_usd"], 17.5, places=4)

        # Deleting phantom cashflow removes empty date cleanly
        self.assertTrue(st.delete_cash_flow(phantom["id"]))
        st.rebuild_daily_ledger()
        by_d2 = {r["period"]: r["categories"] for r in st.query_periods("day")["periods"]}
        self.assertNotIn("2026-02-15", by_d2)

    def test_grid_funding_isolation_and_bootstrap_continuity(self) -> None:
        """Grid funding excludes NULL grid_id (shared-venue vol); bootstrap stitching stays continuous."""
        gconn = sqlite3.connect(self.grid_db)
        # Funding: BTC grid-owned (-0.10) + ETH NULL grid_id (+0.50, must be ignored!)
        gconn.execute(
            "INSERT INTO funding_payments VALUES ('p1', 'bulk-btc-long', 'bulk', 'BTC-USD', -0.10, ?)",
            (cst_ms("2026-04-01", 10),),
        )
        gconn.execute(
            "INSERT INTO funding_payments VALUES ('p2', NULL, 'bulk', 'ETH-USD', 0.50, ?)",
            (cst_ms("2026-04-01", 10),),
        )
        # Grid equity snapshots on bootstrap day 2026-04-01: +$2.00 before 12:00 CST
        gconn.execute(
            "INSERT INTO equity_snapshots (venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms) VALUES ('bulk', 500.0, 450.0, 50.0, ?)",
            (cst_ms("2026-04-01", 1),),
        )
        gconn.execute(
            "INSERT INTO equity_snapshots (venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms) VALUES ('bulk', 502.0, 452.0, 50.0, ?)",
            (cst_ms("2026-04-01", 11, 59),),
        )
        gconn.commit()
        gconn.close()

        st = self._new_store()
        # Insert 2 live ledger snapshots on bootstrap day 2026-04-01 (12:00 & 12:01): grid_net moves +$0.50
        # And 1 snapshot on next day 2026-04-02: grid_net moves +$3.00 (even though raw bulk had vol noise!)
        st.conn.execute(
            """
            INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, grid_net_pnl_usd, grid_realized_usd, grid_unrealized_usd)
            VALUES (?, '2026-04-01', 502.0, '{"bulk": 502.0}', -80.0, -2.0, -78.0)
            """,
            (cst_ms("2026-04-01", 12, 0),),
        )
        st.conn.execute(
            """
            INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, grid_net_pnl_usd, grid_realized_usd, grid_unrealized_usd)
            VALUES (?, '2026-04-01', 502.5, '{"bulk": 502.5}', -79.5, -2.0, -77.5)
            """,
            (cst_ms("2026-04-01", 12, 1),),
        )
        st.conn.execute(
            """
            INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, grid_net_pnl_usd, grid_realized_usd, grid_unrealized_usd)
            VALUES (?, '2026-04-02', 501.0, '{"bulk": 501.0}', -76.5, -1.0, -75.5)
            """,
            (cst_ms("2026-04-02", 20, 0),),
        )
        st.conn.commit()
        st.rebuild_daily_ledger()

        by_d = {r["period"]: r["categories"] for r in st.query_periods("day")["periods"]}
        # Funding strictly ignores NULL grid_id ETH payment
        self.assertAlmostEqual(by_d["2026-04-01"]["grid"]["funding_usd"], -0.10, places=4)
        # Bootstrap day: pre_delta (+2.00) + post_delta (+0.50) = +2.50 (no discontinuity!)
        self.assertAlmostEqual(by_d["2026-04-01"]["grid"]["pnl_usd"], 2.50, places=4)
        # Next full day: pure isolated grid_net delta (-76.5 - (-79.5)) = +3.00 (ignores vol noise on raw bulk!)
        self.assertAlmostEqual(by_d["2026-04-02"]["grid"]["pnl_usd"], 3.00, places=4)

    def test_vol_aborted_cycle_stays_on_historical_date(self) -> None:
        """Historical ABORTED vol cycles must stay on their own date, not float to today."""
        vconn = sqlite3.connect(self.vol_db)
        rec = {
            "primary_entry_qty": 1.0,
            "hedge_entry_qty": 0.0,
            "primary_fee_usd": 0.05,
            "hedge_fee_usd": 0.0,
            "net_pnl_usd": -0.25,
            "est_funding_pnl_usd": 0.0,
            "target_volume_usd": 100.0,
        }
        vconn.execute(
            "INSERT INTO cycles VALUES ('c_old', 'ABORTED', ?, ?, ?)",
            (cst_ms("2026-01-10", 10), cst_ms("2026-01-10", 10, 5), json.dumps(rec)),
        )
        vconn.commit()
        vconn.close()

        st = self._new_store()
        st.rebuild_daily_ledger()
        by_d = {r["period"]: r["categories"] for r in st.query_periods("day")["periods"]}
        self.assertIn("2026-01-10", by_d)
        self.assertAlmostEqual(by_d["2026-01-10"]["vol"]["pnl_usd"], -0.25, places=4)

    def test_grid_mtm_loss_on_price_drop_when_bulk_equity_is_wallet_balance(self) -> None:
        """Even if Bulk historical equity_snapshots only recorded flat wallet balance (totalMargin),
        Grid & Portfolio must reflect true Mark-to-Market loss when price drops!"""
        gconn = sqlite3.connect(self.grid_db)
        gconn.execute(
            """
            CREATE TABLE grids (
                id TEXT PRIMARY KEY,
                venue TEXT,
                symbol TEXT,
                created_ts INTEGER,
                state_json TEXT,
                config_json TEXT
            )
            """
        )
        # Holding 5 HYPE long @ entry 74.0 imported at 00:02 CST (1 min AFTER first equity_snapshot at 00:01!)
        t_day1 = cst_ms("2026-05-01", 0, 0)
        t_day2 = cst_ms("2026-05-02", 0, 0)
        t_snap = cst_ms("2026-05-02", 12, 0)
        gconn.execute(
            "INSERT INTO grids VALUES (?, 'bulk', 'HYPE-USD', ?, ?, ?)",
            (
                "bulk-hype-long",
                t_day1 + 120_000,
                json.dumps({"open_lots": [{"price": 74.0, "qty": 5.0}]}),
                json.dumps({"direction": "long"}),
            ),
        )
        # Pre-fix Bulk equity_snapshots stayed flat at wallet balance $500 (ignoring uPnL!),
        # including a first snapshot taken 60s BEFORE the existing HYPE position was imported!
        gconn.execute(
            "INSERT INTO equity_snapshots (venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms) VALUES ('bulk', 500.0, 460.0, 40.0, ?)",
            (t_day1 + 60_000,),
        )
        gconn.execute(
            "INSERT INTO equity_snapshots (venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms) VALUES ('bulk', 500.0, 460.0, 40.0, ?)",
            (t_day2 - 60_000,),
        )
        gconn.execute(
            "INSERT INTO equity_snapshots (venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms) VALUES ('bulk', 500.0, 460.0, 40.0, ?)",
            (t_day2 + 60_000,),
        )
        gconn.commit()
        gconn.close()

        st = self._new_store()
        # Price path: Day1 00:00 = $60 -> Day2 00:00 = $62 (+$10 on 5 HYPE) -> Day2 12:00 = $59 (-$15 on 5 HYPE!)
        st.set_cached_price("bulk", "HYPE-USD", t_day1, 60.0)
        st.set_cached_price("bulk", "HYPE-USD", t_day2, 62.0)
        # Live MTM snapshot at Day2 12:00: true Bulk MTM equity = 500 + 5*(59-74) = $425; grid_net = -75
        st.conn.execute(
            """
            INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json,
                                   grid_net_pnl_usd, grid_realized_usd, grid_unrealized_usd, grid_marks_json)
            VALUES (?, '2026-05-02', 425.0, '{"bulk": 425.0}', -75.0, 0.0, -75.0, '{"HYPE-USD": 59.0}')
            """,
            (t_snap,),
        )
        # Live MTM snapshot 1 min later: HYPE drops further to $58 -> equity $420, grid_net = -80 (-$5 more)
        st.conn.execute(
            """
            INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json,
                                   grid_net_pnl_usd, grid_realized_usd, grid_unrealized_usd, grid_marks_json)
            VALUES (?, '2026-05-02', 420.0, '{"bulk": 420.0}', -80.0, 0.0, -80.0, '{"HYPE-USD": 58.0}')
            """,
            (t_snap + 60_000,),
        )
        st.conn.commit()
        st.rebuild_daily_ledger()

        by_d = {r["period"]: r["categories"] for r in st.query_periods("day")["periods"]}
        # Day 1: 5 * (62 - 60) = +$10 MTM for both grid and portfolio!
        self.assertAlmostEqual(by_d["2026-05-01"]["grid"]["pnl_usd"], 10.0, places=4)
        self.assertAlmostEqual(by_d["2026-05-01"]["portfolio"]["pnl_usd"], 10.0, places=4)
        # Day 2: 5 * (58 - 62) = -$20 MTM loss for BOTH grid and portfolio (pre -$15 + post -$5)!
        self.assertAlmostEqual(by_d["2026-05-02"]["grid"]["pnl_usd"], -20.0, places=4)
        self.assertAlmostEqual(by_d["2026-05-02"]["portfolio"]["pnl_usd"], -20.0, places=4)
        self.assertAlmostEqual(by_d["2026-05-02"]["portfolio"]["close_equity_usd"], 420.0, places=4)

    def test_mev_midday_onboarding_zero_spike_and_liquidation_profit_reconciliation(self) -> None:
        """Mid-day MEV wallet onboarding must produce $0 fake PnL spike, and subsequent liquidation profit must reconcile 100%."""
        st = self._new_store()
        # Day 1 08:00: 1 perp pool ($1000) before MEV onboarding
        st.conn.execute(
            "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json) VALUES (?, '2026-06-01', 1000.0, '{\"arcus\": 1000.0}')",
            (cst_ms("2026-06-01", 8, 0),),
        )
        # Day 1 15:00: MEV HyperEVM ($140) + Base ($16) onboard mid-day -> total $1156, $0 fake PnL!
        det1 = {
            "hyperevm": {"venue": "mev-hyperevm", "label": "HyperEVM", "native_symbol": "HYPE", "wallet_native": 2.0, "wallet_usd": 140.0, "claimable_usd": 0.0, "equity_usd": 140.0, "profit_usd": 0.0, "volume_usd": 0.0, "trades": 0, "live_armed": True},
            "base": {"venue": "mev-base", "label": "Base", "native_symbol": "ETH", "wallet_native": 0.01, "wallet_usd": 16.0, "claimable_usd": 0.0, "equity_usd": 16.0, "profit_usd": 0.0, "volume_usd": 0.0, "trades": 0, "live_armed": True},
        }
        st.conn.execute(
            """
            INSERT INTO snapshots (
                ts_ms, date_cst, portfolio_equity_usd, venues_json,
                mev_equity_usd, mev_claimable_usd, mev_cum_profit_usd, mev_cum_volume_usd, mev_cum_trades, mev_wallet_usd, mev_detail_json
            ) VALUES (?, '2026-06-01', 1156.0, '{"arcus": 1000.0, "mev-hyperevm": 140.0, "mev-base": 16.0}', 156.0, 0.0, 0.0, 0.0, 0, 156.0, ?)
            """,
            (cst_ms("2026-06-01", 15, 0), json.dumps(det1)),
        )
        # Day 1 18:00: Base liquidation succeeds! +$25 claimable profit on $500 repaid, HYPE wallet +$2 -> MEV PnL = +$27!
        det2 = {
            "hyperevm": {"venue": "mev-hyperevm", "label": "HyperEVM", "native_symbol": "HYPE", "wallet_native": 2.0, "wallet_usd": 142.0, "claimable_usd": 0.0, "equity_usd": 142.0, "profit_usd": 0.0, "volume_usd": 0.0, "trades": 0, "live_armed": True},
            "base": {"venue": "mev-base", "label": "Base", "native_symbol": "ETH", "wallet_native": 0.0099, "wallet_usd": 16.0, "claimable_usd": 25.0, "equity_usd": 41.0, "profit_usd": 25.0, "volume_usd": 500.0, "trades": 1, "live_armed": True},
        }
        st.conn.execute(
            """
            INSERT INTO snapshots (
                ts_ms, date_cst, portfolio_equity_usd, venues_json,
                mev_equity_usd, mev_claimable_usd, mev_cum_profit_usd, mev_cum_volume_usd, mev_cum_trades, mev_wallet_usd, mev_detail_json
            ) VALUES (?, '2026-06-01', 1183.0, '{"arcus": 1000.0, "mev-hyperevm": 142.0, "mev-base": 41.0}', 183.0, 25.0, 25.0, 500.0, 1, 158.0, ?)
            """,
            (cst_ms("2026-06-01", 18, 0), json.dumps(det2)),
        )
        st.conn.commit()
        st.rebuild_daily_ledger()

        rep = st.get_daily_report("2026-06-01")
        self.assertAlmostEqual(rep["services"]["mev"]["pnl_usd"], 27.0, places=4)
        self.assertAlmostEqual(rep["services"]["mev"]["liq_profit_delta_usd"], 25.0, places=4)
        self.assertAlmostEqual(rep["services"]["mev"]["wallet_mtm_delta_usd"], 2.0, places=4)
        self.assertEqual(rep["services"]["mev"]["trades_count"], 1)
        self.assertAlmostEqual(rep["total"]["pnl_usd"], 27.0, places=4)
        self.assertAlmostEqual(rep["total"]["reconcile_gap_usd"], 0.0, places=4)
        # Intraday curve at 15:00 onboarding point must be $0 (NO +$156 fake spike!)
        series = rep["total"]["intraday_series"]
        self.assertEqual(len(series), 3)
        self.assertAlmostEqual(series[0][2], 0.0, places=2)
        self.assertAlmostEqual(series[1][2], 0.0, places=2)
        self.assertAlmostEqual(series[2][2], 27.0, places=2)

    def test_arb_daily_fees_in_report_csv_and_digest(self) -> None:
        """Arb daily report, CSV export, and Telegram daily digest must expose daily fee expenditure."""
        import server as srv

        self._write_arb_equity([
            {"ts_us": cst_ms("2026-07-01", 8) * 1000, "venues": {"arcus": 600.0, "entropy-io": 600.0}},
            {"ts_us": cst_ms("2026-07-01", 20) * 1000, "venues": {"arcus": 603.0, "entropy-io": 599.5}},
        ])
        trades = [
            {
                "ts_us": cst_ms("2026-07-01", 10) * 1000,
                "symbol": "AVAX",
                "maker_venue": "hl-main",
                "hedge_venue": "lighter-main",
                "qty": 50.0,
                "maker_px": 10.0,
                "maker_fee_usd": 0.15,
                "hedge_fee_usd": 0.25,
                "hedge_ok": True,
                "hedge_err": "CARRY_OPEN(maker) apr=+60.0%",
            },
            {
                "ts_us": cst_ms("2026-07-01", 16) * 1000,
                "symbol": "AVAX",
                "maker_venue": "lighter-main",
                "hedge_venue": "hl-main",
                "qty": 50.0,
                "maker_px": 10.0,
                "maker_fee_usd": 0.0,
                "hedge_fee_usd": 0.30,
                "hedge_ok": True,
                "hedge_err": "CARRY_CLOSE(low_apr_take_profit:maker)",
                "realized_pnl_usd": 1.2,
                "realized_funding_usd": 1.5,
                "realized_basis_net_usd": -0.3,
            },
            {
                "ts_us": cst_ms("2026-07-01", 18) * 1000,
                "symbol": "NVDA",
                "maker_venue": "arcus",
                "hedge_venue": "entropy-io",
                "qty": 1.0,
                "maker_px": 140.0,
                "maker_fee_usd": 0.0,
                "hedge_fee_usd": 0.05,
                "net_edge_bps": 2.0,
                "hedge_ok": True,
                "hedge_err": None,
            },
        ]
        (self.arb_dir / "trades.jsonl").write_text(
            "\n".join(json.dumps(r) for r in trades) + "\n",
            encoding="utf-8",
        )

        st = self._new_store()
        st.rebuild_daily_ledger()

        rep = st.get_daily_report("2026-07-01")
        arb = rep["services"]["arb"]
        self.assertAlmostEqual(arb["fees_usd"], 0.75, places=4)
        self.assertAlmostEqual(arb["open_fees_usd"], 0.40, places=4)
        self.assertAlmostEqual(arb["close_fees_usd"], 0.30, places=4)
        self.assertAlmostEqual(arb["sniper_fees_usd"], 0.05, places=4)

        csv_rows = list(csv.DictReader(io.StringIO(st.export_csv("day"))))
        self.assertEqual(len(csv_rows), 1)
        self.assertAlmostEqual(float(csv_rows[0]["arb_fees_usd"]), 0.75, places=4)

        digest = srv.format_daily_digest(rep)
        self.assertIn("手续费 -$0.75", digest)


class TestTelegramPrefs(unittest.TestCase):
    def test_prefs_load_save_and_rule_evaluation(self) -> None:
        import server as srv

        with tempfile.TemporaryDirectory() as td:
            orig_path = srv.TG_PREFS_PATH
            try:
                srv.TG_PREFS_PATH = Path(td) / "telegram_prefs.json"
                # Default: all rules enabled
                p0 = srv.load_telegram_prefs()
                self.assertTrue(p0["enabled"])
                self.assertEqual(p0["daily_digest_time"], "08:05")
                self.assertEqual(len(p0["rules"]), 24)
                self.assertTrue(srv.is_telegram_rule_enabled("arb.carry_open"))
                self.assertTrue(srv.is_telegram_rule_enabled("grid.overlay_signal"))
                self.assertTrue(srv.is_telegram_rule_enabled("mev.liq_confirmed"))
                self.assertTrue(srv.is_telegram_rule_enabled("mev.low_gas"))

                # Disable a specific rule & change time
                p1 = srv.save_telegram_prefs({
                    "daily_digest_time": "09:15",
                    "rules": {"arb.carry_open": False, "unknown.ignored": False},
                })
                self.assertEqual(p1["daily_digest_time"], "09:15")
                self.assertFalse(srv.is_telegram_rule_enabled("arb.carry_open"))
                self.assertTrue(srv.is_telegram_rule_enabled("arb.carry_close"))
                self.assertNotIn("unknown.ignored", p1["rules"])

                # Global master switch off mutes everything while preserving per-rule flags
                srv.save_telegram_prefs({"enabled": False})
                self.assertFalse(srv.is_telegram_rule_enabled("arb.carry_close"))
                self.assertTrue(srv.load_telegram_prefs()["rules"]["arb.carry_close"])

                # Reject malformed digest time
                with self.assertRaises(ValueError):
                    srv.save_telegram_prefs({"daily_digest_time": "25:99"})
            finally:
                srv.TG_PREFS_PATH = orig_path


class TestTelegramQueryBot(unittest.TestCase):
    def test_command_parsing_slash_and_chinese_aliases(self) -> None:
        import tg_bot

        self.assertEqual(tg_bot.parse_command("/today"), ("today", ""))
        self.assertEqual(tg_bot.parse_command("/today@MyEntropyBot"), ("today", ""))
        self.assertEqual(tg_bot.parse_command("今天赚了多少"), ("today", ""))
        self.assertEqual(tg_bot.parse_command("今日盈利"), ("today", ""))
        self.assertEqual(tg_bot.parse_command("/yesterday"), ("yesterday", ""))
        self.assertEqual(tg_bot.parse_command("昨日复盘"), ("yesterday", ""))
        self.assertEqual(tg_bot.parse_command("/day 2026-12-19"), ("day", "2026-12-19"))
        self.assertEqual(tg_bot.parse_command("2026-12-19"), ("day", "2026-12-19"))
        self.assertEqual(tg_bot.parse_command("总资产余额"), ("summary", ""))
        self.assertEqual(tg_bot.parse_command("/pos"), ("pos", ""))
        self.assertEqual(tg_bot.parse_command("持仓"), ("pos", ""))
        self.assertEqual(tg_bot.parse_command("/mev"), ("mev", ""))
        self.assertEqual(tg_bot.parse_command("清算状态"), ("mev", ""))
        self.assertEqual(tg_bot.parse_command("/health"), ("health", ""))
        self.assertEqual(tg_bot.parse_command("系统状态"), ("health", ""))
        self.assertEqual(tg_bot.parse_command("/help"), ("help", ""))
        self.assertEqual(tg_bot.parse_command("/foobar"), ("unknown", "foobar"))
        self.assertIsNone(tg_bot.parse_command("随便聊聊无关内容"))

    def test_formatters_and_message_chunking(self) -> None:
        import tg_bot

        summary = {
            "today_cst": "2026-12-21",
            "this_month": "2026-12",
            "this_year": "2026",
            "portfolio_equity_usd": 5645.12,
            "today": {"portfolio": {"pnl_usd": 12.34, "roi_pct": 0.22, "active_days": 1, "win_days": 1}},
            "month": {
                "portfolio": {"pnl_usd": 98.76, "roi_pct": 1.85, "active_days": 10, "win_days": 8},
                "arb": {"pnl_usd": 80.0},
                "vol": {"pnl_usd": -5.24},
                "grid": {"pnl_usd": 24.0},
            },
            "year": {"portfolio": {"pnl_usd": 98.76, "roi_pct": 1.85, "active_days": 10, "win_days": 8}},
            "all_time": {"portfolio": {"pnl_usd": 98.76, "roi_pct": 1.85, "active_days": 10, "win_days": 8}},
            "venues": [{"venue": "hl-arb", "equity_usd": 1080.0, "share_pct": 19.1}],
        }
        s_txt = tg_bot.format_summary_reply(summary, "https://taoli.coinfetcher.xyz/ledger/")
        self.assertIn("$5,645.12", s_txt)
        self.assertIn("HL-套利", s_txt)
        self.assertIn("套利 $+80.00", s_txt)

        pos_txt = tg_bot.format_positions_reply(
            {
                "carry": {
                    "portfolio_notional_usd": 3200.0,
                    "weighted_live_apr_pct": 42.5,
                    "est_daily_usd": 3.72,
                    "total_est_accrued_usd": 11.4,
                    "active_positions": [
                        {
                            "symbol": "AAVE",
                            "short_venue": "arcus",
                            "long_venue": "lighter-rh",
                            "notional_usd": 300.0,
                            "last_live_apr_pct": 35.0,
                            "est_cum_funding_usd": 1.25,
                            "min_liq_dist_pct": 210.0,
                        }
                    ],
                }
            },
            {
                "today_summary": {"target_volume_usd": 12000.0, "wear_bps": 2.1, "net_pnl_usd": -2.52},
                "tasks": [
                    {
                        "status": "RUNNING",
                        "config": {"id": "t1", "name": "PopDEX ↔ Lighter"},
                        "today_target_vol_usd": 12000.0,
                        "today_net_pnl_usd": -2.52,
                        "rolling_wear_bps": 2.1,
                    }
                ],
            },
            {
                "grids": [
                    {
                        "record": {"status": "RUNNING", "config": {"venue": "bulk", "symbol": "BTC-USD"}},
                        "net_pnl_usd": 6.4,
                        "unrealized_pnl_usd": -0.7,
                    }
                ]
            },
        )
        self.assertIn("AAVE", pos_txt)
        self.assertIn("PopDEX ↔ Lighter", pos_txt)
        self.assertIn("BTC-USD", pos_txt)

        health_txt = tg_bot.format_health_reply(
            {"health": {"halted": False}, "carry": {"pool_balances": [{"venue": "arcus", "equity_usd": 688.0, "free_margin_ratio": 0.74}]}},
            {"tasks": []},
            {"venues": [{"venue": "hyperliquid", "account": {"equity_usd": 196.0, "free_margin_usd": 190.0}}]},
            {"ok": True, "streams": {"a": True, "b": True}, "records_written": 12345},
            time.time() - 5,
            "",
        )
        self.assertIn("套利✅", health_txt)
        self.assertIn("录波✅", health_txt)
        self.assertIn("2/2 路在线", health_txt)

        long_txt = "\n".join(f"line-{i}-" + ("x" * 100) for i in range(60))
        chunks = tg_bot.split_telegram_message(long_txt, limit=1000)
        self.assertGreater(len(chunks), 3)
        self.assertTrue(all(len(c) <= 1000 for c in chunks))

    def test_drained_paused_venue_and_live_mm_reconciliation(self) -> None:
        """Draining lighter-rh < $50 must NOT drop Arb samples, and hl-mm-live must reconcile cleanly."""
        from ledger_store import CST_TZ
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            arb_dir = root / "arb_logs"
            mm_dir = arb_dir / "mm-live"
            arb_dir.mkdir(parents=True)
            mm_dir.mkdir(parents=True)

            # Day 1 (2027-01-01) & Day 2 (2027-01-02): lighter-rh drained to $8.12!
            t1 = int(datetime(2027, 1, 1, 23, 50, tzinfo=CST_TZ).timestamp() * 1e6)
            t2 = int(datetime(2027, 1, 2, 10, 0, tzinfo=CST_TZ).timestamp() * 1e6)
            eq_rows = [
                {"ts_us": t1, "total_equity_usd": 3008.12, "venues": {"entropy-io": 1900.0, "lighter-main": 1100.0, "lighter-rh": 8.12}},
                {"ts_us": t2, "total_equity_usd": 3013.62, "venues": {"entropy-io": 1905.5, "lighter-main": 1100.0, "lighter-rh": 8.12}},
            ]
            (arb_dir / "equity.jsonl").write_text("\n".join(json.dumps(r) for r in eq_rows) + "\n")

            # Live MM equity & fills across Day 1 -> Day 2
            mm_t1 = int(datetime(2027, 1, 1, 23, 30, tzinfo=CST_TZ).timestamp() * 1000)
            mm_t2 = int(datetime(2027, 1, 2, 9, 0, tzinfo=CST_TZ).timestamp() * 1000)
            mm_eq_rows = [
                {"ts_ms": mm_t1, "mode": "live", "equity_usd": 998.90},
                {"ts_ms": mm_t2, "mode": "live", "equity_usd": 1004.40},
            ]
            (mm_dir / "equity.jsonl").write_text("\n".join(json.dumps(r) for r in mm_eq_rows) + "\n")
            mm_fills = [
                {"ts_ms": mm_t2 - 60000, "mode": "live", "track": "io-grid", "symbol": "PRL", "side": "SELL", "price": 1.4, "qty": 100.0, "notional_usd": 140.0, "fee_usd": 0.40, "is_taker": False, "rpnl_usd": 6.00},
            ]
            (mm_dir / "fills.jsonl").write_text("\n".join(json.dumps(r) for r in mm_fills) + "\n")

            store = LedgerStore(
                db_path=root / "ledger.sqlite3",
                arb_logs_dir=arb_dir,
                vol_db_path=root / "no_vol.sqlite3",
                grid_db_path=root / "no_grid.sqlite3",
                enable_kline_fetch=False,
            )
            store.rebuild_daily_ledger()
            rep = store.get_daily_report("2027-01-02")
            self.assertAlmostEqual(rep["services"]["arb"]["pnl_usd"], 5.50, places=2)
            self.assertAlmostEqual(rep["services"]["mm"]["pnl_usd"], 5.50, places=2)
            self.assertEqual(rep["services"]["mm"]["trades_count"], 1)
            self.assertAlmostEqual(rep["services"]["mm"]["fees_usd"], 0.40, places=2)
            store.conn.close()

    def test_issue06_mm_first_deposit_topup_crossday_withdrawal_and_backfill(self) -> None:
        """#06: MM first deposit before first snapshot, later intraday top-up, cross-day withdrawal, and backfill must reconcile identically across `mm` and `portfolio`."""
        from ledger_store import CST_TZ

        # Case 1 (exact review #06 repro): Day 1 arb=2000; Day 2 09:00 deposit 1000 to hl-mm, 10:00 first eq=1000, 11:00 eq=1005
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            arb_dir = root / "arb_logs"
            mm_dir = arb_dir / "mm-live"
            arb_dir.mkdir(parents=True)
            mm_dir.mkdir(parents=True)
            store = LedgerStore(
                db_path=root / "ledger.sqlite3",
                arb_logs_dir=arb_dir,
                vol_db_path=root / "no_vol.sqlite3",
                grid_db_path=root / "no_grid.sqlite3",
                enable_kline_fetch=False,
            )
            # Day 1 snapshot (arb=2000) & Day 2 snapshots (arb unchanged, hl-mm onboarded at 10:00=1000, 11:00=1005)
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json) VALUES (?, '2027-01-01', 2000.0, '{\"hl-arb\": 2000.0}')",
                (cst_ms("2027-01-01", 20, 0),),
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mm_equity_usd) VALUES (?, '2027-01-02', 3000.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 1000.0}', 1000.0)",
                (cst_ms("2027-01-02", 10, 0),),
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mm_equity_usd) VALUES (?, '2027-01-02', 3005.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 1005.0}', 1005.0)",
                (cst_ms("2027-01-02", 11, 0),),
            )
            # Day 3: cross-day withdrawal $200 from hl-mm, earns +$5 -> closes at 810
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mm_equity_usd) VALUES (?, '2027-01-03', 2810.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 810.0}', 810.0)",
                (cst_ms("2027-01-03", 15, 0),),
            )
            store.conn.commit()
            (mm_dir / "equity.jsonl").write_text(
                "\n".join([
                    json.dumps({"ts_ms": cst_ms("2027-01-02", 10, 0), "mode": "live", "equity_usd": 1000.0}),
                    json.dumps({"ts_ms": cst_ms("2027-01-02", 11, 0), "mode": "live", "equity_usd": 1005.0}),
                    json.dumps({"ts_ms": cst_ms("2027-01-03", 15, 0), "mode": "live", "equity_usd": 810.0}),
                ]) + "\n"
            )
            # Deposit recorded at 09:00 (before 10:00 first snapshot!) + Day 3 withdrawal 200
            store.add_cash_flow("2027-01-02", "deposit", "mm", "hl-mm", 1000.0, "init", ts_ms=cst_ms("2027-01-02", 9, 0))
            store.add_cash_flow("2027-01-03", "withdrawal", "mm", "hl-mm", 200.0, "wd", ts_ms=cst_ms("2027-01-03", 10, 0))

            # Run rebuild twice to verify idempotency
            store.rebuild_daily_ledger()
            store.rebuild_daily_ledger()

            by_d = {r["period"]: r["categories"] for r in store.query_periods("day")["periods"]}
            self.assertAlmostEqual(by_d["2027-01-02"]["mm"]["open_equity_usd"], 0.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-02"]["mm"]["pnl_usd"], 5.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-02"]["portfolio"]["open_equity_usd"], 2000.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-02"]["portfolio"]["pnl_usd"], 5.0, places=4)
            rep2 = store.get_daily_report("2027-01-02")
            self.assertAlmostEqual(rep2["total"]["reconcile_gap_usd"], 0.0, places=4)

            # Day 3 cross-day withdrawal: (810 - 1005) - (-200) = +5
            self.assertAlmostEqual(by_d["2027-01-03"]["mm"]["pnl_usd"], 5.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-03"]["portfolio"]["pnl_usd"], 5.0, places=4)
            store.conn.close()

        # Case 2: Existing balance at 10:00 ($1000) + later same-day top-up (+$500 at 11:00) -> close $1505 => +$5!
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            arb_dir = root / "arb_logs"
            mm_dir = arb_dir / "mm-live"
            arb_dir.mkdir(parents=True)
            mm_dir.mkdir(parents=True)
            store = LedgerStore(
                db_path=root / "ledger.sqlite3",
                arb_logs_dir=arb_dir,
                vol_db_path=root / "no_vol.sqlite3",
                grid_db_path=root / "no_grid.sqlite3",
                enable_kline_fetch=False,
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json) VALUES (?, '2027-01-01', 2000.0, '{\"hl-arb\": 2000.0}')",
                (cst_ms("2027-01-01", 20, 0),),
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mm_equity_usd) VALUES (?, '2027-01-02', 3000.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 1000.0}', 1000.0)",
                (cst_ms("2027-01-02", 10, 0),),
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mm_equity_usd) VALUES (?, '2027-01-02', 3505.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 1505.0}', 1505.0)",
                (cst_ms("2027-01-02", 12, 0),),
            )
            store.conn.commit()
            store.add_cash_flow("2027-01-02", "deposit", "mm", "hl-mm", 500.0, "topup", ts_ms=cst_ms("2027-01-02", 11, 0))
            store.rebuild_daily_ledger()
            by_d = {r["period"]: r["categories"] for r in store.query_periods("day")["periods"]}
            self.assertAlmostEqual(by_d["2027-01-02"]["mm"]["pnl_usd"], 5.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-02"]["portfolio"]["pnl_usd"], 5.0, places=4)
            store.conn.close()

        # Case 3: Historical backfill (deposit for 2027-01-02 entered on 2027-01-05 with Day-5 ts_ms)
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            arb_dir = root / "arb_logs"
            mm_dir = arb_dir / "mm-live"
            arb_dir.mkdir(parents=True)
            mm_dir.mkdir(parents=True)
            store = LedgerStore(
                db_path=root / "ledger.sqlite3",
                arb_logs_dir=arb_dir,
                vol_db_path=root / "no_vol.sqlite3",
                grid_db_path=root / "no_grid.sqlite3",
                enable_kline_fetch=False,
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json) VALUES (?, '2027-01-01', 2000.0, '{\"hl-arb\": 2000.0}')",
                (cst_ms("2027-01-01", 20, 0),),
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mm_equity_usd) VALUES (?, '2027-01-02', 3000.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 1000.0}', 1000.0)",
                (cst_ms("2027-01-02", 10, 0),),
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mm_equity_usd) VALUES (?, '2027-01-02', 3005.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 1005.0}', 1005.0)",
                (cst_ms("2027-01-02", 11, 0),),
            )
            store.conn.commit()
            store.add_cash_flow("2027-01-02", "deposit", "mm", "hl-mm", 1000.0, "backfill", ts_ms=cst_ms("2027-01-05", 18, 0))
            store.rebuild_daily_ledger()
            by_d = {r["period"]: r["categories"] for r in store.query_periods("day")["periods"]}
            self.assertAlmostEqual(by_d["2027-01-02"]["mm"]["pnl_usd"], 5.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-02"]["portfolio"]["pnl_usd"], 5.0, places=4)
            store.conn.close()

        # Case 4: Pre-snapshot net withdrawal on first day (open 1200 -> 09:00 withdraw 200 -> 10:00 first eq=1000 -> 11:00 eq=1005 => +5!)
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            arb_dir = root / "arb_logs"
            mm_dir = arb_dir / "mm-live"
            arb_dir.mkdir(parents=True)
            mm_dir.mkdir(parents=True)
            store = LedgerStore(
                db_path=root / "ledger.sqlite3",
                arb_logs_dir=arb_dir,
                vol_db_path=root / "no_vol.sqlite3",
                grid_db_path=root / "no_grid.sqlite3",
                enable_kline_fetch=False,
            )
            (mm_dir / "equity.jsonl").write_text(
                "\n".join([
                    json.dumps({"ts_ms": cst_ms("2027-01-02", 10, 0), "mode": "live", "equity_usd": 1000.0}),
                    json.dumps({"ts_ms": cst_ms("2027-01-02", 11, 0), "mode": "live", "equity_usd": 1005.0}),
                ]) + "\n"
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json) VALUES (?, '2027-01-01', 2000.0, '{\"hl-arb\": 2000.0}')",
                (cst_ms("2027-01-01", 11, 0),),
            )
            store.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json) VALUES (?, '2027-01-02', 3005.0, '{\"hl-arb\": 2000.0, \"hl-mm\": 1005.0}')",
                (cst_ms("2027-01-02", 11, 0),),
            )
            store.conn.commit()
            store.add_cash_flow("2027-01-02", "withdrawal", "mm", "hl-mm", 200.0, "pre-snap wd", ts_ms=cst_ms("2027-01-02", 9, 0))
            store.rebuild_daily_ledger()
            by_d = {r["period"]: r["categories"] for r in store.query_periods("day")["periods"]}
            self.assertAlmostEqual(by_d["2027-01-02"]["mm"]["open_equity_usd"], 1200.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-02"]["mm"]["pnl_usd"], 5.0, places=4)
            self.assertAlmostEqual(by_d["2027-01-02"]["portfolio"]["pnl_usd"], 5.0, places=4)
            store.conn.close()

    def test_issue08_arbitrum_mev_collection_onboarding_and_rpc_degraded(self) -> None:
        """#08: Arbitrum MEV must be sampled, mapped, zero-spike on onboarding day, and flag missing data when RPC fails."""
        from unittest.mock import patch
        import ledger_store as ls

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            arb_dir = root / "arb_logs"
            arb_dir.mkdir(parents=True)
            st = LedgerStore(
                db_path=root / "ledger.sqlite3",
                arb_logs_dir=arb_dir,
                vol_db_path=root / "no_vol.sqlite3",
                grid_db_path=root / "no_grid.sqlite3",
                enable_kline_fetch=False,
            )

            def mock_http(url: str, timeout: float = 2.5):
                if "chain=hyperevm" in url:
                    return {
                        "chain": {"label": "HyperEVM", "native_symbol": "HYPE"},
                        "live_armed": True,
                        "onchain": {"rpc_ok": True, "wallet_native": 2.0, "wallet_usd": 100.0, "total_claimable_usd": 0.0, "liquidations_profit_usd": 0.0, "liquidations": [], "liquidations_count": 0},
                        "scanner": {"lending": {"hot_count": 5, "watch_count": 50}},
                    }
                if "chain=base" in url:
                    return {
                        "chain": {"label": "Base", "native_symbol": "ETH"},
                        "live_armed": True,
                        "onchain": {"rpc_ok": True, "wallet_native": 0.01, "wallet_usd": 20.0, "total_claimable_usd": 5.0, "liquidations_profit_usd": 5.0, "liquidations": [{"repaid_usd": 100.0}], "liquidations_count": 1},
                        "scanner": {"lending": {"hot_count": 3, "watch_count": 20}},
                    }
                if "chain=arbitrum" in url:
                    return {
                        "chain": {"label": "Arbitrum", "native_symbol": "ETH"},
                        "live_armed": True,
                        "onchain": {"rpc_ok": True, "wallet_native": 0.01, "wallet_usd": 15.0, "total_claimable_usd": 10.0, "liquidations_profit_usd": 10.0, "liquidations": [{"repaid_usd": 250.0}], "liquidations_count": 1},
                        "scanner": {"lending": {"hot_count": 289, "watch_count": 1200}},
                    }
                return None

            # 1. sample_live collects all 3 chains and sums accurately
            with patch.object(ls, "_http_json", side_effect=mock_http), patch.object(ls, "now_ms", return_value=cst_ms("2027-01-02", 10, 0)):
                snap = st.sample_live()
            self.assertIsNotNone(snap)
            self.assertAlmostEqual(snap["venues"]["mev-arbitrum"], 25.0, places=4)
            self.assertAlmostEqual(snap["mev_equity_usd"], 150.0, places=4)
            self.assertAlmostEqual(snap["mev_claimable_usd"], 15.0, places=4)

            # 2. Arbitrum RPC fails on next snapshot -> explicitly marked data_missing=True without zeroing balance!
            def mock_http_arb_down(url: str, timeout: float = 2.5):
                if "chain=arbitrum" in url:
                    return {
                        "chain": {"label": "Arbitrum", "native_symbol": "ETH"},
                        "live_armed": True,
                        "onchain": {"rpc_ok": False, "error": "rpc_timeout"},
                    }
                return mock_http(url, timeout)

            with patch.object(ls, "_http_json", side_effect=mock_http_arb_down), patch.object(ls, "now_ms", return_value=cst_ms("2027-01-02", 11, 0)):
                snap2 = st.sample_live()
            self.assertIsNotNone(snap2)
            self.assertNotIn("mev-arbitrum", snap2["venues"])
            self.assertTrue(snap2["mev_detail"]["arbitrum"]["data_missing"])
            self.assertFalse(snap2["mev_detail"]["arbitrum"]["rpc_ok"])

            st.rebuild_daily_ledger()
            rep = st.get_daily_report("2027-01-02")
            self.assertAlmostEqual(rep["services"]["mev"]["pnl_usd"], 0.0, places=4)
            self.assertIn("arbitrum", rep["services"]["mev"]["missing_chains"])
            self.assertTrue(rep["services"]["mev"]["rpc_degraded"])
            st.conn.close()

            # 3. Day 2 onboarding of Arbitrum onto an existing 2-chain ledger produces $0 fake profit!
            st2 = LedgerStore(
                db_path=root / "ledger_onboard.sqlite3",
                arb_logs_dir=arb_dir,
                vol_db_path=root / "no_vol.sqlite3",
                grid_db_path=root / "no_grid.sqlite3",
                enable_kline_fetch=False,
            )
            det_d1 = {
                "hyperevm": {"venue": "mev-hyperevm", "label": "HyperEVM", "native_symbol": "HYPE", "rpc_ok": True, "data_missing": False, "wallet_native": 2.0, "wallet_usd": 100.0, "claimable_usd": 0.0, "equity_usd": 100.0, "profit_usd": 0.0, "volume_usd": 0.0, "trades": 0, "live_armed": True},
                "base": {"venue": "mev-base", "label": "Base", "native_symbol": "ETH", "rpc_ok": True, "data_missing": False, "wallet_native": 0.01, "wallet_usd": 20.0, "claimable_usd": 0.0, "equity_usd": 20.0, "profit_usd": 0.0, "volume_usd": 0.0, "trades": 0, "live_armed": True},
            }
            st2.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mev_equity_usd, mev_claimable_usd, mev_cum_profit_usd, mev_cum_volume_usd, mev_cum_trades, mev_wallet_usd, mev_detail_json) VALUES (?, '2027-01-01', 120.0, '{\"mev-hyperevm\": 100.0, \"mev-base\": 20.0}', 120.0, 0.0, 0.0, 0.0, 0, 120.0, ?)",
                (cst_ms("2027-01-01", 20, 0), json.dumps(det_d1)),
            )
            det_d2_open = {
                **det_d1,
                "arbitrum": {"venue": "mev-arbitrum", "label": "Arbitrum", "native_symbol": "ETH", "rpc_ok": True, "data_missing": False, "wallet_native": 0.01, "wallet_usd": 15.0, "claimable_usd": 5.0, "equity_usd": 20.0, "profit_usd": 5.0, "volume_usd": 100.0, "trades": 1, "live_armed": True},
            }
            st2.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mev_equity_usd, mev_claimable_usd, mev_cum_profit_usd, mev_cum_volume_usd, mev_cum_trades, mev_wallet_usd, mev_detail_json) VALUES (?, '2027-01-02', 140.0, '{\"mev-hyperevm\": 100.0, \"mev-base\": 20.0, \"mev-arbitrum\": 20.0}', 140.0, 5.0, 5.0, 100.0, 1, 135.0, ?)",
                (cst_ms("2027-01-02", 10, 0), json.dumps(det_d2_open)),
            )
            det_d2_close = {
                **det_d1,
                "arbitrum": {"venue": "mev-arbitrum", "label": "Arbitrum", "native_symbol": "ETH", "rpc_ok": True, "data_missing": False, "wallet_native": 0.01, "wallet_usd": 15.0, "claimable_usd": 17.0, "equity_usd": 32.0, "profit_usd": 17.0, "volume_usd": 400.0, "trades": 2, "live_armed": True},
            }
            st2.conn.execute(
                "INSERT INTO snapshots (ts_ms, date_cst, portfolio_equity_usd, venues_json, mev_equity_usd, mev_claimable_usd, mev_cum_profit_usd, mev_cum_volume_usd, mev_cum_trades, mev_wallet_usd, mev_detail_json) VALUES (?, '2027-01-02', 152.0, '{\"mev-hyperevm\": 100.0, \"mev-base\": 20.0, \"mev-arbitrum\": 32.0}', 152.0, 17.0, 17.0, 400.0, 2, 135.0, ?)",
                (cst_ms("2027-01-02", 18, 0), json.dumps(det_d2_close)),
            )
            st2.conn.commit()
            st2.rebuild_daily_ledger()
            rep_d2 = st2.get_daily_report("2027-01-02")
            self.assertAlmostEqual(rep_d2["services"]["mev"]["pnl_usd"], 12.0, places=4)
            self.assertAlmostEqual(rep_d2["services"]["mev"]["liq_profit_delta_usd"], 12.0, places=4)
            self.assertEqual(rep_d2["services"]["mev"]["trades_count"], 1)
            self.assertAlmostEqual(rep_d2["total"]["pnl_usd"], 12.0, places=4)
            self.assertAlmostEqual(rep_d2["total"]["reconcile_gap_usd"], 0.0, places=4)
            st2.conn.close()


if __name__ == "__main__":
    unittest.main()
