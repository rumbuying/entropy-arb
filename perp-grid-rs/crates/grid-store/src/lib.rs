use anyhow::Result;
use grid_core::{
    now_ms, AccountSnapshot, ExchangeOrder, FillEvent, FundingEvent, GridConfig, GridRecord,
    GridStatus, Side, VenueId,
};
use parking_lot::Mutex;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::str::FromStr;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRow {
    pub id: i64,
    pub grid_id: Option<String>,
    pub level: String,
    pub event_type: String,
    pub message: String,
    pub detail_json: Option<String>,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EquityRow {
    pub venue: String,
    pub equity_usd: f64,
    pub free_margin_usd: f64,
    pub margin_used_usd: f64,
    pub ts_ms: i64,
}

/// Clean 6-table SQLite WAL store.
/// Written ONLY on state changes, fills, and periodic snapshots — ZERO hot-path polling scans!
pub struct GridStore {
    conn: Mutex<Connection>,
}

impl GridStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS grids (
                id TEXT PRIMARY KEY,
                venue TEXT NOT NULL,
                symbol TEXT NOT NULL,
                status TEXT NOT NULL,
                status_reason TEXT,
                config_json TEXT NOT NULL,
                effective_qty REAL NOT NULL,
                trailing_shifts INTEGER NOT NULL DEFAULT 0,
                realized_pnl REAL NOT NULL DEFAULT 0.0,
                total_fees REAL NOT NULL DEFAULT 0.0,
                total_funding REAL NOT NULL DEFAULT 0.0,
                completed_cycles INTEGER NOT NULL DEFAULT 0,
                state_json TEXT NOT NULL DEFAULT '{}',
                created_ts INTEGER NOT NULL,
                updated_ts INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS grid_orders (
                order_id TEXT PRIMARY KEY,
                grid_id TEXT NOT NULL,
                client_order_id TEXT,
                symbol TEXT NOT NULL,
                side TEXT NOT NULL,
                price REAL NOT NULL,
                qty REAL NOT NULL,
                filled_qty REAL NOT NULL DEFAULT 0.0,
                reduce_only INTEGER NOT NULL DEFAULT 0,
                is_stop INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                updated_ts INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_grid_orders_grid ON grid_orders(grid_id, status);

            CREATE TABLE IF NOT EXISTS fills (
                fill_id TEXT PRIMARY KEY,
                grid_id TEXT NOT NULL,
                venue TEXT NOT NULL,
                symbol TEXT NOT NULL,
                order_id TEXT NOT NULL,
                side TEXT NOT NULL,
                price REAL NOT NULL,
                qty REAL NOT NULL,
                fee_usd REAL NOT NULL DEFAULT 0.0,
                is_maker INTEGER NOT NULL DEFAULT 1,
                ts_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_fills_grid_ts ON fills(grid_id, ts_ms DESC);

            CREATE TABLE IF NOT EXISTS funding_payments (
                payment_id TEXT PRIMARY KEY,
                grid_id TEXT,
                venue TEXT NOT NULL,
                symbol TEXT NOT NULL,
                amount_usd REAL NOT NULL,
                ts_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_funding_grid_ts ON funding_payments(grid_id, ts_ms DESC);

            CREATE TABLE IF NOT EXISTS equity_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                venue TEXT NOT NULL,
                equity_usd REAL NOT NULL,
                free_margin_usd REAL NOT NULL,
                margin_used_usd REAL NOT NULL,
                ts_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_equity_venue_ts ON equity_snapshots(venue, ts_ms DESC);

            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                grid_id TEXT,
                level TEXT NOT NULL,
                event_type TEXT NOT NULL,
                message TEXT NOT NULL,
                detail_json TEXT,
                ts_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_events_grid_ts ON events(grid_id, id DESC);
            ",
        )?;
        // Idempotent migration for existing SQLite databases created before state_json existed
        let _ = conn.execute(
            "ALTER TABLE grids ADD COLUMN state_json TEXT NOT NULL DEFAULT '{}'",
            [],
        );
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn upsert_grid(&self, rec: &GridRecord) -> Result<()> {
        let cfg_json = serde_json::to_string(&rec.config)?;
        let state_json = serde_json::to_string(&serde_json::json!({
            "anchor_level": rec.anchor_level,
            "open_lots": rec.open_lots,
            "grid_profit_usd": rec.grid_profit_usd,
            "non_grid_realized_pnl_usd": rec.non_grid_realized_pnl_usd,
            "accounting_version": rec.accounting_version,
            "unstuck_realized_loss_usd": rec.unstuck_realized_loss_usd,
            "overlay_state": rec.overlay_state,
        }))?;
        let c = self.conn.lock();
        c.execute(
            "INSERT INTO grids (
                id, venue, symbol, status, status_reason, config_json, effective_qty,
                trailing_shifts, realized_pnl, total_fees, total_funding, completed_cycles,
                state_json, created_ts, updated_ts
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                status_reason = excluded.status_reason,
                config_json = excluded.config_json,
                effective_qty = excluded.effective_qty,
                trailing_shifts = excluded.trailing_shifts,
                realized_pnl = excluded.realized_pnl,
                total_fees = excluded.total_fees,
                total_funding = excluded.total_funding,
                completed_cycles = excluded.completed_cycles,
                state_json = excluded.state_json,
                updated_ts = excluded.updated_ts",
            params![
                rec.config.id,
                rec.config.venue.as_str(),
                rec.config.symbol,
                rec.status.as_str(),
                rec.status_reason,
                cfg_json,
                rec.effective_qty_per_grid,
                rec.trailing_shifts_done as i64,
                rec.realized_pnl_usd,
                rec.total_fees_usd,
                rec.total_funding_usd,
                rec.completed_cycles as i64,
                state_json,
                rec.created_ts,
                rec.updated_ts,
            ],
        )?;
        Ok(())
    }

    pub fn list_grids(&self) -> Result<Vec<GridRecord>> {
        #[derive(serde::Deserialize, Default)]
        struct PersistedState {
            #[serde(default)]
            anchor_level: Option<usize>,
            #[serde(default)]
            open_lots: Vec<grid_core::LotEntry>,
            #[serde(default)]
            grid_profit_usd: Option<f64>,
            #[serde(default)]
            non_grid_realized_pnl_usd: f64,
            #[serde(default)]
            accounting_version: u32,
            #[serde(default)]
            unstuck_realized_loss_usd: f64,
            #[serde(default)]
            overlay_state: grid_core::OverlayRuntimeState,
        }

        let c = self.conn.lock();
        let mut stmt = c.prepare(
            "SELECT status, status_reason, config_json, effective_qty, trailing_shifts,
                    realized_pnl, total_fees, total_funding, completed_cycles, state_json, created_ts, updated_ts
             FROM grids ORDER BY created_ts DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let status_s: String = row.get(0)?;
            let status_reason: Option<String> = row.get(1)?;
            let cfg_json: String = row.get(2)?;
            let eff_qty: f64 = row.get(3)?;
            let shifts: i64 = row.get(4)?;
            let rpnl: f64 = row.get(5)?;
            let fees: f64 = row.get(6)?;
            let funding: f64 = row.get(7)?;
            let cycles: i64 = row.get(8)?;
            let state_json: String = row.get::<_, Option<String>>(9)?.unwrap_or_else(|| "{}".into());
            let created_ts: i64 = row.get(10)?;
            let updated_ts: i64 = row.get(11)?;
            Ok((
                status_s,
                status_reason,
                cfg_json,
                eff_qty,
                shifts,
                rpnl,
                fees,
                funding,
                cycles,
                state_json,
                created_ts,
                updated_ts,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (
                status_s,
                status_reason,
                cfg_json,
                eff_qty,
                shifts,
                rpnl,
                fees,
                funding,
                cycles,
                state_json,
                created_ts,
                updated_ts,
            ) = item?;
            let config: GridConfig = serde_json::from_str(&cfg_json)?;
            let status = GridStatus::from_str(&status_s).unwrap_or(GridStatus::Paused);
            let st: PersistedState = serde_json::from_str(&state_json).unwrap_or_default();
            out.push(GridRecord {
                config,
                status,
                status_reason,
                effective_qty_per_grid: eff_qty,
                trailing_shifts_done: shifts.max(0) as u32,
                realized_pnl_usd: rpnl,
                grid_profit_usd: st.grid_profit_usd.unwrap_or(rpnl),
                non_grid_realized_pnl_usd: st.non_grid_realized_pnl_usd,
                total_fees_usd: fees,
                total_funding_usd: funding,
                completed_cycles: cycles.max(0) as u64,
                anchor_level: st.anchor_level,
                open_lots: st.open_lots,
                accounting_version: st.accounting_version,
                unstuck_realized_loss_usd: st.unstuck_realized_loss_usd,
                overlay_state: st.overlay_state,
                created_ts,
                updated_ts,
            });
        }
        Ok(out)
    }

    pub fn replace_open_orders(&self, grid_id: &str, orders: &[ExchangeOrder]) -> Result<()> {
        let mut c = self.conn.lock();
        let tx = c.transaction()?;
        tx.execute(
            "DELETE FROM grid_orders WHERE grid_id = ?1 AND status = 'open'",
            params![grid_id],
        )?;
        for o in orders {
            tx.execute(
                "INSERT INTO grid_orders (
                    order_id, grid_id, client_order_id, symbol, side, price, qty,
                    filled_qty, reduce_only, is_stop, status, updated_ts
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'open', ?11)
                ON CONFLICT(order_id) DO UPDATE SET
                    filled_qty = excluded.filled_qty,
                    status = excluded.status,
                    updated_ts = excluded.updated_ts",
                params![
                    o.order_id,
                    grid_id,
                    o.client_order_id,
                    o.symbol,
                    o.side.as_str(),
                    o.price,
                    o.qty,
                    o.filled_qty,
                    if o.reduce_only { 1 } else { 0 },
                    if o.is_stop { 1 } else { 0 },
                    o.ts_ms,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert_fill(&self, grid_id: &str, fill: &FillEvent) -> Result<bool> {
        let c = self.conn.lock();
        let n = c.execute(
            "INSERT OR IGNORE INTO fills (
                fill_id, grid_id, venue, symbol, order_id, side, price, qty, fee_usd, is_maker, ts_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                fill.fill_id,
                grid_id,
                fill.venue.as_str(),
                fill.symbol,
                fill.order_id,
                fill.side.as_str(),
                fill.price,
                fill.qty,
                fill.fee_usd,
                if fill.is_maker { 1 } else { 0 },
                fill.ts_ms,
            ],
        )?;
        Ok(n > 0)
    }

    pub fn list_fills(&self, grid_id: &str, limit: usize) -> Result<Vec<FillEvent>> {
        let c = self.conn.lock();
        let mut stmt = c.prepare(
            "SELECT fill_id, venue, symbol, order_id, side, price, qty, fee_usd, is_maker, ts_ms
             FROM fills WHERE grid_id = ?1 ORDER BY ts_ms DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![grid_id, limit as i64], |r| {
            let venue_s: String = r.get(1)?;
            let side_s: String = r.get(4)?;
            Ok(FillEvent {
                fill_id: r.get(0)?,
                venue: VenueId::from_str(&venue_s).unwrap_or(VenueId::Sim),
                symbol: r.get(2)?,
                order_id: r.get(3)?,
                client_order_id: None,
                side: if side_s == "sell" {
                    Side::Sell
                } else {
                    Side::Buy
                },
                price: r.get(5)?,
                qty: r.get(6)?,
                fee_usd: r.get(7)?,
                is_maker: r.get::<_, i64>(8)? != 0,
                ts_ms: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Returns ALL fills for a grid in exact chronological order (`ts_ms ASC, rowid ASC`) for
    /// deterministic LIFO lot & grid-profit accounting rebuilds.
    pub fn list_fills_asc(&self, grid_id: &str) -> Result<Vec<FillEvent>> {
        let c = self.conn.lock();
        let mut stmt = c.prepare(
            "SELECT fill_id, venue, symbol, order_id, side, price, qty, fee_usd, is_maker, ts_ms
             FROM fills WHERE grid_id = ?1 ORDER BY ts_ms ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![grid_id], |r| {
            let venue_s: String = r.get(1)?;
            let side_s: String = r.get(4)?;
            Ok(FillEvent {
                fill_id: r.get(0)?,
                venue: VenueId::from_str(&venue_s).unwrap_or(VenueId::Sim),
                symbol: r.get(2)?,
                order_id: r.get(3)?,
                client_order_id: None,
                side: if side_s == "sell" {
                    Side::Sell
                } else {
                    Side::Buy
                },
                price: r.get(5)?,
                qty: r.get(6)?,
                fee_usd: r.get(7)?,
                is_maker: r.get::<_, i64>(8)? != 0,
                ts_ms: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn insert_funding(&self, grid_id: Option<&str>, ev: &FundingEvent) -> Result<bool> {
        let c = self.conn.lock();
        let n = c.execute(
            "INSERT OR IGNORE INTO funding_payments (payment_id, grid_id, venue, symbol, amount_usd, ts_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                ev.payment_id,
                grid_id,
                ev.venue.as_str(),
                ev.symbol,
                ev.amount_usd,
                ev.ts_ms,
            ],
        )?;
        Ok(n > 0)
    }

    pub fn list_funding(&self, grid_id: &str, limit: usize) -> Result<Vec<FundingEvent>> {
        let c = self.conn.lock();
        let mut stmt = c.prepare(
            "SELECT payment_id, venue, symbol, amount_usd, ts_ms
             FROM funding_payments WHERE grid_id = ?1 ORDER BY ts_ms DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![grid_id, limit as i64], |r| {
            let venue_s: String = r.get(1)?;
            Ok(FundingEvent {
                payment_id: r.get(0)?,
                venue: VenueId::from_str(&venue_s).unwrap_or(VenueId::Sim),
                symbol: r.get(2)?,
                amount_usd: r.get(3)?,
                ts_ms: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_equity(&self, snap: &AccountSnapshot) -> Result<()> {
        let c = self.conn.lock();
        c.execute(
            "INSERT INTO equity_snapshots (venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                snap.venue.as_str(),
                snap.equity_usd,
                snap.free_margin_usd,
                snap.margin_used_usd,
                snap.ts_ms,
            ],
        )?;
        // Keep last 5,000 snapshots per venue (~17 days at 5m intervals)
        c.execute(
            "DELETE FROM equity_snapshots WHERE venue = ?1 AND id NOT IN (
                SELECT id FROM equity_snapshots WHERE venue = ?1 ORDER BY id DESC LIMIT 5000
            )",
            params![snap.venue.as_str()],
        )?;
        Ok(())
    }

    pub fn list_equity(&self, venue: Option<&str>, limit: usize) -> Result<Vec<EquityRow>> {
        let c = self.conn.lock();
        let mut out = Vec::new();
        if let Some(v) = venue {
            let mut stmt = c.prepare(
                "SELECT venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms
                 FROM equity_snapshots WHERE venue = ?1 ORDER BY ts_ms DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![v, limit as i64], |r| {
                Ok(EquityRow {
                    venue: r.get(0)?,
                    equity_usd: r.get(1)?,
                    free_margin_usd: r.get(2)?,
                    margin_used_usd: r.get(3)?,
                    ts_ms: r.get(4)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = c.prepare(
                "SELECT venue, equity_usd, free_margin_usd, margin_used_usd, ts_ms
                 FROM equity_snapshots ORDER BY ts_ms DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |r| {
                Ok(EquityRow {
                    venue: r.get(0)?,
                    equity_usd: r.get(1)?,
                    free_margin_usd: r.get(2)?,
                    margin_used_usd: r.get(3)?,
                    ts_ms: r.get(4)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        out.reverse();
        Ok(out)
    }

    pub fn log_event(
        &self,
        grid_id: Option<&str>,
        level: &str,
        event_type: &str,
        message: &str,
        detail: Option<&serde_json::Value>,
    ) {
        let detail_json = detail.map(|v| v.to_string());
        let c = self.conn.lock();
        let _ = c.execute(
            "INSERT INTO events (grid_id, level, event_type, message, detail_json, ts_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![grid_id, level, event_type, message, detail_json, now_ms()],
        );
        // Bounded retention (latest 5,000 events)
        let _ = c.execute(
            "DELETE FROM events WHERE id <= (SELECT MAX(id) - 5000 FROM events)",
            [],
        );
    }

    pub fn list_events(&self, grid_id: Option<&str>, limit: usize) -> Result<Vec<EventRow>> {
        let c = self.conn.lock();
        let mut out = Vec::new();
        if let Some(gid) = grid_id {
            let mut stmt = c.prepare(
                "SELECT id, grid_id, level, event_type, message, detail_json, ts_ms
                 FROM events WHERE grid_id = ?1 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![gid, limit as i64], |r| {
                Ok(EventRow {
                    id: r.get(0)?,
                    grid_id: r.get(1)?,
                    level: r.get(2)?,
                    event_type: r.get(3)?,
                    message: r.get(4)?,
                    detail_json: r.get(5)?,
                    ts_ms: r.get(6)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = c.prepare(
                "SELECT id, grid_id, level, event_type, message, detail_json, ts_ms
                 FROM events ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |r| {
                Ok(EventRow {
                    id: r.get(0)?,
                    grid_id: r.get(1)?,
                    level: r.get(2)?,
                    event_type: r.get(3)?,
                    message: r.get(4)?,
                    detail_json: r.get(5)?,
                    ts_ms: r.get(6)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grid_core::{
        DriftPolicy, GridDirection, GridSpacing, OrderPolicy, OutOfRangeMode, StopMode,
    };

    #[test]
    fn test_store_roundtrip_and_fill_dedup() {
        let store = GridStore::open_in_memory().unwrap();
        let rec = GridRecord {
            config: GridConfig {
                id: "g-1234".into(),
                name: "Test".into(),
                venue: VenueId::Bulk,
                symbol: "HYPE-USD".into(),
                direction: GridDirection::Long,
                spacing: GridSpacing::Arithmetic,
                lower_price: 73.0,
                upper_price: 82.0,
                grid_count: 20,
                total_margin_usd: 450.0,
                margin_buffer_pct: 12.0,
                leverage: 10,
                qty_per_grid: Some(1.0),
                policy: OrderPolicy::PostOnly,
                stop_mode: StopMode::None,
                stop_lower_price: None,
                stop_upper_price: None,
                soft_stop_confirm_secs: 10,
                out_of_range: OutOfRangeMode::Hold,
                trailing_step_limit: None,
                min_free_margin_usd: 20.0,
                min_liq_distance_pct: 10.0,
                drift_policy: DriftPolicy::Adopt,
                adopt_existing_position: true,
                max_active_orders_per_side: None,
                ..GridConfig::default()
            },
            status: GridStatus::Running,
            status_reason: None,
            effective_qty_per_grid: 1.0,
            trailing_shifts_done: 0,
            realized_pnl_usd: 1.5,
            grid_profit_usd: 2.0,
            non_grid_realized_pnl_usd: -0.5,
            total_fees_usd: 0.0,
            total_funding_usd: 0.25,
            completed_cycles: 3,
            anchor_level: Some(7),
            open_lots: vec![grid_core::LotEntry { price: 74.0, qty: 1.0 }],
            accounting_version: grid_core::ACCOUNTING_VERSION_LIFO_V2,
            unstuck_realized_loss_usd: 0.0,
            overlay_state: grid_core::OverlayRuntimeState {
                phase: grid_core::OverlayPhase::ProtectiveHedge,
                shadow_qty: -0.05,
                shadow_avg_entry: 74.5,
                shadow_trades: 2,
                ..Default::default()
            },
            created_ts: 1000,
            updated_ts: 2000,
        };
        store.upsert_grid(&rec).unwrap();
        let list = store.list_grids().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].config.id, "g-1234");
        assert_eq!(
            list[0].overlay_state.phase,
            grid_core::OverlayPhase::ProtectiveHedge
        );
        assert_eq!(list[0].overlay_state.shadow_trades, 2);
        assert_eq!(list[0].completed_cycles, 3);

        let f = FillEvent {
            venue: VenueId::Bulk,
            symbol: "HYPE-USD".into(),
            fill_id: "f1".into(),
            order_id: "o1".into(),
            client_order_id: None,
            side: Side::Buy,
            price: 73.45,
            qty: 1.0,
            fee_usd: 0.0,
            is_maker: true,
            ts_ms: 2001,
        };
        assert!(store.insert_fill("g-1234", &f).unwrap());
        assert!(!store.insert_fill("g-1234", &f).unwrap()); // idempotent!
    }
}
