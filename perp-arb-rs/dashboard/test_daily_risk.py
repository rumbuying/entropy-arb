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
