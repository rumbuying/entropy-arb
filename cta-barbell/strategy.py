#!/usr/bin/env python3
"""Pure deterministic signal & portfolio-weight engine for Slot 3 Dual-Engine Momentum Barbell.

Mathematically aligned with `sim_data/cta_final_design.py`:
  - Engine A (`CS_Mom_Buf`): 3d+7d+14d vol-normalized cross-sectional Z-score momentum,
    daily 00:00 UTC rank hysteresis (Enter Top-5 / Hold Top-8), inverse-vol dollar-neutral L/S.
  - Engine B (`TS_EWMAC`): multi-horizon Carver EWMAC (24/96 + 72/288 + 168/672) with
    causal trailing 15d realized portfolio-vol feedback targeting.
  - Internal netting: `W_net = cs_weight * W_cs + ts_weight * W_ts` capped at `max_total_gross_lev`.
"""
from __future__ import annotations

import math
from dataclasses import dataclass
from typing import Any

import numpy as np
import pandas as pd


@dataclass
class TargetPlan:
    last_closed_bar_ms: int
    eligible_symbols: list[str]
    new_longs: list[str]
    new_shorts: list[str]
    w_cs: dict[str, float]
    w_ts: dict[str, float]
    w_net: dict[str, float]
    cs_scores: dict[str, float]
    ts_signals: dict[str, float]
    vol_7d: dict[str, float]
    last_close: dict[str, float]
    gross_lev: float
    net_lev: float
    cs_updated: bool


def _align_closed_panel(
    candles_by_sym: dict[str, list[dict[str, Any]]],
    now_ms: int,
    min_history_hours: int,
) -> tuple[pd.DatetimeIndex, list[str], np.ndarray, np.ndarray]:
    """Build strictly closed hourly close matrix `(T, N)` and validity mask `(T, N)`."""
    # Only accept bars whose close timestamp `T` is strictly in the past (no partial live candle!)
    closed_series: dict[str, pd.Series] = {}
    for sym, bars in candles_by_sym.items():
        pts: dict[int, float] = {}
        for b in bars:
            t_open = int(b["t"])
            t_close = int(b.get("T", t_open + 3_599_999))
            if t_close >= now_ms:
                continue
            c = float(b["c"])
            if math.isfinite(c) and c > 0.0:
                pts[t_open] = c
        if len(pts) >= min_history_hours:
            s = pd.Series(pts).sort_index()
            closed_series[sym] = s

    if len(closed_series) < 12:
        raise ValueError(
            f"Insufficient eligible coins with >= {min_history_hours}h closed history: {len(closed_series)}"
        )

    df_raw = pd.DataFrame(closed_series).sort_index()
    # Keep coins that have valid close at the very latest closed bar and >= min_history_hours non-null bars
    latest_ok = df_raw.iloc[-1].notna()
    enough_hist = df_raw.notna().sum(axis=0) >= min_history_hours
    keep_cols = sorted(df_raw.columns[latest_ok & enough_hist].tolist())
    if len(keep_cols) < 12:
        raise ValueError(f"Insufficient coins valid at latest closed bar: {len(keep_cols)}")

    df = df_raw[keep_cols]
    valid = df.notna().to_numpy(dtype=bool)
    C = df.ffill().bfill().to_numpy(dtype=np.float64)
    idx = pd.to_datetime(df.index.to_numpy(dtype=np.int64), unit="ms", utc=True)
    return idx, keep_cols, C, valid


def compute_signals_and_targets(
    candles_by_sym: dict[str, list[dict[str, Any]]],
    cur_longs: list[str],
    cur_shorts: list[str],
    cfg: dict[str, Any],
    now_ms: int,
    update_cs: bool = True,
) -> TargetPlan:
    uni_cfg = cfg["universe"]
    cs_cfg = cfg["engine_cs"]
    ts_cfg = cfg["engine_ts"]
    ex_cfg = cfg["execution"]

    idx, syms, C, valid = _align_closed_panel(
        candles_by_sym,
        now_ms=now_ms,
        min_history_hours=int(uni_cfg["min_history_hours"]),
    )
    T, N = C.shape
    last_bar_ms = int(idx[-1].value // 1_000_000)

    # Hourly returns & 7d EWMA annualized volatility (clipped [25%, 400%])
    ret1h = np.zeros_like(C)
    ret1h[1:] = np.where(valid[:-1] & valid[1:], C[1:] / np.maximum(C[:-1], 1e-12) - 1.0, 0.0)
    ret1h = np.clip(ret1h, -0.5, 0.5)

    df_r = pd.DataFrame(ret1h, index=idx, columns=syms)
    vol_7d = df_r.ewm(span=168, min_periods=24).std().to_numpy(dtype=np.float64) * math.sqrt(8760.0)
    vol_7d = np.clip(np.nan_to_num(vol_7d, nan=0.80), 0.25, 4.0)
    df_c = pd.DataFrame(C, index=idx, columns=syms)
    df_v = pd.DataFrame(vol_7d, index=idx, columns=syms)

    # ------------------------------------------------------------------
    # Engine A: Cross-Sectional Multi-Horizon Risk-Adjusted Momentum
    # ------------------------------------------------------------------
    horizons = [int(h) for h in cs_cfg["horizons_hours"]]
    enter_k = int(cs_cfg["enter_k"])
    hold_k = max(int(cs_cfg["hold_k"]), enter_k)
    cs_weight = float(cs_cfg["weight"]) if cs_cfg.get("enabled", True) else 0.0

    # Compute cross-sectional Z-score at latest closed bar `T - 1`
    z_sum = np.zeros(N, dtype=np.float64)
    for h in horizons:
        if T <= h:
            raise ValueError(f"Candle history {T} <= horizon {h}")
        r_h = (C[-1] / np.maximum(C[-1 - h], 1e-12) - 1.0) / (vol_7d[-1] * math.sqrt(h / 8760.0))
        mu = float(np.mean(r_h))
        sd = float(np.std(r_h))
        z = np.clip((r_h - mu) / (sd if sd > 1e-9 else 1.0), -3.0, 3.0)
        z_sum += z
    cs_score = z_sum / max(len(horizons), 1)
    sym_to_j = {s: j for j, s in enumerate(syms)}

    if update_cs or (not cur_longs and not cur_shorts):
        asc = np.argsort(cs_score)
        desc = asc[::-1]
        top_keep = {syms[j] for j in desc[:hold_k]}
        bot_keep = {syms[j] for j in asc[:hold_k]}

        new_longs = [s for s in cur_longs if s in top_keep and s in sym_to_j]
        for j in desc:
            if len(new_longs) >= enter_k:
                break
            s = syms[j]
            if s not in new_longs:
                new_longs.append(s)

        new_shorts = [s for s in cur_shorts if s in bot_keep and s in sym_to_j and s not in new_longs]
        for j in asc:
            if len(new_shorts) >= enter_k:
                break
            s = syms[j]
            if s not in new_shorts and s not in new_longs:
                new_shorts.append(s)
        new_longs = new_longs[:enter_k]
        new_shorts = new_shorts[:enter_k]
    else:
        # Keep existing hysteresis basket intact on non-CS rebalance hours (e.g., 12:00 UTC),
        # dropping any delisted/missing symbol cleanly.
        new_longs = [s for s in cur_longs if s in sym_to_j]
        new_shorts = [s for s in cur_shorts if s in sym_to_j and s not in new_longs]

    w_cs_arr = np.zeros(N, dtype=np.float64)
    if cs_weight > 0.0 and new_longs and new_shorts:
        li = [sym_to_j[s] for s in new_longs]
        si = [sym_to_j[s] for s in new_shorts]
        wl = 1.0 / np.maximum(vol_7d[-1, li], 0.25)
        ws = 1.0 / np.maximum(vol_7d[-1, si], 0.25)
        # Unit-gross (0.5 long + 0.5 short) before multiplying by cs_weight
        w_cs_arr[li] = 0.5 * (wl / float(np.sum(wl)))
        w_cs_arr[si] = -0.5 * (ws / float(np.sum(ws)))

    # ------------------------------------------------------------------
    # Engine B: Multi-Horizon Carver EWMAC Time-Series Trend CTA
    # ------------------------------------------------------------------
    ts_weight = float(ts_cfg["weight"]) if ts_cfg.get("enabled", True) else 0.0
    pairs = [(int(a), int(b)) for a, b in ts_cfg["ewma_pairs_hours"]]
    ts_target_vol = float(ts_cfg["target_ann_vol"])
    pvol_span = int(ts_cfg["port_vol_span_hours"])
    ts_gross_cap = float(ts_cfg["gross_cap"])

    sig_sum = np.zeros((T, N), dtype=np.float64)
    for fast_h, slow_h in pairs:
        ef = df_c.ewm(span=fast_h, adjust=False).mean().to_numpy(dtype=np.float64)
        es = df_c.ewm(span=slow_h, adjust=False).mean().to_numpy(dtype=np.float64)
        raw = (ef - es) / (C * (vol_7d / math.sqrt(8760.0)) * math.sqrt(slow_h))
        sig_sum += np.tanh(raw * 1.2)
    ts_sig_mat = sig_sum / max(len(pairs), 1)

    w_ts_arr = np.zeros(N, dtype=np.float64)
    if ts_weight > 0.0:
        n_act = np.maximum(np.sum(valid, axis=1, keepdims=True), 1.0)
        base_w = (ts_sig_mat / n_act) * (1.0 / vol_7d)
        base_w[~valid] = 0.0
        # Causal 1-bar-lagged unscaled portfolio hourly return for realized vol targeting
        port_r = np.zeros(T, dtype=np.float64)
        port_r[1:] = np.sum(base_w[:-1] * ret1h[1:], axis=1)
        pvol_series = pd.Series(port_r).ewm(span=pvol_span, min_periods=72).std().to_numpy(dtype=np.float64) * math.sqrt(8760.0)
        cur_pvol = float(np.clip(np.nan_to_num(pvol_series[-1], nan=0.05), 0.02, 2.0))
        scale = float(np.clip(ts_target_vol / cur_pvol, 0.2, 12.0))
        w_ts_raw = base_w[-1] * scale
        ts_gross = float(np.sum(np.abs(w_ts_raw)))
        if ts_gross > ts_gross_cap and ts_gross > 1e-9:
            w_ts_raw *= (ts_gross_cap / ts_gross)
        w_ts_arr = w_ts_raw

    # ------------------------------------------------------------------
    # Internal Netting & Portfolio Leverage Cap
    # ------------------------------------------------------------------
    w_net_arr = cs_weight * w_cs_arr + ts_weight * w_ts_arr
    max_gross = float(ex_cfg["max_total_gross_lev"])
    gross = float(np.sum(np.abs(w_net_arr)))
    if gross > max_gross and gross > 1e-9:
        w_net_arr *= (max_gross / gross)
        gross = max_gross
    net_lev = float(np.sum(w_net_arr))

    return TargetPlan(
        last_closed_bar_ms=last_bar_ms,
        eligible_symbols=syms,
        new_longs=new_longs,
        new_shorts=new_shorts,
        w_cs={syms[j]: float(cs_weight * w_cs_arr[j]) for j in range(N) if abs(cs_weight * w_cs_arr[j]) > 1e-6},
        w_ts={syms[j]: float(ts_weight * w_ts_arr[j]) for j in range(N) if abs(ts_weight * w_ts_arr[j]) > 1e-6},
        w_net={syms[j]: float(w_net_arr[j]) for j in range(N) if abs(w_net_arr[j]) > 1e-6},
        cs_scores={syms[j]: float(cs_score[j]) for j in range(N)},
        ts_signals={syms[j]: float(ts_sig_mat[-1, j]) for j in range(N)},
        vol_7d={syms[j]: float(vol_7d[-1, j]) for j in range(N)},
        last_close={syms[j]: float(C[-1, j]) for j in range(N)},
        gross_lev=gross,
        net_lev=net_lev,
        cs_updated=update_cs,
    )
