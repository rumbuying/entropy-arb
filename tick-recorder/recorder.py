#!/usr/bin/env python3
"""Zero-interference, 100% read-only multi-venue microstructure tick recorder.

Connects ONLY to public WebSocket & low-rate public REST endpoints (zero API keys,
zero write calls, zero shared rate-limit consumption with perp-arb-rs / perp-grid-rs / perp-vol-rs).

Records daily gzip-compressed JSONL slices into `data/ticks-YYYY-MM-DD.jsonl.gz`:
  - `k="snap"` (every 2s): fresh cross-venue BBOs [bid, ask, bid_sz, ask_sz] + FX + equity session
  - `k="evt"`  (250ms burst): isolated >=20bp wick/liquidation deviations & funding settlement windows
  - `k="fund"` (every 60s): annualized live funding rates across all venues
"""
from __future__ import annotations

import asyncio
import ctypes
import gc
import gzip
import json
import logging
import math
import os
import signal
import ssl
import statistics
import time
from collections import deque
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from zoneinfo import ZoneInfo

import aiohttp
import websockets

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s %(levelname)s %(message)s",
    datefmt="%Y-%m-%dT%H:%M:%SZ",
)
logging.Formatter.converter = time.gmtime
log = logging.getLogger("tick-recorder")

BASE_DIR = Path(__file__).resolve().parent
DATA_DIR = BASE_DIR / "data"
RETENTION_DAYS = int(os.environ.get("TICK_RETENTION_DAYS", "30"))
HEALTH_PORT = int(os.environ.get("TICK_HEALTH_PORT", "9105"))

CRYPTO_SYMS = [
    "BTC", "ETH", "SOL", "HYPE", "XRP", "AAVE", "STRK", "WLD",
    "ANT", "NEAR", "LIT", "ZEC", "ONDO", "SUI", "DOGE", "JUP",
]
EQUITY_SYMS = [
    "NVDA", "AAPL", "MU", "SNDK", "SOXL", "META", "TSLA", "SPY", "QQQ",
]
ALL_SYMS = CRYPTO_SYMS + EQUITY_SYMS
CRYPTO_SET = set(CRYPTO_SYMS)
EQUITY_SET = set(EQUITY_SYMS)

ET_TZ = ZoneInfo("America/New_York")
CST_TZ = ZoneInfo("Asia/Shanghai")
HOURS_PER_YEAR = 8760.0

UA_HEADERS = {"User-Agent": "Mozilla/5.0 (compatible; entropy-tick-recorder/1.0)"}
SHARED_SSL_CTX = ssl.create_default_context()
WS_COMMON_KW: dict[str, Any] = {
    "ssl": SHARED_SSL_CTX,
    "compression": None,
    "max_size": 2**21,
}


def _load_malloc_trim():
    try:
        libc = ctypes.CDLL("libc.so.6")
        fn = libc.malloc_trim
        fn.argtypes = [ctypes.c_size_t]
        fn.restype = ctypes.c_int
        return fn
    except Exception:
        return None


_MALLOC_TRIM = _load_malloc_trim()


def now_ms() -> int:
    return int(time.time() * 1000)


def us_equity_session(ts_s: float | None = None) -> str:
    dt = datetime.fromtimestamp(ts_s or time.time(), tz=ET_TZ)
    if dt.weekday() >= 5:
        return "closed"
    mins = dt.hour * 60 + dt.minute
    if 9 * 60 + 30 <= mins < 15 * 60 + 50:
        return "regular"
    if (4 * 60 <= mins < 9 * 60 + 30) or (15 * 60 + 50 <= mins < 20 * 60):
        return "extended"
    return "closed"


def safe_float(val: Any) -> float:
    if val is None:
        return 0.0
    try:
        f = float(val)
        return f if math.isfinite(f) else 0.0
    except (TypeError, ValueError):
        return 0.0


def canon_sym(raw: str) -> str:
    s = raw.strip().upper()
    if ":" in s:
        s = s.split(":")[-1]
    for suf in ("-USD", "-USDT", "-USDC", "-PERP", "USDT", "USDC"):
        if s.endswith(suf) and len(s) > len(suf):
            s = s[: -len(suf)]
            break
    return s


class State:
    def __init__(self) -> None:
        # (venue, sym) -> (bid, ask, bid_sz, ask_sz, ts_ms)
        self.bbos: dict[tuple[str, str], tuple[float, float, float, float, int]] = {}
        # (venue, sym) -> hourly_apr_pct
        self.funding_apr: dict[tuple[str, str], float] = {}
        # Binance-F recent mid history per crypto sym: deque[(ts_ms, mid)], throttled to >=50ms so maxlen=64 covers >3s
        self.leader_hist: dict[str, deque[tuple[int, float]]] = {s: deque(maxlen=64) for s in CRYPTO_SYMS}
        self.usdt_usd: float = 1.0
        self.usdg_bps: float = 0.0
        self.stream_ok: dict[str, bool] = {}
        self.records_written: int = 0
        self.events_written: int = 0
        self.started_ts: float = time.time()
        self.last_event_ts_ms: dict[tuple[str, str], int] = {}

    def update_bbo(self, venue: str, sym: str, bid: float, ask: float, bsz: float, asz: float) -> None:
        if bid <= 0 or ask < bid:
            return
        t = now_ms()
        self.bbos[(venue, sym)] = (bid, ask, bsz, asz, t)
        if venue == "binance-f" and sym in self.leader_hist:
            dq = self.leader_hist[sym]
            if not dq or t - dq[-1][0] >= 50:
                dq.append((t, 0.5 * (bid + ask)))

    def binance_1s_move_bps(self, sym: str, now: int) -> float:
        dq = self.leader_hist.get(sym)
        if not dq or len(dq) < 2:
            return 0.0
        cur = dq[-1][1]
        cutoff = now - 1000
        ref = dq[0][1]
        for ts, px in dq:
            if ts >= cutoff:
                ref = px
                break
        if ref <= 0:
            return 0.0
        return (cur / ref - 1.0) * 1e4

    def recompute_usdg_fx(self, now: int) -> None:
        samples = []
        for sym in ALL_SYMS:
            lrh = self.bbos.get(("lighter-rh", sym))
            if not lrh or now - lrh[4] > 15_000:
                continue
            ref = self.bbos.get(("arcus", sym)) or self.bbos.get(("hl-main", sym)) or self.bbos.get(("hl-io", sym))
            if not ref or now - ref[4] > 15_000:
                continue
            m_lrh = 0.5 * (lrh[0] + lrh[1])
            m_ref = 0.5 * (ref[0] + ref[1])
            if m_lrh > 0 and m_ref > 0:
                diff = (m_ref / m_lrh - 1.0) * 1e4
                if abs(diff) < 150.0:
                    samples.append(diff)
        if len(samples) >= 3:
            self.usdg_bps = round(statistics.median(samples), 3)


class DailyGzWriter:
    """Crash-proof daily writer using RFC-1952 concatenated gzip members.

    Each flush appends a complete finalized gzip member so `analyze.py` and `zcat`
    can read today's live-growing `.jsonl.gz` archive at any second without zlib errors.
    """

    def __init__(self, data_dir: Path, retention_days: int) -> None:
        self.data_dir = data_dir
        self.retention_days = retention_days
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self._cur_date: str | None = None
        self._buf: list[str] = []
        self._last_flush = time.time()

    def _prune_old(self) -> None:
        cutoff = time.time() - self.retention_days * 86400
        for p in self.data_dir.glob("ticks-*.jsonl.gz"):
            try:
                if p.stat().st_mtime < cutoff:
                    p.unlink()
                    log.info("[writer] pruned expired archive %s", p.name)
            except OSError:
                pass

    def write(self, obj: dict[str, Any]) -> None:
        self._buf.append(json.dumps(obj, separators=(",", ":")))
        if len(self._buf) >= 20 or (time.time() - self._last_flush) >= 10.0:
            self.flush()

    def flush(self) -> None:
        if not self._buf:
            return
        day = datetime.now(CST_TZ).strftime("%Y-%m-%d")
        if day != self._cur_date:
            self._cur_date = day
            self._prune_old()
        path = self.data_dir / f"ticks-{day}.jsonl.gz"
        raw = ("\n".join(self._buf) + "\n").encode("utf-8")
        member = gzip.compress(raw, compresslevel=4)
        with open(path, "ab") as fh:
            fh.write(member)
        self._buf.clear()
        self._last_flush = time.time()

    def close(self) -> None:
        try:
            self.flush()
        except Exception:
            pass


# ==================== PUBLIC WS COLLECTORS ====================

async def run_binance_f(state: State, stop: asyncio.Event) -> None:
    # Use @depth5@100ms (~120 msg/s) instead of @bookTicker (~1800 msg/s):
    # 2.5x faster than the 250ms sampler loop while cutting Binance CPU ~4x.
    streams = "/".join(f"{s.lower()}usdt@depth5@100ms" for s in CRYPTO_SYMS)
    url = f"wss://fstream.binance.com/stream?streams={streams}"
    backoff = 1.0
    while not stop.is_set():
        try:
            async with websockets.connect(url, ping_interval=20, ping_timeout=20, **WS_COMMON_KW) as ws:
                state.stream_ok["binance-f"] = True
                backoff = 1.0
                log.info("[binance-f] connected (%d depth5@100ms streams)", len(CRYPTO_SYMS))
                async for raw in ws:
                    if stop.is_set():
                        break
                    msg = json.loads(raw)
                    d = msg.get("data") or msg
                    sym = str(d.get("s", "")).upper()
                    if sym.endswith("USDT"):
                        cs = sym[:-4]
                        if cs in CRYPTO_SET:
                            bids = d.get("b")
                            asks = d.get("a")
                            if bids and asks:
                                b0, a0 = bids[0], asks[0]
                                state.update_bbo(
                                    "binance-f", cs,
                                    safe_float(b0[0]), safe_float(a0[0]),
                                    safe_float(b0[1]), safe_float(a0[1]),
                                )
        except Exception as exc:
            state.stream_ok["binance-f"] = False
            log.warning("[binance-f] disconnected: %s", exc)
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 30.0)


async def run_hyperliquid(state: State, session: aiohttp.ClientSession, stop: asyncio.Event) -> None:
    # Discover exact active coins on HL Main and HL io
    hl_coins: list[tuple[str, str, str]] = []  # (venue, wire_coin, canon_sym)
    try:
        async with session.post("https://api.hyperliquid.xyz/info", json={"type": "meta"}) as r:
            meta = await r.json()
            for u in meta.get("universe", []):
                if u.get("isDelisted"):
                    continue
                nm = str(u.get("name", "")).upper()
                if nm in CRYPTO_SET:
                    hl_coins.append(("hl-main", u["name"], nm))
        async with session.post("https://api.hyperliquid.xyz/info", json={"type": "meta", "dex": "io"}) as r:
            meta = await r.json()
            for u in meta.get("universe", []):
                if u.get("isDelisted"):
                    continue
                nm = str(u.get("name", ""))
                cs = canon_sym(nm)
                if cs in EQUITY_SET:
                    hl_coins.append(("hl-io", nm, cs))
    except Exception as exc:
        log.warning("[hl] meta discovery err: %s", exc)

    wire_map = {wire: (venue, cs) for venue, wire, cs in hl_coins}
    backoff = 1.0
    while not stop.is_set():
        try:
            async with websockets.connect("wss://api.hyperliquid.xyz/ws", ping_interval=20, ping_timeout=20, **WS_COMMON_KW) as ws:
                for _, wire, _ in hl_coins:
                    await ws.send(json.dumps({"method": "subscribe", "subscription": {"type": "bbo", "coin": wire}}))
                state.stream_ok["hl-main"] = True
                state.stream_ok["hl-io"] = True
                backoff = 1.0
                log.info("[hl] connected (%d coins)", len(hl_coins))
                async for raw in ws:
                    if stop.is_set():
                        break
                    msg = json.loads(raw)
                    if msg.get("channel") != "bbo":
                        continue
                    d = msg.get("data") or {}
                    coin = d.get("coin")
                    info = wire_map.get(coin)
                    if not info:
                        continue
                    bbo = d.get("bbo") or []
                    if len(bbo) < 2 or not bbo[0] or not bbo[1]:
                        continue
                    b0, a0 = bbo[0], bbo[1]
                    state.update_bbo(
                        info[0], info[1],
                        safe_float(b0.get("px")), safe_float(a0.get("px")),
                        safe_float(b0.get("sz")), safe_float(a0.get("sz")),
                    )
        except Exception as exc:
            state.stream_ok["hl-main"] = False
            state.stream_ok["hl-io"] = False
            log.warning("[hl] disconnected: %s", exc)
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 30.0)


async def run_bulk(state: State, session: aiohttp.ClientSession, stop: asyncio.Event) -> None:
    natives: list[str] = []
    try:
        async with session.get("https://mainnet-api1.bulk.trade/api/v1/exchangeInfo") as r:
            rows = await r.json()
            for row in rows:
                if row.get("status") != "TRADING":
                    continue
                sym = str(row.get("symbol", ""))
                if canon_sym(sym) in ALL_SYMS:
                    natives.append(sym)
    except Exception as exc:
        log.warning("[bulk] exchangeInfo err: %s", exc)

    backoff = 1.0
    while not stop.is_set():
        try:
            async with websockets.connect("wss://mainnet-ws1.bulk.trade", ping_interval=20, ping_timeout=20, **WS_COMMON_KW) as ws:
                subs = []
                for n in natives:
                    subs.append({"type": "l2Snapshot", "symbol": n, "nlevels": 5})
                    subs.append({"type": "ticker", "symbol": n})
                await ws.send(json.dumps({"method": "subscribe", "subscription": subs}))
                state.stream_ok["bulk"] = True
                backoff = 1.0
                log.info("[bulk] connected (%d markets)", len(natives))
                async for raw in ws:
                    if stop.is_set():
                        break
                    msg = json.loads(raw)
                    data = msg.get("data") or msg
                    book = data.get("book")
                    if book and book.get("symbol"):
                        cs = canon_sym(book["symbol"])
                        lvls = book.get("levels") or []
                        if len(lvls) >= 2 and lvls[0] and lvls[1]:
                            b0, a0 = lvls[0][0], lvls[1][0]
                            state.update_bbo(
                                "bulk", cs,
                                safe_float(b0.get("px")), safe_float(a0.get("px")),
                                safe_float(b0.get("sz")), safe_float(a0.get("sz")),
                            )
                    t = data.get("ticker") or (data if msg.get("type") == "ticker" else None)
                    if t and t.get("symbol"):
                        cs = canon_sym(t["symbol"])
                        fr = safe_float(t.get("fundingRate"))
                        if fr != 0.0:
                            state.funding_apr[("bulk", cs)] = fr * HOURS_PER_YEAR * 100.0
        except Exception as exc:
            state.stream_ok["bulk"] = False
            log.warning("[bulk] disconnected: %s", exc)
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 30.0)


async def run_arcus(state: State, session: aiohttp.ClientSession, stop: asyncio.Event) -> None:
    markets: dict[str, str] = {}  # native_market_id -> canon_sym
    try:
        async with session.get("https://api.arcus.xyz/v1/markets") as r:
            val = await r.json()
            arr = val if isinstance(val, list) else (val.get("markets") or val.get("data") or [])
            for m in arr:
                if str(m.get("status", "")).upper() != "ONLINE":
                    continue
                cs = canon_sym(str(m.get("baseAsset") or m.get("marketDisplayName") or ""))
                mid = str(m.get("marketDisplayName") or m.get("market") or "")
                if cs in ALL_SYMS and mid:
                    markets[mid] = cs
    except Exception as exc:
        log.warning("[arcus] markets err: %s", exc)

    backoff = 1.0
    while not stop.is_set():
        try:
            async with websockets.connect("wss://api.arcus.xyz/v1/ws", ping_interval=20, ping_timeout=20, **WS_COMMON_KW) as ws:
                for mid in markets:
                    await ws.send(json.dumps({
                        "type": "subscribe",
                        "channel": "bbo",
                        "id": mid,
                    }))
                state.stream_ok["arcus"] = True
                backoff = 1.0
                log.info("[arcus] connected (%d bbo markets)", len(markets))
                async for raw in ws:
                    if stop.is_set():
                        break
                    msg = json.loads(raw)
                    t = msg.get("type")
                    if t not in ("subscribed", "channel_data") or msg.get("channel") != "bbo":
                        continue
                    mid = msg.get("id")
                    cs = markets.get(mid)
                    if not cs:
                        continue
                    contents = msg.get("contents") or {}
                    bb = contents.get("bestBid")
                    ba = contents.get("bestAsk")
                    if isinstance(bb, dict) and isinstance(ba, dict):
                        state.update_bbo(
                            "arcus", cs,
                            safe_float(bb.get("price")), safe_float(ba.get("price")),
                            safe_float(bb.get("size")), safe_float(ba.get("size")),
                        )
        except Exception as exc:
            state.stream_ok["arcus"] = False
            log.warning("[arcus] disconnected: %s", exc)
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 30.0)


async def run_lighter(venue: str, rest_url: str, ws_url: str, state: State, session: aiohttp.ClientSession, stop: asyncio.Event) -> None:
    id_to_sym: dict[int, str] = {}
    try:
        async with session.get(f"{rest_url}/api/v1/orderBooks") as r:
            val = await r.json()
            for ob in val.get("order_books") or []:
                if ob.get("status") != "active":
                    continue
                if ob.get("market_type", "perp") != "perp":
                    continue
                mid = int(ob.get("market_id", -1))
                cs = canon_sym(str(ob.get("symbol", "")))
                if mid >= 0 and mid != 255 and cs in ALL_SYMS:
                    id_to_sym[mid] = cs
    except Exception as exc:
        log.warning("[%s] orderBooks err: %s", venue, exc)

    backoff = 1.0
    while not stop.is_set():
        try:
            async with websockets.connect(ws_url, ping_interval=20, ping_timeout=20, **WS_COMMON_KW) as ws:
                async for raw in ws:
                    if stop.is_set():
                        break
                    msg = json.loads(raw)
                    mtype = msg.get("type")
                    if mtype == "connected":
                        for mid in id_to_sym:
                            await ws.send(json.dumps({"type": "subscribe", "channel": f"ticker/{mid}"}))
                        state.stream_ok[venue] = True
                        backoff = 1.0
                        log.info("[%s] connected (%d ticker markets)", venue, len(id_to_sym))
                    elif mtype == "ping":
                        await ws.send(json.dumps({"type": "pong"}))
                    elif mtype in ("subscribed/ticker", "update/ticker"):
                        ch = str(msg.get("channel", ""))
                        if ":" in ch:
                            mid = int(ch.split(":")[-1])
                        elif "/" in ch:
                            mid = int(ch.split("/")[-1])
                        else:
                            continue
                        cs = id_to_sym.get(mid)
                        if not cs:
                            continue
                        tk = msg.get("ticker")
                        if not isinstance(tk, dict):
                            continue
                        b = tk.get("b")
                        a = tk.get("a")
                        if isinstance(b, dict) and isinstance(a, dict):
                            state.update_bbo(
                                venue, cs,
                                safe_float(b.get("price")), safe_float(a.get("price")),
                                safe_float(b.get("size")), safe_float(a.get("size")),
                            )
        except Exception as exc:
            state.stream_ok[venue] = False
            log.warning("[%s] disconnected: %s", venue, exc)
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 30.0)


async def fetch_popdex_all_tickers(session: aiohttp.ClientSession) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    cursor: str | None = None
    for _ in range(15):
        url = "https://api.popdex.xyz/api/v1/market/tickers?limit=100"
        if cursor:
            url += f"&cursor={cursor}"
        async with session.get(url) as r:
            val = await r.json()
        rows = val.get("data") if isinstance(val, dict) else val
        if not rows:
            break
        out.extend(rows)
        nxt = val.get("cursor") if isinstance(val, dict) else None
        if not nxt or nxt == cursor:
            break
        cursor = str(nxt)
    return out


async def run_popdex(state: State, session: aiohttp.ClientSession, stop: asyncio.Event) -> None:
    sym_map: dict[str, str] = {}
    try:
        rows = await fetch_popdex_all_tickers(session)
        for row in rows:
            raw_s = str(row.get("symbol", "")).upper()
            cs = canon_sym(raw_s)
            if cs in ALL_SYMS:
                sym_map[raw_s] = cs
    except Exception as exc:
        log.warning("[popdex] tickers err: %s", exc)

    venue_syms = list(sym_map.keys())
    backoff = 1.0
    while not stop.is_set():
        ping_task: asyncio.Task[None] | None = None
        try:
            # PopDEX enforces an application-level text "ping" / "pong" heartbeat (~120s idle timeout)
            async with websockets.connect(
                "wss://ws.popdex.xyz/v1/ws/public",
                ping_interval=None,
                ping_timeout=None,
                **WS_COMMON_KW,
            ) as ws:
                for i in range(0, len(venue_syms), 15):
                    args = [{"category": "Futures", "topic": "books5", "symbol": s} for s in venue_syms[i : i + 15]]
                    await ws.send(json.dumps({"op": "subscribe", "args": args}))
                state.stream_ok["popdex"] = True
                backoff = 1.0
                log.info("[popdex] connected (%d markets)", len(venue_syms))

                async def _popdex_ping_loop() -> None:
                    try:
                        while not stop.is_set():
                            await asyncio.sleep(25.0)
                            await ws.send("ping")
                    except asyncio.CancelledError:
                        raise
                    except Exception:
                        try:
                            await ws.close()
                        except Exception:
                            pass

                ping_task = asyncio.create_task(_popdex_ping_loop())
                while not stop.is_set():
                    raw = await asyncio.wait_for(ws.recv(), timeout=75.0)
                    if isinstance(raw, bytes):
                        raw = raw.decode("utf-8", "ignore")
                    trimmed = raw.strip()
                    if not trimmed or trimmed == "pong":
                        continue
                    msg = json.loads(trimmed)
                    data = msg.get("data")
                    if not isinstance(data, dict):
                        continue
                    s_raw = str(data.get("symbol") or (msg.get("arg") or {}).get("symbol") or "").upper()
                    cs = sym_map.get(s_raw)
                    if not cs:
                        continue
                    bids = data.get("bids") or data.get("b") or []
                    asks = data.get("asks") or data.get("a") or []
                    if bids and asks:
                        b0, a0 = bids[0], asks[0]
                        bp = safe_float(b0[0] if isinstance(b0, list) else b0.get("px"))
                        bs = safe_float(b0[1] if isinstance(b0, list) else b0.get("sz"))
                        ap = safe_float(a0[0] if isinstance(a0, list) else a0.get("px"))
                        az = safe_float(a0[1] if isinstance(a0, list) else a0.get("sz"))
                        state.update_bbo("popdex", cs, bp, ap, bs, az)
        except Exception as exc:
            state.stream_ok["popdex"] = False
            log.warning("[popdex] disconnected: %s", exc)
        finally:
            if ping_task is not None:
                ping_task.cancel()
                try:
                    await ping_task
                except BaseException:
                    pass
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 30.0)


# ==================== PERIODIC FUNDING + FX + RECORDING LOOPS ====================

async def poll_funding_and_fx(state: State, writer: DailyGzWriter, session: aiohttp.ClientSession, stop: asyncio.Event) -> None:
    while not stop.is_set():
        try:
            # 1. Binance USDC/USDT FX -> usdt_usd_rate
            try:
                async with session.get("https://api.binance.com/api/v3/ticker/bookTicker?symbol=USDCUSDT") as r:
                    d = await r.json()
                    mid = 0.5 * (safe_float(d.get("bidPrice")) + safe_float(d.get("askPrice")))
                    if 0.95 <= mid <= 1.05:
                        state.usdt_usd = 1.0 / mid
            except Exception:
                pass

            # 2. HL Main + HL io funding
            for venue, payload in [
                ("hl-main", {"type": "metaAndAssetCtxs"}),
                ("hl-io", {"type": "metaAndAssetCtxs", "dex": "io"}),
            ]:
                try:
                    async with session.post("https://api.hyperliquid.xyz/info", json=payload) as r:
                        arr = await r.json()
                        if isinstance(arr, list) and len(arr) >= 2:
                            for u, c in zip(arr[0].get("universe", []), arr[1]):
                                if u.get("isDelisted"):
                                    continue
                                cs = canon_sym(str(u.get("name", "")))
                                if cs in ALL_SYMS:
                                    state.funding_apr[(venue, cs)] = safe_float(c.get("funding")) * HOURS_PER_YEAR * 100.0
                except Exception:
                    pass

            # 3. Lighter Main & RH funding
            for venue, base_url in [
                ("lighter-main", "https://mainnet.zklighter.elliot.ai"),
                ("lighter-rh", "https://api.rh.lighter.xyz"),
            ]:
                try:
                    async with session.get(f"{base_url}/api/v1/funding-rates") as r:
                        val = await r.json()
                        for row in val.get("funding_rates") or []:
                            if row.get("exchange") != "lighter":
                                continue
                            cs = canon_sym(str(row.get("symbol", "")))
                            if cs in ALL_SYMS:
                                # Lighter API reports 8h rate -> divide by 8 for 1h
                                state.funding_apr[(venue, cs)] = (safe_float(row.get("rate")) / 8.0) * HOURS_PER_YEAR * 100.0
                except Exception:
                    pass

            # 4. Arcus funding
            try:
                async with session.get("https://api.arcus.xyz/v1/markets") as r:
                    val = await r.json()
                    arr = val if isinstance(val, list) else (val.get("markets") or val.get("data") or [])
                    for m in arr:
                        if str(m.get("status", "")).upper() != "ONLINE":
                            continue
                        cs = canon_sym(str(m.get("baseAsset") or m.get("market") or ""))
                        if cs in ALL_SYMS:
                            fr = safe_float(m.get("nextFundingRate") or m.get("fundingRate"))
                            state.funding_apr[("arcus", cs)] = fr * HOURS_PER_YEAR * 100.0
            except Exception:
                pass

            # 5. PopDEX funding
            try:
                rows = await fetch_popdex_all_tickers(session)
                for row in rows:
                    cs = canon_sym(str(row.get("symbol", "")))
                    if cs in ALL_SYMS:
                        state.funding_apr[("popdex", cs)] = safe_float(row.get("fundingRate")) * HOURS_PER_YEAR * 100.0
            except Exception:
                pass

            now = now_ms()
            state.recompute_usdg_fx(now)
            # Write compact funding snapshot
            f_out: dict[str, dict[str, float]] = {}
            for (v, s), apr in state.funding_apr.items():
                f_out.setdefault(s, {})[v] = round(apr, 2)
            if f_out:
                writer.write({
                    "t": now,
                    "k": "fund",
                    "sess": us_equity_session(now / 1000.0),
                    "fx": {"usdt": round(state.usdt_usd, 6), "usdg_bp": state.usdg_bps},
                    "f": f_out,
                })
                state.records_written += 1
        except Exception as exc:
            log.warning("[funding-poll] err: %s", exc)

        for _ in range(60):
            if stop.is_set():
                return
            await asyncio.sleep(1.0)


async def run_sampler_loop(state: State, writer: DailyGzWriter, stop: asyncio.Event) -> None:
    tick_idx = 0
    while not stop.is_set():
        await asyncio.sleep(0.25)
        tick_idx += 1
        now = now_ms()
        dt_utc = datetime.fromtimestamp(now / 1000.0, tz=timezone.utc)
        in_funding_window = dt_utc.minute in (58, 59, 0, 1, 2)

        # 1. Event-driven 250ms wick / liquidation / settlement detector
        for sym in ALL_SYMS:
            is_crypto = sym in CRYPTO_SET
            ref_mid = 0.0
            leader_mv = 0.0
            if is_crypto:
                bf = state.bbos.get(("binance-f", sym))
                if bf and now - bf[4] <= 5000:
                    ref_mid = 0.5 * (bf[0] + bf[1])
                    leader_mv = state.binance_1s_move_bps(sym, now)
            else:
                mids = []
                for v in ("arcus", "hl-io", "bulk", "lighter-rh"):
                    b = state.bbos.get((v, sym))
                    if b and now - b[4] <= 15_000:
                        m = 0.5 * (b[0] + b[1])
                        if v == "lighter-rh":
                            m *= 1.0 + state.usdg_bps / 1e4
                        mids.append(m)
                if len(mids) >= 2:
                    ref_mid = statistics.median(mids)

            if ref_mid <= 0:
                continue

            for v in ("arcus", "bulk", "hl-main", "hl-io", "lighter-main", "lighter-rh", "popdex"):
                b = state.bbos.get((v, sym))
                if not b or now - b[4] > 5000:
                    continue
                m = 0.5 * (b[0] + b[1])
                spread_bps = ((b[1] - b[0]) / m * 1e4) if m > 0 else 0.0
                if v == "popdex":
                    m *= state.usdt_usd
                elif v == "lighter-rh":
                    m *= 1.0 + state.usdg_bps / 1e4
                dev_bps = (m / ref_mid - 1.0) * 1e4
                # Guard against 1-tick wide-spread markets (e.g. Arcus SUI ~18bp tick) flooding false wicks
                wick_thresh_bps = max(20.0, 2.0 * spread_bps)
                if abs(dev_bps) >= wick_thresh_bps:
                    last_e = state.last_event_ts_ms.get((v, sym), 0)
                    if now - last_e >= 250:
                        state.last_event_ts_ms[(v, sym)] = now
                        writer.write({
                            "t": now,
                            "k": "evt",
                            "kind": "wick",
                            "sym": sym,
                            "v": v,
                            "dev_bp": round(dev_bps, 2),
                            "ref": round(ref_mid, 6),
                            "b": [round(b[0], 6), round(b[1], 6), round(b[2], 4), round(b[3], 4)],
                            "ldr_1s_bp": round(leader_mv, 2),
                            "sess": us_equity_session(now / 1000.0),
                        })
                        state.events_written += 1
                        state.records_written += 1

        # 2. Baseline snapshot: every 1.0s during hourly funding window, every 2.0s normally
        snap_mod = 4 if in_funding_window else 8
        if tick_idx % snap_mod == 0:
            state.recompute_usdg_fx(now)
            books_out: dict[str, dict[str, list[float]]] = {}
            for (v, sym), (bp, ap, bs, az, ts) in list(state.bbos.items()):
                if now - ts <= 15_000:
                    books_out.setdefault(sym, {})[v] = [
                        round(bp, 6), round(ap, 6), round(bs, 4), round(az, 4)
                    ]
            if books_out:
                writer.write({
                    "t": now,
                    "k": "snap",
                    "fw": in_funding_window,
                    "sess": us_equity_session(now / 1000.0),
                    "fx": {"usdt": round(state.usdt_usd, 6), "usdg_bp": state.usdg_bps},
                    "b": books_out,
                })
                state.records_written += 1


async def run_memory_hygiene(stop: asyncio.Event) -> None:
    """Periodically collect cycles and trim glibc brk heap pages back to the OS."""
    while not stop.is_set():
        for _ in range(300):
            if stop.is_set():
                return
            await asyncio.sleep(1.0)
        gc.collect()
        if _MALLOC_TRIM is not None:
            try:
                _MALLOC_TRIM(0)
            except Exception:
                pass


async def start_health_server(state: State) -> aiohttp.web.AppRunner:
    from aiohttp import web

    async def handle_health(_req: web.Request) -> web.Response:
        now = now_ms()
        fresh = sum(1 for (_, _), (_, _, _, _, ts) in state.bbos.items() if now - ts <= 15_000)
        today_file = DATA_DIR / f"ticks-{datetime.now(CST_TZ).strftime('%Y-%m-%d')}.jsonl.gz"
        size_kb = round(today_file.stat().st_size / 1024.0, 1) if today_file.exists() else 0.0
        return web.json_response({
            "ok": True,
            "service": "entropy-tick-recorder",
            "uptime_sec": round(time.time() - state.started_ts, 1),
            "streams": state.stream_ok,
            "fresh_books": fresh,
            "funding_pairs": len(state.funding_apr),
            "records_written": state.records_written,
            "wick_events": state.events_written,
            "usdt_usd": round(state.usdt_usd, 6),
            "usdg_bps": state.usdg_bps,
            "today_file": today_file.name,
            "today_size_kb": size_kb,
        })

    app = web.Application()
    app.router.add_get("/health", handle_health)
    runner = web.AppRunner(app)
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", HEALTH_PORT)
    await site.start()
    log.info("[health] listening on http://127.0.0.1:%d/health", HEALTH_PORT)
    return runner


async def main() -> None:
    state = State()
    writer = DailyGzWriter(DATA_DIR, RETENTION_DAYS)
    stop = asyncio.Event()

    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop.set)

    runner = await start_health_server(state)
    timeout = aiohttp.ClientTimeout(total=10)
    async with aiohttp.ClientSession(timeout=timeout, headers=UA_HEADERS) as session:
        tasks = [
            asyncio.create_task(run_binance_f(state, stop)),
            asyncio.create_task(run_hyperliquid(state, session, stop)),
            asyncio.create_task(run_bulk(state, session, stop)),
            asyncio.create_task(run_arcus(state, session, stop)),
            asyncio.create_task(run_lighter("lighter-main", "https://mainnet.zklighter.elliot.ai", "wss://mainnet.zklighter.elliot.ai/stream", state, session, stop)),
            asyncio.create_task(run_lighter("lighter-rh", "https://api.rh.lighter.xyz", "wss://api.rh.lighter.xyz/stream", state, session, stop)),
            asyncio.create_task(run_popdex(state, session, stop)),
            asyncio.create_task(poll_funding_and_fx(state, writer, session, stop)),
            asyncio.create_task(run_sampler_loop(state, writer, stop)),
            asyncio.create_task(run_memory_hygiene(stop)),
        ]
        await stop.wait()
        log.info("[main] shutting down gracefully...")
        for t in tasks:
            t.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)

    writer.close()
    await runner.cleanup()
    log.info("[main] stopped cleanly (total records=%d)", state.records_written)


if __name__ == "__main__":
    try:
        import uvloop
        uvloop.install()
        log.info("[main] uvloop enabled")
    except Exception:
        pass
    asyncio.run(main())
