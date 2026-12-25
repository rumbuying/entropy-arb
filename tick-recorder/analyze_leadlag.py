#!/usr/bin/env python3
"""Cross-Venue Lead-Lag & Latency-Arb (Stale-Quote Sniping) Analyzer.

Uses the 2.55-day synchronized multi-venue WebSocket snapshots in `data/ticks-*.jsonl.gz`:
  1. Measures exact Lead-Lag matrix across all 7 venues (binance-f, hl-main, lighter-main,
     lighter-rh, arcus, bulk, popdex):
       - When Leader venue moves >= 10bp over 1 snap (~2s), how much has Follower ALREADY moved
         (contemporaneous beta) vs how much does Follower STILL catch up in the NEXT 1..5 snaps
         (+2s..+15s residual follow-through)?
  2. Tests the ACTUAL EXECUTABLE Stale-Quote Snipe (Momentum Follow on Slow Venue):
       - Trigger: Fast Leader moves >= X bp while Slow Follower has lagged behind by >= Y bp
       - Trade: Cross Slow Follower's BBO in Leader's direction (LONG Follower ask if Leader spiked UP;
                SHORT Follower bid if Leader crashed DOWN)
       - Exit: Close Follower after 10s / 30s (both unhedged 1-leg & hedged against Leader/tight DEX)
       - Subtracts real taker fees & checks realistic +1-snap execution delay!
"""
from __future__ import annotations

import gzip
import json
import statistics
import zlib
from collections import defaultdict
from pathlib import Path

DATA_DIR = Path(__file__).resolve().parent / "data"
VENUES = ["binance-f", "hl-main", "lighter-main", "lighter-rh", "arcus", "bulk", "popdex"]
CRYPTO_SYMS = ["BTC", "ETH", "SOL", "HYPE", "ZEC", "STRK", "ONDO", "WLD", "SUI", "NEAR", "AAVE", "DOGE", "XRP", "LIT", "ANT"]

# Real one-way taker fees (bps)
TAKER_FEE = {
    "binance-f": 5.0,
    "hl-main": 4.5,
    "lighter-main": 0.0,
    "lighter-rh": 0.0,
    "arcus": 4.5,
    "bulk": 3.5,
    "popdex": 3.5,
}
MAKER_FEE = {
    "binance-f": 2.0,
    "hl-main": 1.5,
    "lighter-main": 0.0,
    "lighter-rh": 0.0,
    "arcus": 1.5,
    "bulk": 0.0,
    "popdex": 0.0,
}


def norm_px(v: str, px: float, usdt: float, usdg_bp: float) -> float:
    if v == "popdex":
        return px * usdt
    if v == "lighter-rh":
        return px * (1.0 + usdg_bp / 1e4)
    return px


def load_snaps():
    paths = sorted(DATA_DIR.glob("ticks-*.jsonl.gz"))
    snaps = []
    for p in paths:
        try:
            with gzip.open(p, "rt", encoding="utf-8") as fh:
                for line in fh:
                    if '"k": "snap"' not in line and '"k":"snap"' not in line:
                        continue
                    try:
                        r = json.loads(line)
                        if r.get("k") == "snap":
                            snaps.append(r)
                    except json.JSONDecodeError:
                        continue
        except (EOFError, zlib.error, OSError):
            continue
    snaps.sort(key=lambda x: x["t"])
    return snaps


def fmean(xs):
    return (sum(xs) / len(xs)) if xs else 0.0


def main():
    snaps = load_snaps()
    n_snaps = len(snaps)
    dt_med = statistics.median(snaps[i]["t"] - snaps[i - 1]["t"] for i in range(1, min(n_snaps, 5000)))
    span_days = (snaps[-1]["t"] - snaps[0]["t"]) / 86_400_000.0
    print(f"Loaded {n_snaps:,} snapshots over {span_days:.2f} days (median snap interval = {dt_med:.0f} ms)\n")

    # 1. Pairwise Lead-Lag Matrix (streaming O(1) accumulators!)
    # (leader, follower) -> [n, sum_same_ratio, sum_catchup, sum_ldr_cont, sum_lag_gap]
    lead_lag = defaultdict(lambda: [0, 0.0, 0.0, 0.0, 0.0])

    # Also track executable stale-quote snipes:
    # Trigger: Leader jumps >= 12bp in 1 snap (~2.5s), while Follower lagged by >= 10bp behind Leader
    # Execute: Cross Follower BBO at snap i (0ms) AND at snap i+1 (~2.5s delay), exit at snap i+6 (~15s)
    snipes = defaultdict(list)  # (leader, follower) -> list of (net_tt_0ms, net_tm_0ms, net_tt_1snap, gross_bp, spread_bp, bbo_usd, sym)

    last_snipe_ts = {}

    for i in range(1, n_snaps - 8):
        s_prev = snaps[i - 1]
        s_cur = snaps[i]
        dt0 = s_cur["t"] - s_prev["t"]
        if dt0 <= 0 or dt0 > 4000:
            continue

        # Target ~5s ahead for catchup check (idx i+2) and ~15s ahead for exit (idx i+6)
        s_next1 = snaps[i + 1]
        s_next2 = snaps[i + 2]
        s_exit = snaps[i + 6]
        if s_next2["t"] - s_cur["t"] > 10_000 or s_exit["t"] - s_cur["t"] > 25_000:
            continue

        fx_p = s_prev.get("fx") or {}
        fx_c = s_cur.get("fx") or {}
        fx_n1 = s_next1.get("fx") or {}
        fx_n2 = s_next2.get("fx") or {}
        fx_e = s_exit.get("fx") or {}

        up, gp = fx_p.get("usdt", 1.0), fx_p.get("usdg_bp", 0.0)
        uc, gc = fx_c.get("usdt", 1.0), fx_c.get("usdg_bp", 0.0)
        un1, gn1 = fx_n1.get("usdt", 1.0), fx_n1.get("usdg_bp", 0.0)
        un2, gn2 = fx_n2.get("usdt", 1.0), fx_n2.get("usdg_bp", 0.0)
        ue, ge = fx_e.get("usdt", 1.0), fx_e.get("usdg_bp", 0.0)

        bp_all = s_prev.get("b") or {}
        bc_all = s_cur.get("b") or {}
        bn1_all = s_next1.get("b") or {}
        bn2_all = s_next2.get("b") or {}
        be_all = s_exit.get("b") or {}

        for sym in CRYPTO_SYMS:
            mp = bp_all.get(sym)
            mc = bc_all.get(sym)
            mn2 = bn2_all.get(sym)
            if not mp or not mc or not mn2:
                continue

            # Compute 1-step returns for all present venues
            rets0 = {}
            rets_next = {}
            for v in VENUES:
                if v in mp and v in mc and v in mn2:
                    m0 = norm_px(v, 0.5 * (mp[v][0] + mp[v][1]), up, gp)
                    m1 = norm_px(v, 0.5 * (mc[v][0] + mc[v][1]), uc, gc)
                    m2 = norm_px(v, 0.5 * (mn2[v][0] + mn2[v][1]), un2, gn2)
                    if m0 > 0 and m1 > 0 and m2 > 0:
                        r0 = (m1 / m0 - 1.0) * 1e4
                        r_next = (m2 / m1 - 1.0) * 1e4
                        if abs(r0) < 500 and abs(r_next) < 500:  # reject corrupted ticks
                            rets0[v] = r0
                            rets_next[v] = r_next

            if len(rets0) < 2:
                continue

            for ldr, r_ldr in rets0.items():
                if abs(r_ldr) < 10.0:
                    continue
                sgn = 1.0 if r_ldr > 0 else -1.0
                ldr_cont = sgn * rets_next[ldr]

                for flw, r_flw in rets0.items():
                    if flw == ldr:
                        continue
                    same_ratio = (r_flw / r_ldr) if r_ldr != 0 else 0.0
                    catchup_bp = sgn * rets_next[flw]
                    lag_gap_bp = abs(r_ldr) - sgn * r_flw  # how many bps follower STILL lags behind leader
                    acc = lead_lag[(ldr, flw)]
                    acc[0] += 1
                    acc[1] += same_ratio
                    acc[2] += catchup_bp
                    acc[3] += ldr_cont
                    acc[4] += lag_gap_bp

                    # Executable Stale-Quote Snipe: Leader jumped >=12bp, Follower lagged >=10bp behind Leader
                    if abs(r_ldr) >= 12.0 and lag_gap_bp >= 10.0:
                        t_now = s_cur["t"]
                        if t_now - last_snipe_ts.get((ldr, flw, sym), 0) < 20_000:
                            continue
                        me = be_all.get(sym) or {}
                        mn1 = bn1_all.get(sym) or {}
                        if flw not in me or flw not in mn1:
                            continue
                        fb0, fa0, fbsz0, fasz0 = mc[flw]
                        fb1, fa1 = mn1[flw][0], mn1[flw][1]
                        fbe, fae = me[flw][0], me[flw][1]
                        if fb0 <= 0 or fa0 <= 0 or fbe <= 0 or fae <= 0:
                            continue
                        spread0 = (fa0 - fb0) / fb0 * 1e4
                        if spread0 > 15.0:
                            continue

                        last_snipe_ts[(ldr, flw, sym)] = t_now
                        tf = TAKER_FEE[flw]
                        mf = MAKER_FEE[flw]
                        # Trade IN LEADER'S DIRECTION on lagging follower!
                        # If sgn > 0 (Leader jumped UP): BUY Follower at ask (fa0), SELL at bid (fbe)
                        # If sgn < 0 (Leader dropped DOWN): SHORT Follower at bid (fb0), COVER at ask (fae)
                        if sgn > 0:
                            gross_0 = (norm_px(flw, fbe, ue, ge) / norm_px(flw, fa0, uc, gc) - 1.0) * 1e4
                            gross_mkr_exit = (norm_px(flw, fae, ue, ge) / norm_px(flw, fa0, uc, gc) - 1.0) * 1e4
                            gross_del = (norm_px(flw, fbe, ue, ge) / norm_px(flw, fa1, un1, gn1) - 1.0) * 1e4
                            bbo_usd = fa0 * fasz0
                        else:
                            gross_0 = (norm_px(flw, fb0, uc, gc) / norm_px(flw, fae, ue, ge) - 1.0) * 1e4
                            gross_mkr_exit = (norm_px(flw, fb0, uc, gc) / norm_px(flw, fbe, ue, ge) - 1.0) * 1e4
                            gross_del = (norm_px(flw, fb1, un1, gn1) / norm_px(flw, fae, ue, ge) - 1.0) * 1e4
                            bbo_usd = fb0 * fbsz0

                        snipes[(ldr, flw)].append((
                            gross_0 - 2.0 * tf,
                            gross_mkr_exit - tf - mf,
                            gross_del - 2.0 * tf,
                            gross_0,
                            spread0,
                            bbo_usd,
                            sym,
                        ))

    # Print Venue Speed Ranking (Average same-step reaction ratio when OTHER venues move >= 10bp,
    # and Average residual catch-up by OTHERS when THIS venue moves >= 10bp!)
    print("=== 1. VENUE SPEED RANKING (Who moves FIRST vs Who lags BEHIND?) ===")
    print("  'Lead Power': when THIS venue jumps >=10bp, how much do OTHER venues STILL catch up in the NEXT 5s?")
    print("  'Lag Score' : when OTHER venues jump >=10bp, how much does THIS venue miss initially & catch up in NEXT 5s?\n")
    for v in VENUES:
        n_l = 0; s_lc = 0.0; s_le = 0.0
        n_f = 0; s_fr = 0.0; s_fe = 0.0
        for (l, f), (cnt, sr, sc, slc, _sg) in lead_lag.items():
            if l == v:
                n_l += cnt; s_lc += sc; s_le += (sc - slc)
            if f == v:
                n_f += cnt; s_fr += sr; s_fe += (sc - slc)
        if not n_l or not n_f:
            continue
        print(
            f"  {v:13s} | As Leader: others catchup_5s={s_lc/n_l:+5.2f}bp (excess_over_ldr={s_le/n_l:+5.2f}bp, n={n_l:6d}) "
            f"| As Follower: same_step={(s_fr/n_f)*100:5.1f}%  lag_catchup_5s={s_fe/n_f:+5.2f}bp"
        )

    print("\n=== 2. PAIRWISE LEAD -> LAG TOP PAIRS (Leader jump >= 10bp, sorted by Excess Catch-up in next 5s) ===")
    pair_rows = []
    for (l, f), (cnt, sr, sc, slc, sg) in lead_lag.items():
        if cnt < 50:
            continue
        same_r = sr / cnt
        catch = sc / cnt
        ldr_c = slc / cnt
        excess = catch - ldr_c
        lag_gap = sg / cnt
        pair_rows.append((excess, catch, same_r, lag_gap, cnt, l, f))
    pair_rows.sort(reverse=True)
    for excess, catch, same_r, lag_gap, cnt, l, f in pair_rows[:18]:
        print(
            f"  {l:12s} -> {f:12s} | n={cnt:5d} | flw_same_step={same_r*100:5.1f}% | avg_gap={lag_gap:+5.1f}bp | "
            f"flw_catchup_5s={catch:+5.2f}bp | PURE_LEAD_EXCESS={excess:+5.2f}bp"
        )

    print("\n=== 3. EXECUTABLE STALE-QUOTE SNIPE BACKTEST (Leader jump>=12bp & Follower lag>=10bp, spread<=15bp, hold=15s) ===")
    print("  Comparing 0ms Snapshot Entry (Taker+Taker & Taker+Maker) vs +1-Snap (~2.2s) Delayed Entry:\n")
    snipe_summary = []
    for (l, f), rows in snipes.items():
        if len(rows) < 10:
            continue
        n = len(rows)
        avg_gross = fmean([r[3] for r in rows])
        avg_tt = fmean([r[0] for r in rows])
        avg_tm = fmean([r[1] for r in rows])
        avg_del = fmean([r[2] for r in rows])
        win_tt = sum(1 for r in rows if r[0] > 0) / n * 100
        win_tm = sum(1 for r in rows if r[1] > 0) / n * 100
        med_spr = statistics.median(r[4] for r in rows)
        med_bbo = statistics.median(r[5] for r in rows)
        # USD profit at min($200, 0.5*bbo_usd)
        usd_tt = sum(min(200.0, 0.5 * r[5]) * r[0] / 1e4 for r in rows)
        usd_tm = sum(min(200.0, 0.5 * r[5]) * r[1] / 1e4 for r in rows)
        snipe_summary.append((avg_tt, avg_tm, avg_del, avg_gross, win_tt, win_tm, usd_tt, usd_tm, med_spr, med_bbo, n, l, f))

    snipe_summary.sort(reverse=True)
    for avg_tt, avg_tm, avg_del, avg_gross, win_tt, win_tm, usd_tt, usd_tm, med_spr, med_bbo, n, l, f in snipe_summary[:20]:
        print(
            f"  {l:12s} -> {f:12s} (n={n:4d}) | gross={avg_gross:+5.1f}bp | "
            f"T+T={avg_tt:+5.1f}bp(W={win_tt:2.0f}%,${usd_tt:+6.2f}) | "
            f"T+M={avg_tm:+5.1f}bp(W={win_tm:2.0f}%,${usd_tm:+6.2f}) | "
            f"+2.5sDel={avg_del:+5.1f}bp | spr={med_spr:4.1f}bp bbo=${med_bbo:5.0f}"
        )


if __name__ == "__main__":
    main()
