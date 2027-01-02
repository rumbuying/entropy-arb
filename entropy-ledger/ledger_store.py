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
import re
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
MM_LOGS_DIR = ENTROPY_ROOT / "perp-arb-rs" / "logs" / "mm-live"
VOL_DB_PATH = ENTROPY_ROOT / "perp-vol-rs" / "data" / "perp-vol.sqlite3"
VOL_LEDGER_JSON = ENTROPY_ROOT / "perp-vol-rs" / "data" / "venue-ledger.json"
GRID_DB_PATH = ENTROPY_ROOT / "perp-grid-rs" / "data" / "perp-grid.sqlite3"

ARB_API_URL = "http://127.0.0.1:9101/api/state"
MM_API_URL = "http://127.0.0.1:9104/api/state?instance=live"
VOL_API_URL = "http://127.0.0.1:8795/api/status"
GRID_STATUS_URL = "http://127.0.0.1:8789/api/status"
GRID_LIST_URL = "http://127.0.0.1:8789/api/grids"
MEV_STATE_URL = "http://127.0.0.1:9103/api/state"

CATEGORIES = ("portfolio", "arb", "mm", "vol", "grid", "mev")
CATEGORY_LABELS = {
    "portfolio": "整体账户",
    "arb": "套利 (Arb)",
    "mm": "做市 (MM)",
    "vol": "刷量 (Vol)",
    "grid": "网格 (Grid)",
    "mev": "清算 (MEV)",
}

# Deduplicated real capital pools (perp exchange pools + MM isolated slot + on-chain MEV liquidation pools)
VENUE_LABELS = {
    "arcus": "Arcus (套利+刷量)",
    "bulk": "Bulk-Grid (网格独立)",
    "bulk-arb": "Bulk-Arb (套利+刷量)",
    "hl-arb": "Hyperliquid (套利统一)",
    "hl-mm": "Hyperliquid (做市槽位2)",
    "lighter-main": "Lighter-Main (套利+刷量)",
    "lighter-rh": "Lighter-RH (套利+刷量)",
    "hl-grid": "Hyperliquid (网格独立)",
    "popdex": "PopDEX (套利+刷量)",
    "backpack": "Backpack (套利独立)",
    "ondo": "Ondo (套利独立)",
    "mev-hyperevm": "HyperEVM 清算 (钱包+合约)",
    "mev-base": "Base 清算 (钱包+合约)",
    "mev-arbitrum": "Arbitrum 清算 (钱包+合约)",
}

MEV_CHAINS: tuple[tuple[str, str], ...] = (
    ("hyperevm", "mev-hyperevm"),
    ("base", "mev-base"),
    ("arbitrum", "mev-arbitrum"),
)

# Exact epoch-us boundary when perp-arb-rs switched VenueId::Bulk from shared Grid Bulk wallet to dedicated Bulk-Arb wallet
BULK_ARB_SPLIT_TS_US = 1797780711012399

ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
CARRY_CLOSE_LOG_RE = re.compile(
    r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+.*?\[CARRY-CLOSE-OK\]\s+([A-Z0-9]+)\b.*?rt_basis_net=([+-]?\d+(?:\.\d+)?)bp\s*\|\s*est_funding=\$([+-]?\d+(?:\.\d+)?)"
)
ARB_CLOSE_REASON_CN = {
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


def _resolve_first_day_open(
    first_val: float,
    first_ts_ms: int | None,
    series: list[tuple[int, float]],
    day_flows: list[tuple[int, float]],
    day_start_ms: int,
    day_end_ms: int,
) -> float:
    """Compute a newly-onboarded venue's opening equity before day cash flows.

    Shared by sub-ledgers (`mm`, `mev`) and `portfolio` so an initial deposit already
    reflected in the venue's first snapshot is never subtracted twice, while an intraday
    top-up onto a pre-existing balance preserves the pre-existing opening equity.
    """
    if not day_flows:
        return first_val
    sorted_s = sorted(series, key=lambda x: x[0]) if series else []
    step_deltas = [
        sorted_s[i][1] - sorted_s[i - 1][1] for i in range(1, len(sorted_s))
    ]
    net_intraday = (sorted_s[-1][1] - sorted_s[0][1]) if len(sorted_s) >= 2 else 0.0

    def _has_matching_intraday_step(amt: float) -> bool:
        mag = abs(amt)
        tol = max(20.0, mag * 0.25)
        if amt > 0.0:
            if any(d > 0.0 and abs(d - amt) <= tol for d in step_deltas):
                return True
            if len(sorted_s) >= 2 and net_intraday >= amt * 0.70:
                return True
        else:
            if any(d < 0.0 and abs(d - amt) <= tol for d in step_deltas):
                return True
            if len(sorted_s) >= 2 and net_intraday <= amt * 0.70:
                return True
        return False

    pre_dep = 0.0
    for ft, amt in sorted(day_flows, key=lambda x: x[0]):
        if abs(amt) <= 1e-6:
            continue
        if first_ts_ms is not None and ft <= first_ts_ms:
            # Chronologically before or at the first snapshot -> already reflected in first_val.
            pre_dep += amt
        elif amt > 0.0:
            if first_ts_ms is None or ft < day_start_ms or ft >= day_end_ms:
                # Historical backfill (flow logged on another calendar day): only treat as baked into
                # first_val when no intraday jump matches +amt and first_val already covers it.
                if not _has_matching_intraday_step(amt) and first_val >= (pre_dep + amt) * 0.85:
                    pre_dep += amt
            else:
                # Same-day flow logged after first_ts_ms: normally an intraday top-up on existing funds.
                # Only treat as a late-recorded initial funding when no intraday jump matches +amt
                # AND first_val closely equals the cumulative pre-snapshot funding.
                if (
                    not _has_matching_intraday_step(amt)
                    and abs(first_val - (pre_dep + amt)) <= max(20.0, abs(pre_dep + amt) * 0.15)
                ):
                    pre_dep += amt
        else:
            # Historical backfill withdrawal outside this CST day: if no intraday drop matches `amt`,
            # treat the withdrawal as having occurred prior to first_val.
            if first_ts_ms is None or ft < day_start_ms or ft >= day_end_ms:
                if not _has_matching_intraday_step(amt):
                    pre_dep += amt

    if pre_dep > 1e-6:
        residual = first_val - pre_dep
        if residual <= max(20.0, pre_dep * 0.15):
            return 0.0
        return residual
    if pre_dep < -1e-6:
        # Net withdrawal occurred before the first snapshot: back-calculate true opening equity
        # before the withdrawal so (close - open) - net_dep reflects trading PnL only.
        return first_val - pre_dep
    return first_val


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
        if k in ("entropy-io", "hl-main", "hl-xyz", "hl-arb"):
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
        mm_logs_dir: Path | None = None,
    ):
        self.db_path = Path(db_path)
        self.arb_logs_dir = Path(arb_logs_dir)
        self.mm_logs_dir = Path(mm_logs_dir) if mm_logs_dir is not None else (self.arb_logs_dir / "mm-live")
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
            for alter_sql in (
                "ALTER TABLE snapshots ADD COLUMN grid_marks_json TEXT NOT NULL DEFAULT '{}'",
                "ALTER TABLE snapshots ADD COLUMN mev_equity_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mev_claimable_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mev_cum_profit_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mev_cum_volume_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mev_cum_trades INTEGER",
                "ALTER TABLE snapshots ADD COLUMN mev_wallet_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mev_detail_json TEXT NOT NULL DEFAULT '{}'",
                "ALTER TABLE snapshots ADD COLUMN mm_equity_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mm_net_pnl_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mm_realized_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mm_unrealized_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mm_fees_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mm_volume_usd REAL",
                "ALTER TABLE snapshots ADD COLUMN mm_fills INTEGER",
            ):
                try:
                    self.conn.execute(alter_sql)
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

    def _cash_flows_by_date(
        self,
    ) -> tuple[
        dict[tuple[str, str], float],
        dict[tuple[str, str], float],
        dict[tuple[str, str], float],
        dict[tuple[str, str], list[tuple[int, float]]],
    ]:
        """Return (net_deposits[(date, cat)], adjustments[(date, cat)], venue_deposits[(date, venue)], venue_flow_events[(date, venue)]).
        Any category deposit/withdrawal also rolls up into `portfolio` unless category == `portfolio`.
        Any category adjustment also rolls up into `portfolio` unless category == `portfolio`.
        """
        deps: dict[tuple[str, str], float] = defaultdict(float)
        adjs: dict[tuple[str, str], float] = defaultdict(float)
        venue_deps: dict[tuple[str, str], float] = defaultdict(float)
        venue_events: dict[tuple[str, str], list[tuple[int, float]]] = defaultdict(list)
        with self._lock:
            rows = self.conn.execute(
                "SELECT ts_ms, date_cst, flow_type, category, venue, amount_usd FROM cash_flows ORDER BY ts_ms ASC, id ASC"
            ).fetchall()
        # Dedicated single-category venues: if a user logs a deposit/withdrawal under default
        # `category='portfolio'`, auto-attribute it to its owning strategy category too so
        # category PnL (e.g. `arb` on Backpack/Ondo) never shows a fake capital-addition spike.
        dedicated_cat = {
            "backpack": "arb",
            "ondo": "arb",
            "hl-arb": "arb",
            "hl-mm": "mm",
            "hl-grid": "grid",
            "bulk": "grid",
            "mev-hyperevm": "mev",
            "mev-base": "mev",
            "mev-arbitrum": "mev",
        }
        for r in rows:
            ts_m = int(r["ts_ms"] or 0)
            d = r["date_cst"]
            ft = r["flow_type"]
            cat = r["category"]
            vslug = str(r["venue"] or "").strip().lower()
            amt = float(r["amount_usd"])
            # Single-venue MM category: map blank/'other' venue to canonical `hl-mm`
            eff_vslug = "hl-mm" if (cat == "mm" and vslug in ("", "other")) else vslug
            if ft == "deposit":
                deps[(d, cat)] += amt
                if cat != "portfolio":
                    deps[(d, "portfolio")] += amt
                elif eff_vslug in dedicated_cat:
                    deps[(d, dedicated_cat[eff_vslug])] += amt
                if eff_vslug:
                    venue_deps[(d, eff_vslug)] += amt
                    venue_events[(d, eff_vslug)].append((ts_m, amt))
            elif ft == "withdrawal":
                deps[(d, cat)] -= amt
                if cat != "portfolio":
                    deps[(d, "portfolio")] -= amt
                elif eff_vslug in dedicated_cat:
                    deps[(d, dedicated_cat[eff_vslug])] -= amt
                if eff_vslug:
                    venue_deps[(d, eff_vslug)] -= amt
                    venue_events[(d, eff_vslug)].append((ts_m, -amt))
            elif ft == "adjustment":
                adjs[(d, cat)] += amt
                if cat != "portfolio":
                    adjs[(d, "portfolio")] += amt
        return deps, adjs, venue_deps, venue_events

    # ==================== Live Sampling ====================

    def sample_live(self) -> dict[str, Any] | None:
        """Poll live local engines (read-only) and persist a deduplicated 60s snapshot."""
        arb = _http_json(ARB_API_URL, timeout=2.5)
        mm = _http_json(MM_API_URL, timeout=2.5)
        vol = _http_json(VOL_API_URL, timeout=2.5)
        grid_st = _http_json(GRID_STATUS_URL, timeout=2.5)
        grid_ls = _http_json(GRID_LIST_URL, timeout=2.5)
        mev_he = _http_json(f"{MEV_STATE_URL}?chain=hyperevm", timeout=2.5)
        mev_bs = _http_json(f"{MEV_STATE_URL}?chain=base", timeout=2.5)
        mev_arb = _http_json(f"{MEV_STATE_URL}?chain=arbitrum", timeout=2.5)
        if not any([arb, mm, vol, grid_st, mev_he, mev_bs, mev_arb]):
            return None

        ts = now_ms()
        d_str = ts_ms_to_cst_date(ts)

        # Deduplicated 8 real venue balances
        venues: dict[str, float] = {}

        # 1. From vol-bot (has real raw equity for arcus, bulk-arb, lighter-main, lighter-rh, popdex)
        vol_venues_map = {}
        if vol:
            for v in vol.get("venues") or []:
                vol_venues_map[v.get("venue")] = v
            if (vol_venues_map.get("arcus") or {}).get("equity_usd", 0) > 0:
                venues["arcus"] = float(vol_venues_map["arcus"]["equity_usd"])
            if (vol_venues_map.get("bulk") or {}).get("equity_usd", 0) > 0:
                venues["bulk-arb"] = float(vol_venues_map["bulk"]["equity_usd"])
            if (vol_venues_map.get("lighter") or {}).get("equity_usd", 0) > 0:
                venues["lighter-main"] = float(vol_venues_map["lighter"]["equity_usd"])
            if (vol_venues_map.get("lighter_rh") or {}).get("equity_usd", 0) > 0:
                venues["lighter-rh"] = float(vol_venues_map["lighter_rh"]["equity_usd"])
            if (vol_venues_map.get("popdex") or {}).get("equity_usd", 0) > 0:
                venues["popdex"] = float(vol_venues_map["popdex"]["equity_usd"])

        # 2. From grid-bot (independent Grid Bulk wallet -> `bulk` + independent `hl-grid`)
        if grid_st:
            for v in grid_st.get("venues") or []:
                acc = v.get("account") or {}
                eq = float(acc.get("equity_usd") or 0.0)
                if v.get("venue") == "hyperliquid" and eq > 0:
                    venues["hl-grid"] = eq
                elif v.get("venue") == "bulk" and eq > 0:
                    venues["bulk"] = eq

        # 3. From arb-bot (has hl-arb / entropy-io + fallback for shared venues including raw bulk-arb)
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
            if "bulk-arb" not in venues:
                for pb in ((arb.get("carry") or {}).get("pool_balances") or []):
                    if pb.get("venue") == "bulk" and float(pb.get("equity_usd") or 0.0) > 0:
                        venues["bulk-arb"] = float(pb["equity_usd"])
                        break
            for src_k, dst_k in (
                ("arcus", "arcus"),
                ("lighter-main", "lighter-main"),
                ("lighter-rh", "lighter-rh"),
                ("popdex", "popdex"),
                ("backpack", "backpack"),
                ("ondo", "ondo"),
            ):
                if dst_k not in venues:
                    val = float((arb_v.get(src_k) or {}).get("current") or 0.0)
                    if val > 0:
                        venues[dst_k] = val

        # 3b. From hl-mm-live (isolated Hyperliquid Slot 2 Pure-Maker MM wallet)
        mm_equity_usd: float | None = None
        mm_net_pnl_usd: float | None = None
        mm_realized_usd: float | None = None
        mm_unrealized_usd: float | None = None
        mm_fees_usd: float | None = None
        mm_volume_usd: float | None = None
        mm_fills: int | None = None
        if isinstance(mm, dict):
            mm_st = mm.get("state") or {}
            if mm_st.get("mode") == "live":
                mm_eq = float(mm_st.get("equity_usd") or mm_st.get("capital_usd") or 0.0)
                if mm_eq > 0.0:
                    venues["hl-mm"] = mm_eq
                    mm_equity_usd = mm_eq
                    mm_net_pnl_usd = float(mm_st.get("total_net_pnl_usd") or 0.0)
                    mm_realized_usd = float(mm_st.get("total_realized_pnl_usd") or 0.0)
                    mm_unrealized_usd = float(mm_st.get("total_unrealized_pnl_usd") or 0.0)
                    mm_fees_usd = float(mm_st.get("total_fees_usd") or 0.0)
                    mm_volume_usd = float(mm_st.get("total_volume_usd") or 0.0)
                    mm_fills = int(mm_st.get("total_fills") or 0)

        # 4. From hyperevm-mev-web (HyperEVM + Base + Arbitrum on-chain liquidation wallets + claimable profits)
        mev_equity_usd: float | None = None
        mev_claimable_usd: float | None = None
        mev_cum_profit_usd: float | None = None
        mev_cum_volume_usd: float | None = None
        mev_cum_trades: int | None = None
        mev_wallet_usd: float | None = None
        mev_detail: dict[str, Any] = {}
        mev_has_any = False
        mev_states = (
            ("hyperevm", "mev-hyperevm", mev_he),
            ("base", "mev-base", mev_bs),
            ("arbitrum", "mev-arbitrum", mev_arb),
        )
        mev_any_response = any(isinstance(st_obj, dict) for _, _, st_obj in mev_states)
        for ckey, vslug, st_obj in mev_states:
            if not isinstance(st_obj, dict):
                if mev_any_response:
                    mev_detail[ckey] = {
                        "venue": vslug,
                        "label": "HyperEVM" if ckey == "hyperevm" else ckey.capitalize(),
                        "native_symbol": "HYPE" if ckey == "hyperevm" else "ETH",
                        "rpc_ok": False,
                        "data_missing": True,
                        "error": "state_unreachable",
                    }
                continue
            oc = st_obj.get("onchain") or {}
            ch_meta = st_obj.get("chain") or {}
            if not oc.get("rpc_ok"):
                mev_detail[ckey] = {
                    "venue": vslug,
                    "label": str(ch_meta.get("label") or ckey.capitalize()),
                    "native_symbol": str(ch_meta.get("native_symbol") or ("HYPE" if ckey == "hyperevm" else "ETH")),
                    "rpc_ok": False,
                    "data_missing": True,
                    "live_armed": bool(st_obj.get("live_armed")),
                    "error": str(oc.get("error") or "rpc_unavailable"),
                }
                continue
            mev_has_any = True
            w_usd = float(oc.get("wallet_usd") or 0.0)
            c_usd = float(oc.get("total_claimable_usd") or 0.0)
            p_usd = float(oc.get("liquidations_profit_usd") or 0.0)
            liqs = oc.get("liquidations") or []
            vol_usd = sum(float(x.get("repaid_usd") or 0.0) for x in liqs)
            cnt = int(oc.get("liquidations_count") or 0)
            eq_c = w_usd + c_usd
            if eq_c > 0.0:
                venues[vslug] = eq_c
            sc = st_obj.get("scanner") or {}
            ls = sc.get("lending") or {}
            mev_detail[ckey] = {
                "venue": vslug,
                "label": str(ch_meta.get("label") or ckey),
                "native_symbol": str(ch_meta.get("native_symbol") or ""),
                "rpc_ok": True,
                "data_missing": False,
                "wallet_native": round(float(oc.get("wallet_native") or 0.0), 6),
                "wallet_usd": round(w_usd, 4),
                "claimable_usd": round(c_usd, 4),
                "equity_usd": round(eq_c, 4),
                "profit_usd": round(p_usd, 4),
                "volume_usd": round(vol_usd, 2),
                "trades": cnt,
                "live_armed": bool(st_obj.get("live_armed")),
                "hot_count": int(ls.get("hot_count") or 0),
                "watch_count": int(ls.get("watch_count") or 0),
            }
        if mev_has_any:
            ok_chains = [d for d in mev_detail.values() if d.get("rpc_ok", True) and not d.get("data_missing")]
            mev_wallet_usd = sum(float(d.get("wallet_usd") or 0.0) for d in ok_chains)
            mev_claimable_usd = sum(float(d.get("claimable_usd") or 0.0) for d in ok_chains)
            mev_equity_usd = sum(float(d.get("equity_usd") or 0.0) for d in ok_chains)
            mev_cum_profit_usd = sum(float(d.get("profit_usd") or 0.0) for d in ok_chains)
            mev_cum_volume_usd = sum(float(d.get("volume_usd") or 0.0) for d in ok_chains)
            mev_cum_trades = sum(int(d.get("trades") or 0) for d in ok_chains)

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
                    grid_unrealized_usd, grid_marks_json,
                    mev_equity_usd, mev_claimable_usd, mev_cum_profit_usd,
                    mev_cum_volume_usd, mev_cum_trades, mev_wallet_usd, mev_detail_json,
                    mm_equity_usd, mm_net_pnl_usd, mm_realized_usd, mm_unrealized_usd,
                    mm_fees_usd, mm_volume_usd, mm_fills
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
                    mev_equity_usd,
                    mev_claimable_usd,
                    mev_cum_profit_usd,
                    mev_cum_volume_usd,
                    mev_cum_trades,
                    mev_wallet_usd,
                    json.dumps(mev_detail, sort_keys=True),
                    mm_equity_usd,
                    mm_net_pnl_usd,
                    mm_realized_usd,
                    mm_unrealized_usd,
                    mm_fees_usd,
                    mm_volume_usd,
                    mm_fills,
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
            "mm_equity_usd": mm_equity_usd,
            "vol_cum_net_pnl_usd": vol_cum_pnl,
            "grid_net_pnl_usd": grid_net,
            "mev_equity_usd": mev_equity_usd,
            "mev_claimable_usd": mev_claimable_usd,
            "mev_detail": mev_detail,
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
                            if ts_us >= BULK_ARB_SPLIT_TS_US and "bulk" in iso_v:
                                iso_v["bulk-arb"] = iso_v.pop("bulk")
                            tot = sum(iso_v.values())
                            # Filter transient REST 429 drops (< $50 on permanent core pools) or partial <2 venues;
                            # paused/draining venues (lighter-rh, arcus, popdex, bulk-arb, backpack, ondo) may be
                            # intentionally withdrawn below $50 and must NEVER drop valid daily equity rows!
                            if len(iso_v) < 2 or tot < 100.0:
                                continue
                            if any(val < 50.0 for k, val in iso_v.items() if k in ("hl-arb", "lighter-main")):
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

    def _collect_mm_history(self) -> tuple[dict[str, dict[str, Any]], dict[str, dict[str, Any]]]:
        """Parse hl-mm-live `equity.jsonl` & `fills.jsonl` (strictly `mode == 'live'`) by CST date.

        Returns:
          - mm_daily[date]: {open_eq, close_eq, pnl, realized, unreal_delta, fees, funding, volume, trades, venues_close}
          - mm_venue_bounds[date]: {"first": {"hl-mm": open_eq}, "last": {"hl-mm": close_eq}}
        """
        eq_by_day: dict[str, list[tuple[int, float]]] = defaultdict(list)
        if self.mm_logs_dir.exists():
            paths = sorted(glob.glob(str(self.mm_logs_dir / "**" / "equity.jsonl"), recursive=True))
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
                            if str(r.get("mode") or "").lower() != "live":
                                continue
                            ts_m = int(r.get("ts_ms") or 0)
                            eq = float(r.get("equity_usd") or 0.0)
                            if ts_m <= 0 or eq <= 10.0 or ts_m in seen_ts:
                                continue
                            seen_ts.add(ts_m)
                            eq_by_day[ts_ms_to_cst_date(ts_m)].append((ts_m, eq))
                except OSError:
                    continue

        # Also fold in live `hl-mm` snapshots from SQLite `snapshots` so MM & Portfolio share
        # the exact same timeline even when one source precedes the other.
        with self._lock:
            mm_snap_rows = self.conn.execute(
                """
                SELECT ts_ms, date_cst, mm_equity_usd, venues_json
                FROM snapshots
                WHERE mm_equity_usd IS NOT NULL OR venues_json LIKE '%"hl-mm"%'
                ORDER BY ts_ms ASC
                """
            ).fetchall()
        for r in mm_snap_rows:
            ts_m = int(r["ts_ms"] or 0)
            if ts_m <= 0 or ts_m in seen_ts:
                continue
            eq = float(r["mm_equity_usd"] or 0.0)
            if eq <= 10.0:
                try:
                    vj = json.loads(r["venues_json"] or "{}")
                    eq = float(vj.get("hl-mm") or 0.0)
                except Exception:
                    eq = 0.0
            if eq <= 10.0:
                continue
            seen_ts.add(ts_m)
            eq_by_day[r["date_cst"]].append((ts_m, eq))

        fills_by_day: dict[str, dict[str, float]] = defaultdict(
            lambda: {"trades": 0, "volume": 0.0, "fees": 0.0, "realized": 0.0}
        )
        if self.mm_logs_dir.exists():
            f_paths = sorted(glob.glob(str(self.mm_logs_dir / "**" / "fills.jsonl"), recursive=True))
            seen_f: set[tuple[int, str, str, float, float]] = set()
            for p in f_paths:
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
                            if str(r.get("mode") or "").lower() != "live":
                                continue
                            ts_m = int(r.get("ts_ms") or 0)
                            sym = str(r.get("symbol") or "").upper()
                            side = str(r.get("side") or "").upper()
                            qty = abs(float(r.get("qty") or 0.0))
                            px = float(r.get("price") or 0.0)
                            key = (ts_m, sym, side, round(qty, 8), round(px, 8))
                            if ts_m <= 0 or key in seen_f:
                                continue
                            seen_f.add(key)
                            d = ts_ms_to_cst_date(ts_m)
                            ntl = float(r.get("notional_usd") or (qty * px))
                            fills_by_day[d]["trades"] += 1
                            fills_by_day[d]["volume"] += abs(ntl)
                            fills_by_day[d]["fees"] += float(r.get("fee_usd") or 0.0)
                            fills_by_day[d]["realized"] += float(r.get("rpnl_usd") or 0.0)
                except OSError:
                    continue

        mm_daily: dict[str, dict[str, Any]] = {}
        mm_venue_bounds: dict[str, dict[str, Any]] = {}
        prev_close: float | None = None
        all_mm_days = sorted(set(eq_by_day.keys()) | set(fills_by_day.keys()))
        for d in all_mm_days:
            rows = sorted(eq_by_day.get(d) or [], key=lambda x: x[0])
            if not rows:
                continue
            has_prev = prev_close is not None
            open_eq = prev_close if prev_close is not None else rows[0][1]
            close_eq = rows[-1][1]
            prev_close = close_eq
            fd = fills_by_day.get(d, {"trades": 0, "volume": 0.0, "fees": 0.0, "realized": 0.0})
            day_pnl = close_eq - open_eq
            realized_net = fd["realized"] - fd["fees"]
            unreal_delta = day_pnl - realized_net
            mm_daily[d] = {
                "open_eq": open_eq,
                "first_eq": rows[0][1],
                "first_ts_ms": rows[0][0],
                "has_prev": has_prev,
                "series": rows,
                "close_eq": close_eq,
                "pnl": day_pnl,
                "realized": fd["realized"],
                "unreal_delta": unreal_delta,
                "fees": fd["fees"],
                "funding": 0.0,
                "volume": fd["volume"],
                "trades": int(fd["trades"]),
                "venues_close": {"hl-mm": close_eq},
            }
            mm_venue_bounds[d] = {
                "first": {"hl-mm": open_eq},
                "last": {"hl-mm": close_eq},
                "series": {"hl-mm": rows},
            }
        return mm_daily, mm_venue_bounds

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

    def _collect_mev_history(
        self,
        venue_flow_events: dict[tuple[str, str], list[tuple[int, float]]] | None = None,
    ) -> dict[str, dict[str, Any]]:
        """Compute daily MEV liquidation PnL (HyperEVM + Base + Arbitrum) from snapshots.

        Chained per-chain (`mev-hyperevm`, `mev-base`, `mev-arbitrum`) so onboarding a new
        chain mid-day produces $0 fake PnL (even if it already had prior on-chain stats),
        temporarily unavailable RPCs never zero out balances, and subsequent liquidation
        profit (`realized`) + Gas wallet MTM (`unreal_delta`) reconcile 100% with `portfolio`.
        """
        with self._lock:
            rows = self.conn.execute(
                """
                SELECT date_cst, ts_ms, mev_equity_usd, mev_claimable_usd,
                       mev_cum_profit_usd, mev_cum_volume_usd, mev_cum_trades,
                       mev_wallet_usd, mev_detail_json
                FROM snapshots
                WHERE mev_equity_usd IS NOT NULL
                ORDER BY ts_ms ASC
                """
            ).fetchall()
        if not rows:
            return {}

        by_day: dict[str, list[sqlite3.Row]] = defaultdict(list)
        for r in rows:
            by_day[r["date_cst"]].append(r)

        out: dict[str, dict[str, Any]] = {}
        prev_v: dict[str, float] = {}
        prev_profit_v: dict[str, float] = {}
        prev_vol_v: dict[str, float] = {}
        prev_trades_v: dict[str, int] = {}
        prev_agg_profit: float | None = None
        prev_agg_vol: float | None = None
        prev_agg_trades: int | None = None
        flow_events = venue_flow_events or {}

        for d in sorted(by_day.keys()):
            day_rows = by_day[d]
            day_start_ms, day_end_ms = self._date_bounds_ms(d)
            v_series: dict[str, list[tuple[int, float]]] = defaultdict(list)
            first_v: dict[str, float] = {}
            last_v: dict[str, float] = {}
            first_profit_v: dict[str, float] = {}
            last_profit_v: dict[str, float] = {}
            first_vol_v: dict[str, float] = {}
            last_vol_v: dict[str, float] = {}
            first_trades_v: dict[str, int] = {}
            last_trades_v: dict[str, int] = {}
            has_per_chain_stats = False

            for r in day_rows:
                ts_m = int(r["ts_ms"] or 0)
                try:
                    det = json.loads(r["mev_detail_json"] or "{}")
                except Exception:
                    det = {}
                cur_v: dict[str, float] = {}
                if isinstance(det, dict) and det:
                    for ck, cd in det.items():
                        if not isinstance(cd, dict):
                            continue
                        if cd.get("data_missing") or cd.get("rpc_ok") is False:
                            continue
                        vslug = str(cd.get("venue") or f"mev-{ck}")
                        eq_c = float(cd.get("equity_usd") or 0.0)
                        if eq_c > 0.0:
                            cur_v[vslug] = eq_c
                        if "profit_usd" in cd or "trades" in cd or "volume_usd" in cd:
                            has_per_chain_stats = True
                            p_c = float(cd.get("profit_usd") or 0.0)
                            vol_c = float(cd.get("volume_usd") or 0.0)
                            tr_c = int(cd.get("trades") or 0)
                            if vslug not in first_profit_v:
                                first_profit_v[vslug] = prev_profit_v.get(vslug, p_c)
                            last_profit_v[vslug] = p_c
                            if vslug not in first_vol_v:
                                first_vol_v[vslug] = prev_vol_v.get(vslug, vol_c)
                            last_vol_v[vslug] = vol_c
                            if vslug not in first_trades_v:
                                first_trades_v[vslug] = prev_trades_v.get(vslug, tr_c)
                            last_trades_v[vslug] = tr_c
                elif float(r["mev_equity_usd"] or 0.0) > 0.0:
                    cur_v["mev-hyperevm"] = float(r["mev_equity_usd"])
                for vk, val in cur_v.items():
                    v_series[vk].append((ts_m, val))
                    last_v[vk] = val

            for vk, pts in v_series.items():
                if vk in prev_v:
                    first_v[vk] = prev_v[vk]
                else:
                    pts_sorted = sorted(pts, key=lambda x: x[0])
                    first_v[vk] = _resolve_first_day_open(
                        pts_sorted[0][1],
                        pts_sorted[0][0],
                        pts_sorted,
                        flow_events.get((d, vk), []),
                        day_start_ms,
                        day_end_ms,
                    )

            first_r = day_rows[0]
            last_r = day_rows[-1]
            open_eq = sum(first_v[k] for k in last_v if k in first_v)
            close_eq = sum(last_v.values())
            raw_pnl = sum(last_v[k] - first_v[k] for k in last_v if k in first_v)

            if has_per_chain_stats and last_profit_v:
                realized = sum(max(0.0, last_profit_v[k] - first_profit_v[k]) for k in last_profit_v if k in first_profit_v)
                vol_delta = sum(max(0.0, last_vol_v[k] - first_vol_v[k]) for k in last_vol_v if k in first_vol_v)
                trades_delta = sum(max(0, last_trades_v[k] - first_trades_v[k]) for k in last_trades_v if k in first_trades_v)
                prev_profit_v.update(last_profit_v)
                prev_vol_v.update(last_vol_v)
                prev_trades_v.update(last_trades_v)
            else:
                start_profit = prev_agg_profit if prev_agg_profit is not None else float(first_r["mev_cum_profit_usd"] or 0.0)
                end_profit = float(last_r["mev_cum_profit_usd"] or 0.0)
                start_vol = prev_agg_vol if prev_agg_vol is not None else float(first_r["mev_cum_volume_usd"] or 0.0)
                end_vol = float(last_r["mev_cum_volume_usd"] or 0.0)
                start_trades = prev_agg_trades if prev_agg_trades is not None else int(first_r["mev_cum_trades"] or 0)
                end_trades = int(last_r["mev_cum_trades"] or 0)
                realized = max(0.0, end_profit - start_profit)
                vol_delta = max(0.0, end_vol - start_vol)
                trades_delta = max(0, end_trades - start_trades)
                prev_agg_profit = end_profit
                prev_agg_vol = end_vol
                prev_agg_trades = end_trades

            unreal_delta = raw_pnl - realized
            prev_v.update(last_v)

            out[d] = {
                "open_eq": open_eq,
                "close_eq": close_eq,
                "pnl": raw_pnl,
                "realized": realized,
                "unreal_delta": unreal_delta,
                "fees": 0.0,
                "funding": 0.0,
                "volume": vol_delta,
                "trades": trades_delta,
                "venues_close": last_v,
            }
        return out

    def rebuild_daily_ledger(self) -> int:
        """Re-compute and materialize `daily_ledger` for all dates across all 6 categories."""
        deps_map, adjs_map, venue_deps_map, venue_flow_events = self._cash_flows_by_date()
        arb_daily, arb_v_bounds = self._collect_arb_history()
        mm_daily, mm_v_bounds = self._collect_mm_history()
        vol_daily = self._collect_vol_history()
        grid_daily, grid_v_bounds = self._collect_grid_history()
        mev_daily = self._collect_mev_history(venue_flow_events)

        # Also read our own deduplicated portfolio snapshots (all pools)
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
            | set(mm_daily.keys())
            | set(vol_daily.keys())
            | set(grid_daily.keys())
            | set(mev_daily.keys())
            | set(snap_by_day.keys())
            | {d for (d, _) in deps_map.keys()}
            | {d for (d, _) in adjs_map.keys()}
        )

        # Build deduplicated portfolio daily equity & PnL chained continuously across days
        portfolio_prev_venues: dict[str, float] = {}
        mm_prev_close: float | None = None
        first_snap_date = min(snap_by_day.keys()) if snap_by_day else None
        ts_now = now_ms()
        rows_to_upsert: list[tuple] = []

        for d in all_dates:
            day_start_ms, day_end_ms = self._date_bounds_ms(d)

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

            # --- 1b. MM (Pure-Maker Market Making Slot 2) ---
            mm = mm_daily.get(d)
            mm_dep = deps_map.get((d, "mm"), 0.0)
            mm_adj = adjs_map.get((d, "mm"), 0.0)
            mm_resolved_open: float | None = None
            if mm or abs(mm_dep) > 1e-9 or abs(mm_adj) > 1e-9:
                if mm:
                    if mm_prev_close is not None:
                        open_eq = mm_prev_close
                    else:
                        mm_series = mm.get("series") or []
                        open_eq = _resolve_first_day_open(
                            mm["first_eq"],
                            mm.get("first_ts_ms"),
                            mm_series,
                            venue_flow_events.get((d, "hl-mm"), []),
                            day_start_ms,
                            day_end_ms,
                        )
                    close_eq = mm["close_eq"]
                    mm_prev_close = close_eq
                    mm_resolved_open = open_eq
                    raw_mm_delta = close_eq - open_eq
                    pnl = raw_mm_delta - mm_dep + mm_adj
                    mm_realized = mm["realized"]
                    mm_fees = mm["fees"]
                    mm_unreal = (raw_mm_delta - mm_dep) - (mm_realized - mm_fees)
                else:
                    open_eq = mm_prev_close if mm_prev_close is not None else 0.0
                    close_eq = open_eq
                    pnl = -mm_dep + mm_adj
                    mm_realized = 0.0
                    mm_fees = 0.0
                    mm_unreal = 0.0
                cap = open_eq + max(0.0, mm_dep)
                roi = (pnl / cap * 100.0) if cap > 10.0 else 0.0
                rows_to_upsert.append((
                    d, "mm", open_eq, close_eq, mm_dep, mm_adj, pnl,
                    mm_realized,
                    mm_unreal,
                    mm_fees,
                    0.0,
                    mm["volume"] if mm else 0.0,
                    mm["trades"] if mm else 0,
                    roi,
                    json.dumps(mm["venues_close"] if mm else {}, sort_keys=True),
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

            # --- 4. MEV (HyperEVM + Base + Arbitrum Atomic Flash-Liquidation) ---
            m = mev_daily.get(d)
            m_dep = deps_map.get((d, "mev"), 0.0)
            m_adj = adjs_map.get((d, "mev"), 0.0)
            if m or abs(m_dep) > 1e-9 or abs(m_adj) > 1e-9:
                open_eq = m["open_eq"] if m else 0.0
                close_eq = m["close_eq"] if m else 0.0
                pnl = (m["pnl"] if m else 0.0) - m_dep + m_adj
                cap = open_eq + max(0.0, m_dep)
                roi = (pnl / cap * 100.0) if cap > 10.0 else 0.0
                rows_to_upsert.append((
                    d, "mev", open_eq, close_eq, m_dep, m_adj, pnl,
                    (m["realized"] if m else 0.0) + m_adj,
                    (m["unreal_delta"] if m else 0.0) - m_dep,
                    0.0,
                    0.0,
                    m["volume"] if m else 0.0,
                    m["trades"] if m else 0,
                    roi,
                    json.dumps(m["venues_close"] if m else {}, sort_keys=True),
                    "auto",
                    ts_now,
                ))

            # --- 5. PORTFOLIO (All-Pool Deduplicated Overall Account) ---
            p_first: dict[str, float] = {}
            p_last: dict[str, float] = {}
            p_series: dict[str, list[tuple[int, float]]] = defaultdict(list)

            if d in snap_by_day and first_snap_date and d > first_snap_date:
                # Post-bootstrap days: rely purely on authoritative raw multi-pool snapshots
                # (avoids isolated arb venue equity leaking into raw portfolio equity)
                for ts_m, vmap in snap_by_day[d]:
                    for vk, val in vmap.items():
                        p_series[vk].append((ts_m, float(val)))
                        p_last[vk] = float(val)
                for vk, pts in p_series.items():
                    if vk in portfolio_prev_venues:
                        p_first[vk] = portfolio_prev_venues[vk]
                    else:
                        pts_s = sorted(pts, key=lambda x: x[0])
                        p_first[vk] = _resolve_first_day_open(
                            pts_s[0][1],
                            pts_s[0][0],
                            pts_s,
                            venue_flow_events.get((d, vk), []),
                            day_start_ms,
                            day_end_ms,
                        )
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

                # Overlay our own authoritative live snapshots (takes priority for close!)
                if d in snap_by_day:
                    for ts_m, vmap in snap_by_day[d]:
                        for vk, val in vmap.items():
                            p_series[vk].append((ts_m, float(val)))
                            p_last[vk] = float(val)
                    for vk, pts in p_series.items():
                        if vk not in p_first:
                            if vk in portfolio_prev_venues:
                                p_first[vk] = portfolio_prev_venues[vk]
                            else:
                                pts_s = sorted(pts, key=lambda x: x[0])
                                p_first[vk] = _resolve_first_day_open(
                                    pts_s[0][1],
                                    pts_s[0][0],
                                    pts_s,
                                    venue_flow_events.get((d, vk), []),
                                    day_start_ms,
                                    day_end_ms,
                                )

            # Overlay `hl-mm` using the EXACT same resolved opening equity & timeline as `mm`
            # sub-ledger so first-day deposit handling is 100% consistent across both tables!
            if d in mm_v_bounds and "hl-mm" in mm_v_bounds[d]["last"]:
                if "hl-mm" in portfolio_prev_venues:
                    p_first["hl-mm"] = portfolio_prev_venues["hl-mm"]
                elif mm_resolved_open is not None:
                    p_first["hl-mm"] = mm_resolved_open
                else:
                    mm_pts = mm_v_bounds[d].get("series", {}).get("hl-mm") or []
                    p_first["hl-mm"] = _resolve_first_day_open(
                        mm_v_bounds[d]["first"]["hl-mm"],
                        mm_pts[0][0] if mm_pts else None,
                        mm_pts,
                        venue_flow_events.get((d, "hl-mm"), []),
                        day_start_ms,
                        day_end_ms,
                    )
                if "hl-mm" not in p_last:
                    p_last["hl-mm"] = mm_v_bounds[d]["last"]["hl-mm"]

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

                tot_fees = (a["fees"] if a else 0.0) + (mm["fees"] if mm else 0.0) + (v["fees"] if v else 0.0) + (g["fees"] if g else 0.0)
                tot_fund = (a["funding"] if a else 0.0) + (v["funding"] if v else 0.0) + (g["funding"] if g else 0.0)
                tot_vol = (a["volume"] if a else 0.0) + (mm["volume"] if mm else 0.0) + (v["volume"] if v else 0.0) + (g["volume"] if g else 0.0) + (m["volume"] if m else 0.0)
                tot_trades = (a["trades"] if a else 0) + (mm["trades"] if mm else 0) + (v["trades"] if v else 0) + (g["trades"] if g else 0) + (m["trades"] if m else 0)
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

            # Reconciliation gap: portfolio PnL minus sum(arb + mm + vol + grid + mev)
            strat_sum = (
                cats_data["arb"]["pnl_usd"]
                + cats_data["mm"]["pnl_usd"]
                + cats_data["vol"]["pnl_usd"]
                + cats_data["grid"]["pnl_usd"]
                + cats_data["mev"]["pnl_usd"]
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
            "arb_fees_usd",
            "mm_pnl_usd",
            "mm_roi_pct",
            "mm_volume_usd",
            "mm_fees_usd",
            "vol_pnl_usd",
            "vol_volume_usd",
            "grid_pnl_usd",
            "grid_roi_pct",
            "mev_pnl_usd",
            "mev_trades_count",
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
            mm = cats["mm"]
            v = cats["vol"]
            g = cats["grid"]
            m = cats["mev"]
            w.writerow([
                row["period"],
                row["days_count"],
                p["pnl_usd"],
                p["roi_pct"],
                p["close_equity_usd"],
                a["pnl_usd"],
                a["roi_pct"],
                a["fees_usd"],
                mm["pnl_usd"],
                mm["roi_pct"],
                mm["volume_usd"],
                mm["fees_usd"],
                v["pnl_usd"],
                v["volume_usd"],
                g["pnl_usd"],
                g["roi_pct"],
                m["pnl_usd"],
                m["trades_count"],
                row["strategy_sum_pnl_usd"],
                row["reconcile_gap_usd"],
                p["net_deposit_usd"],
                p["fees_usd"],
                p["funding_usd"],
                p["volume_usd"],
            ])
        return buf.getvalue()

    def _date_bounds_ms(self, date_cst: str) -> tuple[int, int]:
        dt = datetime.strptime(date_cst, "%Y-%m-%d").replace(tzinfo=CST_TZ)
        start_ms = int(dt.timestamp() * 1000)
        end_ms = int((dt + timedelta(days=1)).timestamp() * 1000)
        return start_ms, end_ms

    def _load_arb_close_log_index(self) -> list[tuple[float, str, float, float]]:
        rows: list[tuple[float, str, float, float]] = []
        log_path = self.arb_logs_dir / "run-24h.log"
        if not log_path.exists():
            return rows
        try:
            with log_path.open("r", encoding="utf-8", errors="replace") as fh:
                for raw in fh:
                    if "CARRY-CLOSE-OK" not in raw:
                        continue
                    ln = ANSI_RE.sub("", raw)
                    m = CARRY_CLOSE_LOG_RE.search(ln)
                    if not m:
                        continue
                    ts_s = datetime.fromisoformat(m.group(1).replace("Z", "+00:00")).timestamp()
                    rows.append((ts_s, m.group(2).upper(), float(m.group(3)), float(m.group(4))))
        except OSError:
            pass
        return rows

    def _arb_daily_attribution(self, date_cst: str, start_ms: int, end_ms: int, arb_total_pnl: float) -> dict[str, Any]:
        close_idx = self._load_arb_close_log_index()
        trades_files = sorted(self.arb_logs_dir.glob("archive-*/trades.jsonl"))
        live_tf = self.arb_logs_dir / "trades.jsonl"
        if live_tf.exists():
            trades_files.append(live_tf)

        seen_ts: set[tuple[int, str, float]] = set()
        open_cnt = 0
        close_cnt = 0
        sniper_cnt = 0
        open_fees = 0.0
        close_fees = 0.0
        sniper_fees = 0.0
        sniper_pnl = 0.0
        by_sym: dict[str, dict[str, Any]] = {}
        close_events: list[dict[str, Any]] = []

        for tf in trades_files:
            try:
                with tf.open("r", encoding="utf-8", errors="replace") as fh:
                    for line in fh:
                        line = line.strip()
                        if not line:
                            continue
                        try:
                            t = json.loads(line)
                        except json.JSONDecodeError:
                            continue
                        ts_us = int(t.get("ts_us") or 0)
                        ts_ms = ts_us // 1000
                        if not (start_ms <= ts_ms < end_ms):
                            continue
                        sym = str(t.get("symbol") or "").upper()
                        qty = abs(float(t.get("qty") or 0.0))
                        key = (ts_us, sym, round(qty, 8))
                        if ts_us <= 0 or key in seen_ts:
                            continue
                        seen_ts.add(key)
                        px = float(t.get("maker_px") or 0.0)
                        ntl = qty * px
                        fees = float(t.get("maker_fee_usd") or 0.0) + float(t.get("hedge_fee_usd") or 0.0)
                        note = str(t.get("hedge_err") or "").strip()

                        if note.startswith("CARRY_OPEN"):
                            open_cnt += 1
                            open_fees += fees
                        elif note.startswith("CARRY_CLOSE"):
                            close_cnt += 1
                            close_fees += fees
                            inner = note[len("CARRY_CLOSE"):].strip().strip("()")
                            reason_raw = inner.split(":", 1)[0].strip()
                            exec_mode = inner.split(":", 1)[1].strip() if ":" in inner else ""
                            reason_cn = ARB_CLOSE_REASON_CN.get(reason_raw, reason_raw or "平仓")

                            if t.get("realized_pnl_usd") is not None:
                                tot_pnl = float(t["realized_pnl_usd"])
                                fund_usd = float(t.get("realized_funding_usd") or 0.0)
                                basis_usd = float(t.get("realized_basis_net_usd") or (tot_pnl - fund_usd))
                            else:
                                net_bps = t.get("net_edge_bps")
                                basis_usd = (ntl * float(net_bps) / 1e4) if (ntl > 0 and net_bps is not None) else 0.0
                                fund_usd = 0.0
                                t_s = ts_us / 1e6
                                best_dt = 5.0
                                for c_ts, c_sym, c_rt_bps, c_fund in close_idx:
                                    dt = abs(c_ts - t_s)
                                    if c_sym == sym and dt < best_dt:
                                        best_dt = dt
                                        fund_usd = c_fund
                                        if ntl > 0:
                                            basis_usd = ntl * c_rt_bps / 1e4
                                tot_pnl = basis_usd + fund_usd

                            close_events.append({
                                "ts_ms": ts_ms,
                                "symbol": sym,
                                "venues": f"{t.get('maker_venue', '')}→{t.get('hedge_venue', '')}",
                                "reason": f"{reason_cn}·{exec_mode}" if exec_mode else reason_cn,
                                "notional_usd": round(ntl, 2),
                                "funding_usd": round(fund_usd, 4),
                                "basis_net_usd": round(basis_usd, 4),
                                "pnl_usd": round(tot_pnl, 4),
                            })
                            agg = by_sym.setdefault(sym, {
                                "symbol": sym,
                                "closes": 0,
                                "notional_usd": 0.0,
                                "funding_usd": 0.0,
                                "basis_net_usd": 0.0,
                                "pnl_usd": 0.0,
                                "reasons": [],
                            })
                            agg["closes"] += 1
                            agg["notional_usd"] += ntl
                            agg["funding_usd"] += fund_usd
                            agg["basis_net_usd"] += basis_usd
                            agg["pnl_usd"] += tot_pnl
                            if reason_cn not in agg["reasons"]:
                                agg["reasons"].append(reason_cn)
                        else:
                            sniper_cnt += 1
                            sniper_fees += fees
                            net_bps = t.get("net_edge_bps")
                            if ntl > 0 and net_bps is not None:
                                sniper_pnl += ntl * float(net_bps) / 1e4
            except OSError:
                continue

        closed_pnl_sum = sum(x["pnl_usd"] for x in by_sym.values())
        closed_fund_sum = sum(x["funding_usd"] for x in by_sym.values())
        closed_basis_sum = sum(x["basis_net_usd"] for x in by_sym.values())
        open_mtm_residual = arb_total_pnl - closed_pnl_sum - sniper_pnl

        sources = []
        for sym, agg in sorted(by_sym.items(), key=lambda kv: abs(kv[1]["pnl_usd"]), reverse=True):
            r_str = "/".join(agg["reasons"][:2])
            sources.append({
                "label": f"{sym} 平仓 ({agg['closes']}笔 · {r_str})",
                "detail": f"息 {agg['funding_usd']:+.2f} · 基差&费 {agg['basis_net_usd']:+.2f} · 量 ${agg['notional_usd']:.0f}",
                "pnl_usd": round(agg["pnl_usd"], 4),
                "funding_usd": round(agg["funding_usd"], 4),
                "basis_net_usd": round(agg["basis_net_usd"], 4),
                "kind": "close",
            })
        if sniper_cnt > 0:
            sources.append({
                "label": f"Mode B 美股狙击 ({sniper_cnt}笔)",
                "detail": "日内高频基差套利净收益",
                "pnl_usd": round(sniper_pnl, 4),
                "kind": "sniper",
            })
        if abs(open_mtm_residual) >= 0.01 or not sources:
            sources.append({
                "label": "在仓浮盈 / 未结基差与资费变动",
                "detail": f"当日新开 {open_cnt} 笔 (入场费约 ${open_fees:.2f}) + 持仓实时基差/资费波动",
                "pnl_usd": round(open_mtm_residual, 4),
                "kind": "open_mtm",
            })

        return {
            "open_count": open_cnt,
            "close_count": close_cnt,
            "sniper_count": sniper_cnt,
            "open_fees_usd": round(open_fees, 4),
            "close_fees_usd": round(close_fees, 4),
            "sniper_fees_usd": round(sniper_fees, 4),
            "closed_pnl_usd": round(closed_pnl_sum, 4),
            "closed_funding_usd": round(closed_fund_sum, 4),
            "closed_basis_net_usd": round(closed_basis_sum, 4),
            "open_mtm_residual_usd": round(open_mtm_residual, 4),
            "sources": sources,
            "close_events": sorted(close_events, key=lambda x: x["ts_ms"], reverse=True)[:15],
        }

    def _vol_daily_attribution(self, start_ms: int, end_ms: int) -> dict[str, Any]:
        if not self.vol_db_path.exists():
            return {"gross_spread_usd": 0.0, "fees_usd": 0.0, "funding_usd": 0.0, "wear_bps": 0.0, "cpm_usd_per_m": 0.0, "sources": []}
        by_key: dict[tuple[str, str], dict[str, Any]] = {}
        tot_vol = 0.0
        tot_gross = 0.0
        tot_fee = 0.0
        tot_fund = 0.0
        tot_net = 0.0
        try:
            conn = sqlite3.connect(f"file:{self.vol_db_path}?mode=ro", uri=True, timeout=3.0)
            cur = conn.execute(
                """
                SELECT task_id, symbol, target_volume_usd, net_pnl_usd, record_json
                FROM cycles
                WHERE phase = 'SETTLED' AND target_volume_usd > 0
                  AND settled_ts_ms >= ? AND settled_ts_ms < ?
                """,
                (start_ms, end_ms),
            )
            for task_id, sym, tvol, net_pnl, rec_raw in cur.fetchall():
                rec = {}
                try:
                    rec = json.loads(rec_raw or "{}")
                except Exception:
                    pass
                gross = float(rec.get("gross_spread_pnl_usd") or 0.0)
                fee = float(rec.get("primary_fee_usd") or 0.0) + float(rec.get("hedge_fee_usd") or 0.0)
                fund = float(rec.get("est_funding_pnl_usd") or 0.0)
                tvol_f = float(tvol or 0.0)
                net_f = float(net_pnl or 0.0)
                tot_vol += tvol_f
                tot_gross += gross
                tot_fee += fee
                tot_fund += fund
                tot_net += net_f
                agg = by_key.setdefault((str(task_id), str(sym)), {
                    "task_id": str(task_id),
                    "symbol": str(sym),
                    "cycles": 0,
                    "volume_usd": 0.0,
                    "gross_usd": 0.0,
                    "fee_usd": 0.0,
                    "funding_usd": 0.0,
                    "pnl_usd": 0.0,
                })
                agg["cycles"] += 1
                agg["volume_usd"] += tvol_f
                agg["gross_usd"] += gross
                agg["fee_usd"] += fee
                agg["funding_usd"] += fund
                agg["pnl_usd"] += net_f
            conn.close()
        except Exception:
            pass

        wear_bps = (-tot_net / tot_vol * 1e4) if tot_vol > 1e-6 else 0.0
        cpm = (-tot_net / tot_vol * 1e6) if tot_vol > 1e-6 else 0.0
        sources = []
        for agg in sorted(by_key.values(), key=lambda x: abs(x["pnl_usd"]), reverse=True):
            wb = (-agg["pnl_usd"] / agg["volume_usd"] * 1e4) if agg["volume_usd"] > 1e-6 else 0.0
            sources.append({
                "label": f"{agg['symbol']} ({agg['task_id']})",
                "detail": f"{agg['cycles']}轮 · 有效量 ${agg['volume_usd']:,.0f} · 磨损 {wb:.2f}bp (价差 {agg['gross_usd']:+.2f} / 费 -${agg['fee_usd']:.2f} / 息 {agg['funding_usd']:+.3f})",
                "pnl_usd": round(agg["pnl_usd"], 4),
                "volume_usd": round(agg["volume_usd"], 2),
                "wear_bps": round(wb, 2),
                "kind": "vol_sym",
            })
        return {
            "gross_spread_usd": round(tot_gross, 4),
            "fees_usd": round(tot_fee, 4),
            "funding_usd": round(tot_fund, 4),
            "wear_bps": round(wear_bps, 2),
            "cpm_usd_per_m": round(cpm, 1),
            "sources": sources,
        }

    def _grid_daily_attribution(
        self, start_ms: int, end_ms: int, open_snap: dict | None, close_snap: dict | None, grid_total_pnl: float
    ) -> dict[str, Any]:
        realized_delta = 0.0
        unrealized_delta = 0.0
        funding_delta = 0.0
        fees_delta = 0.0
        if open_snap and close_snap:
            realized_delta = float(close_snap.get("grid_realized_usd") or 0.0) - float(open_snap.get("grid_realized_usd") or 0.0)
            unrealized_delta = float(close_snap.get("grid_unrealized_usd") or 0.0) - float(open_snap.get("grid_unrealized_usd") or 0.0)
            funding_delta = float(close_snap.get("grid_funding_usd") or 0.0) - float(open_snap.get("grid_funding_usd") or 0.0)
            fees_delta = float(close_snap.get("grid_fees_usd") or 0.0) - float(open_snap.get("grid_fees_usd") or 0.0)

        per_grid: dict[str, dict[str, Any]] = {}
        if self.grid_db_path.exists():
            try:
                conn = sqlite3.connect(f"file:{self.grid_db_path}?mode=ro", uri=True, timeout=3.0)
                for gid, venue, sym, status in conn.execute("SELECT id, venue, symbol, status FROM grids").fetchall():
                    per_grid[str(gid)] = {
                        "grid_id": str(gid),
                        "venue": str(venue),
                        "symbol": str(sym),
                        "status": str(status),
                        "fills": 0,
                        "buys": 0,
                        "sells": 0,
                        "volume_usd": 0.0,
                        "fee_usd": 0.0,
                        "funding_usd": 0.0,
                    }
                for gid, venue, sym, side, px, qty, fee in conn.execute(
                    "SELECT grid_id, venue, symbol, side, price, qty, fee_usd FROM fills WHERE ts_ms >= ? AND ts_ms < ?",
                    (start_ms, end_ms),
                ).fetchall():
                    g = per_grid.setdefault(str(gid), {
                        "grid_id": str(gid),
                        "venue": str(venue),
                        "symbol": str(sym),
                        "status": "",
                        "fills": 0,
                        "buys": 0,
                        "sells": 0,
                        "volume_usd": 0.0,
                        "fee_usd": 0.0,
                        "funding_usd": 0.0,
                    })
                    g["fills"] += 1
                    if str(side).lower() == "buy":
                        g["buys"] += 1
                    else:
                        g["sells"] += 1
                    g["volume_usd"] += abs(float(px or 0.0) * float(qty or 0.0))
                    g["fee_usd"] += float(fee or 0.0)
                for gid, amt in conn.execute(
                    "SELECT grid_id, amount_usd FROM funding_payments WHERE grid_id IS NOT NULL AND ts_ms >= ? AND ts_ms < ?",
                    (start_ms, end_ms),
                ).fetchall():
                    if str(gid) in per_grid:
                        per_grid[str(gid)]["funding_usd"] += float(amt or 0.0)
                conn.close()
            except Exception:
                pass

        sources = []
        active_fill_syms = [f"{g['venue']}·{g['symbol']}({g['fills']}笔)" for g in per_grid.values() if g["fills"] > 0]
        if abs(realized_delta) >= 0.005 or active_fill_syms:
            sources.append({
                "label": "网格套利已实现收益",
                "detail": "成交标的: " + (", ".join(active_fill_syms) if active_fill_syms else "当日无新配对成交"),
                "pnl_usd": round(realized_delta, 4),
                "kind": "grid_realized",
            })
        if abs(unrealized_delta) >= 0.005:
            held_syms = [f"{g['venue']}·{g['symbol']}" for g in per_grid.values()]
            sources.append({
                "label": "网格持仓未实现浮盈变动",
                "detail": "持仓市值随标的价格波动 (" + (", ".join(held_syms) if held_syms else "活跃网格") + ")",
                "pnl_usd": round(unrealized_delta, 4),
                "kind": "grid_unrealized",
            })
        if abs(funding_delta) >= 0.005:
            f_parts = [f"{g['symbol']} {g['funding_usd']:+.3f}" for g in per_grid.values() if abs(g["funding_usd"]) >= 0.001]
            sources.append({
                "label": "网格持仓资金费",
                "detail": ", ".join(f_parts) if f_parts else "永续合约定时资费结算",
                "pnl_usd": round(funding_delta, 4),
                "kind": "grid_funding",
            })
        if not sources:
            sources.append({
                "label": "网格当日综合变动",
                "detail": "无显著成交或持仓变动",
                "pnl_usd": round(grid_total_pnl, 4),
                "kind": "grid_other",
            })

        return {
            "realized_delta_usd": round(realized_delta, 4),
            "unrealized_delta_usd": round(unrealized_delta, 4),
            "funding_delta_usd": round(funding_delta, 4),
            "fees_delta_usd": round(fees_delta, 4),
            "grids": list(per_grid.values()),
            "sources": sources,
        }

    def _mm_daily_attribution(
        self, start_ms: int, end_ms: int, mm_row: dict[str, Any]
    ) -> dict[str, Any]:
        by_sym: dict[tuple[str, str], dict[str, Any]] = {}
        tot_fills = 0
        maker_fills = 0
        tot_vol = 0.0
        tot_fees = 0.0
        tot_real = 0.0
        if self.mm_logs_dir.exists():
            f_paths = sorted(glob.glob(str(self.mm_logs_dir / "**" / "fills.jsonl"), recursive=True))
            seen_f: set[tuple[int, str, str, float, float]] = set()
            for fp in f_paths:
                try:
                    with open(fp, "r", encoding="utf-8", errors="replace") as fh:
                        for ln in fh:
                            ln = ln.strip()
                            if not ln:
                                continue
                            try:
                                r = json.loads(ln)
                            except json.JSONDecodeError:
                                continue
                            if str(r.get("mode") or "").lower() != "live":
                                continue
                            ts_m = int(r.get("ts_ms") or 0)
                            if not (start_ms <= ts_m < end_ms):
                                continue
                            sym = str(r.get("symbol") or "").upper()
                            side = str(r.get("side") or "").upper()
                            qty = abs(float(r.get("qty") or 0.0))
                            px = float(r.get("price") or 0.0)
                            key = (ts_m, sym, side, round(qty, 8), round(px, 8))
                            if key in seen_f:
                                continue
                            seen_f.add(key)
                            trk = str(r.get("track") or "io-grid")
                            ntl = abs(float(r.get("notional_usd") or (qty * px)))
                            fee = float(r.get("fee_usd") or 0.0)
                            rpnl = float(r.get("rpnl_usd") or 0.0)
                            is_taker = bool(r.get("is_taker"))
                            tot_fills += 1
                            if not is_taker:
                                maker_fills += 1
                            tot_vol += ntl
                            tot_fees += fee
                            tot_real += rpnl
                            agg = by_sym.setdefault((sym, trk), {
                                "symbol": sym,
                                "track": trk,
                                "fills": 0,
                                "maker_fills": 0,
                                "volume_usd": 0.0,
                                "fees_usd": 0.0,
                                "realized_usd": 0.0,
                            })
                            agg["fills"] += 1
                            if not is_taker:
                                agg["maker_fills"] += 1
                            agg["volume_usd"] += ntl
                            agg["fees_usd"] += fee
                            agg["realized_usd"] += rpnl
                except OSError:
                    continue

        mm_total_pnl = float(mm_row.get("pnl_usd") or 0.0)
        realized_net = tot_real - tot_fees
        open_mtm_residual = mm_total_pnl - realized_net
        maker_pct = (maker_fills / tot_fills * 100.0) if tot_fills > 0 else 100.0
        sources = []
        for agg in sorted(by_sym.values(), key=lambda x: abs(x["realized_usd"] - x["fees_usd"]), reverse=True):
            net_s = agg["realized_usd"] - agg["fees_usd"]
            mp = (agg["maker_fills"] / agg["fills"] * 100.0) if agg["fills"] > 0 else 100.0
            sources.append({
                "label": f"{agg['symbol']} ({agg['track']} · {agg['fills']}笔)",
                "detail": f"已实现 {agg['realized_usd']:+.2f} · 费 -${agg['fees_usd']:.2f} · 量 ${agg['volume_usd']:,.0f} · Maker {mp:.0f}%",
                "pnl_usd": round(net_s, 4),
                "kind": "mm_sym",
            })
        if abs(open_mtm_residual) >= 0.01 or not sources:
            sources.append({
                "label": "做市在仓库存浮盈变动",
                "detail": f"隔离槽位实时净值减去已实现净利 (当日成交 {tot_fills} 笔)",
                "pnl_usd": round(open_mtm_residual, 4),
                "kind": "mm_open_mtm",
            })
        return {
            "realized_gross_usd": round(tot_real, 4),
            "realized_net_usd": round(realized_net, 4),
            "open_mtm_residual_usd": round(open_mtm_residual, 4),
            "maker_ratio_pct": round(maker_pct, 1),
            "sources": sources,
        }

    def _mev_daily_attribution(
        self, open_snap: dict | None, close_snap: dict | None, m_row: dict[str, Any]
    ) -> dict[str, Any]:
        liq_profit = float(m_row.get("realized_pnl_usd") or 0.0)
        wallet_mtm = float(m_row.get("unrealized_pnl_delta_usd") or 0.0)
        claimable_usd = float((close_snap or {}).get("mev_claimable_usd") or 0.0)
        wallet_usd = float((close_snap or {}).get("mev_wallet_usd") or 0.0)
        chains: dict[str, Any] = {}
        try:
            raw_det = (close_snap or {}).get("mev_detail_json")
            if raw_det:
                parsed = json.loads(raw_det)
                if isinstance(parsed, dict):
                    chains = parsed
        except Exception:
            chains = {}

        chain_parts = []
        missing_chains: list[str] = []
        ordered_keys = list(dict.fromkeys(["hyperevm", "base", "arbitrum", *chains.keys()]))
        for ck in ordered_keys:
            cd = chains.get(ck)
            if isinstance(cd, dict):
                lbl = cd.get("label") or ck
                if cd.get("data_missing") or cd.get("rpc_ok") is False:
                    missing_chains.append(ck)
                    chain_parts.append(f"{lbl}[RPC暂不可用·数据缺失]")
                    continue
                sym = cd.get("native_symbol") or ""
                mode = "LIVE" if cd.get("live_armed") else "SHADOW"
                chain_parts.append(
                    f"{lbl}[{mode}] {float(cd.get('wallet_native') or 0.0):.4f} {sym} / 待提 ${float(cd.get('claimable_usd') or 0.0):.2f}"
                )

        sources = []
        trades = int(m_row.get("trades_count") or 0)
        if abs(liq_profit) >= 0.005 or trades > 0:
            sources.append({
                "label": f"链上闪电清算实收净利 ({trades}笔)",
                "detail": f"多链合约累计待提 ${claimable_usd:.2f}" + (f" · {' | '.join(chain_parts)}" if chain_parts else ""),
                "pnl_usd": round(liq_profit, 4),
                "kind": "mev_realized",
            })
        if abs(wallet_mtm) >= 0.005:
            sources.append({
                "label": "多链 Gas 钱包市值变动",
                "detail": " · ".join(chain_parts) if chain_parts else "HyperEVM / Base / Arbitrum Gas 币价波动",
                "pnl_usd": round(wallet_mtm, 4),
                "kind": "mev_gas_mtm",
            })
        if not sources:
            sources.append({
                "label": "零本金闪电清算待命 (0 笔成交)" + (" · 部分链RPC缺失" if missing_chains else ""),
                "detail": " · ".join(chain_parts) if chain_parts else "HyperEVM / Base / Arbitrum 多链实时盯盘中",
                "pnl_usd": round(float(m_row.get("pnl_usd") or 0.0), 4),
                "kind": "mev_idle",
            })

        return {
            "liq_profit_delta_usd": round(liq_profit, 4),
            "wallet_mtm_delta_usd": round(wallet_mtm, 4),
            "claimable_usd": round(claimable_usd, 4),
            "wallet_usd": round(wallet_usd, 4),
            "chains": chains,
            "missing_chains": missing_chains,
            "rpc_degraded": bool(missing_chains),
            "sources": sources,
        }

    def get_daily_report(self, date_cst: str | None = None) -> dict[str, Any]:
        """Detailed single-day review report for Today / Yesterday / any historical CST date."""
        today = today_cst()
        yesterday = (datetime.strptime(today, "%Y-%m-%d") - timedelta(days=1)).strftime("%Y-%m-%d")
        req = (date_cst or "").strip().lower()
        if not req or req == "today":
            target = today
        elif req == "yesterday":
            target = yesterday
        else:
            target = date_cst.strip()
            datetime.strptime(target, "%Y-%m-%d")  # validate format

        start_ms, end_ms = self._date_bounds_ms(target)
        with self._lock:
            avail = [
                r["date_cst"]
                for r in self.conn.execute(
                    "SELECT DISTINCT date_cst FROM daily_ledger ORDER BY date_cst DESC"
                ).fetchall()
            ]
            dl_rows = {
                r["category"]: dict(r)
                for r in self.conn.execute(
                    "SELECT * FROM daily_ledger WHERE date_cst = ?", (target,)
                ).fetchall()
            }
            # Opening snapshot: prefer previous day's last snapshot (matches daily_ledger continuity), else today's first
            prev_last = self.conn.execute(
                "SELECT * FROM snapshots WHERE date_cst < ? ORDER BY ts_ms DESC LIMIT 1",
                (target,),
            ).fetchone()
            day_snaps = [
                dict(r)
                for r in self.conn.execute(
                    "SELECT * FROM snapshots WHERE date_cst = ? ORDER BY ts_ms ASC",
                    (target,),
                ).fetchall()
            ]
            flows = [
                dict(r)
                for r in self.conn.execute(
                    """
                    SELECT id, ts_ms, date_cst, flow_type, category, venue, amount_usd, note
                    FROM cash_flows
                    WHERE date_cst = ?
                    ORDER BY ts_ms ASC, id ASC
                    """,
                    (target,),
                ).fetchall()
            ]

        open_snap = dict(prev_last) if prev_last else (day_snaps[0] if day_snaps else None)
        close_snap = day_snaps[-1] if day_snaps else open_snap

        def _cat_row(cat: str) -> dict[str, Any]:
            r = dl_rows.get(cat) or {}
            return {
                "open_equity_usd": round(float(r.get("open_equity_usd") or 0.0), 4),
                "close_equity_usd": round(float(r.get("close_equity_usd") or 0.0), 4),
                "net_deposit_usd": round(float(r.get("net_deposit_usd") or 0.0), 4),
                "adjustment_usd": round(float(r.get("adjustment_usd") or 0.0), 4),
                "pnl_usd": round(float(r.get("pnl_usd") or 0.0), 4),
                "realized_pnl_usd": round(float(r.get("realized_pnl_usd") or 0.0), 4),
                "unrealized_pnl_delta_usd": round(float(r.get("unrealized_pnl_delta_usd") or 0.0), 4),
                "roi_pct": round(float(r.get("roi_pct") or 0.0), 4),
                "fees_usd": round(float(r.get("fees_usd") or 0.0), 4),
                "funding_usd": round(float(r.get("funding_usd") or 0.0), 4),
                "volume_usd": round(float(r.get("volume_usd") or 0.0), 2),
                "trades_count": int(r.get("trades_count") or 0),
            }

        p_row = _cat_row("portfolio")
        a_row = _cat_row("arb")
        mm_row = _cat_row("mm")
        v_row = _cat_row("vol")
        g_row = _cat_row("grid")
        m_row = _cat_row("mev")

        # Per-venue capital changes (open -> close, deposits separated from trading/transfer delta)
        open_v: dict[str, float] = {}
        close_v: dict[str, float] = {}
        try:
            if open_snap and open_snap.get("venues_json"):
                open_v = json.loads(open_snap["venues_json"])
        except Exception:
            pass
        try:
            if close_snap and close_snap.get("venues_json"):
                close_v = json.loads(close_snap["venues_json"])
        except Exception:
            pass
        if not close_v and dl_rows.get("portfolio", {}).get("venues_close_json"):
            try:
                close_v = json.loads(dl_rows["portfolio"]["venues_close_json"])
            except Exception:
                pass

        venue_dep: dict[str, float] = defaultdict(float)
        venue_events_day: dict[str, list[tuple[int, float]]] = defaultdict(list)
        for fl in flows:
            vslug = str(fl.get("venue") or "").strip().lower()
            if fl.get("category") == "mm" and vslug in ("", "other"):
                vslug = "hl-mm"
            amt = float(fl.get("amount_usd") or 0.0)
            fts = int(fl.get("ts_ms") or 0)
            if fl.get("flow_type") == "deposit":
                venue_dep[vslug] += abs(amt)
                venue_events_day[vslug].append((fts, abs(amt)))
            elif fl.get("flow_type") == "withdrawal":
                venue_dep[vslug] -= abs(amt)
                venue_events_day[vslug].append((fts, -abs(amt)))

        # Ensure `hl-mm` uses its true resolved open/close from `daily_ledger` when not yet
        # present in prior-day snapshots (handles both 0.0 pre-snapshot-deposit open AND >0 existing open!).
        if "hl-mm" not in open_v and "mm" in dl_rows:
            open_v["hl-mm"] = mm_row["open_equity_usd"]

        # For newly onboarded pools on this day, resolve opening balance via the same
        # `_resolve_first_day_open` helper so venues_table matches daily_ledger 100%.
        if day_snaps:
            day_v_series: dict[str, list[tuple[int, float]]] = defaultdict(list)
            for s in day_snaps:
                ts_m = int(s.get("ts_ms") or 0)
                try:
                    vj = json.loads(s.get("venues_json") or "{}")
                except Exception:
                    continue
                for vk, val in vj.items():
                    day_v_series[vk].append((ts_m, float(val)))
            for vk, pts in day_v_series.items():
                if vk not in open_v:
                    pts_s = sorted(pts, key=lambda x: x[0])
                    open_v[vk] = _resolve_first_day_open(
                        pts_s[0][1],
                        pts_s[0][0],
                        pts_s,
                        venue_events_day.get(vk, []),
                        start_ms,
                        end_ms,
                    )

        if mm_row["close_equity_usd"] > 0.0 and "hl-mm" not in close_v:
            close_v["hl-mm"] = mm_row["close_equity_usd"]

        all_venues = sorted(
            set(open_v.keys()) | set(close_v.keys()) | set(venue_dep.keys()),
            key=lambda k: float(close_v.get(k) or 0.0),
            reverse=True,
        )
        tot_close_v = sum(float(close_v.get(k) or 0.0) for k in all_venues)
        venues_table = []
        for vk in all_venues:
            if not vk or vk == "other":
                continue
            ov = float(open_v.get(vk) or 0.0)
            cv = float(close_v.get(vk) or 0.0)
            dep = float(venue_dep.get(vk) or 0.0)
            raw_d = cv - ov
            trd_d = raw_d - dep
            venues_table.append({
                "venue": vk,
                "label": VENUE_LABELS.get(vk, vk),
                "open_usd": round(ov, 2),
                "close_usd": round(cv, 2),
                "raw_delta_usd": round(raw_d, 2),
                "deposit_usd": round(dep, 2),
                "trading_delta_usd": round(trd_d, 2),
                "share_pct": round((cv / tot_close_v * 100.0) if tot_close_v > 1e-6 else 0.0, 1),
            })

        # Intraday equity curve (adjusted for intraday deposit/withdrawal timestamps so curve shows true PnL path)
        intraday_series = []
        if day_snaps:
            base_eq = p_row["open_equity_usd"] if p_row["open_equity_usd"] > 0 else float(day_snaps[0]["portfolio_equity_usd"])
            # Parse venue maps & filter out transient single-venue API-dropout dips
            # (compare against immediate window neighbors so mid-day new-venue onboarding keeps all earlier snapshots!)
            parsed_snaps: list[tuple[int, float, dict[str, float]]] = []
            for s in day_snaps:
                try:
                    vj = json.loads(s.get("venues_json") or "{}")
                except Exception:
                    vj = {}
                parsed_snaps.append((int(s["ts_ms"]), float(s["portfolio_equity_usd"]), vj))
            snap_venues: list[tuple[int, float, dict[str, float]]] = []
            n_ps = len(parsed_snaps)
            for idx, row in enumerate(parsed_snaps):
                vcnt = len(row[2])
                if n_ps >= 5 and 0 < idx < n_ps - 1:
                    lo = max(0, idx - 3)
                    hi = min(n_ps, idx + 4)
                    neigh_max = max(len(parsed_snaps[j][2]) for j in range(lo, hi) if j != idx)
                    prev_max = max(len(parsed_snaps[j][2]) for j in range(lo, idx))
                    next_max = max(len(parsed_snaps[j][2]) for j in range(idx + 1, hi))
                    if vcnt < prev_max and vcnt < next_max and neigh_max >= 3:
                        continue
                snap_venues.append(row)
            if not snap_venues:
                snap_venues = parsed_snaps

            # Align each cash flow's effective timestamp to the exact snapshot where the venue (or total equity) jumped,
            # so a deposit recorded a few minutes after on-chain arrival never creates a false spike in the intraday chart.
            eff_flows: list[tuple[int, float]] = []
            for fl in flows:
                ftype = fl.get("flow_type")
                if ftype not in ("deposit", "withdrawal"):
                    continue
                signed = abs(float(fl.get("amount_usd") or 0.0)) * (1.0 if ftype == "deposit" else -1.0)
                if abs(signed) < 1e-6:
                    continue
                vslug = str(fl.get("venue") or "").strip().lower()
                eff_ts = int(fl.get("ts_ms") or start_ms)
                best_diff = None
                best_ts = None
                for i in range(1, len(snap_venues)):
                    ts_cur, eq_cur, vj_cur = snap_venues[i]
                    _, eq_prev, vj_prev = snap_venues[i - 1]
                    if vslug and vslug in vj_cur:
                        step_d = float(vj_cur[vslug]) - float(vj_prev.get(vslug, 0.0))
                    else:
                        step_d = eq_cur - eq_prev
                    if step_d * signed > 0 and abs(step_d - signed) <= max(20.0, abs(signed) * 0.25):
                        diff = abs(step_d - signed)
                        if best_diff is None or diff < best_diff:
                            best_diff = diff
                            best_ts = ts_cur
                if best_ts is not None:
                    eff_ts = best_ts
                eff_flows.append((eff_ts, signed))

            step = max(1, len(snap_venues) // 120)
            sampled = snap_venues[::step]
            if sampled[-1] is not snap_venues[-1]:
                sampled.append(snap_venues[-1])
            # Per-venue baseline so mid-day newly-onboarded pools (e.g. mev-hyperevm / mev-base)
            # seed at their initial balance and NEVER produce a fake spike in the intraday curve!
            base_v_intraday: dict[str, float] = {k: float(v) for k, v in open_v.items()}
            for ts_ms, eq_raw, vj in sampled:
                cum_dep = sum(amt for fts, amt in eff_flows if fts <= ts_ms)
                if vj:
                    for vk, val in vj.items():
                        if vk not in base_v_intraday:
                            if abs(venue_dep.get(vk, 0.0)) > 1e-6:
                                base_v_intraday[vk] = 0.0
                            else:
                                base_v_intraday[vk] = float(val)
                    raw_delta_pt = sum(float(vj[k]) - base_v_intraday[k] for k in vj if k in base_v_intraday)
                    adj_pnl = raw_delta_pt - cum_dep
                else:
                    adj_pnl = eq_raw - base_eq - cum_dep
                intraday_series.append([
                    ts_ms,
                    round(eq_raw, 2),
                    round(adj_pnl, 2),
                ])

        # Concrete PnL attribution for all 5 engines
        arb_attr = self._arb_daily_attribution(target, start_ms, end_ms, a_row["pnl_usd"])
        mm_attr = self._mm_daily_attribution(start_ms, end_ms, mm_row)
        vol_attr = self._vol_daily_attribution(start_ms, end_ms)
        grid_attr = self._grid_daily_attribution(start_ms, end_ms, open_snap, close_snap, g_row["pnl_usd"])
        mev_attr = self._mev_daily_attribution(open_snap, close_snap, m_row)

        # Unified Top PnL Drivers across all 5 engines
        drivers = []
        for s in arb_attr["sources"]:
            drivers.append({"service": "arb", "service_label": "套利", "title": s["label"], "detail": s["detail"], "pnl_usd": s["pnl_usd"]})
        for s in mm_attr["sources"]:
            if abs(float(s.get("pnl_usd") or 0.0)) >= 0.005 or mm_row["trades_count"] > 0:
                drivers.append({"service": "mm", "service_label": "做市", "title": s["label"], "detail": s["detail"], "pnl_usd": s["pnl_usd"]})
        for s in vol_attr["sources"]:
            drivers.append({"service": "vol", "service_label": "刷量", "title": s["label"], "detail": s["detail"], "pnl_usd": s["pnl_usd"]})
        for s in grid_attr["sources"]:
            drivers.append({"service": "grid", "service_label": "网格", "title": s["label"], "detail": s["detail"], "pnl_usd": s["pnl_usd"]})
        for s in mev_attr["sources"]:
            if abs(float(s.get("pnl_usd") or 0.0)) >= 0.005 or s.get("kind") == "mev_realized":
                drivers.append({"service": "mev", "service_label": "清算", "title": s["label"], "detail": s["detail"], "pnl_usd": s["pnl_usd"]})
        drivers.sort(key=lambda x: abs(x["pnl_usd"]), reverse=True)
        max_abs = max((abs(d["pnl_usd"]) for d in drivers), default=1.0) or 1.0
        for d in drivers:
            d["bar_pct"] = round(min(100.0, abs(d["pnl_usd"]) / max_abs * 100.0), 1)

        # Previous / Next calendar dates
        t_dt = datetime.strptime(target, "%Y-%m-%d")
        prev_d = (t_dt - timedelta(days=1)).strftime("%Y-%m-%d")
        next_d = (t_dt + timedelta(days=1)).strftime("%Y-%m-%d")
        strat_sum = round(a_row["pnl_usd"] + mm_row["pnl_usd"] + v_row["pnl_usd"] + g_row["pnl_usd"] + m_row["pnl_usd"], 4)
        reconcile_gap = round(p_row["pnl_usd"] - strat_sum, 4)

        arb_service = {**a_row, **arb_attr}
        attr_fees_sum = round(
            float(arb_attr.get("open_fees_usd") or 0.0)
            + float(arb_attr.get("close_fees_usd") or 0.0)
            + float(arb_attr.get("sniper_fees_usd") or 0.0),
            4,
        )
        if abs(float(arb_service.get("fees_usd") or 0.0)) <= 1e-9 and abs(attr_fees_sum) > 1e-9:
            arb_service["fees_usd"] = attr_fees_sum

        return {
            "date_cst": target,
            "today_cst": today,
            "yesterday_cst": yesterday,
            "is_today": target == today,
            "is_yesterday": target == yesterday,
            "prev_date": prev_d,
            "next_date": next_d if next_d <= today else None,
            "available_dates": avail,
            "has_data": bool(dl_rows or day_snaps),
            "total": {
                **p_row,
                "raw_change_usd": round(p_row["close_equity_usd"] - p_row["open_equity_usd"], 4),
                "strategy_sum_pnl_usd": strat_sum,
                "reconcile_gap_usd": reconcile_gap,
                "snapshots_count": len(day_snaps),
                "intraday_series": intraday_series,
            },
            "services": {
                "arb": arb_service,
                "mm": {**mm_row, **mm_attr},
                "vol": {**v_row, **vol_attr},
                "grid": {**g_row, **grid_attr},
                "mev": {**m_row, **mev_attr},
            },
            "venues": venues_table,
            "cash_flows": flows,
            "top_drivers": drivers[:16],
        }
