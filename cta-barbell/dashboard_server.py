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
from datetime import datetime, timezone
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


SNAPSHOT_STALE_SECS = 900


def _parse_iso_utc(ts_str: str) -> float | None:
    if not ts_str:
        return None
    try:
        return datetime.strptime(ts_str, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc).timestamp()
    except ValueError:
        return None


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

    now_epoch = time.time()
    mode = str(ledger.get("mode") or state.get("mode") or "dry_run")
    snap_ts_str = str(ledger.get("ts_utc") or state.get("updated_at") or "")
    snap_epoch = _parse_iso_utc(snap_ts_str)
    snap_age = round(max(0.0, now_epoch - snap_epoch), 1) if snap_epoch is not None else None
    snap_stale = (snap_age is not None and snap_age > SNAPSHOT_STALE_SECS) or (snap_epoch is None and bool(ledger or state))

    halted = bool(ledger.get("halted") if "halted" in ledger else state.get("halted", False))
    pending_flatten = bool(ledger.get("pending_flatten") if "pending_flatten" in ledger else state.get("pending_flatten", False))
    halt_reason = str(ledger.get("halt_reason") or state.get("halt_reason") or "")
    flatten_last_error = str(ledger.get("flatten_last_error") or state.get("flatten_last_error") or "")

    cs_longs_list = ledger.get("cs_longs") if isinstance(ledger.get("cs_longs"), list) else (state.get("cur_longs") or [])
    cs_shorts_list = ledger.get("cs_shorts") if isinstance(ledger.get("cs_shorts"), list) else (state.get("cur_shorts") or [])
    cs_longs = set(cs_longs_list)
    cs_shorts = set(cs_shorts_list)

    # Resolve per-symbol positions from the SAME point-in-time source for portal & detail views.
    mids = {} if portal else _fetch_hl_mids()
    positions: list[dict] = []
    positions_available = True
    positions_note = ""
    tot_upnl = 0.0
    tot_gross = 0.0
    tot_net = 0.0

    if mode == "live":
        raw_pos = ledger.get("positions")
        reported_cnt = int(ledger.get("active_positions") or 0)
        reported_gross = float(ledger.get("gross_notional_usd") or 0.0)
        if isinstance(raw_pos, list):
            positions_available = bool(ledger.get("positions_available", True))
            for p in raw_pos:
                if not isinstance(p, dict):
                    continue
                sym = str(p.get("symbol") or "")
                qty = float(p.get("qty") or 0.0)
                if not sym or abs(qty) <= 1e-12:
                    continue
                entry_px = float(p.get("entry_px") or 0.0)
                snap_px = float(p.get("live_px") or p.get("mark_px") or entry_px)
                live_px = float(mids.get(sym, snap_px)) if (not portal and not snap_stale) else snap_px
                notional = qty * live_px
                if entry_px > 0.0:
                    upnl = qty * (live_px - entry_px)
                    ret_pct = (live_px / entry_px - 1.0) * (100.0 if qty > 0 else -100.0)
                else:
                    upnl = float(p.get("upnl_usd") or 0.0)
                    ret_pct = float(p.get("ret_pct") or 0.0)
                tot_upnl += upnl
                tot_gross += abs(notional)
                tot_net += notional
                role = str(p.get("role") or ("CS多+TS" if sym in cs_longs else ("CS空+TS" if sym in cs_shorts else "TS趋势")))
                positions.append({
                    "symbol": sym,
                    "role": role,
                    "side": "LONG" if qty > 0 else "SHORT",
                    "qty": qty,
                    "entry_px": entry_px,
                    "live_px": live_px,
                    "notional_usd": round(notional, 2),
                    "upnl_usd": round(upnl, 2),
                    "ret_pct": round(ret_pct, 2),
                })
            positions.sort(key=lambda x: -abs(x["notional_usd"]))
            active_positions = len(positions)
        elif reported_cnt > 0 or reported_gross > 1e-6:
            # Legacy/incomplete live snapshot without per-symbol details: mark explicitly unavailable!
            positions_available = False
            positions_note = "实盘快照缺少逐仓明细"
            active_positions = reported_cnt
            tot_gross = reported_gross
            tot_net = float(ledger.get("net_notional_usd") or 0.0)
            tot_upnl = float(ledger.get("upnl_usd") or 0.0)
        else:
            positions_available = True
            active_positions = 0
    else:
        # Dry-run shadow mode
        vpos = state.get("virtual_positions") or {}
        if vpos:
            for sym, rec in vpos.items():
                qty = float(rec.get("qty", 0.0))
                if abs(qty) <= 1e-12:
                    continue
                entry_px = float(rec.get("entry_px", 0.0))
                live_px = float(mids.get(sym, entry_px)) if not portal else entry_px
                notional = qty * live_px
                upnl = qty * (live_px - entry_px)
                tot_upnl += upnl
                tot_gross += abs(notional)
                tot_net += notional
                role = "CS多+TS" if sym in cs_longs else ("CS空+TS" if sym in cs_shorts else "TS趋势")
                positions.append({
                    "symbol": sym,
                    "role": role,
                    "side": "LONG" if qty > 0 else "SHORT",
                    "qty": qty,
                    "entry_px": entry_px,
                    "live_px": live_px,
                    "notional_usd": round(notional, 2),
                    "upnl_usd": round(upnl, 2),
                    "ret_pct": round(((live_px / entry_px - 1.0) * (100.0 if qty > 0 else -100.0)), 2) if entry_px > 0 else 0.0,
                })
            positions.sort(key=lambda x: -abs(x["notional_usd"]))
            active_positions = len(positions)
        elif isinstance(ledger.get("positions"), list):
            for p in ledger["positions"]:
                if isinstance(p, dict) and abs(float(p.get("qty") or 0.0)) > 1e-12:
                    positions.append(p)
                    tot_gross += abs(float(p.get("notional_usd") or 0.0))
                    tot_net += float(p.get("notional_usd") or 0.0)
                    tot_upnl += float(p.get("upnl_usd") or 0.0)
            active_positions = len(positions)
        else:
            active_positions = int(ledger.get("active_positions") or 0)
            if active_positions > 0:
                positions_available = False
                positions_note = "影子快照缺少逐仓明细"

    if mode == "live":
        live_eq = float(ledger.get("equity_usd") if ledger.get("equity_usd") is not None else (state.get("last_equity_usd") or 0.0))
        init_eq = float(ledger.get("initial_equity_usd") or state.get("initial_equity_usd") or live_eq or 1800.0)
        peak_raw = ledger.get("peak_equity_usd") if ledger.get("peak_equity_usd") is not None else state.get("peak_equity_usd")
        peak_eq = max(float(peak_raw), live_eq) if peak_raw is not None else live_eq
    else:
        live_eq = (
            float(state.get("virtual_cash_usd", 1800.0)) + tot_upnl
            if (state and not portal)
            else float(ledger.get("equity_usd") if ledger.get("equity_usd") is not None else (state.get("last_equity_usd") or 1800.0))
        )
        init_eq = float(ledger.get("initial_equity_usd") or state.get("initial_equity_usd") or 1800.0)
        peak_raw = ledger.get("peak_equity_usd") if ledger.get("peak_equity_usd") is not None else state.get("peak_equity_usd")
        peak_eq = max(float(peak_raw), live_eq) if peak_raw is not None else live_eq

    dd_usd = round(max(0.0, peak_eq - live_eq), 2)
    max_dd = round(max(float(ledger.get("max_dd_usd") or 0.0), float(state.get("max_dd_usd") or 0.0), dd_usd), 2)
    gross_out = round(tot_gross if (positions_available and positions) else float(ledger.get("gross_notional_usd") or 0.0), 2)
    net_out = round(tot_net if (positions_available and positions) else float(ledger.get("net_notional_usd") or 0.0), 2)

    if portal:
        return {
            "service": service,
            "mode": mode,
            "halted": halted,
            "pending_flatten": pending_flatten,
            "equity_usd": round(live_eq, 2),
            "initial_equity_usd": round(init_eq, 2),
            "peak_equity_usd": round(peak_eq, 2),
            "drawdown_usd": dd_usd,
            "max_dd_usd": max_dd,
            "hard_dd_kill_usd": float(ledger.get("hard_dd_kill_usd", 250.0)),
            "active_positions": active_positions,
            "positions_available": positions_available,
            "gross_notional_usd": gross_out,
            "net_notional_usd": net_out,
            "cum_fees_usd": round(float(ledger.get("cum_fees_usd", state.get("cum_fees_usd", 0.0))), 4),
            "cum_funding_usd": round(float(ledger.get("cum_funding_usd", state.get("cum_funding_usd", 0.0))), 4),
            "cs_longs": cs_longs_list,
            "cs_shorts": cs_shorts_list,
            "updated_at": snap_ts_str,
            "snapshot_age_secs": snap_age,
            "snapshot_stale": snap_stale,
        }

    return {
        "server_ts": now_epoch,
        "service": service,
        "services": {"live": svc_live, "dryrun": svc_dry},
        "mode": mode,
        "halted": halted,
        "halt_reason": halt_reason,
        "pending_flatten": pending_flatten,
        "flatten_last_error": flatten_last_error,
        "equity_usd": round(live_eq, 2),
        "init_equity_usd": round(init_eq, 2),
        "initial_equity_usd": round(init_eq, 2),
        "net_pnl_usd": round(live_eq - init_eq, 2),
        "upnl_usd": round(tot_upnl, 2),
        "peak_equity_usd": round(peak_eq, 2),
        "drawdown_usd": dd_usd,
        "max_dd_usd": max_dd,
        "hard_dd_kill_usd": float(ledger.get("hard_dd_kill_usd", 250.0)),
        "active_positions": active_positions,
        "positions_available": positions_available,
        "positions_note": positions_note,
        "gross_notional_usd": gross_out,
        "net_notional_usd": net_out,
        "cum_fees_usd": round(float(ledger.get("cum_fees_usd", state.get("cum_fees_usd", 0.0))), 4),
        "cum_funding_usd": round(float(ledger.get("cum_funding_usd", state.get("cum_funding_usd", 0.0))), 4),
        "rebalance_count": int(state.get("rebalance_count", 0)),
        "last_rebal_slot": state.get("last_rebal_slot", ""),
        "updated_at": snap_ts_str,
        "snapshot_age_secs": snap_age,
        "snapshot_stale": snap_stale,
        "cs_longs": cs_longs_list,
        "cs_shorts": cs_shorts_list,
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
