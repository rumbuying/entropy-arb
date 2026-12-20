#!/usr/bin/env python3
"""Unified Portfolio & Multi-Category Ledger HTTP Server (127.0.0.1:9102).

Zero external dependencies (Python 3.11 stdlib + SQLite WAL).
Polls local perp-arb-rs (9101), perp-vol-rs (8795), and perp-grid-rs (8789) every 60s,
backfills historical daily PnL, and serves Daily / Monthly / Yearly portfolio & per-category
PnL analytics + Deposit/Withdrawal/Adjustment management + CSV export.
"""
from __future__ import annotations

import json
import os
import signal
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

from ledger_store import LedgerStore

HERE = Path(__file__).resolve().parent
DB_PATH = Path(os.environ.get("LEDGER_DB_PATH", str(HERE / "data" / "ledger.sqlite3")))
HTML_PATH = HERE / "index.html"
BIND_HOST = os.environ.get("LEDGER_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("LEDGER_PORT", "9102"))
SAMPLE_INTERVAL_SEC = int(os.environ.get("LEDGER_SAMPLE_SEC", "60"))

STORE: LedgerStore | None = None
STOP_EVENT = threading.Event()
LAST_SAMPLE_TS = 0.0
LAST_SAMPLE_ERR = ""


def run_sampler_once() -> None:
    global LAST_SAMPLE_TS, LAST_SAMPLE_ERR
    assert STORE is not None
    try:
        STORE.sample_live()
        STORE.rebuild_daily_ledger()
        LAST_SAMPLE_TS = time.time()
        LAST_SAMPLE_ERR = ""
    except Exception as exc:
        LAST_SAMPLE_ERR = str(exc)
        print(f"[entropy-ledger] sample/rebuild error: {exc}", file=sys.stderr, flush=True)


def sampler_loop() -> None:
    while not STOP_EVENT.is_set():
        run_sampler_once()
        STOP_EVENT.wait(timeout=SAMPLE_INTERVAL_SEC)


class LedgerHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args) -> None:
        return

    def _send_bytes(self, code: int, body: bytes, content_type: str, extra_headers: dict[str, str] | None = None) -> None:
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def _send_json(self, code: int, obj: object) -> None:
        payload = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self._send_bytes(code, payload, "application/json; charset=utf-8")

    def _read_json_body(self) -> dict:
        length = int(self.headers.get("Content-Length", "0") or 0)
        if length <= 0 or length > 262_144:
            return {}
        raw = self.rfile.read(length)
        return json.loads(raw.decode("utf-8"))

    def do_GET(self) -> None:
        assert STORE is not None
        parsed = urlparse(self.path)
        path = parsed.path
        qs = parse_qs(parsed.query)

        if path in ("/", "/index.html"):
            if HTML_PATH.exists():
                self._send_bytes(200, HTML_PATH.read_bytes(), "text/html; charset=utf-8")
            else:
                self._send_bytes(404, b"index.html not found", "text/plain; charset=utf-8")
            return

        if path == "/health":
            self._send_json(
                200,
                {
                    "ok": True,
                    "service": "entropy-ledger",
                    "last_sample_ts": LAST_SAMPLE_TS,
                    "last_sample_err": LAST_SAMPLE_ERR or None,
                    "db_path": str(DB_PATH),
                },
            )
            return

        if path == "/api/summary":
            self._send_json(200, STORE.get_summary())
            return

        if path == "/api/daily-report":
            try:
                dt = (qs.get("date") or [None])[0] or None
                self._send_json(200, STORE.get_daily_report(date_cst=dt))
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return

        if path == "/api/periods":
            gran = (qs.get("granularity") or ["day"])[0]
            start = (qs.get("start") or [None])[0] or None
            end = (qs.get("end") or [None])[0] or None
            self._send_json(200, STORE.query_periods(granularity=gran, start_date=start, end_date=end))
            return

        if path == "/api/cashflows":
            limit = int((qs.get("limit") or ["200"])[0])
            self._send_json(200, {"cash_flows": STORE.list_cash_flows(limit=limit)})
            return

        if path == "/api/export.csv":
            gran = (qs.get("granularity") or ["day"])[0]
            start = (qs.get("start") or [None])[0] or None
            end = (qs.get("end") or [None])[0] or None
            csv_txt = STORE.export_csv(granularity=gran, start_date=start, end_date=end)
            fname = f"entropy-ledger-{gran}.csv"
            self._send_bytes(
                200,
                csv_txt.encode("utf-8-sig"),
                "text/csv; charset=utf-8",
                extra_headers={"Content-Disposition": f'attachment; filename="{fname}"'},
            )
            return

        self._send_json(404, {"error": "not_found", "path": path})

    def do_POST(self) -> None:
        assert STORE is not None
        parsed = urlparse(self.path)
        path = parsed.path

        if path == "/api/refresh":
            run_sampler_once()
            self._send_json(200, {"ok": True, "summary": STORE.get_summary()})
            return

        if path == "/api/cashflows":
            try:
                body = self._read_json_body()
                rec = STORE.add_cash_flow(
                    date_cst=str(body.get("date_cst") or ""),
                    flow_type=str(body.get("flow_type") or ""),
                    category=str(body.get("category") or "portfolio"),
                    venue=str(body.get("venue") or "other"),
                    amount_usd=float(body.get("amount_usd") or 0.0),
                    note=str(body.get("note") or ""),
                )
                STORE.rebuild_daily_ledger()
                self._send_json(200, {"ok": True, "cash_flow": rec})
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return

        self._send_json(404, {"error": "not_found"})

    def do_DELETE(self) -> None:
        assert STORE is not None
        parsed = urlparse(self.path)
        path = parsed.path
        if path.startswith("/api/cashflows/"):
            try:
                fid = int(path.rsplit("/", 1)[-1])
                ok = STORE.delete_cash_flow(fid)
                STORE.rebuild_daily_ledger()
                self._send_json(200, {"ok": ok, "deleted_id": fid})
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            return
        self._send_json(404, {"error": "not_found"})


def main() -> None:
    global STORE
    STORE = LedgerStore(DB_PATH)
    # Initial backfill + live sample before accepting requests
    run_sampler_once()
    t = threading.Thread(target=sampler_loop, name="ledger-sampler", daemon=True)
    t.start()

    httpd = ThreadingHTTPServer((BIND_HOST, BIND_PORT), LedgerHandler)

    def _sig(_signum, _frame):
        STOP_EVENT.set()
        threading.Thread(target=httpd.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _sig)
    signal.signal(signal.SIGINT, _sig)

    print(
        f"[entropy-ledger] listening on http://{BIND_HOST}:{BIND_PORT} (db={DB_PATH}, sample={SAMPLE_INTERVAL_SEC}s)",
        flush=True,
    )
    httpd.serve_forever()


if __name__ == "__main__":
    main()
