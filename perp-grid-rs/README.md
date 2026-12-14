# perp-grid-rs

A single-process, self-healing, multi-venue Rust perpetual grid trading engine designed to replace all legacy Python grid workers (`entropy-grid` + `entropy-grid-workers/{bulk,ondo,arcus}`) with **zero impact** on `perp-arb-rs`.

## Why It Replaces the Legacy Python Grid Stack

- **No `NEEDS_ATTENTION` deadlocks**: Uses a 5-state FSM (`RUNNING`, `DEGRADED`, `HOLDING_ONLY`, `PAUSED`, `STOPPED`). Transient exchange/network glitches enter `DEGRADED` with exponential backoff and self-heal automatically as soon as the venue recovers.
- **Stateless-convergent reconciler**: Every reconcile tick computes the exact desired order ladder from live exchange `(position, open_orders, bbo)` — immune to duplicate fills, missed WS frames, partial dust fills, or process restarts.
- **Zero-disruption restarts**: `SIGINT` shuts down cleanly without cancelling resting exchange orders or flattening positions; the next boot hot-adopts all resting orders & positions in `< 2s`.
- **Single binary for all 5 venues**: Supports **Bulk**, **Hyperliquid**, **Lighter / Lighter-RH (0-fee)**, **Arcus**, and **Ondo** (+ `Sim` for offline testing) inside one process (`< 30 MB` RAM, `< 0.5%` CPU idle).
- **Full strategy feature set**:
  - Directions: `long` / `short` / `neutral`
  - Spacing: `arithmetic` / `geometric`
  - Order execution: `post_only` (in-memory BBO crossing guard — no wasted ALO rejects) / `gtc`
  - Risk protection: `none` / `soft_stop` (sustained mark-price breach) / `native_stop` (Hyperliquid & Bulk V4 native triggers; never cancels/recreates during REST blindness)
  - Out-of-range behavior: `hold` (automatic `HOLDING_ONLY`, auto-resumes on re-entry), `trailing_up`, `trailing_down`, `trailing_both`, `stop_flat`
  - Active-order windowing (`max_active_orders_per_side`) to conserve exchange margin & rate limits
  - Seamless existing-position takeover (`adopt_existing_position = true` or 1-click **接管** in UI)
  - Rate-limited Telegram & generic Webhook (Feishu/Slack/Discord) alerts
  - Embedded dark-terminal Web UI & REST API (relative `./api/` paths — works at `/` or behind Nginx `/grid/`)

## Workspace Layout

| Crate | Purpose |
| --- | --- |
| `crates/grid-core` | Pure deterministic math, precision/sig-fig rounding, stateless ladder planner, order reconciler, trailing shift engine |
| `crates/grid-venues` | Venue adapters (`bulk`, `hyperliquid`, `lighter`, `arcus`, `ondo`, `sim`) with pure-Rust Ed25519/EIP-712/HMAC signers + Lighter C FFI |
| `crates/grid-store` | Bundled SQLite WAL persistence (6 tables, bounded pruning, idempotent fill/funding dedup) |
| `crates/grid-engine` | Dual-plane (WS + REST) self-healing runtime, CAS OMS pending-action guard, deduped alerter |
| `crates/grid-web` | Embedded Axum REST API + single-page dark-terminal UI |
| `bin/grid-bot` | Unified CLI entry point (`--config`, `--env-file`, `--db`, `--bind`, `--live`, `--sim`) |

## Quick Start

```bash
export PATH="/root/.cargo/bin:$PATH"
cd /root/code/entropy/perp-grid-rs

# Run all unit & integration tests (offline via SimVenue + protocol golden vectors)
cargo test --workspace

# Build release binary
cargo build --release

# Safe dry-run (NO live orders placed; defaults to dry-run unless --live is passed)
./target/release/grid-bot \
  --config config/grid.toml \
  --env-file .env \
  --bind 127.0.0.1:8799 \
  --sim
```

## HTTP API Reference

- `GET /health` — Health check (`{"ok": true, "service": "perp-grid-rs"}`)
- `GET /api/status` — Venues, connectivity, account equity/positions, active grids, limits
- `GET /api/markets?venue=bulk` — Market catalog & live BBOs
- `POST /api/preview` — Margin, grid spacing, and initial ladder preview before creating (`GridConfig` body)
- `GET /api/grids` / `POST /api/grids` — List or create a grid (`{"config": {...}, "auto_start": true}`)
- `GET /api/grids/:id` — Grid details, desired vs resting orders, live BBO & PnL
- `POST /api/grids/:id/start` or `/resume` — Start / resume grid
- `POST /api/grids/:id/pause` — Pause grid (cancels resting grid orders, keeps position)
- `POST /api/grids/:id/adjust` — Live-update bounds, margin, stop settings, or out-of-range policy
- `POST /api/grids/:id/stop` — Stop grid (`{"flatten": true|false, "reason": "..."}`)
- `POST /api/grids/:id/reconcile` — Trigger immediate reconcile
- `GET /api/grids/:id/fills` / `/funding` / `/events` — Grid audit history
- `GET /api/events` & `GET /api/equity?venue=bulk` — Global events & equity snapshots
- `POST /api/emergency/cancel-all` — Cancel all open orders on a venue (`{"venue": "bulk"}`)

## Production Cutover & Bulk `HYPE-USD` Takeover SOP

> **Zero-impact guarantee**: `perp-grid-rs` lives exclusively in `/root/code/entropy/perp-grid-rs`, uses dedicated `GRID_*` environment variables, and never touches `/root/code/entropy/perp-arb-rs` or `perp-arb-rs.service`.

1. **Populate secrets**:
   ```bash
   cp /root/code/entropy/perp-grid-rs/.env.example /root/code/entropy/perp-grid-rs/.env
   chmod 600 /root/code/entropy/perp-grid-rs/.env
   # Fill in GRID_BULK_OWNER / GRID_BULK_SECRET, GRID_HL_*, GRID_LIGHTER_*, GRID_ARCUS_*, GRID_ONDO_*, alerts
   ```
2. **Verify in parallel dry-run first** (while legacy services are still untouched):
   ```bash
   ./target/release/grid-bot --config config/grid.toml --env-file .env --bind 127.0.0.1:8799
   # Open http://127.0.0.1:8799/ (or curl /api/status) and verify Bulk HYPE-USD position is visible
   ```
3. **Stop legacy Python grid services** (do NOT touch `perp-arb-rs*`!):
   ```bash
   systemctl disable --now \
     entropy-grid-web.service entropy-grid-worker.service \
     entropy-grid-bulk-web.service entropy-grid-bulk-worker.service \
     entropy-grid-ondo-web.service entropy-grid-ondo-worker.service \
     entropy-grid-arcus-web.service entropy-grid-arcus-worker.service
   ```
4. **Install & start `perp-grid-rs.service`** (now free to bind `127.0.0.1:8789`):
   ```bash
   cp /root/code/entropy/perp-grid-rs/deploy/perp-grid-rs.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now perp-grid-rs.service
   journalctl -u perp-grid-rs.service -f
   ```
5. **Switch Nginx `/grid/`** (keep `location = /` portal intact):
   - Replace the 4 legacy grid `include` directives for `/grid/...` with `deploy/nginx-grid-location.inc`, test with `nginx -t`, and run `systemctl reload nginx`.
6. **Adopt the live Bulk `HYPE-USD` position (`~5.0768 HYPE` long from legacy `g-295bfc0fe49a4ebc`)**:
   - Open `/grid/` → locate the `Bulk · HYPE-USD` position in the **持仓 (Venue Positions)** panel → click **一键接管 (Adopt)** (auto-fills `adopt_existing_position: true`, `direction: long`, range/grid defaults) — OR via API:
   ```bash
   curl -sS -X POST http://127.0.0.1:8789/api/grids \
     -H 'Content-Type: application/json' \
     -d '{
       "auto_start": true,
       "config": {
         "id": "bulk-hype-takeover",
         "name": "Bulk HYPE-USD 接管",
         "venue": "bulk",
         "symbol": "HYPE-USD",
         "direction": "long",
         "spacing": "arithmetic",
         "lower_price": 73.0,
         "upper_price": 82.0,
         "grid_count": 20,
         "total_margin_usd": 450.0,
         "leverage": 10,
         "qty_per_grid": 1.01536243,
         "policy": "post_only",
         "stop_mode": "none",
         "out_of_range": "hold",
         "adopt_existing_position": true,
         "max_active_orders_per_side": 8
       }
     }'
   ```
   - Because `adopt_existing_position` is `true`, `perp-grid-rs` will **NOT** double-buy the existing `5.0768 HYPE`: if mark price is below `73.0`, it automatically enters `HOLDING_ONLY` with take-profit sell orders waiting above (`73.0..82.0`) and resumes full two-sided grid quoting the moment price re-enters `[73.0, 82.0]`.
