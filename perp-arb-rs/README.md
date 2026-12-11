# perp-arb-rs

Lean, single-process, event-driven Rust multi-perp **Maker-Taker arbitrage engine** with a zero-dependency read-only web monitoring dashboard.

Built for low-latency Tokyo deployment across **Arcus**, **Lighter-RH**, **Entropy (`hl:io`)**, and read-only **Binance USD-M Futures** (`bookTicker` price-discovery leader).

## Highlights

- **Single-process Rust (`~30 MB` RAM, `< 0.5 ms` `fill_to_send`)**: Replaces multi-process polling loops with shared WebSocket feeds, fixed-point `BTreeMap` orderbooks, and non-blocking Tokio execution.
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
├── bin/arb-bot/               # CLI entrypoint (--shadow | --probe | --live)
├── crates/
│   ├── arb-core/              # Types, config, fixed-point BTreeMap OrderBook, US equity session
│   ├── arb-venues/            # ExchangeAdapter trait + Arcus, Lighter-RH (C FFI), Hyperliquid/Entropy, Binance-F
│   ├── arb-engine/            # Pricing (USDG FX + Entry-Basis), OMS (CAS), Risk, Event-driven ArbEngine
│   └── arb-telemetry/         # Async JSONL writers (trades/equity/markouts), Prometheus /metrics, /health
├── config/strategy.toml       # Active strategy, risk, session, and symbol configuration
├── dashboard/                 # Read-only web monitor (server.py + index.html)
├── deploy/                    # systemd unit files & nginx reverse-proxy snippet
├── vendor/lighter/            # Lighter signer C header (place official .so binary here)
├── README.md                  # Quick-start and operational guide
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
   - `HL_PRIVATE_KEY`, `HL_WALLET_ADDRESS` (or `ENTROPY_WALLET_ADDRESS`)

## Build & Test

```bash
# Run full unit test suite (29 offline tests across all crates)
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

# 3. Live trading (24h run)
./target/release/arb-bot --live --duration-sec 86400 --config config/strategy.toml --env-file ../.env
```

### systemd Services & Web Dashboard

Unit templates live in [deploy/](file:///root/code/entropy/perp-arb-rs/deploy):
- `deploy/perp-arb-rs.service` — live trading engine (`SIGINT` triggers 2-pass graceful `cancel_all`)
- `deploy/perp-arb-web.service` — read-only dashboard on `127.0.0.1:9101`
- `deploy/nginx-arb-location.inc` — `/arb/` reverse-proxy location with Basic Auth

## Further Reading

See [ARCHITECTURE.md](file:///root/code/entropy/perp-arb-rs/ARCHITECTURE.md) for the complete system design, venue microstructure notes, and production debugging post-mortems.
