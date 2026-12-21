use crate::types::{now_us, PriceScaled, QtyScaled, Side};
use std::collections::BTreeMap;

/// High-performance incremental L2 order book using integer-scaled BTreeMap keys.
/// BBO reads are O(log N) / cached O(1) with zero per-tick sorting or heap allocation.
#[derive(Debug, Clone, Default)]
pub struct OrderBook {
    bids: BTreeMap<PriceScaled, QtyScaled>,
    asks: BTreeMap<PriceScaled, QtyScaled>,
    best_bid_cache: Option<(f64, f64)>,
    best_ask_cache: Option<(f64, f64)>,
    pub ready: bool,
    pub last_update_us: i64,
    pub alive_us: i64,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct BboSnapshot {
    pub bid_px: f64,
    pub bid_sz: f64,
    pub ask_px: f64,
    pub ask_sz: f64,
    pub mid: f64,
    pub microprice: f64,
    pub spread_bps: f64,
    pub ofi: f64,
    pub last_update_us: i64,
}

impl OrderBook {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn touch(&mut self) {
        self.alive_us = now_us();
    }

    pub fn clear(&mut self) {
        self.bids.clear();
        self.asks.clear();
        self.best_bid_cache = None;
        self.best_ask_cache = None;
        self.ready = false;
        self.sequence = 0;
    }

    fn refresh_bbo(&mut self) {
        self.best_bid_cache = self
            .bids
            .iter()
            .next_back()
            .map(|(p, q)| (p.to_f64(), q.to_f64()));
        self.best_ask_cache = self
            .asks
            .iter()
            .next()
            .map(|(p, q)| (p.to_f64(), q.to_f64()));
    }

    /// Replace the entire book with a fresh snapshot.
    pub fn apply_snapshot<I1, I2>(&mut self, bids: I1, asks: I2, seq: u64)
    where
        I1: IntoIterator<Item = (f64, f64)>,
        I2: IntoIterator<Item = (f64, f64)>,
    {
        self.bids.clear();
        self.asks.clear();
        for (p, q) in bids {
            if p > 0.0 && q > 0.0 {
                self.bids.insert(PriceScaled::from_f64(p), QtyScaled::from_f64(q));
            }
        }
        for (p, q) in asks {
            if p > 0.0 && q > 0.0 {
                self.asks.insert(PriceScaled::from_f64(p), QtyScaled::from_f64(q));
            }
        }
        self.refresh_bbo();
        self.ready = true;
        self.sequence = seq;
        let ts = now_us();
        self.last_update_us = ts;
        self.alive_us = ts;
    }

    /// Apply incremental level deltas (qty <= 0 removes the level).
    pub fn apply_delta<I1, I2>(&mut self, bid_deltas: I1, ask_deltas: I2, seq: u64)
    where
        I1: IntoIterator<Item = (f64, f64)>,
        I2: IntoIterator<Item = (f64, f64)>,
    {
        for (p, q) in bid_deltas {
            if p <= 0.0 {
                continue;
            }
            let key = PriceScaled::from_f64(p);
            if q <= 0.0 {
                self.bids.remove(&key);
            } else {
                self.bids.insert(key, QtyScaled::from_f64(q));
            }
        }
        for (p, q) in ask_deltas {
            if p <= 0.0 {
                continue;
            }
            let key = PriceScaled::from_f64(p);
            if q <= 0.0 {
                self.asks.remove(&key);
            } else {
                self.asks.insert(key, QtyScaled::from_f64(q));
            }
        }
        self.refresh_bbo();
        self.ready = true;
        if seq > 0 {
            self.sequence = seq;
        }
        let ts = now_us();
        self.last_update_us = ts;
        self.alive_us = ts;
    }

    #[inline]
    pub fn best_bid(&self) -> Option<(f64, f64)> {
        self.best_bid_cache
    }

    #[inline]
    pub fn best_ask(&self) -> Option<(f64, f64)> {
        self.best_ask_cache
    }

    /// Aggregate USD notional across the top `levels` bid levels.
    pub fn top_bid_depth_usd(&self, levels: usize) -> f64 {
        self.bids
            .iter()
            .rev()
            .take(levels)
            .map(|(p, q)| p.to_f64() * q.to_f64())
            .sum()
    }

    /// Aggregate USD notional across the top `levels` ask levels.
    pub fn top_ask_depth_usd(&self, levels: usize) -> f64 {
        self.asks
            .iter()
            .take(levels)
            .map(|(p, q)| p.to_f64() * q.to_f64())
            .sum()
    }

    /// Estimate the executable L2 VWAP price and adverse slippage (`impact_bps >= 0`)
    /// when sweeping `notional_usd` via a Taker order (`Side::Buy` lifts asks, `Side::Sell` hits bids).
    /// Returns `None` if the book is empty or lacks sufficient depth to fill `notional_usd`.
    pub fn estimate_taker_vwap(&self, side: Side, notional_usd: f64) -> Option<(f64, f64)> {
        if !(notional_usd > 0.0 && notional_usd.is_finite()) {
            return None;
        }
        let mut rem_usd = notional_usd;
        let mut total_qty = 0.0f64;
        let mut best_px = 0.0f64;
        match side {
            Side::Sell => {
                for (p, q) in self.bids.iter().rev() {
                    let px = p.to_f64();
                    let sz = q.to_f64();
                    if px <= 0.0 || sz <= 0.0 {
                        continue;
                    }
                    if best_px == 0.0 {
                        best_px = px;
                    }
                    let lvl_usd = px * sz;
                    if lvl_usd >= rem_usd {
                        total_qty += rem_usd / px;
                        rem_usd = 0.0;
                        break;
                    } else {
                        total_qty += sz;
                        rem_usd -= lvl_usd;
                    }
                }
            }
            Side::Buy => {
                for (p, q) in self.asks.iter() {
                    let px = p.to_f64();
                    let sz = q.to_f64();
                    if px <= 0.0 || sz <= 0.0 {
                        continue;
                    }
                    if best_px == 0.0 {
                        best_px = px;
                    }
                    let lvl_usd = px * sz;
                    if lvl_usd >= rem_usd {
                        total_qty += rem_usd / px;
                        rem_usd = 0.0;
                        break;
                    } else {
                        total_qty += sz;
                        rem_usd -= lvl_usd;
                    }
                }
            }
        }
        if rem_usd > 1e-6 || total_qty <= 1e-12 || best_px <= 0.0 {
            return None;
        }
        let vwap = notional_usd / total_qty;
        let impact_bps = match side {
            Side::Sell => ((best_px - vwap) / best_px * 1e4).max(0.0),
            Side::Buy => ((vwap - best_px) / best_px * 1e4).max(0.0),
        };
        Some((vwap, impact_bps))
    }

    #[inline]
    pub fn is_crossed(&self) -> bool {
        match (self.best_bid_cache, self.best_ask_cache) {
            (Some((b, _)), Some((a, _))) => b >= a,
            _ => false,
        }
    }

    #[inline]
    pub fn is_fresh(&self, max_age_ms: i64) -> bool {
        self.ready
            && self.best_bid_cache.is_some()
            && self.best_ask_cache.is_some()
            && !self.is_crossed()
            && (now_us() - self.alive_us) <= max_age_ms * 1000
    }

    #[inline]
    pub fn bbo(&self) -> Option<BboSnapshot> {
        let (bid_px, bid_sz) = self.best_bid_cache?;
        let (ask_px, ask_sz) = self.best_ask_cache?;
        if bid_px <= 0.0 || ask_px <= 0.0 || bid_px >= ask_px {
            return None;
        }
        let mid = 0.5 * (bid_px + ask_px);
        let spread_bps = (ask_px - bid_px) / mid * 1e4;
        let denom = bid_sz + ask_sz;
        let (microprice, ofi) = if denom > 0.0 {
            let mp = (bid_px * ask_sz + ask_px * bid_sz) / denom;
            let imb = (bid_sz - ask_sz) / denom;
            (mp, imb)
        } else {
            (mid, 0.0)
        };
        Some(BboSnapshot {
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            mid,
            microprice,
            spread_bps,
            ofi,
            last_update_us: self.last_update_us,
        })
    }

    /// Walk asks (for a taker BUY of `qty` base units). Returns (vwap, worst_px, filled_qty).
    pub fn walk_asks(&self, qty: f64) -> (f64, f64, f64) {
        let mut rem = qty;
        let mut notional = 0.0;
        let mut worst = 0.0;
        for (p, q) in self.asks.iter() {
            let px = p.to_f64();
            let sz = q.to_f64();
            let take = rem.min(sz);
            notional += take * px;
            worst = px;
            rem -= take;
            if rem <= 1e-12 {
                break;
            }
        }
        let filled = qty - rem.max(0.0);
        let vwap = if filled > 0.0 { notional / filled } else { 0.0 };
        (vwap, worst, filled)
    }

    /// Walk bids (for a taker SELL of `qty` base units). Returns (vwap, worst_px, filled_qty).
    pub fn walk_bids(&self, qty: f64) -> (f64, f64, f64) {
        let mut rem = qty;
        let mut notional = 0.0;
        let mut worst = 0.0;
        for (p, q) in self.bids.iter().rev() {
            let px = p.to_f64();
            let sz = q.to_f64();
            let take = rem.min(sz);
            notional += take * px;
            worst = px;
            rem -= take;
            if rem <= 1e-12 {
                break;
            }
        }
        let filled = qty - rem.max(0.0);
        let vwap = if filled > 0.0 { notional / filled } else { 0.0 };
        (vwap, worst, filled)
    }

    /// USD notional in top-N levels on (bid_side, ask_side).
    pub fn top_n_depth_usd(&self, n: usize) -> (f64, f64) {
        let bid_usd: f64 = self
            .bids
            .iter()
            .rev()
            .take(n)
            .map(|(p, q)| p.to_f64() * q.to_f64())
            .sum();
        let ask_usd: f64 = self
            .asks
            .iter()
            .take(n)
            .map(|(p, q)| p.to_f64() * q.to_f64())
            .sum();
        (bid_usd, ask_usd)
    }

    pub fn levels_count(&self) -> (usize, usize) {
        (self.bids.len(), self.asks.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_orderbook_snapshot_delta_and_walk() {
        let mut ob = OrderBook::new();
        ob.apply_snapshot(
            vec![(100.0, 2.0), (99.5, 5.0)],
            vec![(100.5, 1.0), (101.0, 4.0)],
            1,
        );
        assert!(ob.is_fresh(5000));
        assert!(!ob.is_crossed());
        let bbo = ob.bbo().unwrap();
        assert_eq!(bbo.bid_px, 100.0);
        assert_eq!(bbo.ask_px, 100.5);
        assert!((bbo.ofi - (2.0 - 1.0) / 3.0).abs() < 1e-9);

        // Walk asks for 3 units: 1 @ 100.5 + 2 @ 101.0 => notional 302.5, vwap 100.8333...
        let (vwap, worst, filled) = ob.walk_asks(3.0);
        assert!((filled - 3.0).abs() < 1e-9);
        assert_eq!(worst, 101.0);
        assert!((vwap - 302.5 / 3.0).abs() < 1e-6);

        // Estimate taker VWAP on thin sell side ($400 notional: $200 @ 100.0 + $200 @ 99.5 => 2 + 2.01005 = 4.01005 qty)
        let (sell_vwap, sell_imp) = ob.estimate_taker_vwap(Side::Sell, 400.0).unwrap();
        assert!((sell_vwap - 99.74937).abs() < 1e-3, "sell_vwap={sell_vwap}");
        assert!(sell_imp > 24.0 && sell_imp < 26.0, "sell_imp={sell_imp}");
        // Insufficient depth ($2000 > $697.5 total bid depth) returns None
        assert!(ob.estimate_taker_vwap(Side::Sell, 2000.0).is_none());

        // Delta removes top ask and adds crossed bid -> detects crossed book
        ob.apply_delta(vec![(101.0, 1.0)], vec![(100.5, 0.0)], 2);
        assert!(ob.is_crossed());
        assert!(!ob.is_fresh(5000));
    }
}
