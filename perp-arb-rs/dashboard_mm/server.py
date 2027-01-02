#!/usr/bin/env python3
"""Read-only Web Dashboard for `hl-mm` (127.0.0.1:9104).

Supports both Goal B LIVE (`hl-mm-live.service` / `logs/mm-live/`, DEFAULT when active)
and SHADOW (`hl-mm-rs.service` / `logs/mm/`) with 1-click switching via `?instance=live|shadow`.
Zero external dependencies (Python 3.11 stdlib only).
"""
from __future__ import annotations

import json
import os
import subprocess
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path("/root/code/entropy/perp-arb-rs")
HTML_PATH = ROOT / "dashboard_mm" / "index.html"
LAB_PAGE = HTML_PATH.with_name("actions.html")
LAB_DATA = Path("/var/lib/entropy-mm-watch/dashboard.json")

BIND_HOST = os.environ.get("MM_WEB_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("MM_WEB_PORT", "9104"))

INSTANCES = {
    "live": {
        "unit": "hl-mm-live.service",
        "dir": ROOT / "logs" / "mm-live",
        "label": "LIVE 实盘 (Slot 2)",
    },
    "shadow": {
        "unit": "hl-mm-rs.service",
        "dir": ROOT / "logs" / "mm",
        "label": "SHADOW 影子仿真",
    },
}


def _read_service_status(unit: str) -> dict:
    try:
        out = subprocess.check_output(
            [
                "systemctl",
                "show",
                unit,
                "--property=ActiveState,SubState,MainPID,MemoryCurrent,ActiveEnterTimestampMonotonic",
            ],
            text=True,
            timeout=1.5,
        )
        kv = {}
        for ln in out.splitlines():
            if "=" in ln:
                k, v = ln.split("=", 1)
                kv[k.strip()] = v.strip()
        active = kv.get("ActiveState") == "active"
        pid = int(kv.get("MainPID", "0") or 0)
        mem_raw = kv.get("MemoryCurrent", "")
        mem_mb = round(int(mem_raw) / (1024 * 1024), 1) if mem_raw.isdigit() else 0.0
        return {
            "unit": unit,
            "active": active,
            "state": kv.get("ActiveState", "unknown"),
            "sub_state": kv.get("SubState", ""),
            "pid": pid,
            "memory_mb": mem_mb,
        }
    except Exception as e:
        return {"unit": unit, "active": False, "state": "error", "error": str(e)}


def _read_jsonl_tail(path: Path, limit: int = 80) -> list[dict]:
    if limit <= 0:
        return []
    out = []
    try:
        with path.open("rb") as f:
            pos = f.seek(0, os.SEEK_END)
            partial = b""
            while pos:
                size = min(pos, 65536)
                pos -= size
                f.seek(pos)
                lines = (f.read(size) + partial).split(b"\n")
                partial = lines.pop(0) if pos else b""
                for line in reversed(lines):
                    if not line.strip():
                        continue
                    try:
                        out.append(json.loads(line.decode("utf-8", errors="ignore")))
                    except ValueError:
                        continue
                    if len(out) == limit:
                        return out[::-1]
    except OSError:
        return []
    return out[::-1]


def _default_instance() -> str:
    live_st = _read_service_status(INSTANCES["live"]["unit"])
    if live_st.get("active") or (INSTANCES["live"]["dir"] / "state.json").exists():
        return "live"
    return "shadow"


def _build_api_state(instance: str | None = None, *, portal: bool = False) -> dict:
    inst_key = instance if instance in INSTANCES else _default_instance()
    cfg = INSTANCES[inst_key]
    log_dir: Path = cfg["dir"]
    service = _read_service_status(cfg["unit"])
    other_key = "shadow" if inst_key == "live" else "live"
    other_svc = _read_service_status(INSTANCES[other_key]["unit"])

    state = {}
    state_path = log_dir / "state.json"
    if state_path.exists():
        try:
            state = json.loads(state_path.read_text(encoding="utf-8"))
        except Exception:
            state = {}

    instances_meta = {
        inst_key: {"active": service.get("active", False), "unit": cfg["unit"], "label": cfg["label"]},
        other_key: {"active": other_svc.get("active", False), "unit": INSTANCES[other_key]["unit"], "label": INSTANCES[other_key]["label"]},
    }

    if portal:
        tracks = [t for t in (state.get("tracks") or []) if (t.get("symbols_loaded") or 0) > 0]
        syms = state.get("symbols") or []
        return {
            "instance": inst_key,
            "instances": instances_meta,
            "service": service,
            "state": {
                "mode": state.get("mode"),
                "uptime_sec": state.get("uptime_sec", 0),
                "capital_usd": state.get("capital_usd", 0.0),
                "equity_usd": state.get("equity_usd", 0.0),
                "total_net_pnl_usd": state.get("total_net_pnl_usd", 0.0),
                "daily_net_pnl_usd": state.get("daily_net_pnl_usd", 0.0),
                "max_drawdown_usd": state.get("max_drawdown_usd", 0.0),
                "total_fills": state.get("total_fills", 0),
                "total_volume_usd": state.get("total_volume_usd", 0.0),
                "total_fees_usd": state.get("total_fees_usd", 0.0),
                "total_gross_notional_usd": state.get("total_gross_notional_usd", 0.0),
                "open_markout_15s_bps": state.get("open_markout_15s_bps", 0.0),
                "daily_halted": state.get("daily_halted", False),
                "quota": state.get("quota") or {},
                "tracks": tracks,
                "symbols": [
                    {
                        "symbol": s.get("symbol"),
                        "track": s.get("track"),
                        "status": s.get("status"),
                        "spread_bps": s.get("spread_bps", 0.0),
                        "notional_usd": s.get("notional_usd", 0.0),
                        "qty": s.get("qty", 0.0),
                        "fills": s.get("fill_count", 0),
                        "net_pnl_usd": s.get("net_pnl_usd", 0.0),
                    }
                    for s in syms[:10]
                ],
            },
        }

    fills = _read_jsonl_tail(log_dir / "fills.jsonl", limit=80)
    fills.reverse()
    equity_curve = _read_jsonl_tail(log_dir / "equity.jsonl", limit=360)
    return {
        "server_ts": time.time(),
        "instance": inst_key,
        "instances": instances_meta,
        "service": service,
        "state": state,
        "fills": fills,
        "equity_curve": equity_curve,
    }


_snapshot_lock = threading.Lock()
_rebuild_lock = threading.Lock()
_snapshots: dict[str, dict] = {}
_last_views: dict[str, float] = {}


def _state_payload(instance: str | None = None, *, refresh: bool = False) -> bytes:
    inst_key = instance if instance in INSTANCES else _default_instance()
    with _snapshot_lock:
        now = time.monotonic()
        snap = _snapshots.get(inst_key)
        if not refresh:
            _last_views[inst_key] = now
            if snap and now - snap.get("ts", float("-inf")) < 3.5:
                return snap["payload"]
    with _rebuild_lock:
        with _snapshot_lock:
            snap = _snapshots.get(inst_key)
            if snap and snap.get("ts", float("-inf")) >= now:
                return snap["payload"]
        payload = json.dumps(_build_api_state(inst_key), ensure_ascii=False, separators=(",", ":")).encode()
        with _snapshot_lock:
            _snapshots[inst_key] = {"ts": time.monotonic(), "payload": payload}
        return payload


def _snapshot_worker():
    while True:
        time.sleep(2)
        with _snapshot_lock:
            active_keys = [k for k, t in _last_views.items() if time.monotonic() - t <= 12]
        for k in active_keys:
            try:
                _state_payload(k, refresh=True)
            except Exception as exc:
                print(f"[hl-mm-web] snapshot({k}) failed: {type(exc).__name__}", flush=True)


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
        inst = (qs.get("instance") or [None])[0]
        if inst not in INSTANCES:
            inst = None

        if path in ("/", "/index.html"):
            if HTML_PATH.exists():
                self._send(200, HTML_PATH.read_bytes(), "text/html; charset=utf-8")
            else:
                self._send(404, b"index.html missing", "text/plain; charset=utf-8")
            return
        if path in ("/actions", "/actions/", "/api/actions"):
            api = path == "/api/actions"
            try:
                body = (LAB_DATA if api else LAB_PAGE).read_bytes()
            except OSError:
                self._send(503, b'{"error":"action observer unavailable"}', "application/json")
                return
            self._send(200, body, "application/json; charset=utf-8" if api else "text/html; charset=utf-8")
            return
        if path == "/api/state":
            portal = qs.get("view") == ["portal"]
            if portal:
                payload = json.dumps(_build_api_state(inst, portal=True), ensure_ascii=False).encode()
            else:
                payload = _state_payload(inst)
            self._send(200, payload, "application/json; charset=utf-8")
            return
        if path == "/health":
            self._send(200, b'{"ok":true}', "application/json")
            return
        self._send(404, b'{"error":"not found"}', "application/json")


def main() -> None:
    srv = ThreadingHTTPServer((BIND_HOST, BIND_PORT), Handler)
    srv.daemon_threads = True
    print(f"[hl-mm-web] listening on http://{BIND_HOST}:{BIND_PORT} (live+shadow)", flush=True)
    threading.Thread(target=_snapshot_worker, daemon=True).start()
    srv.serve_forever()


if __name__ == "__main__":
    main()
