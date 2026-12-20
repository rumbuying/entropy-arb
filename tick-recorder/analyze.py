#!/usr/bin/env python3
"""Offline Microstructure Analyzer for Entropy `tick-recorder` archives.

Produces the 3 quantitative P2 validation reports from `data/ticks-*.jsonl.gz`:
  1. Isolated Liquidation / Wick Reversion (post-wick 5s/15s/30s/60s reversion bps & win rate)
  2. Funding Settlement Ex-Dividend Drop (T-3m -> T+0m -> T+3m basis drop vs funding payout)
  3. US Equity RWA Cross-Venue Mispricing across Closed (Weekend) / Extended / Regular sessions
"""
from __future__ import annotations

import argparse
import gzip
import json
import statistics
import zlib
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path

DATA_DIR = Path(__file__).resolve().parent / "data"
EQUITIES = {"NVDA", "AAPL", "MU", "SNDK", "SOXL", "META", "TSLA", "SPY", "QQQ"}


def load_records(paths: list[Path]):
    for p in sorted(paths):
        try:
            with gzip.open(p, "rt", encoding="utf-8") as fh:
                for line in fh:
                    line = line.strip()
                    if not line:
                        continue
                    try:
                        yield json.loads(line)
                    except json.JSONDecodeError:
                        continue
        except (EOFError, zlib.error, OSError):
            continue


def norm_mid(venue: str, bbo: list[float], usdt: float, usdg_bp: float) -> float:
    m = 0.5 * (bbo[0] + bbo[1])
    if venue == "popdex":
        return m * usdt
    if venue == "lighter-rh":
        return m * (1.0 + usdg_bp / 1e4)
    return m


def analyze(paths: list[Path], wick_min_bp: float = 25.0) -> None:
    snaps: list[dict] = []
    funds: list[dict] = []
    wick_evts: list[dict] = []

    for rec in load_records(paths):
        k = rec.get("k")
        if k == "snap":
            snaps.append(rec)
        elif k == "fund":
            funds.append(rec)
        elif k == "evt":
            wick_evts.append(rec)

    print(f"=== Loaded {len(paths)} file(s): {len(snaps)} snaps, {len(funds)} fundings, {len(wick_evts)} wick events ===\n")
    if not snaps:
        print("No snapshots yet. Let tick-recorder run first.")
        return

    # Build time-indexed lookup per (sym, venue) from snapshots
    ts_list = [s["t"] for s in snaps]

    def find_snap_after(t_ms: int, delta_ms: int) -> dict | None:
        target = t_ms + delta_ms
        # binary search
        lo, hi = 0, len(ts_list) - 1
        while lo < hi:
            mid = (lo + hi) // 2
            if ts_list[mid] < target:
                lo = mid + 1
            else:
                hi = mid
        if lo < len(snaps) and abs(snaps[lo]["t"] - target) <= 5000:
            return snaps[lo]
        return None

    # ---------------- REPORT 1: ISOLATED WICK / LIQUIDATION REVERSION ----------------
    print(f"--- REPORT 1: Isolated DEX Wick / Liquidation Reversion (|dev| >= {wick_min_bp:.0f} bp, |Binance 1s| < 5 bp) ---")
    # Deduplicate wick clusters per (venue, sym) with 60s cooldown
    last_cluster: dict[tuple[str, str], int] = {}
    wick_stats: dict[tuple[str, str], list[tuple[float, float, float]]] = defaultdict(list)
    for ev in wick_evts:
        dev = float(ev.get("dev_bp") or 0.0)
        ldr = abs(float(ev.get("ldr_1s_bp") or 0.0))
        if abs(dev) < wick_min_bp or ldr >= 5.0:
            continue
        key = (ev["v"], ev["sym"])
        t0 = ev["t"]
        if t0 - last_cluster.get(key, 0) < 60_000:
            continue
        last_cluster[key] = t0
        s15 = find_snap_after(t0, 15_000)
        s60 = find_snap_after(t0, 60_000)
        if not s15 or not s60:
            continue
        def _dev_at(sp: dict) -> float | None:
            b = (sp.get("b") or {}).get(ev["sym"]) or {}
            if ev["v"] not in b or "binance-f" not in b:
                return None
            fx = sp.get("fx") or {}
            m_v = norm_mid(ev["v"], b[ev["v"]], fx.get("usdt", 1.0), fx.get("usdg_bp", 0.0))
            m_bf = 0.5 * (b["binance-f"][0] + b["binance-f"][1])
            return (m_v / m_bf - 1.0) * 1e4 if m_bf > 0 else None
        d15 = _dev_at(s15)
        d60 = _dev_at(s60)
        if d15 is not None and d60 is not None:
            sign = 1.0 if dev > 0 else -1.0
            rev15 = sign * (dev - d15)
            rev60 = sign * (dev - d60)
            wick_stats[key].append((abs(dev), rev15, rev60))

    if not wick_stats:
        print("  (no isolated wick clusters recorded yet)\n")
    else:
        for (v, sym), rows in sorted(wick_stats.items(), key=lambda x: -len(x[1])):
            n = len(rows)
            avg_dev = statistics.mean(r[0] for r in rows)
            avg_r15 = statistics.mean(r[1] for r in rows)
            avg_r60 = statistics.mean(r[2] for r in rows)
            win60 = sum(1 for r in rows if r[2] > 6.0) / n * 100.0
            print(f"  {v:12s} {sym:8s}: n={n:3d}  avg_|dev|={avg_dev:5.1f}bp  rev_15s={avg_r15:+5.1f}bp  rev_60s={avg_r60:+5.1f}bp  win(>6bp)={win60:4.0f}%")
        print()

    # ---------------- REPORT 2: FUNDING SETTLEMENT EX-DIVIDEND DROP ----------------
    print("--- REPORT 2: Hourly Funding Settlement Basis Shift (T-2m -> T+2m) ---")
    # Group snapshots around UTC minute 58 and minute 2
    pre_hr: dict[tuple[str, str, str, str], list[float]] = defaultdict(list)   # (hour_key, sym, v1, v2)
    post_hr: dict[tuple[str, str, str, str], list[float]] = defaultdict(list)
    for sp in snaps:
        dt = datetime.fromtimestamp(sp["t"] / 1000.0, tz=timezone.utc)
        if dt.minute not in (58, 59, 1, 2):
            continue
        # Normalize hour key to the settlement hour boundary
        hr_ts = (sp["t"] // 3_600_000 + (1 if dt.minute >= 58 else 0)) * 3600
        hr_key = datetime.fromtimestamp(hr_ts, tz=timezone.utc).strftime("%Y-%m-%dT%H:00")
        fx = sp.get("fx") or {}
        usdt, usdg = fx.get("usdt", 1.0), fx.get("usdg_bp", 0.0)
        for sym, vmap in (sp.get("b") or {}).items():
            if sym in EQUITIES:
                continue
            for v1, v2 in (("hl-main", "lighter-main"), ("arcus", "lighter-main"), ("popdex", "lighter-main"), ("bulk", "lighter-main")):
                if v1 in vmap and v2 in vmap:
                    m1 = norm_mid(v1, vmap[v1], usdt, usdg)
                    m2 = norm_mid(v2, vmap[v2], usdt, usdg)
                    if m1 > 0 and m2 > 0:
                        bps = (m1 / m2 - 1.0) * 1e4
                        if dt.minute >= 58:
                            pre_hr[(hr_key, sym, v1, v2)].append(bps)
                        else:
                            post_hr[(hr_key, sym, v1, v2)].append(bps)

    shifts: dict[tuple[str, str, str], list[float]] = defaultdict(list)
    for key, pre_vals in pre_hr.items():
        if key in post_hr:
            _, sym, v1, v2 = key
            shifts[(sym, v1, v2)].append(statistics.mean(post_hr[key]) - statistics.mean(pre_vals))
    if not shifts:
        print("  (no full hourly settlement crossings recorded yet)\n")
    else:
        for (sym, v1, v2), vals in sorted(shifts.items(), key=lambda x: -abs(statistics.mean(x[1])))[:12]:
            print(f"  {sym:8s} {v1:10s}-{v2:12s}: n={len(vals):2d}  avg_shift={statistics.mean(vals):+5.2f}bp  std={statistics.pstdev(vals):4.2f}bp")
        print()

    # ---------------- REPORT 3: US EQUITY RWA CROSS-VENUE MISPRICING ----------------
    print("--- REPORT 3: US Equity RWA Cross-Venue Basis by Session (USDG-stripped) ---")
    rwa_basis: dict[tuple[str, str, str, str], list[float]] = defaultdict(list)  # (sess, sym, v1, v2)
    for sp in snaps:
        sess = sp.get("sess", "unknown")
        fx = sp.get("fx") or {}
        usdt, usdg = fx.get("usdt", 1.0), fx.get("usdg_bp", 0.0)
        for sym in EQUITIES:
            vmap = (sp.get("b") or {}).get(sym) or {}
            for v1, v2 in (("arcus", "hl-io"), ("arcus", "lighter-rh"), ("bulk", "arcus"), ("bulk", "hl-io")):
                if v1 in vmap and v2 in vmap:
                    m1 = norm_mid(v1, vmap[v1], usdt, usdg)
                    m2 = norm_mid(v2, vmap[v2], usdt, usdg)
                    if m1 > 0 and m2 > 0:
                        rwa_basis[(sess, sym, v1, v2)].append((m1 / m2 - 1.0) * 1e4)

    if not rwa_basis:
        print("  (no US equity RWA overlaps recorded yet)")
    else:
        for (sess, sym, v1, v2), vals in sorted(rwa_basis.items()):
            if len(vals) < 5:
                continue
            print(
                f"  [{sess:8s}] {sym:5s} {v1:6s}-{v2:10s}: n={len(vals):5d}  "
                f"mean={statistics.mean(vals):+6.1f}bp  p5={sorted(vals)[int(len(vals)*0.05)]:+6.1f}bp  "
                f"p95={sorted(vals)[int(len(vals)*0.95)]:+6.1f}bp"
            )


def main() -> None:
    ap = argparse.ArgumentParser(description="Analyze Entropy tick-recorder archives")
    ap.add_argument("files", nargs="*", help="Specific ticks-*.jsonl.gz files (default: all in data/)")
    ap.add_argument("--wick-min-bp", type=float, default=25.0, help="Min deviation (bp) for wick report")
    args = ap.parse_args()
    paths = [Path(f) for f in args.files] if args.files else sorted(DATA_DIR.glob("ticks-*.jsonl.gz"))
    if not paths:
        print(f"No archive files found in {DATA_DIR}")
        return
    analyze(paths, wick_min_bp=args.wick_min_bp)


if __name__ == "__main__":
    main()
