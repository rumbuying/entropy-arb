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
import urllib.request
from datetime import datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

from ledger_store import CST_TZ, LedgerStore

HERE = Path(__file__).resolve().parent
ENTROPY_ENV_PATH = Path(os.environ.get("ENTROPY_ENV_PATH", "/root/code/entropy/.env"))
DB_PATH = Path(os.environ.get("LEDGER_DB_PATH", str(HERE / "data" / "ledger.sqlite3")))
TG_STATE_PATH = Path(os.environ.get("LEDGER_TG_STATE_PATH", str(HERE / "data" / "tg_digest_state.json")))
HTML_PATH = HERE / "index.html"
BIND_HOST = os.environ.get("LEDGER_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("LEDGER_PORT", "9102"))
SAMPLE_INTERVAL_SEC = int(os.environ.get("LEDGER_SAMPLE_SEC", "60"))
DIGEST_HOUR_CST = int(os.environ.get("LEDGER_TG_DIGEST_HOUR", "8"))
DIGEST_MIN_CST = int(os.environ.get("LEDGER_TG_DIGEST_MIN", "5"))
LEDGER_PUBLIC_URL = os.environ.get("LEDGER_PUBLIC_URL", "https://taoli.coinfetcher.xyz/ledger/")

STORE: LedgerStore | None = None
STOP_EVENT = threading.Event()
LAST_SAMPLE_TS = 0.0
LAST_SAMPLE_ERR = ""


def load_telegram_credentials() -> tuple[str, str] | None:
    """Read TG_BOT_TOKEN & TG_CHAT_ID from env or `/root/code/entropy/.env` (supports live reload)."""
    tok = (os.environ.get("LEDGER_TG_BOT_TOKEN") or os.environ.get("TG_BOT_TOKEN") or "").strip()
    chat = (os.environ.get("LEDGER_TG_CHAT_ID") or os.environ.get("TG_CHAT_ID") or "").strip()
    if (not tok or not chat) and ENTROPY_ENV_PATH.exists():
        try:
            env_map: dict[str, str] = {}
            for raw in ENTROPY_ENV_PATH.read_text(encoding="utf-8", errors="ignore").splitlines():
                s = raw.strip()
                if not s or s.startswith("#") or "=" not in s:
                    continue
                k, v = s.split("=", 1)
                env_map[k.strip()] = v.strip().strip('"').strip("'")
            tok = tok or env_map.get("LEDGER_TG_BOT_TOKEN") or env_map.get("TG_BOT_TOKEN") or ""
            chat = chat or env_map.get("LEDGER_TG_CHAT_ID") or env_map.get("TG_CHAT_ID") or ""
        except OSError:
            pass
    if tok and chat:
        return tok, chat
    return None


def send_telegram_message(text: str) -> tuple[bool, str]:
    creds = load_telegram_credentials()
    if not creds:
        return False, "TG_BOT_TOKEN / TG_CHAT_ID not configured"
    tok, chat = creds
    url = f"https://api.telegram.org/bot{tok}/sendMessage"
    payload = json.dumps(
        {
            "chat_id": chat,
            "text": text,
            "disable_web_page_preview": True,
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=payload,
        headers={"Content-Type": "application/json", "User-Agent": "entropy-ledger/1.0"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=10.0) as resp:
            if resp.status == 200:
                return True, "ok"
            return False, f"HTTP {resp.status}"
    except Exception as exc:
        return False, str(exc)


def format_daily_digest(report: dict) -> str:
    """Format a concise, scannable Telegram daily review summary from `get_daily_report()`."""
    d_str = report.get("date_cst") or "--"
    t = report.get("total") or {}
    sv = report.get("services") or {}
    arb = sv.get("arb") or {}
    vol = sv.get("vol") or {}
    grid = sv.get("grid") or {}

    pnl = float(t.get("pnl_usd") or 0.0)
    roi = float(t.get("roi_pct") or 0.0)
    open_eq = float(t.get("open_equity_usd") or 0.0)
    close_eq = float(t.get("close_equity_usd") or 0.0)
    raw_ch = float(t.get("raw_change_usd") or 0.0)
    dep = float(t.get("net_deposit_usd") or 0.0)
    icon = "📈" if pnl >= 0 else "📉"

    lines = [
        f"{icon} Entropy 每日复盘日报 · {d_str}",
        f"总权益: ${open_eq:,.2f} → ${close_eq:,.2f} (账面 {raw_ch:+,.2f})",
    ]
    if abs(dep) > 0.005:
        lines.append(f"当日净出入金: ${dep:+,.2f} (已从收益剔除)")
    lines.append(f"真实净收益: ${pnl:+,.2f} (ROI {roi:+.2f}%)")
    lines.append("")
    lines.append("三大服务明细:")
    lines.append(
        f"• 套利: ${float(arb.get('pnl_usd') or 0.0):+.2f} "
        f"(已平 ${float(arb.get('closed_pnl_usd') or 0.0):+.2f} · 浮盈 ${float(arb.get('open_mtm_residual_usd') or 0.0):+.2f})"
    )
    lines.append(
        f"• 刷量: ${float(vol.get('pnl_usd') or 0.0):+.2f} "
        f"(量 ${float(vol.get('volume_usd') or 0.0):,.0f} · 磨损 {float(vol.get('wear_bps') or 0.0):.2f}bp)"
    )
    lines.append(
        f"• 网格: ${float(grid.get('pnl_usd') or 0.0):+.2f} "
        f"(已实现 ${float(grid.get('realized_delta_usd') or 0.0):+.2f} · 浮盈 ${float(grid.get('unrealized_delta_usd') or 0.0):+.2f})"
    )

    drivers = [d for d in (report.get("top_drivers") or []) if abs(float(d.get("pnl_usd") or 0.0)) >= 0.01][:3]
    if drivers:
        lines.append("")
        lines.append("Top 3 盈亏来源:")
        for d in drivers:
            lines.append(f"• [{d.get('service_label')}] {d.get('title')}: ${float(d.get('pnl_usd') or 0.0):+.2f}")

    short_v = {
        "hl-arb": "HL-套利",
        "hl-grid": "HL-网格",
        "lighter-main": "Lighter-Main",
        "lighter-rh": "Lighter-RH",
        "bulk-arb": "Bulk-Arb",
        "bulk": "Bulk-Grid",
        "popdex": "PopDEX",
        "arcus": "Arcus",
    }
    venues = report.get("venues") or []
    if venues:
        lines.append("")
        lines.append("各池变动 (日末 / 纯变动):")
        for v in venues[:8]:
            vkey = str(v.get("venue") or "")
            lbl = short_v.get(vkey, str(v.get("label") or vkey).split(" (")[0])
            dep_v = float(v.get("deposit_usd") or 0.0)
            dep_tag = f" [入金${dep_v:+.0f}]" if abs(dep_v) > 0.5 else ""
            lines.append(
                f"• {lbl}: ${float(v.get('close_usd') or 0.0):,.2f} ({float(v.get('trading_delta_usd') or 0.0):+.2f}){dep_tag}"
            )

    lines.append("")
    lines.append(f"看板详情: {LEDGER_PUBLIC_URL}?date={d_str}#daily")
    return "\n".join(lines)


def _read_last_digest_date() -> str:
    try:
        if TG_STATE_PATH.exists():
            return str(json.loads(TG_STATE_PATH.read_text(encoding="utf-8")).get("last_sent_date") or "")
    except Exception:
        pass
    return ""


def _write_last_digest_date(date_cst: str) -> None:
    try:
        TG_STATE_PATH.parent.mkdir(parents=True, exist_ok=True)
        TG_STATE_PATH.write_text(
            json.dumps({"last_sent_date": date_cst, "sent_ts": int(time.time())}, indent=2) + "\n",
            encoding="utf-8",
        )
    except OSError:
        pass


def maybe_send_morning_digest() -> None:
    """Send yesterday's daily review digest once per day between 08:05 and 08:59 CST."""
    assert STORE is not None
    if not load_telegram_credentials():
        return
    now_cst = datetime.now(CST_TZ)
    if now_cst.hour != DIGEST_HOUR_CST or now_cst.minute < DIGEST_MIN_CST:
        return
    yday = (now_cst - timedelta(days=1)).strftime("%Y-%m-%d")
    if _read_last_digest_date() == yday:
        return
    try:
        rep = STORE.get_daily_report(date_cst=yday)
        if not rep.get("has_data"):
            return
        ok, err = send_telegram_message(format_daily_digest(rep))
        if ok:
            _write_last_digest_date(yday)
            print(f"[entropy-ledger] sent Telegram daily review digest for {yday}", flush=True)
        else:
            print(f"[entropy-ledger] Telegram digest failed ({yday}): {err}", file=sys.stderr, flush=True)
    except Exception as exc:
        print(f"[entropy-ledger] Telegram digest error: {exc}", file=sys.stderr, flush=True)


def run_sampler_once() -> None:
    global LAST_SAMPLE_TS, LAST_SAMPLE_ERR
    assert STORE is not None
    try:
        STORE.sample_live()
        STORE.rebuild_daily_ledger()
        LAST_SAMPLE_TS = time.time()
        LAST_SAMPLE_ERR = ""
        maybe_send_morning_digest()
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

        if path == "/api/telegram/test":
            try:
                body = self._read_json_body()
                dt = str(body.get("date") or "yesterday")
                rep = STORE.get_daily_report(date_cst=dt)
                msg = format_daily_digest(rep)
                ok, err = send_telegram_message(msg)
                self._send_json(200 if ok else 400, {"ok": ok, "error": None if ok else err, "date_cst": rep.get("date_cst"), "preview": msg})
            except Exception as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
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
