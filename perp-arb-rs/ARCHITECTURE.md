# perp-arb-rs Architecture & Production Engineering Notes

This document records the live architecture of `perp-arb-rs` alongside every microstructure discovery, concurrency fix, and strategy upgrade validated during live Tokyo production trading.

---

## 1. System Architecture

```mermaid
flowchart LR
    subgraph Feeds["Shared WS Market Data (1 connection per venue)"]
        BF["Binance USD-M Futures (5.6ms)\nRead-only Crypto Leader"]
        ARC["Arcus WS (17ms)\nL2 + Orders + userFills"]
        HLIO["Entropy hl:io WS (5.8ms)\nUS Equity L2 + Fallback Hedge"]
        LRH["Lighter-RH WS (19ms)\nL2 + account_orders"]
    end

    subgraph Engine["Single-Process Event-Driven Core (Tokio)"]
        BH["BookHub (Fixed-Point BTreeMap)\nDualEwmaBasis + UsdgBasisTracker + ToxicGuard"]
        PR["Pricing Engine\nUSDG FX Strip + Entry-Basis Iron Floor + Session FSM"]
        RK["RiskManager & 4-Level Circuit Breakers\nMargin Floor + Delta Caps + Sustained Stop-Loss"]
        OMS["CAS OrderManager\nPendingPlace/Modify/Cancel + EntryBasisStore"]
    end

    subgraph Exec["1-RTT Execution & Telemetry"]
        EX_A["Arcus REST (Ed25519)\nMonotonic ts_ns + 10s Sliding Pacer"]
        EX_L["Lighter-RH WS sendtx (C FFI .so)\n0bp Taker Hedge + 40rpm Bucket"]
        EX_H["Hyperliquid WS post (EIP-712)\n3x Isolated / 5x Cross + Backoff"]
        TEL["Telemetry & Read-Only Dashboard\nJSONL + /metrics + /api/state (daily PnL)"]
    end

    BF & ARC & HLIO & LRH --> BH --> PR --> RK --> OMS
    OMS --> EX_A & EX_L & EX_H
    OMS -.-> TEL
```

---

## 2. Real Venue Microstructure & Constraints (Tokyo Live Measured)

| Venue | Role | Real Fees (Maker / Taker) | Collateral | Critical Production Constraints |
|---|---|---|---|---|
| **Arcus** | Primary Maker | **0.00 bp** US Equities / **1.50 bp** Crypto | USDC | 10s sliding-window order/modify quota (~30–35/10s); requires strictly monotonic `timestamp` (ns) per account; `userFills` can emit multiple partial fills in the same WS frame |
| **Lighter-RH** | Primary Taker Hedge | **0.00 bp / 0.00 bp** (Standard Account) | **USDG** | Standard 0-fee accounts enforce a **~300 ms Taker speed bump** (`f2h P50 ~318 ms`); ~40 req/min rate limit (capped at 34/min with 12/min hedge reserve); 60-min auth token rotated every 50 min |
| **Entropy (`hl:io`)** | Secondary Book Signal / Fallback Hedge | **0.30 bp / 0.90 bp** | USDC (Unified) | `AAPL/CRCL/GOOGL/MU/META/INTC` are `onlyIsolated: true` (default 15–25x -> auto-lowered to **3x isolated** on boot); `io:NVDA` supports **5x cross**; unified equity formula `ch_eq + (spot.total - spot.hold)`; address-level lifetime write quota `10,000 + $1_volume` (cancels exempt) |
| **Binance-F** | Read-only Crypto Leader | N/A | N/A | 5.6 ms Tokyo RTT via `fstream.binance.com` `bookTicker`; 0.15 bp / 25 ms flicker filter prevents L1 queue-imbalance noise |

---

## 3. Core Strategy Upgrades (Live-Validated)

### 3.1 USDG/USDC FX Stripping (`arb-engine/src/pricing.rs`)
- `UsdgBasisTracker` tracks the cross-sectional median `(maker_usdc_mid / hedge_usdg_mid - 1) * 1e4` across all active pairs (`stable_usdg_fx_bps()`, active once `>= 3` pairs tick, clamped to `[-50, +50] bp`).
- Before computing opening profitability floors (`direct_bid_cap`, `direct_ask_floor`, `bid_profitable`, `ask_profitable`), Lighter-RH BBO is converted into USDC-equivalent terms:
  `fx_hedge_px = hedge_px * (1 + usdg_fx_bps / 1e4)`.
- **Impact**: Eliminates the persistent `-3` to `-6 bp` USDG discount phantom edge that previously caused systematic one-sided Long Arcus / Short Lighter accumulation and unwinding losses.

### 3.2 Persistent `Entry-Basis` Unwind Iron Floor (`engine.rs`, `pricing.rs`)
- Every hedged Maker fill updates `EntryBasisStore` (persisted atomically to `logs/entry_basis.json`) with weighted-average `avg_entry_basis_bps = (maker_fill_px / hedge_fill_px - 1) * 1e4`.
- On reducing quotes:
  - **Long Maker unwind (Ask)**: `exit_basis >= entry_basis + 2 * (maker_fee + hedge_fee) + min_roundtrip_profit_bps` (`4.0 bp` buffer to clear Lighter's 300 ms speed bump).
  - **Short Maker unwind (Bid)**: `exit_basis <= entry_basis - 2 * (maker_fee + hedge_fee) - min_roundtrip_profit_bps`.
  - **Legacy/unknown positions**: Falls back to FX-adjusted parity + `fee_bps + 1.0 bp`.
  - **Dust-free clean close**: When a partial reduce would leave residual notional `< 1.15 * min_notional` (trapped sub-`$10` dust), the reducing order automatically sweeps the full position cleanly to `0`.

### 3.3 Cross-Venue Mutual Hard-Pull & Underwater Emergency Cancel (`engine.rs`)
- **US Equity Cross-Venue Guard**: Monitors pure `mid` (`ofi = 0` to ignore thin pre-market L1 size flickers) across Arcus, Entropy `hl:io`, and Lighter-RH. Any venue moving `>= equity_jump_pull_bps` (`4.5 bp`) within 250 ms triggers a 3.0s sticky hard-pull on the threatened side across all maker venues.
- **Cancel-On-Land**: When an in-flight `PendingPlace` or `PendingModify` returns `OrderStatus::Open`, it re-checks `toxic_state` and immediately cancels if a hard-pull activated while the RPC was in flight.
- **Underwater Emergency Cancel**: If a resting quote drifts `>= 2.5 bp` underwater relative to the newly computed safe target, it bypasses `modify_debounce_ms`; if the venue's modify pacer is saturated or in backoff, it immediately calls `cancel_order` rather than leaving a stale quote exposed.
- **Passive Budget Conservation**: Non-adverse (extra-safe) drifts require `1.5x requote_bps` before modifying, preserving Arcus pacer capacity for defensive moves.

### 3.4 Session & Asset-Class Focus (`config/strategy.toml`)
- **Crypto (`BTC/ETH/SOL/XRP/HYPE/ZEC`)**: Configured `reduce_only = true` because Arcus `1.50 bp` Maker fee against Lighter's `300 ms` Taker speed bump is structurally negative-EV for short-horizon Maker-Taker.
- **US Equities (15 `0/0/0 bp` Arcus → Lighter-RH pairs)**:
  - `equity_extended_reduce_only = true` & `equity_closed_reduce_only = true`: Strictly blocks thin pre-market / after-hours / weekend opens while allowing profitable unwinds.
  - `UsEquitySession::Regular` (`09:30–16:00 America/New_York`, auto-DST): Automatically unlocks symmetric `6.0 bp` (`8.0 bp` for high-beta `META / CRCL / TSLA`) wide-basis mean-reversion.

---

## 4. Production Reliability Fixes Implemented

1. **OMS Atomic CAS (`oms.rs`)**: `finish_place`, `finish_cancel`, and `finish_modify` verify expected `order_id` / `cloid` so delayed HTTP cancel responses can never erase a newly placed resting order after WS delivery.
2. **Non-Blocking Reconciliation (`engine.rs`)**: `reconcile_once` runs on a single-flight `tokio::spawn` with concurrent `join_all` snapshots, eliminating 148 ms event-loop stalls (`f2s = 0.1–0.8 ms`).
3. **Arcus Monotonic Timestamp & 10s Sliding Pacer (`arcus/mod.rs`)**: `AtomicI64` `next_ts_ns()` eliminates concurrent `HTTP 401: request timestamp already used`; local `18/10s` modify / `24/10s` total pacer (`200 ms` spacing) eliminates `account_empty` 429 freezes (`BACKOFF = 0`).
4. **Arcus Same-Frame Fill Coalescing (`arcus/mod.rs`)**: Coalesces multiple partial fills of the same order arriving in one `userFills` WS frame into a single VWAP `FillEvent` before triggering the Lighter-RH hedge.
5. **Hyperliquid Unified Equity & 429 Safety (`hyperliquid/mod.rs`, `risk.rs`)**: Propagates `spotClearinghouseState` HTTP errors via `?`, computes exact unified equity `ch_eq + (spot.total - spot.hold)` (zero order-margin double counting), auto-configures safe leverage on boot (`3x` isolated / `5x` cross), and requires 10s sustained persistence before tripping Level-4 daily-loss halt.
6. **Restart-Proof Daily PnL (`dashboard/server.py`)**: Scans active and archived CST calendar-day `equity.jsonl` / `trades.jsonl`, filters single-venue partial snapshots, persists daily opening equity to `logs/daily_baselines.json`, and serves both stitched full-day and per-run equity curves.

---

## 5. Offline Verification Suite

All **29 unit tests** run 100% offline (`cargo test --offline --workspace`):
- `arb-core` (3): fixed-point orderbook delta/walk, HL 5-sigfig rounding, `America/New_York` US equity session transitions.
- `arb-engine` (13): USDG FX stripping, `Entry-Basis` hard floor (long/short), `EntryBasisStore` VWAP/reduce/flip/persist, extended/symbol `reduce_only` + dust-free clean close, tiny-residual opening floor guard, leader alpha + per-side markout widen, toxic hard-pull, CAS OMS race regressions, risk breakers.
- `arb-telemetry` (1): per-side 1s Markout EWMA with idle decay.
- `arb-venues` (12): Arcus Ed25519 signing, monotonic `ts_ns`, 10s pacer, `userFills` coalescing, `modify` canceled ignore, HL EIP-712 golden vectors, Lighter C FFI leak-free signing, Lighter 8h→1h funding conversion, Lighter RPM hedge reserve, Binance `bookTicker` parser, fill deduper.
