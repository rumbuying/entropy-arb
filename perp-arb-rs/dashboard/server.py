#!/usr/bin/env python3
"""Read-only lightweight dashboard server for perp-arb-rs (127.0.0.1:9101).

Zero external dependencies (Python 3.11 stdlib only). Never touches or mutates
the live Rust trading engine; aggregates 127.0.0.1:9100/health, logs/*.jsonl,
logs/run-24h.log, config/strategy.toml, and systemd unit metadata.
"""
from __future__ import annotations

import base64
import concurrent.futures
import hashlib
import hmac
import json
import os
import re
import sqlite3
import subprocess
import threading
import time
import tomllib
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from zoneinfo import ZoneInfo

ROOT = Path("/root/code/entropy/perp-arb-rs")
LOGS_DIR = ROOT / "logs"
CONFIG_PATH = ROOT / "config" / "strategy.toml"
HTML_PATH = ROOT / "dashboard" / "index.html"
OPS_HTML_PATH = ROOT / "dashboard" / "ops.html"
OPS_AUDIT_PATH = LOGS_DIR / "ops_audit.jsonl"
HEALTH_URL = "http://127.0.0.1:9100/health"
SERVICE_NAME = "perp-arb-rs.service"
BIND_HOST = os.environ.get("ARB_WEB_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("ARB_WEB_PORT", "9101"))

# Strict allow-list of systemd units manageable from the Ops page (no arbitrary unit names!)
MANAGED_SERVICES = [
    {
        "unit": "perp-arb-rs.service",
        "label": "Rust 套利引擎",
        "group": "trading",
        "desc": "八所跨所费率套利 + 美股狙击主引擎（127.0.0.1:9100）",
        "can_stop": True,
        "dashboard_href": "/arb/",
    },
    {
        "unit": "perp-grid-rs.service",
        "label": "Rust 多所网格引擎",
        "group": "trading",
        "desc": "Hyperliquid / Bulk / Arcus 多所网格实盘引擎",
        "can_stop": True,
        "dashboard_href": "/grid/",
    },
    {
        "unit": "perp-vol-rs.service",
        "label": "Rust 刷量做市引擎",
        "group": "trading",
        "desc": "三轨低磨损做市与 OI 维护引擎",
        "can_stop": True,
        "dashboard_href": "/vol/",
    },
    {
        "unit": "hyperevm-mev-shadow.service",
        "label": "HyperEVM 闪电清算引擎",
        "group": "trading",
        "desc": "Stage 1 零本金原子闪电清算引擎（Felix Morpho + HyperLend Aave V3）",
        "can_stop": True,
        "dashboard_href": "/mev/",
    },
    {
        "unit": "base-mev-liquidator.service",
        "label": "Base 闪电清算引擎",
        "group": "trading",
        "desc": "Base 主网 Morpho Blue + Aave V3 零本金原子闪电清算引擎",
        "can_stop": True,
        "dashboard_href": "/mev/?chain=base",
    },
    {
        "unit": "hl-mm-rs.service",
        "label": "Rust 超短线纯 Maker 做市",
        "group": "trading",
        "desc": "外盘锚定超短线纯 Maker 引擎（Track1 io↔xyz 0.3bp + Track2 HL↔BN 1.5bp）",
        "can_stop": True,
        "dashboard_href": "/mm/",
    },
    {
        "unit": "hl-mm-web.service",
        "label": "纯 Maker 做市监控面板",
        "group": "infra",
        "desc": "hl-mm 只读监控面板 Web 服务（127.0.0.1:9104）",
        "can_stop": True,
        "dashboard_href": "/mm/",
    },
    {
        "unit": "entropy-ledger.service",
        "label": "量化总账本 & TG Bot",
        "group": "infra",
        "desc": "资产归因总账本、日报播报与 Telegram 通知中心（127.0.0.1:9102）",
        "can_stop": True,
        "dashboard_href": "/ledger/",
    },
    {
        "unit": "entropy-tick-recorder.service",
        "label": "微结构行情录制",
        "group": "infra",
        "desc": "只读零干扰 L2 / Tick 盘口录制守护进程",
        "can_stop": True,
        "dashboard_href": "",
    },
    {
        "unit": "hyperevm-mev-web.service",
        "label": "HyperEVM 清算监控面板",
        "group": "infra",
        "desc": "只读清算控制台 Web 服务（127.0.0.1:9103）",
        "can_stop": True,
        "dashboard_href": "/mev/",
    },
    {
        "unit": "perp-arb-web.service",
        "label": "套利监控与运维面板",
        "group": "infra",
        "desc": "本 Web 控制台与运维 API 服务（127.0.0.1:9101，禁止自停）",
        "can_stop": False,
        "dashboard_href": "/arb/ops",
    },
]
MANAGED_SERVICES_MAP = {s["unit"]: s for s in MANAGED_SERVICES}
_OPS_ACTION_LOCK = threading.Lock()

ANSI_RE = re.compile(r"\x1b\[[0-9;]*[a-zA-Z]")
POS_RE = re.compile(r"pos=\[(.*?)\]")
POS_ITEM_RE = re.compile(
    r"([A-Z0-9]+)\((?:H:([^ ]+) )?(?:X:([^ ]+) )?(?:LM:([^ ]+) )?(?:PD:([^ ]+) )?(?:B:([^ ]+) )?(?:BP:([^ ]+) )?(?:ON:([^ ]+) )?A:([^ ]+) E:([^ ]+) L:([^ ]+) net:([^)]+)\)"
)
ET_TZ = ZoneInfo("America/New_York")
CST_TZ = ZoneInfo("Asia/Shanghai")
BASELINES_PATH = LOGS_DIR / "daily_baselines.json"
CARRY_STATE_PATH = LOGS_DIR / "carry_state.json"
BASIS_OBSERVER_STATE_PATH = LOGS_DIR / "basis_observer_state.json"
BASIS_LEDGER_PATH = LOGS_DIR / "basis_ledger.jsonl"
LEDGER_DB_PATH = Path("/root/code/entropy/entropy-ledger/data/ledger.sqlite3")
_LEDGER_VENUE_TO_ARB = {
    "backpack": "backpack",
    "ondo": "ondo",
    "arcus": "arcus",
    "popdex": "popdex",
    "lighter-main": "lighter-main",
    "lighter-rh": "lighter-rh",
    "bulk-arb": "bulk",
    "bulk": "bulk",
    "hl-arb": "entropy-io",
    "entropy-io": "entropy-io",
    "hl-main": "entropy-io",
}
_CACHE_LOCK = threading.Lock()
_DAILY_CACHE: dict = {"ts": 0.0, "date": "", "data": None}
_JSONL_INC_CACHE: dict[str, dict] = {}
_EQUITY_CACHE: dict = {"sig": None, "data": None}
_TRADES_CACHE: dict = {"sig": None, "data": None}
_LOG_TAIL_CACHE: dict = {"sig": None, "data": ([], {})}
_CARRY_CACHE: dict = {"sig": None, "data": None}
_BASIS_CACHE: dict = {"sig": None, "data": None}
_STATE_PAYLOAD_CACHE: dict = {}
_SNAPSHOT_LOCK = threading.Lock()
_MAX_SNAPSHOT_AGE = 10.0
STATE_CACHE_TTL_SEC = 2.0

_FUNDING_UA = {"User-Agent": "Mozilla/5.0"}
_FUNDING_ENV_PATHS = (
    Path("/root/code/entropy/perp-grid-rs/.env"),
    Path("/root/code/entropy/.env"),
)
_FUNDING_LOCK = threading.Lock()
_FUNDING_STATE: dict = {
    "date_cst": "",
    "updated_ts": 0.0,
    "today_realized_usd": 0.0,
    "all_realized_usd": 0.0,
    "today_received_usd": 0.0,
    "today_paid_usd": 0.0,
    "last_hour_usd": 0.0,
    "last_settlement_ts": None,
    "next_settlement_ts": None,
    "hours_settled": 0,
    "venues_ok": 0,
    "venues_total": 6,
    "by_venue": {},
    "by_symbol": {},
    "venue_intervals": {
        "hl-main": 1,
        "entropy-io": 1,
        "hl-xyz": 1,
        "lighter-main": 1,
        "lighter-rh": 1,
        "arcus": 1,
        "popdex": 1,
        "bulk": 1,
        "backpack": 1,
        "ondo": 1,
    },
    "symbol_venue_intervals": {},
}
_FUNDING_META_CACHE: dict = {"ts": 0.0, "lm_id2sym": {}, "lrh_id2sym": {}, "pd_intervals": {}}
_FUNDING_POLLER_STARTED = False


def _http_get_json(url: str, data: dict | None = None, timeout: float = 10.0):
    hdrs = dict(_FUNDING_UA)
    body = None
    if data is not None:
        hdrs["Content-Type"] = "application/json"
        body = json.dumps(data).encode("utf-8")
    req = urllib.request.Request(url, data=body, headers=hdrs)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode("utf-8"))


def _read_public_env_ids() -> dict[str, str]:
    """Read ONLY public wallet addresses & numeric account indices (never touches private keys)."""
    wanted = {
        "HL_ACCOUNT_ADDRESS",
        "LIGHTER_ACCOUNT_INDEX",
        "LIGHTER_RH_ACCOUNT_INDEX",
        "ARCUS_ADDRESS",
        "POPDEX_MAIN_ADDRESS",
        "BULK_OWNER",
    }
    out: dict[str, str] = {}
    for p in _FUNDING_ENV_PATHS:
        if not p.exists():
            continue
        try:
            for raw in p.read_text("utf-8", errors="replace").splitlines():
                ln = raw.strip()
                if not ln or ln.startswith("#") or "=" not in ln:
                    continue
                k, v = ln.split("=", 1)
                k = k.strip()
                if k in wanted:
                    val = v.strip().strip('"').strip("'")
                    if val:
                        out[k] = val
        except OSError:
            continue
    return out


def _canon_lighter_sym(raw: str) -> str:
    s = raw.strip().upper()
    return {
        "1000PEPE": "KPEPE",
        "1000BONK": "KBONK",
        "1000SHIB": "KSHIB",
        "1000FLOKI": "KFLOKI",
    }.get(s, s)


def _canon_bulk_sym(raw: str) -> str:
    s = raw.strip().upper()
    for suf in ("-USD", "-USDT", "-USDC", "-PERP"):
        if s.endswith(suf):
            s = s[: -len(suf)]
            break
    return "SPCX" if s == "SPACEX" else s


def _canon_backpack_sym(raw: str) -> str:
    s = raw.strip().upper()
    for suf in ("_USDC_PERP", "_USDT_PERP", "_USD_PERP", "-PERP", "_PERP"):
        if s.endswith(suf):
            s = s[: -len(suf)]
            break
    if s.endswith(".US"):
        s = s[:-3]
    return {"1000PEPE": "KPEPE", "1000BONK": "KBONK", "1000SHIB": "KSHIB", "1000FLOKI": "KFLOKI"}.get(s, s)


def _canon_ondo_sym(raw: str) -> str:
    s = raw.strip().upper()
    for suf in ("-USD.P", "-USDC.P", "-USDT.P", "-PERP", "-USD", "-USDC", "-USDT"):
        if s.endswith(suf):
            s = s[: -len(suf)]
            break
    return {"1000PEPE": "KPEPE", "1000BONK": "KBONK", "1000SHIB": "KSHIB", "1000FLOKI": "KFLOKI"}.get(s, s)


def _read_signed_funding_creds() -> dict[str, str]:
    """Read ONLY API keys needed for read-only Backpack/Ondo funding history endpoints (never returned via API)."""
    wanted = {
        "BACKPACK_API_KEY",
        "BACKPACK_API_SECRET",
        "ONDO_API_KEY",
        "ONDO_API_SECRET",
        "GRID_ONDO_API_KEY",
        "GRID_ONDO_API_SECRET",
    }
    out: dict[str, str] = {}
    for p in _FUNDING_ENV_PATHS:
        if not p.exists():
            continue
        try:
            for raw in p.read_text("utf-8", errors="replace").splitlines():
                ln = raw.strip()
                if not ln or ln.startswith("#") or "=" not in ln:
                    continue
                k, v = ln.split("=", 1)
                k = k.strip()
                if k in wanted:
                    val = v.strip().strip('"').strip("'")
                    if val:
                        out[k] = val
        except OSError:
            continue
    return out


def _fetch_backpack_today_funding(api_key: str, api_secret_b64: str, today_start_s: int) -> list[tuple[str, str, float, int]]:
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    sec = base64.b64decode(api_secret_b64)[:32]
    sk = Ed25519PrivateKey.from_private_bytes(sec)
    ts_ms = int(time.time() * 1000)
    win = 5000
    msg = f"instruction=fundingHistoryQueryAll&limit=200&timestamp={ts_ms}&window={win}"
    sig = base64.b64encode(sk.sign(msg.encode("utf-8"))).decode("ascii")
    req = urllib.request.Request(
        "https://api.backpack.exchange/wapi/v1/history/funding?limit=200",
        headers={
            "X-API-Key": api_key,
            "X-Signature": sig,
            "X-Timestamp": str(ts_ms),
            "X-Window": str(win),
            **_FUNDING_UA,
        },
    )
    with urllib.request.urlopen(req, timeout=10.0) as r:
        rows = json.loads(r.read().decode("utf-8")) or []
    out: list[tuple[str, str, float, int]] = []
    for x in rows:
        ts_raw = str(x.get("intervalEndTimestamp") or "").strip()
        if not ts_raw:
            continue
        try:
            dt = datetime.fromisoformat(ts_raw.replace("Z", "+00:00"))
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=timezone.utc)
            t_s = int(dt.timestamp())
        except Exception:
            continue
        if t_s < today_start_s:
            continue
        sym = _canon_backpack_sym(str(x.get("symbol") or ""))
        usd = float(x.get("quantity") or 0.0)
        if sym:
            out.append(("backpack", sym, usd, t_s))
    return out


def _fetch_ondo_today_funding(api_key: str, api_secret: str, today_start_s: int) -> list[tuple[str, str, float, int]]:
    path_qs = "/v1/perps/funding_fees"
    ts_ms = str(int(time.time() * 1000))
    payload = f"{ts_ms}GET{path_qs}".encode("utf-8")
    sig = hmac.new(api_secret.encode("utf-8"), payload, hashlib.sha256).hexdigest()
    req = urllib.request.Request(
        f"https://api.ondoperps.xyz{path_qs}",
        headers={
            "ONDO-KEY-ID": api_key,
            "ONDO-TIMESTAMP": ts_ms,
            "ONDO-SIGN": sig,
            **_FUNDING_UA,
        },
    )
    with urllib.request.urlopen(req, timeout=10.0) as r:
        body = json.loads(r.read().decode("utf-8")) or {}
    rows = body.get("result") or []
    out: list[tuple[str, str, float, int]] = []
    for x in rows:
        t_raw = x.get("time") or x.get("timestamp")
        if t_raw is None:
            continue
        try:
            if isinstance(t_raw, (int, float)):
                t_s = int(t_raw / 1000) if t_raw > 1e12 else int(t_raw)
            else:
                dt = datetime.fromisoformat(str(t_raw).replace("Z", "+00:00"))
                if dt.tzinfo is None:
                    dt = dt.replace(tzinfo=timezone.utc)
                t_s = int(dt.timestamp())
        except Exception:
            continue
        if t_s < today_start_s:
            continue
        sym = _canon_ondo_sym(str(x.get("market") or ""))
        usd = float(x.get("payment") or 0.0)
        if sym:
            out.append(("ondo", sym, usd, t_s))
    return out


def _refresh_venue_funding_meta() -> tuple[dict[int, str], dict[int, str], dict[str, int]]:
    now = time.time()
    if now - _FUNDING_META_CACHE["ts"] < 1800.0 and _FUNDING_META_CACHE["lm_id2sym"]:
        return (
            _FUNDING_META_CACHE["lm_id2sym"],
            _FUNDING_META_CACHE["lrh_id2sym"],
            _FUNDING_META_CACHE["pd_intervals"],
        )
    lm_map = dict(_FUNDING_META_CACHE["lm_id2sym"])
    lrh_map = dict(_FUNDING_META_CACHE["lrh_id2sym"])
    pd_ivs = dict(_FUNDING_META_CACHE["pd_intervals"])
    try:
        obs = _http_get_json("https://mainnet.zklighter.elliot.ai/api/v1/orderBooks", timeout=8.0).get("order_books") or []
        lm_map = {int(o["market_id"]): _canon_lighter_sym(o["symbol"]) for o in obs if "market_id" in o and o.get("symbol")}
    except Exception:
        pass
    try:
        obs = _http_get_json("https://api.rh.lighter.xyz/api/v1/orderBooks", timeout=8.0).get("order_books") or []
        lrh_map = {int(o["market_id"]): _canon_lighter_sym(o["symbol"]) for o in obs if "market_id" in o and o.get("symbol")}
    except Exception:
        pass
    try:
        rows = _http_get_json("https://api.popdex.xyz/api/v1/config/symbols?category=Futures", timeout=8.0).get("data") or []
        for r in rows:
            raw_s = str(r.get("symbol") or "").upper()
            sym = re.sub(r"(USDT|USDC)$", "", raw_s)
            iv = int(float(r.get("fundingInterval") or 1))
            if sym and iv > 0:
                pd_ivs[sym] = iv
    except Exception:
        pass
    _FUNDING_META_CACHE["ts"] = now
    _FUNDING_META_CACHE["lm_id2sym"] = lm_map
    _FUNDING_META_CACHE["lrh_id2sym"] = lrh_map
    _FUNDING_META_CACHE["pd_intervals"] = pd_ivs
    return lm_map, lrh_map, pd_ivs


def _fetch_hl_today_funding(addr: str, start_ms: int) -> list[tuple[str, str, float, int]]:
    """Returns list of (venue_key, symbol, usd_delta, ts_sec)."""
    out: list[tuple[str, str, float, int]] = []
    cur_start = start_ms
    for _ in range(10):
        rows = _http_get_json(
            "https://api.hyperliquid.xyz/info",
            {"type": "userFunding", "user": addr, "startTime": cur_start},
            timeout=10.0,
        )
        if not isinstance(rows, list) or not rows:
            break
        max_t = cur_start
        for r in rows:
            t_ms = int(r.get("time") or 0)
            if t_ms > max_t:
                max_t = t_ms
            d = r.get("delta") or {}
            coin = str(d.get("coin") or "")
            vkey = "hl-xyz" if coin.startswith("xyz:") else ("entropy-io" if ":" in coin else "hl-main")
            sym = coin.split(":")[-1].upper()
            usd = float(d.get("usdc") or 0.0)
            if sym and t_ms >= start_ms:
                out.append((vkey, sym, usd, t_ms // 1000))
        if len(rows) < 500 or max_t <= cur_start:
            break
        cur_start = max_t + 1
    return out


def _fetch_lighter_today_funding(
    base_url: str, venue_key: str, acct_idx: str, id2sym: dict[int, str], start_s: int
) -> list[tuple[str, str, float, int]]:
    out: list[tuple[str, str, float, int]] = []
    cursor = None
    for _ in range(15):
        url = f"{base_url}/api/v1/positionFunding?account_index={urllib.parse.quote(acct_idx)}&limit=100"
        if cursor:
            url += f"&cursor={urllib.parse.quote(cursor)}"
        body = _http_get_json(url, timeout=10.0)
        rows = body.get("position_fundings") or []
        if not rows:
            break
        hit_old = False
        for x in rows:
            ts = int(x.get("timestamp") or 0)
            if ts < start_s:
                hit_old = True
                continue
            mid = int(x.get("market_id") or -1)
            sym = id2sym.get(mid, f"MKT_{mid}")
            usd = float(x.get("change") or 0.0)
            out.append((venue_key, sym, usd, ts))
        cursor = body.get("next_cursor")
        if hit_old or not cursor:
            break
    return out


def _fetch_arcus_today_funding(addr: str, start_s: int) -> list[tuple[str, str, float, int]]:
    out: list[tuple[str, str, float, int]] = []
    seen: set[tuple[str, int, str]] = set()
    start_us = start_s * 1_000_000
    to_us: int | None = None
    for _ in range(8):
        url = f"https://api.arcus.xyz/v1/funding?address={urllib.parse.quote(addr)}&limit=1000"
        if to_us is not None:
            url += f"&to={to_us}"
        body = _http_get_json(url, timeout=10.0)
        rows = body.get("fundingPayments") or []
        if not rows:
            break
        hit_old = False
        oldest_us: int | None = None
        added_this_page = 0
        for x in rows:
            t_us = int(x.get("time") or 0)
            if t_us > 0 and (oldest_us is None or t_us < oldest_us):
                oldest_us = t_us
            if t_us < start_us:
                hit_old = True
                continue
            mkt = str(x.get("marketDisplayName") or "")
            sym = mkt.split("-")[0].upper()
            pay_str = str(x.get("payment") or "0")
            key = (sym, t_us, pay_str)
            if not sym or key in seen:
                continue
            seen.add(key)
            added_this_page += 1
            out.append(("arcus", sym, float(pay_str), t_us // 1_000_000))
        if hit_old or len(rows) < 1000 or oldest_us is None or added_this_page == 0:
            break
        next_to = oldest_us - 1
        if to_us is not None and next_to >= to_us:
            break
        to_us = next_to
    return out


def _fetch_popdex_today_funding(wallet: str, start_s: int, usdt_fx: float) -> list[tuple[str, str, float, int]]:
    out: list[tuple[str, str, float, int]] = []
    start_ms = start_s * 1000
    cursor = ""
    for _ in range(15):
        url = f"https://api.popdex.xyz/api/v1/account/{urllib.parse.quote(wallet)}/history/funding-rate?category=Futures&limit=100"
        if cursor:
            url += f"&cursor={urllib.parse.quote(cursor)}"
        body = _http_get_json(url, timeout=10.0)
        rows = body.get("data") or []
        if not rows:
            break
        hit_old = False
        for x in rows:
            t_ms = int(x.get("createdAt") or 0)
            if t_ms < start_ms:
                hit_old = True
                continue
            raw_s = str(x.get("symbol") or "").upper()
            sym = re.sub(r"(USDT|USDC)$", "", raw_s)
            usd = float(x.get("fundingFee") or 0.0) * usdt_fx
            if sym:
                out.append(("popdex", sym, usd, t_ms // 1000))
        nc = str(body.get("cursor") or "")
        if hit_old or not nc or nc == cursor:
            break
        cursor = nc
    return out


def _fetch_bulk_today_funding(owner: str, start_s: int) -> list[tuple[str, str, float, int]]:
    out: list[tuple[str, str, float, int]] = []
    start_ns = start_s * 1_000_000_000
    body = _http_get_json(
        "https://mainnet-api1.bulk.trade/api/v1/account",
        {"type": "fundingHistory", "user": owner},
        timeout=10.0,
    )
    rows = body.get("data") or []
    for x in rows:
        t_ns = int(x.get("timestamp") or 0)
        if t_ns < start_ns:
            continue
        sym = _canon_bulk_sym(str(x.get("symbol") or ""))
        usd = float(x.get("payment") or 0.0)
        if sym:
            out.append(("bulk", sym, usd, t_ns // 1_000_000_000))
    return out


def _poll_realized_funding_once() -> None:
    env_ids = _read_public_env_ids()
    cfg = read_config()
    gen = cfg.get("general") or {}
    ignored_global = {str(s).upper() for s in (gen.get("ignored_symbols") or [])}
    ignored_venue = {
        str(v): {str(s).upper() for s in (syms or [])}
        for v, syms in (gen.get("ignored_venue_symbols") or {}).items()
    }
    carry_st = read_carry_state()
    usdt_fx = float(carry_st.get("usdt_usd_rate") or 1.0)
    if not (0.90 <= usdt_fx <= 1.10):
        usdt_fx = 1.0

    now_dt = datetime.now(CST_TZ)
    today_str = now_dt.strftime("%Y-%m-%d")
    midnight_s = int(now_dt.replace(hour=0, minute=0, second=0, microsecond=0).timestamp())
    # Align realized funding start with today's opening equity baseline (`open_ts`):
    # - When `open_ts <= midnight_s` (chained from yesterday's ~23:59:46 close, matching `entropy-ledger`),
    #   the 00:00:00 midnight funding settlement IS part of today's equity delta -> include from `midnight_s`.
    # - When `open_ts > midnight_s` (fresh first-day boot after midnight), skip pre-open settlements.
    base_today = _load_daily_baselines().get(today_str) or {}
    open_ts_s = int(float(base_today.get("open_ts") or 0))
    if open_ts_s > midnight_s:
        today_start_s = max(midnight_s + 60, open_ts_s)
    else:
        today_start_s = midnight_s
    next_hour_ts = ((int(time.time()) // 3600) + 1) * 3600

    lm_id2sym, lrh_id2sym, pd_ivs = _refresh_venue_funding_meta()

    tasks: dict[str, object] = {}
    signed_creds = _read_signed_funding_creds()
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        if env_ids.get("HL_ACCOUNT_ADDRESS"):
            tasks["entropy-io"] = pool.submit(_fetch_hl_today_funding, env_ids["HL_ACCOUNT_ADDRESS"], today_start_s * 1000)
        if env_ids.get("LIGHTER_ACCOUNT_INDEX"):
            tasks["lighter-main"] = pool.submit(
                _fetch_lighter_today_funding,
                "https://mainnet.zklighter.elliot.ai",
                "lighter-main",
                env_ids["LIGHTER_ACCOUNT_INDEX"],
                lm_id2sym,
                today_start_s,
            )
        if env_ids.get("LIGHTER_RH_ACCOUNT_INDEX"):
            tasks["lighter-rh"] = pool.submit(
                _fetch_lighter_today_funding,
                "https://api.rh.lighter.xyz",
                "lighter-rh",
                env_ids["LIGHTER_RH_ACCOUNT_INDEX"],
                lrh_id2sym,
                today_start_s,
            )
        if env_ids.get("ARCUS_ADDRESS"):
            tasks["arcus"] = pool.submit(_fetch_arcus_today_funding, env_ids["ARCUS_ADDRESS"], today_start_s)
        if env_ids.get("POPDEX_MAIN_ADDRESS"):
            tasks["popdex"] = pool.submit(_fetch_popdex_today_funding, env_ids["POPDEX_MAIN_ADDRESS"], today_start_s, usdt_fx)
        if env_ids.get("BULK_OWNER"):
            tasks["bulk"] = pool.submit(_fetch_bulk_today_funding, env_ids["BULK_OWNER"], today_start_s)
        if signed_creds.get("BACKPACK_API_KEY") and signed_creds.get("BACKPACK_API_SECRET"):
            tasks["backpack"] = pool.submit(
                _fetch_backpack_today_funding,
                signed_creds["BACKPACK_API_KEY"],
                signed_creds["BACKPACK_API_SECRET"],
                today_start_s,
            )
        ondo_k = signed_creds.get("ONDO_API_KEY") or signed_creds.get("GRID_ONDO_API_KEY")
        ondo_s = signed_creds.get("ONDO_API_SECRET") or signed_creds.get("GRID_ONDO_API_SECRET")
        if ondo_k and ondo_s:
            tasks["ondo"] = pool.submit(_fetch_ondo_today_funding, ondo_k, ondo_s, today_start_s)

        fetched: dict[str, list[tuple[str, str, float, int]] | None] = {}
        for vpool, fut in tasks.items():
            try:
                fetched[vpool] = fut.result(timeout=14.0)
            except Exception:
                fetched[vpool] = None

    with _FUNDING_LOCK:
        prev_same_day = _FUNDING_STATE.get("date_cst") == today_str
        prev_raw = dict(_FUNDING_STATE.get("_raw_by_pool") or {}) if prev_same_day else {}
        for vpool, rows in fetched.items():
            if rows is not None:
                prev_raw[vpool] = rows

        all_events: list[tuple[str, str, float, int]] = []
        seen_events: set[tuple[str, str, int, float]] = set()
        venues_ok = 0
        for vpool in ("entropy-io", "arcus", "lighter-main", "lighter-rh", "popdex", "bulk", "backpack", "ondo"):
            if fetched.get(vpool) is not None:
                venues_ok += 1
            if vpool in prev_raw:
                for ev in prev_raw[vpool]:
                    if ev[3] < today_start_s:
                        continue
                    ev_key = (ev[0], ev[1], ev[3], round(ev[2], 8))
                    if ev_key in seen_events:
                        continue
                    seen_events.add(ev_key)
                    all_events.append(ev)

        def _is_excluded(vkey: str, sym: str) -> bool:
            if sym in ignored_global:
                return True
            return sym in ignored_venue.get(vkey, set())

        # Determine most recent completed settlement hour bucket (floor to 3600s)
        hour_buckets = sorted({(ts // 3600) * 3600 for _, _, _, ts in all_events if ts >= today_start_s})
        last_hour_bucket = hour_buckets[-1] if hour_buckets else None

        today_carry = 0.0
        today_all = 0.0
        today_recv = 0.0
        today_paid = 0.0
        last_hour_usd = 0.0

        by_venue: dict[str, dict] = {}
        for vpool in ("entropy-io", "arcus", "lighter-main", "lighter-rh", "popdex", "bulk", "backpack", "ondo"):
            by_venue[vpool] = {
                "usd": 0.0,
                "all_usd": 0.0,
                "last_hour_usd": 0.0,
                "count": 0,
                "interval_hours": 1,
                "ok": fetched.get(vpool) is not None,
            }
        by_symbol: dict[str, dict] = {}

        for vkey, sym, usd, ts in all_events:
            vpool = "entropy-io" if vkey in ("hl-main", "entropy-io", "hl-xyz") else vkey
            today_all += usd
            bv = by_venue.setdefault(
                vpool,
                {"usd": 0.0, "all_usd": 0.0, "last_hour_usd": 0.0, "count": 0, "interval_hours": 1, "ok": True},
            )
            bv["all_usd"] += usd
            if _is_excluded(vkey, sym):
                continue
            today_carry += usd
            if usd >= 0:
                today_recv += usd
            else:
                today_paid += usd
            bv["usd"] += usd
            bv["count"] += 1
            in_last_hr = last_hour_bucket is not None and (ts // 3600) * 3600 == last_hour_bucket
            if in_last_hr:
                last_hour_usd += usd
                bv["last_hour_usd"] += usd
            bs = by_symbol.setdefault(sym, {"usd": 0.0, "last_hour_usd": 0.0, "count": 0, "venues": {}})
            bs["usd"] += usd
            bs["count"] += 1
            if in_last_hr:
                bs["last_hour_usd"] += usd
            bs["venues"][vkey] = round(bs["venues"].get(vkey, 0.0) + usd, 5)

        for bv in by_venue.values():
            bv["usd"] = round(bv["usd"], 4)
            bv["all_usd"] = round(bv["all_usd"], 4)
            bv["last_hour_usd"] = round(bv["last_hour_usd"], 4)
        for bs in by_symbol.values():
            bs["usd"] = round(bs["usd"], 4)
            bs["last_hour_usd"] = round(bs["last_hour_usd"], 4)

        sym_venue_ivs = {f"popdex:{s}": iv for s, iv in pd_ivs.items() if iv != 1}

        _FUNDING_STATE.clear()
        _FUNDING_STATE.update({
            "date_cst": today_str,
            "updated_ts": round(time.time(), 1),
            "today_realized_usd": round(today_carry, 4),
            "all_realized_usd": round(today_all, 4),
            "today_received_usd": round(today_recv, 4),
            "today_paid_usd": round(today_paid, 4),
            "last_hour_usd": round(last_hour_usd, 4),
            "last_settlement_ts": last_hour_bucket,
            "next_settlement_ts": next_hour_ts,
            "hours_settled": len(hour_buckets),
            "venues_ok": venues_ok,
            "venues_total": max(len(tasks), 6),
            "by_venue": by_venue,
            "by_symbol": by_symbol,
            "venue_intervals": {
                "hl-main": 1,
                "entropy-io": 1,
                "lighter-main": 1,
                "lighter-rh": 1,
                "arcus": 1,
                "popdex": 1,
                "bulk": 1,
                "backpack": 1,
                "ondo": 1,
            },
            "symbol_venue_intervals": sym_venue_ivs,
            "_raw_by_pool": prev_raw,
        })


def _funding_poller_loop() -> None:
    while True:
        try:
            _poll_realized_funding_once()
        except Exception:
            pass
        # Sleep ~60s, waking shortly after top-of-hour (:00:10) so new hourly funding appears fast
        sec_in_hr = int(time.time()) % 3600
        if 3540 <= sec_in_hr < 3600:
            time.sleep(max(5, 3610 - sec_in_hr))
        else:
            time.sleep(60)


def ensure_funding_poller_started() -> None:
    global _FUNDING_POLLER_STARTED
    with _FUNDING_LOCK:
        if _FUNDING_POLLER_STARTED:
            return
        _FUNDING_POLLER_STARTED = True
    t = threading.Thread(target=_funding_poller_loop, name="funding-poller", daemon=True)
    t.start()


def get_realized_funding_snapshot() -> dict:
    with _FUNDING_LOCK:
        snap = {k: v for k, v in _FUNDING_STATE.items() if not k.startswith("_")}
    snap["next_settlement_ts"] = ((int(time.time()) // 3600) + 1) * 3600
    return snap


def _file_sig(path: Path):
    try:
        st = path.stat()
        return (st.st_ino, st.st_size, st.st_mtime_ns)
    except OSError:
        return None


def collapse_venues(raw_venues: dict) -> dict[str, float]:
    """Unify Hyperliquid (`hl-main` + `entropy-io` + `hl-xyz`) into single `entropy-io` bucket."""
    out: dict[str, float] = {}
    hl_sum = 0.0
    has_hl = False
    for k, v in (raw_venues or {}).items():
        val = float(v or 0.0)
        if k in ("entropy-io", "hl-main", "hl-xyz"):
            hl_sum += val
            has_hl = True
        else:
            out[k] = val
    if has_hl:
        out["entropy-io"] = hl_sum
    return out


def strip_ansi(s: str) -> str:
    return ANSI_RE.sub("", s)


def us_equity_session() -> str:
    et = datetime.now(timezone.utc).astimezone(ET_TZ)
    if et.weekday() >= 5:
        return "closed"
    mins = et.hour * 60 + et.minute
    if 9 * 60 + 30 <= mins < 15 * 60 + 50:
        return "regular"
    if (4 * 60 <= mins < 9 * 60 + 30) or (15 * 60 + 50 <= mins < 20 * 60):
        return "extended"
    return "closed"


_STATUS_PROPS = [
    "Id",
    "ActiveState",
    "SubState",
    "MainPID",
    "MemoryCurrent",
    "CPUUsageNSec",
    "ActiveEnterTimestampRealtime",
    "ExecStart",
    "Result",
    "NRestarts",
]


def _unit_reports(units: list[str]) -> dict[str, str]:
    """Read all managed units in one call. Never associate records by position."""
    cmd = ["systemctl", "show", "--property=" + ",".join(_STATUS_PROPS), *units]
    raw = subprocess.check_output(cmd, text=True, timeout=2.5)
    reports = {}
    for block in re.split(r"\n\s*\n", raw):
        match = re.search(r"^Id=(.+)$", block, re.M)
        if match:
            reports[match.group(1)] = block
    return reports


def read_unit_status(unit: str, raw: str | None = None) -> dict:
    out = {
        "unit": unit,
        "active": False,
        "state": "unknown",
        "sub_state": "",
        "result": "",
        "pid": 0,
        "restarts": 0,
        "memory_mb": 0.0,
        "cpu_sec": 0.0,
        "started_ts": None,
        "uptime_sec": 0.0,
        "target_duration_sec": 86400,
    }
    try:
        if raw is None:
            raw = subprocess.check_output(
                ["systemctl", "show", unit, "--property=" + ",".join(_STATUS_PROPS)],
                text=True, timeout=2.5)
        kv = {}
        for ln in raw.splitlines():
            if "=" in ln:
                k, v = ln.split("=", 1)
                kv[k.strip()] = v.strip()
        state = kv.get("ActiveState", "unknown")
        out["state"] = state
        out["sub_state"] = kv.get("SubState", "")
        out["result"] = kv.get("Result", "")
        out["active"] = state == "active"
        try:
            out["pid"] = int(kv.get("MainPID", "0") or 0)
        except ValueError:
            pass
        try:
            out["restarts"] = int(kv.get("NRestarts", "0") or 0)
        except ValueError:
            pass
        try:
            mem = int(kv.get("MemoryCurrent", "0") or 0)
            if 0 < mem < 1 << 50:
                out["memory_mb"] = round(mem / (1024 * 1024), 2)
        except ValueError:
            pass
        try:
            cpu_ns = int(kv.get("CPUUsageNSec", "0") or 0)
            if 0 < cpu_ns < 1 << 60:
                out["cpu_sec"] = round(cpu_ns / 1e9, 2)
        except ValueError:
            pass
        if out["pid"] > 0:
            try:
                st = os.stat(f"/proc/{out['pid']}").st_ctime
                out["started_ts"] = st
                if out["active"]:
                    out["uptime_sec"] = max(0.0, time.time() - st)
            except OSError:
                pass
        if out["started_ts"] is None:
            try:
                enter_us = int(kv.get("ActiveEnterTimestampRealtime", "0") or 0)
                if enter_us > 1_000_000_000_000_000:
                    out["started_ts"] = enter_us / 1e6
                    if out["active"]:
                        out["uptime_sec"] = max(0.0, time.time() - out["started_ts"])
            except ValueError:
                pass
        m = re.search(r"--duration-sec\s+(\d+)", kv.get("ExecStart", ""))
        if m:
            out["target_duration_sec"] = int(m.group(1))
    except Exception as e:
        out["error"] = str(e)
    return out


def read_systemd_status() -> dict:
    return read_unit_status(SERVICE_NAME)


def read_health() -> dict | None:
    try:
        with urllib.request.urlopen(HEALTH_URL, timeout=1.0) as r:
            return json.loads(r.read().decode("utf-8"))
    except Exception:
        return None


def read_jsonl(path: Path, max_lines: int | None = None) -> list[dict]:
    if not path.exists():
        return []
    key = str(path)
    try:
        st = path.stat()
    except OSError:
        return []

    entry = _JSONL_INC_CACHE.get(key)
    if entry is not None and entry["ino"] == st.st_ino and st.st_size >= entry["offset"]:
        if st.st_size > entry["offset"]:
            try:
                with path.open("rb") as fh:
                    fh.seek(entry["offset"])
                    chunk = fh.read()
                last_nl = chunk.rfind(b"\n")
                if last_nl >= 0:
                    complete = chunk[: last_nl + 1].decode("utf-8", errors="replace")
                    for ln in complete.splitlines():
                        ln = ln.strip()
                        if not ln:
                            continue
                        try:
                            entry["rows"].append(json.loads(ln))
                        except json.JSONDecodeError:
                            continue
                    entry["offset"] += last_nl + 1
            except OSError:
                pass
        rows = entry["rows"]
    else:
        rows = []
        offset = 0
        try:
            with path.open("rb") as fh:
                raw = fh.read()
            last_nl = raw.rfind(b"\n")
            if last_nl >= 0:
                complete = raw[: last_nl + 1].decode("utf-8", errors="replace")
                offset = last_nl + 1
            else:
                complete = raw.decode("utf-8", errors="replace")
                offset = len(raw)
            for ln in complete.splitlines():
                ln = ln.strip()
                if not ln:
                    continue
                try:
                    rows.append(json.loads(ln))
                except json.JSONDecodeError:
                    continue
        except OSError:
            pass
        _JSONL_INC_CACHE[key] = {"ino": st.st_ino, "offset": offset, "rows": rows}

    if max_lines is not None and len(rows) > max_lines:
        return rows[-max_lines:]
    return rows


def read_config() -> dict:
    try:
        with CONFIG_PATH.open("rb") as fh:
            return tomllib.load(fh)
    except Exception:
        return {}


def _read_ledger_arb_flows(date_cst: str | None = None, *, strict: bool = False) -> list[tuple[float, str, float]]:
    """Read deposit/withdrawal cash flows recorded in entropy-ledger (read-only) for arb pools.
    Returns list of (ts_us, arb_venue_key, signed_amount_usd) where deposit > 0, withdrawal < 0.
    """
    if not LEDGER_DB_PATH.exists():
        if strict:
            raise FileNotFoundError(LEDGER_DB_PATH)
        return []
    out: list[tuple[float, str, float]] = []
    try:
        conn = sqlite3.connect(f"file:{LEDGER_DB_PATH}?mode=ro", uri=True, timeout=1.0)
        if date_cst:
            rows = conn.execute(
                "SELECT ts_ms, flow_type, category, venue, amount_usd FROM cash_flows WHERE date_cst = ? ORDER BY ts_ms ASC",
                (date_cst,),
            ).fetchall()
        else:
            rows = conn.execute(
                "SELECT ts_ms, flow_type, category, venue, amount_usd FROM cash_flows ORDER BY ts_ms ASC"
            ).fetchall()
        conn.close()
        for ts_ms, ft, cat, venue, amt in rows:
            if ft not in ("deposit", "withdrawal"):
                continue
            v_raw = str(venue or "").strip().lower()
            vkey = _LEDGER_VENUE_TO_ARB.get(v_raw)
            if not vkey:
                continue
            # Explicit `arb` flows always apply; `portfolio` flows auto-apply ONLY for dedicated arb-only pools
            # (never misattribute historical portfolio wallet-onboarding entries like `bulk-arb` on 12-20).
            if cat == "arb":
                pass
            elif cat == "portfolio" and v_raw in ("backpack", "ondo", "hl-arb", "entropy-io", "hl-main"):
                pass
            else:
                continue
            signed = float(amt or 0.0) * (1.0 if ft == "deposit" else -1.0)
            if abs(signed) > 1e-6:
                out.append((float(ts_ms or 0) * 1000.0, vkey, signed))
    except Exception:
        if strict:
            raise
        return []
    return out


def _align_flow_events_to_rows(
    rows: list[dict], flows: list[tuple[float, str, float]]
) -> list[tuple[float, str, float]]:
    """Snap each user-logged cash flow timestamp to the actual on-chain equity jump in `rows`
    (within ±2 hours) so charts stay completely flat across deposits logged minutes after transfer.
    """
    if not rows or not flows:
        return list(flows)
    aligned: list[tuple[float, str, float]] = []
    for ev_ts_us, vkey, signed in flows:
        best_ts = ev_ts_us
        best_dist = 7_200_000_000.0  # 2h window
        lo_ts = ev_ts_us - 7_200_000_000.0
        hi_ts = ev_ts_us + 7_200_000_000.0
        prev_val: float | None = None
        for r in rows:
            r_ts = float(r.get("ts_us") or 0.0)
            if r_ts < lo_ts:
                continue
            if r_ts > hi_ts:
                break
            cv = collapse_venues(r.get("venues") or {})
            if vkey not in cv:
                continue
            val = float(cv[vkey])
            if prev_val is not None:
                step = val - prev_val
                same_dir = (signed > 0 and step >= signed * 0.50) or (signed < 0 and step <= signed * 0.50)
                if same_dir:
                    dist = abs(r_ts - ev_ts_us)
                    if dist < best_dist:
                        best_dist = dist
                        best_ts = r_ts
            prev_val = val
        aligned.append((best_ts, vkey, signed))
    return aligned


def parse_equity() -> dict:
    eq_path = LOGS_DIR / "equity.jsonl"
    sig = _file_sig(eq_path)
    flows_all = _read_ledger_arb_flows(None)
    cache_sig = (sig, tuple(flows_all))
    if sig is not None and _EQUITY_CACHE["sig"] == cache_sig and _EQUITY_CACHE["data"] is not None:
        return _EQUITY_CACHE["data"]
    rows = read_jsonl(eq_path)
    if not rows:
        return {
            "samples": 0,
            "start_total_usd": None,
            "current_total_usd": None,
            "delta_usd": 0.0,
            "delta_bps": 0.0,
            "min_usd": None,
            "max_usd": None,
            "max_drawdown_usd": 0.0,
            "venues": {},
            "series": [],
        }

    first = rows[0]
    last = rows[-1]
    first_ts_us = float(first.get("ts_us") or 0.0)
    v_first_raw = collapse_venues(first.get("venues") or {})
    v_last = collapse_venues(last.get("venues") or {})
    # If a new venue (e.g. lighter-main) joined mid-run, seed its starting baseline from its
    # earliest appearance and record its onboarding timestamp so run delta & equity curve never
    # show a fake capital-addition spike OR double-count transient REST map omissions.
    v_first = dict(v_first_raw)
    added_ts: dict[str, float] = {}
    for k in v_last:
        if k not in v_first:
            for r in rows:
                cv = collapse_venues(r.get("venues") or {})
                if k in cv and cv[k] > 1.0:
                    v_first[k] = cv[k]
                    added_ts[k] = float(r.get("ts_us") or 0.0)
                    break
            else:
                v_first[k] = v_last[k]
                added_ts[k] = float(last.get("ts_us") or 0.0)

    # Filter ledger cash flows that occurred AFTER this run started (and after the venue onboarded)
    run_flows_raw = [
        (ts, vk, amt)
        for (ts, vk, amt) in flows_all
        if ts >= first_ts_us - 600_000_000.0 and vk in v_last
    ]
    run_flows = [
        (ts, vk, amt)
        for (ts, vk, amt) in _align_flow_events_to_rows(rows, run_flows_raw)
        if ts > max(first_ts_us, added_ts.get(vk, 0.0))
        and not (
            vk in added_ts
            and amt > 0
            and abs(ts - added_ts[vk]) <= 3_600_000_000.0
            and v_first.get(vk, 0.0) >= amt * 0.85
        )
    ]
    venue_flow_sum: dict[str, float] = {}
    for _ts, vk, amt in run_flows:
        venue_flow_sum[vk] = venue_flow_sum.get(vk, 0.0) + amt

    start_tot = sum(v_first.values())
    cur_tot = float(last.get("total_equity_usd") or sum(v_last.values()))
    delta = sum(
        (v_last.get(k, 0.0) - v_first.get(k, 0.0) - venue_flow_sum.get(k, 0.0))
        for k in set(v_first) | set(v_last)
    )
    delta_bps = (delta / start_tot * 1e4) if start_tot > 0 else 0.0

    # Peak-to-trough drawdown across session (normalized strictly for pre-onboarding rows & deposits)
    peak = -1e18
    max_dd = 0.0
    min_eq = 1e18
    max_eq = -1e18
    def _norm_eq(r: dict) -> float:
        cv = collapse_venues(r.get("venues") or {}) if added_ts else {}
        eq = float(r.get("total_equity_usd") or 0.0)
        r_ts = float(r.get("ts_us") or 0.0)
        for k, join_ts in added_ts.items():
            if k not in cv and r_ts < join_ts:
                eq += v_first[k]
        for f_ts, _vk, f_amt in run_flows:
            if r_ts >= f_ts:
                eq -= f_amt
        return eq

    # read_jsonl appends to the same list until rotation or truncation.
    # Realigning a deposit or onboarding a venue changes historical values.
    basis = (tuple(v_first.items()), tuple(added_ts.items()), tuple(run_flows))
    roll = _EQUITY_CACHE.get("roll")
    offset = 0
    if roll and roll["rows"] is rows and roll["basis"] == basis and roll["count"] <= len(rows):
        offset = roll["count"]
        min_eq, max_eq, peak, max_dd = roll["extrema"]
    for idx in range(offset, len(rows)):
        eq = _norm_eq(rows[idx])
        if eq <= 0:
            continue
        min_eq = min(min_eq, eq)
        max_eq = max(max_eq, eq)
        if eq > peak:
            peak = eq
        dd = peak - eq
        if dd > max_dd:
            max_dd = dd

    venues = {}
    for k in sorted(set(v_first.keys()) | set(v_last.keys())):
        s0 = float(v_first.get(k) or 0.0)
        s1 = float(v_last.get(k) or 0.0)
        dep_k = venue_flow_sum.get(k, 0.0)
        venues[k] = {
            "start": round(s0, 4),
            "current": round(s1, 4),
            "delta": round(s1 - s0 - dep_k, 4),
            "deposit_usd": round(dep_k, 4),
        }

    # Downsample equity curve to <= 240 points
    n = len(rows)
    step = max(1, n // 240)
    sampled = rows[::step]
    if sampled[-1] is not rows[-1]:
        sampled.append(rows[-1])
    series = [
        [
            round(float(r.get("ts_us") or 0) / 1e6, 1),
            round(_norm_eq(r), 4),
            round(_norm_eq(r) - start_tot, 4),
        ]
        for r in sampled
    ]

    res = {
        "samples": n,
        "start_ts": float(first.get("ts_us") or 0) / 1e6,
        "last_ts": float(last.get("ts_us") or 0) / 1e6,
        "start_total_usd": round(start_tot, 4),
        "current_total_usd": round(cur_tot, 4),
        "raw_total_equity_usd": (
            round(float(last["raw_total_equity_usd"]), 4)
            if last.get("raw_total_equity_usd") is not None
            else None
        ),
        "vol_offset_usd": (
            round(float(last["vol_offset_usd"]), 4)
            if last.get("vol_offset_usd") is not None
            else None
        ),
        "delta_usd": round(delta, 4),
        "delta_bps": round(delta_bps, 2),
        "min_usd": round(min_eq, 4) if min_eq < 1e17 else None,
        "max_usd": round(max_eq, 4) if max_eq > -1e17 else None,
        "max_drawdown_usd": round(max_dd, 4),
        "venues": venues,
        "series": series,
    }
    _EQUITY_CACHE["roll"] = dict(rows=rows, basis=basis, count=n, extrema=(min_eq, max_eq, peak, max_dd))
    _EQUITY_CACHE["sig"] = cache_sig
    _EQUITY_CACHE["data"] = res
    return res


def _load_daily_baselines() -> dict:
    if not BASELINES_PATH.exists():
        return {}
    try:
        return json.loads(BASELINES_PATH.read_text("utf-8"))
    except Exception:
        return {}


def _save_daily_baselines(data: dict) -> None:
    try:
        tmp = BASELINES_PATH.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(data, indent=2, sort_keys=True), "utf-8")
        tmp.replace(BASELINES_PATH)
    except OSError:
        pass


def _publish_risk_basis(previous):
    day = datetime.now(CST_TZ).strftime("%Y-%m-%d")
    flows = _read_ledger_arb_flows(day, strict=True)
    path = LOGS_DIR / "daily_risk_basis.json"
    signature = (day, flows, _file_sig(BASELINES_PATH))
    if signature == previous and path.exists():
        return previous
    with _CACHE_LOCK:
        _DAILY_CACHE["ts"] = 0
        summary = parse_daily_summary({}, verified_flows=flows)
        if summary["date"] != day or not summary["open_venues"]:
            return None
        basis = {k: summary[k] for k in ("date", "open_ts", "open_venues", "venue_deposits")}
        tmp = path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(basis, allow_nan=False), encoding="utf-8")
        tmp.replace(path)
        return (day, flows, _file_sig(BASELINES_PATH))


def _risk_reference_worker():
    """Publish independently of visitors. Keep the last good basis on ledger read errors."""
    previous = None
    while True:
        try:
            previous = _publish_risk_basis(previous)
        except Exception as exc:
            print(f"daily risk basis refresh failed ({type(exc).__name__})", flush=True)
        time.sleep(5)


def parse_daily_summary(current_equity: dict, *, verified_flows=None) -> dict:
    """Aggregate restart-proof full-day PnL, equity curve & volume across logs + archives (CST calendar day)."""
    now = time.time()
    midnight = datetime.now(CST_TZ).replace(hour=0, minute=0, second=0, microsecond=0)
    today_str = midnight.strftime("%Y-%m-%d")

    cached = _DAILY_CACHE.get("data")
    if (
        cached is not None
        and _DAILY_CACHE.get("date") == today_str
        and now - _DAILY_CACHE.get("ts", 0.0) < 10.0
    ):
        res = dict(cached)
    else:
        eq_paths = [LOGS_DIR / "equity.jsonl"]
        tr_paths = [LOGS_DIR / "trades.jsonl"]
        day_start_epoch = midnight.timestamp()
        day_start_us = day_start_epoch * 1e6
        prev_day_start_us = day_start_us - 86_400_000_000
        day_end_us = day_start_us + 86_400_000_000
        try:
            for d in sorted(LOGS_DIR.iterdir()):
                if d.is_dir() and d.name.startswith("archive-"):
                    # Include archives modified since yesterday's CST midnight so prior-day close chains cleanly
                    ep = d / "equity.jsonl"
                    if ep.exists() and ep.stat().st_mtime >= day_start_epoch - 86_400:
                        eq_paths.append(ep)
                    tp = d / "trades.jsonl"
                    if tp.exists() and tp.stat().st_mtime >= day_start_epoch:
                        tr_paths.append(tp)
        except OSError:
            pass

        eq_rows = []
        prev_close_row = None
        prev_close_ts_us = -1.0
        # Only permanent core Arb pools enforce the >= $50 transient-429 guard; paused/draining
        # venues (lighter-rh, arcus, popdex, bulk, backpack, ondo) may intentionally be withdrawn
        # below $50 and must NEVER discard valid daily equity samples!
        _core_pools = {"entropy-io", "lighter-main"}
        for p in eq_paths:
            for r in read_jsonl(p):
                ts_us = r.get("ts_us")
                if not ts_us:
                    continue
                ts_f = float(ts_us)
                if not prev_day_start_us <= ts_f < day_end_us:
                    continue
                venues = collapse_venues(r.get("venues") or {})
                tot = float(r.get("total_equity_usd") or 0.0)
                # Filter partial-venue snapshots or single-venue 429 drops (< $50 on core funded pools;
                # never drop newly onboarded/smaller pools like backpack/ondo!)
                if len(venues) < 3 or tot <= 100.0 or any(
                    float(v or 0.0) < 50.0 for k, v in venues.items() if k in _core_pools
                ):
                    continue
                if ts_f < day_start_us:
                    if ts_f > prev_close_ts_us:
                        prev_close_ts_us = ts_f
                        prev_close_row = r
                else:
                    eq_rows.append(r)
        eq_rows.sort(key=lambda r: float(r.get("ts_us") or 0.0))

        # Persist opening baseline for today chained continuously from yesterday's close (matching `entropy-ledger`)
        # so 00:00:00 CST funding settlements are never dropped in the cross-day boundary!
        baselines = _load_daily_baselines()
        base = baselines.get(today_str)
        prev_venues_map = collapse_venues(prev_close_row.get("venues") or {}) if prev_close_row is not None else {}
        if eq_rows:
            first = eq_rows[0]
            first_ts = float(first.get("ts_us") or 0.0) / 1e6
            first_venues = collapse_venues(first.get("venues") or {})
            if prev_close_row is not None:
                ref_ts = prev_close_ts_us / 1e6
                ref_venues = {k: prev_venues_map.get(k, v) for k, v in first_venues.items()}
            else:
                ref_ts = first_ts
                ref_venues = first_venues
            ref_tot = sum(ref_venues.values())
            changed = False
            if base is None or round(ref_ts, 3) < float(base.get("open_ts", 1e18)):
                base = {
                    "open_ts": round(ref_ts, 3),
                    "open_total_usd": round(ref_tot, 4),
                    "open_venues": {k: round(v, 4) for k, v in ref_venues.items()},
                }
                changed = True
            # Detect any newly onboarded venue appearing later today (e.g. lighter-main) and baseline it
            # at its prior-day close (if active yesterday) or first recorded value today so daily PnL stays continuous!
            ov = dict(base.get("open_venues") or {})
            for r in eq_rows:
                cv = collapse_venues(r.get("venues") or {})
                for vk, vv in cv.items():
                    if vk not in ov and vv > 1.0:
                        ov[vk] = round(prev_venues_map.get(vk, vv), 4)
                        changed = True
            if changed:
                base["open_venues"] = ov
                base["open_total_usd"] = round(sum(ov.values()), 4)
                baselines[today_str] = base
                _save_daily_baselines(baselines)

        open_tot = float(base["open_total_usd"]) if base else None
        open_ts = float(base["open_ts"]) if base else None
        open_venues = dict(base.get("open_venues") or {}) if base else {}
        first_seen_ts: dict[str, float] = {}
        for r in eq_rows:
            r_ts = float(r.get("ts_us") or 0.0)
            for vk, vv in collapse_venues(r.get("venues") or {}).items():
                if vk not in first_seen_ts and vv > 1.0:
                    first_seen_ts[vk] = r_ts

        # Sync today's deposit/withdrawal cash flows from entropy-ledger so capital additions
        # never appear as fake PnL or chart spikes in /arb/!
        day_flows_raw = verified_flows if verified_flows is not None else _read_ledger_arb_flows(today_str)
        day_flows = _align_flow_events_to_rows(eq_rows, day_flows_raw)
        day_venue_deps: dict[str, float] = {}
        for f_ts, vk, f_amt in day_flows:
            # Skip only if deposit already occurred BEFORE/AT an initial onboarding snapshot >= 85% of deposit
            if vk in open_venues and first_seen_ts.get(vk, 0.0) > 0:
                if f_ts <= first_seen_ts[vk] and f_amt > 0 and open_venues[vk] >= f_amt * 0.85:
                    continue
            day_venue_deps[vk] = day_venue_deps.get(vk, 0.0) + f_amt

        def _norm_day_eq(r: dict) -> float:
            cv = collapse_venues(r.get("venues") or {})
            eq = float(r.get("total_equity_usd") or 0.0)
            r_ts = float(r.get("ts_us") or 0.0)
            for vk, v0 in open_venues.items():
                join_ts = first_seen_ts.get(vk, 0.0)
                if vk not in cv and r_ts < join_ts:
                    eq += float(v0)
            for f_ts, vk, f_amt in day_flows:
                if vk in day_venue_deps and r_ts >= f_ts:
                    eq -= f_amt
            return eq

        # Daily peak-to-trough drawdown & downsampled full-day series (continuous across venue additions)
        peak = -1e18
        max_dd = 0.0
        min_eq = 1e18
        max_eq = -1e18
        for r in eq_rows:
            eq = _norm_day_eq(r)
            min_eq = min(min_eq, eq)
            max_eq = max(max_eq, eq)
            if eq > peak:
                peak = eq
            dd = peak - eq
            if dd > max_dd:
                max_dd = dd

        series = []
        if eq_rows and open_tot is not None:
            step = max(1, len(eq_rows) // 240)
            sampled = eq_rows[::step]
            if sampled[-1] is not eq_rows[-1]:
                sampled.append(eq_rows[-1])
            if prev_close_row is not None and open_ts is not None:
                series.append([round(open_ts, 1), round(open_tot, 4), 0.0])
            series.extend(
                [
                    round(float(r.get("ts_us") or 0.0) / 1e6, 1),
                    round(_norm_day_eq(r), 4),
                    round(_norm_day_eq(r) - open_tot, 4),
                ]
                for r in sampled
            )

        # Full-day cumulative trades, volume & fee expenditure across all restarts
        t_total = 0
        t_ok = 0
        t_vol = 0.0
        t_fees = 0.0
        t_open_fees = 0.0
        t_close_fees = 0.0
        t_sniper_fees = 0.0
        net_num = 0.0
        net_den = 0.0
        seen_trades: set[tuple[int, str, float]] = set()
        for p in tr_paths:
            for t in read_jsonl(p):
                ts_us = t.get("ts_us")
                if not ts_us:
                    continue
                ts_f = float(ts_us)
                if not day_start_us <= ts_f < day_end_us:
                    continue
                sym = str(t.get("symbol") or "")
                qty = abs(float(t.get("qty") or 0.0))
                t_key = (int(ts_us), sym, round(qty, 8))
                if t_key in seen_trades:
                    continue
                seen_trades.add(t_key)
                t_total += 1
                fee_usd = float(t.get("maker_fee_usd") or 0.0) + float(t.get("hedge_fee_usd") or 0.0)
                t_fees += fee_usd
                note = str(t.get("hedge_err") or "").strip()
                if note.startswith("CARRY_OPEN"):
                    t_open_fees += fee_usd
                elif note.startswith("CARRY_CLOSE"):
                    t_close_fees += fee_usd
                else:
                    t_sniper_fees += fee_usd
                if t.get("hedge_ok"):
                    t_ok += 1
                    ntl = qty * float(t.get("maker_px") or 0.0)
                    t_vol += ntl
                    if t.get("net_edge_bps") is not None and ntl > 0:
                        net_num += float(t["net_edge_bps"]) * ntl
                        net_den += ntl

        res = {
            "date": today_str,
            "samples": len(eq_rows),
            "open_ts": open_ts,
            "open_total_usd": round(open_tot, 4) if open_tot is not None else None,
            "open_venues": open_venues,
            "venue_deposits": {k: round(v, 4) for k, v in day_venue_deps.items()},
            "min_usd": round(min_eq, 4) if min_eq < 1e17 else None,
            "max_usd": round(max_eq, 4) if max_eq > -1e17 else None,
            "max_drawdown_usd": round(max_dd, 4),
            "trades_total": t_total,
            "trades_ok": t_ok,
            "volume_usd": round(t_vol, 2),
            "fees_usd": round(t_fees, 4),
            "open_fees_usd": round(t_open_fees, 4),
            "close_fees_usd": round(t_close_fees, 4),
            "sniper_fees_usd": round(t_sniper_fees, 4),
            "avg_net_bps": round(net_num / net_den, 2) if net_den > 0 else None,
            "series": series,
        }
        _DAILY_CACHE["ts"] = now
        _DAILY_CACHE["date"] = today_str
        _DAILY_CACHE["data"] = dict(res)

    cur_vmap = current_equity.get("venues") or {}
    open_vmap = res.get("open_venues") or {}
    dep_vmap = res.get("venue_deposits") or {}
    daily_venues = {}
    for k in sorted(set(open_vmap.keys()) | set(cur_vmap.keys())):
        dep_v = float(dep_vmap.get(k) or 0.0)
        # Missing balances contribute zero PnL until their first successful sync.
        balance = (cur_vmap.get(k) or {}).get("current")
        cur_v = float(balance if balance is not None else open_vmap.get(k, 0.0) + dep_v)
        op_v = float(open_vmap.get(k, cur_v - dep_v))
        daily_venues[k] = {
            "open": round(op_v, 4),
            "current": round(cur_v, 4),
            "deposit_usd": round(dep_v, 4),
            "delta": round(cur_v - op_v - dep_v, 4),
        }

    # Always compute live PnL delta as sum of per-venue deltas (immune to mid-day venue additions & deposits!)
    cur_tot = current_equity.get("current_total_usd")
    open_tot_eff = sum(v["open"] for v in daily_venues.values()) if daily_venues else res.get("open_total_usd")
    net_dep_tot = sum(v["deposit_usd"] for v in daily_venues.values())
    if cur_tot is not None and open_tot_eff and open_tot_eff > 0:
        pnl_usd = sum(v["delta"] for v in daily_venues.values())
        cap_eff = open_tot_eff + max(0.0, net_dep_tot)
        pnl_pct = pnl_usd / cap_eff * 100.0
        pnl_bps = pnl_usd / cap_eff * 1e4
    else:
        pnl_usd = 0.0
        pnl_pct = 0.0
        pnl_bps = 0.0

    res["open_total_usd"] = round(open_tot_eff, 4) if open_tot_eff else res.get("open_total_usd")
    res["current_total_usd"] = round(cur_tot, 4) if cur_tot is not None else None
    res["net_deposit_usd"] = round(net_dep_tot, 4)
    res["pnl_usd"] = round(pnl_usd, 4)
    res["pnl_pct"] = round(pnl_pct, 3)
    res["pnl_bps"] = round(pnl_bps, 2)
    res["venues"] = daily_venues
    return res


CARRY_CLOSE_LOG_RE = re.compile(
    r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+.*?\[CARRY-CLOSE-OK\]\s+([A-Z0-9]+)\b.*?rt_basis_net=([+-]?\d+(?:\.\d+)?)bp\s*\|\s*est_funding=\$([+-]?\d+(?:\.\d+)?)"
)
_CLOSE_FUNDING_CACHE: dict = {"sig": None, "rows": []}


def _load_close_funding_index() -> list[tuple[float, str, float, float]]:
    log_path = LOGS_DIR / "run-24h.log"
    sig = _file_sig(log_path)
    if sig is None:
        return []
    if _CLOSE_FUNDING_CACHE["sig"] == sig:
        return _CLOSE_FUNDING_CACHE["rows"]
    rows: list[tuple[float, str, float, float]] = []
    try:
        with log_path.open("r", encoding="utf-8", errors="replace") as f:
            for raw in f:
                if "CARRY-CLOSE-OK" not in raw:
                    continue
                ln = strip_ansi(raw)
                m = CARRY_CLOSE_LOG_RE.search(ln)
                if not m:
                    continue
                ts_s = datetime.fromisoformat(m.group(1).replace("Z", "+00:00")).timestamp()
                rows.append((ts_s, m.group(2).upper(), float(m.group(3)), float(m.group(4))))
    except OSError:
        pass
    _CLOSE_FUNDING_CACHE["sig"] = sig
    _CLOSE_FUNDING_CACHE["rows"] = rows
    return rows


def parse_trades_and_markouts() -> tuple[dict, dict, dict]:
    tr_path = LOGS_DIR / "trades.jsonl"
    mo_path = LOGS_DIR / "markouts.jsonl"
    sig = (_file_sig(tr_path), _file_sig(mo_path))
    if _TRADES_CACHE["sig"] == sig and _TRADES_CACHE["data"] is not None:
        return _TRADES_CACHE["data"]
    trades = read_jsonl(tr_path)
    markouts = read_jsonl(mo_path)

    ok_list = [t for t in trades if t.get("hedge_ok")]
    fail_list = [t for t in trades if not t.get("hedge_ok")]
    vol_usd = sum(float(t.get("qty") or 0) * float(t.get("maker_px") or 0) for t in ok_list)
    net_bps_vals = [float(t["net_edge_bps"]) for t in ok_list if t.get("net_edge_bps") is not None]
    gross_bps_vals = [float(t["gross_edge_bps"]) for t in ok_list if t.get("gross_edge_bps") is not None]
    f2s_vals = sorted(float(t["fill_recv_to_hedge_send_ms"]) for t in ok_list if t.get("fill_recv_to_hedge_send_ms") is not None)
    f2h_vals = sorted(float(t["fill_to_hedge_done_ms"]) for t in ok_list if t.get("fill_to_hedge_done_ms") is not None)

    def pctl(arr: list[float], p: float) -> float | None:
        if not arr:
            return None
        return round(arr[min(len(arr) - 1, int(len(arr) * p))], 2)

    by_sym: dict[str, dict] = {}
    for t in trades:
        sym = t.get("symbol", "")
        s = by_sym.setdefault(sym, {"fills": 0, "ok": 0, "fail": 0, "vol_usd": 0.0, "net_bps": [], "f2h": []})
        s["fills"] += 1
        if t.get("hedge_ok"):
            s["ok"] += 1
            s["vol_usd"] += float(t.get("qty") or 0) * float(t.get("maker_px") or 0)
            if t.get("net_edge_bps") is not None:
                s["net_bps"].append(float(t["net_edge_bps"]))
            if t.get("fill_to_hedge_done_ms") is not None:
                s["f2h"].append(float(t["fill_to_hedge_done_ms"]))
        else:
            s["fail"] += 1

    m_1s, m_5s, m_30s = [], [], []
    m_by_sym: dict[str, list[float]] = {}
    for m in markouts:
        if m.get("markout_1s_bps") is not None:
            m_1s.append(float(m["markout_1s_bps"]))
        if m.get("markout_5s_bps") is not None:
            v5 = float(m["markout_5s_bps"])
            m_5s.append(v5)
            m_by_sym.setdefault(m.get("symbol", ""), []).append(v5)
        if m.get("markout_30s_bps") is not None:
            m_30s.append(float(m["markout_30s_bps"]))

    def avg(xs: list[float]) -> float | None:
        return round(sum(xs) / len(xs), 2) if xs else None

    sym_summary = {}
    for sym in set(by_sym.keys()) | set(m_by_sym.keys()):
        s = by_sym.get(sym, {"fills": 0, "ok": 0, "fail": 0, "vol_usd": 0.0, "net_bps": [], "f2h": []})
        sym_summary[sym] = {
            "fills": s["fills"],
            "ok": s["ok"],
            "fail": s["fail"],
            "vol_usd": round(s["vol_usd"], 2),
            "avg_net_bps": avg(s["net_bps"]),
            "avg_f2h_ms": avg(s["f2h"]),
            "avg_markout_5s_bps": avg(m_by_sym.get(sym, [])),
        }

    close_idx = _load_close_funding_index()

    def _classify_trade(t: dict) -> dict:
        row = dict(t)
        note = str(t.get("hedge_err") or "").strip()
        if note.startswith("CARRY_OPEN"):
            row["action"] = "open"
            row["action_label"] = "开仓"
            detail = note[len("CARRY_OPEN"):].strip().replace("(", "").replace(")", "")
            row["action_detail"] = detail.replace(" apr=", " · ")
            row["action_severity"] = "open"
        elif note.startswith("CARRY_CLOSE"):
            row["action"] = "close"
            row["action_label"] = "平仓"
            inner = note[len("CARRY_CLOSE"):].strip().strip("()")
            reason_raw = inner.split(":", 1)[0].strip()
            exec_mode = inner.split(":", 1)[1].strip() if ":" in inner else ""
            reason_map = {
                "apr_decay": "费率衰减",
                "apr_decay_live": "持续低息",
                "apr_decay_zombie": "僵尸仓释放",
                "basis_take_profit": "基差止盈",
                "basis_convergence_tp": "基差收敛止盈",
                "low_apr_take_profit": "低息止盈",
                "smart_rotation": "智能换仓",
                "funding_flip": "费率反转",
                "funding_flip_severe": "持续重度反转",
                "liq_distance_guard": "强平保护",
                "low_venue_margin_guard": "保证金保护",
                "short_squeeze_guard": "防爆空保护",
                "long_crash_guard": "防爆多保护",
                "emergency": "紧急平仓",
            }
            cn = reason_map.get(reason_raw, reason_raw or "平仓")
            row["action_detail"] = f"{cn}·{exec_mode}" if exec_mode else cn
            row["action_severity"] = (
                "guard"
                if reason_raw
                in (
                    "funding_flip",
                    "liq_distance_guard",
                    "low_venue_margin_guard",
                    "short_squeeze_guard",
                    "long_crash_guard",
                    "emergency",
                )
                else "close"
            )
            if row.get("realized_pnl_usd") is None:
                qty = float(t.get("qty") or 0.0)
                px = float(t.get("maker_px") or 0.0)
                ntl = qty * px
                net_bps = t.get("net_edge_bps")
                basis_usd = (ntl * float(net_bps) / 1e4) if (ntl > 0 and net_bps is not None) else 0.0
                fund_usd = 0.0
                t_s = float(t.get("ts_us") or 0.0) / 1e6
                sym_u = str(t.get("symbol") or "").upper()
                best_dt = 5.0
                for c_ts, c_sym, c_rt_bps, c_fund in close_idx:
                    dt = abs(c_ts - t_s)
                    if c_sym == sym_u and dt < best_dt:
                        best_dt = dt
                        fund_usd = c_fund
                        if ntl > 0:
                            basis_usd = ntl * c_rt_bps / 1e4
                row["realized_basis_net_usd"] = round(basis_usd, 4)
                row["realized_funding_usd"] = round(fund_usd, 4)
                row["realized_pnl_usd"] = round(basis_usd + fund_usd, 4)
        else:
            row["action"] = "sniper"
            row["action_label"] = "狙击"
            row["action_detail"] = note if (note and not t.get("hedge_ok")) else "Mode B"
            row["action_severity"] = "sniper"
        return row

    trades_summary = {
        "total": len(trades),
        "ok": len(ok_list),
        "fail": len(fail_list),
        "volume_usd": round(vol_usd, 2),
        "avg_gross_bps": avg(gross_bps_vals),
        "avg_net_bps": avg(net_bps_vals),
        "f2s_p50_ms": pctl(f2s_vals, 0.5),
        "f2h_p50_ms": pctl(f2h_vals, 0.5),
        "f2h_p95_ms": pctl(f2h_vals, 0.95),
        "recent": [_classify_trade(x) for x in reversed(trades[-30:])],
    }
    markout_summary = {
        "samples": len(markouts),
        "avg_1s_bps": avg(m_1s),
        "avg_5s_bps": avg(m_5s),
        "avg_30s_bps": avg(m_30s),
    }
    res = (trades_summary, markout_summary, sym_summary)
    _TRADES_CACHE["sig"] = sig
    _TRADES_CACHE["data"] = res
    return res


def read_log_tail_and_positions(limit: int = 45) -> tuple[list[str], dict]:
    log_path = LOGS_DIR / "run-24h.log"
    sig = _file_sig(log_path)
    if sig is None:
        return [], {}
    if _LOG_TAIL_CACHE["sig"] == (sig, limit):
        return _LOG_TAIL_CACHE["data"]
    try:
        # Read only the trailing 128 KB instead of slurping the entire multi-MB log file
        tail_bytes = 131072
        with log_path.open("rb") as fh:
            fh.seek(0, os.SEEK_END)
            fsize = fh.tell()
            start = max(0, fsize - tail_bytes)
            fh.seek(start)
            raw = fh.read().decode("utf-8", errors="replace")
        lines = raw.splitlines()
        if start > 0 and lines:
            lines = lines[1:]  # drop partial first line
    except OSError:
        return [], {}

    clean = [strip_ansi(ln.rstrip("\r\n")) for ln in lines[-max(limit, 120):]]
    positions = {}
    for ln in reversed(clean):
        if "[STATUS]" in ln:
            m = POS_RE.search(ln)
            if m:
                inner = m.group(1).strip()
                for pm in POS_ITEM_RE.finditer(inner):
                    positions[pm.group(1)] = {
                        "hl_main": float(pm.group(2)) if pm.group(2) else 0.0,
                        "hl_xyz": float(pm.group(3)) if pm.group(3) else 0.0,
                        "lighter_main": float(pm.group(4)) if pm.group(4) else 0.0,
                        "popdex": float(pm.group(5)) if pm.group(5) else 0.0,
                        "bulk": float(pm.group(6)) if pm.group(6) else 0.0,
                        "backpack": float(pm.group(7)) if pm.group(7) else 0.0,
                        "ondo": float(pm.group(8)) if pm.group(8) else 0.0,
                        "arcus": float(pm.group(9)),
                        "entropy": float(pm.group(10)),
                        "lighter_rh": float(pm.group(11)),
                        "net": float(pm.group(12)),
                    }
            break
    res = (clean[-limit:], positions)
    _LOG_TAIL_CACHE["sig"] = (sig, limit)
    _LOG_TAIL_CACHE["data"] = res
    return res


def read_carry_state() -> dict:
    sig = _file_sig(CARRY_STATE_PATH)
    if sig is None:
        return {
            "enabled": False,
            "active_positions": [],
            "top_candidates": [],
            "portfolio_notional_usd": 0.0,
            "weighted_live_apr_pct": 0.0,
            "weighted_hist_apr_pct": 0.0,
            "est_daily_usd": 0.0,
            "total_est_accrued_usd": 0.0,
        }
    if _CARRY_CACHE["sig"] == sig and _CARRY_CACHE["data"] is not None:
        return _CARRY_CACHE["data"]
    try:
        data = json.loads(CARRY_STATE_PATH.read_text("utf-8"))
        # Strip legacy arcus_history if still present before caching/sending over HTTP API
        data.pop("arcus_history", None)
        _CARRY_CACHE["sig"] = sig
        _CARRY_CACHE["data"] = data
        return data
    except Exception:
        return {"enabled": False, "active_positions": [], "top_candidates": []}


def read_basis_observer(cfg: dict | None = None, health: dict | None = None) -> dict:
    """Read-only aggregator for Mode A basis observer snapshot & old-vs-new ledger diffs."""
    state_path = LOGS_DIR / "basis_observer_state.json"
    ledger_path = LOGS_DIR / "basis_ledger.jsonl"
    cfg_basis = ((cfg or {}).get("carry") or {}).get("basis") or {}
    cfg_mode = str(cfg_basis.get("mode") or "off").strip().lower()
    state_sig = _file_sig(state_path)
    ledger_sig = _file_sig(ledger_path)
    bh = (health or {}).get("basis_health") if isinstance(health, dict) else None
    bh_les = bh.get("live_exit_stats") if isinstance(bh, dict) and isinstance(bh.get("live_exit_stats"), dict) else None
    bh_sig = (
        bh.get("mode"),
        bh.get("observation_ticks"),
        bh.get("last_guard_detect_gap_sec"),
        bh.get("max_guard_detect_gap_sec"),
        (
            bh_les.get("triggered"),
            bh_les.get("filled_full"),
            bh_les.get("filled_partial"),
            bh_les.get("unfilled_maker"),
            bh_les.get("skipped_busy"),
            bh_les.get("skipped_stale"),
            bh_les.get("skipped_rate_limit"),
        ) if bh_les else None,
    ) if isinstance(bh, dict) else None
    sig = (state_sig, ledger_sig, cfg_mode, bh_sig)
    if _BASIS_CACHE["sig"] == sig and _BASIS_CACHE["data"] is not None:
        return _BASIS_CACHE["data"]

    out: dict = {
        "mode": cfg_mode,
        "config_digest": "",
        "updated_ts_us": 0,
        "observe_interval_ms": int(cfg_basis.get("observe_interval_ms") or 1000),
        "history_groups": 0,
        "history_samples": 0,
        "observation_ticks": 0,
        "last_guard_detect_gap_sec": 0.0,
        "max_guard_detect_gap_sec": 0.0,
        "sink": {
            "events_written": 0,
            "ledger_written": 0,
            "quote_coalesced": 0,
            "quote_dropped": 0,
            "fill_gaps": 0,
            "fill_gap_active": False,
            "write_errors": 0,
            "last_write_error": None,
        },
        "live_exit_stats": {
            "triggered": 0,
            "filled_full": 0,
            "filled_partial": 0,
            "unfilled_maker": 0,
            "skipped_busy": 0,
            "skipped_stale": 0,
            "skipped_rate_limit": 0,
            "last_exit_symbol": None,
            "last_exit_ts_us": None,
            "last_exit_tier": None,
        },
        "active_exit_views": [],
        "recent_entry_views": [],
        "ledger_positions": [],
        "recent_legacy_diffs": [],
        "ledger_diff_summary": {
            "close_count": 0,
            "legacy_basis_net_usd": 0.0,
            "ledger_basis_net_usd": 0.0,
            "basis_diff_usd": 0.0,
            "legacy_total_pnl_usd": 0.0,
            "ledger_total_pnl_usd": 0.0,
            "total_diff_usd": 0.0,
        },
    }

    if state_sig is not None:
        try:
            snap = json.loads(state_path.read_text("utf-8"))
            if isinstance(snap, dict):
                out["mode"] = str(snap.get("mode") or out["mode"])
                out["config_digest"] = str(snap.get("config_digest") or "")
                out["updated_ts_us"] = int(snap.get("updated_ts_us") or 0)
                out["observe_interval_ms"] = int(snap.get("observe_interval_ms") or out["observe_interval_ms"])
                out["history_groups"] = int(snap.get("history_groups") or 0)
                out["history_samples"] = int(snap.get("history_samples") or 0)
                out["observation_ticks"] = int(snap.get("observation_ticks") or 0)
                out["last_guard_detect_gap_sec"] = float(snap.get("last_guard_detect_gap_sec") or 0.0)
                out["max_guard_detect_gap_sec"] = float(snap.get("max_guard_detect_gap_sec") or 0.0)
                if isinstance(snap.get("sink"), dict):
                    out["sink"] = {**out["sink"], **snap["sink"]}
                if isinstance(snap.get("live_exit_stats"), dict):
                    out["live_exit_stats"] = {**out["live_exit_stats"], **snap["live_exit_stats"]}
                out["active_exit_views"] = list(snap.get("active_exit_views") or [])[:30]
                out["recent_entry_views"] = list(snap.get("recent_entry_views") or [])[:12]
                out["ledger_positions"] = list(snap.get("ledger_positions") or [])[:30]
                out["recent_legacy_diffs"] = list(snap.get("recent_legacy_diffs") or [])[:20]
        except Exception:
            pass

    if isinstance(bh, dict):
        if bh.get("mode"):
            out["mode"] = str(bh.get("mode"))
        if bh.get("config_digest") and not out["config_digest"]:
            out["config_digest"] = str(bh.get("config_digest"))
        if int(bh.get("observation_ticks") or 0) > out["observation_ticks"]:
            out["observation_ticks"] = int(bh.get("observation_ticks") or 0)
        if bh.get("last_guard_detect_gap_sec") is not None:
            out["last_guard_detect_gap_sec"] = float(bh.get("last_guard_detect_gap_sec") or 0.0)
        if bh.get("max_guard_detect_gap_sec") is not None:
            out["max_guard_detect_gap_sec"] = max(
                out["max_guard_detect_gap_sec"],
                float(bh.get("max_guard_detect_gap_sec") or 0.0),
            )
        if isinstance(bh.get("sink"), dict) and state_sig is None:
            out["sink"] = {**out["sink"], **bh["sink"]}
        if isinstance(bh.get("live_exit_stats"), dict):
            if int(bh["live_exit_stats"].get("triggered") or 0) >= int(out["live_exit_stats"].get("triggered") or 0):
                out["live_exit_stats"] = {**out["live_exit_stats"], **bh["live_exit_stats"]}

    if ledger_sig is not None:
        close_count = 0
        leg_b = 0.0
        new_b = 0.0
        leg_t = 0.0
        new_t = 0.0
        tail_diffs: list[dict] = []
        for row in read_jsonl(ledger_path):
            if row.get("event_kind") != "close_legacy_diff":
                continue
            payload = row.get("payload")
            if not isinstance(payload, dict):
                continue
            close_count += 1
            leg_b += float(payload.get("legacy_basis_net_usd") or 0.0)
            new_b += float(payload.get("ledger_basis_net_usd") or 0.0)
            leg_t += float(payload.get("legacy_total_pnl_usd") or 0.0)
            new_t += float(payload.get("ledger_total_pnl_usd") or 0.0)
            tail_diffs.append(payload)
            if len(tail_diffs) > 20:
                tail_diffs.pop(0)
        out["ledger_diff_summary"] = {
            "close_count": close_count,
            "legacy_basis_net_usd": round(leg_b, 6),
            "ledger_basis_net_usd": round(new_b, 6),
            "basis_diff_usd": round(new_b - leg_b, 6),
            "legacy_total_pnl_usd": round(leg_t, 6),
            "ledger_total_pnl_usd": round(new_t, 6),
            "total_diff_usd": round(new_t - leg_t, 6),
        }
        if not out["recent_legacy_diffs"] and tail_diffs:
            out["recent_legacy_diffs"] = list(reversed(tail_diffs))
    elif out["recent_legacy_diffs"]:
        diffs = out["recent_legacy_diffs"]
        leg_b = sum(float(d.get("legacy_basis_net_usd") or 0.0) for d in diffs)
        new_b = sum(float(d.get("ledger_basis_net_usd") or 0.0) for d in diffs)
        leg_t = sum(float(d.get("legacy_total_pnl_usd") or 0.0) for d in diffs)
        new_t = sum(float(d.get("ledger_total_pnl_usd") or 0.0) for d in diffs)
        out["ledger_diff_summary"] = {
            "close_count": len(diffs),
            "legacy_basis_net_usd": round(leg_b, 6),
            "ledger_basis_net_usd": round(new_b, 6),
            "basis_diff_usd": round(new_b - leg_b, 6),
            "legacy_total_pnl_usd": round(leg_t, 6),
            "ledger_total_pnl_usd": round(new_t, 6),
            "total_diff_usd": round(new_t - leg_t, 6),
        }

    _BASIS_CACHE["sig"] = sig
    _BASIS_CACHE["data"] = out
    return out


def compute_pnl_breakdown(equity: dict, daily: dict, carry: dict) -> dict:
    """Decompose total MTM equity delta into realized/accrued core PnL vs open unrealized basis MTM."""
    active_positions = carry.get("active_positions") or []
    open_basis_usd = 0.0
    open_entry_fees_usd = 0.0
    open_rt_fees_usd = 0.0
    open_accrued_funding_usd = 0.0
    open_notional_usd = 0.0

    for p in active_positions:
        ntl = float(p.get("notional_usd") or 0.0)
        ent_b = float(p.get("entry_basis_bps") or 0.0)
        ex_b = float(p.get("last_exit_basis_bps") or 0.0)
        rt_fee_bps = float(p.get("roundtrip_fee_bps") or 0.0)
        fund = float(p.get("est_cum_funding_usd") or 0.0)

        rt_b_bps = ent_b + ex_b
        rt_b_usd = ntl * rt_b_bps / 1e4
        ent_fee = ntl * (rt_fee_bps * 0.5) / 1e4
        rt_fee = ntl * rt_fee_bps / 1e4
        net_after_entry = fund - ent_fee
        close_now_net = fund - rt_fee + rt_b_usd

        # Annotate each open position for per-row dashboard display
        p["open_basis_mtm_bps"] = round(rt_b_bps, 2)
        p["open_basis_mtm_usd"] = round(rt_b_usd, 4)
        p["entry_fee_usd"] = round(ent_fee, 4)
        p["exit_fee_usd"] = round(rt_fee - ent_fee, 4)
        p["carry_net_after_entry_fee_usd"] = round(net_after_entry, 4)
        p["close_now_net_usd"] = round(close_now_net, 4)

        open_notional_usd += ntl
        open_basis_usd += rt_b_usd
        open_entry_fees_usd += ent_fee
        open_rt_fees_usd += rt_fee
        open_accrued_funding_usd += fund

    # Closed trade attribution from trades.jsonl (informational split)
    closed_carry_count = 0
    closed_carry_basis_fee_usd = 0.0
    mode_b_count = 0
    mode_b_net_usd = 0.0
    for t in read_jsonl(LOGS_DIR / "trades.jsonl"):
        if not t.get("hedge_ok"):
            continue
        ntl = float(t.get("qty") or 0.0) * float(t.get("maker_px") or 0.0)
        nbp = t.get("net_edge_bps")
        if nbp is None or ntl <= 0:
            continue
        tag = str(t.get("hedge_err") or "")
        if tag.startswith("CARRY_CLOSE"):
            closed_carry_count += 1
            closed_carry_basis_fee_usd += ntl * float(nbp) / 1e4
        elif not tag.startswith("CARRY_OPEN"):
            mode_b_count += 1
            mode_b_net_usd += ntl * float(nbp) / 1e4

    run_total_pnl = float(equity.get("delta_usd") or 0.0)
    daily_total_pnl = float(daily.get("pnl_usd") or 0.0)
    open_carry_net_after_entry = open_accrued_funding_usd - open_entry_fees_usd
    open_exit_fees_usd = open_rt_fees_usd - open_entry_fees_usd
    open_if_close_now_net = open_accrued_funding_usd - open_rt_fees_usd + open_basis_usd

    # Exact accounting identity:
    # run_total_pnl = historical_closed_net + open_carry_net_after_entry + open_basis_usd
    # (note: minor mark-vs-BBO residual is absorbed in historical_closed_net / run_realized_ex_basis)
    run_realized_ex_basis = run_total_pnl - open_basis_usd
    historical_closed_net = run_realized_ex_basis - open_carry_net_after_entry
    open_basis_bps = (open_basis_usd / open_notional_usd * 1e4) if open_notional_usd > 1e-6 else 0.0

    return {
        "run_total_pnl_usd": round(run_total_pnl, 4),
        "daily_total_pnl_usd": round(daily_total_pnl, 4),
        "open_positions_count": len(active_positions),
        "open_notional_usd": round(open_notional_usd, 2),
        "open_accrued_funding_usd": round(open_accrued_funding_usd, 4),
        "open_entry_fees_usd": round(open_entry_fees_usd, 4),
        "open_exit_fees_usd": round(open_exit_fees_usd, 4),
        "open_carry_net_after_entry_fee_usd": round(open_carry_net_after_entry, 4),
        "open_unrealized_basis_usd": round(open_basis_usd, 4),
        "open_unrealized_basis_bps": round(open_basis_bps, 2),
        "open_if_close_now_net_usd": round(open_if_close_now_net, 4),
        "run_realized_ex_basis_usd": round(run_realized_ex_basis, 4),
        "historical_closed_net_usd": round(historical_closed_net, 4),
        "closed_carry_count": closed_carry_count,
        "closed_carry_basis_fee_usd": round(closed_carry_basis_fee_usd, 4),
        "mode_b_count": mode_b_count,
        "mode_b_net_usd": round(mode_b_net_usd, 4),
    }


_LOG_TS_RE = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+(ERROR|WARN|INFO|DEBUG)\s+(.*)$")
_BREAKER_EVENT_RULES = [
    ("LEVEL-4 HALT", "critical", "Level-4 熔断"),
    ("[WATCHDOG] FATAL", "critical", "看门狗重启"),
    ("CARRY-SAFETY-EXIT", "critical", "单腿防爆平仓"),
    ("CARRY-NAKED-ORPHAN-FLATTEN", "critical", "孤儿裸仓自动平清"),
    ("CARRY-NAKED-ORPHAN-DONE", "warn", "孤儿裸仓平清结果"),
    ("CARRY-UNRESOLVED", "critical", "对冲超时待对账"),
    ("CARRY-ROLLBACK", "warn", "建仓失败回滚"),
    ("CARRY-DELTA-HEAL", "warn", "单腿失衡自动对齐"),
    ("CARRY-MAKER-POS-DELTA-RECOVER", "warn", "撤单竞态仓位兜底"),
    ("CARRY-MAKER-CANCEL-RACE-FILL", "warn", "撤单竞态成交捕获"),
    ("emergency_cancel_all_makers", "warn", "紧急全撤挂单"),
    ("STREAM DOWN", "warn", "交易所 WS 断连"),
    ("CARRY-CLOSE-ORPHAN-LEG", "warn", "单腿残留直平"),
]


def _utc_iso_to_cst(ts_utc: str) -> tuple[str, float | None]:
    try:
        dt = datetime.fromisoformat(ts_utc.replace("Z", "+00:00"))
        return dt.astimezone(CST_TZ).strftime("%m-%d %H:%M:%S"), dt.timestamp()
    except Exception:
        return ts_utc, None


def _read_tail_lines(path: Path, max_bytes: int = 1_572_864) -> list[str]:
    if not path.exists():
        return []
    try:
        with path.open("rb") as fh:
            fh.seek(0, os.SEEK_END)
            fsize = fh.tell()
            start = max(0, fsize - max_bytes)
            fh.seek(start)
            raw = fh.read().decode("utf-8", errors="replace")
        lines = raw.splitlines()
        if start > 0 and lines:
            lines = lines[1:]
        return [strip_ansi(ln.rstrip("\r\n")) for ln in lines]
    except OSError:
        return []


_BREAKER_EVENTS_CACHE: dict = {"sig": None, "data": ([], None)}


def parse_arb_breaker_events(limit: int = 40) -> tuple[list[dict], dict | None]:
    """Extract critical breaker/safety events from run-24h.log and return (events_newest_first, latest_halt)."""
    log_path = LOGS_DIR / "run-24h.log"
    sig = _file_sig(log_path)
    if sig is None:
        return [], None
    if _BREAKER_EVENTS_CACHE["sig"] == (sig, limit):
        return _BREAKER_EVENTS_CACHE["data"]
    lines = _read_tail_lines(log_path, max_bytes=4_194_304)
    events: list[dict] = []
    latest_halt: dict | None = None
    for ln in lines:
        if "[STATUS]" in ln or "[CARRY-SCAN]" in ln:
            continue
        matched_rule = None
        for needle, sev, cat in _BREAKER_EVENT_RULES:
            if needle in ln:
                matched_rule = (sev, cat)
                break
        if matched_rule is None and " ERROR " in ln:
            matched_rule = ("critical", "引擎错误")
        if matched_rule is None:
            continue
        sev, cat = matched_rule
        m = _LOG_TS_RE.match(ln)
        if m:
            ts_utc, lvl, body = m.group(1), m.group(2), m.group(3)
            ts_cst, ts_epoch = _utc_iso_to_cst(ts_utc)
        else:
            ts_utc, lvl, body = "", "WARN", ln
            ts_cst, ts_epoch = "--", None
        ev = {
            "ts_utc": ts_utc,
            "ts_cst": ts_cst,
            "ts_epoch": ts_epoch,
            "level": lvl,
            "severity": sev,
            "category": cat,
            "message": body,
        }
        events.append(ev)
        if "LEVEL-4 HALT" in body:
            latest_halt = ev
    events.reverse()
    res = (events[:limit], latest_halt)
    _BREAKER_EVENTS_CACHE["sig"] = (sig, limit)
    _BREAKER_EVENTS_CACHE["data"] = res
    return res


def resolve_arb_halt_info(health: dict | None, svc: dict, latest_halt: dict | None) -> dict:
    """Resolve live halt status + reason (prefers live /health fields, falls back to log event)."""
    h = health or {}
    halted = bool(h.get("halted", False))
    reason = h.get("halt_reason")
    halt_ts_us = h.get("halt_ts_us")
    halt_ts_cst = None
    if halt_ts_us:
        try:
            halt_ts_cst = datetime.fromtimestamp(halt_ts_us / 1e6, tz=CST_TZ).strftime("%Y-%m-%d %H:%M:%S CST")
        except Exception:
            pass
    if halted and not reason and latest_halt:
        started_ts = svc.get("started_ts")
        ev_ts = latest_halt.get("ts_epoch")
        if started_ts is None or ev_ts is None or ev_ts >= started_ts - 5:
            reason = latest_halt.get("message")
            if ev_ts:
                halt_ts_us = int(ev_ts * 1e6)
                halt_ts_cst = datetime.fromtimestamp(ev_ts, tz=CST_TZ).strftime("%Y-%m-%d %H:%M:%S CST")
    return {
        "halted": halted,
        "halt_reason": reason,
        "halt_ts_us": halt_ts_us,
        "halt_ts_cst": halt_ts_cst,
        "risk_snapshot": h.get("risk_snapshot") or None,
        "latest_log_halt": latest_halt,
    }


def read_ops_audit(limit: int = 30) -> list[dict]:
    if not OPS_AUDIT_PATH.exists():
        return []
    out: list[dict] = []
    try:
        for ln in OPS_AUDIT_PATH.read_text("utf-8", errors="replace").splitlines()[-limit:]:
            ln = ln.strip()
            if not ln:
                continue
            try:
                out.append(json.loads(ln))
            except json.JSONDecodeError:
                continue
    except OSError:
        return []
    out.reverse()
    return out


def append_ops_audit(entry: dict) -> None:
    try:
        OPS_AUDIT_PATH.parent.mkdir(parents=True, exist_ok=True)
        with OPS_AUDIT_PATH.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(entry, ensure_ascii=False) + "\n")
    except OSError:
        pass


def build_ops_state() -> dict:
    arb_health = read_health()
    cfg = read_config()
    breaker_events, latest_halt = parse_arb_breaker_events(40)
    services_out = []
    arb_svc = None
    try:
        reports = _unit_reports([meta["unit"] for meta in MANAGED_SERVICES])
    except (OSError, subprocess.SubprocessError):
        reports = {}  # Keep individual probes working on older systemd versions.
    for meta in MANAGED_SERVICES:
        st = read_unit_status(meta["unit"], reports.get(meta["unit"]))
        item = {**meta, **st}
        if meta["unit"] == SERVICE_NAME:
            arb_svc = item
        services_out.append(item)
    if arb_svc is None:
        arb_svc = read_systemd_status()
    arb_breaker = resolve_arb_halt_info(arb_health, arb_svc, latest_halt)
    arb_svc["halted"] = arb_breaker["halted"]
    arb_svc["halt_reason"] = arb_breaker["halt_reason"]
    return {
        "server_ts": time.time(),
        "arb_service": arb_svc,
        "arb_health": arb_health,
        "arb_breaker": arb_breaker,
        "risk_cfg": cfg.get("risk", {}),
        "carry_cfg": {
            "enabled": cfg.get("carry", {}).get("enabled", True),
            "max_active_positions": cfg.get("carry", {}).get("max_active_positions", 15),
            "max_equity_positions": cfg.get("carry", {}).get("max_equity_positions", 4),
            "emergency_free_margin_ratio": cfg.get("carry", {}).get("emergency_free_margin_ratio", 0.18),
            "min_liq_distance_pct": cfg.get("carry", {}).get("min_liq_distance_pct", 30.0),
        },
        "breaker_events": breaker_events,
        "services": services_out,
        "audit_log": read_ops_audit(30),
    }


def query_service_logs(
    unit: str,
    lines: int = 150,
    level: str = "all",
    q: str = "",
    hide_status: bool = True,
) -> dict:
    if unit not in MANAGED_SERVICES_MAP:
        raise ValueError(f"unsupported service: {unit}")
    lines = max(20, min(int(lines or 150), 400))
    level = (level or "all").lower()
    q_low = (q or "").strip().lower()
    raw_lines: list[str] = []
    source = ""
    if unit == SERVICE_NAME:
        source = "logs/run-24h.log"
        raw_lines = _read_tail_lines(LOGS_DIR / "run-24h.log", max_bytes=524_288)
    else:
        source = f"journalctl -u {unit}"
        try:
            fetch_n = min(1500, max(lines * 4, 300))
            out = subprocess.check_output(
                ["journalctl", "-u", unit, "-n", str(fetch_n), "--no-pager", "-o", "short-iso"],
                text=True,
                timeout=3.5,
            )
            raw_lines = [strip_ansi(ln.rstrip("\r\n")) for ln in out.splitlines()]
        except Exception as e:
            raw_lines = [f"[logs error] {e}"]

    filtered: list[str] = []
    for ln in raw_lines:
        if hide_status and "[STATUS]" in ln:
            continue
        if level == "error":
            if " ERROR " not in ln and "FATAL" not in ln and "LEVEL-4 HALT" not in ln:
                continue
        elif level == "warn":
            if (
                " ERROR " not in ln
                and " WARN " not in ln
                and "FATAL" not in ln
                and "LEVEL-4 HALT" not in ln
            ):
                continue
        elif level == "carry":
            if "[CARRY" not in ln and "[FILL]" not in ln:
                continue
        elif level == "safety":
            if not any(
                k in ln
                for k in (
                    "LEVEL-4 HALT",
                    "SAFETY",
                    "NAKED",
                    "DELTA-HEAL",
                    "ROLLBACK",
                    "UNRESOLVED",
                    "STREAM DOWN",
                    "CANCEL-RACE",
                    "POS-DELTA",
                    " ERROR ",
                )
            ):
                continue
        if q_low and q_low not in ln.lower():
            continue
        filtered.append(ln)
    return {
        "unit": unit,
        "source": source,
        "total_matched": len(filtered),
        "lines": filtered[-lines:],
    }


def execute_service_action(unit: str, action: str, note: str = "", remote_ip: str = "") -> tuple[int, dict]:
    if unit not in MANAGED_SERVICES_MAP:
        return 400, {"ok": False, "error": f"不支持管理该服务: {unit}"}
    if action not in ("start", "stop", "restart"):
        return 400, {"ok": False, "error": f"非法操作类型: {action}"}
    meta = MANAGED_SERVICES_MAP[unit]
    if action == "stop" and not meta.get("can_stop", True):
        return 400, {"ok": False, "error": f"为防止监控页面失联，禁止直接停止 {meta['label']} ({unit})"}

    clean_note = (note or "").strip()[:200]
    t0 = time.monotonic()
    with _OPS_ACTION_LOCK:
        before = read_unit_status(unit)
        now_ts = time.time()
        ts_cst = datetime.fromtimestamp(now_ts, tz=CST_TZ).strftime("%Y-%m-%d %H:%M:%S CST")

        # Self-restart for perp-arb-web.service must return HTTP 200 first, then trigger restart after 600ms
        if unit == "perp-arb-web.service" and action == "restart":
            entry = {
                "ts": round(now_ts, 3),
                "ts_cst": ts_cst,
                "unit": unit,
                "label": meta["label"],
                "action": action,
                "ok": True,
                "before_state": before.get("state"),
                "after_state": "restarting",
                "before_pid": before.get("pid", 0),
                "after_pid": 0,
                "elapsed_ms": int((time.monotonic() - t0) * 1000),
                "note": clean_note,
                "remote_ip": remote_ip,
                "error": None,
            }
            append_ops_audit(entry)

            def _delayed_self_restart():
                subprocess.run(["systemctl", "restart", unit], check=False, timeout=20.0)

            threading.Timer(0.6, _delayed_self_restart).start()
            return 200, {
                "ok": True,
                "unit": unit,
                "action": action,
                "message": "已安排监控面板在 1 秒内重启，请稍候自动重连",
                "before": before,
                "after": before,
                "audit_entry": entry,
            }

        try:
            proc = subprocess.run(
                ["systemctl", action, unit],
                capture_output=True,
                text=True,
                timeout=25.0,
                check=False,
            )
            ok = proc.returncode == 0
            err_msg = (proc.stderr or proc.stdout or "").strip() if not ok else None
        except subprocess.TimeoutExpired:
            ok = False
            err_msg = f"systemctl {action} {unit} 超时 (>25s)"
        except Exception as e:
            ok = False
            err_msg = str(e)

        if ok and action in ("start", "restart"):
            time.sleep(0.6)
        after = read_unit_status(unit)
        elapsed_ms = int((time.monotonic() - t0) * 1000)

        # Invalidate cached dashboard state so both /arb/ and /arb/ops reflect immediately
        with _CACHE_LOCK:
            with _SNAPSHOT_LOCK:
                _STATE_PAYLOAD_CACHE.clear()

        entry = {
            "ts": round(now_ts, 3),
            "ts_cst": ts_cst,
            "unit": unit,
            "label": meta["label"],
            "action": action,
            "ok": ok,
            "before_state": before.get("state"),
            "after_state": after.get("state"),
            "before_pid": before.get("pid", 0),
            "after_pid": after.get("pid", 0),
            "elapsed_ms": elapsed_ms,
            "note": clean_note,
            "remote_ip": remote_ip,
            "error": err_msg,
        }
        append_ops_audit(entry)

        action_cn = {"start": "启动", "stop": "停止", "restart": "重启"}[action]
        if ok:
            return 200, {
                "ok": True,
                "unit": unit,
                "action": action,
                "message": f"已成功{action_cn} {meta['label']}（当前状态: {after.get('state')}，PID {after.get('pid')}）",
                "before": before,
                "after": after,
                "audit_entry": entry,
            }
        return 500, {
            "ok": False,
            "unit": unit,
            "action": action,
            "error": err_msg or f"{action_cn}失败",
            "before": before,
            "after": after,
            "audit_entry": entry,
        }


def build_state() -> dict:
    svc = read_systemd_status()
    health = read_health()
    if health is not None and health.get("halted") and not health.get("halt_reason"):
        _, latest_halt = parse_arb_breaker_events(10)
        resolved = resolve_arb_halt_info(health, svc, latest_halt)
        health = dict(health)
        health["halt_reason"] = resolved.get("halt_reason")
        health["halt_ts_us"] = resolved.get("halt_ts_us")
        health["halt_ts_cst"] = resolved.get("halt_ts_cst")
    elif health is not None and health.get("halt_ts_us") and not health.get("halt_ts_cst"):
        health = dict(health)
        try:
            health["halt_ts_cst"] = datetime.fromtimestamp(
                health["halt_ts_us"] / 1e6, tz=CST_TZ
            ).strftime("%Y-%m-%d %H:%M:%S CST")
        except Exception:
            pass
    equity = parse_equity()
    daily = parse_daily_summary(equity)
    trades, markouts, sym_stats = parse_trades_and_markouts()
    cfg = read_config()
    logs_tail, live_pos = read_log_tail_and_positions(45)
    # Shallow-copy carry & its active_positions so per-position annotations don't mutate cache
    carry_raw = read_carry_state()
    carry = dict(carry_raw)
    carry["active_positions"] = [dict(p) for p in (carry_raw.get("active_positions") or [])]
    carry["top_candidates"] = [dict(q) for q in (carry_raw.get("top_candidates") or [])]
    realized_funding = get_realized_funding_snapshot()
    v_ivs = realized_funding.get("venue_intervals") or {}
    sv_ivs = realized_funding.get("symbol_venue_intervals") or {}
    rf_by_sym = realized_funding.get("by_symbol") or {}

    def _leg_iv(venue: str, sym: str) -> int:
        return int(sv_ivs.get(f"{venue}:{sym.upper()}", v_ivs.get(venue, 1)))

    for p in carry["active_positions"]:
        sym_u = str(p.get("symbol") or "").upper()
        p["short_funding_interval_h"] = _leg_iv(str(p.get("short_venue") or ""), sym_u)
        p["long_funding_interval_h"] = _leg_iv(str(p.get("long_venue") or ""), sym_u)
        sym_rf = rf_by_sym.get(sym_u)
        p["today_realized_funding_usd"] = sym_rf["usd"] if sym_rf else 0.0
        p["last_hour_realized_funding_usd"] = sym_rf["last_hour_usd"] if sym_rf else 0.0
    for q in carry["top_candidates"]:
        sym_u = str(q.get("symbol") or "").upper()
        q["short_funding_interval_h"] = _leg_iv(str(q.get("short_venue") or ""), sym_u)
        q["long_funding_interval_h"] = _leg_iv(str(q.get("long_venue") or ""), sym_u)

    pnl_breakdown = compute_pnl_breakdown(equity, daily, carry)
    basis_observer = read_basis_observer(cfg, health)

    # Merge config symbols with live positions & stats
    eq_sess = us_equity_session()
    symbols_out = []
    for sc in cfg.get("symbols") or []:
        if not sc.get("enabled", True):
            continue
        sym = sc["symbol"]
        st = sym_stats.get(sym, {})
        symbols_out.append({
            "symbol": sym,
            "asset_class": sc.get("asset_class", "crypto"),
            "session": "24/7" if sc.get("asset_class") == "crypto" else eq_sess,
            "reduce_only": bool(sc.get("reduce_only", False)),
            "maker_venues": sc.get("maker_venues", []),
            "primary_hedge": sc.get("primary_hedge", ""),
            "leader_venue": sc.get("leader_venue"),
            "quote_notional_usd": sc.get("quote_notional_usd", 0),
            "max_position_usd": sc.get("max_position_usd", 0),
            "edge_bps": sc.get("edge_bps", cfg.get("maker", {}).get("default_edge_bps", 2.0)),
            "position": live_pos.get(sym, {"arcus": 0.0, "entropy": 0.0, "lighter_rh": 0.0, "net": 0.0}),
            "fills": st.get("fills", 0),
            "ok": st.get("ok", 0),
            "fail": st.get("fail", 0),
            "vol_usd": st.get("vol_usd", 0.0),
            "avg_net_bps": st.get("avg_net_bps"),
            "avg_f2h_ms": st.get("avg_f2h_ms"),
            "avg_markout_5s_bps": st.get("avg_markout_5s_bps"),
        })

    return {
        "server_ts": time.time(),
        "us_equity_session": eq_sess,
        "service": svc,
        "health": health,
        "risk_cfg": cfg.get("risk", {}),
        "maker_cfg": cfg.get("maker", {}),
        "carry_cfg": cfg.get("carry", {}),
        "carry": carry,
        "basis_observer": basis_observer,
        "realized_funding": realized_funding,
        "pnl_breakdown": pnl_breakdown,
        "equity": equity,
        "daily": daily,
        "trades": trades,
        "markouts": markouts,
        "symbols": symbols_out,
        "logs_tail": logs_tail,
    }


def _portal_state(state: dict) -> dict:
    carry = state["carry"]
    return {
        "service": state["service"],
        "us_equity_session": state["us_equity_session"],
        "health": {"toxic_defenses": (state.get("health") or {}).get("toxic_defenses")},
        "daily": {k: state["daily"].get(k) for k in ("venues", "pnl_usd", "trades_total", "fees_usd")},
        "carry": {
            **{k: carry.get(k) for k in (
                "pool_balances", "active_positions", "max_active_positions", "weighted_live_apr_pct",
                "est_daily_usd", "portfolio_notional_usd", "weighted_hist_apr_pct")},
            "top_candidates": (carry.get("top_candidates") or [])[:8],
        },
    }


def state_payload(*, portal=False, refresh=False) -> bytes:
    key = "portal" if portal else "payload"
    ttl = STATE_CACHE_TTL_SEC if refresh else _MAX_SNAPSHOT_AGE

    def cached():
        with _SNAPSHOT_LOCK:
            if time.monotonic() - _STATE_PAYLOAD_CACHE.get("ts", 0) < ttl:
                return _STATE_PAYLOAD_CACHE.get(key)
        return None

    payload = cached()
    if payload is not None:
        return payload
    # Keep existing serialization with the daily risk publisher, but never make
    # readers of a valid snapshot wait behind a log scan or a ledger query.
    with _CACHE_LOCK:
        payload = cached()
        if payload is not None:
            return payload
        state = build_state()
        full = json.dumps(state, ensure_ascii=False, separators=(",", ":")).encode()
        small = json.dumps(_portal_state(state), ensure_ascii=False, separators=(",", ":")).encode()
        with _SNAPSHOT_LOCK:
            _STATE_PAYLOAD_CACHE.update(ts=time.monotonic(), payload=full, portal=small)
        return small if portal else full


def _snapshot_worker():
    while True:
        try:
            state_payload(refresh=True)
        except Exception as exc:
            print(f"dashboard refresh failed ({type(exc).__name__})", flush=True)
        time.sleep(STATE_CACHE_TTL_SEC)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        return  # quiet access logs (nginx logs if needed)

    def _send(self, code: int, ctype: str, body: bytes):
        try:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            pass

    def do_GET(self):
        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path
        qs = urllib.parse.parse_qs(parsed.query)
        if path in ("/", "/index.html"):
            try:
                data = HTML_PATH.read_bytes()
                self._send(200, "text/html; charset=utf-8", data)
            except OSError as e:
                self._send(500, "text/plain; charset=utf-8", f"missing index.html: {e}".encode())
        elif path in ("/ops", "/ops/", "/admin", "/admin/", "/ops.html"):
            try:
                data = OPS_HTML_PATH.read_bytes()
                self._send(200, "text/html; charset=utf-8", data)
            except OSError as e:
                self._send(500, "text/plain; charset=utf-8", f"missing ops.html: {e}".encode())
        elif path == "/api/state":
            try:
                portal = qs.get("view") == ["portal"]
                payload = state_payload(portal=portal)
                self._send(200, "application/json; charset=utf-8", payload)
            except (BrokenPipeError, ConnectionResetError, TimeoutError):
                pass
            except Exception as e:
                self._send(500, "application/json; charset=utf-8", json.dumps({"error": str(e)}).encode())
        elif path == "/api/ops/state":
            try:
                payload = json.dumps(build_ops_state(), ensure_ascii=False).encode("utf-8")
                self._send(200, "application/json; charset=utf-8", payload)
            except (BrokenPipeError, ConnectionResetError, TimeoutError):
                pass
            except Exception as e:
                self._send(500, "application/json; charset=utf-8", json.dumps({"error": str(e)}).encode())
        elif path == "/api/ops/logs":
            try:
                unit = (qs.get("service") or [SERVICE_NAME])[0]
                lines = int((qs.get("lines") or ["150"])[0])
                level = (qs.get("level") or ["all"])[0]
                q = (qs.get("q") or [""])[0]
                hide_status = (qs.get("hide_status") or ["1"])[0] not in ("0", "false", "False")
                data = query_service_logs(unit, lines=lines, level=level, q=q, hide_status=hide_status)
                self._send(200, "application/json; charset=utf-8", json.dumps(data, ensure_ascii=False).encode("utf-8"))
            except ValueError as e:
                self._send(400, "application/json; charset=utf-8", json.dumps({"error": str(e)}).encode("utf-8"))
            except Exception as e:
                self._send(500, "application/json; charset=utf-8", json.dumps({"error": str(e)}).encode("utf-8"))
        else:
            self._send(404, "text/plain; charset=utf-8", b"Not Found")

    def do_POST(self):
        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path
        if path == "/api/ops/service":
            try:
                clen = int(self.headers.get("Content-Length") or "0")
                if clen <= 0 or clen > 8192:
                    self._send(400, "application/json; charset=utf-8", json.dumps({"ok": False, "error": "invalid body size"}).encode("utf-8"))
                    return
                body = json.loads(self.rfile.read(clen).decode("utf-8"))
                unit = str(body.get("service") or "").strip()
                action = str(body.get("action") or "").strip().lower()
                note = str(body.get("note") or "")
                remote_ip = (
                    self.headers.get("X-Forwarded-For")
                    or (self.client_address[0] if self.client_address else "")
                ).split(",")[0].strip()
                code, resp = execute_service_action(unit, action, note=note, remote_ip=remote_ip)
                self._send(code, "application/json; charset=utf-8", json.dumps(resp, ensure_ascii=False).encode("utf-8"))
            except json.JSONDecodeError:
                self._send(400, "application/json; charset=utf-8", json.dumps({"ok": False, "error": "invalid JSON"}).encode("utf-8"))
            except Exception as e:
                self._send(500, "application/json; charset=utf-8", json.dumps({"ok": False, "error": str(e)}).encode("utf-8"))
        else:
            self._send(404, "application/json; charset=utf-8", json.dumps({"ok": False, "error": "Not Found"}).encode("utf-8"))


if __name__ == "__main__":
    ensure_funding_poller_started()
    threading.Thread(target=_risk_reference_worker, daemon=True).start()
    threading.Thread(target=_snapshot_worker, daemon=True).start()
    srv = ThreadingHTTPServer((BIND_HOST, BIND_PORT), Handler)
    print(f"perp-arb-rs dashboard listening on http://{BIND_HOST}:{BIND_PORT}", flush=True)
    srv.serve_forever()
