#!/usr/bin/env python3
"""Strict Executable PnL Backtest for Isolated DEX Wick Reversion.

Eliminates all naive mid-price / lookahead / thin-book illusions:
  1. Exact executable BBO crossing (SHORT at bid -> cover at ask; LONG at ask -> sell at bid)
  2. Real venue fee schedule (Taker+Taker, Taker+Maker, and Hedged Cross-DEX)
  3. Entry latency stress test: Event-tick (fast ~50-200ms) vs Next-Snap (+1s delayed)
  4. Pre-wick baseline check (`pre_dev_15s`) to distinguish true sudden wicks from structural basis
  5. Exact top-of-book depth cap (`min(target_usd, 0.5 * bbo_usd)`)
"""
from __future__ import annotations

import bisect
import gzip
import json
import statistics
import zlib
from collections import defaultdict
from pathlib import Path

DATA_DIR = Path(__file__).resolve().parent / "data"
EQUITIES = {"NVDA", "AAPL", "MU", "SNDK", "SOXL", "META", "TSLA", "SPY", "QQQ"}

# Real venue fees (one-way bps) matching perp-arb-rs
FEES = {
    "hl-main":      (1.5, 4.5),  # (maker, taker)
    "hl-io":        (0.0, 0.9),
    "lighter-main": (0.0, 0.0),
    "lighter-rh":   (0.0, 0.0),
    "arcus":        (1.5, 4.5),  # equities override below (0.0, 2.25)
    "bulk":         (0.0, 3.5),
    "popdex":       (0.0, 3.5),
}


def get_fee(venue: str, sym: str) -> tuple[float, float]:
    if venue == "arcus" and sym in EQUITIES:
        return (0.0, 2.25)
    return FEES.get(venue, (1.5, 4.5))


def norm_px(venue: str, px: float, usdt: float, usdg_bp: float) -> float:
    if venue == "popdex":
        return px * usdt
    if venue == "lighter-rh":
        return px * (1.0 + usdg_bp / 1e4)
    return px


def load_all():
    paths = sorted(DATA_DIR.glob("ticks-*.jsonl.gz"))
    snaps = []
    evts = []
    for p in paths:
        try:
            with gzip.open(p, "rt", encoding="utf-8") as fh:
                for line in fh:
                    if not line.strip():
                        continue
                    try:
                        r = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    k = r.get("k")
                    if k == "snap":
                        snaps.append(r)
                    elif k == "evt" and r.get("kind") == "wick":
                        evts.append(r)
        except (EOFError, zlib.error, OSError):
            continue
    snaps.sort(key=lambda x: x["t"])
    evts.sort(key=lambda x: x["t"])
    return paths, snaps, evts


def run_backtest(
    wick_min_bp: float = 25.0,
    max_ldr_1s_bp: float = 5.0,
    max_spread_bp: float = 15.0,
    target_notional_usd: float = 200.0,
    hold_sec: int = 30,
    cooldown_sec: int = 60,
):
    paths, snaps, evts = load_all()
    if not snaps:
        print("No snapshots loaded.")
        return

    t_start = snaps[0]["t"]
    t_end = snaps[-1]["t"]
    span_days = max((t_end - t_start) / 86_400_000.0, 0.01)
    ts_list = [s["t"] for s in snaps]

    print(f"Loaded {len(paths)} archives ({span_days:.2f} days): {len(snaps):,} snaps, {len(evts):,} raw wick events")
    print(f"Params: |dev|>={wick_min_bp}bp, |ldr_1s|<{max_ldr_1s_bp}bp, entry_spread<={max_spread_bp}bp, hold={hold_sec}s, target=${target_notional_usd:.0f}\n")

    def find_snap_near(target_ms: int, max_err_ms: int = 5000, after_only: bool = False):
        idx = bisect.bisect_left(ts_list, target_ms)
        candidates = []
        if idx < len(snaps):
            candidates.append(snaps[idx])
        if not after_only and idx > 0:
            candidates.append(snaps[idx - 1])
        best = None
        best_err = max_err_ms + 1
        for c in candidates:
            err = abs(c["t"] - target_ms)
            if err < best_err:
                best_err = err
                best = c
        return best

    def snap_dev_bp(sp: dict, venue: str, sym: str) -> float | None:
        bmap = (sp.get("b") or {}).get(sym) or {}
        if venue not in bmap or "binance-f" not in bmap:
            return None
        fx = sp.get("fx") or {}
        usdt, usdg = fx.get("usdt", 1.0), fx.get("usdg_bp", 0.0)
        vb = bmap[venue]
        bf = bmap["binance-f"]
        m_v = norm_px(venue, 0.5 * (vb[0] + vb[1]), usdt, usdg)
        m_bf = 0.5 * (bf[0] + bf[1])
        if m_bf <= 0 or m_v <= 0:
            return None
        return (m_v / m_bf - 1.0) * 1e4

    # Diagnostic 1: Why did analyze.py show huge reversion? Check pre_dev (-15s), evt dev, post_dev (+15s, +30s), AND Binance move vs DEX move!
    last_cluster: dict[tuple[str, str], int] = {}
    records = []

    for ev in evts:
        v = ev.get("v")
        sym = ev.get("sym")
        dev = float(ev.get("dev_bp") or 0.0)
        ldr = abs(float(ev.get("ldr_1s_bp") or 0.0))
        if not v or not sym or abs(dev) < wick_min_bp or ldr >= max_ldr_1s_bp:
            continue
        t0 = ev["t"]
        if t0 - last_cluster.get((v, sym), 0) < cooldown_sec * 1000:
            continue
        b_ev = ev.get("b")
        if not b_ev or len(b_ev) < 4 or b_ev[0] <= 0 or b_ev[1] <= 0:
            continue
        ev_bid, ev_ask, ev_bsz, ev_asz = b_ev[0], b_ev[1], b_ev[2], b_ev[3]
        ev_spread_bp = (ev_ask - ev_bid) / (0.5 * (ev_bid + ev_ask)) * 1e4
        if ev_spread_bp > max_spread_bp:
            continue

        sp_pre = find_snap_near(t0 - 15_000, 6000)
        sp_next = find_snap_near(t0 + 1000, 4000, after_only=True)
        sp_exit = find_snap_near(t0 + hold_sec * 1000, 5000)
        if not sp_exit:
            continue

        b_exit_map = (sp_exit.get("b") or {}).get(sym) or {}
        if v not in b_exit_map:
            continue
        ex_bid, ex_ask = b_exit_map[v][0], b_exit_map[v][1]
        if ex_bid <= 0 or ex_ask <= 0:
            continue

        last_cluster[(v, sym)] = t0

        # Pre-wick dev and Binance price change over hold_sec
        pre_dev = snap_dev_bp(sp_pre, v, sym) if sp_pre else None
        post_dev = snap_dev_bp(sp_exit, v, sym)
        ref_t0 = float(ev.get("ref") or 0.0)
        bf_exit = b_exit_map.get("binance-f")
        ref_exit = 0.5 * (bf_exit[0] + bf_exit[1]) if bf_exit else 0.0

        # Fade direction: dev > 0 => DEX is HIGH => SHORT DEX (-1); dev < 0 => DEX is LOW => LONG DEX (+1)
        side = -1 if dev > 0 else 1
        # Top-of-book depth available on the side we cross
        bbo_usd = (ev_bid * ev_bsz) if side == -1 else (ev_ask * ev_asz)
        fillable_usd = min(target_notional_usd, 0.5 * bbo_usd)

        maker_fee, taker_fee = get_fee(v, sym)

        # --- 1) Fast Event-Tick Entry (Single-Leg DEX) ---
        # Taker entry + Taker exit:
        if side == -1:  # SHORT at ev_bid, COVER at ex_ask
            gross_single_fast_bp = (ev_bid / ex_ask - 1.0) * 1e4
            gross_single_mkr_exit_bp = (ev_bid / ex_bid - 1.0) * 1e4  # if exit passively at bid
        else:  # LONG at ev_ask, SELL at ex_bid
            gross_single_fast_bp = (ex_bid / ev_ask - 1.0) * 1e4
            gross_single_mkr_exit_bp = (ex_ask / ev_ask - 1.0) * 1e4

        net_tt_fast_bp = gross_single_fast_bp - 2.0 * taker_fee
        net_tm_fast_bp = gross_single_mkr_exit_bp - taker_fee - maker_fee

        # Binance move in our fade direction over hold_sec (to see if DEX moved OR Binance caught up!)
        if ref_t0 > 0 and ref_exit > 0:
            # If side == -1 (short DEX, long ref), ref rising helps hedged, hurts unhedged? Wait:
            # DEX mid move:
            dex_mid0 = 0.5 * (ev_bid + ev_ask)
            dex_mid1 = 0.5 * (ex_bid + ex_ask)
            dex_move_in_fade_bp = side * (dex_mid1 / dex_mid0 - 1.0) * 1e4
            ref_move_in_fade_bp = side * (ref_exit / ref_t0 - 1.0) * 1e4
        else:
            dex_move_in_fade_bp = 0.0
            ref_move_in_fade_bp = 0.0

        # --- 2) Delayed Entry (+1s next snap, Single-Leg DEX Taker+Taker) ---
        net_tt_delay_bp = None
        if sp_next:
            b_n_map = (sp_next.get("b") or {}).get(sym) or {}
            if v in b_n_map:
                nb, na = b_n_map[v][0], b_n_map[v][1]
                if nb > 0 and na > 0:
                    g_del = ((nb / ex_ask - 1.0) * 1e4) if side == -1 else ((ex_bid / na - 1.0) * 1e4)
                    net_tt_delay_bp = g_del - 2.0 * taker_fee

        # --- 3) Hedged Cross-DEX Fade (Fade winking DEX + Hedge on tightest other DEX we trade!) ---
        # Find best hedge venue in our 6-pool stack present at both near-t0 (snap) and exit
        sp_entry = find_snap_near(t0, 2000)
        hedged_tt_bp = None
        hedge_venue_used = None
        if sp_entry:
            b_e_map = (sp_entry.get("b") or {}).get(sym) or {}
            fx0 = sp_entry.get("fx") or {}
            fx1 = sp_exit.get("fx") or {}
            u0, g0 = fx0.get("usdt", 1.0), fx0.get("usdg_bp", 0.0)
            u1, g1 = fx1.get("usdt", 1.0), fx1.get("usdg_bp", 0.0)
            # Pick lowest-fee liquid alternate venue in {lighter-main, bulk, hl-main, arcus}
            for hv in ("lighter-main", "bulk", "hl-main", "arcus"):
                if hv == v or hv not in b_e_map or hv not in b_exit_map:
                    continue
                hb0, ha0 = b_e_map[hv][0], b_e_map[hv][1]
                hb1, ha1 = b_exit_map[hv][0], b_exit_map[hv][1]
                if hb0 <= 0 or ha0 <= 0 or hb1 <= 0 or ha1 <= 0:
                    continue
                if (ha0 - hb0) / hb0 * 1e4 > 12.0:
                    continue
                _, h_taker = get_fee(hv, sym)
                # Normalize both legs to USD
                e_dex_in = norm_px(v, ev_bid if side == -1 else ev_ask, u0, g0)
                e_dex_out = norm_px(v, ex_ask if side == -1 else ex_bid, u1, g1)
                # Hedge leg is OPPOSITE side: if side == -1 (short DEX), hedge is LONG hv (buy at ha0, sell at hb1)
                if side == -1:
                    h_pnl_bp = (norm_px(hv, hb1, u1, g1) / norm_px(hv, ha0, u0, g0) - 1.0) * 1e4
                    d_pnl_bp = (e_dex_in / e_dex_out - 1.0) * 1e4
                else:
                    h_pnl_bp = (norm_px(hv, hb0, u0, g0) / norm_px(hv, ha1, u1, g1) - 1.0) * 1e4
                    d_pnl_bp = (e_dex_out / e_dex_in - 1.0) * 1e4
                hedged_tt_bp = d_pnl_bp + h_pnl_bp - 2.0 * taker_fee - 2.0 * h_taker
                hedge_venue_used = hv
                break

        records.append({
            "v": v,
            "sym": sym,
            "dev": dev,
            "pre_dev": pre_dev,
            "post_dev": post_dev,
            "ev_spread_bp": ev_spread_bp,
            "bbo_usd": bbo_usd,
            "fillable_usd": fillable_usd,
            "dex_move_bp": dex_move_in_fade_bp,
            "ref_move_bp": ref_move_in_fade_bp,
            "net_tt_fast_bp": net_tt_fast_bp,
            "net_tm_fast_bp": net_tm_fast_bp,
            "net_tt_delay_bp": net_tt_delay_bp,
            "hedged_tt_bp": hedged_tt_bp,
            "hedge_v": hedge_venue_used,
            "true_sudden": (pre_dev is not None and abs(dev - pre_dev) >= 15.0),
        })

    if not records:
        print("No qualifying trades after spread filter.")
        return

    print(f"=== OVERALL SUMMARY ({len(records)} deduped clusters across {span_days:.2f} days) ===")
    def summarize(label, subset):
        if not subset:
            print(f"  {label:38s}: n=0")
            return
        n = len(subset)
        avg_dex_mv = statistics.mean(r["dex_move_bp"] for r in subset)
        avg_ref_mv = statistics.mean(r["ref_move_bp"] for r in subset)
        avg_tt = statistics.mean(r["net_tt_fast_bp"] for r in subset)
        win_tt = sum(1 for r in subset if r["net_tt_fast_bp"] > 0) / n * 100
        pnl_tt_usd = sum(r["fillable_usd"] * r["net_tt_fast_bp"] / 1e4 for r in subset)

        del_rows = [r for r in subset if r["net_tt_delay_bp"] is not None]
        avg_del = statistics.mean(r["net_tt_delay_bp"] for r in del_rows) if del_rows else 0.0
        pnl_del_usd = sum(r["fillable_usd"] * r["net_tt_delay_bp"] / 1e4 for r in del_rows)

        hdg_rows = [r for r in subset if r["hedged_tt_bp"] is not None]
        avg_hdg = statistics.mean(r["hedged_tt_bp"] for r in hdg_rows) if hdg_rows else 0.0
        win_hdg = (sum(1 for r in hdg_rows if r["hedged_tt_bp"] > 0) / len(hdg_rows) * 100) if hdg_rows else 0.0
        pnl_hdg_usd = sum(r["fillable_usd"] * r["hedged_tt_bp"] / 1e4 for r in hdg_rows)

        med_bbo = statistics.median(r["bbo_usd"] for r in subset)
        print(
            f"  {label:38s}: n={n:4d} | dex_mv={avg_dex_mv:+5.1f}bp ref_mv={avg_ref_mv:+5.1f}bp | "
            f"1-leg Fast={avg_tt:+5.1f}bp(W={win_tt:2.0f}%,${pnl_tt_usd:+6.2f}) | "
            f"+1sDelay={avg_del:+5.1f}bp(${pnl_del_usd:+6.2f}) | "
            f"Hedged={avg_hdg:+5.1f}bp(W={win_hdg:2.0f}%,${pnl_hdg_usd:+6.2f}) | medBBO=${med_bbo:5.0f}"
        )

    summarize("ALL events (spread<=15bp)", records)
    summarize("ONLY True Sudden Wicks (|d_dev|>=15)", [r for r in records if r["true_sudden"]])
    summarize("ONLY Persistent Basis (|d_dev|<15)", [r for r in records if not r["true_sudden"]])
    summarize("EXCL PopDEX + True Sudden", [r for r in records if r["true_sudden"] and r["v"] != "popdex"])

    # Breakdown by venue (True Sudden only)
    print("\n=== BY VENUE (True Sudden Wicks: |dev - pre_dev_15s| >= 15bp) ===")
    by_v = defaultdict(list)
    for r in records:
        if r["true_sudden"]:
            by_v[r["v"]].append(r)
    for v, rows in sorted(by_v.items(), key=lambda x: -len(x[1])):
        summarize(f"venue={v}", rows)

    # Top (venue, sym) pairs by Hedged USD & 1-leg Fast USD
    print("\n=== TOP (VENUE, SYMBOL) PAIRS (True Sudden Wicks, n >= 3) ===")
    by_vs = defaultdict(list)
    for r in records:
        if r["true_sudden"]:
            by_vs[(r["v"], r["sym"])].append(r)
    for (v, sym), rows in sorted(by_vs.items(), key=lambda x: -len(x[1]))[:20]:
        if len(rows) < 3:
            continue
        summarize(f"{v:12s} {sym:6s}", rows)

    # Check direction & baseline bias of top symbols (why did STRK/ONDO fire so much?)
    print("\n=== DIAGNOSTIC: TOP 8 (VENUE, SYM) PRE-DEV vs EVT-DEV vs POST-DEV ===")
    all_vs = defaultdict(list)
    for r in records:
        all_vs[(r["v"], r["sym"])].append(r)
    for (v, sym), rows in sorted(all_vs.items(), key=lambda x: -len(x[1]))[:8]:
        pre_vals = [r["pre_dev"] for r in rows if r["pre_dev"] is not None]
        post_vals = [r["post_dev"] for r in rows if r["post_dev"] is not None]
        avg_pre = statistics.mean(pre_vals) if pre_vals else 0.0
        avg_ev = statistics.mean(r["dev"] for r in rows)
        avg_post = statistics.mean(post_vals) if post_vals else 0.0
        sudden_pct = sum(1 for r in rows if r["true_sudden"]) / len(rows) * 100
        print(
            f"  {v:12s} {sym:6s}: n={len(rows):3d} | sudden={sudden_pct:3.0f}% | "
            f"mean pre_dev={avg_pre:+6.1f}bp -> evt_dev={avg_ev:+6.1f}bp -> post_dev={avg_post:+6.1f}bp | "
            f"dex_mv={statistics.mean(r['dex_move_bp'] for r in rows):+5.1f}bp ref_mv={statistics.mean(r['ref_move_bp'] for r in rows):+5.1f}bp"
        )


if __name__ == "__main__":
    run_backtest()
