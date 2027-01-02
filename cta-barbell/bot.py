#!/usr/bin/env python3
"""Goal B Slot 3 — Minimalist Hyperliquid Runner for Dual-Engine Momentum Barbell.

Features:
  - Objective dynamic Top-35 Hyperliquid perpetual universe (>=30d candle history).
  - Exact `CS_Mom_Buf` (daily 00:00 UTC) + `TS_EWMAC` (00:00 / 12:00 UTC) netted execution.
  - `--dry-run` (default): 0 private keys required, real live HL candles + BBO + funding virtual PnL.
  - `--live`: strict wallet isolation guard (refuses collision with hl-arb / hl-mm-live),
    passive ALO Maker limit-chase -> IOC cleanup, continuous 5-min peak-DD -$250 kill-switch.
"""
from __future__ import annotations

import argparse
import json
import logging
import math
import os
import signal
import sys
import time
import tomllib
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from eth_account import Account
from hyperliquid.exchange import Exchange
from hyperliquid.info import Info

from strategy import TargetPlan, compute_signals_and_targets

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s %(levelname)s [cta-barbell] %(message)s",
    datefmt="%Y-%m-%dT%H:%M:%SZ",
)
logging.Formatter.converter = time.gmtime
log = logging.getLogger("cta-barbell")


def round_hl_px(px: float, sz_decimals: int, is_buy: bool | None = None) -> float:
    """Hyperliquid perp price tick rounding: <= 5 significant figures & <= (6 - sz_decimals) decimals."""
    if px <= 0.0 or not math.isfinite(px):
        return 0.0
    max_dec = max(0, 6 - int(sz_decimals))
    # 5 significant figures precision
    sig_dec = 5 - 1 - int(math.floor(math.log10(abs(px))))
    dec = min(max_dec, max(0, sig_dec))
    scale = 10 ** dec
    if is_buy is True:
        return math.floor(px * scale + 1e-9) / scale
    if is_buy is False:
        return math.ceil(px * scale - 1e-9) / scale
    return round(px, dec)


def round_hl_sz(sz: float, sz_decimals: int) -> float:
    if sz <= 0.0 or not math.isfinite(sz):
        return 0.0
    scale = 10 ** int(sz_decimals)
    return math.floor(sz * scale + 1e-9) / scale


def load_env_file(path: Path | None) -> dict[str, str]:
    out: dict[str, str] = {}
    if not path or not path.exists():
        return out
    for raw in path.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        out[k.strip()] = v.strip().strip('"').strip("'")
    return out


def check_wallet_isolation(account_addr: str, vault_addr: str | None) -> None:
    """Refuse to run --live if configured trading account collides with hl-arb or hl-mm-live."""
    target = (vault_addr or account_addr).strip().lower()
    forbidden: list[tuple[str, str]] = []
    checks = [
        (Path("/root/code/entropy/.env"), ("HL_ACCOUNT_ADDRESS", "HL_VAULT_ADDRESS")),
        (Path("/root/code/entropy/perp-arb-rs/.env"), ("HL_ACCOUNT_ADDRESS", "HL_VAULT_ADDRESS")),
        (Path("/root/code/entropy/perp-arb-rs/.env.mm-live"), ("MM_HL_ACCOUNT_ADDRESS",)),
    ]
    for fp, keys in checks:
        env = load_env_file(fp)
        for k in keys:
            v = env.get(k, "").strip().lower()
            if v:
                forbidden.append((f"{fp.name}:{k}", v))
    for label, addr in forbidden:
        if addr == target:
            raise RuntimeError(
                f"WALLET ISOLATION VIOLATION: Slot 3 address {target} matches {label}! "
                "Use a brand-new dedicated Hyperliquid subaccount/wallet for Slot 3."
            )


def atomic_write_json(path: Path, data: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
    tmp.replace(path)


def append_jsonl(path: Path, record: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as f:
        f.write(json.dumps(record, sort_keys=True) + "\n")


class CtaBarbellBot:
    def __init__(self, cfg: dict[str, Any], live: bool, env_file: Path | None = None):
        self.cfg = cfg
        self.live = live
        self.info = Info(skip_ws=True)
        self.exchange: Exchange | None = None
        self.account_addr: str = ""
        self.vault_addr: str | None = None

        env_vars = dict(os.environ)
        env_vars.update(load_env_file(env_file))

        if self.live:
            pk = env_vars.get("CTA_HL_PRIVATE_KEY", "").strip()
            acct = env_vars.get("CTA_HL_ACCOUNT_ADDRESS", "").strip()
            vault = env_vars.get("CTA_HL_VAULT_ADDRESS", "").strip() or None
            if not pk or not acct:
                raise RuntimeError(
                    "--live requires CTA_HL_PRIVATE_KEY and CTA_HL_ACCOUNT_ADDRESS "
                    "(never reuse hl-arb or hl-mm-live wallets)."
                )
            check_wallet_isolation(acct, vault)
            wallet = Account.from_key(pk)
            self.account_addr = acct
            self.vault_addr = vault
            self.exchange = Exchange(
                wallet=wallet,
                account_address=acct,
                vault_address=vault,
                timeout=15.0,
            )
            log.info(
                "LIVE mode armed | account=%s vault=%s",
                self.account_addr,
                self.vault_addr or "none",
            )
        else:
            log.info("DRY-RUN shadow mode (read-only HL market data, $0 live capital at risk)")

        self.state_path = Path(cfg["execution"]["state_path"])
        self.rebal_log_path = Path(cfg["execution"]["rebalance_log_path"])
        self.ledger_path = Path(cfg["execution"]["ledger_snapshot_path"])
        self.state = self._load_state()
        self.sz_decimals: dict[str, int] = {}
        self._live_pos_meta: dict[str, dict[str, float]] = {}

    def _load_state(self) -> dict[str, Any]:
        init_eq = float(self.cfg["slot"]["slot_equity_usd"])
        if self.state_path.exists():
            try:
                loaded = json.loads(self.state_path.read_text())
                if isinstance(loaded, dict):
                    loaded.setdefault("pending_flatten", False)
                    loaded.setdefault("flatten_attempts", 0)
                    loaded.setdefault("last_flatten_attempt_ts", 0.0)
                    loaded.setdefault("flatten_last_error", "")
                    loaded.setdefault("flatten_alerted", False)
                    # Existing persisted accounts keep their established peak across restarts!
                    if "peak_initialized" not in loaded:
                        pk = loaded.get("peak_equity_usd")
                        loaded["peak_initialized"] = isinstance(pk, (int, float)) and math.isfinite(pk) and pk > 0.0
                    if "initial_equity_usd" not in loaded:
                        loaded["initial_equity_usd"] = (
                            float(loaded["peak_equity_usd"])
                            if loaded["peak_initialized"] and isinstance(loaded.get("peak_equity_usd"), (int, float))
                            else (None if self.live else init_eq)
                        )
                    return loaded
            except Exception as e:
                log.warning("Failed to parse %s (%s) — starting fresh state", self.state_path, e)
        # In live mode, NEVER seed peak_equity_usd from the fixed sizing base `slot_equity_usd`;
        # establish actual initial_equity_usd & peak_equity_usd from the first trusted live snapshot.
        return {
            "mode": "live" if self.live else "dry_run",
            "halted": False,
            "halt_reason": "",
            "pending_flatten": False,
            "flatten_attempts": 0,
            "last_flatten_attempt_ts": 0.0,
            "flatten_last_error": "",
            "flatten_alerted": False,
            "cur_longs": [],
            "cur_shorts": [],
            "last_rebal_slot": "",
            "last_funding_hour": "",
            "peak_initialized": not self.live,
            "initial_equity_usd": None if self.live else init_eq,
            "peak_equity_usd": None if self.live else init_eq,
            "last_equity_usd": None if self.live else init_eq,
            "max_dd_usd": 0.0,
            "virtual_cash_usd": init_eq,
            "virtual_positions": {},  # sym -> {"qty": float, "entry_px": float}
            "cum_fees_usd": 0.0,
            "cum_funding_usd": 0.0,
            "rebalance_count": 0,
            "updated_at": "",
        }

    def _save_state(self) -> None:
        self.state["updated_at"] = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        atomic_write_json(self.state_path, self.state)

    # ------------------------------------------------------------------
    # Market Data & Dynamic Universe
    # ------------------------------------------------------------------
    def fetch_meta_and_ctxs(self) -> tuple[dict[str, dict[str, Any]], list[str]]:
        meta, ctxs = self.info.meta_and_asset_ctxs()
        uni_cfg = self.cfg["universe"]
        excl = {s.upper() for s in uni_cfg.get("exclude_symbols", [])}
        min_vol = float(uni_cfg["min_day_vol_usd"])
        min_oi = float(uni_cfg["min_oi_usd"])
        top_n = int(uni_cfg["top_n"])

        info_map: dict[str, dict[str, Any]] = {}
        ranked: list[tuple[float, str]] = []
        for m, c in zip(meta["universe"], ctxs):
            name = str(m["name"])
            if m.get("isDelisted"):
                continue
            sz_dec = int(m.get("szDecimals", 2))
            self.sz_decimals[name] = sz_dec
            mark_px = float(c.get("markPx") or 0.0)
            mid_px = float(c.get("midPx") or mark_px or 0.0)
            day_vol = float(c.get("dayNtlVlm") or 0.0)
            oi_usd = float(c.get("openInterest") or 0.0) * mark_px
            funding = float(c.get("funding") or 0.0)
            info_map[name] = {
                "sz_decimals": sz_dec,
                "mark_px": mark_px,
                "mid_px": mid_px,
                "day_vol": day_vol,
                "oi_usd": oi_usd,
                "funding": funding,
            }
            if name.upper() in excl or ":" in name:
                continue
            if day_vol >= min_vol and oi_usd >= min_oi and mark_px > 0.0:
                ranked.append((day_vol, name))

        ranked.sort(reverse=True)
        # Fetch slightly more than top_n (top_n + 10) so coins failing the 30d history gate still leave ~top_n
        candidates = [name for _, name in ranked[: top_n + 10]]
        return info_map, candidates

    def fetch_candles_universe(self, candidates: list[str], now_ms: int) -> dict[str, list[dict[str, Any]]]:
        fetch_h = int(self.cfg["universe"]["fetch_history_hours"])
        top_n = int(self.cfg["universe"]["top_n"])
        min_h = int(self.cfg["universe"]["min_history_hours"])
        start_ms = now_ms - fetch_h * 3_600_000

        candles: dict[str, list[dict[str, Any]]] = {}
        for sym in candidates:
            if len(candles) >= top_n:
                break
            bars = None
            for attempt in range(4):
                try:
                    bars = self.info.candles_snapshot(sym, "1h", start_ms, now_ms)
                    break
                except Exception as e:
                    if "429" in str(e) and attempt < 3:
                        backoff = 2.0 * (attempt + 1)
                        log.warning("candles_snapshot(%s) 429 rate-limited — retry in %.1fs", sym, backoff)
                        time.sleep(backoff)
                        continue
                    log.warning("candles_snapshot(%s) failed: %s", sym, e)
                    break
            if bars:
                closed_cnt = sum(1 for b in bars if int(b.get("T", 0)) < now_ms)
                if closed_cnt >= min_h:
                    candles[sym] = bars
            # Gentle 0.90s pacing (~32s total for 35 coins twice/day) keeps HL IP info-weight
            # well under 1200/min and avoids competing with perp-arb-rs / hl-mm-rs.
            time.sleep(0.90)
        return candles

    def fetch_bbo(self, sym: str, fallback_mid: float) -> tuple[float, float]:
        try:
            l2 = self.info.l2_snapshot(sym)
            bids = l2.get("levels", [[], []])[0]
            asks = l2.get("levels", [[], []])[1]
            if bids and asks:
                return float(bids[0]["px"]), float(asks[0]["px"])
        except Exception as e:
            log.debug("l2_snapshot(%s) err: %s", sym, e)
        return fallback_mid * 0.9997, fallback_mid * 1.0003

    # ------------------------------------------------------------------
    # Account Equity, Positions & Hard -$250 Drawdown Kill-Switch
    # ------------------------------------------------------------------
    def get_live_account_state(self) -> tuple[float, dict[str, float]]:
        query_addr = self.vault_addr or self.account_addr
        st = self.info.user_state(query_addr)
        if not isinstance(st, dict):
            raise RuntimeError(f"Invalid user_state payload type: {type(st).__name__}")
        margin = st.get("marginSummary")
        if not isinstance(margin, dict) or margin.get("accountValue") is None:
            raise RuntimeError("Incomplete user_state payload: missing marginSummary.accountValue")
        if "assetPositions" not in st or not isinstance(st["assetPositions"], list):
            raise RuntimeError("Incomplete user_state payload: missing or non-list assetPositions")
        eq = float(margin["accountValue"])
        if not math.isfinite(eq):
            raise RuntimeError(f"Non-finite accountValue in user_state: {eq!r}")
        pos_map: dict[str, float] = {}
        pos_meta: dict[str, dict[str, float]] = {}
        for ap in st["assetPositions"]:
            if not isinstance(ap, dict) or not isinstance(ap.get("position"), dict):
                raise RuntimeError(f"Malformed assetPositions entry in user_state: {ap!r}")
            p = ap["position"]
            coin = str(p.get("coin") or "")
            if not coin or p.get("szi") is None:
                raise RuntimeError(f"Incomplete position entry in user_state: {p!r}")
            szi = float(p["szi"])
            if not math.isfinite(szi):
                raise RuntimeError(f"Non-finite szi for {coin}: {szi!r}")
            if abs(szi) > 1e-12:
                pos_map[coin] = szi
                pos_meta[coin] = {
                    "entry_px": float(p.get("entryPx") or 0.0),
                    "upnl_usd": float(p.get("unrealizedPnl") or 0.0),
                    "liq_px": float(p.get("liquidationPx") or 0.0),
                }
        self._live_pos_meta = pos_meta
        return eq, pos_map

    def get_virtual_account_state(self, info_map: dict[str, dict[str, Any]], now_utc: datetime) -> tuple[float, dict[str, float]]:
        # Accrue hourly HL funding once per UTC hour on virtual positions
        hour_key = now_utc.strftime("%Y-%m-%dT%H")
        apply_fnd = self.state.get("last_funding_hour") != hour_key and bool(self.state.get("virtual_positions"))
        vpos: dict[str, dict[str, float]] = self.state.setdefault("virtual_positions", {})
        cash = float(self.state["virtual_cash_usd"])
        upnl = 0.0
        pos_map: dict[str, float] = {}
        fnd_delta = 0.0
        for sym, rec in list(vpos.items()):
            qty = float(rec["qty"])
            if abs(qty) <= 1e-12:
                continue
            entry_px = float(rec["entry_px"])
            px = info_map.get(sym, {}).get("mid_px") or entry_px
            upnl += qty * (px - entry_px)
            pos_map[sym] = qty
            if apply_fnd:
                fr = float(info_map.get(sym, {}).get("funding") or 0.0)
                fnd_delta -= qty * px * fr

        if apply_fnd:
            cash += fnd_delta
            self.state["virtual_cash_usd"] = cash
            self.state["cum_funding_usd"] = float(self.state.get("cum_funding_usd", 0.0)) + fnd_delta
            self.state["last_funding_hour"] = hour_key

        return cash + upnl, pos_map

    def _emit_flatten_alert(self, message: str) -> None:
        log.error("ALERT [CTA-FLATTEN]: %s", message)
        self.state["flatten_alerted"] = True

    def _query_open_orders_safe(self) -> tuple[bool, list[dict[str, Any]], str]:
        if not self.live:
            return True, [], ""
        query_addr = self.vault_addr or self.account_addr
        try:
            oo = self.info.open_orders(query_addr)
            if not isinstance(oo, list):
                return False, [], f"Invalid open_orders payload: expected list, got {type(oo).__name__}"
            for o in oo:
                if not isinstance(o, dict) or "coin" not in o or "oid" not in o:
                    return False, [], f"Malformed open_orders entry: {o!r}"
            return True, list(oo), ""
        except Exception as e:
            return False, [], f"open_orders failed: {e}"

    @staticmethod
    def _parse_hl_order_response(res: Any, requested_sz: float, limit_px: float) -> dict[str, Any]:
        if not isinstance(res, dict):
            return {"ok": False, "state": "error", "error": f"non-dict response: {res!r}", "filled_sz": 0.0, "avg_px": limit_px}
        if res.get("status") != "ok":
            return {"ok": False, "state": "error", "error": str(res.get("response") or res.get("status") or "status_not_ok"), "filled_sz": 0.0, "avg_px": limit_px}
        statuses = res.get("response", {}).get("data", {}).get("statuses", [])
        if not statuses or not isinstance(statuses[0], dict):
            return {"ok": False, "state": "error", "error": "empty_statuses", "filled_sz": 0.0, "avg_px": limit_px}
        st0 = statuses[0]
        if "error" in st0:
            return {"ok": False, "state": "error", "error": str(st0["error"]), "filled_sz": 0.0, "avg_px": limit_px}
        if "resting" in st0:
            return {"ok": True, "state": "resting", "oid": int(st0["resting"]["oid"]), "filled_sz": 0.0, "avg_px": limit_px}
        if "filled" in st0:
            filled = float(st0["filled"].get("totalSz", requested_sz))
            avg_px = float(st0["filled"].get("avgPx", limit_px))
            return {"ok": True, "state": "filled", "filled_sz": filled, "avg_px": avg_px}
        return {"ok": False, "state": "unknown", "error": f"unexpected status: {st0!r}", "filled_sz": 0.0, "avg_px": limit_px}

    def _cancel_and_confirm_clear(
        self,
        syms: set[str],
        active_oids: dict[str, int],
        uncertain_syms: set[str],
    ) -> list[str]:
        """Cancel resting orders for `syms` and verify via `open_orders` before returning.

        Any symbol whose cancel fails or still appears on `open_orders` (or when `open_orders`
        cannot be queried) is placed in `uncertain_syms` so the caller pauses placing new orders
        for that symbol and never allows two coexisting same-direction risk orders.
        """
        assert self.exchange is not None
        errors: list[str] = []
        attempted_syms: set[str] = set()
        for sym, oid in list(active_oids.items()):
            if sym not in syms:
                continue
            attempted_syms.add(sym)
            try:
                self.exchange.cancel(sym, oid)
            except Exception as e:
                errors.append(f"cancel({sym},{oid}) error: {e}")

        ok_oo, open_orders, oo_err = self._query_open_orders_safe()
        if not ok_oo:
            errors.append(oo_err)
            # Order terminal state is unknown for every symbol with tracked or previously uncertain orders.
            for sym in attempted_syms | (uncertain_syms & syms):
                uncertain_syms.add(sym)
            return errors

        # Cancel any lingering exchange open orders for watched symbols and re-verify once.
        still_open = [o for o in open_orders if o.get("coin") in syms]
        if still_open:
            for o in still_open:
                coin = str(o.get("coin", ""))
                try:
                    self.exchange.cancel(coin, int(o["oid"]))
                except Exception as e:
                    errors.append(f"cancel_sweep({coin},{o.get('oid')}) error: {e}")
            ok_oo2, open_orders2, oo_err2 = self._query_open_orders_safe()
            if not ok_oo2:
                errors.append(oo_err2)
                for o in still_open:
                    uncertain_syms.add(str(o.get("coin", "")))
                return errors
            open_orders = open_orders2

        remaining_by_sym: dict[str, int] = {}
        for o in open_orders:
            coin = str(o.get("coin", ""))
            if coin in syms:
                remaining_by_sym[coin] = int(o["oid"])

        for sym in syms:
            if sym in remaining_by_sym:
                active_oids[sym] = remaining_by_sym[sym]
                uncertain_syms.add(sym)
                errors.append(f"{sym} order {remaining_by_sym[sym]} still open after cancel")
            else:
                active_oids.pop(sym, None)
                uncertain_syms.discard(sym)
        return errors

    def check_drawdown_guard(self, info_map: dict[str, dict[str, Any]], now_utc: datetime) -> tuple[float, dict[str, float], bool]:
        if self.live:
            eq, pos_map = self.get_live_account_state()
        else:
            eq, pos_map = self.get_virtual_account_state(info_map, now_utc)

        if not math.isfinite(eq):
            raise RuntimeError(f"Non-finite account equity snapshot: {eq!r}")

        # Establish real initial/peak equity from the first trusted snapshot (NEVER from sizing base!).
        if not self.state.get("peak_initialized") or self.state.get("peak_equity_usd") is None:
            if self.live and eq <= 0.0:
                raise RuntimeError(f"Untrusted live initial equity snapshot: {eq}")
            if self.state.get("initial_equity_usd") is None:
                self.state["initial_equity_usd"] = eq
            self.state["peak_equity_usd"] = eq
            self.state["peak_initialized"] = True
            log.info(
                "Initialized baseline equity & peak_equity_usd=$%.2f (sizing_base=$%.2f)",
                eq,
                float(self.cfg["slot"]["slot_equity_usd"]),
            )

        peak = max(float(self.state["peak_equity_usd"]), eq)
        dd_usd = peak - eq
        self.state["peak_equity_usd"] = peak
        self.state["last_equity_usd"] = eq
        self.state["max_dd_usd"] = max(float(self.state.get("max_dd_usd", 0.0)), dd_usd)

        kill_usd = float(self.cfg["slot"]["hard_dd_kill_usd"])
        triggered = False
        if not self.state.get("halted") and dd_usd >= kill_usd:
            triggered = True
            reason = f"HARD_DD_KILL: peak=${peak:.2f} eq=${eq:.2f} dd=-${dd_usd:.2f} >= -${kill_usd:.2f}"
            log.error("!!! %s — LOCKING NEW ENTRIES & FLATTENING ALL POSITIONS !!!", reason)
            # Lock entries & persist pending_flatten BEFORE sending any order so crashes/restarts resume safely.
            self.state["halted"] = True
            self.state["halt_reason"] = reason
            self.state["pending_flatten"] = True
            self.state["flatten_attempts"] = 0
            self.state["last_flatten_attempt_ts"] = 0.0
            self.state["flatten_last_error"] = ""
            self.state["flatten_alerted"] = False
            self._save_state()

        if self.state.get("halted") and not self.state.get("pending_flatten"):
            ok_oo_chk, oo_chk, oo_chk_err = self._query_open_orders_safe()
            if pos_map or (not ok_oo_chk) or oo_chk:
                self.state["pending_flatten"] = True
                self.state["flatten_last_error"] = (
                    oo_chk_err
                    if not ok_oo_chk
                    else f"residual_while_halted: pos={pos_map} open_orders={len(oo_chk)}"
                )
                log.error(
                    "Halted bot detected residual exposure/open orders (%s) — re-arming pending_flatten!",
                    self.state["flatten_last_error"],
                )
                self._save_state()

        if self.state.get("pending_flatten"):
            retry_secs = max(0.0, float(self.cfg["execution"].get("flatten_retry_secs", 15.0)))
            now_ts = now_utc.timestamp()
            last_ts = float(self.state.get("last_flatten_attempt_ts") or 0.0)
            attempts = int(self.state.get("flatten_attempts") or 0)

            ok_oo, open_orders, oo_err = self._query_open_orders_safe()
            if not pos_map and ok_oo and not open_orders:
                self.state["pending_flatten"] = False
                self.state["flatten_last_error"] = ""
                log.info("Pending flatten confirmed FLAT (0 positions, 0 open orders).")
            elif triggered or attempts == 0 or (now_ts - last_ts >= retry_secs):
                self.state["flatten_attempts"] = attempts + 1
                self.state["last_flatten_attempt_ts"] = now_ts
                self._save_state()

                flat_res = self.flatten_all(pos_map, info_map)
                eq = flat_res["equity_after"]
                pos_map = flat_res["residual_pos"]
                self.state["last_equity_usd"] = eq

                if flat_res["all_flat"]:
                    self.state["pending_flatten"] = False
                    self.state["flatten_last_error"] = ""
                    log.info(
                        "Flatten succeeded on attempt #%d — confirmed 0 residual positions & 0 open orders.",
                        self.state["flatten_attempts"],
                    )
                else:
                    err_summary = "; ".join(flat_res["errors"]) if flat_res["errors"] else (
                        f"residual_positions={pos_map} open_orders={len(flat_res['open_orders'])}"
                    )
                    self.state["pending_flatten"] = True
                    self.state["flatten_last_error"] = err_summary
                    self._emit_flatten_alert(
                        f"attempt #{self.state['flatten_attempts']} incomplete: {err_summary} (residual={pos_map})"
                    )
            else:
                if not ok_oo and oo_err:
                    self.state["flatten_last_error"] = oo_err

        self._save_state()
        self._write_ledger_snapshot(eq, pos_map, info_map)
        return eq, pos_map, triggered

    # ------------------------------------------------------------------
    # Execution: ALO Maker Chase -> IOC Cleanup (Live) / Virtual Fill (Dry-Run)
    # ------------------------------------------------------------------
    def _execute_delta_live(
        self,
        deltas: dict[str, float],
        info_map: dict[str, dict[str, Any]],
        reduce_only: bool = False,
        return_report: bool = False,
        start_pos_override: dict[str, float] | None = None,
        target_positions: dict[str, float] | None = None,
    ) -> Any:
        assert self.exchange is not None
        ex_cfg = self.cfg["execution"]
        chase_secs = 0 if reduce_only else int(ex_cfg["alo_chase_secs"])
        reprice_secs = max(5, int(ex_cfg["alo_reprice_secs"]))
        slip_frac = float(ex_cfg["ioc_slippage_bps"]) / 1e4
        # Reduce-only flattening MUST clear residuals even below normal min_trade_usd!
        min_trade = 0.0 if reduce_only else float(ex_cfg["min_trade_usd"])

        watched_syms = set(target_positions.keys()) if target_positions is not None else set(deltas.keys())
        active_oids: dict[str, int] = {}
        uncertain_syms: set[str] = set()
        exec_log: list[dict[str, Any]] = []
        errors: list[str] = []

        def result():
            if return_report:
                return {"exec_log": exec_log, "errors": errors, "uncertain_syms": sorted(uncertain_syms)}
            return exec_log

        def execution_positions() -> dict[str, float] | None:
            # Flattening is invoked by the guard itself. Keep that path reduce-only and non-recursive.
            if reduce_only:
                return self.get_live_account_state()[1]
            _, positions, triggered = self.check_drawdown_guard(info_map, datetime.now(timezone.utc))
            if triggered or self.state.get("halted") or self.state.get("pending_flatten"):
                errors.append("Drawdown guard stopped rebalance")
                return None
            return positions

        # Pre-flight: check & clear any pre-existing resting orders on target symbols BEFORE
        # placing the first order so stale orders from a prior round/restart can NEVER cause duplicates!
        preflight_cleared_orders = False
        if watched_syms:
            ok_oo, existing_oo, oo_err = self._query_open_orders_safe()
            if not ok_oo:
                errors.append(oo_err)
                uncertain_syms.update(watched_syms)
            else:
                for o in existing_oo:
                    coin = str(o.get("coin", ""))
                    if coin in watched_syms:
                        active_oids[coin] = int(o["oid"])
                        preflight_cleared_orders = True
                if preflight_cleared_orders:
                    c_errs = self._cancel_and_confirm_clear(watched_syms, active_oids, uncertain_syms)
                    errors.extend(c_errs)

        if reduce_only and start_pos_override is not None and not preflight_cleared_orders and not uncertain_syms:
            start_pos = dict(start_pos_override)
        else:
            start_pos = execution_positions()
            if start_pos is None:
                return result()

        target_pos: dict[str, float] = {}
        if target_positions is not None:
            # Fixed absolute target net positions passed by caller (e.g. run_rebalance / flatten_all):
            # fills occurring during pre-flight cancel NEVER drift the target net position!
            for sym, tgt in target_positions.items():
                cur_q = float(start_pos.get(sym, 0.0))
                if reduce_only:
                    if abs(cur_q) <= 1e-12:
                        continue
                    target_pos[sym] = 0.0 if abs(tgt) <= 1e-12 else tgt
                else:
                    target_pos[sym] = float(tgt)
        else:
            for sym, d_qty in deltas.items():
                cur_q = float(start_pos.get(sym, 0.0))
                if reduce_only:
                    if abs(cur_q) <= 1e-12:
                        continue
                    # Never overshoot past 0 when reducing
                    if cur_q * d_qty >= 0.0:
                        continue
                    tgt = 0.0 if abs(d_qty) >= abs(cur_q) - 1e-12 else (cur_q + d_qty)
                    target_pos[sym] = tgt
                else:
                    target_pos[sym] = cur_q + d_qty

        watched_syms = set(target_pos.keys())
        used_phase1 = False

        # Phase 1: Passive ALO Maker chase at BBO touch (target-net-position reconciled!)
        if chase_secs > 0 and target_pos:
            used_phase1 = True
            deadline = time.time() + chase_secs
            first_iter = True
            while time.time() < deadline:
                if not first_iter and (active_oids or uncertain_syms):
                    c_errs = self._cancel_and_confirm_clear(watched_syms, active_oids, uncertain_syms)
                    errors.extend(c_errs)

                if first_iter:
                    live_pos = start_pos
                    first_iter = False
                else:
                    try:
                        live_pos = execution_positions()
                        if live_pos is None:
                            return result()
                    except Exception as e:
                        errors.append(f"get_live_account_state failed during ALO chase: {e}")
                        log.warning("ALO position query failed: %s — pausing order placement", e)
                        uncertain_syms.update(watched_syms)
                        return result()

                pending_clearable = 0
                for sym, tgt_qty in target_pos.items():
                    if sym in uncertain_syms:
                        log.warning("ALO paused for %s: prior order state unknown", sym)
                        continue
                    cur_q = float(live_pos.get(sym, 0.0))
                    want_delta = tgt_qty - cur_q
                    sz_dec = self.sz_decimals.get(sym, 2)
                    mid = info_map.get(sym, {}).get("mid_px") or 0.0
                    if mid <= 0.0:
                        continue
                    bid, ask = self.fetch_bbo(sym, mid)
                    is_buy = want_delta > 0.0
                    px = round_hl_px(bid if is_buy else ask, sz_dec, is_buy=is_buy)
                    sz = round_hl_sz(abs(want_delta), sz_dec)
                    if sz <= 0.0 or px <= 0.0 or sz * px < min_trade:
                        continue
                    pending_clearable += 1
                    try:
                        res = self.exchange.order(
                            sym, is_buy, sz, px, {"limit": {"tif": "Alo"}}, reduce_only=reduce_only
                        )
                        parsed = self._parse_hl_order_response(res, sz, px)
                        if parsed["state"] == "resting":
                            active_oids[sym] = int(parsed["oid"])
                        elif parsed["state"] == "filled":
                            exec_log.append({
                                "sym": sym,
                                "tif": "Alo",
                                "side": "B" if is_buy else "S",
                                "sz": parsed["filled_sz"],
                                "px": parsed["avg_px"],
                                "ok": True,
                            })
                        else:
                            err_msg = f"ALO {sym} rejected: {parsed.get('error')}"
                            log.warning(err_msg)
                            errors.append(err_msg)
                            exec_log.append({
                                "sym": sym,
                                "tif": "Alo",
                                "side": "B" if is_buy else "S",
                                "sz": sz,
                                "px": px,
                                "ok": False,
                                "error": parsed.get("error"),
                            })
                    except Exception as e:
                        # Order submission may have timed out after hitting the exchange; mark uncertain!
                        uncertain_syms.add(sym)
                        err_msg = f"ALO order {sym} exception: {e}"
                        log.warning(err_msg)
                        errors.append(err_msg)

                if not active_oids and not uncertain_syms:
                    break
                sleep_s = min(reprice_secs, max(0.0, deadline - time.time()))
                if sleep_s <= 0.0:
                    break
                time.sleep(sleep_s)

            # Confirm all resting ALO orders are cancelled before transitioning to Phase 2 IOC!
            if active_oids or uncertain_syms:
                c_errs = self._cancel_and_confirm_clear(watched_syms, active_oids, uncertain_syms)
                errors.extend(c_errs)

        # Phase 2: IOC sweep strictly against fresh post-cancel live positions
        if target_pos:
            if not used_phase1 and not active_oids and not uncertain_syms:
                live_pos = start_pos
            else:
                try:
                    live_pos = execution_positions()
                    if live_pos is None:
                        return result()
                except Exception as e:
                    err_msg = f"get_live_account_state failed before IOC sweep: {e}"
                    log.error(err_msg)
                    errors.append(err_msg)
                    uncertain_syms.update(watched_syms)
                    return result()

            for sym, tgt_qty in target_pos.items():
                if sym in uncertain_syms:
                    # One last check to see if the unknown order cleared before skipping
                    c_errs = self._cancel_and_confirm_clear({sym}, active_oids, uncertain_syms)
                    errors.extend(c_errs)
                    if sym in uncertain_syms:
                        err_msg = f"IOC skipped for {sym}: prior order terminal state still unknown"
                        log.error(err_msg)
                        errors.append(err_msg)
                        continue
                    try:
                        live_pos = execution_positions()
                        if live_pos is None:
                            return result()
                    except Exception as e:
                        errors.append(f"get_live_account_state failed after re-check for {sym}: {e}")
                        uncertain_syms.update(watched_syms)
                        return result()

                cur_q = float(live_pos.get(sym, 0.0))
                want_delta = tgt_qty - cur_q
                if reduce_only:
                    if abs(cur_q) <= 1e-12 or cur_q * want_delta >= 0.0:
                        continue
                    if abs(want_delta) > abs(cur_q):
                        want_delta = -cur_q

                sz_dec = self.sz_decimals.get(sym, 2)
                mid = info_map.get(sym, {}).get("mid_px") or 0.0
                if mid <= 0.0:
                    err_msg = f"IOC skipped for {sym}: missing mid_px"
                    errors.append(err_msg)
                    continue
                bid, ask = self.fetch_bbo(sym, mid)
                is_buy = want_delta > 0.0
                raw_px = ask * (1.0 + slip_frac) if is_buy else bid * (1.0 - slip_frac)
                px = round_hl_px(raw_px, sz_dec, is_buy=not is_buy)
                sz = round_hl_sz(abs(want_delta), sz_dec)
                if sz <= 0.0:
                    if reduce_only and abs(cur_q) > 1e-12:
                        errors.append(f"{sym} residual {cur_q} below exchange min lot (sz_decimals={sz_dec})")
                    continue
                if not reduce_only and sz * mid < min_trade:
                    continue
                try:
                    res = self.exchange.order(
                        sym, is_buy, sz, px, {"limit": {"tif": "Ioc"}}, reduce_only=reduce_only
                    )
                    parsed = self._parse_hl_order_response(res, sz, px)
                    entry = {
                        "sym": sym,
                        "tif": "Ioc",
                        "side": "B" if is_buy else "S",
                        "sz": sz,
                        "filled_sz": parsed.get("filled_sz", 0.0),
                        "limit_px": px,
                        "ok": bool(parsed.get("ok")),
                        "state": parsed.get("state"),
                        "error": parsed.get("error"),
                    }
                    exec_log.append(entry)
                    if not parsed.get("ok"):
                        err_msg = f"IOC {sym} failed: {parsed.get('error')}"
                        log.error(err_msg)
                        errors.append(err_msg)
                    elif parsed.get("filled_sz", 0.0) + 1e-12 < sz:
                        err_msg = f"IOC {sym} partial fill: {parsed.get('filled_sz', 0.0)}/{sz}"
                        log.warning(err_msg)
                        errors.append(err_msg)
                except Exception as e:
                    err_msg = f"IOC order {sym} exception: {e}"
                    log.error(err_msg)
                    errors.append(err_msg)
                    exec_log.append({
                        "sym": sym,
                        "tif": "Ioc",
                        "side": "B" if is_buy else "S",
                        "sz": sz,
                        "limit_px": px,
                        "ok": False,
                        "error": str(e),
                    })

        # Final orphan open-order cleanup check
        if watched_syms:
            c_errs = self._cancel_and_confirm_clear(watched_syms, active_oids, uncertain_syms)
            errors.extend(c_errs)

        return result()

    def _execute_delta_dryrun(
        self,
        deltas: dict[str, float],
        info_map: dict[str, dict[str, Any]],
    ) -> list[dict[str, Any]]:
        fee_frac = float(self.cfg["execution"]["dry_run_fee_oneway_bps"]) / 1e4
        vpos: dict[str, dict[str, float]] = self.state.setdefault("virtual_positions", {})
        cash = float(self.state["virtual_cash_usd"])
        exec_log: list[dict[str, Any]] = []

        for sym, d_qty in deltas.items():
            mid = info_map.get(sym, {}).get("mid_px") or 0.0
            if mid <= 0.0 or abs(d_qty) <= 1e-12:
                continue
            bid, ask = self.fetch_bbo(sym, mid)
            fill_px = ask if d_qty > 0.0 else bid
            notional = abs(d_qty) * fill_px
            fee = notional * fee_frac
            cash -= fee
            self.state["cum_fees_usd"] = float(self.state.get("cum_fees_usd", 0.0)) + fee

            cur = vpos.get(sym, {"qty": 0.0, "entry_px": fill_px})
            old_qty, old_px = float(cur["qty"]), float(cur["entry_px"])
            new_qty = old_qty + d_qty

            # Realize PnL on reducing or flipping leg
            if old_qty * d_qty < 0.0:
                closed_sz = min(abs(old_qty), abs(d_qty))
                side = 1.0 if old_qty > 0.0 else -1.0
                cash += side * closed_sz * (fill_px - old_px)

            if abs(new_qty) * mid < 1.0:
                vpos.pop(sym, None)
            elif old_qty * new_qty > 0.0 and abs(new_qty) > abs(old_qty):
                # Weighted avg entry when increasing position
                w_px = (abs(old_qty) * old_px + abs(d_qty) * fill_px) / abs(new_qty)
                vpos[sym] = {"qty": new_qty, "entry_px": w_px}
            elif old_qty * new_qty < 0.0 or abs(old_qty) <= 1e-12:
                vpos[sym] = {"qty": new_qty, "entry_px": fill_px}
            else:
                vpos[sym] = {"qty": new_qty, "entry_px": old_px}

            exec_log.append(
                {"sym": sym, "tif": "DryRun", "side": "B" if d_qty > 0 else "S", "sz": round(abs(d_qty), 6), "px": fill_px, "notional": round(notional, 2), "fee": round(fee, 4)}
            )

        self.state["virtual_cash_usd"] = cash
        return exec_log

    def flatten_all(self, cur_pos: dict[str, float], info_map: dict[str, dict[str, Any]]) -> dict[str, Any]:
        """Flatten all open positions and verify post-flatten residual exposure & open orders."""
        deltas = {sym: -qty for sym, qty in cur_pos.items() if abs(qty) > 1e-12}
        errors: list[str] = []
        exec_log: list[dict[str, Any]] = []
        if self.live:
            # First cancel any stray account-wide open orders (even on symbols not in cur_pos)
            ok_oo, open_orders, oo_err = self._query_open_orders_safe()
            canceled_any = False
            if not ok_oo:
                errors.append(oo_err)
            elif open_orders and self.exchange is not None:
                canceled_any = True
                for o in open_orders:
                    try:
                        self.exchange.cancel(str(o["coin"]), int(o["oid"]))
                    except Exception as e:
                        errors.append(f"cancel_all({o.get('coin')},{o.get('oid')}) failed: {e}")

            if deltas:
                try:
                    rep = self._execute_delta_live(
                        deltas,
                        info_map,
                        reduce_only=True,
                        return_report=True,
                        start_pos_override=None if (canceled_any or not ok_oo) else cur_pos,
                        target_positions={sym: 0.0 for sym in deltas},
                    )
                    exec_log.extend(rep.get("exec_log") or [])
                    errors.extend(rep.get("errors") or [])
                except Exception as e:
                    errors.append(f"flatten _execute_delta_live failed: {e}")

            # Re-verify actual post-flatten positions & open orders on the exchange.
            # NEVER clear pending_flatten unless account_verified is True AND assetPositions was valid!
            account_verified = False
            try:
                eq_after, residual_pos = self.get_live_account_state()
                account_verified = True
            except Exception as e:
                errors.append(f"post-flatten user_state failed: {e}")
                eq_after = float(self.state.get("last_equity_usd") or 0.0)
                residual_pos = dict(cur_pos)

            ok_oo2, remaining_oo, oo_err2 = self._query_open_orders_safe()
            if not ok_oo2:
                errors.append(oo_err2)
            all_flat = (
                account_verified
                and (len(residual_pos) == 0)
                and ok_oo2
                and (len(remaining_oo) == 0)
            )
            return {
                "all_flat": all_flat,
                "account_verified": account_verified,
                "residual_pos": residual_pos,
                "open_orders": remaining_oo if ok_oo2 else [],
                "errors": errors,
                "exec_log": exec_log,
                "equity_after": eq_after,
            }

        # Dry-run flatten
        if deltas:
            exec_log = self._execute_delta_dryrun(deltas, info_map)
        eq_after, residual_pos = self.get_virtual_account_state(info_map, datetime.now(timezone.utc))
        return {
            "all_flat": len(residual_pos) == 0,
            "residual_pos": residual_pos,
            "open_orders": [],
            "errors": errors,
            "exec_log": exec_log,
            "equity_after": eq_after,
        }

    def _build_position_rows(
        self,
        pos_map: dict[str, float],
        info_map: dict[str, dict[str, Any]],
    ) -> list[dict[str, Any]]:
        cs_longs = set(self.state.get("cur_longs") or [])
        cs_shorts = set(self.state.get("cur_shorts") or [])
        vpos = self.state.get("virtual_positions") or {}
        rows: list[dict[str, Any]] = []
        for sym, qty in pos_map.items():
            if abs(qty) <= 1e-12:
                continue
            mark_px = float(info_map.get(sym, {}).get("mid_px") or info_map.get(sym, {}).get("mark_px") or 0.0)
            if self.live:
                meta = self._live_pos_meta.get(sym) or {}
                entry_px = float(meta.get("entry_px") or 0.0)
                upnl = float(meta["upnl_usd"]) if "upnl_usd" in meta else (qty * (mark_px - entry_px) if entry_px > 0 else 0.0)
            else:
                vrec = vpos.get(sym) or {}
                entry_px = float(vrec.get("entry_px") or mark_px)
                upnl = qty * (mark_px - entry_px) if entry_px > 0 else 0.0
            if mark_px <= 0.0:
                mark_px = entry_px
            notional = qty * mark_px
            ret_pct = ((mark_px / entry_px - 1.0) * (100.0 if qty > 0 else -100.0)) if entry_px > 0 else 0.0
            role = "CS多+TS" if sym in cs_longs else ("CS空+TS" if sym in cs_shorts else "TS趋势")
            rows.append({
                "symbol": sym,
                "role": role,
                "side": "LONG" if qty > 0 else "SHORT",
                "qty": qty,
                "entry_px": entry_px,
                "live_px": mark_px,
                "notional_usd": round(notional, 2),
                "upnl_usd": round(upnl, 2),
                "ret_pct": round(ret_pct, 2),
            })
        rows.sort(key=lambda x: -abs(x["notional_usd"]))
        return rows

    def _write_ledger_snapshot(
        self,
        equity: float,
        pos_map: dict[str, float],
        info_map: dict[str, dict[str, Any]],
    ) -> None:
        pos_rows = self._build_position_rows(pos_map, info_map)
        gross_usd = sum(abs(r["notional_usd"]) for r in pos_rows)
        net_usd = sum(r["notional_usd"] for r in pos_rows)
        upnl_usd = sum(r["upnl_usd"] for r in pos_rows)
        peak_eq = float(self.state.get("peak_equity_usd") if self.state.get("peak_equity_usd") is not None else equity)
        init_eq = float(
            self.state.get("initial_equity_usd")
            if self.state.get("initial_equity_usd") is not None
            else (equity if self.live else self.cfg["slot"]["slot_equity_usd"])
        )
        snap = {
            "slot": self.cfg["slot"]["name"],
            "mode": "live" if self.live else "dry_run",
            "account": self.vault_addr or self.account_addr or "dry_run",
            "halted": bool(self.state.get("halted", False)),
            "halt_reason": str(self.state.get("halt_reason") or ""),
            "pending_flatten": bool(self.state.get("pending_flatten", False)),
            "flatten_attempts": int(self.state.get("flatten_attempts") or 0),
            "flatten_last_error": str(self.state.get("flatten_last_error") or ""),
            "initial_equity_usd": round(init_eq, 2),
            "equity_usd": round(equity, 2),
            "upnl_usd": round(upnl_usd, 2),
            "peak_equity_usd": round(peak_eq, 2),
            "drawdown_usd": round(peak_eq - equity, 2),
            "max_dd_usd": round(float(self.state.get("max_dd_usd", 0.0)), 2),
            "hard_dd_kill_usd": float(self.cfg["slot"]["hard_dd_kill_usd"]),
            "active_positions": len(pos_rows),
            "positions_available": True,
            "positions": pos_rows,
            "gross_notional_usd": round(gross_usd, 2),
            "net_notional_usd": round(net_usd, 2),
            "cum_fees_usd": round(float(self.state.get("cum_fees_usd", 0.0)), 4),
            "cum_funding_usd": round(float(self.state.get("cum_funding_usd", 0.0)), 4),
            "cs_longs": self.state.get("cur_longs", []),
            "cs_shorts": self.state.get("cur_shorts", []),
            "ts_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        }
        atomic_write_json(self.ledger_path, snap)

    # ------------------------------------------------------------------
    # Rebalance Cycle
    # ------------------------------------------------------------------
    def run_rebalance(self, update_cs: bool, slot_key: str) -> TargetPlan | None:
        if self.state.get("halted") or self.state.get("pending_flatten"):
            log.warning(
                "Bot is HALTED/PENDING_FLATTEN (halted=%s pending=%s reason=%s) — skipping rebalance",
                self.state.get("halted"),
                self.state.get("pending_flatten"),
                self.state.get("halt_reason"),
            )
            return None

        now_utc = datetime.now(timezone.utc)
        now_ms = int(now_utc.timestamp() * 1000)
        info_map, candidates = self.fetch_meta_and_ctxs()
        eq, cur_pos, killed = self.check_drawdown_guard(info_map, now_utc)
        if killed:
            return None

        log.info(
            "Rebalance start | slot=%s update_cs=%s eq=$%.2f peak=$%.2f dd=-$%.2f candidates=%d",
            slot_key, update_cs, eq, self.state["peak_equity_usd"],
            self.state["peak_equity_usd"] - eq, len(candidates),
        )
        candles = self.fetch_candles_universe(candidates, now_ms)
        plan = compute_signals_and_targets(
            candles_by_sym=candles,
            cur_longs=list(self.state.get("cur_longs", [])),
            cur_shorts=list(self.state.get("cur_shorts", [])),
            cfg=self.cfg,
            now_ms=now_ms,
            update_cs=update_cs,
        )

        # Compute dollar deltas against current positions with deadband & min_trade filter
        deadband_w = float(self.cfg["execution"]["deadband_w"])
        min_trade = float(self.cfg["execution"]["min_trade_usd"])

        oo_syms: set[str] = set()
        uncertain_syms: set[str] = set()
        if self.live:
            # Always audit & cancel ANY leftover open orders before computing rebalance deltas,
            # including symbols that are flat, removed from target, or already at target (#02c)!
            ok_oo, open_orders, oo_err = self._query_open_orders_safe()
            if not ok_oo:
                log.error("Rebalance aborted: failed to verify open_orders (%s)", oo_err)
                return None
            if open_orders:
                assert self.exchange is not None
                for o in open_orders:
                    coin = str(o["coin"])
                    oid = int(o["oid"])
                    oo_syms.add(coin)
                    try:
                        cres = self.exchange.cancel(coin, oid)
                        if not (isinstance(cres, dict) and cres.get("status") == "ok"):
                            log.warning("Pre-rebalance cancel(%s, %s) non-ok: %s", coin, oid, cres)
                    except Exception as e:
                        log.warning("Pre-rebalance cancel(%s, %s) exception: %s", coin, oid, e)
                ok_oo2, rem_orders, oo_err2 = self._query_open_orders_safe()
                if not ok_oo2:
                    log.error("Pre-rebalance post-cancel open_orders failed: %s", oo_err2)
                    uncertain_syms |= oo_syms
                else:
                    for o in rem_orders:
                        uncertain_syms.add(str(o["coin"]))
                # Re-check drawdown guard against post-cancel live account state so any fills
                # or equity drop observed after pre-flight cancel IMMEDIATELY locks & flattens (#01e)!
                eq, cur_pos, killed = self.check_drawdown_guard(info_map, datetime.now(timezone.utc))
                if killed:
                    return None

        base_eq = eq if self.cfg["slot"].get("use_live_equity_for_sizing") else float(self.cfg["slot"]["slot_equity_usd"])

        all_syms = sorted(set(plan.w_net.keys()) | set(cur_pos.keys()) | oo_syms)
        deltas: dict[str, float] = {}
        target_positions: dict[str, float] = {}
        for sym in all_syms:
            if sym in uncertain_syms:
                log.warning("Skipping rebalance delta for %s: leftover open order not confirmed canceled", sym)
                continue
            px = info_map.get(sym, {}).get("mid_px") or plan.last_close.get(sym, 0.0)
            if px <= 0.0:
                continue
            cur_q = cur_pos.get(sym, 0.0)
            cur_w = (cur_q * px) / max(base_eq, 1.0)
            tgt_w = plan.w_net.get(sym, 0.0)
            diff_w = tgt_w - cur_w
            want_flat = abs(tgt_w) < 1e-6 and abs(cur_q * px) >= 10.5
            if want_flat or (abs(diff_w) >= deadband_w and abs(diff_w * base_eq) >= min_trade):
                tgt_q = 0.0 if want_flat else (tgt_w * base_eq) / px
                d_qty = -cur_q if want_flat else (tgt_q - cur_q)
                if abs(d_qty * px) >= min_trade or want_flat:
                    deltas[sym] = d_qty
                    target_positions[sym] = tgt_q

        if deltas:
            if self.live:
                report = self._execute_delta_live(
                    deltas,
                    info_map,
                    reduce_only=False,
                    target_positions=target_positions,
                    return_report=True,
                )
                if self.state.get("halted") or self.state.get("pending_flatten"):
                    return None
                exec_log = report["exec_log"]
                uncertain_syms.update(report["uncertain_syms"])
            else:
                exec_log = self._execute_delta_dryrun(deltas, info_map)
        else:
            exec_log = []

        # A final fill can cross the limit even if the pre-order snapshot was safe.
        if self.live:
            eq_after, pos_after, killed = self.check_drawdown_guard(info_map, datetime.now(timezone.utc))
            if killed or self.state.get("halted") or self.state.get("pending_flatten"):
                return None
        else:
            eq_after, pos_after = self.get_virtual_account_state(info_map, now_utc)

        self.state["cur_longs"] = plan.new_longs
        self.state["cur_shorts"] = plan.new_shorts
        if not uncertain_syms:
            self.state["last_rebal_slot"] = slot_key
            self.state["rebalance_count"] = int(self.state.get("rebalance_count", 0)) + 1
        else:
            log.error(
                "Rebalance slot=%s left symbols with unverified order or position state: %s — NOT marking slot complete",
                slot_key, sorted(uncertain_syms),
            )

        self.state["last_equity_usd"] = eq_after
        self._save_state()
        self._write_ledger_snapshot(eq_after, pos_after, info_map)

        record = {
            "ts_utc": now_utc.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "slot_key": slot_key,
            "mode": "live" if self.live else "dry_run",
            "update_cs": update_cs,
            "eligible_n": len(plan.eligible_symbols),
            "cs_longs": plan.new_longs,
            "cs_shorts": plan.new_shorts,
            "target_gross_lev": round(plan.gross_lev, 3),
            "target_net_lev": round(plan.net_lev, 3),
            "n_orders": len(exec_log),
            "equity_usd": round(eq_after, 2),
            "orders": exec_log,
        }
        append_jsonl(self.rebal_log_path, record)

        log.info(
            "Rebalance done | eligible=%d CS_L=%s CS_S=%s | gross=%.2fx net=%+.2fx | trades=%d | eq=$%.2f",
            len(plan.eligible_symbols), plan.new_longs, plan.new_shorts,
            plan.gross_lev, plan.net_lev, len(exec_log), eq_after,
        )
        return plan

    def run_daemon(self) -> None:
        stop_flag = {"stop": False}

        def _handle(_sig, _frame):
            stop_flag["stop"] = True

        signal.signal(signal.SIGTERM, _handle)
        signal.signal(signal.SIGINT, _handle)

        ts_hours = set(int(h) for h in self.cfg["engine_ts"]["rebalance_utc_hours"])
        cs_hours = set(int(h) for h in self.cfg["engine_cs"]["rebalance_utc_hours"])
        all_hours = ts_hours | cs_hours
        check_iv = max(30, int(self.cfg["slot"]["dd_check_interval_secs"]))

        log.info(
            "Daemon loop started | rebal_utc=%s cs_utc=%s dd_check=%ds kill=-$%.0f",
            sorted(all_hours), sorted(cs_hours), check_iv, self.cfg["slot"]["hard_dd_kill_usd"],
        )

        # On startup, if halted or pending_flatten, reuse the full check_drawdown_guard()
        # (fetches account + open_orders, keeps halted locked, and resumes flattening if any residual exists!).
        if self.state.get("halted") or self.state.get("pending_flatten"):
            try:
                now_utc = datetime.now(timezone.utc)
                info_map, _ = self.fetch_meta_and_ctxs()
                self.check_drawdown_guard(info_map, now_utc)
            except Exception as e:
                log.exception("Startup halted/pending_flatten check failed: %s", e)

        # On first startup with empty basket, perform initial sync immediately using the current hour key
        # so starting during a scheduled rebalance hour (e.g. 12:53 UTC) never triggers a duplicate immediate run.
        if not self.state.get("last_rebal_slot") and not self.state.get("halted") and not self.state.get("pending_flatten"):
            now_utc = datetime.now(timezone.utc)
            self.run_rebalance(update_cs=True, slot_key=now_utc.strftime("%Y-%m-%dT%H"))

        while not stop_flag["stop"]:
            try:
                now_utc = datetime.now(timezone.utc)
                slot_key = now_utc.strftime("%Y-%m-%dT%H")
                # Trigger 1–2 minutes past UTC boundary so closed 1h candle is guaranteed finalized on HL
                if (
                    now_utc.hour in all_hours
                    and now_utc.minute >= 2
                    and self.state.get("last_rebal_slot") != slot_key
                    and not self.state.get("halted")
                    and not self.state.get("pending_flatten")
                ):
                    self.run_rebalance(update_cs=(now_utc.hour in cs_hours), slot_key=slot_key)
                else:
                    info_map, _ = self.fetch_meta_and_ctxs()
                    self.check_drawdown_guard(info_map, now_utc)
            except Exception as e:
                log.exception("Loop error: %s", e)

            for _ in range(check_iv):
                if stop_flag["stop"]:
                    break
                time.sleep(1)
        log.info("Daemon stopped cleanly.")


def main() -> None:
    ap = argparse.ArgumentParser(description="Goal B Slot 3 Dual-Engine Momentum Barbell Runner")
    ap.add_argument("--config", default="/root/code/entropy/cta-barbell/config.toml")
    ap.add_argument("--env-file", default=None, help="Env file with CTA_HL_PRIVATE_KEY & CTA_HL_ACCOUNT_ADDRESS")
    ap.add_argument("--live", action="store_true", help="Enable live Hyperliquid execution (default: dry-run)")
    ap.add_argument("--once", action="store_true", help="Run a single immediate rebalance cycle and exit")
    ap.add_argument("--unlock", action="store_true", help="Clear HALTED lock and reset peak equity before running")
    args = ap.parse_args()

    cfg = tomllib.loads(Path(args.config).read_text())
    bot = CtaBarbellBot(cfg=cfg, live=args.live, env_file=Path(args.env_file) if args.env_file else None)

    if args.unlock:
        bot.state["halted"] = False
        bot.state["halt_reason"] = ""
        bot.state["pending_flatten"] = False
        bot.state["flatten_last_error"] = ""
        if bot.live:
            try:
                live_eq, _ = bot.get_live_account_state()
                bot.state["peak_equity_usd"] = live_eq
                bot.state["last_equity_usd"] = live_eq
                bot.state["peak_initialized"] = True
            except Exception:
                bot.state["peak_equity_usd"] = bot.state.get("last_equity_usd")
                bot.state["peak_initialized"] = bot.state["peak_equity_usd"] is not None
        else:
            bot.state["peak_equity_usd"] = bot.state.get("last_equity_usd", cfg["slot"]["slot_equity_usd"])
            bot.state["peak_initialized"] = True
        bot._save_state()
        log.info("Cleared HALT lock and reset peak_equity_usd=%s", bot.state["peak_equity_usd"])

    if args.once:
        now_utc = datetime.now(timezone.utc)
        plan = bot.run_rebalance(update_cs=True, slot_key=f"once-{now_utc.strftime('%Y-%m-%dT%H%M')}")
        if plan:
            base_eq = float(cfg["slot"]["slot_equity_usd"])
            print("\n=== TARGET NET PORTFOLIO SNAPSHOT (base=$%.0f) ===" % base_eq)
            print(f"Eligible HL Top coins: {len(plan.eligible_symbols)} | Gross={plan.gross_lev:.2f}x | Net={plan.net_lev:+.2f}x")
            print(f"Engine A CS Longs ({len(plan.new_longs)}): {plan.new_longs}")
            print(f"Engine A CS Shorts({len(plan.new_shorts)}): {plan.new_shorts}")
            rows = sorted(plan.w_net.items(), key=lambda x: -abs(x[1]))
            print(f"\n{'SYM':8s} {'W_CS':>8s} {'W_TS':>8s} {'W_NET':>8s} {'TGT_USD':>10s} {'VOL7D':>7s}")
            for s, wn in rows[:20]:
                print(
                    f"{s:8s} {plan.w_cs.get(s,0.0):+8.3f} {plan.w_ts.get(s,0.0):+8.3f} "
                    f"{wn:+8.3f} {wn*base_eq:+10.1f} {plan.vol_7d.get(s,0.0)*100:6.1f}%"
                )
    else:
        bot.run_daemon()


if __name__ == "__main__":
    main()
