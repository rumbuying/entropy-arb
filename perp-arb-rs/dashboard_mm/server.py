#!/usr/bin/env python3
"""Read-only Web Dashboard for `hl-mm` Ultra-Short-Term External-Leader Pure-Maker MM (127.0.0.1:9104).

Zero external dependencies (Python 3.11 stdlib only). Reads atomic `logs/mm/state.json`,
`logs/mm/fills.jsonl`, and `logs/mm/equity.jsonl` with zero interference to the Rust engine.
"""
from __future__ import annotations

import json
import os
import subprocess
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path("/root/code/entropy/perp-arb-rs")
MM_LOGS = ROOT / "logs" / "mm"
STATE_PATH = MM_LOGS / "state.json"
FILLS_PATH = MM_LOGS / "fills.jsonl"
EQUITY_PATH = MM_LOGS / "equity.jsonl"
HTML_PATH = ROOT / "dashboard_mm" / "index.html"

BIND_HOST = os.environ.get("MM_WEB_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("MM_WEB_PORT", "9104"))
SERVICE_UNIT = "hl-mm-rs.service"


def _read_service_status() -> dict:
    try:
        out = subprocess.check_output(
            [
                "systemctl",
                "show",
                SERVICE_UNIT,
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
            "unit": SERVICE_UNIT,
            "active": active,
            "state": kv.get("ActiveState", "unknown"),
            "sub_state": kv.get("SubState", ""),
            "pid": pid,
            "memory_mb": mem_mb,
        }
    except Exception as e:
        return {"unit": SERVICE_UNIT, "active": False, "state": "error", "error": str(e)}


def _read_jsonl_tail(path: Path, limit: int = 80) -> list[dict]:
    if limit <= 0:
        return []
    out = []
    # Read backward in chunks so the cost of polling is independent of log age.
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


def _build_api_state(*, portal=False) -> dict:
    service = _read_service_status()
    state = {}
    if STATE_PATH.exists():
        try:
            state = json.loads(STATE_PATH.read_text(encoding="utf-8"))
        except Exception:
            state = {}
    if portal:
        return {"service": service, "state": {"mode": state.get("mode")}}
    fills = _read_jsonl_tail(FILLS_PATH, limit=80)
    fills.reverse()
    equity_curve = _read_jsonl_tail(EQUITY_PATH, limit=360)
    return {
        "server_ts": time.time(),
        "service": service,
        "state": state,
        "fills": fills,
        "equity_curve": equity_curve,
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
        path = self.path.split("?", 1)[0]
        if path in ("/", "/index.html"):
            if HTML_PATH.exists():
                self._send(200, HTML_PATH.read_bytes(), "text/html; charset=utf-8")
            else:
                self._send(404, b"index.html missing", "text/plain; charset=utf-8")
            return
        if path == "/api/state":
            portal = urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query).get("view") == ["portal"]
            payload = json.dumps(_build_api_state(portal=portal), ensure_ascii=False).encode("utf-8")
            self._send(200, payload, "application/json; charset=utf-8")
            return
        if path == "/health":
            self._send(200, b'{"ok":true}', "application/json")
            return
        self._send(404, b'{"error":"not found"}', "application/json")


def main() -> None:
    srv = ThreadingHTTPServer((BIND_HOST, BIND_PORT), Handler)
    srv.daemon_threads = True
    print(f"[hl-mm-web] listening on http://{BIND_HOST}:{BIND_PORT}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
