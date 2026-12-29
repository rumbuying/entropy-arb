# perp-arb-rs

[Mode A 开发计划 · 资金费与跨所价差收敛](CARRY_BASIS_PLAN.md)

Lean, single-process, event-driven Rust multi-perp **Dual-Mode arbitrage engine** with a zero-dependency read-only web monitoring dashboard:
- **Mode A (Primary · 24/7)**: Cross-Venue **Funding-Rate + Basis Carry Allocator** (`FundingCarryEngine`) across **Hyperliquid Main (`hl-main`)**, **Lighter Mainnet (`lighter-main`, 0 bp taker, chain 304)**, **Lighter-RH (`lighter-rh`, 0 bp taker, chain 466324, `v1.0.16` `int64` `market_id >= 4095`)**, and **Arcus**, capturing persistent 24h/72h annualized funding spreads (`>= 20%` live / `>= 15%` hist APR) with fee-payback, basis, and 15s single-leg anti-liquidation escape guards.
- **Mode B (Weekday Booster · Mon–Fri `09:30–15:50 ET`)**: Low-latency **20 ms USDC–USDC US Equity Sniper** (`Arcus 0.00 bp Maker → Entropy hl:io 0.90 bp Taker`) across the 5 deepest overlapping equities (`NVDA`, `AAPL`, `GOOGL`, `SNDK`, `MU`), strictly disjoint from Mode A symbols with a 10-minute pre-close MOC auction guard (`15:50–16:00 ET` reduce-only).

## Highlights

- **Single-process Rust (`~22 MB` RAM, `< 0.5 ms` `fill_to_send`)**: Replaces multi-process polling loops with shared WebSocket feeds, fixed-point `BTreeMap` orderbooks, and non-blocking Tokio execution.
- **24/7 Funding-Rate + Basis Carry Allocator (`carry.rs`)**: Polls live + 24h/72h historical funding across `HL Main`, `Lighter Mainnet`, `Lighter-RH`, `Arcus`, and `Entropy hl:io`, filters fleeting spikes, enforces top-3 L2 depth & payback horizon (`<= 48h`), executes non-Lighter leg first with atomic rollback, persists portfolio & scanner state to `logs/carry_state.json`, includes a 15s zero-REST single-leg anti-liquidation escape valve (`max_adverse_move_pct`, `min_liq_distance_pct`, `emergency_free_margin_ratio`), and supports exact **Hyperliquid Unified Account** equity invariance (`SPOT.total` already embeds real-time perp `uPnL`).
- **Dual-Chain Lighter `v1.0.16` 64-bit `MarketIndex` FFI**: Process-wide CGO lock safely shares `lighter-signer-linux-amd64.so` across both **Lighter Mainnet** (`chain_id=304`) and **Lighter-RH** (`chain_id=466324`, including extended `market_id >= 4095`).
- **USDG/USDC FX Stripping**: Tracks cross-sectional implied `USDC/USDG` basis (`UsdgBasisTracker`) and evaluates opening profitability against USDC-equivalent hedge BBO so static USDG peg discounts never generate phantom opening edge.
- **Persistent `Entry-Basis` Unwind Iron Floor**: Persists weighted-average entry basis per `(maker_venue, symbol)` to `logs/entry_basis.json` and strictly enforces `exit_basis >= entry_basis + rt_fees + min_roundtrip_profit_bps` on reducing legs (with dust-free full-position clean close).
- **Multi-Layer Toxic-Flow Defense**:
  - **Crypto**: 5.6 ms Tokyo Binance USD-M Futures `bookTicker` leader with signed EWMA alpha impulse, per-side 1s Markout adverse-selection widen, and 0ms hard-pull.
  - **US Equities**: Cross-venue mutual mid-jump guard across Arcus, Entropy `hl:io`, and Lighter-RH (`>= 4.5 bp / 250 ms` -> 3.0s sticky hard-pull), plus cancel-on-land for in-flight `PendingPlace` / `PendingModify` orders and immediate emergency cancel when resting quotes drift `>= 2.5 bp` underwater under pacer contention.
- **US Equity Session State Machine (`America/New_York`)**: Automatically enforces `reduce_only` during thin Extended/Closed hours (`equity_extended_reduce_only = true`) and unlocks wide-basis mean-reversion automatically at US Regular Market Open (`09:30 ET`).
- **4-Level Hard Risk & Non-Blocking Reconciliation**: Atomic CAS OMS transitions, background single-flight reconciliation with 10s sustained Level-4 daily-loss persistence, per-venue rate-limit pacer & exponential backoff, and automatic safe leverage initialization on Hyperliquid `hl:io` (`3x` isolated for `onlyIsolated` equities, `5x` cross for `io:NVDA`).
- **Lightweight Read-Only Dashboard (`dashboard/`)**: Python 3.11 stdlib server (`127.0.0.1:9101`) with minimalist light/dark UI, restart-proof daily cumulative PnL (`logs/daily_baselines.json`), stitched full-day vs current-run equity chart, live positions, markouts, and log tail.

## Workspace Layout

```text
perp-arb-rs/
├── Cargo.toml                 # Workspace definition (LTO=thin, codegen-units=1)
├── .cargo/config.toml         # Build parallelism cap (jobs=2 for small VPS)
├── bin/arb-bot/               # CLI entrypoint (--shadow | --probe | --live | --flatten-legacy)
├── crates/
│   ├── arb-core/              # Types, config, fixed-point BTreeMap OrderBook, US equity session (15:50 ET MOC guard)
│   ├── arb-venues/            # ExchangeAdapter trait + Arcus, Lighter-RH (v1.0.16 C FFI), Hyperliquid/Entropy, Binance-F
│   ├── arb-engine/            # Mode A FundingCarryEngine, Mode B Pricing (USDG FX + Entry-Basis), OMS (CAS), Risk, ArbEngine
│   └── arb-telemetry/         # Async JSONL writers (trades/equity/markouts), Prometheus /metrics, /health
├── config/strategy.toml       # Active strategy, risk, session, and symbol configuration
├── dashboard/                 # Read-only web monitor (server.py + index.html)
├── deploy/                    # systemd unit files & nginx reverse-proxy snippet
├── vendor/lighter/            # Lighter signer C header (place official .so binary here)
├── README.md                  # Quick-start and operational guide
├── OPERATIONS.md              # Production runbook, maintenance SOP & capital scaling handbook (Chinese)
└── ARCHITECTURE.md            # Detailed architecture, live production findings & lessons learned
```

## Prerequisites & Setup

1. **Lighter Signer Native Library** (not checked into git):
   Copy the official Linux x86_64 signer shared library into `vendor/lighter/`:
   ```bash
   cp /usr/local/lib/python3.11/site-packages/lighter/signers/lighter-signer-linux-amd64.so \
      vendor/lighter/lighter-signer-linux-amd64.so
   ```
2. **Environment Variables (`.env`)**:
   - `ARCUS_API_KEY`, `ARCUS_SECRET_KEY`, `ARCUS_ACCOUNT_INDEX` (optional, default `0`)
   - `LIGHTER_RH_API_KEY_INDEX`, `LIGHTER_RH_API_PRIVATE_KEY`, `LIGHTER_RH_ACCOUNT_INDEX`
   - `LIGHTER_API_KEY_INDEX`, `LIGHTER_API_PRIVATE_KEY`, `LIGHTER_ACCOUNT_INDEX` (optional: enables 0-fee Lighter Mainnet Carry pool)
   - `HL_PRIVATE_KEY`, `HL_ACCOUNT_ADDRESS` (or `ENTROPY_WALLET_ADDRESS`)

## Build & Test

```bash
# Run full unit test suite (36 offline tests across all crates)
cargo test --offline --workspace

# Build optimized release binary
cargo build --offline --release --bin arb-bot
```

## Running

```bash
# 1. Read-only shadow simulation (zero orders sent)
./target/release/arb-bot --shadow --config config/strategy.toml --env-file ../.env

# 2. Small live connectivity probe
./target/release/arb-bot --probe --config config/strategy.toml --env-file ../.env

# 3. Live Dual-Mode trading (24/7 Carry + Mon-Fri US Regular Sniper)
./target/release/arb-bot --live --config config/strategy.toml --env-file ../.env

# 4. Clean reduce-only legacy position flattener (respects ignored_symbols)
./target/release/arb-bot --flatten-legacy --config config/strategy.toml --env-file ../.env
```

### systemd Services & Web Dashboard

Unit templates live in [deploy/](file:///root/code/entropy/perp-arb-rs/deploy):
- `deploy/perp-arb-rs.service` — live trading engine (`SIGINT` triggers 2-pass graceful `cancel_all`)
- `deploy/perp-arb-web.service` — read-only dashboard on `127.0.0.1:9101`
- `deploy/nginx-arb-location.inc` — `/arb/` reverse-proxy location with Basic Auth

## Further Reading

- See [OPERATIONS.md](file:///root/code/entropy/perp-arb-rs/OPERATIONS.md) for the live production status snapshot, strategy principles, daily maintenance SOP, and capital deposit/withdrawal & scaling runbook.
- See [ARCHITECTURE.md](file:///root/code/entropy/perp-arb-rs/ARCHITECTURE.md) for the complete system design, venue microstructure notes, and production debugging post-mortems.
