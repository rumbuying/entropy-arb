use grid_core::{
    make_hl_cloid, make_lighter_coi, make_string_cloid, Side, VenueId,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Per-grid in-flight CAS guard preventing duplicate placement/cancellation
/// between the WS fast-path and periodic Reconciler.
pub struct GridOms {
    seq: AtomicU64,
    /// `(grid_id, level_index, side)` -> timestamp when place started
    pending_places: Mutex<HashMap<(String, usize, Side), Instant>>,
    /// `order_id` -> timestamp when cancel started
    pending_cancels: Mutex<HashMap<String, Instant>>,
}

impl Default for GridOms {
    fn default() -> Self {
        Self::new()
    }
}

impl GridOms {
    pub fn new() -> Self {
        let base = (grid_core::now_ms().max(1) as u64) & 0xFFFF_FFFF;
        Self {
            seq: AtomicU64::new(base.saturating_mul(100)),
            pending_places: Mutex::new(HashMap::new()),
            pending_cancels: Mutex::new(HashMap::new()),
        }
    }

    pub fn next_cloid(&self, venue: VenueId, grid_id: &str, level_index: usize) -> String {
        let s = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        match venue {
            VenueId::Hyperliquid => make_hl_cloid(grid_id, s),
            VenueId::Lighter | VenueId::LighterRh => make_lighter_coi(grid_id, s).to_string(),
            _ => make_string_cloid(grid_id, level_index, s),
        }
    }

    pub fn try_claim_place(&self, grid_id: &str, level: usize, side: Side) -> bool {
        let mut map = self.pending_places.lock();
        let now = Instant::now();
        let key = (grid_id.to_string(), level, side);
        if let Some(&ts) = map.get(&key) {
            if now.duration_since(ts) < Duration::from_secs(12) {
                return false;
            }
        }
        map.insert(key, now);
        true
    }

    pub fn release_place(&self, grid_id: &str, level: usize, side: Side) {
        self.pending_places
            .lock()
            .remove(&(grid_id.to_string(), level, side));
    }

    pub fn try_claim_cancel(&self, order_id: &str) -> bool {
        let mut map = self.pending_cancels.lock();
        let now = Instant::now();
        if let Some(&ts) = map.get(order_id) {
            if now.duration_since(ts) < Duration::from_secs(12) {
                return false;
            }
        }
        map.insert(order_id.to_string(), now);
        true
    }

    pub fn release_cancel(&self, order_id: &str) {
        self.pending_cancels.lock().remove(order_id);
    }
}
