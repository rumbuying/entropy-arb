#!/usr/bin/env python3
"""Live Micro-Capital ($25) Hyperliquid Lead-Lag IOC Fill-Rate & Markout Probe.

Tests empirically whether Tokyo (6-8ms RTT) can actually capture stale quotes on Hyperliquid
when Binance Futures (`bookTicker`, 23ms wire lag) jumps suddenly, OR whether Hyperliquid's
L1 block latency + Cancel-First block ordering blocks/adversely selects Taker IOC orders.

Safety & Isolation:
  - Uses GRID_HL_ACCOUNT_ADDRESS (`perp-grid-rs/.env`), 100% isolated from `perp-arb-rs`.
  - Strictly excludes `ZEC` (only coin traded on GRID HL) and `BTC`.
  - Pre-flight check ensures 0 open position on all probe symbols.
  - Ultra-small $25 notional per probe, max 20 attempts, max 300s, hard -$2.00 loss stop.
  - Sequential execution (max 1 open probe at a time), guaranteed reduce_only flatten on exit.
"""
from __future__ import annotations

import asyncio
import json
import math
import os
import sys
import time
from collections import deque
from pathlib import Path

import websockets
from eth_account import Account
from hyperliquid.exchange import Exchange
from hyperliquid.info import Info
from hyperliquid.utils import constants

ENV_PATH = Path("/root/code/entropy/perp-grid-rs/.env")
LOG_PATH = Path("/root/code/entropy/tick-recorder/data/hl_leadlag_probe.jsonl")

PROBE_SYMS = [
    "SOL", "ETH", "DOGE", "SUI", "XRP", "STRK", "WLD",
    "NEAR", "AVAX", "LINK", "ARB", "OP", "AAVE", "HYPE",
]
FORBIDDEN_SYMS = {"ZEC", "BTC"}

NOTIONAL_USD = 25.0
MAX_PROBES_STRICT_0BP = 12
MAX_PROBES_TOTAL = 20
MAX_DURATION_SEC = 300.0
HARD_LOSS_STOP_USD = -2.00
HOLD_SEC = 10.0
WARMUP_SEC = 10.0

# Trigger thresholds
MIN_BN_JUMP_BP = 5.0       # Binance sudden move over <= 1000ms
MIN_STALE_EDGE_BP = 4.5    # Executable edge vs rolling 20s baseline basis
MAX_HL_SPREAD_BP = 4.5     # Only probe tight HL books


def load_env(path: Path) -> dict[str, str]:
    d = {}
    for line in path.read_text().splitlines():
        line = line.strip()
        if "=" in line and not line.startswith("#"):
            k, v = line.split("=", 1)
            d[k.strip()] = v.strip().strip('"').strip("'")
    return d


def round_hl_px(px: float, sz_decimals: int, is_buy: bool) -> float:
    """Hyperliquid price precision: <= 5 significant figures & <= (6 - szDecimals) decimals."""
    if px <= 0:
        return px
    max_dec = max(0, 6 - sz_decimals)
    # 5 significant figures
    mag = math.floor(math.log10(abs(px)))
    sig_dec = max(0, 4 - mag)
    dec = min(max_dec, sig_dec)
    step = 10.0 ** (-dec)
    if is_buy:
        val = math.floor(px / step + 1e-9) * step
    else:
        val = math.ceil(px / step - 1e-9) * step
    return round(val, dec)


def round_hl_sz(notional_usd: float, px: float, sz_decimals: int) -> float:
    raw = notional_usd / px
    step = 10.0 ** (-sz_decimals)
    val = math.ceil(raw / step) * step
    # Ensure notional >= $12 (HL min $10)
    if val * px < 12.0:
        val = math.ceil((12.5 / px) / step) * step
    return round(val, sz_decimals)


class LiveProbe:
    def __init__(self):
        env = load_env(ENV_PATH)
        self.account_addr = env["GRID_HL_ACCOUNT_ADDRESS"]
        self.wallet = Account.from_key(env["GRID_HL_PRIVATE_KEY"])
        self.info = Info(constants.MAINNET_API_URL, skip_ws=True)
        self.ex = Exchange(
            self.wallet,
            base_url=constants.MAINNET_API_URL,
            account_address=self.account_addr,
        )
        # Load szDecimals for each probe coin
        meta = self.info.meta()
        self.sz_dec: dict[str, int] = {}
        for u in meta["universe"]:
            if u["name"] in PROBE_SYMS and u["name"] not in FORBIDDEN_SYMS:
                self.sz_dec[u["name"]] = int(u["szDecimals"])
        self.syms = [s for s in PROBE_SYMS if s in self.sz_dec]

        # Live book state
        self.bn_bbo: dict[str, tuple[float, float, float]] = {}   # sym -> (bid, ask, ts_ms)
        self.hl_bbo: dict[str, tuple[float, float, float]] = {}   # sym -> (bid, ask, ts_ms)
        self.bn_hist: dict[str, deque[tuple[float, float]]] = {s: deque(maxlen=60) for s in self.syms}
        self.ema_basis: dict[str, float] = {}                     # rolling baseline (hl_mid/bn_mid - 1)*1e4
        self.basis_samples: dict[str, int] = {s: 0 for s in self.syms}

        # Execution state
        self.in_flight = False
        self.probe_count = 0
        self.cum_pnl_usd = 0.0
        self.last_probe_ts = 0.0
        self.last_sym_ts: dict[str, float] = {}
        self.results: list[dict] = []
        self.stop_event = asyncio.Event()
        self.start_ts = time.time()

    def get_open_positions(self) -> dict[str, float]:
        chs = self.info.user_state(self.account_addr)
        out = {}
        for p in chs.get("assetPositions", []):
            pos = p.get("position", {})
            szi = float(pos.get("szi", 0.0))
            if abs(szi) > 0:
                out[pos["coin"]] = szi
        return out

    def preflight_check(self) -> None:
        open_pos = self.get_open_positions()
        overlap = [s for s in self.syms if s in open_pos]
        if overlap:
            raise RuntimeError(f"ABORT: probe symbols already have open positions on GRID HL: {overlap}")
        print(f"Pre-flight OK! GRID HL open coins={sorted(open_pos.keys())} (0 overlap with {len(self.syms)} probe symbols)")

    def flatten_coin_sync(self, coin: str, expected_side_buy: bool) -> dict:
        """Flatten any remaining position on `coin` via aggressive reduce_only IOC."""
        open_pos = self.get_open_positions()
        szi = open_pos.get(coin, 0.0)
        if abs(szi) == 0:
            return {"already_flat": True, "close_px": None, "close_sz": 0.0}
        is_buy = szi < 0
        sz = round(abs(szi), self.sz_dec[coin])
        hl_b = self.hl_bbo.get(coin)
        if hl_b:
            ref_px = hl_b[1] if is_buy else hl_b[0]
        else:
            mids = self.info.all_mids()
            ref_px = float(mids[coin])
        # Aggressive 40bp limit for guaranteed immediate reduce_only close
        slip_px = ref_px * (1.004 if is_buy else 0.996)
        lim_px = round_hl_px(slip_px, self.sz_dec[coin], is_buy=not is_buy)
        resp = self.ex.order(
            coin,
            is_buy,
            sz,
            lim_px,
            {"limit": {"tif": "Ioc"}},
            reduce_only=True,
        )
        fill_px, fill_sz = self._parse_fill(resp)
        return {"already_flat": False, "close_px": fill_px, "close_sz": fill_sz, "raw": resp}

    @staticmethod
    def _parse_fill(resp: dict) -> tuple[float | None, float]:
        try:
            statuses = resp.get("response", {}).get("data", {}).get("statuses", [])
            if not statuses:
                return None, 0.0
            st = statuses[0]
            if "filled" in st:
                f = st["filled"]
                return float(f["avgPx"]), float(f["totalSz"])
            return None, 0.0
        except Exception:
            return None, 0.0

    @staticmethod
    def _parse_status_str(resp: dict) -> str:
        try:
            statuses = resp.get("response", {}).get("data", {}).get("statuses", [])
            if not statuses:
                return str(resp)[:120]
            st = statuses[0]
            if "filled" in st:
                return "FILLED"
            if "error" in st:
                return f"ERR:{st['error'][:80]}"
            return str(st)[:100]
        except Exception:
            return str(resp)[:100]

    def _update_basis(self, sym: str) -> None:
        bn = self.bn_bbo.get(sym)
        hl = self.hl_bbo.get(sym)
        if not bn or not hl:
            return
        bn_mid = 0.5 * (bn[0] + bn[1])
        hl_mid = 0.5 * (hl[0] + hl[1])
        if bn_mid <= 0 or hl_mid <= 0:
            return
        cur_basis = (hl_mid / bn_mid - 1.0) * 1e4
        n = self.basis_samples[sym]
        if n == 0:
            self.ema_basis[sym] = cur_basis
        else:
            # Slow alpha=0.02 (~50 ticks) so sudden 1s jumps stand out cleanly above structural basis
            self.ema_basis[sym] = 0.98 * self.ema_basis[sym] + 0.02 * cur_basis
        self.basis_samples[sym] = n + 1

    async def maybe_trigger(self, sym: str) -> None:
        if self.in_flight or self.stop_event.is_set():
            return
        now = time.time()
        if now - self.start_ts < WARMUP_SEC:
            return
        if self.probe_count >= MAX_PROBES_TOTAL or (now - self.start_ts) >= MAX_DURATION_SEC:
            self.stop_event.set()
            return
        if self.cum_pnl_usd <= HARD_LOSS_STOP_USD:
            print(f"[STOP] Hard loss limit reached (${self.cum_pnl_usd:.2f}), stopping probes.")
            self.stop_event.set()
            return
        if now - self.last_probe_ts < 3.0 or now - self.last_sym_ts.get(sym, 0.0) < 20.0:
            return
        if self.basis_samples[sym] < 15:
            return

        bn = self.bn_bbo.get(sym)
        hl = self.hl_bbo.get(sym)
        if not bn or not hl:
            return
        now_ms = now * 1000.0
        if now_ms - hl[2] > 15_000:
            return

        bn_mid = 0.5 * (bn[0] + bn[1])
        hl_bid, hl_ask, hl_ts = hl
        hl_mid = 0.5 * (hl_bid + hl_ask)
        hl_spread_bp = (hl_ask - hl_bid) / hl_mid * 1e4
        if hl_spread_bp > MAX_HL_SPREAD_BP:
            return

        # Compute Binance jump over last <= 1000ms
        hist = self.bn_hist[sym]
        ref_px = None
        for ts_h, px_h in hist:
            if now_ms - ts_h <= 1000.0:
                ref_px = px_h
                break
        if ref_px is None or ref_px <= 0:
            return
        bn_jump_bp = (bn_mid / ref_px - 1.0) * 1e4
        if abs(bn_jump_bp) < MIN_BN_JUMP_BP:
            return

        # Compute expected fair HL price from Binance + rolling baseline basis
        base_bp = self.ema_basis[sym]
        fair_hl = bn_mid * (1.0 + base_bp / 1e4)
        if bn_jump_bp > 0:
            is_buy = True
            stale_edge_bp = (fair_hl / hl_ask - 1.0) * 1e4
            stale_px = hl_ask
        else:
            is_buy = False
            stale_edge_bp = (hl_bid / fair_hl - 1.0) * 1e4
            stale_px = hl_bid

        if stale_edge_bp < MIN_STALE_EDGE_BP:
            return

        # Trigger!
        self.in_flight = True
        self.probe_count += 1
        probe_id = self.probe_count
        self.last_probe_ts = now
        self.last_sym_ts[sym] = now

        # Stage 1 (probes 1..12): STRICT +0.0bp slippage (exact stale BBO)
        # Stage 2 (probes 13..20): +2.0bp tolerance to test whether small tolerance gets filled or adversely selected
        tol_bp = 0.0 if probe_id <= MAX_PROBES_STRICT_0BP else 2.0
        raw_lim = stale_px * (1.0 + tol_bp / 1e4) if is_buy else stale_px * (1.0 - tol_bp / 1e4)
        lim_px = round_hl_px(raw_lim, self.sz_dec[sym], is_buy=is_buy)
        sz = round_hl_sz(NOTIONAL_USD, lim_px, self.sz_dec[sym])

        asyncio.create_task(
            self._execute_probe(
                probe_id=probe_id,
                sym=sym,
                is_buy=is_buy,
                sz=sz,
                lim_px=lim_px,
                tol_bp=tol_bp,
                stale_px=stale_px,
                hl_bid0=hl_bid,
                hl_ask0=hl_ask,
                hl_spread_bp=hl_spread_bp,
                bn_mid0=bn_mid,
                bn_jump_bp=bn_jump_bp,
                stale_edge_bp=stale_edge_bp,
                hl_age_ms=now_ms - hl_ts,
            )
        )

    async def _execute_probe(self, **kw) -> None:
        sym = kw["sym"]
        is_buy = kw["is_buy"]
        sz = kw["sz"]
        lim_px = kw["lim_px"]
        probe_id = kw["probe_id"]
        sgn = 1.0 if is_buy else -1.0

        try:
            t_send = time.perf_counter()
            resp = await asyncio.to_thread(
                self.ex.order,
                sym,
                is_buy,
                sz,
                lim_px,
                {"limit": {"tif": "Ioc"}},
                False,
            )
            rtt_ms = (time.perf_counter() - t_send) * 1000.0

            # Measure how much HL BBO moved DURING our order RTT!
            hl_after = self.hl_bbo.get(sym)
            bn_after = self.bn_bbo.get(sym)
            reprice_bp = 0.0
            if hl_after:
                mid0 = 0.5 * (kw["hl_bid0"] + kw["hl_ask0"])
                mid1 = 0.5 * (hl_after[0] + hl_after[1])
                reprice_bp = sgn * (mid1 / mid0 - 1.0) * 1e4

            fill_px, fill_sz = self._parse_fill(resp)
            status_str = self._parse_status_str(resp)
            filled = (fill_px is not None and fill_sz > 0)

            rec = {
                "probe_id": probe_id,
                "ts_ms": int(time.time() * 1000),
                "sym": sym,
                "side": "BUY" if is_buy else "SELL",
                "tol_bp": kw["tol_bp"],
                "bn_jump_bp": round(kw["bn_jump_bp"], 2),
                "stale_edge_bp": round(kw["stale_edge_bp"], 2),
                "hl_spread_bp": round(kw["hl_spread_bp"], 2),
                "hl_age_ms": round(kw["hl_age_ms"], 1),
                "lim_px": lim_px,
                "stale_px": kw["stale_px"],
                "rtt_ms": round(rtt_ms, 1),
                "hl_reprice_during_rtt_bp": round(reprice_bp, 2),
                "filled": filled,
                "status": status_str,
                "fill_px": fill_px,
                "fill_sz": fill_sz,
            }

            if filled:
                # Track live mid markouts at +1s, +3s, +5s, +10s
                markouts = {}
                for target_s in (1.0, 3.0, 5.0, HOLD_SEC):
                    prev_s = 0.0 if target_s == 1.0 else (1.0 if target_s == 3.0 else (3.0 if target_s == 5.0 else 5.0))
                    await asyncio.sleep(target_s - prev_s)
                    hb = self.hl_bbo.get(sym)
                    if hb:
                        m = 0.5 * (hb[0] + hb[1])
                        markouts[f"mo_{int(target_s)}s_bp"] = round(sgn * (m / fill_px - 1.0) * 1e4, 2)

                # Flatten with reduce_only IOC!
                close_res = await asyncio.to_thread(self.flatten_coin_sync, sym, is_buy)
                cpx = close_res.get("close_px")
                gross_bp = (sgn * (cpx / fill_px - 1.0) * 1e4) if cpx else 0.0
                fee_bp = 9.0  # 4.5bp * 2 HL Taker
                net_bp = gross_bp - fee_bp
                notional = fill_px * fill_sz
                net_usd = notional * net_bp / 1e4
                self.cum_pnl_usd += net_usd

                rec.update(markouts)
                rec["close_px"] = cpx
                rec["gross_pnl_bp"] = round(gross_bp, 2)
                rec["net_pnl_bp"] = round(net_bp, 2)
                rec["net_pnl_usd"] = round(net_usd, 4)

                print(
                    f"[#{probe_id:02d} FILLED  tol={kw['tol_bp']:.0f}bp] {sym:5s} {'BUY ' if is_buy else 'SELL'} "
                    f"bnJump={kw['bn_jump_bp']:+5.1f}bp edge={kw['stale_edge_bp']:+4.1f}bp rtt={rtt_ms:5.1f}ms "
                    f"reprice={reprice_bp:+4.1f}bp | mo1s={markouts.get('mo_1s_bp',0):+5.1f}bp "
                    f"mo5s={markouts.get('mo_5s_bp',0):+5.1f}bp mo10s={markouts.get('mo_10s_bp',0):+5.1f}bp | "
                    f"gross={gross_bp:+5.1f}bp NET={net_bp:+5.1f}bp (${net_usd:+.4f}, cum=${self.cum_pnl_usd:+.3f})",
                    flush=True,
                )
            else:
                print(
                    f"[#{probe_id:02d} MISS    tol={kw['tol_bp']:.0f}bp] {sym:5s} {'BUY ' if is_buy else 'SELL'} "
                    f"bnJump={kw['bn_jump_bp']:+5.1f}bp edge={kw['stale_edge_bp']:+4.1f}bp rtt={rtt_ms:5.1f}ms "
                    f"reprice={reprice_bp:+4.1f}bp | {status_str}",
                    flush=True,
                )

            self.results.append(rec)
            LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
            with LOG_PATH.open("a") as f:
                f.write(json.dumps(rec) + "\n")

            if self.probe_count >= MAX_PROBES_TOTAL:
                self.stop_event.set()
        except Exception as e:
            print(f"[#{probe_id:02d} ERROR] {sym}: {e}", flush=True)
        finally:
            self.in_flight = False

    async def run_binance(self) -> None:
        streams = "/".join(f"{s.lower()}usdt@bookTicker" for s in self.syms)
        url = f"wss://fstream.binance.com/stream?streams={streams}"
        smap = {f"{s}USDT": s for s in self.syms}
        while not self.stop_event.is_set():
            try:
                async with websockets.connect(url, ping_interval=20, ping_timeout=20) as ws:
                    print(f"[binance-f] bookTicker connected ({len(self.syms)} syms)", flush=True)
                    while not self.stop_event.is_set():
                        try:
                            raw = await asyncio.wait_for(ws.recv(), timeout=1.0)
                        except asyncio.TimeoutError:
                            continue
                        d = json.loads(raw).get("data", {})
                        sym = smap.get(d.get("s"))
                        if not sym:
                            continue
                        bp, ap = float(d["b"]), float(d["a"])
                        now_ms = time.time() * 1000.0
                        self.bn_bbo[sym] = (bp, ap, now_ms)
                        self.bn_hist[sym].append((now_ms, 0.5 * (bp + ap)))
                        self._update_basis(sym)
                        await self.maybe_trigger(sym)
            except Exception as e:
                if not self.stop_event.is_set():
                    print(f"[binance-f] reconnect: {e}", flush=True)
                    await asyncio.sleep(1.0)

    async def run_hl(self) -> None:
        while not self.stop_event.is_set():
            try:
                async with websockets.connect("wss://api.hyperliquid.xyz/ws", ping_interval=20, ping_timeout=20) as ws:
                    for s in self.syms:
                        await ws.send(json.dumps({"method": "subscribe", "subscription": {"type": "bbo", "coin": s}}))
                    print(f"[hl-main] bbo WS connected ({len(self.syms)} syms)", flush=True)
                    while not self.stop_event.is_set():
                        try:
                            raw = await asyncio.wait_for(ws.recv(), timeout=1.0)
                        except asyncio.TimeoutError:
                            continue
                        d = json.loads(raw)
                        if d.get("channel") != "bbo":
                            continue
                        data = d.get("data", {})
                        sym = data.get("coin")
                        bb = data.get("bbo") or []
                        if sym in self.sz_dec and len(bb) >= 2 and bb[0] and bb[1]:
                            bp, ap = float(bb[0]["px"]), float(bb[1]["px"])
                            self.hl_bbo[sym] = (bp, ap, time.time() * 1000.0)
                            self._update_basis(sym)
            except Exception as e:
                if not self.stop_event.is_set():
                    print(f"[hl-main] reconnect: {e}", flush=True)
                    await asyncio.sleep(1.0)

    async def watchdog(self) -> None:
        while not self.stop_event.is_set():
            await asyncio.sleep(1.0)
            if time.time() - self.start_ts >= MAX_DURATION_SEC:
                print(f"[TIMER] Reached {MAX_DURATION_SEC:.0f}s limit.", flush=True)
                self.stop_event.set()

    async def run(self) -> None:
        self.preflight_check()
        print(
            f"Starting HL Lead-Lag Live Probe: {len(self.syms)} coins, ${NOTIONAL_USD:.0f}/probe, "
            f"probes 1..{MAX_PROBES_STRICT_0BP} @ +0bp strict IOC, {MAX_PROBES_STRICT_0BP+1}..{MAX_PROBES_TOTAL} @ +2bp, "
            f"warmup={WARMUP_SEC:.0f}s, max={MAX_DURATION_SEC:.0f}s",
            flush=True,
        )
        tasks = [
            asyncio.create_task(self.run_binance()),
            asyncio.create_task(self.run_hl()),
            asyncio.create_task(self.watchdog()),
        ]
        try:
            await self.stop_event.wait()
            # Wait for any in-flight probe (hold+flatten) to finish cleanly
            for _ in range(25):
                if not self.in_flight:
                    break
                await asyncio.sleep(0.5)
        finally:
            for t in tasks:
                t.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
            # Guaranteed final flatten check across ALL probe symbols
            open_pos = self.get_open_positions()
            lingering = [s for s in self.syms if s in open_pos]
            for coin in lingering:
                print(f"[CLEANUP] Flattening lingering {coin} ({open_pos[coin]})...", flush=True)
                self.flatten_coin_sync(coin, open_pos[coin] > 0)
            final_pos = self.get_open_positions()
            still = [s for s in self.syms if s in final_pos]
            print(f"\nFinal safety check: probe coins open={still} (GRID ZEC untouched={final_pos.get('ZEC')})", flush=True)
            self.print_summary()

    def print_summary(self) -> None:
        print("\n================ HL LIVE LEAD-LAG PROBE SUMMARY ================")
        for label, pred in [
            ("ALL PROBES", lambda r: True),
            ("STAGE 1 (+0bp STRICT STALE BBO)", lambda r: r["tol_bp"] == 0.0),
            ("STAGE 2 (+2bp TOLERANCE IOC)   ", lambda r: r["tol_bp"] > 0.0),
        ]:
            sub = [r for r in self.results if pred(r)]
            if not sub:
                print(f"  {label}: n=0")
                continue
            fills = [r for r in sub if r["filled"]]
            rtts = sorted(r["rtt_ms"] for r in sub)
            reprs = [r["hl_reprice_during_rtt_bp"] for r in sub]
            fill_rate = len(fills) / len(sub) * 100.0
            avg_rtt = sum(rtts) / len(rtts)
            avg_repr = sum(reprs) / len(reprs)
            if fills:
                avg_mo1 = sum(r.get("mo_1s_bp", 0.0) for r in fills) / len(fills)
                avg_mo5 = sum(r.get("mo_5s_bp", 0.0) for r in fills) / len(fills)
                avg_mo10 = sum(r.get("mo_10s_bp", 0.0) for r in fills) / len(fills)
                avg_gross = sum(r.get("gross_pnl_bp", 0.0) for r in fills) / len(fills)
                avg_net = sum(r.get("net_pnl_bp", 0.0) for r in fills) / len(fills)
                sum_usd = sum(r.get("net_pnl_usd", 0.0) for r in fills)
                win_pct = sum(1 for r in fills if r.get("net_pnl_bp", 0.0) > 0) / len(fills) * 100.0
                print(
                    f"  {label}: n={len(sub):2d} | FILL={len(fills):2d}/{len(sub):2d} ({fill_rate:5.1f}%) | "
                    f"avgRTT={avg_rtt:5.1f}ms | avgHLReprice={avg_repr:+5.1f}bp\n"
                    f"      Filled markouts: 1s={avg_mo1:+5.1f}bp  5s={avg_mo5:+5.1f}bp  10s={avg_mo10:+5.1f}bp | "
                    f"Gross={avg_gross:+5.1f}bp  NET={avg_net:+5.1f}bp (W={win_pct:3.0f}%, PnL=${sum_usd:+.4f})"
                )
            else:
                print(
                    f"  {label}: n={len(sub):2d} | FILL= 0/{len(sub):2d} (  0.0%) | "
                    f"avgRTT={avg_rtt:5.1f}ms | avgHLReprice={avg_repr:+5.1f}bp (100% Cancel-First / stale gone!)"
                )


if __name__ == "__main__":
    asyncio.run(LiveProbe().run())
