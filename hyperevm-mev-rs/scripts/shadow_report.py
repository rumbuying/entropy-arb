#!/usr/bin/env python3
"""Stage 0 Shadow Telemetry Analyzer for hyperevm-mev-rs."""
import json, sys
from collections import Counter, defaultdict
from pathlib import Path

LOG_PATH = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("/root/code/entropy/hyperevm-mev-rs/logs/shadow_opportunities.jsonl")
BORROWERS_PATH = Path("/root/code/entropy/hyperevm-mev-rs/data/borrowers.json")

if not LOG_PATH.exists():
    print(f"No shadow log found at {LOG_PATH}")
    sys.exit(0)

opens = []
closed = []
summaries = []
liqs = []

with LOG_PATH.open() as f:
    for line in f:
        line = line.strip()
        if not line:
            continue
        try:
            rec = json.loads(line)
        except Exception:
            continue
        ev = rec.get("event")
        if ev == "OPP_OPEN":
            opens.append(rec)
        elif ev == "OPP_CLOSED":
            closed.append(rec)
        elif ev == "KPI_SUMMARY":
            summaries.append(rec)
        elif ev in ("B_LIQ_READY", "B_LIQ_WATCH"):
            liqs.append(rec)

print(f"=== HyperEVM Stage 0 Shadow Report ({LOG_PATH.name}) ===")
if summaries:
    t0, t1 = summaries[0].get("ts_iso", "?"), summaries[-1].get("ts_iso", "?")
    total_blks = sum(s.get("win_blocks", 0) for s in summaries)
    rpc_errs = sum(s.get("rpc_errors", 0) for s in summaries)
    p50s = [s["rpc_p50_ms"] for s in summaries if s.get("rpc_p50_ms")]
    avg_p50 = sum(p50s) / len(p50s) if p50s else 0.0
    print(f"Window: {t0} -> {t1} ({len(summaries)} min-summaries, {total_blks} blocks, rpc_p50_avg={avg_p50:.1f}ms, rpc_errs={rpc_errs})")
    for k in ("top_a1_net_bps", "top_a2_net_bps", "top_a3_ws_net_bps", "top_a3_pc_net_bps"):
        vals = [s[k] for s in summaries if s.get(k) is not None]
        if vals:
            vals.sort()
            print(f"  {k:20s}: p50={vals[len(vals)//2]:+.1f}bp  max={vals[-1]:+.1f}bp")

by_kind = Counter(o.get("kind") for o in opens)
print(f"\nProfitable Opportunities Opened: {len(opens)}  breakdown={dict(by_kind)}")
if closed:
    multi = sum(1 for c in closed if c.get("block_span", 1) >= 2)
    avg_span = sum(c.get("block_span", 1) for c in closed) / len(closed)
    total_peak_usd = sum(c.get("peak_net_usd", 0.0) for c in closed)
    print(f"Closed Routes: {len(closed)} | Multi-block survival (>=2 blks): {multi}/{len(closed)} ({100*multi/len(closed):.1f}%) | Avg span={avg_span:.2f} blks | Sum peak USD=${total_peak_usd:.2f}")
    top_routes = defaultdict(lambda: [0, 0.0, 0.0])
    for c in closed:
        rk = c.get("route_key", "?")
        top_routes[rk][0] += 1
        top_routes[rk][1] += c.get("peak_net_usd", 0.0)
        top_routes[rk][2] = max(top_routes[rk][2], c.get("peak_net_bps", 0.0))
    print("\nTop 10 Routes by Cumulative Peak Shadow USD:")
    for rk, (cnt, usd, mx_bps) in sorted(top_routes.items(), key=lambda x: -x[1][1])[:10]:
        print(f"  {cnt:4d}x | sum=${usd:7.2f} | max={mx_bps:+6.1f}bp | {rk}")

print(f"\nTrack B Lending Events: {len(liqs)} (READY={sum(1 for l in liqs if l.get('event')=='B_LIQ_READY')}, WATCH={sum(1 for l in liqs if l.get('event')=='B_LIQ_WATCH')})")
if BORROWERS_PATH.exists():
    b = json.loads(BORROWERS_PATH.read_text())
    for proto, info in b.get("protocols", {}).items():
        print(f"  {proto:10s}: {len(info.get('borrowers', []))} borrowers indexed (backfill_blk={info.get('backfill_block')} -> head_blk={info.get('head_block')})")
