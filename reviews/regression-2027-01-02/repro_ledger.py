import json
import tempfile
from datetime import datetime
from pathlib import Path

from ledger_store import CST_TZ, LedgerStore


def test_first_snapshot_after_withdrawal():
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        mm = root / "mm-live"
        mm.mkdir()
        store = LedgerStore(
            db_path=root / "test.db",
            arb_logs_dir=root,
            vol_db_path=root / "no",
            grid_db_path=root / "no",
            enable_kline_fetch=False,
        )

        def ts(day, hour):
            return int(datetime(2027, 1, day, hour, tzinfo=CST_TZ).timestamp() * 1000)

        (mm / "equity.jsonl").write_text(
            "".join(
                json.dumps({"mode": "live", "ts_ms": ts(2, h), "equity_usd": eq}) + "\n"
                for h, eq in [(10, 1000), (11, 1005)]
            )
        )
        for d, v in [(1, {"hl-arb": 2000}), (2, {"hl-arb": 2000, "hl-mm": 1005})]:
            store.conn.execute(
                "insert into snapshots (ts_ms,date_cst,portfolio_equity_usd,venues_json) values (?,?,?,?)",
                (ts(d, 11), f"2027-01-0{d}", sum(v.values()), json.dumps(v)),
            )
        store.add_cash_flow(
            "2027-01-02", "withdrawal", "mm", "hl-mm", 200, ts_ms=ts(2, 9)
        )
        store.rebuild_daily_ledger()
        rows = {
            row["category"]: row["pnl_usd"]
            for row in store.conn.execute(
                "SELECT category,pnl_usd FROM daily_ledger WHERE date_cst='2027-01-02'"
            )
        }
        store.conn.close()
        print(rows)
        assert rows == {"mm": 5.0, "portfolio": 5.0}
