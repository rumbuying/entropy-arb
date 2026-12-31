#!/usr/bin/env python3
"""Multi-chain read-only dashboard server for MEV & Lending Liquidation engines (127.0.0.1:9103).

Zero external dependencies (Python 3.11 stdlib only). Supports HyperEVM (Chain ID 999)
and Base (Chain ID 8453) behind `/mev/` with isolated per-chain caches and zero
interference with live Rust liquidation binaries.
"""
from __future__ import annotations

import json
import os
import re
import subprocess
import threading
import time
import tomllib
import urllib.parse
import urllib.request
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from zoneinfo import ZoneInfo

ROOT = Path("/root/code/entropy/hyperevm-mev-rs")
ENV_PATH = ROOT / ".env"
HTML_PATH = ROOT / "dashboard" / "index.html"
BIND_HOST = os.environ.get("MEV_WEB_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("MEV_WEB_PORT", "9103"))

TOPIC_LIQ_EXECUTED = "0x8e52db4673ae20e930cf17a9a76eadf6e1b0ee75c7cac9fc69bff5ee9ce29f1c"
SEL_OWNER = "8da5cb5b"
SEL_BALANCE_OF = "70a08231"
SEL_AGGREGATE3 = "82ad56cb"
MULTICALL3_DEFAULT = "0xcA11bde05977b3631167028862bE2a173976CA11"

CHAINS = {
    "hyperevm": {
        "key": "hyperevm",
        "label": "HyperEVM",
        "chain_id": 999,
        "native_symbol": "HYPE",
        "explorer": "https://hyperevmscan.io",
        "config_path": ROOT / "config" / "shadow.toml",
        "borrowers_path": ROOT / "data" / "borrowers.json",
        "log_path": ROOT / "logs" / "shadow_opportunities.jsonl",
        "reconcile_path": ROOT / "logs" / "reconcile_999.jsonl",
        "executions_path": ROOT / "logs" / "executions_999.jsonl",
        "service": "hyperevm-mev-shadow.service",
        "rpc_env": "HYPEREVM_RPC_URL",
        "deploy_block": 54817483,
        "native_fallback_px": 70.0,
        "log_chunk_span": 950,
    },
    "base": {
        "key": "base",
        "label": "Base",
        "chain_id": 8453,
        "native_symbol": "ETH",
        "explorer": "https://basescan.org",
        "config_path": ROOT / "config" / "base.toml",
        "borrowers_path": ROOT / "data" / "borrowers_base.json",
        "log_path": ROOT / "logs" / "base_opportunities.jsonl",
        "reconcile_path": ROOT / "logs" / "reconcile_8453.jsonl",
        "executions_path": ROOT / "logs" / "executions_8453.jsonl",
        "service": "base-mev-liquidator.service",
        "rpc_env": "BASE_RPC_URL",
        "deploy_block": 74963099,
        "native_fallback_px": 1600.0,
        "log_chunk_span": 19_000,
    },
    "arbitrum": {
        "key": "arbitrum",
        "label": "Arbitrum",
        "chain_id": 42161,
        "native_symbol": "ETH",
        "explorer": "https://arbiscan.io",
        "config_path": ROOT / "config" / "arbitrum.toml",
        "borrowers_path": ROOT / "data" / "borrowers_arbitrum.json",
        "log_path": ROOT / "logs" / "arbitrum_opportunities.jsonl",
        "reconcile_path": ROOT / "logs" / "reconcile_42161.jsonl",
        "executions_path": ROOT / "logs" / "executions_42161.jsonl",
        "service": "arbitrum-mev-shadow.service",
        "rpc_env": "ARB_RPC_URL",
        "deploy_block": 537746020,
        "native_fallback_px": 1600.0,
        "log_chunk_span": 20_000,
    },
    "polygon": {
        "key": "polygon",
        "label": "Polygon",
        "chain_id": 137,
        "native_symbol": "POL",
        "explorer": "https://polygonscan.com",
        "config_path": ROOT / "config" / "polygon.toml",
        "borrowers_path": ROOT / "data" / "borrowers_polygon.json",
        "log_path": ROOT / "logs" / "polygon_opportunities.jsonl",
        "reconcile_path": ROOT / "logs" / "reconcile_137.jsonl",
        "executions_path": ROOT / "logs" / "executions_137.jsonl",
        "service": "polygon-mev-shadow.service",
        "rpc_env": "POLYGON_RPC_URL",
        "deploy_block": 0,
        "native_fallback_px": 0.08,
        "log_chunk_span": 10_000,
    },
}

CST_TZ = ZoneInfo("Asia/Shanghai")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[a-zA-Z]")
LENDING_SUMMARY_RE = re.compile(
    r"borrowers=(\d+)\(debt=(\d+)\)\s+watch=(\d+)\s+ready=(\d+)\s+minHF=(.*)$"
)

_STATE_LOCK = threading.Lock()
_STATE_CACHE: dict[str, dict] = {}
_BUILD_LOCKS: dict[str, threading.Lock] = {k: threading.Lock() for k in CHAINS}
STATE_CACHE_TTL = 4.0
MAX_SNAPSHOT_AGE = 15.0

_RPC_LOCK = threading.Lock()
_RPC_CACHE: dict[str, dict] = {}
_RPC_REFRESHING: set[str] = set()
RPC_CACHE_TTL = 60.0

_ENV_VARS: dict[str, str] | None = None


def _load_env_vars() -> dict[str, str]:
    global _ENV_VARS
    if _ENV_VARS is not None:
        return _ENV_VARS
    env = {}
    if ENV_PATH.exists():
        try:
            for line in ENV_PATH.read_text(encoding="utf-8", errors="ignore").splitlines():
                s = line.strip()
                if not s or s.startswith("#") or "=" not in s:
                    continue
                k, v = s.split("=", 1)
                env[k.strip()] = v.strip().strip('"').strip("'")
        except Exception:
            pass
    _ENV_VARS = env
    return env


def _load_rpc_urls(chain_def: dict, cfg: dict) -> list[str]:
    """Return ordered RPC URLs: free public cold_rpc_url first ($0 Alchemy CU), Alchemy fallback only on transient 429."""
    urls: list[str] = []
    net = cfg.get("network", {})
    cold = str(net.get("cold_rpc_url") or "").strip()
    if cold:
        urls.append(cold)
    env = _load_env_vars()
    paid = env.get(chain_def["rpc_env"], "").strip()
    if paid and paid not in urls:
        urls.append(paid)
    dflt = str(net.get("default_rpc_url") or "").strip()
    if dflt and dflt not in urls:
        urls.append(dflt)
    return urls


def _rpc_call(rpc_url: str, method: str, params: list, timeout: float = 4.0):
    payload = json.dumps(
        {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    ).encode("utf-8")
    req = urllib.request.Request(
        rpc_url,
        data=payload,
        headers={"Content-Type": "application/json", "User-Agent": "entropy-mev-web/1.1"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    if "error" in data and data["error"]:
        raise RuntimeError(f"RPC {method}: {data['error'].get('message', 'error')}")
    return data.get("result")


def _pad32_addr(addr: str) -> str:
    h = addr.lower().removeprefix("0x").rjust(40, "0")
    return "0" * 24 + h


def _pad32_u64(val: int) -> str:
    return f"{val:064x}"


def _encode_aggregate3(calls: list[tuple[str, bool, str]]) -> str:
    tuples_hex = []
    for target, allow_fail, cd_hex in calls:
        cd = cd_hex.lower().removeprefix("0x")
        cd_len = len(cd) // 2
        pad_bytes = (32 - (cd_len % 32)) % 32
        t = (
            _pad32_addr(target)
            + _pad32_u64(1 if allow_fail else 0)
            + _pad32_u64(0x60)
            + _pad32_u64(cd_len)
            + cd
            + ("00" * pad_bytes)
        )
        tuples_hex.append(t)

    n = len(tuples_hex)
    out = SEL_AGGREGATE3 + _pad32_u64(0x20) + _pad32_u64(n)
    offset = n * 32
    for t in tuples_hex:
        out += _pad32_u64(offset)
        offset += len(t) // 2
    out += "".join(tuples_hex)
    return "0x" + out


def _decode_aggregate3(raw_hex: str) -> list[tuple[bool, bytes]]:
    raw = bytes.fromhex(raw_hex.removeprefix("0x"))
    if len(raw) < 64:
        return []
    arr_off = int.from_bytes(raw[0:32], "big")
    n = int.from_bytes(raw[arr_off : arr_off + 32], "big")
    base = arr_off + 32
    out: list[tuple[bool, bytes]] = []
    for i in range(n):
        rel = int.from_bytes(raw[base + i * 32 : base + (i + 1) * 32], "big")
        pos = base + rel
        ok = int.from_bytes(raw[pos : pos + 32], "big") != 0
        b_rel = int.from_bytes(raw[pos + 32 : pos + 64], "big")
        b_pos = pos + b_rel
        b_len = int.from_bytes(raw[b_pos : b_pos + 32], "big")
        b_data = raw[b_pos + 32 : b_pos + 32 + b_len]
        out.append((ok, b_data))
    return out


def _read_config(path: Path) -> dict:
    try:
        with path.open("rb") as f:
            return tomllib.load(f)
    except Exception:
        return {}


def _read_systemd_status(unit: str) -> dict:
    props = [
        "ActiveState",
        "SubState",
        "MainPID",
        "MemoryCurrent",
        "NRestarts",
        "ExecMainStartTimestampMonotonic",
        "ExecStart",
    ]
    out = {
        "unit": unit,
        "active": False,
        "state": "unknown",
        "sub_state": "unknown",
        "pid": 0,
        "memory_mb": 0.0,
        "restarts": 0,
        "uptime_sec": 0,
        "cli_mode": "unknown",
    }
    try:
        cmd = ["systemctl", "show", unit] + [f"-p{p}" for p in props]
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=3)
        kv = {}
        for line in res.stdout.splitlines():
            if "=" in line:
                k, v = line.split("=", 1)
                kv[k.strip()] = v.strip()
        out["state"] = kv.get("ActiveState", "unknown")
        out["sub_state"] = kv.get("SubState", "unknown")
        out["active"] = out["state"] == "active"
        try:
            out["pid"] = int(kv.get("MainPID", "0") or 0)
        except ValueError:
            pass
        try:
            mem = int(kv.get("MemoryCurrent", "0") or 0)
            if 0 < mem < 10**15:
                out["memory_mb"] = round(mem / (1024 * 1024), 2)
        except ValueError:
            pass
        try:
            out["restarts"] = int(kv.get("NRestarts", "0") or 0)
        except ValueError:
            pass
        try:
            start_us = int(kv.get("ExecMainStartTimestampMonotonic", "0") or 0)
            if start_us > 0 and out["active"]:
                now_us = int(time.monotonic() * 1_000_000)
                out["uptime_sec"] = max(0, (now_us - start_us) // 1_000_000)
        except ValueError:
            pass
        exec_str = kv.get("ExecStart", "")
        if "--live" in exec_str:
            out["cli_mode"] = "live"
        elif "--shadow" in exec_str:
            out["cli_mode"] = "shadow"
    except Exception:
        pass
    return out


def _read_borrowers_index(path: Path, cfg: dict) -> dict:
    out = {"total_borrowers": 0, "protocols": []}
    protos_raw = {}
    if path.exists():
        try:
            protos_raw = json.loads(path.read_text(encoding="utf-8")).get("protocols", {})
        except Exception:
            protos_raw = {}
    for p_cfg in cfg.get("lending", {}).get("protocols", []):
        name = p_cfg["name"]
        cur = protos_raw.get(name, {})
        cnt = len(cur.get("borrowers", []))
        out["total_borrowers"] += cnt
        out["protocols"].append(
            {
                "name": name,
                "kind": p_cfg.get("kind", "aave_v3"),
                "pool_address": p_cfg.get("pool_address", ""),
                "flashloan_fee_bps": p_cfg.get("flashloan_fee_bps", 0.0),
                "borrowers_indexed": cnt,
                "head_block": cur.get("head_block", 0),
                "backfill_block": cur.get("backfill_block", 0),
            }
        )
    return out


def _tail_jsonl(path: Path, max_bytes: int = 1_600_000) -> list[dict]:
    if not path.exists():
        return []
    try:
        size = path.stat().st_size
        with path.open("rb") as f:
            if size > max_bytes:
                f.seek(size - max_bytes)
                f.readline()
            raw = f.read().decode("utf-8", errors="ignore")
        rows = []
        for line in raw.splitlines():
            s = line.strip()
            if not s or not s.startswith("{"):
                continue
            try:
                rows.append(json.loads(s))
            except Exception:
                continue
        return rows
    except Exception:
        return []


def _proto_group(proto: str) -> str:
    if "(" in proto:
        return proto.split("(", 1)[0]
    if proto.startswith("HypurrFi"):
        return "HypurrFi"
    return proto


def _is_executable_proto(proto: str) -> bool:
    """Aave V3, Morpho Blue, and Euler V2 (HypurrFi) are all live-executable via HyperLiquidator."""
    return bool(proto)


def _asset_family(sym: str) -> str:
    u = sym.strip().upper()
    if any(k in u for k in ("USD", "DAI")):
        return "USD"
    if "HYPE" in u:
        return "HYPE"
    if "ETH" in u:
        return "ETH"
    if "BTC" in u:
        return "BTC"
    if "SOL" in u:
        return "SOL"
    return u


def _is_correlated_pair(proto: str) -> bool:
    if "(" not in proto or ")" not in proto:
        return False
    inner = proto.split("(", 1)[1].rsplit(")", 1)[0]
    if "/" not in inner:
        return False
    coll, loan = inner.split("/", 1)
    return _asset_family(coll) == _asset_family(loan)


def _audit_coverage(path: Path, cfg: dict) -> list[dict]:
    coverage = []
    now_ms = int(time.time() * 1000)
    for proto in cfg.get("lending", {}).get("protocols", []):
        if proto.get("kind", "aave_v3") not in ("morpho_blue", "aave_v3", "euler_v2"):
            continue
        pool = proto["pool_address"].lower().removeprefix("0x")
        checkpoint = path.with_suffix(f".{pool}.cursor.json")
        row = {"protocol": proto["name"], "state": "unknown"}
        try:
            data = json.loads(checkpoint.read_text(encoding="utf-8"))
            start, nxt, head = (int(data[k]) for k in ("start_block", "next_block", "safe_head"))
            age_ms = now_ms - int(data["updated_ms"])
            if not 0 < start <= nxt <= head + 1 or age_ms < 0:
                raise ValueError("invalid coverage range")
            pending = head - nxt + 1
            state = "stale" if age_ms > 660_000 else ("pending" if pending else "ok")
            row.update(state=state, start_block=start, next_block=nxt, safe_head=head,
                       pending_blocks=pending, coverage_pct=round((nxt - start) * 100 / (head - start + 1), 2))
        except (OSError, KeyError, TypeError, ValueError):
            pass
        coverage.append(row)
    return coverage


def _load_dedup_reconcile_items(path: Path, cfg: dict | None = None) -> list[dict]:
    rows = _tail_jsonl(path, max_bytes=1_600_000)
    configured_syms = {
        str(t.get("symbol", "")).strip().lower()
        for t in (cfg or {}).get("tokens", [])
        if str(t.get("symbol", "")).strip()
    }
    # After a crash a page can be replayed. Keep distinct events from the
    # same transaction, and replace legacy records when indexed events exist.
    dedup = {}
    indexed = set()
    for r in rows:
        # Historical rows used the amount repaid as the total debt. Preserve
        # the ledger but do not present that inference as a verified exclusion.
        if r.get("classification") == "below_min_debt":
            r["classification"] = "small_repayment" if r.get("repaid_usd") else "unpriced"
        # Dust repayments whose verified liquidation bonus is strictly below our $2 min profit
        # guardrail (e.g. $0.0002-$30 sweeps) are below_min_profit rather than needs_review.
        if r.get("classification") == "small_repayment" and r.get("est_bonus_usd") is not None:
            try:
                if float(r.get("est_bonus_usd")) < 2.0:
                    r["classification"] = "below_min_profit"
            except (TypeError, ValueError):
                pass
        # Legacy records predating is_routable classified unconfigured-token markets
        # (e.g. Felix hwHLP/USDT0) as missed_in_scope even though the scanner skips them.
        if configured_syms and r.get("is_routable") is None and r.get("classification") in ("missed_in_scope", "unpriced"):
            pair = str(r.get("pair") or "")
            if "/" in pair and not pair.startswith("mkt:"):
                c_sym, l_sym = [p.strip().lower() for p in pair.split("/", 1)]
                if c_sym and l_sym and (c_sym not in configured_syms or l_sym not in configured_syms):
                    r["classification"] = "unroutable_market"
                    r["is_routable"] = False
        tx = str(r.get("tx_hash", "")).lower()
        legacy = (tx, str(r.get("borrower", "")).lower(),
                  str(r.get("market_id") or r.get("pair") or "").lower())
        if r.get("log_index") is not None:
            indexed.add(legacy)
            dedup.pop(legacy, None)
            dedup[(tx, r["log_index"])] = r
        elif legacy not in indexed:
            dedup[legacy] = r
    return sorted(dedup.values(), key=lambda x: (-int(x.get("block", 0) or 0), -int(x.get("ts_ms", 0) or 0)))


def _read_reconcile_summary(path: Path, cfg: dict) -> dict:
    coverage = _audit_coverage(path, cfg)
    complete = bool(coverage) and all(c["state"] == "ok" for c in coverage)
    items = _load_dedup_reconcile_items(path, cfg)
    counts = {
        "ours_executed": 0,
        "missed_in_scope": 0,
        "not_indexed_borrower": 0,
        "below_threshold": 0,
        "needs_review": 0,
        "not_in_allowlist": 0,
        "unroutable_market": 0,
    }
    for x in items:
        c = str(x.get("classification", ""))
        if c == "ours_executed":
            counts["ours_executed"] += 1
        elif c == "missed_in_scope":
            counts["missed_in_scope"] += 1
        elif c == "not_indexed_borrower":
            counts["not_indexed_borrower"] += 1
        elif c in ("unpriced", "small_repayment"):
            counts["needs_review"] += 1
        elif c == "below_min_profit":
            counts["below_threshold"] += 1
        elif c == "not_in_allowlist":
            counts["not_in_allowlist"] += 1
        elif c == "unroutable_market":
            counts["unroutable_market"] += 1
    denom = counts["ours_executed"] + counts["missed_in_scope"] + counts["not_indexed_borrower"]
    return {
        "total": len(items),
        "coverage": coverage,
        "coverage_complete": complete,
        "in_scope_denominator": denom,
        "capture_rate_pct": round(counts["ours_executed"] / denom * 100.0, 1) if complete and denom > 0 and not counts["needs_review"] else None,
        **counts,
        "recent": items[:30],
    }


def _percentile(vals: list[float], q: float) -> float | None:
    if not vals:
        return None
    s = sorted(vals)
    pos = (len(s) - 1) * q
    lo = int(pos)
    hi = min(len(s) - 1, lo + 1)
    v = s[lo] + (s[hi] - s[lo]) * (pos - lo)
    return round(v, 1)


def _read_validation_scorecard(
    exec_path: Path,
    reconcile_path: Path,
    cfg: dict,
    reconcile_summary: dict | None = None,
) -> dict:
    """Compute Phase-1 observation scorecard strictly following plan.md acceptance metrics."""
    rec = reconcile_summary if reconcile_summary is not None else _read_reconcile_summary(reconcile_path, cfg)
    rec_items = _load_dedup_reconcile_items(reconcile_path, cfg)
    exec_rows = _tail_jsonl(exec_path, max_bytes=2_000_000)

    chain_id = int(cfg.get("network", {}).get("chain_id", 8453) or 8453)
    # Consecutive-block merge window (~60s: 300 blocks on Base/Arb 200-250ms, 60 blocks on HyperEVM 1s)
    merge_block_span = 300 if chain_id in (8453, 42161) else 60

    sim_attempts: list[dict] = []
    receipts_by_tx: dict[str, dict] = {}
    for r in exec_rows:
        kind = r.get("kind")
        if kind == "sim_attempt":
            sim_attempts.append(r)
        elif kind == "tx_receipt":
            txh = str(r.get("tx_hash", "")).lower()
            if not txh:
                continue
            prev = receipts_by_tx.get(txh)
            # Prefer terminal success/reverted over timeout
            if prev is None or (prev.get("status") == "timeout" and r.get("status") != "timeout"):
                receipts_by_tx[txh] = r

    # Track earliest sim_attempt block per (borrower, market_id_or_empty) for pre-opponent recognition check
    sim_blocks_by_key: dict[tuple[str, str], list[int]] = {}
    shock_hours: set[int] = set()
    trigger_stats: dict[str, dict] = {}

    # Deduplicate broadcast intents (retries/replacements share intent_key)
    intents: dict[str, dict] = {}
    for a in sim_attempts:
        ts_ms = int(a.get("ts_ms", 0) or 0)
        hr_bucket = ts_ms // 3_600_000 if ts_ms > 0 else 0
        trig = str(a.get("trigger_source") or "unknown")
        if trig in ("shock_immediate", "shock_burst", "ws_shock_head") and hr_bucket > 0:
            shock_hours.add(hr_bucket)

        bor = str(a.get("borrower", "")).lower()
        mid = str(a.get("market_id") or "").lower()
        blk = int(a.get("block", 0) or 0)
        if bor and blk > 0:
            sim_blocks_by_key.setdefault((bor, mid), []).append(blk)
            if mid:
                sim_blocks_by_key.setdefault((bor, ""), []).append(blk)

        t_slot = trigger_stats.setdefault(
            trig,
            {
                "trigger_source": trig,
                "attempts": 0,
                "tx_sent": 0,
                "sim_ok_dry": 0,
                "sim_revert": 0,
                "sim_skip_gas": 0,
                "no_route": 0,
                "rate_limited": 0,
                "detect_to_sim_ms_vals": [],
                "total_to_send_ms_vals": [],
            },
        )
        t_slot["attempts"] += 1
        out = str(a.get("outcome") or "")
        if out == "route_ready_shadow":
            t_slot["sim_ok_dry"] += 1
        elif out in ("tx_sent", "sim_ok_dry", "sim_revert", "sim_skip_gas", "no_route", "rate_limited"):
            t_slot[out] += 1
        d_ms = a.get("detect_to_sim_ms")
        if isinstance(d_ms, (int, float)) and d_ms >= 0:
            t_slot["detect_to_sim_ms_vals"].append(float(d_ms))
        s_ms = a.get("total_to_send_ms")
        if isinstance(s_ms, (int, float)) and s_ms >= 0:
            t_slot["total_to_send_ms_vals"].append(float(s_ms))

        if out == "tx_sent":
            txh = str(a.get("tx_hash", "")).lower()
            ikey = str(a.get("intent_key") or txh)
            ent = intents.setdefault(
                ikey,
                {"intent_key": ikey, "tx_hashes": [], "ts_ms": ts_ms, "hr_bucket": hr_bucket, "trigger_source": trig},
            )
            if txh and txh not in ent["tx_hashes"]:
                ent["tx_hashes"].append(txh)

    # Also capture any receipt whose sim_attempt aged out of tail
    for txh, rc in receipts_by_tx.items():
        ikey = str(rc.get("intent_key") or txh)
        if ikey not in intents:
            ts_ms = int(rc.get("ts_ms", 0) or 0)
            intents[ikey] = {
                "intent_key": ikey,
                "tx_hashes": [txh],
                "ts_ms": ts_ms,
                "hr_bucket": ts_ms // 3_600_000 if ts_ms > 0 else 0,
                "trigger_source": str(rc.get("trigger_source") or "unknown"),
            }

    # Deduplicate consecutive-block in-scope pre-indexed reconciliation events (ours_executed + missed_in_scope)
    # Sort ascending by block to merge consecutive opportunities for same (protocol, market_id/pair, borrower)
    rec_asc = sorted(rec_items, key=lambda x: (int(x.get("block", 0) or 0), int(x.get("log_index", 0) or 0)))
    hour_event_counts: dict[int, int] = {}
    for x in rec_asc:
        if x.get("classification") in ("ours_executed", "missed_in_scope", "not_indexed_borrower"):
            ts_ms = int(x.get("ts_ms", 0) or 0)
            if ts_ms > 0:
                hb = ts_ms // 3_600_000
                hour_event_counts[hb] = hour_event_counts.get(hb, 0) + 1
    peak_hours = shock_hours | {hb for hb, cnt in hour_event_counts.items() if cnt >= 2}

    dedup_in_scope: list[dict] = []
    last_opp_blk: dict[tuple[str, str, str], int] = {}
    not_indexed_dedup = 0
    last_unidx_blk: dict[tuple[str, str, str], int] = {}

    for x in rec_asc:
        cls = str(x.get("classification", ""))
        blk = int(x.get("block", 0) or 0)
        bor = str(x.get("borrower", "")).lower()
        mid = str(x.get("market_id") or "").lower()
        pkey = (str(x.get("protocol", "")), mid or str(x.get("pair", "")), bor)

        if cls == "not_indexed_borrower":
            prev_b = last_unidx_blk.get(pkey)
            if prev_b is None or blk - prev_b > merge_block_span:
                not_indexed_dedup += 1
                last_unidx_blk[pkey] = blk
            continue

        if cls not in ("ours_executed", "missed_in_scope"):
            continue

        # Check pre-opponent recognition from reconcile record OR execution sim_attempt log
        recog = cls == "ours_executed" or bool(x.get("recognized_before_opponent", False))
        if not recog and bor and blk > 0:
            cand_blks = sim_blocks_by_key.get((bor, mid), []) or sim_blocks_by_key.get((bor, ""), [])
            if any(blk - 3600 <= sb < blk for sb in cand_blks):
                recog = True

        prev_b = last_opp_blk.get(pkey)
        if prev_b is not None and blk - prev_b <= merge_block_span:
            # Merge into previous opportunity: upgrade status if we executed or recognized
            if dedup_in_scope:
                for prev in reversed(dedup_in_scope):
                    if prev["_pkey"] == pkey:
                        if cls == "ours_executed":
                            prev["ours_executed"] = True
                        if recog:
                            prev["recognized"] = True
                        break
            last_opp_blk[pkey] = blk
            continue

        ts_ms = int(x.get("ts_ms", 0) or 0)
        hb = ts_ms // 3_600_000 if ts_ms > 0 else 0
        dedup_in_scope.append(
            {
                "_pkey": pkey,
                "block": blk,
                "ts_ms": ts_ms,
                "period": "peak" if hb in peak_hours else "quiet",
                "ours_executed": cls == "ours_executed",
                "recognized": recog,
            }
        )
        last_opp_blk[pkey] = blk

    # Aggregate intents & realized net PnL (strictly deducting success gas + revert gas + L1 fee)
    def _summarize_period(period_filter: str | None) -> dict:
        opps = [o for o in dedup_in_scope if period_filter is None or o["period"] == period_filter]
        in_scope_cnt = len(opps)
        recog_cnt = sum(1 for o in opps if o["recognized"])
        ours_reconciled_cnt = sum(1 for o in opps if o["ours_executed"])

        p_intents = [
            it for it in intents.values()
            if period_filter is None or (("peak" if it["hr_bucket"] in peak_hours else "quiet") == period_filter)
        ]
        broadcast_cnt = len(p_intents)
        success_intents = 0
        reverted_intents = 0
        timeout_intents = 0
        pending_intents = 0

        realized_profit = 0.0
        success_exec_fee = 0.0
        revert_exec_fee = 0.0
        l1_fee = 0.0
        counted_txs: set[str] = set()

        for it in p_intents:
            statuses = []
            for txh in it["tx_hashes"]:
                rc = receipts_by_tx.get(txh)
                if rc:
                    st = str(rc.get("status", ""))
                    statuses.append(st)
                    if txh not in counted_txs and st in ("success", "reverted"):
                        counted_txs.add(txh)
                        ex_usd = float(rc.get("exec_fee_usd", 0.0) or 0.0)
                        l1_usd = float(rc.get("l1_fee_usd", 0.0) or 0.0)
                        l1_fee += l1_usd
                        if st == "success":
                            realized_profit += float(rc.get("realized_profit_usd", 0.0) or 0.0)
                            success_exec_fee += ex_usd
                        else:
                            revert_exec_fee += ex_usd
            if "success" in statuses:
                success_intents += 1
            elif "reverted" in statuses:
                reverted_intents += 1
            elif "timeout" in statuses:
                timeout_intents += 1
            else:
                pending_intents += 1

        can_report_recog = (
            bool(rec.get("coverage_complete"))
            and int(rec.get("needs_review", 0) or 0) == 0
            and in_scope_cnt > 0
        )
        recog_rate = round(recog_cnt / in_scope_cnt * 100.0, 1) if can_report_recog else None
        fill_rate = round(success_intents / broadcast_cnt * 100.0, 1) if broadcast_cnt > 0 else None
        net_pnl = realized_profit - success_exec_fee - revert_exec_fee - l1_fee

        return {
            "in_scope_opportunities": in_scope_cnt,
            "recognized_before_opponent": recog_cnt,
            "ours_reconciled": ours_reconciled_cnt,
            "recognition_rate_pct": recog_rate,
            "broadcast_intents": broadcast_cnt,
            "confirmed_success_intents": success_intents,
            "reverted_intents": reverted_intents,
            "timeout_intents": timeout_intents,
            "pending_intents": pending_intents,
            "fill_rate_pct": fill_rate,
            "realized_profit_usd": round(realized_profit, 4),
            "success_exec_fee_usd": round(success_exec_fee, 4),
            "revert_exec_fee_usd": round(revert_exec_fee, 4),
            "l1_fee_usd": round(l1_fee, 4),
            "live_net_pnl_usd": round(net_pnl, 4),
        }

    overall = _summarize_period(None)
    peak = _summarize_period("peak")
    quiet = _summarize_period("quiet")

    trigger_order = (
        "shock_immediate",
        "ws_shock_head",
        "shock_burst",
        "ws_eta_head",
        "eta_imminent",
        "ws_critical_head",
        "critical_1s",
        "periodic_hot",
        "cold_sweep",
    )
    triggers_out = []
    for k in list(trigger_order) + [x for x in sorted(trigger_stats) if x not in trigger_order]:
        if k not in trigger_stats:
            continue
        ts = trigger_stats[k]
        triggers_out.append(
            {
                "trigger_source": k,
                "attempts": ts["attempts"],
                "tx_sent": ts["tx_sent"],
                "sim_ok_dry": ts["sim_ok_dry"],
                "sim_revert": ts["sim_revert"],
                "sim_skip_gas": ts["sim_skip_gas"],
                "no_route": ts["no_route"],
                "rate_limited": ts["rate_limited"],
                "detect_to_sim_p50_ms": _percentile(ts["detect_to_sim_ms_vals"], 0.50),
                "detect_to_sim_p95_ms": _percentile(ts["detect_to_sim_ms_vals"], 0.95),
                "total_to_send_p50_ms": _percentile(ts["total_to_send_ms_vals"], 0.50),
                "total_to_send_p95_ms": _percentile(ts["total_to_send_ms_vals"], 0.95),
            }
        )

    target_opps = 30
    return {
        "target_opportunities": target_opps,
        "observed_opportunities": overall["in_scope_opportunities"],
        "progress_pct": round(min(100.0, overall["in_scope_opportunities"] / target_opps * 100.0), 1),
        "ready_for_reeval": overall["in_scope_opportunities"] >= target_opps,
        "coverage_complete": bool(rec.get("coverage_complete")),
        "needs_review": int(rec.get("needs_review", 0) or 0),
        "not_indexed_borrowers": not_indexed_dedup,
        "overall": overall,
        "periods": {"peak": peak, "quiet": quiet},
        "triggers": triggers_out,
        "sim_attempts_total": len(sim_attempts),
        "fixed_cost_note": "节点与运行固定成本独立核算，不与链上账单重复扣减",
    }


def _parse_shadow_telemetry(path: Path, cfg: dict) -> dict:
    rows = _tail_jsonl(path)
    now_ms = int(time.time() * 1000)
    hot_thresh = float(cfg.get("execution", {}).get("hot_watch_hf_threshold", 1.08))

    kpi_history: list[dict] = []
    latest_kpi: dict | None = None
    watch_by_key: dict[tuple[str, str], dict] = {}

    for r in rows:
        ev = r.get("event")
        if ev == "KPI_SUMMARY":
            latest_kpi = r
            kpi_history.append(
                {
                    "ts_ms": r.get("ts_ms", 0),
                    "block": r.get("block", 0),
                    "hype_usd": r.get("hype_usd", 0.0),
                    "rpc_p50_ms": r.get("rpc_p50_ms", 0.0),
                    "rpc_p95_ms": r.get("rpc_p95_ms", 0.0),
                    "rpc_errors": r.get("rpc_errors", 0),
                    "win_blocks": r.get("win_blocks", 0),
                }
            )
        elif ev in ("B_LIQ_WATCH", "B_LIQ_READY"):
            proto = str(r.get("protocol", ""))
            bor = str(r.get("borrower", "")).lower()
            if not proto or not bor:
                continue
            key = (proto, bor)
            prev = watch_by_key.get(key)
            if prev is None or (r.get("ts_ms", 0) >= prev.get("ts_ms", 0)):
                watch_by_key[key] = r

    latest_ts_ms = latest_kpi.get("ts_ms", now_ms) if latest_kpi else now_ms
    cutoff_ms = max(now_ms, latest_ts_ms) - 20 * 60 * 1000

    watchlist: list[dict] = []
    for r in watch_by_key.values():
        ts_ms = int(r.get("ts_ms", 0) or 0)
        if ts_ms < cutoff_ms:
            continue
        hf = float(r.get("health_factor", 99.0) or 99.0)
        dist_pct = ((hf - 1.0) / hf * 100.0) if hf > 0 else 0.0
        age_sec = max(0, int((now_ms - ts_ms) / 1000))
        proto = str(r.get("protocol", ""))
        executable = _is_executable_proto(proto)
        correlated = _is_correlated_pair(proto)
        category = "monitor_only" if not executable else ("correlated" if correlated else "volatile_exec")
        watchlist.append(
            {
                "protocol": proto,
                "protocol_group": _proto_group(proto),
                "executable": executable,
                "correlated": correlated,
                "category": category,
                "borrower": str(r.get("borrower", "")).lower(),
                "status": str(r.get("event", "B_LIQ_WATCH")),
                "collateral_usd": round(float(r.get("collateral_usd", 0.0) or 0.0), 2),
                "debt_usd": round(float(r.get("debt_usd", 0.0) or 0.0), 2),
                "health_factor": round(hf, 5),
                "hf_minus_1pct": round(float(r.get("hf_minus_1pct", hf * 0.99) or 0.0), 5),
                "dist_to_liq_pct": round(dist_pct, 2),
                "close_factor": float(r.get("close_factor", 1.0) or 1.0),
                "seizable_debt_usd": round(float(r.get("seizable_debt_usd", 0.0) or 0.0), 2),
                "est_net_profit_usd": round(float(r.get("est_net_profit_usd", 0.0) or 0.0), 2),
                "is_hot": executable and (hf < hot_thresh),
                "is_ready": executable and (hf < 1.0),
                "block": int(r.get("block", 0) or 0),
                "age_sec": age_sec,
            }
        )

    watchlist.sort(key=lambda x: (x["health_factor"], -x["est_net_profit_usd"]))

    lending_parsed = {
        "total_borrowers": 0,
        "active_debt_borrowers": 0,
        "watch_count": len(watchlist),
        "ready_count": sum(1 for x in watchlist if x["is_ready"]),
        "hot_count": sum(1 for x in watchlist if x["is_hot"]),
        "exec_volatile_watch_count": sum(1 for x in watchlist if x["category"] == "volatile_exec"),
        "exec_volatile_hot_count": sum(1 for x in watchlist if x["category"] == "volatile_exec" and x["is_hot"]),
        "correlated_watch_count": sum(1 for x in watchlist if x["category"] == "correlated"),
        "monitor_only_count": sum(1 for x in watchlist if x["category"] == "monitor_only"),
        "min_hf_desc": "",
    }
    if latest_kpi and isinstance(latest_kpi.get("lending"), str):
        m = LENDING_SUMMARY_RE.search(latest_kpi["lending"])
        if m:
            lending_parsed["total_borrowers"] = int(m.group(1))
            lending_parsed["active_debt_borrowers"] = int(m.group(2))
            lending_parsed["watch_count"] = int(m.group(3))
            lending_parsed["ready_count"] = int(m.group(4))
            lending_parsed["min_hf_desc"] = m.group(5).strip()

    return {
        "latest_kpi": latest_kpi or {},
        "kpi_history": kpi_history[-60:],
        "lending_summary": lending_parsed,
        "watchlist": watchlist,
    }


def _read_journal_events(unit: str) -> tuple[list[dict], list[str]]:
    exec_tags = (
        "[LIQ_TX_CONFIRMED]",
        "[LIQ_TX_SENT]",
        "[LIQ_SIM_OK]",
        "[LIQ_SIM_REVERT]",
        "[LIQ_SIM_SKIP_GAS]",
        "[LIQ_TIER_FILTER]",
        "[LIQ_NO_ROUTE]",
        "[LIQ_ROUTE_READY]",
        "[LIQ_RATE_LIMITED]",
        "[LIQ_TX_TIMEOUT]",
        "[LIQ_RECONCILE]",
        "[HOT_POLL_TRACE]",
        "[COLD_SWEEP_DONE]",
        "SHADOW LIQUIDATION TRIGGERED",
        "verified HyperLiquidator on-chain",
    )
    exec_events: list[dict] = []
    tail_lines: list[str] = []
    try:
        res = subprocess.run(
            ["journalctl", f"_SYSTEMD_UNIT={unit}", "-n", "300", "--no-pager", "--output=short-iso"],
            capture_output=True,
            text=True,
            timeout=3,
        )
        raw_lines = [ANSI_RE.sub("", ln).strip() for ln in res.stdout.splitlines() if ln.strip()]
        for ln in raw_lines:
            parts = ln.split(" ", 3)
            ts_str = parts[0] if parts else ""
            msg = parts[3] if len(parts) >= 4 else ln
            if len(msg) > 28 and msg[4:5] == "-" and msg[10:11] == "T":
                sp = msg.find(" ")
                if sp > 0:
                    msg = msg[sp + 1 :].lstrip()
            tail_lines.append(f"{ts_str[11:19] if len(ts_str) >= 19 else ''} {msg}")
            matched_tag = None
            for tag in exec_tags:
                if tag in msg:
                    matched_tag = tag.strip("[]")
                    break
            if matched_tag:
                level = "info"
                if "CONFIRMED] SUCCESS" in msg or "LIQ_TX_SENT" in msg or "LIQ_SIM_OK" in msg:
                    level = "ok"
                elif "REVERT" in msg or "TIMEOUT" in msg or "RATE_LIMITED" in msg:
                    level = "warn"
                elif "TRIGGERED" in msg:
                    level = "ready"
                exec_events.append({"ts": ts_str, "tag": matched_tag, "level": level, "message": msg})
    except Exception:
        pass
    exec_events.reverse()
    return exec_events[:40], tail_lines[-80:]


def _resolve_token_usd_price(symbol: str, is_stable: bool, native_sym: str, native_px: float) -> float:
    if is_stable:
        return 1.0
    u = symbol.upper()
    if any(k in u for k in ("USD", "EURC", "DAI")):
        return 1.0
    if native_sym.upper() in u:
        return native_px
    if "BTC" in u:
        return 95000.0
    if "ETH" in u:
        return 3400.0
    if "HYPE" in u:
        return 70.0
    if "SOL" in u:
        return 190.0
    if "POL" in u or "MATIC" in u:
        return 0.35
    if "AVAX" in u:
        return 25.0
    return 0.0


def _empty_onchain_state(chain_def: dict, now: float) -> dict:
    return {
        "rpc_ok": False,
        "latest_block": 0,
        "basefee_gwei": 0.0,
        "native_symbol": chain_def["native_symbol"],
        "wallet_native": 0.0,
        "wallet_hype": 0.0,
        "wallet_usd": 0.0,
        "wallet_nonce": 0,
        "contract_owner": "",
        "contract_owner_ok": False,
        "contract_native": 0.0,
        "contract_native_hype": 0.0,
        "contract_balances": [],
        "total_claimable_usd": 0.0,
        "liquidations": [],
        "liquidations_count": 0,
        "liquidations_profit_usd": 0.0,
        "updated_ts": int(now),
    }


def _trigger_onchain_refresh_async(chain_def: dict, cfg: dict, native_px: float) -> None:
    ckey = chain_def["key"]
    with _RPC_LOCK:
        if ckey in _RPC_REFRESHING:
            return
        _RPC_REFRESHING.add(ckey)

    def _worker() -> None:
        try:
            _fetch_onchain_state_blocking(chain_def, cfg, native_px)
        finally:
            with _RPC_LOCK:
                _RPC_REFRESHING.discard(ckey)

    threading.Thread(target=_worker, name=f"mev-rpc-{ckey}", daemon=True).start()


def _read_onchain_state(
    chain_def: dict, cfg: dict, native_px: float, force: bool = False, allow_blocking: bool = False
) -> dict:
    ckey = chain_def["key"]
    now = time.time()
    with _RPC_LOCK:
        slot = _RPC_CACHE.setdefault(
            ckey,
            {
                "ts": 0.0,
                "data": None,
                "events_scanned_to": chain_def["deploy_block"] - 1,
                "events": [],
                "events_seen": set(),
            },
        )
        cached = slot["data"]
        fresh = cached is not None and (now - slot["ts"]) < RPC_CACHE_TTL
        if not force and fresh:
            return cached
    if not allow_blocking:
        _trigger_onchain_refresh_async(chain_def, cfg, native_px)
        return cached if cached is not None else _empty_onchain_state(chain_def, now)
    return _fetch_onchain_state_blocking(chain_def, cfg, native_px)


def _fetch_onchain_state_blocking(chain_def: dict, cfg: dict, native_px: float) -> dict:
    ckey = chain_def["key"]
    now = time.time()
    with _RPC_LOCK:
        slot = _RPC_CACHE.setdefault(
            ckey,
            {
                "ts": 0.0,
                "data": None,
                "events_scanned_to": chain_def["deploy_block"] - 1,
                "events": [],
                "events_seen": set(),
            },
        )

    exec_cfg = cfg.get("execution", {})
    liq_contract = exec_cfg.get("liquidator_contract", "").strip()
    owner_addr = exec_cfg.get("owner_address", "").strip()
    mc3_addr = cfg.get("network", {}).get("multicall3_address", MULTICALL3_DEFAULT)
    rpc_urls = _load_rpc_urls(chain_def, cfg)
    tokens_cfg = cfg.get("tokens", [])
    tok_by_addr = {t["address"].lower(): t for t in tokens_cfg}
    native_sym = chain_def["native_symbol"]

    result = _empty_onchain_state(chain_def, now)

    last_err = ""
    for rpc_url in rpc_urls:
        try:
            blk_hex = _rpc_call(rpc_url, "eth_blockNumber", [])
            latest_block = int(blk_hex, 16) if blk_hex else 0
            result["latest_block"] = latest_block

            gas_hex = _rpc_call(rpc_url, "eth_gasPrice", [])
            if gas_hex:
                result["basefee_gwei"] = round(int(gas_hex, 16) / 1e9, 4)

            if owner_addr:
                bal_hex = _rpc_call(rpc_url, "eth_getBalance", [owner_addr, "latest"])
                if bal_hex:
                    amt = int(bal_hex, 16) / 1e18
                    result["wallet_native"] = round(amt, 6)
                    result["wallet_hype"] = round(amt, 6)
                    result["wallet_usd"] = round(amt * native_px, 2)
                nonce_hex = _rpc_call(rpc_url, "eth_getTransactionCount", [owner_addr, "latest"])
                if nonce_hex:
                    result["wallet_nonce"] = int(nonce_hex, 16)

            if liq_contract:
                c_nat_hex = _rpc_call(rpc_url, "eth_getBalance", [liq_contract, "latest"])
                if c_nat_hex:
                    cn = round(int(c_nat_hex, 16) / 1e18, 6)
                    result["contract_native"] = cn
                    result["contract_native_hype"] = cn

                calls: list[tuple[str, bool, str]] = [(liq_contract, True, SEL_OWNER)]
                bal_cd = SEL_BALANCE_OF + _pad32_addr(liq_contract)
                for t in tokens_cfg:
                    calls.append((t["address"], True, bal_cd))
                mc_raw = _rpc_call(
                    rpc_url, "eth_call", [{"to": mc3_addr, "data": _encode_aggregate3(calls)}, "latest"]
                )
                decoded = _decode_aggregate3(mc_raw) if mc_raw else []
                if decoded:
                    ok_owner, d_owner = decoded[0]
                    if ok_owner and len(d_owner) >= 32:
                        onchain_owner = "0x" + d_owner[12:32].hex()
                        result["contract_owner"] = onchain_owner
                        result["contract_owner_ok"] = (
                            bool(owner_addr) and onchain_owner.lower() == owner_addr.lower()
                        )

                    total_claim = result["contract_native"] * native_px
                    balances = []
                    for idx, t in enumerate(tokens_cfg):
                        if idx + 1 >= len(decoded):
                            break
                        ok_b, d_b = decoded[idx + 1]
                        if not ok_b or len(d_b) < 32:
                            continue
                        raw_amt = int.from_bytes(d_b[:32], "big")
                        if raw_amt == 0:
                            continue
                        dec = int(t.get("decimals", 18))
                        amt = raw_amt / (10**dec)
                        px = _resolve_token_usd_price(
                            t["symbol"], bool(t.get("is_stable", False)), native_sym, native_px
                        )
                        usd = amt * px
                        total_claim += usd
                        balances.append(
                            {"symbol": t["symbol"], "address": t["address"], "amount": round(amt, 6), "usd": round(usd, 2)}
                        )
                    balances.sort(key=lambda x: -x["usd"])
                    result["contract_balances"] = balances
                    result["total_claimable_usd"] = round(total_claim, 2)

                deploy_blk = chain_def["deploy_block"]
                safe_head = max(deploy_blk, latest_block - 20)
                with _RPC_LOCK:
                    scan_from = slot["events_scanned_to"] + 1
                    cached_events = list(slot["events"])
                    seen_keys = set(slot["events_seen"])

                cur_from = max(deploy_blk, scan_from)
                span = chain_def["log_chunk_span"]
                chunks_done = 0
                while cur_from <= safe_head and chunks_done < 4:
                    if chunks_done > 0:
                        time.sleep(0.20)
                    cur_to = min(cur_from + span, safe_head)
                    chunks_done += 1
                    logs = _rpc_call(
                        rpc_url,
                        "eth_getLogs",
                        [
                            {
                                "address": liq_contract,
                                "fromBlock": hex(cur_from),
                                "toBlock": hex(cur_to),
                                "topics": [TOPIC_LIQ_EXECUTED],
                            }
                        ],
                    )
                    for lg in logs or []:
                        tx_hash = str(lg.get("transactionHash", "")).lower()
                        ukey = f"{tx_hash}:{lg.get('logIndex', '0x0')}"
                        if ukey in seen_keys:
                            continue
                        seen_keys.add(ukey)
                        topics = lg.get("topics", [])
                        data_bytes = bytes.fromhex(str(lg.get("data", "0x")).removeprefix("0x"))
                        if len(topics) < 3 or len(data_bytes) < 160:
                            continue
                        proto_kind = int(topics[1], 16)
                        proto_name = {1: "Morpho Blue", 2: "Aave V3", 3: "Euler V2"}.get(
                            proto_kind, f"Protocol#{proto_kind}"
                        )
                        borrower = "0x" + topics[2][-40:].lower()
                        coll_addr = "0x" + data_bytes[12:32].hex()
                        debt_addr = "0x" + data_bytes[44:64].hex()
                        seized_raw = int.from_bytes(data_bytes[64:96], "big")
                        repaid_raw = int.from_bytes(data_bytes[96:128], "big")
                        profit_raw = int.from_bytes(data_bytes[128:160], "big")

                        c_meta = tok_by_addr.get(coll_addr.lower(), {"symbol": coll_addr[:8], "decimals": 18, "is_stable": False})
                        d_meta = tok_by_addr.get(debt_addr.lower(), {"symbol": debt_addr[:8], "decimals": 18, "is_stable": False})
                        c_amt = seized_raw / (10 ** int(c_meta.get("decimals", 18)))
                        d_amt = repaid_raw / (10 ** int(d_meta.get("decimals", 18)))
                        p_amt = profit_raw / (10 ** int(d_meta.get("decimals", 18)))
                        d_px = _resolve_token_usd_price(
                            d_meta["symbol"], bool(d_meta.get("is_stable", False)), native_sym, native_px
                        )
                        cached_events.append(
                            {
                                "tx_hash": tx_hash,
                                "block": int(lg.get("blockNumber", "0x0"), 16),
                                "protocol": proto_name,
                                "borrower": borrower,
                                "collateral_symbol": c_meta["symbol"],
                                "debt_symbol": d_meta["symbol"],
                                "seized_amount": round(c_amt, 6),
                                "repaid_amount": round(d_amt, 6),
                                "repaid_usd": round(d_amt * d_px, 2),
                                "profit_amount": round(p_amt, 6),
                                "profit_usd": round(p_amt * d_px, 2),
                            }
                        )
                    cur_from = cur_to + 1

                cached_events.sort(key=lambda x: -x["block"])
                with _RPC_LOCK:
                    slot["events_scanned_to"] = min(safe_head, cur_from - 1) if chunks_done > 0 else safe_head
                    slot["events"] = cached_events
                    slot["events_seen"] = seen_keys

                result["liquidations"] = cached_events[:50]
                result["liquidations_count"] = len(cached_events)
                result["liquidations_profit_usd"] = round(sum(x["profit_usd"] for x in cached_events), 2)

            result["rpc_ok"] = True
            break
        except Exception as e:
            last_err = str(e)[:200]
            continue

    if not result["rpc_ok"]:
        result["rpc_error"] = last_err
        with _RPC_LOCK:
            if slot["data"] is not None and slot["data"].get("rpc_ok"):
                return slot["data"]

    with _RPC_LOCK:
        slot["ts"] = now
        slot["data"] = result
    return result


def build_chain_state(chain_key: str, force: bool = False, allow_blocking_rpc: bool = False,
                      *, refresh: bool = False) -> dict:
    chain_def = CHAINS.get(chain_key, CHAINS["hyperevm"])
    ckey = chain_def["key"]
    # Browsers can read the previous complete snapshot during a refresh. A cold
    # start, an explicit refresh or a stalled worker still uses the build lock.
    ttl = STATE_CACHE_TTL if refresh else MAX_SNAPSHOT_AGE
    now = time.monotonic()
    with _STATE_LOCK:
        cached = _STATE_CACHE.get(ckey)
        if not force and cached and (now - cached["ts"]) < ttl:
            return cached["data"]

    with _BUILD_LOCKS[ckey]:
        now = time.monotonic()
        with _STATE_LOCK:
            cached = _STATE_CACHE.get(ckey)
            if not force and cached and (now - cached["ts"]) < ttl:
                return cached["data"]

        cfg = _read_config(chain_def["config_path"])
        svc = _read_systemd_status(chain_def["service"])
        borrowers = _read_borrowers_index(chain_def["borrowers_path"], cfg)
        telem = _parse_shadow_telemetry(chain_def["log_path"], cfg)
        reconcile = _read_reconcile_summary(chain_def["reconcile_path"], cfg)
        validation = _read_validation_scorecard(
            chain_def["executions_path"], chain_def["reconcile_path"], cfg, reconcile_summary=reconcile
        )
        exec_events, logs_tail = _read_journal_events(chain_def["service"])

        latest_kpi = telem.get("latest_kpi") or {}
        native_px = float(latest_kpi.get("hype_usd", 0.0) or 0.0)
        if native_px <= 0.0:
            native_px = chain_def["native_fallback_px"]
        onchain = _read_onchain_state(
            chain_def, cfg, native_px, force=force, allow_blocking=allow_blocking_rpc
        )

        exec_cfg = cfg.get("execution", {})
        lending_cfg = cfg.get("lending", {})
        live_armed = (
            svc["active"]
            and svc["cli_mode"] == "live"
            and bool(exec_cfg.get("enabled", False))
            and not bool(exec_cfg.get("dry_run", True))
        )

        watch_counts_by_grp: dict[str, int] = {}
        hot_counts_by_grp: dict[str, int] = {}
        for w in telem["watchlist"]:
            pg = w["protocol_group"]
            watch_counts_by_grp[pg] = watch_counts_by_grp.get(pg, 0) + 1
            if w["is_hot"]:
                hot_counts_by_grp[pg] = hot_counts_by_grp.get(pg, 0) + 1
        for p in borrowers["protocols"]:
            pg = _proto_group(p["name"])
            p["watch_count"] = watch_counts_by_grp.get(pg, 0) if p["name"] == pg else sum(
                1 for w in telem["watchlist"] if w["protocol"] == p["name"]
            )
            p["hot_count"] = hot_counts_by_grp.get(pg, 0) if p["name"] == pg else sum(
                1 for w in telem["watchlist"] if w["protocol"] == p["name"] and w["is_hot"]
            )

        state = {
            "chain": {
                "key": ckey,
                "label": chain_def["label"],
                "chain_id": chain_def["chain_id"],
                "native_symbol": chain_def["native_symbol"],
                "explorer": chain_def["explorer"],
                "deploy_block": chain_def["deploy_block"],
            },
            "ts_cst": datetime.now(CST_TZ).strftime("%Y-%m-%d %H:%M:%S"),
            "service": svc,
            "live_armed": live_armed,
            "config": {
                "chain_id": cfg.get("network", {}).get("chain_id", chain_def["chain_id"]),
                "enabled": bool(exec_cfg.get("enabled", False)),
                "dry_run": bool(exec_cfg.get("dry_run", True)),
                "liquidator_contract": exec_cfg.get("liquidator_contract", ""),
                "owner_address": exec_cfg.get("owner_address", ""),
                "min_net_profit_usd": float(exec_cfg.get("min_net_profit_usd", 2.0)),
                "max_gas_cost_share_pct": float(exec_cfg.get("max_gas_cost_share_pct", 35.0)),
                "max_priority_fee_gwei": float(exec_cfg.get("max_priority_fee_gwei", 50.0)),
                "min_priority_fee_gwei": float(exec_cfg.get("min_priority_fee_gwei", 0.15)),
                "gas_limit_morpho": int(exec_cfg.get("gas_limit_morpho", 750000)),
                "gas_limit_aave": int(exec_cfg.get("gas_limit_aave", 1200000)),
                "max_tx_per_minute": int(exec_cfg.get("max_tx_per_minute", 5)),
                "borrower_cooldown_secs": int(exec_cfg.get("borrower_cooldown_secs", 15)),
                "trigger_hf_threshold": float(exec_cfg.get("trigger_hf_threshold", 1.0005)),
                "hot_watch_hf_threshold": float(exec_cfg.get("hot_watch_hf_threshold", 1.08)),
                "hot_poll_interval_secs": int(exec_cfg.get("hot_poll_interval_secs", 1)),
                "hf_poll_interval_secs": int(lending_cfg.get("hf_poll_interval_secs", 20)),
                "oracle_shock_trigger_pct": float(lending_cfg.get("oracle_shock_trigger_pct", 0.4)),
                "telegram_enabled": bool(exec_cfg.get("telegram_notify_script", "").strip()),
                "pools_count": len(cfg.get("pools", [])),
                "tokens_count": len(cfg.get("tokens", [])),
            },
            "onchain": onchain,
            "scanner": {
                "block": latest_kpi.get("block", onchain.get("latest_block", 0)),
                "native_usd": round(native_px, 4),
                "hype_usd": round(native_px, 4),
                "rpc_p50_ms": round(float(latest_kpi.get("rpc_p50_ms", 0.0) or 0.0), 1),
                "rpc_p95_ms": round(float(latest_kpi.get("rpc_p95_ms", 0.0) or 0.0), 1),
                "rpc_errors": int(latest_kpi.get("rpc_errors", 0) or 0),
                "win_blocks": int(latest_kpi.get("win_blocks", 0) or 0),
                "lending": telem["lending_summary"],
                "kpi_history": telem["kpi_history"],
            },
            "protocols": borrowers["protocols"],
            "watchlist": telem["watchlist"],
            "reconciliation": reconcile,
            "validation": validation,
            "exec_events": exec_events,
            "logs_tail": logs_tail,
        }

        encoded = _encode(state)
        with _STATE_LOCK:
            _STATE_CACHE[ckey] = {"ts": time.monotonic(), "data": state, "encoded": encoded}
        return state


def _encode(data: dict) -> bytes:
    return json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def _state_payload(chain: str, state: dict, overview: dict, portal: bool) -> bytes:
    if portal:
        return _encode({"chains_overview": overview, "watchlist": state["watchlist"][:4],
                        "scanner": {"rpc_p50_ms": state["scanner"]["rpc_p50_ms"]}})
    # Only the immutable snapshot is cached. Attach current cross-chain and edge data
    # without re-encoding hundreds of borrowers or mixing snapshot generations.
    extras = {"chains_overview": overview}
    if chain == "base":
        extras["base_edge"] = edge_summary()
    with _STATE_LOCK:
        cached = _STATE_CACHE.get(chain, {})
        encoded = cached.get("encoded") if cached.get("data") is state else None
    if not encoded or encoded == b"{}":
        return _encode({**state, **extras})
    return encoded[:-1] + b"," + _encode(extras)[1:]


def build_overview(force: bool = False) -> dict:
    items = {}
    for k in tuple(CHAINS.keys()):
        st = build_chain_state(k, force=force)
        wl = st["watchlist"]
        top = wl[0] if wl else None
        items[k] = {
            "key": k,
            "label": st["chain"]["label"],
            "chain_id": st["chain"]["chain_id"],
            "native_symbol": st["chain"]["native_symbol"],
            "active": st["service"]["active"],
            "live_armed": st["live_armed"],
            "enabled": st["config"]["enabled"],
            "wallet_native": st["onchain"]["wallet_native"],
            "wallet_usd": st["onchain"]["wallet_usd"],
            "claimable_usd": st["onchain"]["total_claimable_usd"],
            "liquidations_count": st["onchain"]["liquidations_count"],
            "active_debt_borrowers": st["scanner"]["lending"]["active_debt_borrowers"],
            "hot_count": st["scanner"]["lending"]["hot_count"],
            "watch_count": st["scanner"]["lending"]["watch_count"],
            "rpc_p50_ms": st["scanner"]["rpc_p50_ms"],
            "min_hf": top["health_factor"] if top else None,
            "min_hf_protocol": top["protocol"] if top else None,
        }
    return items


def edge_summary(path=Path("/var/lib/entropy-base-edge/status.json")):
    """An absent, stale or corrupt sidecar must never affect liquidation state."""
    try:
        with path.open() as f:
            data = json.loads(f.read(4096))
        fields = ("ts height audit_ts live backfill pending liquidations swaps candidates "
                  "b1 b5 replay_candidates advanced partial latest failed liquidation_candidates "
                  "attempts successes profit_raw spent_wei gas_wei "
                  "last_candidate last_usdc last_net_cents last_buy_aero "
                  "head_checked head_pass p50 p95 arrival_p50 misses reconnects audit_errors").split()
        stats = {k: data[k] for k in fields if type(data.get(k)) is int}
        if not -5 <= time.time() - stats["ts"] <= 30 or "height" not in stats:
            return None
        stats["warnings"] = [s for s in data["warnings"] if isinstance(s, str)][:3]
        if data.get("pilot") in ("checking", "armed", "pending", "stopped", "completed", "off"):
            stats["pilot"] = data["pilot"]
        if re.fullmatch(r"0x[a-fA-F0-9]{64}", data.get("last_tx", "")):
            stats["last_tx"] = data["last_tx"]
        if re.fullmatch(r"[a-zA-Z0-9_]{1,40}", data.get("last_skip", "")):
            stats["last_skip"] = data["last_skip"]
        return stats
    except (OSError, ValueError, KeyError, AttributeError, TypeError):
        return None


class MevDashboardHandler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args) -> None:
        return

    def _send(self, code: int, body: bytes, content_type: str) -> None:
        try:
            self.send_response(code)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self) -> None:
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        qs = urllib.parse.parse_qs(parsed.query)

        if path in ("/", "/index.html"):
            if HTML_PATH.exists():
                self._send(200, HTML_PATH.read_bytes(), "text/html; charset=utf-8")
            else:
                self._send(404, b"index.html not found", "text/plain; charset=utf-8")
            return

        if path == "/api/state":
            chain = qs.get("chain", ["hyperevm"])[0].lower()
            if chain not in CHAINS:
                chain = "hyperevm"
            force = qs.get("force", ["0"])[0] in ("1", "true")
            state = build_chain_state(chain, force=force)
            payload = _state_payload(chain, state, build_overview(), qs.get("view") == ["portal"])
            self._send(200, payload, "application/json; charset=utf-8")
            return

        if path == "/api/overview":
            force = qs.get("force", ["0"])[0] in ("1", "true")
            payload = json.dumps(build_overview(force=force), ensure_ascii=False).encode("utf-8")
            self._send(200, payload, "application/json; charset=utf-8")
            return

        if path == "/health":
            self._send(200, b'{"ok":true,"service":"hyperevm-mev-web"}', "application/json; charset=utf-8")
            return

        self._send(404, b'{"error":"not found"}', "application/json; charset=utf-8")


def _bg_state_refresher() -> None:
    while True:
        for k in tuple(CHAINS):
            try:
                build_chain_state(k, refresh=True)
            except Exception as exc:
                print(f"refresh {k} failed ({type(exc).__name__})", flush=True)
        time.sleep(1.0)


def main() -> None:
    threading.Thread(target=_bg_state_refresher, name="mev-bg-refresher", daemon=True).start()
    server = ThreadingHTTPServer((BIND_HOST, BIND_PORT), MevDashboardHandler)
    print(f"entropy-mev-web (HyperEVM + Base + Arbitrum + Polygon) listening on http://{BIND_HOST}:{BIND_PORT}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
