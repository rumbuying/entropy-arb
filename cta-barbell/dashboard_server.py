#!/usr/bin/env python3
"""Read-only Web Dashboard for Goal B Slot 3 Dual-Engine Momentum Barbell (127.0.0.1:9105).

Zero external dependencies (Python 3.11 stdlib only, <20 MB RSS).
Reads `cta-barbell/logs/{state.json,ledger_snapshot.json,rebalances.jsonl}` and live HL mids.
"""
from __future__ import annotations

import json
import os
import subprocess
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path("/root/code/entropy/cta-barbell")
LOGS = ROOT / "logs"
STATE_PATH = LOGS / "state.json"
LEDGER_PATH = LOGS / "ledger_snapshot.json"
REBAL_PATH = LOGS / "rebalances.jsonl"
HTML_PATH = ROOT / "dashboard.html"

BIND_HOST = os.environ.get("CTA_WEB_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("CTA_WEB_PORT", "9106"))

_mid_cache = {"ts": 0.0, "mids": {}}


def _fetch_hl_mids() -> dict[str, float]:
    now = time.monotonic()
    if now - _mid_cache["ts"] < 10.0 and _mid_cache["mids"]:
        return _mid_cache["mids"]
    try:
        req = urllib.request.Request(
            "https://api.hyperliquid.xyz/info",
            data=b'{"type":"allMids"}',
            headers={"Content-Type": "application/json"},
        )
        raw = json.loads(urllib.request.urlopen(req, timeout=4).read())
        mids = {k: float(v) for k, v in raw.items() if not k.startswith("@")}
        _mid_cache["ts"] = now
        _mid_cache["mids"] = mids
        return mids
    except Exception:
        return _mid_cache["mids"]


def _read_service_status(unit: str) -> dict:
    try:
        out = subprocess.check_output(
            ["systemctl", "show", unit, "--property=ActiveState,SubState,MainPID,MemoryCurrent"],
            text=True,
            timeout=1.5,
        )
        kv = {}
        for ln in out.splitlines():
            if "=" in ln:
                k, v = ln.split("=", 1)
                kv[k.strip()] = v.strip()
        mem_raw = kv.get("MemoryCurrent", "")
        mem_mb = round(int(mem_raw) / (1024 * 1024), 1) if mem_raw.isdigit() else 0.0
        return {
            "unit": unit,
            "active": kv.get("ActiveState") == "active",
            "state": kv.get("ActiveState", "unknown"),
            "pid": int(kv.get("MainPID", "0") or 0),
            "memory_mb": mem_mb,
        }
    except Exception as e:
        return {"unit": unit, "active": False, "state": "error", "error": str(e)}


def _read_jsonl_tail(path: Path, limit: int = 40) -> list[dict]:
    out = []
    try:
        lines = path.read_text(encoding="utf-8", errors="ignore").splitlines()
        for ln in reversed(lines[-limit * 2 :]):
            if not ln.strip():
                continue
            try:
                out.append(json.loads(ln))
            except ValueError:
                continue
            if len(out) >= limit:
                break
    except OSError:
        return []
    return out


def _build_state(*, portal: bool = False) -> dict:
    svc_live = _read_service_status("cta-barbell-live.service")
    svc_dry = _read_service_status("cta-barbell-dryrun.service")
    service = svc_live if svc_live.get("active") else svc_dry

    state = {}
    if STATE_PATH.exists():
        try:
            state = json.loads(STATE_PATH.read_text(encoding="utf-8"))
        except Exception:
            state = {}
    ledger = {}
    if LEDGER_PATH.exists():
        try:
            ledger = json.loads(LEDGER_PATH.read_text(encoding="utf-8"))
        except Exception:
            ledger = {}

    if portal:
        return {
            "service": service,
            "mode": state.get("mode") or ledger.get("mode") or "dry_run",
            "halted": bool(state.get("halted", False)),
            "equity_usd": ledger.get("equity_usd", state.get("last_equity_usd", 1800.0)),
            "peak_equity_usd": ledger.get("peak_equity_usd", state.get("peak_equity_usd", 1800.0)),
            "drawdown_usd": ledger.get("drawdown_usd", 0.0),
            "max_dd_usd": ledger.get("max_dd_usd", state.get("max_dd_usd", 0.0)),
            "hard_dd_kill_usd": ledger.get("hard_dd_kill_usd", 250.0),
            "active_positions": ledger.get("active_positions", len(state.get("virtual_positions") or {})),
            "gross_notional_usd": ledger.get("gross_notional_usd", 0.0),
            "net_notional_usd": ledger.get("net_notional_usd", 0.0),
            "cum_fees_usd": ledger.get("cum_fees_usd", state.get("cum_fees_usd", 0.0)),
            "cum_funding_usd": ledger.get("cum_funding_usd", state.get("cum_funding_usd", 0.0)),
            "cs_longs": state.get("cur_longs") or ledger.get("cs_longs") or [],
            "cs_shorts": state.get("cur_shorts") or ledger.get("cs_shorts") or [],
            "updated_at": state.get("updated_at") or ledger.get("ts_utc") or "",
        }

    mids = _fetch_hl_mids()
    vpos = state.get("virtual_positions") or {}
    positions = []
    tot_upnl = 0.0
    tot_gross = 0.0
    tot_net = 0.0
    cs_longs = set(state.get("cur_longs") or [])
    cs_shorts = set(state.get("cur_shorts") or [])

    for sym, rec in vpos.items():
        qty = float(rec.get("qty", 0.0))
        entry_px = float(rec.get("entry_px", 0.0))
        live_px = mids.get(sym, entry_px)
        notional = qty * live_px
        upnl = qty * (live_px - entry_px)
        tot_upnl += upnl
        tot_gross += abs(notional)
        tot_net += notional
        role = "CS多+TS" if sym in cs_longs else ("CS空+TS" if sym in cs_shorts else "TS趋势")
        positions.append(
            {
                "symbol": sym,
                "role": role,
                "side": "LONG" if qty > 0 else "SHORT",
                "qty": qty,
                "entry_px": entry_px,
                "live_px": live_px,
                "notional_usd": round(notional, 2),
                "upnl_usd": round(upnl, 2),
                "ret_pct": round(((live_px / entry_px - 1.0) * (100.0 if qty > 0 else -100.0)), 2) if entry_px > 0 else 0.0,
            }
        )
    positions.sort(key=lambda x: -abs(x["notional_usd"]))

    live_eq = (
        float(state.get("virtual_cash_usd", 1800.0)) + tot_upnl
        if (state.get("mode") != "live")
        else float(ledger.get("equity_usd", state.get("last_equity_usd", 1800.0)))
    )
    peak_eq = max(float(state.get("peak_equity_usd", live_eq)), live_eq)

    return {
        "server_ts": time.time(),
        "service": service,
        "services": {"live": svc_live, "dryrun": svc_dry},
        "mode": state.get("mode") or "dry_run",
        "halted": bool(state.get("halted", False)),
        "halt_reason": state.get("halt_reason", ""),
        "equity_usd": round(live_eq, 2),
        "init_equity_usd": 1800.0,
        "net_pnl_usd": round(live_eq - 1800.0, 2),
        "upnl_usd": round(tot_upnl, 2),
        "peak_equity_usd": round(peak_eq, 2),
        "drawdown_usd": round(peak_eq - live_eq, 2),
        "max_dd_usd": round(max(float(state.get("max_dd_usd", 0.0)), peak_eq - live_eq), 2),
        "hard_dd_kill_usd": float(ledger.get("hard_dd_kill_usd", 250.0)),
        "gross_notional_usd": round(tot_gross or ledger.get("gross_notional_usd", 0.0), 2),
        "net_notional_usd": round(tot_net or ledger.get("net_notional_usd", 0.0), 2),
        "cum_fees_usd": round(float(state.get("cum_fees_usd", 0.0)), 4),
        "cum_funding_usd": round(float(state.get("cum_funding_usd", 0.0)), 4),
        "rebalance_count": int(state.get("rebalance_count", 0)),
        "last_rebal_slot": state.get("last_rebal_slot", ""),
        "updated_at": state.get("updated_at", ""),
        "cs_longs": state.get("cur_longs") or [],
        "cs_shorts": state.get("cur_shorts") or [],
        "positions": positions,
        "rebalances": _read_jsonl_tail(REBAL_PATH, limit=30),
    }


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt: str, *args) -> None:
        return

    def _send(self, code: int, body: bytes, ctype: str) -> None:
        try:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store, no-cache, must-revalidate")
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self) -> None:
        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path
        qs = urllib.parse.parse_qs(parsed.query)
        if path in ("/", "/index.html"):
            if HTML_PATH.exists():
                self._send(200, HTML_PATH.read_bytes(), "text/html; charset=utf-8")
            else:
                self._send(404, b"dashboard.html missing", "text/plain; charset=utf-8")
            return
        if path == "/api/state":
            portal = qs.get("view") == ["portal"]
            payload = json.dumps(_build_state(portal=portal), ensure_ascii=False).encode()
            self._send(200, payload, "application/json; charset=utf-8")
            return
        if path == "/health":
            self._send(200, b'{"ok":true}', "application/json")
            return
        self._send(404, b'{"error":"not found"}', "application/json")


def main() -> None:
    srv = ThreadingHTTPServer((BIND_HOST, BIND_PORT), Handler)
    srv.daemon_threads = True
    print(f"[cta-barbell-web] listening on http://{BIND_HOST}:{BIND_PORT}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
