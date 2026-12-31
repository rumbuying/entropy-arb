//! Bounded, non-blocking event log sink and common metadata schema for Mode A basis observation.
//!
//! Design invariants (CARRY_BASIS_PLAN.md §06 & §08):
//! - Separate disk files (`basis_events.jsonl`, `basis_ledger.jsonl`, `basis_observer_state.json`).
//! - Bounded coalescing queue for quote/observation events (overwrites stale un-flushed entry for the
//!   same key when full, counting dropped events).
//! - Fill/ledger events track gaps explicitly (`fill_gap_detected`), pausing new profit-seeking
//!   basis recommendations without blocking the live engine.
//! - Disk/IO failures (disk full, read-only path, permission error) never panic or block the hot path.
//! - Only internal account aliases are recorded; credentials are never logged.

use arb_core::{CarryBasisConfig, VenueId};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::fs::{create_dir_all, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;
use tracing::warn;

pub const BASIS_EVENT_SCHEMA_VERSION: u32 = 1;
const MAX_EVENT_LOG_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB per raw shard (~8-10 MiB gzipped)
const MAX_EVENT_LOG_ROTATIONS: usize = 40; // ~40 compressed shards (~350-400 MiB total) -> >25 days retention

/// Compute a deterministic 16-hex-char digest of `[carry.basis]` config for event replay provenance.
pub fn basis_config_digest(cfg: &CarryBasisConfig) -> String {
    let serialized = serde_json::to_string(cfg).unwrap_or_default();
    // Deterministic FNV-1a 64-bit hash (zero extra crate dependency, identical across platforms/restarts)
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in serialized.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Common header attached to every Mode A basis observation / execution / settlement event (§06).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BasisEventHeader {
    pub schema_version: u32,
    pub ts_us: i64,
    pub config_digest: String,
    pub decision_id: String,
    pub position_id: Option<String>,
    pub position_version: u64,
    pub symbol: String,
    /// Unified direction label: `"short_S_long_L"`
    pub direction: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub short_account_alias: String,
    pub long_account_alias: String,
}

impl BasisEventHeader {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ts_us: i64,
        config_digest: &str,
        decision_id: String,
        position_id: Option<String>,
        position_version: u64,
        symbol: &str,
        short_venue: VenueId,
        long_venue: VenueId,
    ) -> Self {
        Self {
            schema_version: BASIS_EVENT_SCHEMA_VERSION,
            ts_us,
            config_digest: config_digest.to_string(),
            decision_id,
            position_id,
            position_version,
            symbol: symbol.to_uppercase(),
            direction: "short_S_long_L".to_string(),
            short_venue,
            long_venue,
            short_account_alias: short_venue.account_alias().to_string(),
            long_account_alias: long_venue.account_alias().to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BasisEventEnvelope {
    pub event_kind: String,
    #[serde(flatten)]
    pub header: BasisEventHeader,
    pub payload: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BasisSinkHealth {
    pub events_written: u64,
    pub ledger_written: u64,
    pub quote_coalesced: u64,
    pub quote_dropped: u64,
    pub fill_gaps: u64,
    pub fill_gap_active: bool,
    pub write_errors: u64,
    pub last_write_error: Option<String>,
}

struct CoalescingQueue {
    cap: usize,
    order: VecDeque<String>,
    items: HashMap<String, String>,
}

impl CoalescingQueue {
    fn new(cap: usize) -> Self {
        let cap = cap.max(16);
        Self {
            cap,
            order: VecDeque::with_capacity(cap),
            items: HashMap::with_capacity(cap),
        }
    }

    /// Push a serialized quote/observation line keyed by `coalesce_key`.
    /// Returns `(replaced_existing, evicted_oldest)`.
    fn push(&mut self, key: String, line: String) -> (bool, bool) {
        if let Some(slot) = self.items.get_mut(&key) {
            *slot = line;
            return (true, false);
        }
        let mut evicted = false;
        while self.order.len() >= self.cap {
            if let Some(old_k) = self.order.pop_front() {
                self.items.remove(&old_k);
                evicted = true;
            }
        }
        self.order.push_back(key.clone());
        self.items.insert(key, line);
        (false, evicted)
    }

    fn pop_front(&mut self) -> Option<String> {
        while let Some(k) = self.order.pop_front() {
            if let Some(line) = self.items.remove(&k) {
                return Some(line);
            }
        }
        None
    }
}

struct CriticalQueue {
    cap: usize,
    items: VecDeque<String>,
}

impl CriticalQueue {
    fn new(cap: usize) -> Self {
        let cap = cap.max(64);
        Self {
            cap,
            items: VecDeque::with_capacity(cap),
        }
    }

    /// Returns `false` if queue is full (indicating a critical fill/ledger gap!).
    fn push(&mut self, line: String) -> bool {
        if self.items.len() >= self.cap {
            return false;
        }
        self.items.push_back(line);
        true
    }

    fn pop_front(&mut self) -> Option<String> {
        self.items.pop_front()
    }
}

/// Non-blocking, failure-isolated JSONL sink for Mode A basis events & cashflow ledger.
pub struct BasisEventSink {
    event_path: PathBuf,
    ledger_path: PathBuf,
    quote_q: Mutex<CoalescingQueue>,
    ledger_q: Mutex<CriticalQueue>,
    notify: Notify,
    events_written: AtomicU64,
    ledger_written: AtomicU64,
    quote_coalesced: AtomicU64,
    quote_dropped: AtomicU64,
    fill_gaps: AtomicU64,
    fill_gap_active: AtomicBool,
    write_errors: AtomicU64,
    last_write_error: Mutex<Option<String>>,
    last_warn_ts_us: AtomicU64,
}

impl BasisEventSink {
    pub fn new(
        log_dir: impl AsRef<Path>,
        event_file: &str,
        ledger_file: &str,
        quote_queue_cap: usize,
        ledger_queue_cap: usize,
    ) -> Arc<Self> {
        let dir = log_dir.as_ref();
        let _ = create_dir_all(dir);
        Arc::new(Self {
            event_path: dir.join(event_file),
            ledger_path: dir.join(ledger_file),
            quote_q: Mutex::new(CoalescingQueue::new(quote_queue_cap)),
            ledger_q: Mutex::new(CriticalQueue::new(ledger_queue_cap)),
            notify: Notify::new(),
            events_written: AtomicU64::new(0),
            ledger_written: AtomicU64::new(0),
            quote_coalesced: AtomicU64::new(0),
            quote_dropped: AtomicU64::new(0),
            fill_gaps: AtomicU64::new(0),
            fill_gap_active: AtomicBool::new(false),
            write_errors: AtomicU64::new(0),
            last_write_error: Mutex::new(None),
            last_warn_ts_us: AtomicU64::new(0),
        })
    }

    /// Spawn dedicated async flusher that drains queues without ever holding locks during I/O.
    pub fn spawn_writer(self: &Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let sink = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                sink.flush_all_sync();
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            sink.flush_all_sync();
                            break;
                        }
                    }
                    _ = sink.notify.notified() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                }
            }
        });
    }

    /// Non-blocking enqueue of a quote/decision observation event with coalescing key.
    pub fn enqueue_observation(&self, coalesce_key: String, env: &BasisEventEnvelope) {
        let Ok(line) = serde_json::to_string(env) else {
            return;
        };
        let (replaced, evicted) = self.quote_q.lock().push(coalesce_key, line);
        if replaced {
            self.quote_coalesced.fetch_add(1, Ordering::Relaxed);
        }
        if evicted {
            self.quote_dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.notify.notify_one();
    }

    /// Non-blocking enqueue of a critical execution/fill/ledger event.
    /// If the critical queue is full, raises `fill_gap_active` and logs a rate-limited alert.
    pub fn enqueue_ledger(&self, env: &BasisEventEnvelope) -> bool {
        let Ok(line) = serde_json::to_string(env) else {
            return false;
        };
        let ok = self.ledger_q.lock().push(line);
        if !ok {
            self.mark_fill_gap("basis ledger queue overflow");
        } else {
            self.notify.notify_one();
        }
        ok
    }

    pub fn mark_fill_gap(&self, reason: &str) {
        self.fill_gaps.fetch_add(1, Ordering::Relaxed);
        self.fill_gap_active.store(true, Ordering::Release);
        self.rate_limited_warn(&format!(
            "[BASIS-FILL-GAP] critical fill/ledger gap detected ({reason}) — pausing new basis profit recommendations until reconciled"
        ));
    }

    pub fn clear_fill_gap(&self) {
        self.fill_gap_active.store(false, Ordering::Release);
    }

    pub fn is_fill_gap_active(&self) -> bool {
        self.fill_gap_active.load(Ordering::Acquire)
    }

    /// Drain all currently queued events to disk without panicking or blocking callers on IO errors.
    pub fn flush_all_sync(&self) {
        let mut ledger_batch = Vec::new();
        {
            let mut lq = self.ledger_q.lock();
            while let Some(line) = lq.pop_front() {
                ledger_batch.push(line);
            }
        }
        if !ledger_batch.is_empty() {
            match self.append_lines(&self.ledger_path, &ledger_batch) {
                Ok(n) => {
                    self.ledger_written.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) => {
                    self.record_write_error(&self.ledger_path, e);
                    self.mark_fill_gap("ledger disk write failure");
                }
            }
        }

        let mut quote_batch = Vec::new();
        {
            let mut qq = self.quote_q.lock();
            while let Some(line) = qq.pop_front() {
                quote_batch.push(line);
            }
        }
        if !quote_batch.is_empty() {
            self.rotate_event_log_if_needed();
            match self.append_lines(&self.event_path, &quote_batch) {
                Ok(n) => {
                    self.events_written.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) => {
                    self.record_write_error(&self.event_path, e);
                }
            }
        }
    }

    fn rotate_event_log_if_needed(&self) {
        self.rotate_event_log_if_over(MAX_EVENT_LOG_BYTES, MAX_EVENT_LOG_ROTATIONS);
    }

    /// Rotate `self.event_path` when it is a regular file exceeding `max_bytes`, asynchronously
    /// gzip-compress the rotated shard (preserving 14-30+ days in <400 MiB), and prune archives
    /// beyond `max_archives`. Never touches special files such as `/dev/full`.
    pub fn rotate_event_log_if_over(&self, max_bytes: u64, max_archives: usize) -> Option<PathBuf> {
        let Ok(meta) = std::fs::metadata(&self.event_path) else {
            return None;
        };
        if !meta.is_file() || meta.len() < max_bytes {
            return None;
        }
        let parent = self
            .event_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let file_name = self
            .event_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("basis_events.jsonl")
            .to_string();
        let (stem, ext) = match file_name.rsplit_once('.') {
            Some((s, e)) => (s.to_string(), format!(".{e}")),
            None => (file_name.clone(), String::new()),
        };
        let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
        let mut rotated = parent.join(format!("{stem}.{stamp}{ext}"));
        let mut seq = 1u32;
        while rotated.exists() || PathBuf::from(format!("{}.gz", rotated.display())).exists() {
            rotated = parent.join(format!("{stem}.{stamp}-{seq}{ext}"));
            seq += 1;
        }
        if std::fs::rename(&self.event_path, &rotated).is_err() {
            return None;
        }

        // Compress rotated shard & enforce bounded retention in a detached thread (zero hot-path latency).
        let rot_for_bg = rotated.clone();
        let prefix = format!("{stem}.");
        let ext_clone = ext.clone();
        let _ = std::thread::Builder::new()
            .name("basis-log-gzip".into())
            .spawn(move || {
                let _ = std::process::Command::new("gzip")
                    .arg("-f")
                    .arg("-q")
                    .arg(&rot_for_bg)
                    .status();
                prune_rotated_event_shards(&parent, &prefix, &ext_clone, max_archives);
            });
        Some(rotated)
    }

    fn append_lines(&self, path: &Path, lines: &[String]) -> std::io::Result<usize> {
        if let Some(parent) = path.parent() {
            create_dir_all(parent)?;
        }
        let mut fh = OpenOptions::new().create(true).append(true).open(path)?;
        for ln in lines {
            writeln!(fh, "{ln}")?;
        }
        fh.flush()?;
        Ok(lines.len())
    }

    fn record_write_error(&self, path: &Path, err: std::io::Error) {
        let msg = format!("{}: {}", path.display(), err);
        self.write_errors.fetch_add(1, Ordering::Relaxed);
        *self.last_write_error.lock() = Some(msg.clone());
        self.rate_limited_warn(&format!(
            "[BASIS-SINK-ERR] sidecar write failed (non-blocking, engine unaffected): {msg}"
        ));
    }

    fn rate_limited_warn(&self, msg: &str) {
        let now = arb_core::now_us().max(0) as u64;
        let prev = self.last_warn_ts_us.load(Ordering::Relaxed);
        if now.saturating_sub(prev) >= 30_000_000 {
            self.last_warn_ts_us.store(now, Ordering::Relaxed);
            warn!("{msg}");
        }
    }

    pub fn health(&self) -> BasisSinkHealth {
        BasisSinkHealth {
            events_written: self.events_written.load(Ordering::Relaxed),
            ledger_written: self.ledger_written.load(Ordering::Relaxed),
            quote_coalesced: self.quote_coalesced.load(Ordering::Relaxed),
            quote_dropped: self.quote_dropped.load(Ordering::Relaxed),
            fill_gaps: self.fill_gaps.load(Ordering::Relaxed),
            fill_gap_active: self.fill_gap_active.load(Ordering::Acquire),
            write_errors: self.write_errors.load(Ordering::Relaxed),
            last_write_error: self.last_write_error.lock().clone(),
        }
    }
}

/// Prune oldest rotated event shards matching `{prefix}*{ext}` or `{prefix}*{ext}.gz` beyond `max_archives`.
fn prune_rotated_event_shards(dir: &Path, prefix: &str, ext: &str, max_archives: usize) {
    if max_archives == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let gz_ext = format!("{ext}.gz");
    let mut shards: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(prefix) {
            continue;
        }
        if name.ends_with(&gz_ext) || (!ext.is_empty() && name.ends_with(ext)) {
            shards.push((name, entry.path()));
        }
    }
    if shards.len() <= max_archives {
        return;
    }
    shards.sort_by(|a, b| a.0.cmp(&b.0));
    let drop_n = shards.len() - max_archives;
    for (_, path) in shards.into_iter().take(drop_n) {
        let _ = std::fs::remove_file(path);
    }
}
