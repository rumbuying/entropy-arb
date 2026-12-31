#!/usr/bin/env python3
"""Offline cashflow accounting reconciliation & A/B/C/D/E counterfactual replay for Mode A Carry.

Implements CARRY_BASIS_PLAN.md §02, §07 & §08 with zero external dependencies (Python 3.11 stdlib):
  1. `diff-trades`: Replays `logs/trades.jsonl` into the exact §02 per-leg cashflow ledger,
     comparing legacy bps-approximated closes against exact cashflow accounting and flagging
     estimated fees/funding and unmatched/pre-window closes.
  2. `evaluate-groups`: Replays `logs/basis_events.jsonl` & `logs/basis_ledger.jsonl` across
     Groups A (Baseline), B (Partial Sizing), C (Exit Timing), D (Entry Filter), and E (Combined)
     with rolling lookahead isolation, shared-pool margin-hour time integral primary metric,
     missing-exit-quote stress valuation, and trading-day block-bootstrap 95% CI.
"""
from __future__ import annotations

import argparse
import gzip
import json
import math
import random
import statistics
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterator
from zoneinfo import ZoneInfo

CST_TZ = ZoneInfo("Asia/Shanghai")


def canonical_pool(venue: str) -> str:
    if venue in ("hl-main", "entropy-io", "hl-xyz"):
        return "hl_unified"
    return venue


def ts_us_to_cst_day(ts_us: int) -> str:
    return datetime.fromtimestamp(ts_us / 1e6, tz=CST_TZ).strftime("%Y-%m-%d")


def resolve_jsonl_paths(paths: list[Path], default_prefix: str = "basis_events") -> list[Path]:
    """Expand files or directories into chronologically ordered `.jsonl` / `.jsonl.gz` paths."""
    resolved: list[Path] = []
    for p in paths:
        if p.is_dir():
            active_name = f"{default_prefix}.jsonl"
            archives = sorted(
                [
                    c
                    for c in p.iterdir()
                    if c.is_file()
                    and c.name != active_name
                    and c.name.startswith(f"{default_prefix}.")
                    and (c.name.endswith(".jsonl.gz") or c.name.endswith(".jsonl"))
                ],
                key=lambda x: x.name,
            )
            active = p / active_name
            resolved.extend(archives)
            if active.exists():
                resolved.append(active)
        elif p.exists():
            resolved.append(p)
    return resolved


def iter_jsonl_files(paths: list[Path]) -> Iterator[dict[str, Any]]:
    """Stream JSON objects transparently across `.jsonl` and `.jsonl.gz` shards."""
    for path in paths:
        opener = gzip.open if path.suffix == ".gz" else open
        with opener(path, "rt", encoding="utf-8", errors="replace") as fh:
            for ln in fh:
                ln = ln.strip()
                if not ln:
                    continue
                try:
                    yield json.loads(ln)
                except json.JSONDecodeError:
                    continue


def summarize_basis_events(paths: list[Path]) -> dict[str, Any]:
    """Aggregate observation coverage & signals across active and gzip-archived event shards."""
    files = resolve_jsonl_paths(paths, default_prefix="basis_events")
    kinds: Counter[str] = Counter()
    exit_actions: Counter[str] = Counter()
    exit_tiers: Counter[str] = Counter()
    exit_wait_reasons: Counter[str] = Counter()
    entry_actions: Counter[str] = Counter()
    forecast_states: Counter[str] = Counter()
    pos_ids: set[str] = set()
    rec_pos_ids: set[str] = set()
    days: set[str] = set()
    first_ts: int | None = None
    last_ts: int | None = None

    for row in iter_jsonl_files(files):
        k = str(row.get("event_kind") or "unknown")
        kinds[k] += 1
        t = int(row.get("ts_us") or 0)
        if t > 0:
            first_ts = t if first_ts is None else min(first_ts, t)
            last_ts = t if last_ts is None else max(last_ts, t)
            days.add(ts_us_to_cst_day(t))
        pid = row.get("position_id")
        if pid:
            pos_ids.add(str(pid))
        res = (row.get("payload") or {}).get("result") or {}
        if k == "exit_observation":
            fc = res.get("forecast") or {}
            forecast_states[str(fc.get("status") or "unknown")] += 1
            dec = res.get("decision") or {}
            act = str(dec.get("action") or "unknown")
            exit_actions[act] += 1
            if act == "recommend_reduce":
                exit_tiers[str(dec.get("tier_label") or "unknown")] += 1
                if pid:
                    rec_pos_ids.add(str(pid))
            else:
                reason = str(dec.get("reason") or "unknown").split(" {")[0]
                exit_wait_reasons[reason] += 1
        elif k == "entry_observation":
            sa = res.get("shadow_action") or {}
            entry_actions[str(sa.get("action") or "unknown")] += 1

    span_h = ((last_ts - first_ts) / 3.6e9) if (first_ts and last_ts and last_ts > first_ts) else 0.0
    return {
        "files_read": [str(f) for f in files],
        "span_hours": round(span_h, 3),
        "days_covered": sorted(days),
        "unique_position_cycles": len(pos_ids),
        "recommended_position_cycles": len(rec_pos_ids),
        "event_kinds": dict(kinds),
        "forecast_states": dict(forecast_states),
        "exit_actions": dict(exit_actions),
        "exit_tiers": dict(exit_tiers),
        "exit_wait_reasons_top10": exit_wait_reasons.most_common(10),
        "entry_actions": dict(entry_actions),
    }


@dataclass
class OpenLot:
    symbol: str
    short_venue: str
    long_venue: str
    qty: float = 0.0
    s0_sum: float = 0.0
    l0_sum: float = 0.0
    unamortized_open_fee_usd: float = 0.0
    opened_ts_us: int = 0
    open_count: int = 0

    @property
    def s0(self) -> float:
        return self.s0_sum / self.qty if self.qty > 1e-12 else 0.0

    @property
    def l0(self) -> float:
        return self.l0_sum / self.qty if self.qty > 1e-12 else 0.0


def replay_trades_jsonl(
    trades_path: Path,
    *,
    since_cst: str | None = None,
    until_cst: str | None = None,
) -> dict[str, Any]:
    """Replay `logs/trades.jsonl` into §02 exact cashflow ledger and produce old-vs-new diff report."""
    rows: list[dict[str, Any]] = []
    if trades_path.exists():
        for raw in trades_path.read_text("utf-8", errors="replace").splitlines():
            raw = raw.strip()
            if not raw:
                continue
            try:
                rows.append(json.loads(raw))
            except json.JSONDecodeError:
                continue

    # Deterministic chronological sort (stable under out-of-order log lines)
    rows.sort(key=lambda r: (int(r.get("ts_us") or 0), str(r.get("symbol") or ""), str(r.get("hedge_err") or "")))

    open_lots: dict[tuple[str, str, str], OpenLot] = {}
    matched_closes: list[dict[str, Any]] = []
    unmatched_closes: list[dict[str, Any]] = []
    seen_trade_keys: set[tuple] = set()
    duplicates_skipped = 0

    for r in rows:
        if not r.get("hedge_ok"):
            continue
        tag = str(r.get("hedge_err") or "")
        if not (tag.startswith("CARRY_OPEN") or tag.startswith("CARRY_CLOSE")):
            continue
        ts_us = int(r.get("ts_us") or 0)
        sym = str(r.get("symbol") or "").upper()
        sv = str(r.get("maker_venue") or "")
        lv = str(r.get("hedge_venue") or "")
        qty = float(r.get("qty") or 0.0)
        s_px = float(r.get("maker_px") or 0.0)
        l_px = float(r.get("hedge_px") or 0.0)
        fee_s = float(r.get("maker_fee_usd") or 0.0)
        fee_l = float(r.get("hedge_fee_usd") or 0.0)
        if qty <= 1e-12 or s_px <= 0.0 or l_px <= 0.0:
            continue

        dedup_key = (ts_us, sym, sv, lv, tag, round(qty, 8), round(s_px, 8), round(l_px, 8))
        if dedup_key in seen_trade_keys:
            duplicates_skipped += 1
            continue
        seen_trade_keys.add(dedup_key)

        key = (sym, sv, lv)
        if tag.startswith("CARRY_OPEN"):
            lot = open_lots.get(key)
            if lot is None or lot.qty <= 1e-9:
                lot = OpenLot(symbol=sym, short_venue=sv, long_venue=lv, opened_ts_us=ts_us)
                open_lots[key] = lot
            lot.qty += qty
            lot.s0_sum += qty * s_px
            lot.l0_sum += qty * l_px
            lot.unamortized_open_fee_usd += fee_s + fee_l
            lot.open_count += 1
            continue

        # CARRY_CLOSE
        day_cst = ts_us_to_cst_day(ts_us)
        in_window = True
        if since_cst and day_cst < since_cst:
            in_window = False
        if until_cst and day_cst > until_cst:
            in_window = False

        legacy_funding = float(r.get("realized_funding_usd") or 0.0)
        legacy_basis_net = float(r.get("realized_basis_net_usd") or 0.0)
        legacy_total = float(r.get("realized_pnl_usd") or (legacy_funding + legacy_basis_net))

        lot = open_lots.get(key)
        if lot is None or lot.qty <= 1e-9:
            if in_window:
                unmatched_closes.append({
                    "ts_us": ts_us,
                    "day_cst": day_cst,
                    "symbol": sym,
                    "short_venue": sv,
                    "long_venue": lv,
                    "qty": qty,
                    "reason": tag,
                    "status": "cost_basis_unknown",
                    "legacy_basis_net_usd": legacy_basis_net,
                    "legacy_funding_usd": legacy_funding,
                    "legacy_total_usd": legacy_total,
                })
            continue

        matched_q = min(qty, lot.qty)
        rem_q = max(0.0, lot.qty - matched_q)
        is_final = rem_q <= 1e-9
        frac = 1.0 if is_final else min(1.0, max(0.0, matched_q / lot.qty))

        s0 = lot.s0
        l0 = lot.l0
        alloc_open_fee = lot.unamortized_open_fee_usd * frac
        close_fee = fee_s + fee_l

        # Exact §02 cashflow formula
        gross_basis = matched_q * ((s0 - s_px) + (l_px - l0))
        net_basis = gross_basis - alloc_open_fee - close_fee
        net_total = net_basis + legacy_funding
        open_ref_ntl = matched_q * 0.5 * (s0 + l0)
        display_bps = (net_total / open_ref_ntl * 10_000.0) if open_ref_ntl > 1e-12 else 0.0

        # Consume lot
        lot.qty = rem_q
        lot.s0_sum = rem_q * s0 if not is_final else 0.0
        lot.l0_sum = rem_q * l0 if not is_final else 0.0
        lot.unamortized_open_fee_usd = 0.0 if is_final else (lot.unamortized_open_fee_usd - alloc_open_fee)
        if is_final:
            open_lots.pop(key, None)

        if not in_window:
            continue

        matched_closes.append({
            "ts_us": ts_us,
            "day_cst": day_cst,
            "symbol": sym,
            "short_venue": sv,
            "long_venue": lv,
            "qty": matched_q,
            "unmatched_excess_qty": max(0.0, qty - matched_q),
            "s0": s0,
            "l0": l0,
            "s1": s_px,
            "l1": l_px,
            "gross_basis_usd": gross_basis,
            "allocated_open_fee_usd": alloc_open_fee,
            "close_fee_usd": close_fee,
            "total_fee_usd": alloc_open_fee + close_fee,
            "ledger_basis_net_usd": net_basis,
            "legacy_basis_net_usd": legacy_basis_net,
            "basis_diff_usd": net_basis - legacy_basis_net,
            "funding_usd": legacy_funding,
            "ledger_total_usd": net_total,
            "legacy_total_usd": legacy_total,
            "total_diff_usd": net_total - legacy_total,
            "display_bps": display_bps,
            "fee_source": "estimated",
            "funding_source": "estimated",
            "tag": tag,
        })

    by_symbol: dict[str, dict[str, Any]] = {}
    for c in matched_closes:
        sb = by_symbol.setdefault(
            c["symbol"],
            {
                "closes": 0,
                "gross_basis_usd": 0.0,
                "total_fee_usd": 0.0,
                "ledger_basis_net_usd": 0.0,
                "legacy_basis_net_usd": 0.0,
                "basis_diff_usd": 0.0,
                "funding_usd": 0.0,
                "ledger_total_usd": 0.0,
                "legacy_total_usd": 0.0,
            },
        )
        sb["closes"] += 1
        sb["gross_basis_usd"] += c["gross_basis_usd"]
        sb["total_fee_usd"] += c["total_fee_usd"]
        sb["ledger_basis_net_usd"] += c["ledger_basis_net_usd"]
        sb["legacy_basis_net_usd"] += c["legacy_basis_net_usd"]
        sb["basis_diff_usd"] += c["basis_diff_usd"]
        sb["funding_usd"] += c["funding_usd"]
        sb["ledger_total_usd"] += c["ledger_total_usd"]
        sb["legacy_total_usd"] += c["legacy_total_usd"]

    totals = {
        "matched_close_count": len(matched_closes),
        "unmatched_close_count": len(unmatched_closes),
        "duplicates_skipped": duplicates_skipped,
        "still_open_lot_count": len(open_lots),
        "gross_basis_usd": sum(c["gross_basis_usd"] for c in matched_closes),
        "total_fee_usd": sum(c["total_fee_usd"] for c in matched_closes),
        "ledger_basis_net_usd": sum(c["ledger_basis_net_usd"] for c in matched_closes),
        "legacy_basis_net_usd": sum(c["legacy_basis_net_usd"] for c in matched_closes),
        "basis_diff_usd": sum(c["basis_diff_usd"] for c in matched_closes),
        "funding_usd": sum(c["funding_usd"] for c in matched_closes),
        "ledger_total_usd": sum(c["ledger_total_usd"] for c in matched_closes),
        "legacy_total_usd": sum(c["legacy_total_usd"] for c in matched_closes),
        "total_diff_usd": sum(c["total_diff_usd"] for c in matched_closes),
        "fee_source_note": "trades.jsonl records estimated fee_usd from venue fee rates; exchange actuals replace estimates when reconciled",
        "funding_source_note": "trades.jsonl records estimated accrued funding; retain estimated label until matched to exchange funding flows",
    }

    return {
        "totals": totals,
        "by_symbol": by_symbol,
        "matched_closes": matched_closes,
        "unmatched_closes": unmatched_closes,
    }


def compute_shared_pool_margin_hours(
    intervals: list[dict[str, Any]],
) -> float:
    """Compute pool-level time integral of occupied margin USD-hours (shared pool counted once, §07).

    Each interval: `{start_ts_us, end_ts_us, short_venue, long_venue, margin_short_usd, margin_long_usd}`.
    Uses sweep-line integration so overlapping positions on the same canonical pool add their
    margins while distinct pools integrate cleanly without double-counting shared unified equity.
    """
    events: list[tuple[int, str, float]] = []
    for iv in intervals:
        s_ts = int(iv["start_ts_us"])
        e_ts = int(iv["end_ts_us"])
        if e_ts <= s_ts:
            continue
        p_s = canonical_pool(str(iv["short_venue"]))
        p_l = canonical_pool(str(iv["long_venue"]))
        m_s = max(0.0, float(iv.get("margin_short_usd") or 0.0))
        m_l = max(0.0, float(iv.get("margin_long_usd") or 0.0))
        if p_s == p_l:
            # Shared pool (e.g. hl-xyz <-> entropy-io): single pool entry consuming combined IM!
            events.append((s_ts, p_s, +(m_s + m_l)))
            events.append((e_ts, p_s, -(m_s + m_l)))
        else:
            events.append((s_ts, p_s, +m_s))
            events.append((e_ts, p_s, -m_s))
            events.append((s_ts, p_l, +m_l))
            events.append((e_ts, p_l, -m_l))
    if not events:
        return 0.0
    events.sort(key=lambda x: x[0])
    cur_pool_margin: dict[str, float] = defaultdict(float)
    total_usd_hours = 0.0
    prev_ts = events[0][0]
    for ts, pool, delta in events:
        if ts > prev_ts:
            dt_hours = (ts - prev_ts) / 3_600_000_000.0
            active_margin = sum(max(0.0, v) for v in cur_pool_margin.values())
            total_usd_hours += active_margin * dt_hours
            prev_ts = ts
        cur_pool_margin[pool] = max(0.0, cur_pool_margin[pool] + delta)
    return total_usd_hours


def day_block_bootstrap_ci(
    day_metrics_cand: dict[str, tuple[float, float]],
    day_metrics_base: dict[str, tuple[float, float]],
    *,
    n_boot: int = 2000,
    seed: int = 20261229,
) -> dict[str, Any]:
    """Trading-day block bootstrap for primary metric difference (`cand - base`) 95% CI (§08).

    Each dict maps `day_cst -> (net_pnl_usd, margin_usd_hours)`.
    """
    days = sorted(set(day_metrics_cand.keys()) | set(day_metrics_base.keys()))
    if len(days) < 2:
        return {
            "days": len(days),
            "point_diff": 0.0,
            "ci95_low": None,
            "ci95_high": None,
            "passes_gate": False,
            "note": "need >= 2 trading days (recommend >= 14 days for live review)",
        }

    def ratio(pairs: list[tuple[float, float]]) -> float:
        pnl = sum(p for p, _ in pairs)
        mh = sum(m for _, m in pairs)
        return (pnl / mh) if mh > 1e-12 else 0.0

    point_cand = ratio([day_metrics_cand.get(d, (0.0, 0.0)) for d in days])
    point_base = ratio([day_metrics_base.get(d, (0.0, 0.0)) for d in days])
    point_diff = point_cand - point_base

    rng = random.Random(seed)
    diffs: list[float] = []
    n = len(days)
    for _ in range(n_boot):
        sample_days = [days[rng.randrange(n)] for _ in range(n)]
        rc = ratio([day_metrics_cand.get(d, (0.0, 0.0)) for d in sample_days])
        rb = ratio([day_metrics_base.get(d, (0.0, 0.0)) for d in sample_days])
        diffs.append(rc - rb)
    diffs.sort()
    lo_idx = int(0.025 * (n_boot - 1))
    hi_idx = int(0.975 * (n_boot - 1))
    ci_lo = diffs[lo_idx]
    ci_hi = diffs[hi_idx]
    return {
        "days": n,
        "point_cand": point_cand,
        "point_base": point_base,
        "point_diff": point_diff,
        "ci95_low": ci_lo,
        "ci95_high": ci_hi,
        "passes_gate": ci_lo > 0.0 and n >= 14,
    }


def evaluate_counterfactual_groups(
    cycles: list[dict[str, Any]],
    *,
    train_frac: float = 0.5,
    stress_missing_quote_bps: float = -25.0,
) -> dict[str, Any]:
    """Evaluate Groups A/B/C/D/E on a shared set of independent position cycles (§07 & §08).

    Strictly isolates rolling train/validation boundaries (excludes cycles spanning split),
    retains cycles missing exit quotes under explicit stress valuation (never deletes/zeroes!),
    and reports conservative vs optimistic maker bounds + day-block bootstrap 95% CI.
    """
    ordered = sorted(cycles, key=lambda c: int(c.get("open_ts_us") or 0))
    if not ordered:
        return {"validation_cycles": 0, "groups": {}, "gate_ready": False}

    split_idx = max(0, min(len(ordered) - 1, int(len(ordered) * train_frac)))
    boundary_ts_us = int(ordered[split_idx].get("open_ts_us") or 0)

    # Strict lookahead isolation: exclude any cycle that opened before boundary and closed after boundary!
    val_cycles = [
        c for c in ordered
        if int(c.get("open_ts_us") or 0) >= boundary_ts_us
    ]
    excluded_spanning = sum(
        1 for c in ordered
        if int(c.get("open_ts_us") or 0) < boundary_ts_us < int(c.get("close_ts_us") or 0)
    )

    def score_group(name: str, mode: str) -> dict[str, Any]:
        # mode: "A" baseline, "B" partial sizing, "C" exit timing, "D" entry filter, "E" combined
        net_conservative = 0.0
        net_optimistic = 0.0
        missing_quote_count = 0
        missing_quote_stress_usd = 0.0
        equity_curve = [0.0]
        peak = 0.0
        max_dd = 0.0
        unhedged_durations_s: list[float] = []
        wait_secs: list[float] = []
        prot_exits = 0
        rejected_ops = 0
        intervals: list[dict[str, Any]] = []
        day_buckets: dict[str, list[tuple[float, float]]] = defaultdict(list)
        by_venue: dict[str, float] = defaultdict(float)

        for c in val_cycles:
            notional = float(c.get("notional_usd") or 0.0)
            entry_pass = bool(c.get("second_score_p75_positive", True))
            if mode in ("D", "E") and not entry_pass:
                rejected_ops += 1
                continue

            has_exit_quote = bool(c.get("has_exit_quote", True))
            base_pnl = float(c.get("baseline_net_pnl_usd") or 0.0)
            partial_delta = float(c.get("partial_sizing_delta_usd") or 0.0)
            timing_delta = float(c.get("exit_timing_delta_usd") or 0.0)
            maker_fill_prob_cons = float(c.get("maker_fill_prob_conservative", 0.0))
            maker_fill_prob_opt = float(c.get("maker_fill_prob_optimistic", 1.0))

            if not has_exit_quote:
                # Never drop or zero out missing-exit-quote positions: track under stress valuation!
                missing_quote_count += 1
                stress_pnl = notional * (stress_missing_quote_bps / 1e4)
                missing_quote_stress_usd += stress_pnl
                pnl_cons = stress_pnl
                pnl_opt = stress_pnl
            else:
                extra = 0.0
                if mode == "B":
                    extra = partial_delta
                elif mode == "C":
                    extra = timing_delta
                elif mode == "E":
                    extra = partial_delta + timing_delta
                pnl_cons = base_pnl + extra * max(0.0, min(1.0, maker_fill_prob_cons if mode != "A" else 1.0))
                pnl_opt = base_pnl + extra * max(0.0, min(1.0, maker_fill_prob_opt if mode != "A" else 1.0))

            net_conservative += pnl_cons
            net_optimistic += pnl_opt
            cur_eq = equity_curve[-1] + pnl_cons
            equity_curve.append(cur_eq)
            peak = max(peak, cur_eq)
            max_dd = max(max_dd, peak - cur_eq)

            if c.get("is_protection_exit"):
                prot_exits += 1
            unhedged_durations_s.append(float(c.get("unhedged_duration_sec") or 0.0))
            wait_secs.append(float(c.get("first_signal_to_fill_sec") or 0.0))

            open_ts = int(c.get("open_ts_us") or 0)
            close_ts = int(c.get("close_ts_us") or (open_ts + 3_600_000_000))
            m_s = float(c.get("margin_short_usd") or (notional * 0.25))
            m_l = float(c.get("margin_long_usd") or (notional * 0.25))
            iv = {
                "start_ts_us": open_ts,
                "end_ts_us": close_ts,
                "short_venue": c.get("short_venue", "hl-main"),
                "long_venue": c.get("long_venue", "lighter-main"),
                "margin_short_usd": m_s,
                "margin_long_usd": m_l,
            }
            intervals.append(iv)
            mh_single = compute_shared_pool_margin_hours([iv])
            day_cst = ts_us_to_cst_day(open_ts)
            day_buckets[day_cst].append((pnl_cons, mh_single))
            by_venue[f"{iv['short_venue']}->{iv['long_venue']}"] += pnl_cons

        margin_hours = compute_shared_pool_margin_hours(intervals)
        primary_cons = (net_conservative / margin_hours) if margin_hours > 1e-12 else 0.0
        primary_opt = (net_optimistic / margin_hours) if margin_hours > 1e-12 else 0.0
        day_agg = {
            d: (sum(p for p, _ in items), sum(m for _, m in items))
            for d, items in day_buckets.items()
        }
        unhedged_durations_s.sort()
        wait_secs.sort()
        p95_unhedged = unhedged_durations_s[int(0.95 * (len(unhedged_durations_s) - 1))] if unhedged_durations_s else 0.0
        p50_wait = statistics.median(wait_secs) if wait_secs else 0.0

        return {
            "group": name,
            "cycles_taken": len(val_cycles) - rejected_ops,
            "rejected_opportunities": rejected_ops,
            "net_pnl_conservative_usd": round(net_conservative, 6),
            "net_pnl_optimistic_usd": round(net_optimistic, 6),
            "margin_usd_hours": round(margin_hours, 4),
            "primary_metric_conservative": primary_cons,
            "primary_metric_optimistic": primary_opt,
            "max_drawdown_usd": round(max_dd, 6),
            "protection_exit_rate": (prot_exits / max(1, len(val_cycles) - rejected_ops)),
            "unhedged_duration_p95_sec": round(p95_unhedged, 3),
            "first_signal_to_fill_p50_sec": round(p50_wait, 3),
            "missing_exit_quote_count": missing_quote_count,
            "missing_exit_quote_stress_usd": round(missing_quote_stress_usd, 6),
            "by_venue_pair_usd": {k: round(v, 4) for k, v in sorted(by_venue.items())},
            "_day_agg": day_agg,
        }

    groups = {
        "A_baseline": score_group("A_baseline", "A"),
        "B_partial_sizing": score_group("B_partial_sizing", "B"),
        "C_exit_timing": score_group("C_exit_timing", "C"),
        "D_entry_filter": score_group("D_entry_filter", "D"),
        "E_combined": score_group("E_combined", "E"),
    }
    base_days = groups["A_baseline"]["_day_agg"]
    bootstraps: dict[str, Any] = {}
    for k, g in groups.items():
        if k != "A_baseline":
            bootstraps[k] = day_block_bootstrap_ci(g["_day_agg"], base_days)
        g.pop("_day_agg", None)

    unique_days = len({ts_us_to_cst_day(int(c.get("open_ts_us") or 0)) for c in val_cycles})
    gate_ready = len(val_cycles) >= 100 and unique_days >= 14
    return {
        "validation_cycles": len(val_cycles),
        "excluded_spanning_cycles": excluded_spanning,
        "validation_days": unique_days,
        "gate_ready": gate_ready,
        "groups": groups,
        "bootstrap_vs_baseline": bootstraps,
    }


def render_diff_markdown(report: dict[str, Any]) -> str:
    t = report["totals"]
    lines = [
        "# Mode A Carry Old-vs-New Cashflow Accounting Diff",
        "",
        f"- Matched closes: **{t['matched_close_count']}** (unmatched/pre-window: {t['unmatched_close_count']}, duplicates skipped: {t['duplicates_skipped']}, still open lots: {t['still_open_lot_count']})",
        f"- Gross basis PnL (exact §02): **${t['gross_basis_usd']:+.6f}**",
        f"- Total recorded fees (`{t['fee_source_note']}`): **-${t['total_fee_usd']:.6f}**",
        f"- Net basis (new cashflow ledger): **${t['ledger_basis_net_usd']:+.6f}** vs legacy **${t['legacy_basis_net_usd']:+.6f}** (diff **${t['basis_diff_usd']:+.6f}**)",
        f"- Funding (estimated): **${t['funding_usd']:+.6f}**",
        f"- Total net PnL (new ledger): **${t['ledger_total_usd']:+.6f}** vs legacy **${t['legacy_total_usd']:+.6f}** (diff **${t['total_diff_usd']:+.6f}**)",
        "",
        "## Per-Symbol Summary",
        "",
        "| Symbol | Closes | Gross Basis ($) | Fees ($) | Ledger Net Basis ($) | Legacy Net Basis ($) | Diff ($) | Est Funding ($) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for sym, sb in sorted(report["by_symbol"].items(), key=lambda kv: abs(kv[1]["basis_diff_usd"]), reverse=True):
        lines.append(
            f"| {sym} | {sb['closes']} | {sb['gross_basis_usd']:+.4f} | {sb['total_fee_usd']:.4f} "
            f"| {sb['ledger_basis_net_usd']:+.4f} | {sb['legacy_basis_net_usd']:+.4f} "
            f"| {sb['basis_diff_usd']:+.4f} | {sb['funding_usd']:+.4f} |"
        )
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Mode A Carry cashflow reconciliation & A/B/C/D/E replay harness")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_diff = sub.add_parser("diff-trades", help="Replay trades.jsonl and output old-vs-new accounting diff table")
    p_diff.add_argument("--trades", type=Path, default=Path("logs/trades.jsonl"))
    p_diff.add_argument("--since", type=str, default=None, help="Inclusive CST start date YYYY-MM-DD")
    p_diff.add_argument("--until", type=str, default=None, help="Inclusive CST end date YYYY-MM-DD")
    p_diff.add_argument("--json-out", type=Path, default=None)

    p_eval = sub.add_parser("evaluate-groups", help="Evaluate A/B/C/D/E groups from cycle JSONL / JSONL.GZ")
    p_eval.add_argument("--cycles", type=Path, nargs="+", required=True)
    p_eval.add_argument("--json-out", type=Path, default=None)

    p_sum = sub.add_parser("summarize-events", help="Summarize basis_events*.jsonl(.gz) observation coverage")
    p_sum.add_argument("--events", type=Path, nargs="+", default=[Path("logs")])
    p_sum.add_argument("--json-out", type=Path, default=None)

    args = ap.parse_args(argv)
    if args.cmd == "diff-trades":
        rep = replay_trades_jsonl(args.trades, since_cst=args.since, until_cst=args.until)
        if args.json_out:
            args.json_out.write_text(json.dumps(rep, indent=2, ensure_ascii=False), encoding="utf-8")
        print(render_diff_markdown(rep))
        return 0
    if args.cmd == "evaluate-groups":
        files = resolve_jsonl_paths(args.cycles, default_prefix="basis_cycles")
        cycles = list(iter_jsonl_files(files))
        rep = evaluate_counterfactual_groups(cycles)
        txt = json.dumps(rep, indent=2, ensure_ascii=False)
        if args.json_out:
            args.json_out.write_text(txt, encoding="utf-8")
        print(txt)
        return 0
    if args.cmd == "summarize-events":
        rep = summarize_basis_events(args.events)
        txt = json.dumps(rep, indent=2, ensure_ascii=False)
        if args.json_out:
            args.json_out.write_text(txt, encoding="utf-8")
        print(txt)
        return 0
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
