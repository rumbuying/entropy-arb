#!/usr/bin/env python3
"""Unified Portfolio & Multi-Category Ledger Store for Entropy (SQLite WAL).

Tracks:
  - Categories: `portfolio` (6-pool deduplicated overall account), `arb` (perp-arb-rs),
    `vol` (perp-vol-rs), `grid` (perp-grid-rs).
  - Granularities: Daily (`YYYY-MM-DD`, CST Asia/Shanghai), Monthly (`YYYY-MM`),
    Yearly (`YYYY`), and All-Time.
  - Cash flows: Deposits / Withdrawals (excluded from PnL so capital transfers never fake PnL)
    and Manual Adjustments / Rebates / Airdrops (credited to PnL for exact attribution).
  - Historical backfill from perp-arb-rs JSONL archives, perp-vol-rs SQLite, and perp-grid-rs SQLite,
    plus continuous 60-second live snapshots going forward.
"""
from __future__ import annotations

import csv
import glob
import io
import json
import math
import sqlite3
import threading
import time
import urllib.request
from collections import defaultdict
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any
from zoneinfo import ZoneInfo

CST_TZ = ZoneInfo("Asia/Shanghai")

ENTROPY_ROOT = Path("/root/code/entropy")
ARB_LOGS_DIR = ENTROPY_ROOT / "perp-arb-rs" / "logs"
VOL_DB_PATH = ENTROPY_ROOT / "perp-vol-rs" / "data" / "perp-vol.sqlite3"
VOL_LEDGER_JSON = ENTROPY_ROOT / "perp-vol-rs" / "data" / "venue-ledger.json"
GRID_DB_PATH = ENTROPY_ROOT / "perp-grid-rs" / "data" / "perp-grid.sqlite3"

ARB_API_URL = "http://127.0.0.1:9101/api/state"
VOL_API_URL = "http://127.0.0.1:8795/api/status"
GRID_STATUS_URL = "http://127.0.0.1:8789/api/status"
GRID_LIST_URL = "http://127.0.0.1:8789/api/grids"

CATEGORIES = ("portfolio", "arb", "vol", "grid")
CATEGORY_LABELS = {
    "portfolio": "整体账户",
    "arb": "套利 (Arb)",
    "vol": "刷量 (Vol)",
    "grid": "网格 (Grid)",
}

# Deduplicated 6+1 real capital pools
VENUE_LABELS = {
    "arcus": "Arcus (套利+刷量)",
    "bulk": "Bulk (网格+刷量)",
    "hl-arb": "Hyperliquid (套利统一)",
    "lighter-main": "Lighter-Main (套利+刷量)",
    "lighter-rh": "Lighter-RH (套利+刷量)",
    "hl-grid": "Hyperliquid (网格独立)",
    "popdex": "PopDEX (套利+刷量)",
}


def now_ms() -> int:
    return int(time.time() * 1000)


def ts_ms_to_cst_date(ts_ms: int) -> str:
    return datetime.fromtimestamp(ts_ms / 1000.0, tz=CST_TZ).strftime("%Y-%m-%d")


def today_cst() -> str:
    return datetime.now(CST_TZ).strftime("%Y-%m-%d")


def _http_json(url: str, timeout: float = 2.5) -> dict | None:
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "entropy-ledger/1.0"})
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            if resp.status != 200:
                return None
            return json.loads(resp.read().decode("utf-8"))
    except Exception:
        return None


def collapse_arb_venues(raw_venues: dict) -> dict[str, float]:
    """Unify Hyperliquid (`hl-main` + `entropy-io`) into `hl-arb` and keep other slugs."""
    out: dict[str, float] = {}
    hl_sum = 0.0
    has_hl = False
    for k, v in (raw_venues or {}).items():
        try:
            val = float(v or 0.0)
        except (TypeError, ValueError):
            continue
        if not math.isfinite(val):
            continue
        if k in ("entropy-io", "hl-main", "hl-arb"):
            hl_sum += val
            has_hl = True
        elif k in ("lighter", "lighter-main"):
            out["lighter-main"] = val
        elif k in ("lighter_rh", "lighter-rh"):
            out["lighter-rh"] = val
        else:
            out[k] = val
    if has_hl:
        out["hl-arb"] = hl_sum
    return out


class LedgerStore:
    def __init__(
        self,
        db_path: Path,
        arb_logs_dir: Path = ARB_LOGS_DIR,
        vol_db_path: Path = VOL_DB_PATH,
        grid_db_path: Path = GRID_DB_PATH,
        enable_kline_fetch: bool = True,
    ):
        self.db_path = Path(db_path)
        self.arb_logs_dir = Path(arb_logs_dir)
        self.vol_db_path = Path(vol_db_path)
        self.grid_db_path = Path(grid_db_path)
        self.enable_kline_fetch = enable_kline_fetch
        self._lock = threading.RLock()
        if str(self.db_path) != ":memory:":
            self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self.conn = sqlite3.connect(str(self.db_path), check_same_thread=False)
        self.conn.row_factory = sqlite3.Row
        self._init_schema()

    def _init_schema(self) -> None:
        with self._lock:
            self.conn.executescript(
                """
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA busy_timeout = 5000;

                CREATE TABLE IF NOT EXISTS snapshots (
                    ts_ms INTEGER PRIMARY KEY,
                    date_cst TEXT NOT NULL,
                    portfolio_equity_usd REAL NOT NULL,
                    venues_json TEXT NOT NULL,
                    arb_isolated_equity_usd REAL,
                    arb_raw_equity_usd REAL,
                    arb_vol_offset_usd REAL,
                    vol_cum_net_pnl_usd REAL,
                    vol_cum_vol_usd REAL,
                    vol_cum_fees_usd REAL,
                    vol_open_oi_usd REAL,
                    grid_net_pnl_usd REAL,
                    grid_realized_usd REAL,
                    grid_fees_usd REAL,
                    grid_funding_usd REAL,
                    grid_unrealized_usd REAL,
                    grid_marks_json TEXT NOT NULL DEFAULT '{}'
                );
                CREATE INDEX IF NOT EXISTS idx_snapshots_date ON snapshots(date_cst, ts_ms);

                CREATE TABLE IF NOT EXISTS price_cache (
                    venue TEXT NOT NULL,
                    symbol TEXT NOT NULL,
                    ts_ms INTEGER NOT NULL,
                    price REAL NOT NULL,
                    PRIMARY KEY (venue, symbol, ts_ms)
                );

                CREATE TABLE IF NOT EXISTS daily_ledger (
                    date_cst TEXT NOT NULL,
                    category TEXT NOT NULL,
                    open_equity_usd REAL NOT NULL DEFAULT 0.0,
                    close_equity_usd REAL NOT NULL DEFAULT 0.0,
                    net_deposit_usd REAL NOT NULL DEFAULT 0.0,
                    adjustment_usd REAL NOT NULL DEFAULT 0.0,
                    pnl_usd REAL NOT NULL DEFAULT 0.0,
                    realized_pnl_usd REAL NOT NULL DEFAULT 0.0,
                    unrealized_pnl_delta_usd REAL NOT NULL DEFAULT 0.0,
                    fees_usd REAL NOT NULL DEFAULT 0.0,
                    funding_usd REAL NOT NULL DEFAULT 0.0,
                    volume_usd REAL NOT NULL DEFAULT 0.0,
                    trades_count INTEGER NOT NULL DEFAULT 0,
                    roi_pct REAL NOT NULL DEFAULT 0.0,
                    venues_close_json TEXT NOT NULL DEFAULT '{}',
                    source TEXT NOT NULL DEFAULT 'auto',
                    updated_ts_ms INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (date_cst, category)
                );
                CREATE INDEX IF NOT EXISTS idx_daily_cat_date ON daily_ledger(category, date_cst);

                CREATE TABLE IF NOT EXISTS cash_flows (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    date_cst TEXT NOT NULL,
                    flow_type TEXT NOT NULL,      -- 'deposit' | 'withdrawal' | 'adjustment'
                    category TEXT NOT NULL,       -- 'portfolio' | 'arb' | 'vol' | 'grid'
                    venue TEXT NOT NULL,
                    amount_usd REAL NOT NULL,     -- positive magnitude (sign implied by flow_type; adjustment may be +/-)
                    note TEXT NOT NULL DEFAULT ''
                );
                CREATE INDEX IF NOT EXISTS idx_cashflows_date ON cash_flows(date_cst DESC, id DESC);
                """
            )
            self.conn.commit()
            try:
                self.conn.execute(
                    "ALTER TABLE snapshots ADD COLUMN grid_marks_json TEXT NOT NULL DEFAULT '{}'"
                )
                self.conn.commit()
            except sqlite3.OperationalError:
                pass

    def set_cached_price(self, venue: str, symbol: str, ts_ms: int, price: float) -> None:
        hr_ms = (int(ts_ms) // 3_600_000) * 3_600_000
        with self._lock:
            self.conn.execute(
                "INSERT OR REPLACE INTO price_cache (venue, symbol, ts_ms, price) VALUES (?, ?, ?, ?)",
                (venue, symbol, hr_ms, float(price)),
            )
            self.conn.commit()

    def _get_bulk_price_at(self, symbol: str, ts_ms: int) -> float | None:
        """Return hourly open price for a Bulk symbol at `ts_ms`, cached in SQLite."""
        hr_ms = (int(ts_ms) // 3_600_000) * 3_600_000
        with self._lock:
            row = self.conn.execute(
                "SELECT price FROM price_cache WHERE venue = 'bulk' AND symbol = ? AND ts_ms = ?",
                (symbol, hr_ms),
            ).fetchone()
            if row:
                return float(row["price"])

        if not self.enable_kline_fetch:
            with self._lock:
                row = self.conn.execute(
                    """
                    SELECT price FROM price_cache
                    WHERE venue = 'bulk' AND symbol = ? AND ABS(ts_ms - ?) <= 7200000
                    ORDER BY ABS(ts_ms - ?) ASC LIMIT 1
                    """,
                    (symbol, hr_ms, hr_ms),
                ).fetchone()
                return float(row["price"]) if row else None

        try:
            start_q = hr_ms - 3_600_000
            end_q = hr_ms + 72 * 3_600_000
            url = (
                f"https://mainnet-api1.bulk.trade/api/v1/klines"
                f"?symbol={symbol}&interval=1h&startTime={start_q}&endTime={end_q}"
            )
            req = urllib.request.Request(url, headers={"User-Agent": "entropy-ledger/1.0"})
            with urllib.request.urlopen(req, timeout=4.0) as resp:
                ks = json.loads(resp.read().decode("utf-8"))
            if isinstance(ks, list) and ks:
                batch = []
                for k in ks:
                    t_open = int(k.get("t") or 0)
                    px_open = float(k.get("o") or 0.0)
                    if t_open > 0 and px_open > 0:
                        batch.append(("bulk", symbol, (t_open // 3_600_000) * 3_600_000, px_open))
                if batch:
                    with self._lock:
                        self.conn.executemany(
                            "INSERT OR REPLACE INTO price_cache (venue, symbol, ts_ms, price) VALUES (?, ?, ?, ?)",
                            batch,
                        )
                        self.conn.commit()
        except Exception:
            pass

        with self._lock:
            row = self.conn.execute(
                """
                SELECT price FROM price_cache
                WHERE venue = 'bulk' AND symbol = ? AND ABS(ts_ms - ?) <= 7200000
                ORDER BY ABS(ts_ms - ?) ASC LIMIT 1
                """,
                (symbol, hr_ms, hr_ms),
            ).fetchone()
            return float(row["price"]) if row else None

    # ==================== Cash Flows & Manual Adjustments ====================

    def add_cash_flow(
        self,
        date_cst: str,
        flow_type: str,
        category: str,
        venue: str,
        amount_usd: float,
        note: str = "",
        ts_ms: int | None = None,
    ) -> dict[str, Any]:
        if flow_type not in ("deposit", "withdrawal", "adjustment"):
            raise ValueError("flow_type must be deposit, withdrawal, or adjustment")
        if category not in CATEGORIES:
            raise ValueError(f"category must be one of {CATEGORIES}")
        amt = float(amount_usd)
        if not math.isfinite(amt) or abs(amt) < 1e-9:
            raise ValueError("amount_usd must be non-zero finite number")
        if flow_type in ("deposit", "withdrawal"):
            amt = abs(amt)
        ts = ts_ms if ts_ms is not None else now_ms()
        with self._lock:
            cur = self.conn.execute(
                """
                INSERT INTO cash_flows (ts_ms, date_cst, flow_type, category, venue, amount_usd, note)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                """,
                (ts, date_cst.strip(), flow_type, category, venue.strip() or "other", amt, note.strip()),
            )
            row_id = cur.lastrowid
            self.conn.commit()
        return {
            "id": row_id,
            "ts_ms": ts,
            "date_cst": date_cst.strip(),
            "flow_type": flow_type,
            "category": category,
            "venue": venue.strip() or "other",
            "amount_usd": round(amt, 4),
            "note": note.strip(),
        }

    def delete_cash_flow(self, flow_id: int) -> bool:
        with self._lock:
            cur = self.conn.execute("DELETE FROM cash_flows WHERE id = ?", (int(flow_id),))
            self.conn.commit()
            return cur.rowcount > 0

    def list_cash_flows(self, limit: int = 200) -> list[dict[str, Any]]:
        with self._lock:
            rows = self.conn.execute(
                """
                SELECT id, ts_ms, date_cst, flow_type, category, venue, amount_usd, note
                FROM cash_flows
                ORDER BY date_cst DESC, id DESC
                LIMIT ?
                """,
                (int(limit),),
            ).fetchall()
            return [dict(r) for r in rows]

    def _cash_flows_by_date(self) -> tuple[dict[tuple[str, str], float], dict[tuple[str, str], float]]:
        """Return (net_deposits[(date, cat)], adjustments[(date, cat)]).
        Any category deposit/withdrawal also rolls up into `portfolio` unless category == `portfolio`.
        Any category adjustment also rolls up into `portfolio` unless category == `portfolio`.
        """
        deps: dict[tuple[str, str], float] = defaultdict(float)
        adjs: dict[tuple[str, str], float] = defaultdict(float)
        with self._lock:
            rows = self.conn.execute(
                "SELECT date_cst, flow_type, category, amount_usd FROM cash_flows"
            ).fetchall()
        for r in rows:
            d = r["date_cst"]
            ft = r["flow_type"]
            cat = r["category"]
            amt = float(r["amount_usd"])
            if ft == "deposit":
                deps[(d, cat)] += amt
                if cat != "portfolio":
                    deps[(d, "portfolio")] += amt
            elif ft == "withdrawal":
                deps[(d, cat)] -= amt
                if cat != "portfolio":
                    deps[(d, "portfolio")] -= amt
            elif ft == "adjustment":
                adjs[(d, cat)] += amt
                if cat != "portfolio":
                    adjs[(d, "portfolio")] += amt
        return deps, adjs

    # ==================== Live Sampling ====================

    def sample_live(self) -> dict[str, Any] | None:
        """Poll all 3 live local engines (read-only) and persist a deduplicated 60s snapshot."""
        arb = _http_json(ARB_API_URL, timeout=2.5)
        vol = _http_json(VOL_API_URL, timeout=2.5)
        grid_st = _http_json(GRID_STATUS_URL, timeout=2.5)
        grid_ls = _http_json(GRID_LIST_URL, timeout=2.5)
        if not any([arb, vol, grid_st]):
            return None

        ts = now_ms()
        d_str = ts_ms_to_cst_date(ts)

        # Deduplicated 6+1 real venue balances
        venues: dict[str, float] = {}

        # 1. From vol-bot (has real raw equity for arcus, bulk, lighter-main, lighter-rh, popdex)
        vol_venues_map = {}
        if vol:
            for v in vol.get("venues") or []:
                vol_venues_map[v.get("venue")] = v
            if (vol_venues_map.get("arcus") or {}).get("equity_usd", 0) > 0:
                venues["arcus"] = float(vol_venues_map["arcus"]["equity_usd"])
            if (vol_venues_map.get("bulk") or {}).get("equity_usd", 0) > 0:
                venues["bulk"] = float(vol_venues_map["bulk"]["equity_usd"])
            if (vol_venues_map.get("lighter") or {}).get("equity_usd", 0) > 0:
                venues["lighter-main"] = float(vol_venues_map["lighter"]["equity_usd"])
            if (vol_venues_map.get("lighter_rh") or {}).get("equity_usd", 0) > 0:
                venues["lighter-rh"] = float(vol_venues_map["lighter_rh"]["equity_usd"])
            if (vol_venues_map.get("popdex") or {}).get("equity_usd", 0) > 0:
                venues["popdex"] = float(vol_venues_map["popdex"]["equity_usd"])

        # 2. From grid-bot (has bulk + independent hl-grid)
        if grid_st:
            for v in grid_st.get("venues") or []:
                acc = v.get("account") or {}
                eq = float(acc.get("equity_usd") or 0.0)
                if v.get("venue") == "hyperliquid" and eq > 0:
                    venues["hl-grid"] = eq
                elif v.get("venue") == "bulk" and eq > 0 and "bulk" not in venues:
                    venues["bulk"] = eq

        # 3. From arb-bot (has hl-arb / entropy-io + fallback for shared venues)
        arb_isolated_eq = None
        arb_raw_eq = None
        arb_vol_off = None
        if arb:
            eq_obj = arb.get("equity") or {}
            if eq_obj.get("current_total_usd") is not None:
                arb_isolated_eq = float(eq_obj["current_total_usd"])
            if eq_obj.get("raw_total_equity_usd") is not None:
                arb_raw_eq = float(eq_obj["raw_total_equity_usd"])
            if eq_obj.get("vol_offset_usd") is not None:
                arb_vol_off = float(eq_obj["vol_offset_usd"])
            arb_v = (eq_obj.get("venues") or (arb.get("daily") or {}).get("venues") or {})
            hl_arb_eq = float((arb_v.get("entropy-io") or {}).get("current") or 0.0)
            if hl_arb_eq > 0:
                venues["hl-arb"] = hl_arb_eq
            for src_k, dst_k in (
                ("arcus", "arcus"),
                ("lighter-main", "lighter-main"),
                ("lighter-rh", "lighter-rh"),
                ("popdex", "popdex"),
            ):
                if dst_k not in venues:
                    val = float((arb_v.get(src_k) or {}).get("current") or 0.0)
                    if val > 0:
                        venues[dst_k] = val

        portfolio_eq = sum(venues.values())

        # Vol cumulative stats
        vol_cum_pnl = None
        vol_cum_vol = None
        vol_cum_fees = None
        vol_open_oi = None
        if vol:
            all_s = vol.get("all_time_summary") or {}
            vol_cum_pnl = float(all_s.get("net_pnl_usd") or 0.0)
            vol_cum_vol = float(all_s.get("target_volume_usd") or 0.0)
            vol_cum_fees = float(all_s.get("primary_fee_usd") or 0.0) + float(all_s.get("hedge_fee_usd") or 0.0)
            vol_open_oi = float(vol.get("active_bulk_oi_usd") or 0.0) + float(vol.get("active_arcus_oi_usd") or 0.0)

        # Grid cumulative stats (strictly grid-owned positions, FIFO-consistent lot MTM!)
        grid_net = None
        grid_real = None
        grid_fees = None
        grid_fund = None
        grid_unreal = None
        grid_marks: dict[str, float] = {}
        if grid_ls:
            grids = grid_ls.get("grids") or []
            grid_net = 0.0
            grid_real = 0.0
            grid_fees = 0.0
            grid_fund = 0.0
            grid_unreal = 0.0
            for g in grids:
                rec = g.get("record") or {}
                cfg = rec.get("config") or {}
                sym = str(cfg.get("symbol") or "")
                direction = str(cfg.get("direction") or "long").lower()
                sign = -1.0 if direction == "short" else 1.0
                mark = float(
                    (g.get("bbo") or {}).get("mark")
                    or (g.get("position") or {}).get("mark_price")
                    or 0.0
                )
                if sym and mark > 0.0:
                    grid_marks[sym] = mark
                g_r = float(rec.get("realized_pnl_usd") or 0.0)
                g_fe = float(rec.get("total_fees_usd") or 0.0)
                g_fu = float(rec.get("total_funding_usd") or 0.0)
                lots = rec.get("open_lots")
                if isinstance(lots, list) and mark > 0.0:
                    g_u = sum(
                        sign * float(l.get("qty") or 0.0) * (mark - float(l.get("price") or 0.0))
                        for l in lots
                    )
                else:
                    g_u = float(g.get("unrealized_pnl_usd") or 0.0)
                grid_real += g_r
                grid_fees += g_fe
                grid_fund += g_fu
                grid_unreal += g_u
                grid_net += g_r - g_fe + g_fu + g_u

        if portfolio_eq <= 10.0:
            return None

        with self._lock:
            self.conn.execute(
                """
                INSERT OR REPLACE INTO snapshots (
                    ts_ms, date_cst, portfolio_equity_usd, venues_json,
                    arb_isolated_equity_usd, arb_raw_equity_usd, arb_vol_offset_usd,
                    vol_cum_net_pnl_usd, vol_cum_vol_usd, vol_cum_fees_usd, vol_open_oi_usd,
                    grid_net_pnl_usd, grid_realized_usd, grid_fees_usd, grid_funding_usd,
                    grid_unrealized_usd, grid_marks_json
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    ts,
                    d_str,
                    portfolio_eq,
                    json.dumps(venues, sort_keys=True),
                    arb_isolated_eq,
                    arb_raw_eq,
                    arb_vol_off,
                    vol_cum_pnl,
                    vol_cum_vol,
                    vol_cum_fees,
                    vol_open_oi,
                    grid_net,
                    grid_real,
                    grid_fees,
                    grid_fund,
                    grid_unreal,
                    json.dumps(grid_marks, sort_keys=True),
                ),
            )
            self.conn.commit()
        return {
            "ts_ms": ts,
            "date_cst": d_str,
            "portfolio_equity_usd": round(portfolio_eq, 4),
            "venues": {k: round(v, 4) for k, v in sorted(venues.items())},
            "arb_isolated_equity_usd": arb_isolated_eq,
            "arb_vol_offset_usd": arb_vol_off,
            "vol_cum_net_pnl_usd": vol_cum_pnl,
            "grid_net_pnl_usd": grid_net,
        }

    # ==================== Historical Backfill & Daily Materialization ====================

    def _collect_arb_history(self) -> tuple[dict[str, dict[str, Any]], dict[str, dict[str, float]]]:
        """Parse all perp-arb-rs equity.jsonl + archives + trades.jsonl by CST calendar date.

        Returns:
          - arb_daily[date]: {open_eq, close_eq, pnl, fees, volume, trades, venues_close}
          - arb_raw_venues_by_date[date]: per-day (first_venues, last_venues) for portfolio backfill
        """
        eq_by_day: dict[str, list[tuple[int, dict[str, float], dict[str, float]]]] = defaultdict(list)
        if self.arb_logs_dir.exists():
            paths = sorted(glob.glob(str(self.arb_logs_dir / "**" / "equity.jsonl"), recursive=True))
            seen_ts: set[int] = set()
            for p in paths:
                try:
                    with open(p, "r", encoding="utf-8", errors="replace") as fh:
                        for ln in fh:
                            ln = ln.strip()
                            if not ln:
                                continue
                            try:
                                r = json.loads(ln)
                            except json.JSONDecodeError:
                                continue
                            ts_us = int(r.get("ts_us") or 0)
                            if ts_us <= 0 or ts_us in seen_ts:
                                continue
                            seen_ts.add(ts_us)
                            ts_m = ts_us // 1000
                            iso_v = collapse_arb_venues(r.get("venues") or {})
                            tot = sum(iso_v.values())
                            # Filter transient REST 429 drops (< $50 on active pool) or partial <2 venues
                            if len(iso_v) < 2 or tot < 100.0:
                                continue
                            if any(val < 50.0 for k, val in iso_v.items() if k != "popdex"):
                                continue
                            # Reconstruct raw venues when vol_offset is logged (keep iso for arb PnL)
                            raw_v = dict(iso_v)
                            d = ts_ms_to_cst_date(ts_m)
                            eq_by_day[d].append((ts_m, iso_v, raw_v))
                except OSError:
                    continue

        trades_by_day: dict[str, dict[str, float]] = defaultdict(
            lambda: {"trades": 0, "volume": 0.0, "fees": 0.0}
        )
        if self.arb_logs_dir.exists():
            t_paths = sorted(glob.glob(str(self.arb_logs_dir / "**" / "trades.jsonl"), recursive=True))
            seen_t: set[tuple[int, str, float]] = set()
            for p in t_paths:
                try:
                    with open(p, "r", encoding="utf-8", errors="replace") as fh:
                        for ln in fh:
                            ln = ln.strip()
                            if not ln:
                                continue
                            try:
                                r = json.loads(ln)
                            except json.JSONDecodeError:
                                continue
                            ts_us = int(r.get("ts_us") or 0)
                            sym = str(r.get("symbol") or "")
                            qty = abs(float(r.get("qty") or 0.0))
                            key = (ts_us, sym, round(qty, 8))
                            if ts_us <= 0 or key in seen_t:
                                continue
                            seen_t.add(key)
                            d = ts_ms_to_cst_date(ts_us // 1000)
                            px = float(r.get("maker_px") or r.get("hedge_px") or 0.0)
                            mf = float(r.get("maker_fee_usd") or 0.0)
                            hf = float(r.get("hedge_fee_usd") or 0.0)
                            trades_by_day[d]["trades"] += 1
                            trades_by_day[d]["volume"] += qty * px * 2.0
                            trades_by_day[d]["fees"] += mf + hf
                except OSError:
                    continue

        arb_daily: dict[str, dict[str, Any]] = {}
        arb_venue_bounds: dict[str, dict[str, Any]] = {}
        prev_close_venues: dict[str, float] = {}

        for d in sorted(eq_by_day.keys()):
            rows = sorted(eq_by_day[d], key=lambda x: x[0])
            # Determine per-venue first & last valid equity on this day
            first_v: dict[str, float] = {}
            last_v: dict[str, float] = {}
            for _ts, vmap, _rv in rows:
                for k, val in vmap.items():
                    if k not in first_v:
                        # Chain continuously from previous day's close if venue was already active!
                        first_v[k] = prev_close_venues.get(k, val)
                    last_v[k] = val
            # Compute day PnL strictly across venues present on this day (immune to mid-day venue onboarding!)
            day_pnl = sum(last_v[k] - first_v[k] for k in last_v if k in first_v)
            open_tot = sum(first_v[k] for k in last_v if k in first_v)
            close_tot = sum(last_v.values())
            prev_close_venues.update(last_v)

            td = trades_by_day.get(d, {"trades": 0, "volume": 0.0, "fees": 0.0})
            arb_daily[d] = {
                "open_eq": open_tot,
                "close_eq": close_tot,
                "pnl": day_pnl,
                "fees": td["fees"],
                "funding": 0.0,
                "volume": td["volume"],
                "trades": int(td["trades"]),
                "venues_close": last_v,
            }
            arb_venue_bounds[d] = {"first": first_v, "last": last_v}

        return arb_daily, arb_venue_bounds

    def _collect_vol_history(self) -> dict[str, dict[str, Any]]:
        """Read perp-vol-rs SQLite cycles & fills grouped by CST date."""
        out: dict[str, dict[str, Any]] = defaultdict(
            lambda: {
                "pnl": 0.0,
                "realized": 0.0,
                "fees": 0.0,
                "funding": 0.0,
                "volume": 0.0,
                "trades": 0,
                "open_oi": 0.0,
            }
        )
        if not self.vol_db_path.exists():
            return {}
        try:
            conn = sqlite3.connect(f"file:{self.vol_db_path}?mode=ro", uri=True)
            conn.row_factory = sqlite3.Row
            rows = conn.execute("SELECT phase, started_ts_ms, settled_ts_ms, record_json FROM cycles").fetchall()
            conn.close()
        except Exception:
            return {}

        tday = today_cst()
        for r in rows:
            try:
                c = json.loads(r["record_json"])
            except Exception:
                continue
            p_in = float(c.get("primary_entry_qty") or 0.0)
            h_in = float(c.get("hedge_entry_qty") or 0.0)
            pfee = float(c.get("primary_fee_usd") or 0.0)
            hfee = float(c.get("hedge_fee_usd") or 0.0)
            if p_in <= 1e-12 and h_in <= 1e-12 and abs(pfee) <= 1e-12 and abs(hfee) <= 1e-12:
                continue
            ts_ref = r["settled_ts_ms"] or r["started_ts_ms"]
            d = ts_ms_to_cst_date(int(ts_ref)) if ts_ref else tday
            net = float(c.get("net_pnl_usd") or 0.0)
            fund = float(c.get("est_funding_pnl_usd") or 0.0)
            tvol = float(c.get("target_volume_usd") or 0.0)
            # If still open (HOLDING/QUOTING_EXIT/etc., excluding terminal SETTLED & ABORTED),
            # pin to today and reflect current fee + funding cleanly
            if r["phase"] not in ("SETTLED", "ABORTED"):
                d = tday
                if abs(net) < 1e-12 and (pfee + hfee) > 0:
                    net = -(pfee + hfee) + fund
                p_open = max(0.0, p_in - float(c.get("primary_exit_qty") or 0.0))
                if p_open > 1e-12 and p_in > 1e-12:
                    out[d]["open_oi"] += p_open * (float(c.get("primary_entry_notional") or 0.0) / p_in)
            out[d]["pnl"] += net
            out[d]["realized"] += net
            out[d]["fees"] += pfee + hfee
            out[d]["funding"] += fund
            out[d]["volume"] += tvol
            out[d]["trades"] += 1
        return dict(out)

    def _collect_grid_history(self) -> tuple[dict[str, dict[str, Any]], dict[str, dict[str, float]]]:
        """Read perp-grid-rs SQLite grids, fills, funding, equity_snapshots + our own MTM snapshots
        for exact Mark-to-Market daily Grid PnL (immune to Bulk wallet-balance omission & shared-venue vol).
        """
        out: dict[str, dict[str, Any]] = defaultdict(
            lambda: {
                "open_eq": 0.0,
                "close_eq": 0.0,
                "pnl": 0.0,
                "realized": 0.0,
                "unreal_delta": 0.0,
                "fees": 0.0,
                "funding": 0.0,
                "volume": 0.0,
                "trades": 0,
                "venues_close": {},
            }
        )
        grid_venue_bounds: dict[str, dict[str, Any]] = {}

        # Read our own authoritative MTM snapshots first so we know bootstrap timestamp & live marks
        with self._lock:
            snap_rows = self.conn.execute(
                """
                SELECT date_cst, ts_ms, grid_net_pnl_usd, grid_realized_usd, grid_fees_usd,
                       grid_funding_usd, grid_unrealized_usd, grid_marks_json
                FROM snapshots
                WHERE grid_net_pnl_usd IS NOT NULL
                ORDER BY ts_ms ASC
                """
            ).fetchall()
        by_day_s: dict[str, list[sqlite3.Row]] = defaultdict(list)
        for r in snap_rows:
            by_day_s[r["date_cst"]].append(r)
        first_snap_ts = int(snap_rows[0]["ts_ms"]) if snap_rows else 10**18
        first_snap_date = str(snap_rows[0]["date_cst"]) if snap_rows else None

        grids_meta: list[dict[str, Any]] = []
        fills_by_grid: dict[str, list[dict[str, Any]]] = defaultdict(list)
        fund_by_grid: dict[str, list[tuple[int, float]]] = defaultdict(list)

        if self.grid_db_path.exists():
            try:
                conn = sqlite3.connect(f"file:{self.grid_db_path}?mode=ro", uri=True)
                conn.row_factory = sqlite3.Row

                # Load grid definitions & current open_lots if table exists
                try:
                    for gr in conn.execute(
                        "SELECT id, venue, symbol, created_ts, state_json, config_json FROM grids"
                    ):
                        state = {}
                        cfg = {}
                        try:
                            state = json.loads(gr["state_json"] or "{}")
                        except Exception:
                            pass
                        try:
                            cfg = json.loads(gr["config_json"] or "{}")
                        except Exception:
                            pass
                        lots = state.get("open_lots") or []
                        direction = str(cfg.get("direction") or "long").lower()
                        sign = -1.0 if direction == "short" else 1.0
                        cur_qty = sum(float(l.get("qty") or 0.0) for l in lots) * sign
                        init_px = float(lots[0].get("price") or 0.0) if lots else 0.0
                        grids_meta.append(
                            {
                                "id": str(gr["id"]),
                                "venue": str(gr["venue"]),
                                "symbol": str(gr["symbol"]),
                                "created_ts": int(gr["created_ts"] or 0),
                                "cur_qty": cur_qty,
                                "init_px": init_px,
                                "sign": sign,
                            }
                        )
                except sqlite3.OperationalError:
                    grids_meta = []

                # Fills
                for r in conn.execute(
                    "SELECT grid_id, side, price, qty, fee_usd, ts_ms FROM fills ORDER BY ts_ms ASC"
                ):
                    ts_m = int(r["ts_ms"])
                    d = ts_ms_to_cst_date(ts_m)
                    px = float(r["price"])
                    qty = float(r["qty"])
                    fee = float(r["fee_usd"] or 0.0)
                    out[d]["volume"] += abs(px * qty)
                    out[d]["fees"] += fee
                    out[d]["trades"] += 1
                    gid = r["grid_id"]
                    if gid:
                        fills_by_grid[str(gid)].append(
                            {
                                "ts_ms": ts_m,
                                "side": str(r["side"]).lower(),
                                "price": px,
                                "qty": qty,
                                "fee": fee,
                            }
                        )

                # Funding (strictly grid-owned positions; ignore NULL grid_id from shared-venue vol!)
                for r in conn.execute(
                    "SELECT grid_id, amount_usd, ts_ms FROM funding_payments WHERE grid_id IS NOT NULL ORDER BY ts_ms ASC"
                ):
                    ts_m = int(r["ts_ms"])
                    d = ts_ms_to_cst_date(ts_m)
                    amt = float(r["amount_usd"] or 0.0)
                    out[d]["funding"] += amt
                    fund_by_grid[str(r["grid_id"])].append((ts_m, amt))

                # Helper: signed inventory at timestamp T, MTM PnL on [t0, t1), and Bulk uPnL at T
                def _qty_at(gm: dict[str, Any], t_ms: int) -> float:
                    if t_ms < gm["created_ts"]:
                        return 0.0
                    q = gm["cur_qty"]
                    for f in fills_by_grid.get(gm["id"], ()):
                        if f["ts_ms"] >= t_ms:
                            delta = f["qty"] if f["side"] == "buy" else -f["qty"]
                            q -= delta
                    return q

                def _grid_upnl_at(gm: dict[str, Any], t_ms: int, px: float) -> float:
                    if px <= 0.0:
                        return 0.0
                    # Reconstruct weighted-average cost basis from grid creation up to t_ms.
                    # If the grid imported an existing exchange position (`abs(q_init) > 0`),
                    # that position was already on the venue even if the first equity_snapshot
                    # occurred minutes before `created_ts` during engine startup.
                    q_init = _qty_at(gm, gm["created_ts"])
                    if t_ms < gm["created_ts"]:
                        if abs(q_init) > 1e-12 and (gm["created_ts"] - t_ms) <= 86_400_000:
                            return q_init * (px - gm["init_px"])
                        return 0.0
                    q = q_init
                    cost = q_init * gm["init_px"] if abs(q_init) > 1e-12 else 0.0
                    for f in fills_by_grid.get(gm["id"], ()):
                        if f["ts_ms"] < gm["created_ts"]:
                            continue
                        if f["ts_ms"] >= t_ms:
                            break
                        dq = f["qty"] if f["side"] == "buy" else -f["qty"]
                        if (q >= 0 and dq >= 0) or (q <= 0 and dq <= 0):
                            cost += dq * f["price"]
                            q += dq
                        else:
                            if abs(q) > 1e-12:
                                avg = cost / q
                                close_q = min(abs(q), abs(dq))
                                sign_q = 1.0 if q > 0 else -1.0
                                cost -= sign_q * close_q * avg
                                q -= sign_q * close_q
                                rem = abs(dq) - close_q
                                if rem > 1e-12:
                                    sign_d = 1.0 if dq > 0 else -1.0
                                    q += sign_d * rem
                                    cost += sign_d * rem * f["price"]
                    return q * px - cost

                def _bulk_grid_upnl_at(t_ms: int) -> float:
                    tot_u = 0.0
                    for gm in grids_meta:
                        if gm["venue"] != "bulk":
                            continue
                        px = self._get_bulk_price_at(gm["symbol"], t_ms)
                        if px is not None and px > 0.0:
                            tot_u += _grid_upnl_at(gm, t_ms, px)
                    return tot_u

                def _mtm_pnl_interval(t0: int, t1: int, end_marks: dict[str, float] | None = None) -> tuple[float, bool]:
                    if not grids_meta or t1 <= t0:
                        return 0.0, False
                    total = 0.0
                    computed_any = False
                    for gm in grids_meta:
                        if gm["venue"] != "bulk" or t1 <= gm["created_ts"]:
                            continue
                        eff_t0 = max(t0, gm["created_ts"])
                        sym = gm["symbol"]
                        px0 = self._get_bulk_price_at(sym, eff_t0)
                        px1 = (end_marks or {}).get(sym) or self._get_bulk_price_at(sym, t1)
                        if not px0 or not px1:
                            continue
                        q0 = _qty_at(gm, eff_t0)
                        q1 = _qty_at(gm, t1)
                        cf = 0.0
                        for f in fills_by_grid.get(gm["id"], ()):
                            if eff_t0 <= f["ts_ms"] < t1:
                                cf += (f["price"] * f["qty"] if f["side"] == "sell" else -f["price"] * f["qty"]) - f["fee"]
                        fu = sum(a for ts_f, a in fund_by_grid.get(gm["id"], ()) if eff_t0 <= ts_f < t1)
                        total += (q1 * px1 - q0 * px0) + cf + fu
                        computed_any = True
                    return total, computed_any

                # Equity snapshots (bulk + hl-grid)
                eq_rows = conn.execute(
                    "SELECT venue, equity_usd, ts_ms FROM equity_snapshots ORDER BY ts_ms ASC"
                ).fetchall()
                by_day_v_ts: dict[str, dict[str, list[tuple[int, float]]]] = defaultdict(lambda: defaultdict(list))
                for r in eq_rows:
                    v = "hl-grid" if r["venue"] == "hyperliquid" else str(r["venue"])
                    eq = float(r["equity_usd"] or 0.0)
                    if eq > 1.0:
                        ts_m = int(r["ts_ms"])
                        d = ts_ms_to_cst_date(ts_m)
                        by_day_v_ts[d][v].append((ts_m, eq))

                prev_v: dict[str, float] = {}
                for d in sorted(by_day_v_ts.keys()):
                    first_v: dict[str, float] = {}
                    last_v: dict[str, float] = {}
                    day_start_ms = int(datetime.strptime(d, "%Y-%m-%d").replace(tzinfo=CST_TZ).timestamp() * 1000)
                    day_end_ms = day_start_ms + 86_400_000
                    for v, pairs in by_day_v_ts[d].items():
                        raw_first_ts, raw_first_eq = pairs[0]
                        raw_last_ts, raw_last_eq = pairs[-1]
                        # Pre-MTM-fix Bulk equity_snapshots stored wallet cash balance (totalMargin)
                        # excluding unrealizedPnl; adjust to true MTM equity for historical dates!
                        adj_first = raw_first_eq
                        adj_last = raw_last_eq
                        if v == "bulk" and grids_meta:
                            if raw_first_ts < first_snap_ts:
                                adj_first = raw_first_eq + _bulk_grid_upnl_at(raw_first_ts)
                            if raw_last_ts < first_snap_ts:
                                adj_last = raw_last_eq + _bulk_grid_upnl_at(day_end_ms if (first_snap_date is None or d < first_snap_date) else raw_last_ts)
                        first_v[v] = prev_v.get(v, adj_first)
                        last_v[v] = adj_last
                    prev_v.update(last_v)
                    grid_venue_bounds[d] = {"first": first_v, "last": last_v, "series": by_day_v_ts[d]}
                    out[d]["open_eq"] = sum(first_v.values())
                    out[d]["close_eq"] = sum(last_v.values())
                    out[d]["venues_close"] = last_v

                    # Historical days before our live snapshots: exact Mark-to-Market Grid PnL!
                    if first_snap_date is None or d < first_snap_date:
                        mtm_val, ok_mtm = _mtm_pnl_interval(day_start_ms, day_end_ms)
                        if ok_mtm:
                            out[d]["pnl"] = mtm_val
                        else:
                            out[d]["pnl"] = sum(last_v[k] - first_v[k] for k in last_v if k in first_v)

                conn.close()
            except Exception:
                _mtm_pnl_interval = None  # type: ignore[assignment]
        else:
            _mtm_pnl_interval = None  # type: ignore[assignment]

        # Override with our own exact FIFO-consistent grid_net_pnl_usd delta for days sampled in `snapshots`!
        prev_net: float | None = None
        prev_real: float | None = None
        prev_unreal: float | None = None
        for d in sorted(by_day_s.keys()):
            rows = by_day_s[d]
            first = rows[0]
            last = rows[-1]
            start_net = prev_net if prev_net is not None else float(first["grid_net_pnl_usd"])
            end_net = float(last["grid_net_pnl_usd"])
            start_real = prev_real if prev_real is not None else float(first["grid_realized_usd"] or 0.0)
            end_real = float(last["grid_realized_usd"] or 0.0)
            start_unreal = prev_unreal if prev_unreal is not None else float(first["grid_unrealized_usd"] or 0.0)
            end_unreal = float(last["grid_unrealized_usd"] or 0.0)

            if prev_net is not None:
                # Full days after bootstrap: 100% pure isolated grid-owned MTM PnL delta!
                out[d]["pnl"] = end_net - start_net
                out[d]["realized"] = end_real - start_real
                out[d]["unreal_delta"] = end_unreal - start_unreal
            else:
                # Bootstrap day: seamlessly stitch exact pre-snapshot MTM PnL (00:00 -> first_snap_ts)
                # + exact post-snapshot isolated grid MTM PnL delta (first_snap_ts -> latest)!
                pre_delta = 0.0
                used_mtm = False
                if grids_meta and "_mtm_pnl_interval" in locals() and callable(_mtm_pnl_interval):
                    day_start_ms = int(datetime.strptime(d, "%Y-%m-%d").replace(tzinfo=CST_TZ).timestamp() * 1000)
                    try:
                        first_marks = json.loads(first["grid_marks_json"] or "{}")
                    except Exception:
                        first_marks = {}
                    mtm_pre, ok_pre = _mtm_pnl_interval(day_start_ms, int(first["ts_ms"]), first_marks)
                    if ok_pre:
                        pre_delta = mtm_pre
                        used_mtm = True
                if not used_mtm and d in grid_venue_bounds:
                    first_ts = int(first["ts_ms"])
                    first_v = grid_venue_bounds[d]["first"]
                    series = grid_venue_bounds[d].get("series") or {}
                    for v, start_eq in first_v.items():
                        pairs = series.get(v) or []
                        pre_eq = start_eq
                        for pts, peq in pairs:
                            if pts <= first_ts:
                                pre_eq = peq
                            else:
                                break
                        pre_delta += pre_eq - start_eq
                post_delta = end_net - start_net
                out[d]["pnl"] = pre_delta + post_delta
                out[d]["realized"] = end_real - start_real
                out[d]["unreal_delta"] = end_unreal - start_unreal
            prev_net = end_net
            prev_real = end_real
            prev_unreal = end_unreal

        return dict(out), grid_venue_bounds

    def rebuild_daily_ledger(self) -> int:
        """Re-compute and materialize `daily_ledger` for all dates across all 4 categories."""
        arb_daily, arb_v_bounds = self._collect_arb_history()
        vol_daily = self._collect_vol_history()
        grid_daily, grid_v_bounds = self._collect_grid_history()
        deps_map, adjs_map = self._cash_flows_by_date()

        # Also read our own deduplicated portfolio snapshots (6 pools)
        with self._lock:
            snap_rows = self.conn.execute(
                "SELECT date_cst, ts_ms, portfolio_equity_usd, venues_json FROM snapshots ORDER BY ts_ms ASC"
            ).fetchall()
        snap_by_day: dict[str, list[tuple[int, dict[str, float]]]] = defaultdict(list)
        for r in snap_rows:
            try:
                vmap = json.loads(r["venues_json"])
            except Exception:
                vmap = {}
            if vmap:
                snap_by_day[r["date_cst"]].append((int(r["ts_ms"]), vmap))

        all_dates = sorted(
            set(arb_daily.keys())
            | set(vol_daily.keys())
            | set(grid_daily.keys())
            | set(snap_by_day.keys())
            | {d for (d, _) in deps_map.keys()}
            | {d for (d, _) in adjs_map.keys()}
        )

        # Build deduplicated portfolio daily equity & PnL chained continuously across days
        portfolio_prev_venues: dict[str, float] = {}
        first_snap_date = min(snap_by_day.keys()) if snap_by_day else None
        ts_now = now_ms()
        rows_to_upsert: list[tuple] = []

        for d in all_dates:
            # --- 1. ARB ---
            a = arb_daily.get(d)
            a_dep = deps_map.get((d, "arb"), 0.0)
            a_adj = adjs_map.get((d, "arb"), 0.0)
            if a or abs(a_dep) > 1e-9 or abs(a_adj) > 1e-9:
                open_eq = a["open_eq"] if a else 0.0
                close_eq = a["close_eq"] if a else 0.0
                pnl = (a["pnl"] if a else 0.0) - a_dep + a_adj
                cap = open_eq + max(0.0, a_dep)
                roi = (pnl / cap * 100.0) if cap > 10.0 else 0.0
                rows_to_upsert.append((
                    d, "arb", open_eq, close_eq, a_dep, a_adj, pnl, pnl, 0.0,
                    a["fees"] if a else 0.0,
                    a["funding"] if a else 0.0,
                    a["volume"] if a else 0.0,
                    a["trades"] if a else 0,
                    roi,
                    json.dumps(a["venues_close"] if a else {}, sort_keys=True),
                    "auto",
                    ts_now,
                ))

            # --- 2. VOL ---
            v = vol_daily.get(d)
            v_dep = deps_map.get((d, "vol"), 0.0)
            v_adj = adjs_map.get((d, "vol"), 0.0)
            if v or abs(v_dep) > 1e-9 or abs(v_adj) > 1e-9:
                pnl = (v["pnl"] if v else 0.0) + v_adj
                open_oi = v["open_oi"] if v else 0.0
                vol_usd = v["volume"] if v else 0.0
                # For vol, ROI is expressed as wear/return bps on volume or % on allocated capital (~$400)
                roi = (pnl / vol_usd * 100.0) if vol_usd > 1.0 else 0.0
                rows_to_upsert.append((
                    d, "vol", open_oi, open_oi, v_dep, v_adj, pnl,
                    v["realized"] if v else 0.0,
                    0.0,
                    v["fees"] if v else 0.0,
                    v["funding"] if v else 0.0,
                    vol_usd,
                    v["trades"] if v else 0,
                    roi,
                    "{}",
                    "auto",
                    ts_now,
                ))

            # --- 3. GRID ---
            g = grid_daily.get(d)
            g_dep = deps_map.get((d, "grid"), 0.0)
            g_adj = adjs_map.get((d, "grid"), 0.0)
            if g or abs(g_dep) > 1e-9 or abs(g_adj) > 1e-9:
                open_eq = g["open_eq"] if g else 0.0
                close_eq = g["close_eq"] if g else 0.0
                pnl = (g["pnl"] if g else 0.0) - g_dep + g_adj
                cap = open_eq + max(0.0, g_dep)
                roi = (pnl / cap * 100.0) if cap > 10.0 else 0.0
                rows_to_upsert.append((
                    d, "grid", open_eq, close_eq, g_dep, g_adj, pnl,
                    g["realized"] if g else 0.0,
                    g["unreal_delta"] if g else 0.0,
                    g["fees"] if g else 0.0,
                    g["funding"] if g else 0.0,
                    g["volume"] if g else 0.0,
                    g["trades"] if g else 0,
                    roi,
                    json.dumps(g["venues_close"] if g else {}, sort_keys=True),
                    "auto",
                    ts_now,
                ))

            # --- 4. PORTFOLIO (6-Pool Deduplicated Overall Account) ---
            p_first: dict[str, float] = {}
            p_last: dict[str, float] = {}

            if d in snap_by_day and first_snap_date and d > first_snap_date:
                # Post-bootstrap days: rely purely on authoritative raw 6-pool snapshots
                # (avoids isolated arb venue equity leaking into raw portfolio equity)
                for _ts, vmap in snap_by_day[d]:
                    for vk, val in vmap.items():
                        if vk not in p_first:
                            p_first[vk] = portfolio_prev_venues.get(vk, val)
                        p_last[vk] = val
            else:
                # Historical days (pre-ledger) and bootstrap day: seed from arb & grid bounds
                if d in arb_v_bounds:
                    for vk, val in arb_v_bounds[d]["first"].items():
                        p_first[vk] = portfolio_prev_venues.get(vk, val)
                    for vk, val in arb_v_bounds[d]["last"].items():
                        p_last[vk] = val
                if d in grid_v_bounds:
                    for vk, val in grid_v_bounds[d]["first"].items():
                        if vk not in p_first:
                            p_first[vk] = portfolio_prev_venues.get(vk, val)
                    for vk, val in grid_v_bounds[d]["last"].items():
                        p_last[vk] = val

                # Overlay our own authoritative 6-pool live snapshots (takes priority for close!)
                if d in snap_by_day:
                    for _ts, vmap in snap_by_day[d]:
                        for vk, val in vmap.items():
                            if vk not in p_first:
                                p_first[vk] = portfolio_prev_venues.get(vk, val)
                            p_last[vk] = val

            p_dep = deps_map.get((d, "portfolio"), 0.0)
            p_adj = adjs_map.get((d, "portfolio"), 0.0)
            if p_last:
                # Per-venue delta guarantees mid-day pool onboarding never creates a fake PnL jump!
                raw_delta = sum(p_last[k] - p_first[k] for k in p_last if k in p_first)
                open_eq = sum(p_first[k] for k in p_last if k in p_first)
                close_eq = sum(p_last.values())
                pnl = raw_delta - p_dep + p_adj
                cap = open_eq + max(0.0, p_dep)
                roi = (pnl / cap * 100.0) if cap > 10.0 else 0.0
                portfolio_prev_venues.update(p_last)

                tot_fees = (a["fees"] if a else 0.0) + (v["fees"] if v else 0.0) + (g["fees"] if g else 0.0)
                tot_fund = (a["funding"] if a else 0.0) + (v["funding"] if v else 0.0) + (g["funding"] if g else 0.0)
                tot_vol = (a["volume"] if a else 0.0) + (v["volume"] if v else 0.0) + (g["volume"] if g else 0.0)
                tot_trades = (a["trades"] if a else 0) + (v["trades"] if v else 0) + (g["trades"] if g else 0)
                rows_to_upsert.append((
                    d, "portfolio", open_eq, close_eq, p_dep, p_adj, pnl, pnl, 0.0,
                    tot_fees, tot_fund, tot_vol, tot_trades, roi,
                    json.dumps(p_last, sort_keys=True),
                    "auto",
                    ts_now,
                ))

        with self._lock:
            self.conn.executemany(
                """
                INSERT INTO daily_ledger (
                    date_cst, category, open_equity_usd, close_equity_usd, net_deposit_usd,
                    adjustment_usd, pnl_usd, realized_pnl_usd, unrealized_pnl_delta_usd,
                    fees_usd, funding_usd, volume_usd, trades_count, roi_pct,
                    venues_close_json, source, updated_ts_ms
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(date_cst, category) DO UPDATE SET
                    open_equity_usd = excluded.open_equity_usd,
                    close_equity_usd = excluded.close_equity_usd,
                    net_deposit_usd = excluded.net_deposit_usd,
                    adjustment_usd = excluded.adjustment_usd,
                    pnl_usd = excluded.pnl_usd,
                    realized_pnl_usd = excluded.realized_pnl_usd,
                    unrealized_pnl_delta_usd = excluded.unrealized_pnl_delta_usd,
                    fees_usd = excluded.fees_usd,
                    funding_usd = excluded.funding_usd,
                    volume_usd = excluded.volume_usd,
                    trades_count = excluded.trades_count,
                    roi_pct = excluded.roi_pct,
                    venues_close_json = excluded.venues_close_json,
                    updated_ts_ms = excluded.updated_ts_ms
                """,
                rows_to_upsert,
            )
            valid_keys = {(r[0], r[1]) for r in rows_to_upsert}
            existing_auto = self.conn.execute(
                "SELECT date_cst, category FROM daily_ledger WHERE source = 'auto'"
            ).fetchall()
            stale = [(r["date_cst"], r["category"]) for r in existing_auto if (r["date_cst"], r["category"]) not in valid_keys]
            if stale:
                self.conn.executemany(
                    "DELETE FROM daily_ledger WHERE date_cst = ? AND category = ? AND source = 'auto'",
                    stale,
                )
            self.conn.commit()
        return len(all_dates)

    # ==================== Query APIs (Daily / Monthly / Yearly / Summary) ====================

    def _load_daily_rows(
        self, start_date: str | None = None, end_date: str | None = None
    ) -> list[dict[str, Any]]:
        sql = "SELECT * FROM daily_ledger WHERE 1=1"
        params: list[Any] = []
        if start_date:
            sql += " AND date_cst >= ?"
            params.append(start_date)
        if end_date:
            sql += " AND date_cst <= ?"
            params.append(end_date)
        sql += " ORDER BY date_cst ASC, category ASC"
        with self._lock:
            rows = self.conn.execute(sql, params).fetchall()
        return [dict(r) for r in rows]

    def query_periods(
        self,
        granularity: str = "day",
        start_date: str | None = None,
        end_date: str | None = None,
    ) -> dict[str, Any]:
        """Aggregate `daily_ledger` by `day` (YYYY-MM-DD), `month` (YYYY-MM), or `year` (YYYY).

        Returns per-period rows containing side-by-side metrics for `portfolio`, `arb`, `vol`, `grid`,
        plus cumulative PnL curves and summary KPIs (win days, best/worst period, max drawdown).
        """
        if granularity not in ("day", "month", "year"):
            granularity = "day"
        slice_len = 10 if granularity == "day" else (7 if granularity == "month" else 4)

        rows = self._load_daily_rows(start_date, end_date)
        buckets: dict[str, dict[str, dict[str, Any]]] = defaultdict(dict)
        period_days: dict[str, set[str]] = defaultdict(set)

        for r in rows:
            d = r["date_cst"]
            p = d[:slice_len]
            cat = r["category"]
            period_days[p].add(d)
            b = buckets[p].get(cat)
            if b is None:
                b = {
                    "open_equity_usd": float(r["open_equity_usd"]),
                    "close_equity_usd": float(r["close_equity_usd"]),
                    "net_deposit_usd": 0.0,
                    "adjustment_usd": 0.0,
                    "pnl_usd": 0.0,
                    "realized_pnl_usd": 0.0,
                    "unrealized_pnl_delta_usd": 0.0,
                    "fees_usd": 0.0,
                    "funding_usd": 0.0,
                    "volume_usd": 0.0,
                    "trades_count": 0,
                    "win_days": 0,
                    "loss_days": 0,
                    "active_days": 0,
                }
                buckets[p][cat] = b
            # If open_equity was 0 on earlier day of period, take first non-zero open
            if b["open_equity_usd"] <= 1e-6 and float(r["open_equity_usd"]) > 1e-6:
                b["open_equity_usd"] = float(r["open_equity_usd"])
            if float(r["close_equity_usd"]) > 1e-6:
                b["close_equity_usd"] = float(r["close_equity_usd"])
            b["net_deposit_usd"] += float(r["net_deposit_usd"])
            b["adjustment_usd"] += float(r["adjustment_usd"])
            b["pnl_usd"] += float(r["pnl_usd"])
            b["realized_pnl_usd"] += float(r["realized_pnl_usd"])
            b["unrealized_pnl_delta_usd"] += float(r["unrealized_pnl_delta_usd"])
            b["fees_usd"] += float(r["fees_usd"])
            b["funding_usd"] += float(r["funding_usd"])
            b["volume_usd"] += float(r["volume_usd"])
            b["trades_count"] += int(r["trades_count"])
            b["active_days"] += 1
            if float(r["pnl_usd"]) > 1e-6:
                b["win_days"] += 1
            elif float(r["pnl_usd"]) < -1e-6:
                b["loss_days"] += 1

        periods_out: list[dict[str, Any]] = []
        cum_pnl = {c: 0.0 for c in CATEGORIES}
        peak_cum = {c: 0.0 for c in CATEGORIES}
        max_dd = {c: 0.0 for c in CATEGORIES}
        totals = {
            c: {
                "pnl_usd": 0.0,
                "fees_usd": 0.0,
                "funding_usd": 0.0,
                "volume_usd": 0.0,
                "trades_count": 0,
                "net_deposit_usd": 0.0,
                "adjustment_usd": 0.0,
                "win_days": 0,
                "loss_days": 0,
                "active_days": 0,
                "open_equity_usd": 0.0,
                "close_equity_usd": 0.0,
            }
            for c in CATEGORIES
        }

        for p in sorted(buckets.keys()):
            cats_data: dict[str, Any] = {}
            for c in CATEGORIES:
                b = buckets[p].get(c)
                if b:
                    cap = b["open_equity_usd"] + max(0.0, b["net_deposit_usd"])
                    if c == "vol":
                        roi = (b["pnl_usd"] / b["volume_usd"] * 100.0) if b["volume_usd"] > 1.0 else 0.0
                    else:
                        roi = (b["pnl_usd"] / cap * 100.0) if cap > 10.0 else 0.0
                    b["roi_pct"] = round(roi, 4)
                    cum_pnl[c] += b["pnl_usd"]
                    if cum_pnl[c] > peak_cum[c]:
                        peak_cum[c] = cum_pnl[c]
                    dd = peak_cum[c] - cum_pnl[c]
                    if dd > max_dd[c]:
                        max_dd[c] = dd

                    t = totals[c]
                    if t["open_equity_usd"] <= 1e-6 and b["open_equity_usd"] > 1e-6:
                        t["open_equity_usd"] = b["open_equity_usd"]
                    if b["close_equity_usd"] > 1e-6:
                        t["close_equity_usd"] = b["close_equity_usd"]
                    t["pnl_usd"] += b["pnl_usd"]
                    t["fees_usd"] += b["fees_usd"]
                    t["funding_usd"] += b["funding_usd"]
                    t["volume_usd"] += b["volume_usd"]
                    t["trades_count"] += b["trades_count"]
                    t["net_deposit_usd"] += b["net_deposit_usd"]
                    t["adjustment_usd"] += b["adjustment_usd"]
                    t["win_days"] += b["win_days"]
                    t["loss_days"] += b["loss_days"]
                    t["active_days"] += b["active_days"]

                    cats_data[c] = {
                        k: (round(v, 4) if isinstance(v, float) else v)
                        for k, v in b.items()
                    }
                    cats_data[c]["cum_pnl_usd"] = round(cum_pnl[c], 4)
                else:
                    cats_data[c] = {
                        "open_equity_usd": 0.0,
                        "close_equity_usd": 0.0,
                        "net_deposit_usd": 0.0,
                        "adjustment_usd": 0.0,
                        "pnl_usd": 0.0,
                        "fees_usd": 0.0,
                        "funding_usd": 0.0,
                        "volume_usd": 0.0,
                        "trades_count": 0,
                        "roi_pct": 0.0,
                        "cum_pnl_usd": round(cum_pnl[c], 4),
                        "win_days": 0,
                        "loss_days": 0,
                        "active_days": 0,
                    }

            # Reconciliation gap: portfolio PnL minus sum(arb + vol + grid)
            strat_sum = (
                cats_data["arb"]["pnl_usd"]
                + cats_data["vol"]["pnl_usd"]
                + cats_data["grid"]["pnl_usd"]
            )
            reconcile_gap = cats_data["portfolio"]["pnl_usd"] - strat_sum
            periods_out.append(
                {
                    "period": p,
                    "days_count": len(period_days[p]),
                    "categories": cats_data,
                    "strategy_sum_pnl_usd": round(strat_sum, 4),
                    "reconcile_gap_usd": round(reconcile_gap, 4),
                }
            )

        totals_out: dict[str, Any] = {}
        for c, t in totals.items():
            cap = t["open_equity_usd"] + max(0.0, t["net_deposit_usd"])
            if c == "vol":
                roi = (t["pnl_usd"] / t["volume_usd"] * 100.0) if t["volume_usd"] > 1.0 else 0.0
            else:
                roi = (t["pnl_usd"] / cap * 100.0) if cap > 10.0 else 0.0
            totals_out[c] = {
                **{k: (round(v, 4) if isinstance(v, float) else v) for k, v in t.items()},
                "roi_pct": round(roi, 4),
                "max_drawdown_usd": round(max_dd[c], 4),
                "win_rate_pct": round(
                    (t["win_days"] / t["active_days"] * 100.0) if t["active_days"] > 0 else 0.0,
                    1,
                ),
            }

        return {
            "granularity": granularity,
            "start_date": start_date,
            "end_date": end_date,
            "periods": periods_out,
            "totals": totals_out,
        }

    def get_summary(self) -> dict[str, Any]:
        """Full overview KPIs: Today, This Month, This Year, All-Time + latest 6-pool balances."""
        today = today_cst()
        this_month = today[:7]
        this_year = today[:4]

        day_res = self.query_periods("day", start_date=today, end_date=today)
        month_res = self.query_periods("month", start_date=f"{this_month}-01", end_date=today)
        year_res = self.query_periods("year", start_date=f"{this_year}-01-01", end_date=today)
        all_res = self.query_periods("day")

        def _pick_totals(res: dict[str, Any]) -> dict[str, Any]:
            return res["totals"]

        # Latest venues snapshot
        latest_venues: dict[str, float] = {}
        latest_ts = 0
        latest_portfolio_eq = 0.0
        with self._lock:
            row = self.conn.execute(
                "SELECT ts_ms, portfolio_equity_usd, venues_json FROM snapshots ORDER BY ts_ms DESC LIMIT 1"
            ).fetchone()
            if row:
                latest_ts = int(row["ts_ms"])
                latest_portfolio_eq = float(row["portfolio_equity_usd"])
                try:
                    latest_venues = json.loads(row["venues_json"])
                except Exception:
                    latest_venues = {}
            else:
                drow = self.conn.execute(
                    "SELECT close_equity_usd, venues_close_json, updated_ts_ms FROM daily_ledger WHERE category='portfolio' ORDER BY date_cst DESC LIMIT 1"
                ).fetchone()
                if drow:
                    latest_ts = int(drow["updated_ts_ms"])
                    latest_portfolio_eq = float(drow["close_equity_usd"])
                    try:
                        latest_venues = json.loads(drow["venues_close_json"])
                    except Exception:
                        latest_venues = {}

        venues_list = [
            {
                "venue": k,
                "label": VENUE_LABELS.get(k, k),
                "equity_usd": round(v, 4),
                "share_pct": round((v / latest_portfolio_eq * 100.0) if latest_portfolio_eq > 0 else 0.0, 2),
            }
            for k, v in sorted(latest_venues.items(), key=lambda kv: -kv[1])
        ]

        return {
            "server_ts_ms": now_ms(),
            "today_cst": today,
            "this_month": this_month,
            "this_year": this_year,
            "latest_snapshot_ts_ms": latest_ts,
            "portfolio_equity_usd": round(latest_portfolio_eq, 4),
            "venues": venues_list,
            "today": _pick_totals(day_res),
            "month": _pick_totals(month_res),
            "year": _pick_totals(year_res),
            "all_time": _pick_totals(all_res),
            "cash_flows_count": len(self.list_cash_flows(limit=500)),
        }

    def export_csv(
        self, granularity: str = "day", start_date: str | None = None, end_date: str | None = None
    ) -> str:
        data = self.query_periods(granularity, start_date, end_date)
        buf = io.StringIO()
        w = csv.writer(buf)
        w.writerow([
            "period",
            "days",
            "portfolio_pnl_usd",
            "portfolio_roi_pct",
            "portfolio_close_equity_usd",
            "arb_pnl_usd",
            "arb_roi_pct",
            "vol_pnl_usd",
            "vol_volume_usd",
            "grid_pnl_usd",
            "grid_roi_pct",
            "strategy_sum_pnl_usd",
            "reconcile_gap_usd",
            "net_deposit_usd",
            "total_fees_usd",
            "total_funding_usd",
            "total_volume_usd",
        ])
        for row in data["periods"]:
            cats = row["categories"]
            p = cats["portfolio"]
            a = cats["arb"]
            v = cats["vol"]
            g = cats["grid"]
            w.writerow([
                row["period"],
                row["days_count"],
                p["pnl_usd"],
                p["roi_pct"],
                p["close_equity_usd"],
                a["pnl_usd"],
                a["roi_pct"],
                v["pnl_usd"],
                v["volume_usd"],
                g["pnl_usd"],
                g["roi_pct"],
                row["strategy_sum_pnl_usd"],
                row["reconcile_gap_usd"],
                p["net_deposit_usd"],
                p["fees_usd"],
                p["funding_usd"],
                p["volume_usd"],
            ])
        return buf.getvalue()
