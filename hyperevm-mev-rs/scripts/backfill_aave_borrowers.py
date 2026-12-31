#!/usr/bin/env python3
"""Historical Aave V3 borrower backfill & active-debt Multicall3 verifier ($0 Alchemy CU).

Scans historical `Borrow` events on free public archive RPCs, filters discovered addresses via
Multicall3 `getUserAccountData` to keep only live-debt borrowers (`debt_usd >= min_debt_usd`),
and optionally atomically merges them into `data/borrowers_<chain>.json`.
"""
from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import sys
import threading
import time
from pathlib import Path

import requests

TOPIC_AAVE_V3_BORROW = "0xb3d084820fb1a9decffb176436bd02558d15fac9b0ddfed8c465bc7359d7dce0"
MULTICALL3 = "0xcA11bde05977b3631167028862bE2a173976CA11"
SEL_GET_USER_ACCOUNT_DATA = "bf92857c"
SEL_AGGREGATE3 = "82ad56cb"

CHAIN_PRESETS = {
    "base": {
        "protocol_name": "Base-AaveV3",
        "pool": "0xA238Dd80C259a72e81d7e4664a9801593F98d1c5",
        "rpc": "https://base.gateway.tenderly.co",
        "verify_rpc": "https://base-rpc.publicnode.com",
        "span": 10_000,
        "blocks_back": 38_005_000,  # back to ~25M (Jan 2025, ~2 years)
        "workers": 6,
        "rps": 5.5,
        "store": "data/borrowers_base.json",
    },
    "hyperevm": {
        "protocol_name": "HyperLend",
        "pool": "0x00A89d7a5A02160f20150EbEA7a2b5E4879A1A8b",
        "rpc": "https://rpc.hyperlend.finance",
        "verify_rpc": "https://rpc.hyperlend.finance",
        "span": 1_000_000,
        "blocks_back": 55_000_000,  # full HyperLend history back to genesis
        "workers": 1,
        "rps": 0.7,
        "store": "data/borrowers.json",
    },
    "arbitrum": {
        "protocol_name": "Arb-AaveV3",
        "pool": "0x794a61358D6845594F94dc1DB02A252b5b4814aD",
        "rpc": "https://arb1.arbitrum.io/rpc",
        "verify_rpc": "https://arb1.arbitrum.io/rpc",
        "span": 1_000_000,
        "blocks_back": 120_000_000,  # ~12 months at ~4 blk/s
        "workers": 4,
        "rps": 5.0,
        "store": "data/borrowers_arbitrum.json",
    },
    "polygon": {
        "protocol_name": "Poly-AaveV3",
        "pool": "0x794a61358D6845594F94dc1DB02A252b5b4814aD",
        "rpc": "https://polygon.gateway.tenderly.co",
        "verify_rpc": "https://polygon-bor-rpc.publicnode.com",
        "span": 100_000,
        "blocks_back": 35_000_000,  # back to ~64M (~2 years)
        "workers": 4,
        "rps": 4.5,
        "store": "data/borrowers_polygon.json",
    },
}


class RateLimiter:
    def __init__(self, rps: float):
        self._interval = 1.0 / max(rps, 0.1)
        self._lock = threading.Lock()
        self._next_ts = 0.0

    def wait(self) -> None:
        with self._lock:
            now = time.monotonic()
            if now < self._next_ts:
                delay = self._next_ts - now
                self._next_ts += self._interval
            else:
                delay = 0.0
                self._next_ts = now + self._interval
        if delay > 0:
            time.sleep(delay)

    def backoff(self, secs: float) -> None:
        with self._lock:
            self._next_ts = max(self._next_ts, time.monotonic() + secs)


_THREAD_LOCAL = threading.local()


def _get_session() -> requests.Session:
    sess = getattr(_THREAD_LOCAL, "session", None)
    if sess is None:
        sess = requests.Session()
        adapter = requests.adapters.HTTPAdapter(pool_connections=16, pool_maxsize=16)
        sess.mount("https://", adapter)
        sess.mount("http://", adapter)
        sess.headers.update({"Content-Type": "application/json", "User-Agent": "entropy-backfill/1.1"})
        _THREAD_LOCAL.session = sess
    return sess


def rpc_call(
    url: str,
    method: str,
    params: list,
    timeout: int = 25,
    retries: int = 8,
    limiter: RateLimiter | None = None,
):
    payload = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    sess = _get_session()
    last_err = None
    for attempt in range(retries):
        if limiter is not None:
            limiter.wait()
        try:
            resp = sess.post(url, json=payload, timeout=timeout)
            if resp.status_code == 429:
                wait_s = min(15.0, 1.0 * (2 ** min(attempt, 4)))
                if limiter is not None:
                    limiter.backoff(min(3.0, wait_s / 2))
                last_err = RuntimeError(f"HTTP 429 rate limited")
                time.sleep(wait_s)
                continue
            if resp.status_code == 403:
                raise PermissionError(f"HTTP 403 forbidden for {method}")
            if resp.status_code >= 500:
                last_err = RuntimeError(f"HTTP {resp.status_code}: {resp.text[:120]}")
                time.sleep(min(8.0, 0.7 * (attempt + 1)))
                continue
            body = resp.json()
            if "error" in body:
                err = body["error"]
                msg = str(err.get("message", err))
                data_s = str(err.get("data", ""))
                full = f"{msg} {data_s}".lower()
                if "rate limit" in full or "too many requests" in full or err.get("code") == -32005:
                    wait_s = min(12.0, 1.0 * (2 ** min(attempt, 4)))
                    if limiter is not None:
                        limiter.backoff(min(3.0, wait_s / 2))
                    last_err = RuntimeError(f"RPC rate limit: {err}")
                    time.sleep(wait_s)
                    continue
                if any(k in full for k in ("limit exceeded", "too many", "range", "block range", "query returned more than", "log response size")):
                    raise ValueError(f"RANGE_ERR:{msg} {data_s}")
                last_err = RuntimeError(f"RPC error: {err}")
            else:
                return body["result"]
        except (ValueError, PermissionError):
            raise
        except Exception as e:
            last_err = e
        time.sleep(min(8.0, 0.6 * (attempt + 1)))
    raise RuntimeError(f"{method} failed after {retries} attempts: {last_err}")


def fetch_logs_adaptive(
    url: str,
    pool: str,
    from_b: int,
    to_b: int,
    limiter: RateLimiter | None = None,
) -> tuple[set[str], int, bool]:
    """Fetch Borrow logs in [from_b, to_b], splitting automatically if RPC complains about range size."""
    try:
        logs = rpc_call(
            url,
            "eth_getLogs",
            [{
                "address": pool,
                "fromBlock": hex(from_b),
                "toBlock": hex(to_b),
                "topics": [TOPIC_AAVE_V3_BORROW],
            }],
            limiter=limiter,
        )
        addrs = set()
        for lg in logs:
            topics = lg.get("topics") or []
            if len(topics) >= 3:
                t2 = topics[2].replace("0x", "")
                if len(t2) >= 40:
                    addrs.add("0x" + t2[-40:].lower())
        return addrs, len(logs), True
    except PermissionError:
        return set(), 0, False
    except ValueError:
        if to_b - from_b <= 1_000:
            return set(), 0, False
        mid = (from_b + to_b) // 2
        a1, c1, ok1 = fetch_logs_adaptive(url, pool, from_b, mid, limiter=limiter)
        a2, c2, ok2 = fetch_logs_adaptive(url, pool, mid + 1, to_b, limiter=limiter)
        return a1 | a2, c1 + c2, ok1 and ok2


def encode_aggregate3(calls: list[tuple[str, bytes]]) -> str:
    """ABI-encode Multicall3.aggregate3((address,bool,bytes)[])."""
    n = len(calls)
    head_offset = 32
    out = bytearray()
    out += bytes.fromhex(SEL_AGGREGATE3)
    out += head_offset.to_bytes(32, "big")
    out += n.to_bytes(32, "big")

    encoded_elems = []
    for target, data in calls:
        target_b = bytes.fromhex(target.lower().replace("0x", "")).rjust(32, b"\x00")
        allow_b = (1).to_bytes(32, "big")
        data_off = (96).to_bytes(32, "big")
        data_len = len(data).to_bytes(32, "big")
        pad = (32 - (len(data) % 32)) % 32
        encoded_elems.append(target_b + allow_b + data_off + data_len + data + b"\x00" * pad)

    offsets = []
    cur = n * 32
    for elem in encoded_elems:
        offsets.append(cur)
        cur += len(elem)
    for off in offsets:
        out += off.to_bytes(32, "big")
    for elem in encoded_elems:
        out += elem
    return "0x" + out.hex()


def decode_aggregate3(hex_data: str) -> list[tuple[bool, bytes]]:
    raw = bytes.fromhex(hex_data.replace("0x", ""))
    arr_off = int.from_bytes(raw[0:32], "big")
    n = int.from_bytes(raw[arr_off : arr_off + 32], "big")
    base = arr_off + 32
    res = []
    for i in range(n):
        rel = int.from_bytes(raw[base + i * 32 : base + (i + 1) * 32], "big")
        pos = base + rel
        success = int.from_bytes(raw[pos : pos + 32], "big") != 0
        d_rel = int.from_bytes(raw[pos + 32 : pos + 64], "big")
        d_pos = pos + d_rel
        d_len = int.from_bytes(raw[d_pos : d_pos + 32], "big")
        data = raw[d_pos + 32 : d_pos + 32 + d_len]
        res.append((success, data))
    return res


def filter_active_borrowers(
    rpc_url: str,
    pool: str,
    candidates: list[str],
    min_debt_usd: float,
    chunk_size: int = 100,
    workers: int = 4,
) -> list[tuple[str, float, float]]:
    chunks = [candidates[i : i + chunk_size] for i in range(0, len(candidates), chunk_size)]
    limiter = RateLimiter(8.0)

    def _verify_chunk(chunk: list[str]) -> list[tuple[str, float, float]]:
        calls = [
            (pool, bytes.fromhex(SEL_GET_USER_ACCOUNT_DATA + "0" * 24 + a.replace("0x", "")))
            for a in chunk
        ]
        calldata = encode_aggregate3(calls)
        raw_ret = rpc_call(rpc_url, "eth_call", [{"to": MULTICALL3, "data": calldata}, "latest"], limiter=limiter)
        decoded = decode_aggregate3(raw_ret)
        out: list[tuple[str, float, float]] = []
        for addr, (ok, data) in zip(chunk, decoded):
            if not ok or len(data) < 192:
                continue
            debt_usd = int.from_bytes(data[32:64], "big") / 1e8
            hf = int.from_bytes(data[160:192], "big") / 1e18
            if debt_usd >= min_debt_usd:
                out.append((addr.lower(), debt_usd, hf))
        return out

    active: list[tuple[str, float, float]] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(_verify_chunk, ch) for ch in chunks]
        for idx, fut in enumerate(concurrent.futures.as_completed(futs), 1):
            active.extend(fut.result())
            if idx % 50 == 0 or idx == len(chunks):
                print(f"  verified {idx}/{len(chunks)} chunks -> active={len(active)}", flush=True)
    return active


def merge_into_store(store_path: Path, protocol_name: str, new_addrs: list[str], floor_block: int | None) -> tuple[int, int]:
    with store_path.open() as f:
        data = json.load(f)
    proto = data.setdefault("protocols", {}).setdefault(
        protocol_name, {"head_block": 0, "backfill_block": 0, "borrowers": []}
    )
    existing = set(b.lower() for b in proto.get("borrowers", []))
    before = len(existing)
    existing.update(a.lower() for a in new_addrs)
    proto["borrowers"] = sorted(existing)
    if floor_block is not None and floor_block > 0:
        prev_bf = int(proto.get("backfill_block") or 0)
        proto["backfill_block"] = min(prev_bf, floor_block) if prev_bf > 0 else floor_block
    tmp = store_path.with_suffix(".json.tmp")
    with tmp.open("w") as f:
        json.dump(data, f, indent=2)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, store_path)
    return before, len(existing)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--chain", required=True, choices=sorted(CHAIN_PRESETS.keys()))
    ap.add_argument("--rpc", default="")
    ap.add_argument("--verify-rpc", default="")
    ap.add_argument("--start-block", type=int, default=0, help="Override top block to scan down from")
    ap.add_argument("--floor-block", type=int, default=0, help="Override target floor block directly")
    ap.add_argument("--blocks-back", type=int, default=0)
    ap.add_argument("--span", type=int, default=0)
    ap.add_argument("--workers", type=int, default=0)
    ap.add_argument("--rps", type=float, default=0.0)
    ap.add_argument("--min-debt-usd", type=float, default=50.0)
    ap.add_argument("--out", default="", help="Write verified active borrowers JSON here")
    ap.add_argument("--merge-into", default="", help="Atomically merge active borrowers into store JSON")
    ap.add_argument("--from-cache", default="", help="Skip scanning and merge from previously generated --out JSON")
    args = ap.parse_args()

    preset = CHAIN_PRESETS[args.chain]
    rpc_url = args.rpc or preset["rpc"]
    verify_rpc = args.verify_rpc or preset.get("verify_rpc", rpc_url)
    proto_name = preset["protocol_name"]
    pool = preset["pool"]
    workers = args.workers or preset["workers"]
    rps = args.rps or preset.get("rps", 5.0)

    if args.from_cache:
        with open(args.from_cache) as f:
            cached = json.load(f)
        addrs = cached["active_borrowers"]
        floor_b = cached.get("scanned_floor_block")
        if args.merge_into:
            before, after = merge_into_store(Path(args.merge_into), proto_name, addrs, floor_b)
            print(f"[{args.chain}] merged from cache into {args.merge_into}: {before} -> {after} (+{after - before})")
        return 0

    store_path = Path(preset["store"])
    existing_borrowers: set[str] = set()
    start_top: int
    if store_path.exists():
        with store_path.open() as f:
            st = json.load(f)
        pcur = st.get("protocols", {}).get(proto_name, {})
        existing_borrowers = set(b.lower() for b in pcur.get("borrowers", []))
        start_top = int(pcur.get("backfill_block") or 0)
    else:
        start_top = 0

    if args.start_block > 0:
        start_top = args.start_block
    else:
        latest = int(rpc_call(rpc_url, "eth_blockNumber", []), 16)
        if start_top <= 0 or start_top > latest:
            start_top = latest - 30

    blocks_back = args.blocks_back or preset["blocks_back"]
    span = args.span or preset["span"]
    target_floor = args.floor_block if args.floor_block > 0 else max(1, start_top - blocks_back)

    ranges: list[tuple[int, int]] = []
    cur_to = start_top
    while cur_to > target_floor:
        cur_from = max(target_floor, cur_to - span + 1)
        ranges.append((cur_from, cur_to))
        cur_to = cur_from - 1

    print(
        f"[{args.chain}] scanning {len(ranges)} chunks: blocks {target_floor:,}..{start_top:,} "
        f"(span={span:,}, workers={workers}, rps={rps}, existing={len(existing_borrowers)}) via {rpc_url}",
        flush=True,
    )

    all_candidates: set[str] = set()
    total_logs = 0
    ok_chunks = 0
    failed_ranges: list[tuple[int, int]] = []
    t0 = time.time()
    limiter = RateLimiter(rps)

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
        fut_map = {ex.submit(fetch_logs_adaptive, rpc_url, pool, fb, tb, limiter): (fb, tb) for fb, tb in ranges}
        for done_idx, fut in enumerate(concurrent.futures.as_completed(fut_map), 1):
            fb, tb = fut_map[fut]
            try:
                addrs, cnt, ok = fut.result()
                all_candidates.update(addrs)
                total_logs += cnt
                if ok:
                    ok_chunks += 1
                else:
                    failed_ranges.append((fb, tb))
            except Exception as e:
                failed_ranges.append((fb, tb))
                print(f"  chunk {fb}..{tb} err: {e}", file=sys.stderr, flush=True)
            if done_idx % 100 == 0 or done_idx == len(ranges):
                elapsed = max(0.01, time.time() - t0)
                print(
                    f"  progress {done_idx}/{len(ranges)} chunks ({done_idx/elapsed:.1f}/s) ok={ok_chunks} "
                    f"fail={len(failed_ranges)} logs={total_logs:,} unique_addrs={len(all_candidates):,} ({elapsed:.1f}s)",
                    flush=True,
                )

    # Second pass retry on any failed chunks at half RPS
    if failed_ranges:
        print(f"[{args.chain}] retrying {len(failed_ranges)} failed chunks at {max(1.0, rps/2):.1f} rps...", flush=True)
        retry_limiter = RateLimiter(max(1.0, rps / 2))
        still_failed: list[tuple[int, int]] = []
        for fb, tb in failed_ranges:
            try:
                addrs, cnt, ok = fetch_logs_adaptive(rpc_url, pool, fb, tb, retry_limiter)
                all_candidates.update(addrs)
                total_logs += cnt
                if ok:
                    ok_chunks += 1
                else:
                    still_failed.append((fb, tb))
            except Exception as e:
                still_failed.append((fb, tb))
                print(f"  retry {fb}..{tb} err: {e}", file=sys.stderr, flush=True)
        failed_ranges = still_failed

    # Compute safe contiguous floor block (don't skip over failed gaps)
    if not failed_ranges:
        safe_floor_block = target_floor
    else:
        highest_failed_top = max(tb for _, tb in failed_ranges)
        safe_floor_block = min(start_top, highest_failed_top + 1)

    new_candidates = sorted(all_candidates - existing_borrowers)
    print(
        f"[{args.chain}] verifying {len(new_candidates):,} new candidate borrowers via Multicall3 "
        f"(min_debt_usd=${args.min_debt_usd}) on {verify_rpc}...",
        flush=True,
    )
    active_rows = filter_active_borrowers(verify_rpc, pool, new_candidates, args.min_debt_usd)
    active_rows.sort(key=lambda x: x[2])
    active_addrs = [r[0] for r in active_rows]
    watch_cnt = sum(1 for _, _, hf in active_rows if hf < 1.15)
    hot_cnt = sum(1 for _, _, hf in active_rows if hf < 1.06)
    whales = sorted(active_rows, key=lambda x: x[1], reverse=True)[:10]
    total_new_debt = sum(r[1] for r in active_rows)
    print(
        f"[{args.chain}] DONE: newly_active={len(active_addrs):,} (total_new_debt=${total_new_debt:,.0f}, "
        f"watch<1.15={watch_cnt}, hot<1.06={hot_cnt}, failed_chunks={len(failed_ranges)}, floor={safe_floor_block:,}) "
        f"lowest_hf={(f'{active_rows[0][2]:.4f} (${active_rows[0][1]:,.0f})' if active_rows else 'none')}",
        flush=True,
    )
    if whales:
        print(f"[{args.chain}] top newly discovered whales:", flush=True)
        for addr, debt, hf in whales[:5]:
            print(f"    {addr}  debt=${debt:,.2f}  hf={hf:.4f}", flush=True)

    if args.out:
        out_p = Path(args.out)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps({
            "chain": args.chain,
            "protocol": proto_name,
            "scanned_top_block": start_top,
            "scanned_floor_block": safe_floor_block,
            "ok_chunks": ok_chunks,
            "failed_chunks": len(failed_ranges),
            "total_logs": total_logs,
            "unique_new_candidates": len(new_candidates),
            "total_new_debt_usd": round(total_new_debt, 2),
            "active_borrowers": active_addrs,
            "watch_count": watch_cnt,
            "hot_count": hot_cnt,
            "top_whales": [{"addr": a, "debt_usd": round(d, 2), "hf": round(h, 4)} for a, d, h in whales],
        }, indent=2))
        print(f"[{args.chain}] wrote cache to {args.out}")

    if args.merge_into:
        before, after = merge_into_store(Path(args.merge_into), proto_name, active_addrs, safe_floor_block)
        print(f"[{args.chain}] merged into {args.merge_into}: {before} -> {after} (+{after - before})")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
