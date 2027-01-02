use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use vol_core::{
    now_ms, CyclePhase, CycleRecord, FillEvent, Side, TaskStatus, VenueId, VenueLedgerSnapshot,
    VolTaskConfig,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTask {
    pub config: VolTaskConfig,
    pub status: TaskStatus,
    pub status_reason: Option<String>,
    pub cycle_seq: u64,
    pub created_ts_ms: i64,
    pub updated_ts_ms: i64,
    /// Anchor timestamp for rolling-wear circuit breaker (reset when resuming from HALTED_WEAR/HALTED_RISK).
    #[serde(default)]
    pub wear_reset_ts_ms: i64,
    /// Persisted stop intent (`flatten=true` vs `flatten=false`) so restarts preserve exact stop semantics.
    #[serde(default)]
    pub stop_flatten: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTrackedOrder {
    pub task_id: String,
    pub cycle_id: String,
    pub venue: VenueId,
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub reduce_only: bool,
    pub is_hedge: bool,
    pub is_exit: bool,
    pub placed_ts_ms: i64,
    /// True once the order is closed/IOC and awaiting authoritative per-order fill confirmation.
    #[serde(default)]
    pub pending_confirm: bool,
    /// Cumulative filled quantity already booked locally for this order (for terminal-summary delta).
    #[serde(default)]
    pub recorded_filled_qty: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredEvent {
    pub id: i64,
    pub ts_ms: i64,
    pub level: String,
    pub task_id: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WearSnapshot {
    pub ts_ms: i64,
    pub bulk_volume_usd: f64,
    pub arcus_volume_usd: f64,
    pub target_volume_usd: f64,
    pub active_bulk_oi_usd: f64,
    pub active_arcus_oi_usd: f64,
    pub net_pnl_usd: f64,
    pub wear_bps: f64,
    pub cpm_usd_per_m: f64,
}

#[derive(Debug, Default)]
pub struct FillBooking {
    pub qty: f64,
    pub fee_usd: f64,
    pub corrected_cycle: Option<CycleRecord>,
}

pub struct VolStore {
    conn: Mutex<Connection>,
    ledger_path: Option<PathBuf>,
}

impl VolStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite db {}", path.display()))?;
        let ledger_path = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("venue-ledger.json"))
            .or_else(|| Some(PathBuf::from("venue-ledger.json")));
        Self::init(conn, ledger_path)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn, None)
    }

    fn init(conn: Connection, ledger_path: Option<PathBuf>) -> Result<Self> {
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                status_reason TEXT,
                config_json TEXT NOT NULL,
                cycle_seq INTEGER NOT NULL DEFAULT 0,
                created_ts_ms INTEGER NOT NULL,
                updated_ts_ms INTEGER NOT NULL,
                wear_reset_ts_ms INTEGER NOT NULL DEFAULT 0,
                stop_flatten INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS tracked_orders (
                venue TEXT NOT NULL,
                order_id TEXT NOT NULL,
                task_id TEXT NOT NULL,
                record_json TEXT NOT NULL,
                PRIMARY KEY (venue, order_id)
            );
            CREATE INDEX IF NOT EXISTS idx_tracked_orders_task ON tracked_orders(task_id);

            CREATE TABLE IF NOT EXISTS cycles (
                cycle_id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL,
                phase TEXT NOT NULL,
                symbol TEXT NOT NULL,
                started_ts_ms INTEGER NOT NULL,
                settled_ts_ms INTEGER,
                target_volume_usd REAL NOT NULL DEFAULT 0.0,
                net_pnl_usd REAL NOT NULL DEFAULT 0.0,
                wear_bps REAL NOT NULL DEFAULT 0.0,
                record_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_cycles_task_started ON cycles(task_id, started_ts_ms DESC);
            CREATE INDEX IF NOT EXISTS idx_cycles_started ON cycles(started_ts_ms DESC);

            CREATE TABLE IF NOT EXISTS fills (
                dedup_key TEXT PRIMARY KEY,
                task_id TEXT NOT NULL,
                cycle_id TEXT NOT NULL,
                venue TEXT NOT NULL,
                symbol TEXT NOT NULL,
                side TEXT NOT NULL,
                price REAL NOT NULL,
                qty REAL NOT NULL,
                fee_usd REAL NOT NULL,
                is_maker INTEGER NOT NULL,
                ts_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_fills_ts ON fills(ts_ms DESC);

            CREATE TABLE IF NOT EXISTS wear_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts_ms INTEGER NOT NULL,
                bulk_volume_usd REAL NOT NULL,
                arcus_volume_usd REAL NOT NULL,
                target_volume_usd REAL NOT NULL,
                active_bulk_oi_usd REAL NOT NULL,
                active_arcus_oi_usd REAL NOT NULL,
                net_pnl_usd REAL NOT NULL,
                wear_bps REAL NOT NULL,
                cpm_usd_per_m REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_wear_ts ON wear_snapshots(ts_ms DESC);

            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts_ms INTEGER NOT NULL,
                level TEXT NOT NULL,
                task_id TEXT,
                message TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts_ms DESC);

            CREATE TABLE IF NOT EXISTS order_fill_watermarks (
                venue TEXT NOT NULL,
                order_id TEXT NOT NULL,
                recorded_qty REAL NOT NULL DEFAULT 0.0,
                synthetic_covered_qty REAL NOT NULL DEFAULT 0.0,
                updated_ts_ms INTEGER NOT NULL,
                PRIMARY KEY (venue, order_id)
            );
            CREATE TABLE IF NOT EXISTS mm_fill_coverage (
                venue TEXT NOT NULL,
                order_id TEXT NOT NULL,
                client_id TEXT,
                task_id TEXT NOT NULL,
                symbol TEXT NOT NULL,
                side TEXT NOT NULL,
                cycle_id TEXT NOT NULL,
                remaining_fee REAL NOT NULL,
                PRIMARY KEY (venue, order_id)
            );
            CREATE INDEX IF NOT EXISTS idx_mm_coverage_client ON mm_fill_coverage(venue, client_id);
            "#,
        )?;
        // Forward-compatible migration for existing SQLite databases
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN wear_reset_ts_ms INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN stop_flatten INTEGER NOT NULL DEFAULT 0",
            [],
        );
        Ok(Self {
            conn: Mutex::new(conn),
            ledger_path,
        })
    }

    /// Load ALL cycles (no 5000 limit) that had any actual fills/fees, for exact cumulative venue ledger.
    pub fn load_all_cycles(&self) -> Result<Vec<CycleRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT record_json FROM cycles WHERE (target_volume_usd > 0.0 OR net_pnl_usd != 0.0 OR phase != 'SETTLED') ORDER BY started_ts_ms ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                if rec.primary_entry_qty > 1e-12
                    || rec.hedge_entry_qty > 1e-12
                    || rec.primary_fee_usd.abs() > 1e-12
                    || rec.hedge_fee_usd.abs() > 1e-12
                {
                    out.push(rec);
                }
            }
        }
        Ok(out)
    }

    /// Compute and atomically write `<db_dir>/venue-ledger.json` for co-located engines (e.g. perp-arb-rs).
    pub fn compute_and_write_venue_ledger(&self) -> Result<VenueLedgerSnapshot> {
        let cycles = self.load_all_cycles()?;
        let ledger = VenueLedgerSnapshot::from_cycles(&cycles, now_ms());
        if let Some(ref path) = self.ledger_path {
            if let Ok(json_str) = serde_json::to_string_pretty(&ledger) {
                let tmp = path.with_extension("json.tmp");
                if std::fs::write(&tmp, json_str).is_ok() {
                    let _ = std::fs::rename(&tmp, path);
                }
            }
        }
        Ok(ledger)
    }

    pub fn upsert_task(&self, task: &StoredTask) -> Result<()> {
        let cfg_json = serde_json::to_string(&task.config)?;
        let conn = self.conn.lock();
        conn.execute(
            r#"
            INSERT INTO tasks (id, status, status_reason, config_json, cycle_seq, created_ts_ms, updated_ts_ms, wear_reset_ts_ms, stop_flatten)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                status_reason = excluded.status_reason,
                config_json = excluded.config_json,
                cycle_seq = excluded.cycle_seq,
                updated_ts_ms = excluded.updated_ts_ms,
                wear_reset_ts_ms = excluded.wear_reset_ts_ms,
                stop_flatten = excluded.stop_flatten
            "#,
            params![
                task.config.id,
                task.status.as_str(),
                task.status_reason,
                cfg_json,
                task.cycle_seq as i64,
                task.created_ts_ms,
                task.updated_ts_ms,
                task.wear_reset_ts_ms,
                if task.stop_flatten { 1i64 } else { 0i64 }
            ],
        )?;
        Ok(())
    }

    pub fn load_tasks(&self) -> Result<Vec<StoredTask>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT status, status_reason, config_json, cycle_seq, created_ts_ms, updated_ts_ms, wear_reset_ts_ms, stop_flatten FROM tasks ORDER BY created_ts_ms ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let status_s: String = row.get(0)?;
            let status_reason: Option<String> = row.get(1)?;
            let cfg_json: String = row.get(2)?;
            let cycle_seq: i64 = row.get(3)?;
            let created_ts_ms: i64 = row.get(4)?;
            let updated_ts_ms: i64 = row.get(5)?;
            let wear_reset_ts_ms: i64 = row.get(6)?;
            let stop_flatten_i: i64 = row.get(7)?;
            Ok((
                status_s,
                status_reason,
                cfg_json,
                cycle_seq,
                created_ts_ms,
                updated_ts_ms,
                wear_reset_ts_ms,
                stop_flatten_i,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (
                status_s,
                status_reason,
                cfg_json,
                cycle_seq,
                created_ts_ms,
                updated_ts_ms,
                wear_reset_ts_ms,
                stop_flatten_i,
            ) = r?;
            if let Ok(config) = serde_json::from_str::<VolTaskConfig>(&cfg_json) {
                out.push(StoredTask {
                    config,
                    status: TaskStatus::from_str_loose(&status_s),
                    status_reason,
                    cycle_seq: cycle_seq.max(0) as u64,
                    created_ts_ms,
                    updated_ts_ms,
                    wear_reset_ts_ms,
                    stop_flatten: stop_flatten_i != 0,
                });
            }
        }
        Ok(out)
    }

    pub fn upsert_tracked_order(&self, ord: &StoredTrackedOrder) -> Result<()> {
        let rec_json = serde_json::to_string(ord)?;
        let conn = self.conn.lock();
        conn.execute(
            r#"
            INSERT INTO tracked_orders (venue, order_id, task_id, record_json)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(venue, order_id) DO UPDATE SET
                task_id = excluded.task_id,
                record_json = excluded.record_json
            "#,
            params![ord.venue.as_str(), ord.order_id, ord.task_id, rec_json],
        )?;
        Ok(())
    }

    pub fn delete_tracked_order(&self, venue: VenueId, order_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM tracked_orders WHERE venue = ?1 AND order_id = ?2",
            params![venue.as_str(), order_id],
        )?;
        Ok(())
    }

    pub fn load_tracked_orders(&self) -> Result<Vec<StoredTrackedOrder>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT record_json FROM tracked_orders")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(rec) = serde_json::from_str::<StoredTrackedOrder>(&r?) {
                out.push(rec);
            }
        }
        Ok(out)
    }

    pub fn delete_task(&self, task_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM tracked_orders WHERE task_id = ?1", params![task_id])?;
        conn.execute("DELETE FROM tasks WHERE id = ?1", params![task_id])?;
        Ok(())
    }

    pub fn upsert_cycle(&self, cycle: &CycleRecord) -> Result<()> {
        Self::write_cycle(&self.conn.lock(), cycle)
    }

    fn write_cycle(conn: &Connection, cycle: &CycleRecord) -> Result<()> {
        let rec_json = serde_json::to_string(cycle)?;
        conn.execute(
            r#"
            INSERT INTO cycles (
                cycle_id, task_id, phase, symbol, started_ts_ms, settled_ts_ms,
                target_volume_usd, net_pnl_usd, wear_bps, record_json
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(cycle_id) DO UPDATE SET
                phase = excluded.phase,
                settled_ts_ms = excluded.settled_ts_ms,
                target_volume_usd = excluded.target_volume_usd,
                net_pnl_usd = excluded.net_pnl_usd,
                wear_bps = excluded.wear_bps,
                record_json = excluded.record_json
            "#,
            params![
                cycle.cycle_id,
                cycle.task_id,
                cycle.phase.as_str(),
                cycle.symbol,
                cycle.started_ts_ms,
                cycle.settled_ts_ms,
                cycle.target_volume_usd,
                cycle.net_pnl_usd,
                cycle.wear_bps,
                rec_json
            ],
        )?;
        Ok(())
    }

    /// Load unsettled cycles on boot so active hedged OI positions hot-adopt cleanly.
    pub fn load_open_cycles(&self) -> Result<Vec<CycleRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT record_json FROM cycles WHERE phase != 'SETTLED' ORDER BY started_ts_ms ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                if rec.phase != CyclePhase::Settled {
                    out.push(rec);
                }
            }
        }
        Ok(out)
    }

    /// Load recent non-empty cycles (`target_volume_usd > 0` or still open) so hundreds of unfilled
    /// entry-cancel rows NEVER drown out rolling-wear calculations or UI cycle tables.
    pub fn load_recent_filled_cycles(
        &self,
        task_id: Option<&str>,
        since_ts_ms: Option<i64>,
        limit: usize,
    ) -> Result<Vec<CycleRecord>> {
        let conn = self.conn.lock();
        let lim = limit.clamp(1, 5000) as i64;
        let mut out = Vec::new();
        match (task_id, since_ts_ms) {
            (Some(tid), Some(since)) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles WHERE task_id = ?1 AND started_ts_ms >= ?2 AND (target_volume_usd > 0.0 OR phase != 'SETTLED') ORDER BY started_ts_ms DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![tid, since, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
            (Some(tid), None) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles WHERE task_id = ?1 AND (target_volume_usd > 0.0 OR phase != 'SETTLED') ORDER BY started_ts_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![tid, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
            (None, Some(since)) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles WHERE started_ts_ms >= ?1 AND (target_volume_usd > 0.0 OR phase != 'SETTLED') ORDER BY started_ts_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![since, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles WHERE (target_volume_usd > 0.0 OR phase != 'SETTLED') ORDER BY started_ts_ms DESC LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn load_recent_cycles(
        &self,
        task_id: Option<&str>,
        since_ts_ms: Option<i64>,
        limit: usize,
    ) -> Result<Vec<CycleRecord>> {
        let conn = self.conn.lock();
        let lim = limit.clamp(1, 5000) as i64;
        let mut out = Vec::new();
        match (task_id, since_ts_ms) {
            (Some(tid), Some(since)) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles WHERE task_id = ?1 AND started_ts_ms >= ?2 ORDER BY started_ts_ms DESC LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![tid, since, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
            (Some(tid), None) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles WHERE task_id = ?1 ORDER BY started_ts_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![tid, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
            (None, Some(since)) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles WHERE started_ts_ms >= ?1 ORDER BY started_ts_ms DESC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![since, lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
            (None, None) => {
                let mut stmt = conn.prepare(
                    "SELECT record_json FROM cycles ORDER BY started_ts_ms DESC LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![lim], |row| row.get::<_, String>(0))?;
                for r in rows {
                    if let Ok(rec) = serde_json::from_str::<CycleRecord>(&r?) {
                        out.push(rec);
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn insert_fill_idempotent(
        &self,
        task_id: &str,
        cycle_id: &str,
        fill: &FillEvent,
    ) -> Result<bool> {
        let dedup = format!("{}:{}", fill.venue.as_str(), fill.trade_id);
        let side_s = match fill.side {
            vol_core::Side::Buy => "buy",
            vol_core::Side::Sell => "sell",
        };
        let conn = self.conn.lock();
        let inserted = conn.execute(
            r#"
            INSERT OR IGNORE INTO fills (
                dedup_key, task_id, cycle_id, venue, symbol, side, price, qty, fee_usd, is_maker, ts_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            "#,
            params![
                dedup,
                task_id,
                cycle_id,
                fill.venue.as_str(),
                fill.symbol,
                side_s,
                fill.price,
                fill.qty,
                fill.fee_usd,
                if fill.is_maker { 1 } else { 0 },
                fill.ts_ms
            ],
        )?;
        Ok(inserted > 0)
    }

    /// Load persistent cumulative filled quantity already booked for `(venue, order_id)`.
    pub fn load_order_recorded_fill_qty(&self, venue: VenueId, order_id: &str) -> Result<f64> {
        if order_id.is_empty() {
            return Ok(0.0);
        }
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT recorded_qty FROM order_fill_watermarks WHERE venue = ?1 AND order_id = ?2",
        )?;
        let mut rows = stmt.query(params![venue.as_str(), order_id])?;
        if let Some(row) = rows.next()? {
            Ok(row.get::<_, f64>(0)?.max(0.0))
        } else {
            Ok(0.0)
        }
    }

    /// Recover ownership after the tracked order has been removed, including after a restart.
    pub fn covered_order(&self, fill: &FillEvent) -> Result<Option<(String, String)>> {
        let conn = self.conn.lock();
        let side = if fill.side == Side::Buy { "buy" } else { "sell" };
        let (key, value) = if !fill.order_id.is_empty() {
            ("order_id", fill.order_id.as_str())
        } else if let Some(cid) = fill.client_order_id.as_deref().filter(|s| !s.is_empty()) {
            ("client_id", cid)
        } else {
            return Ok(None);
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT task_id, order_id FROM mm_fill_coverage
             WHERE venue=?1 AND {key}=?2 AND symbol=?3 AND side=?4 LIMIT 2"
        ))?;
        let mut rows = stmt.query(params![fill.venue.as_str(), value, fill.symbol, side])?;
        let Some(row) = rows.next()? else { return Ok(None) };
        let owner = (row.get(0)?, row.get(1)?);
        anyhow::ensure!(rows.next()?.is_none(), "ambiguous M5 client order id {value}");
        Ok(Some(owner))
    }

    /// Claim the trade ID, advance order coverage and correct provisional fees in one transaction.
    pub fn record_order_fill_with_watermark(
        &self,
        task_id: &str,
        cycle_id: &str,
        fill: &FillEvent,
        is_synthetic: bool,
        dust: f64,
    ) -> Result<FillBooking> {
        anyhow::ensure!(
            fill.qty.is_finite() && fill.qty > 0.0 && fill.fee_usd.is_finite(),
            "invalid M5 fill quantity or fee"
        );
        let venue = fill.venue.as_str();
        let dedup = format!("{}:{}", venue, fill.trade_id);
        let side = if fill.side == Side::Buy { "buy" } else { "sell" };
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM fills WHERE dedup_key=?1)",
            params![dedup], |r| r.get(0),
        )?;
        if exists {
            return Ok(FillBooking::default());
        }

        // A replay may carry only a client ID after all provisional coverage has been consumed.
        anyhow::ensure!(!fill.order_id.is_empty(), "missing canonical M5 order id");
        let (recorded, covered): (f64, f64) = tx.query_row(
            "SELECT recorded_qty, synthetic_covered_qty FROM order_fill_watermarks
             WHERE venue=?1 AND order_id=?2",
            params![venue, fill.order_id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?.unwrap_or_default();
        let absorbed = if is_synthetic { 0.0 } else { fill.qty.min(covered) };
        let uncovered = fill.qty - absorbed;
        let qty = if uncovered < dust { 0.0 } else { uncovered };
        let fee_usd = fill.fee_usd * (qty / fill.qty);
        let mut adjustment = 0.0;
        let mut corrected_cycle = None;
        let mut booked_cycle = cycle_id.to_owned();
        if is_synthetic && qty > 0.0 {
            tx.execute(
                "INSERT INTO mm_fill_coverage
                 (venue,order_id,client_id,task_id,symbol,side,cycle_id,remaining_fee)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(venue,order_id) DO UPDATE SET
                    remaining_fee=remaining_fee+excluded.remaining_fee",
                params![venue, fill.order_id, fill.client_order_id, task_id, fill.symbol, side, cycle_id, fee_usd],
            )?;
        } else if absorbed > 0.0 {
            // Replace only the covered portion of the provisional fee, even for a settled cycle.
            let coverage: Option<(String, f64)> = tx.query_row(
                "SELECT cycle_id, remaining_fee FROM mm_fill_coverage WHERE venue=?1 AND order_id=?2",
                params![venue, fill.order_id], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            if let Some((original, remaining_fee)) = coverage {
                let provisional = remaining_fee * (absorbed / covered);
                adjustment = fill.fee_usd * (absorbed / fill.qty) - provisional;
                if qty == 0.0 {
                    booked_cycle = original.clone();
                }
                if adjustment.abs() > 1e-12 {
                    let json: String = tx.query_row(
                        "SELECT record_json FROM cycles WHERE cycle_id=?1 AND task_id=?2",
                        params![original, task_id], |r| r.get(0),
                    )?;
                    let mut cycle: CycleRecord = serde_json::from_str(&json)?;
                    cycle.primary_fee_usd += adjustment;
                    cycle.net_pnl_usd -= adjustment;
                    if cycle.target_volume_usd > 1e-6 {
                        cycle.wear_bps = -cycle.net_pnl_usd / cycle.target_volume_usd * 10_000.0;
                        cycle.cpm_usd_per_m = cycle.wear_bps * 100.0;
                    }
                    Self::write_cycle(&tx, &cycle)?;
                    corrected_cycle = Some(cycle);
                }
                if covered - absorbed < dust {
                    tx.execute("DELETE FROM mm_fill_coverage WHERE venue=?1 AND order_id=?2",
                               params![venue, fill.order_id])?;
                } else {
                    tx.execute("UPDATE mm_fill_coverage SET remaining_fee=?3 WHERE venue=?1 AND order_id=?2",
                               params![venue, fill.order_id, remaining_fee - provisional])?;
                }
            }
        }

        tx.execute(
            "INSERT INTO fills
             (dedup_key,task_id,cycle_id,venue,symbol,side,price,qty,fee_usd,is_maker,ts_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![dedup, task_id, booked_cycle, venue, fill.symbol, side, fill.price,
                    qty, fee_usd + adjustment, fill.is_maker, fill.ts_ms],
        )?;
        let remaining = if is_synthetic {
            covered + qty
        } else if covered - absorbed < dust {
            0.0
        } else {
            covered - absorbed
        };
        tx.execute(
            "INSERT INTO order_fill_watermarks
             (venue,order_id,recorded_qty,synthetic_covered_qty,updated_ts_ms)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(venue,order_id) DO UPDATE SET
                recorded_qty=excluded.recorded_qty,
                synthetic_covered_qty=excluded.synthetic_covered_qty,
                updated_ts_ms=excluded.updated_ts_ms",
            params![venue, fill.order_id, recorded + qty, remaining, now_ms()],
        )?;
        tx.commit()?;
        Ok(FillBooking { qty, fee_usd, corrected_cycle })
    }

    pub fn list_recent_fills(&self, limit: usize) -> Result<Vec<serde_json::Value>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT task_id, cycle_id, venue, symbol, side, price, qty, fee_usd, is_maker, ts_ms FROM fills ORDER BY ts_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.clamp(1, 500) as i64], |r| {
            Ok(serde_json::json!({
                "task_id": r.get::<_, String>(0)?,
                "cycle_id": r.get::<_, String>(1)?,
                "venue": r.get::<_, String>(2)?,
                "symbol": r.get::<_, String>(3)?,
                "side": r.get::<_, String>(4)?,
                "price": r.get::<_, f64>(5)?,
                "qty": r.get::<_, f64>(6)?,
                "fee_usd": r.get::<_, f64>(7)?,
                "is_maker": r.get::<_, i64>(8)? != 0,
                "ts_ms": r.get::<_, i64>(9)?,
            }))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_wear_snapshot(&self, snap: &WearSnapshot) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            r#"
            INSERT INTO wear_snapshots (
                ts_ms, bulk_volume_usd, arcus_volume_usd, target_volume_usd,
                active_bulk_oi_usd, active_arcus_oi_usd, net_pnl_usd, wear_bps, cpm_usd_per_m
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            "#,
            params![
                snap.ts_ms,
                snap.bulk_volume_usd,
                snap.arcus_volume_usd,
                snap.target_volume_usd,
                snap.active_bulk_oi_usd,
                snap.active_arcus_oi_usd,
                snap.net_pnl_usd,
                snap.wear_bps,
                snap.cpm_usd_per_m
            ],
        )?;
        // Keep bounded to last 5000 snapshots
        let _ = conn.execute(
            "DELETE FROM wear_snapshots WHERE id NOT IN (SELECT id FROM wear_snapshots ORDER BY id DESC LIMIT 5000)",
            [],
        );
        Ok(())
    }

    pub fn list_wear_snapshots(&self, limit: usize) -> Result<Vec<WearSnapshot>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT ts_ms, bulk_volume_usd, arcus_volume_usd, target_volume_usd, active_bulk_oi_usd, active_arcus_oi_usd, net_pnl_usd, wear_bps, cpm_usd_per_m FROM wear_snapshots ORDER BY ts_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.clamp(1, 2000) as i64], |r| {
            Ok(WearSnapshot {
                ts_ms: r.get(0)?,
                bulk_volume_usd: r.get(1)?,
                arcus_volume_usd: r.get(2)?,
                target_volume_usd: r.get(3)?,
                active_bulk_oi_usd: r.get(4)?,
                active_arcus_oi_usd: r.get(5)?,
                net_pnl_usd: r.get(6)?,
                wear_bps: r.get(7)?,
                cpm_usd_per_m: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.reverse();
        Ok(out)
    }

    pub fn log_event(&self, level: &str, task_id: Option<&str>, message: &str) {
        let conn = self.conn.lock();
        let _ = conn.execute(
            "INSERT INTO events (ts_ms, level, task_id, message) VALUES (?1, ?2, ?3, ?4)",
            params![now_ms(), level, task_id, message],
        );
        let _ = conn.execute(
            "DELETE FROM events WHERE id NOT IN (SELECT id FROM events ORDER BY id DESC LIMIT 3000)",
            [],
        );
    }

    pub fn list_events(&self, limit: usize) -> Result<Vec<StoredEvent>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, ts_ms, level, task_id, message FROM events ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.clamp(1, 500) as i64], |r| {
            Ok(StoredEvent {
                id: r.get(0)?,
                ts_ms: r.get(1)?,
                level: r.get(2)?,
                task_id: r.get(3)?,
                message: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Helper to sum active target OI by venue from non-settled cycles: (bulk, arcus, popdex).
    pub fn summarize_open_oi(cycles: &[CycleRecord]) -> (f64, f64, f64) {
        let mut bulk_oi = 0.0;
        let mut arcus_oi = 0.0;
        let mut popdex_oi = 0.0;
        for c in cycles {
            if c.phase == CyclePhase::Settled {
                continue;
            }
            let p_oi = c.primary_open_qty().abs() * c.primary_entry_vwap();
            let h_oi = c.hedge_open_qty().abs() * c.hedge_entry_vwap();
            match c.primary_venue {
                VenueId::Bulk => bulk_oi += p_oi,
                VenueId::Arcus => arcus_oi += p_oi,
                VenueId::PopDex => popdex_oi += p_oi,
                _ => {}
            }
            match c.hedge_venue {
                VenueId::Bulk => bulk_oi += h_oi,
                VenueId::Arcus => arcus_oi += h_oi,
                VenueId::PopDex => popdex_oi += h_oi,
                _ => {}
            }
        }
        (bulk_oi, arcus_oi, popdex_oi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vol_core::{DirectionPolicy, Side, VolMode};

    #[test]
    fn retry_after_watermark_write_failure() {
        let store = VolStore::open_in_memory().unwrap();
        let mut fill = FillEvent {
            venue: VenueId::SimA, symbol: "ETH".into(),
            trade_id: "manual:ETH:7:0.1".into(), order_id: "7".into(),
            client_order_id: None, side: Side::Buy, price: 3000.0,
            qty: 0.1, fee_usd: 0.0, is_maker: true, ts_ms: 1005,
        };
        // Reject the watermark after both coverage and fill detail have been written.
        store.conn.lock().execute_batch(
            "CREATE TEMP TRIGGER fail_once BEFORE INSERT ON order_fill_watermarks
             BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;"
        ).unwrap();
        let book = |f: &FillEvent, synthetic| {
            store.record_order_fill_with_watermark("t", "c", f, synthetic, 1e-6)
        };
        assert!(book(&fill, true).is_err());
        assert!(store.list_recent_fills(10).unwrap().is_empty());
        assert!(store.covered_order(&fill).unwrap().is_none());
        assert_eq!(store.load_order_recorded_fill_qty(fill.venue, "7").unwrap(), 0.0);
        store.conn.lock().execute_batch("DROP TRIGGER fail_once").unwrap();
        let retry = book(&fill, true).unwrap();
        fill.trade_id = "exchange-trade-1".into();
        let late = book(&fill, false).unwrap();
        let booked: f64 = store.list_recent_fills(10).unwrap().iter()
            .map(|row| row["qty"].as_f64().unwrap()).sum();
        assert_eq!(retry.qty, 0.1);
        assert_eq!(late.qty, 0.0);
        assert!((booked - 0.1).abs() < 1e-9);
        fill.order_id.clear();
        assert_eq!(book(&fill, false).unwrap().qty, 0.0);
    }

    #[test]
    fn store_persists_tasks_cycles_and_dedups_fills() {
        let store = VolStore::open_in_memory().unwrap();
        let cfg = VolTaskConfig {
            id: "bulk-arcus-main".into(),
            name: "Bulk <-> Arcus".into(),
            mode: VolMode::CrossMakerMaker,
            asset_class: vol_core::AssetClass::Crypto,
            primary_venue: VenueId::Bulk,
            hedge_venue: VenueId::Arcus,
            count_hedge_as_target: true,
            symbols: vec!["ETH".into(), "SOL".into()],
            notional_per_cycle_usd: 300.0,
            size_jitter_pct: 0.2,
            daily_target_volume_usd: 50_000.0,
            daily_burn_cap_usd: 15.0,
            rolling_wear_warn_bps: 2.2,
            rolling_wear_halt_bps: 3.5,
            rolling_wear_window_usd: 15_000.0,
            hold_min_secs: 900,
            hold_max_secs: 2700,
            cooldown_min_secs: 60,
            cooldown_max_secs: 180,
            entry_offset_bps: 0.0,
            max_entry_adverse_basis_bps: 2.5,
            exit_start_edge_bps: 1.5,
            exit_end_edge_bps: -0.5,
            chase_timeout_ms: 2500,
            chase_adverse_bps: 2.0,
            toxic_jump_bps: 1.8,
            equity_jump_pull_bps: 4.5,
            eod_flatten_equity: true,
            ioc_slippage_bps: 25.0,
            max_order_age_secs: 120,
            direction_policy: DirectionPolicy::Auto,
            min_funding_carry_apr_pct: 0.0,
            carry_extend_hold_max_secs: 0,
            leverage: 4,
            max_concurrent_cycles: 1,
            require_zero_fee_hedge: false,
            entry_fair_pull_bps: 0.0,
            entry_requote_ms: 3500,
            mm_max_pos_notional_usd: 600.0,
            mm_min_spread_bps: 0.8,
            mm_edge_bps: 0.35,
            mm_inv_skew_bps: 4.0,
            mm_lag_arm_bps: 0.0,
            mm_min_requote_ms: 2000,
            mm_deadband_bps: 0.8,
            mm_hard_stop_bps: 45.0,
            mm_exit_tighten_secs: 60,
        };
        store
            .upsert_task(&StoredTask {
                config: cfg.clone(),
                status: TaskStatus::Running,
                status_reason: None,
                cycle_seq: 1,
                created_ts_ms: 1000,
                updated_ts_ms: 1000,
                wear_reset_ts_ms: 0,
                stop_flatten: false,
            })
            .unwrap();
        let tasks = store.load_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].config.id, "bulk-arcus-main");

        let mut cyc = CycleRecord::new("cyc-1".into(), &cfg, "ETH".into(), Side::Buy, 0.1, 900, 1000);
        cyc.phase = CyclePhase::Holding;
        store.upsert_cycle(&cyc).unwrap();
        assert_eq!(store.load_open_cycles().unwrap().len(), 1);

        let fill = FillEvent {
            venue: VenueId::Bulk,
            symbol: "ETH".into(),
            trade_id: "t-1".into(),
            order_id: "o-1".into(),
            client_order_id: None,
            side: Side::Buy,
            price: 3000.0,
            qty: 0.1,
            fee_usd: 0.0,
            is_maker: true,
            ts_ms: 1005,
        };
        assert!(store.insert_fill_idempotent(&cfg.id, &cyc.cycle_id, &fill).unwrap());
        assert!(!store.insert_fill_idempotent(&cfg.id, &cyc.cycle_id, &fill).unwrap());
    }
}
