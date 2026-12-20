#!/usr/bin/env python3
"""Read-only lightweight dashboard server for perp-arb-rs (127.0.0.1:9101).

Zero external dependencies (Python 3.11 stdlib only). Never touches or mutates
the live Rust trading engine; aggregates 127.0.0.1:9100/health, logs/*.jsonl,
logs/run-24h.log, config/strategy.toml, and systemd unit metadata.
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import threading
import time
import tomllib
import urllib.request
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from zoneinfo import ZoneInfo

ROOT = Path("/root/code/entropy/perp-arb-rs")
LOGS_DIR = ROOT / "logs"
CONFIG_PATH = ROOT / "config" / "strategy.toml"
HTML_PATH = ROOT / "dashboard" / "index.html"
HEALTH_URL = "http://127.0.0.1:9100/health"
SERVICE_NAME = "perp-arb-rs.service"
BIND_HOST = os.environ.get("ARB_WEB_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("ARB_WEB_PORT", "9101"))

ANSI_RE = re.compile(r"\x1b\[[0-9;]*[a-zA-Z]")
POS_RE = re.compile(r"pos=\[(.*?)\]")
POS_ITEM_RE = re.compile(
    r"([A-Z0-9]+)\((?:H:([^ ]+) )?(?:LM:([^ ]+) )?(?:PD:([^ ]+) )?(?:B:([^ ]+) )?A:([^ ]+) E:([^ ]+) L:([^ ]+) net:([^)]+)\)"
)
ET_TZ = ZoneInfo("America/New_York")
CST_TZ = ZoneInfo("Asia/Shanghai")
BASELINES_PATH = LOGS_DIR / "daily_baselines.json"
CARRY_STATE_PATH = LOGS_DIR / "carry_state.json"
_CACHE_LOCK = threading.Lock()
_DAILY_CACHE: dict = {"ts": 0.0, "date": "", "data": None}
_JSONL_INC_CACHE: dict[str, dict] = {}
_EQUITY_CACHE: dict = {"sig": None, "data": None}
_TRADES_CACHE: dict = {"sig": None, "data": None}
_LOG_TAIL_CACHE: dict = {"sig": None, "data": ([], {})}
_CARRY_CACHE: dict = {"sig": None, "data": None}
_STATE_PAYLOAD_CACHE: dict = {"ts": 0.0, "payload": b""}
STATE_CACHE_TTL_SEC = 2.0


def _file_sig(path: Path):
    try:
        st = path.stat()
        return (st.st_ino, st.st_size, st.st_mtime_ns)
    except OSError:
        return None


def collapse_venues(raw_venues: dict) -> dict[str, float]:
    """Unify Hyperliquid (`hl-main` + `entropy-io`) into single `entropy-io` bucket."""
    out: dict[str, float] = {}
    hl_sum = 0.0
    has_hl = False
    for k, v in (raw_venues or {}).items():
        val = float(v or 0.0)
        if k in ("entropy-io", "hl-main"):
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


def read_systemd_status() -> dict:
    props = [
        "ActiveState",
        "SubState",
        "MainPID",
        "MemoryCurrent",
        "CPUUsageNSec",
        "ActiveEnterTimestampRealtime",
        "ExecStart",
        "Result",
    ]
    out = {
        "active": False,
        "state": "unknown",
        "sub_state": "",
        "pid": 0,
        "memory_mb": 0.0,
        "cpu_sec": 0.0,
        "started_ts": None,
        "uptime_sec": 0.0,
        "target_duration_sec": 86400,
    }
    try:
        cmd = ["systemctl", "show", SERVICE_NAME]
        for p in props:
            cmd.extend(["-p", p])
        raw = subprocess.check_output(cmd, text=True, timeout=2.0)
        kv = {}
        for ln in raw.splitlines():
            if "=" in ln:
                k, v = ln.split("=", 1)
                kv[k.strip()] = v.strip()
        state = kv.get("ActiveState", "unknown")
        out["state"] = state
        out["sub_state"] = kv.get("SubState", "")
        out["active"] = state == "active"
        try:
            out["pid"] = int(kv.get("MainPID", "0") or 0)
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
        m = re.search(r"--duration-sec\s+(\d+)", kv.get("ExecStart", ""))
        if m:
            out["target_duration_sec"] = int(m.group(1))
    except Exception as e:
        out["error"] = str(e)
    return out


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


def parse_equity() -> dict:
    eq_path = LOGS_DIR / "equity.jsonl"
    sig = _file_sig(eq_path)
    if sig is not None and _EQUITY_CACHE["sig"] == sig and _EQUITY_CACHE["data"] is not None:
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

    start_tot = sum(v_first.values())
    cur_tot = float(last.get("total_equity_usd") or sum(v_last.values()))
    delta = sum(v_last.get(k, 0.0) - v_first.get(k, 0.0) for k in set(v_first) | set(v_last))
    delta_bps = (delta / start_tot * 1e4) if start_tot > 0 else 0.0

    # Peak-to-trough drawdown across session (normalized strictly for pre-onboarding rows)
    peak = -1e18
    max_dd = 0.0
    min_eq = 1e18
    max_eq = -1e18
    def _norm_eq(r: dict) -> float:
        cv = collapse_venues(r.get("venues") or {})
        eq = float(r.get("total_equity_usd") or 0.0)
        r_ts = float(r.get("ts_us") or 0.0)
        for k, join_ts in added_ts.items():
            if k not in cv and r_ts < join_ts:
                eq += v_first[k]
        return eq

    for r in rows:
        eq = _norm_eq(r)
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
        venues[k] = {
            "start": round(s0, 4),
            "current": round(s1, 4),
            "delta": round(s1 - s0, 4),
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
    _EQUITY_CACHE["sig"] = sig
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


def parse_daily_summary(current_equity: dict) -> dict:
    """Aggregate restart-proof full-day PnL, equity curve & volume across logs + archives (CST calendar day)."""
    now = time.time()
    today_str = datetime.now(CST_TZ).strftime("%Y-%m-%d")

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
        day_start_epoch = datetime.now(CST_TZ).replace(hour=0, minute=0, second=0, microsecond=0).timestamp()
        try:
            for d in sorted(LOGS_DIR.iterdir()):
                if d.is_dir() and d.name.startswith("archive-"):
                    # Skip historical archives last modified before today's CST midnight
                    ep = d / "equity.jsonl"
                    if ep.exists() and ep.stat().st_mtime >= day_start_epoch:
                        eq_paths.append(ep)
                    tp = d / "trades.jsonl"
                    if tp.exists() and tp.stat().st_mtime >= day_start_epoch:
                        tr_paths.append(tp)
        except OSError:
            pass

        eq_rows = []
        for p in eq_paths:
            for r in read_jsonl(p):
                ts_us = r.get("ts_us")
                if not ts_us:
                    continue
                if datetime.fromtimestamp(float(ts_us) / 1e6, tz=CST_TZ).strftime("%Y-%m-%d") != today_str:
                    continue
                venues = collapse_venues(r.get("venues") or {})
                tot = float(r.get("total_equity_usd") or 0.0)
                # Filter partial-venue snapshots or single-venue 429 drops (< $50)
                if len(venues) < 3 or tot <= 100.0 or any(float(v or 0.0) < 50.0 for v in venues.values()):
                    continue
                eq_rows.append(r)
        eq_rows.sort(key=lambda r: float(r.get("ts_us") or 0.0))

        # Persist earliest valid opening baseline for today (and seed any mid-day added venue like lighter-main!)
        baselines = _load_daily_baselines()
        base = baselines.get(today_str)
        if eq_rows:
            first = eq_rows[0]
            first_ts = float(first.get("ts_us") or 0.0) / 1e6
            first_tot = float(first.get("total_equity_usd") or 0.0)
            first_venues = collapse_venues(first.get("venues") or {})
            changed = False
            if base is None or first_ts < float(base.get("open_ts", 1e18)):
                base = {
                    "open_ts": round(first_ts, 3),
                    "open_total_usd": round(first_tot, 4),
                    "open_venues": {k: round(v, 4) for k, v in first_venues.items()},
                }
                changed = True
            # Detect any newly onboarded venue appearing later today (e.g. lighter-main) and baseline it
            # at its first recorded value so daily PnL & chart stay continuous without fake capital jumps!
            ov = dict(base.get("open_venues") or {})
            for r in eq_rows:
                cv = collapse_venues(r.get("venues") or {})
                for vk, vv in cv.items():
                    if vk not in ov and vv > 1.0:
                        ov[vk] = round(vv, 4)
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

        def _norm_day_eq(r: dict) -> float:
            cv = collapse_venues(r.get("venues") or {})
            eq = float(r.get("total_equity_usd") or 0.0)
            r_ts = float(r.get("ts_us") or 0.0)
            for vk, v0 in open_venues.items():
                join_ts = first_seen_ts.get(vk, 0.0)
                if vk not in cv and r_ts < join_ts:
                    eq += float(v0)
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
            series = [
                [
                    round(float(r.get("ts_us") or 0.0) / 1e6, 1),
                    round(_norm_day_eq(r), 4),
                    round(_norm_day_eq(r) - open_tot, 4),
                ]
                for r in sampled
            ]

        # Full-day cumulative trades & volume across all restarts
        t_total = 0
        t_ok = 0
        t_vol = 0.0
        net_num = 0.0
        net_den = 0.0
        for p in tr_paths:
            for t in read_jsonl(p):
                ts_us = t.get("ts_us")
                if not ts_us:
                    continue
                if datetime.fromtimestamp(float(ts_us) / 1e6, tz=CST_TZ).strftime("%Y-%m-%d") != today_str:
                    continue
                t_total += 1
                if t.get("hedge_ok"):
                    t_ok += 1
                    ntl = float(t.get("qty") or 0.0) * float(t.get("maker_px") or 0.0)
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
            "min_usd": round(min_eq, 4) if min_eq < 1e17 else None,
            "max_usd": round(max_eq, 4) if max_eq > -1e17 else None,
            "max_drawdown_usd": round(max_dd, 4),
            "trades_total": t_total,
            "trades_ok": t_ok,
            "volume_usd": round(t_vol, 2),
            "avg_net_bps": round(net_num / net_den, 2) if net_den > 0 else None,
            "series": series,
        }
        _DAILY_CACHE["ts"] = now
        _DAILY_CACHE["date"] = today_str
        _DAILY_CACHE["data"] = dict(res)

    cur_vmap = current_equity.get("venues") or {}
    open_vmap = res.get("open_venues") or {}
    daily_venues = {}
    for k in sorted(set(open_vmap.keys()) | set(cur_vmap.keys())):
        cur_v = float((cur_vmap.get(k) or {}).get("current") or 0.0)
        op_v = float(open_vmap.get(k) or cur_v)
        daily_venues[k] = {
            "open": round(op_v, 4),
            "current": round(cur_v, 4),
            "delta": round(cur_v - op_v, 4),
        }

    # Always compute live PnL delta as sum of per-venue deltas (immune to mid-day venue additions!)
    cur_tot = current_equity.get("current_total_usd")
    open_tot_eff = sum(v["open"] for v in daily_venues.values()) if daily_venues else res.get("open_total_usd")
    if cur_tot is not None and open_tot_eff and open_tot_eff > 0:
        pnl_usd = sum(v["delta"] for v in daily_venues.values())
        pnl_pct = pnl_usd / open_tot_eff * 100.0
        pnl_bps = pnl_usd / open_tot_eff * 1e4
    else:
        pnl_usd = 0.0
        pnl_pct = 0.0
        pnl_bps = 0.0

    res["open_total_usd"] = round(open_tot_eff, 4) if open_tot_eff else res.get("open_total_usd")
    res["current_total_usd"] = round(cur_tot, 4) if cur_tot is not None else None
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
                "basis_take_profit": "基差止盈",
                "smart_rotation": "智能换仓",
                "funding_flip": "费率反转",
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
                        "lighter_main": float(pm.group(3)) if pm.group(3) else 0.0,
                        "popdex": float(pm.group(4)) if pm.group(4) else 0.0,
                        "bulk": float(pm.group(5)) if pm.group(5) else 0.0,
                        "arcus": float(pm.group(6)),
                        "entropy": float(pm.group(7)),
                        "lighter_rh": float(pm.group(8)),
                        "net": float(pm.group(9)),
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


def build_state() -> dict:
    svc = read_systemd_status()
    health = read_health()
    equity = parse_equity()
    daily = parse_daily_summary(equity)
    trades, markouts, sym_stats = parse_trades_and_markouts()
    cfg = read_config()
    logs_tail, live_pos = read_log_tail_and_positions(45)
    # Shallow-copy carry & its active_positions so per-position annotations don't mutate cache
    carry_raw = read_carry_state()
    carry = dict(carry_raw)
    carry["active_positions"] = [dict(p) for p in (carry_raw.get("active_positions") or [])]
    pnl_breakdown = compute_pnl_breakdown(equity, daily, carry)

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
        "pnl_breakdown": pnl_breakdown,
        "equity": equity,
        "daily": daily,
        "trades": trades,
        "markouts": markouts,
        "symbols": symbols_out,
        "logs_tail": logs_tail,
    }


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
        path = self.path.split("?", 1)[0]
        if path in ("/", "/index.html"):
            try:
                data = HTML_PATH.read_bytes()
                self._send(200, "text/html; charset=utf-8", data)
            except OSError as e:
                self._send(500, "text/plain; charset=utf-8", f"missing index.html: {e}".encode())
        elif path == "/api/state":
            try:
                now = time.time()
                with _CACHE_LOCK:
                    if (
                        _STATE_PAYLOAD_CACHE["payload"]
                        and now - _STATE_PAYLOAD_CACHE["ts"] < STATE_CACHE_TTL_SEC
                    ):
                        payload = _STATE_PAYLOAD_CACHE["payload"]
                    else:
                        payload = json.dumps(build_state(), ensure_ascii=False).encode("utf-8")
                        _STATE_PAYLOAD_CACHE["ts"] = now
                        _STATE_PAYLOAD_CACHE["payload"] = payload
                self._send(200, "application/json; charset=utf-8", payload)
            except (BrokenPipeError, ConnectionResetError, TimeoutError):
                pass
            except Exception as e:
                self._send(500, "application/json; charset=utf-8", json.dumps({"error": str(e)}).encode())
        else:
            self._send(404, "text/plain; charset=utf-8", b"Not Found")


if __name__ == "__main__":
    srv = ThreadingHTTPServer((BIND_HOST, BIND_PORT), Handler)
    print(f"perp-arb-rs dashboard listening on http://{BIND_HOST}:{BIND_PORT}", flush=True)
    srv.serve_forever()
