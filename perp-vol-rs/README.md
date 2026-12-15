# perp-vol-rs

Independent Rust low-wear Volume & Open Interest (OI) farming engine for **Bulk**, **Arcus**, and **Lighter / Lighter-RH** (with read-only **Binance-F** 5.6ms toxic-flow leader), engineered for **zero-interference coexistence** on shared API accounts alongside `perp-arb-rs` and `perp-grid-rs`.

## Core Capabilities

- **Dual-Track Volume + OI Architecture**:
  - **Track A (`Bulk ↔ Arcus` M2 Maker-Maker Chase)**: 200% target OI efficiency (both legs count as target Volume & OI), aggressive BBO `PostOnly` hedge chase with dual escape valve (chase timeout + Binance adverse move -> protective `IOC`).
  - **Track B (`Bulk ↔ Lighter` 0bp Booster)**: `0.00 bp` explicit fees across both legs (`Bulk 0bp Maker` + `Lighter 0bp`).
  - **M1 (`CrossMakerTaker`)** & **M4 (`BasisHoldPair`)** also supported per task.
- **Shared-Account Safety First**:
  - **Compile-time prohibition of global `cancel_all`**: `VolVenue` trait only exposes single-order `cancel_order` on `vol`-owned order IDs.
  - **Dynamic `SharedAccountGuard`**: Every 15s reconciles live positions & open orders on all venues, subtracts `vol`-owned positions/orders, and automatically blocks any symbol occupied by `perp-arb-rs` or `perp-grid-rs` (`FOREIGN_OCCUPIED`).
  - **Trade-Level Wear & CPM Attribution**: Calculates `Wear (bps)` and `CPM ($ / $1M)` strictly from `vol`-owned fills — never polluted by `arb` / `grid` equity swings.
  - **Shared API Key Hygiene**: Fresh Lighter `nextNonce` + auto-retry on `21104`, Arcus `X-Timestamp` 401 1x retry, and conservative rate-limit slices (`Bulk 4/10s`, `Arcus 8/10s`, `Lighter 12/min`).
- **Microstructure Cost Compression**:
  - Binance-F 250ms `ToxicGuard` hard-pull
  - 1s post-fill `MarkoutTracker` EWMA
  - Basis-gated entry & time-decaying exit reservation price
  - Organic jitter (order notional, OI hold duration, inter-cycle cooldown)
  - Rolling Wear/CPM circuit breaker + daily burn cap + free-margin anti-liquidation escape valve

## Quick Start

```bash
export PATH="/root/.cargo/bin:$PATH"
cd /root/code/entropy/perp-vol-rs

# 1. Offline unit & integration tests (SimVenue)
cargo test --workspace

# 2. Release build
cargo build --release

# 3. 100% offline simulator + Web UI (http://127.0.0.1:8795/)
./target/release/vol-bot --sim --bind 127.0.0.1:8795

# 4. Safe read-only DRY-RUN against live shared accounts (NO orders placed!)
./target/release/vol-bot \
  --config config/vol.toml \
  --env-file /root/code/entropy/perp-grid-rs/.env \
  --env-file /root/code/entropy/.env \
  --bind 127.0.0.1:8795

# 5. Live mode (tasks seeded from config start PAUSED; start them from UI after verifying conflicts & BBOs)
./target/release/vol-bot \
  --config config/vol.toml \
  --env-file /root/code/entropy/perp-grid-rs/.env \
  --env-file /root/code/entropy/.env \
  --bind 127.0.0.1:8795 \
  --live
```
