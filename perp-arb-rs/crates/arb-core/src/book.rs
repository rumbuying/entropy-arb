use crate::types::{now_us, PriceScaled, QtyScaled, Side};
use serde::{Deserialize, Serialize};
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

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BookLevel {
    pub px: f64,
    pub qty: f64,
}

/// Compact copied L2 depth snapshot so read-only evaluators drop `books.read()` immediately
/// before running multi-tier sweeps or serializing events.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BookDepthSnapshot {
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
    pub ready: bool,
    pub crossed: bool,
    pub last_update_us: i64,
    pub alive_us: i64,
    pub sequence: u64,
}

/// Executable sweep result for a specific underlying base quantity `requested_qty`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BookSweepQuote {
    pub vwap_px: f64,
    pub best_px: f64,
    pub worst_px: f64,
    pub requested_qty: f64,
    pub fillable_qty: f64,
    pub levels_consumed: usize,
    pub notional_quote: f64,
    pub impact_bps: f64,
    pub book_sequence: u64,
    pub book_last_update_us: i64,
    pub book_alive_us: i64,
}

/// Explicit failure reasons when sweeping an order book by base quantity.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BookSweepError {
    InvalidQty,
    NotReady,
    EmptyBook,
    CrossedBook,
    StaleBook {
        age_ms: i64,
    },
    InsufficientDepth {
        requested_qty: f64,
        available_qty: f64,
        partial_vwap_px: Option<f64>,
    },
}

fn sweep_levels_by_qty(
    levels: &[(f64, f64)],
    side: Side,
    target_qty: f64,
    ready: bool,
    crossed: bool,
    has_both_sides: bool,
    last_update_us: i64,
    alive_us: i64,
    sequence: u64,
    max_age_ms: Option<i64>,
    now_us_val: i64,
) -> Result<BookSweepQuote, BookSweepError> {
    if !(target_qty > 0.0 && target_qty.is_finite()) {
        return Err(BookSweepError::InvalidQty);
    }
    if !ready {
        return Err(BookSweepError::NotReady);
    }
    if crossed {
        return Err(BookSweepError::CrossedBook);
    }
    if !has_both_sides || levels.is_empty() {
        return Err(BookSweepError::EmptyBook);
    }
    if let Some(max_age) = max_age_ms {
        let age_us = now_us_val.saturating_sub(alive_us);
        if age_us > max_age.saturating_mul(1000) {
            return Err(BookSweepError::StaleBook {
                age_ms: age_us / 1000,
            });
        }
    }

    let mut rem = target_qty;
    let mut filled = 0.0f64;
    let mut notional = 0.0f64;
    let mut best_px = 0.0f64;
    let mut worst_px = 0.0f64;
    let mut levels_consumed = 0usize;

    for &(px, sz) in levels {
        if !(px > 0.0 && px.is_finite() && sz > 0.0 && sz.is_finite()) {
            continue;
        }
        if best_px == 0.0 {
            best_px = px;
        }
        let take = rem.min(sz);
        filled += take;
        notional += take * px;
        worst_px = px;
        levels_consumed += 1;
        rem -= take;
        if rem <= 1e-12 {
            rem = 0.0;
            break;
        }
    }

    if best_px <= 0.0 || filled <= 1e-12 {
        return Err(BookSweepError::EmptyBook);
    }
    if rem > 1e-9 * target_qty.max(1.0) {
        return Err(BookSweepError::InsufficientDepth {
            requested_qty: target_qty,
            available_qty: filled,
            partial_vwap_px: Some(notional / filled),
        });
    }
    let vwap_px = notional / filled;
    let impact_bps = match side {
        Side::Sell => ((best_px - vwap_px) / best_px * 1e4).max(0.0),
        Side::Buy => ((vwap_px - best_px) / best_px * 1e4).max(0.0),
    };
    Ok(BookSweepQuote {
        vwap_px,
        best_px,
        worst_px,
        requested_qty: target_qty,
        fillable_qty: filled,
        levels_consumed,
        notional_quote: notional,
        impact_bps,
        book_sequence: sequence,
        book_last_update_us: last_update_us,
        book_alive_us: alive_us,
    })
}

fn max_qty_levels_within_impact(levels: &[(f64, f64)], side: Side, max_impact_bps: f64) -> f64 {
    if !(max_impact_bps >= 0.0 && max_impact_bps.is_finite()) {
        return 0.0;
    }
    let mut best_px = 0.0f64;
    let mut cum_qty = 0.0f64;
    let mut cum_ntl = 0.0f64;
    for &(px, sz) in levels {
        if !(px > 0.0 && px.is_finite() && sz > 0.0 && sz.is_finite()) {
            continue;
        }
        if best_px == 0.0 {
            best_px = px;
        }
        let limit_vwap = match side {
            Side::Buy => best_px * (1.0 + max_impact_bps / 1e4),
            Side::Sell => best_px * (1.0 - max_impact_bps / 1e4),
        };
        let next_qty = cum_qty + sz;
        let next_ntl = cum_ntl + sz * px;
        let next_vwap = next_ntl / next_qty;
        let ok = match side {
            Side::Buy => next_vwap <= limit_vwap + 1e-12 * best_px,
            Side::Sell => next_vwap >= limit_vwap - 1e-12 * best_px,
        };
        if ok {
            cum_qty = next_qty;
            cum_ntl = next_ntl;
        } else {
            let partial = match side {
                Side::Buy if px > limit_vwap => {
                    ((limit_vwap * cum_qty - cum_ntl) / (px - limit_vwap)).clamp(0.0, sz)
                }
                Side::Sell if px < limit_vwap => {
                    ((cum_ntl - limit_vwap * cum_qty) / (limit_vwap - px)).clamp(0.0, sz)
                }
                _ => 0.0,
            };
            cum_qty += partial;
            break;
        }
    }
    cum_qty
}

impl BookDepthSnapshot {
    pub fn bbo(&self) -> Option<BboSnapshot> {
        let best_bid = self.bids.first()?;
        let best_ask = self.asks.first()?;
        let bid_px = best_bid.px;
        let bid_sz = best_bid.qty;
        let ask_px = best_ask.px;
        let ask_sz = best_ask.qty;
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

    pub fn sweep_by_qty(
        &self,
        side: Side,
        target_qty: f64,
        max_age_ms: Option<i64>,
        now_us_val: i64,
    ) -> Result<BookSweepQuote, BookSweepError> {
        let raw: Vec<(f64, f64)> = match side {
            Side::Sell => self.bids.iter().map(|l| (l.px, l.qty)).collect(),
            Side::Buy => self.asks.iter().map(|l| (l.px, l.qty)).collect(),
        };
        sweep_levels_by_qty(
            &raw,
            side,
            target_qty,
            self.ready,
            self.crossed,
            !self.bids.is_empty() && !self.asks.is_empty(),
            self.last_update_us,
            self.alive_us,
            self.sequence,
            max_age_ms,
            now_us_val,
        )
    }

    pub fn max_qty_within_impact(&self, side: Side, max_impact_bps: f64) -> f64 {
        if !self.ready || self.crossed || self.bids.is_empty() || self.asks.is_empty() {
            return 0.0;
        }
        let raw: Vec<(f64, f64)> = match side {
            Side::Sell => self.bids.iter().map(|l| (l.px, l.qty)).collect(),
            Side::Buy => self.asks.iter().map(|l| (l.px, l.qty)).collect(),
        };
        max_qty_levels_within_impact(&raw, side, max_impact_bps)
    }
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

    /// Pure L2 order-book sweep for an exact underlying base quantity `target_qty`.
    /// Returns executable VWAP, fillable qty, levels consumed, and impact (bps vs BBO),
    /// or an explicit `BookSweepError` when depth is insufficient, book is crossed/empty, or stale.
    pub fn sweep_by_qty(
        &self,
        side: Side,
        target_qty: f64,
        max_age_ms: Option<i64>,
        now_us_val: i64,
    ) -> Result<BookSweepQuote, BookSweepError> {
        let levels: Vec<(f64, f64)> = match side {
            Side::Sell => self
                .bids
                .iter()
                .rev()
                .map(|(p, q)| (p.to_f64(), q.to_f64()))
                .collect(),
            Side::Buy => self
                .asks
                .iter()
                .map(|(p, q)| (p.to_f64(), q.to_f64()))
                .collect(),
        };
        sweep_levels_by_qty(
            &levels,
            side,
            target_qty,
            self.ready,
            self.is_crossed(),
            self.best_bid_cache.is_some() && self.best_ask_cache.is_some(),
            self.last_update_us,
            self.alive_us,
            self.sequence,
            max_age_ms,
            now_us_val,
        )
    }

    /// Analytical maximum base quantity fillable on `side` while keeping VWAP impact <= `max_impact_bps`.
    pub fn max_qty_within_impact(&self, side: Side, max_impact_bps: f64) -> f64 {
        if !self.ready
            || self.is_crossed()
            || self.best_bid_cache.is_none()
            || self.best_ask_cache.is_none()
        {
            return 0.0;
        }
        let levels: Vec<(f64, f64)> = match side {
            Side::Sell => self
                .bids
                .iter()
                .rev()
                .map(|(p, q)| (p.to_f64(), q.to_f64()))
                .collect(),
            Side::Buy => self
                .asks
                .iter()
                .map(|(p, q)| (p.to_f64(), q.to_f64()))
                .collect(),
        };
        max_qty_levels_within_impact(&levels, side, max_impact_bps)
    }

    /// Copy top `max_levels` bids/asks and metadata so callers can immediately release `RwLockReadGuard`.
    pub fn depth_snapshot(&self, max_levels: usize) -> BookDepthSnapshot {
        let cap = max_levels.max(1);
        let bids = self
            .bids
            .iter()
            .rev()
            .take(cap)
            .map(|(p, q)| BookLevel {
                px: p.to_f64(),
                qty: q.to_f64(),
            })
            .collect();
        let asks = self
            .asks
            .iter()
            .take(cap)
            .map(|(p, q)| BookLevel {
                px: p.to_f64(),
                qty: q.to_f64(),
            })
            .collect();
        BookDepthSnapshot {
            bids,
            asks,
            ready: self.ready,
            crossed: self.is_crossed(),
            last_update_us: self.last_update_us,
            alive_us: self.alive_us,
            sequence: self.sequence,
        }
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
        assert_eq!(
            ob.sweep_by_qty(Side::Buy, 1.0, None, ob.alive_us),
            Err(BookSweepError::CrossedBook)
        );
    }

    #[test]
    fn test_sweep_by_qty_and_max_qty_within_impact() {
        let mut ob = OrderBook::new();
        ob.apply_snapshot(
            vec![(100.0, 2.0), (99.9, 3.0), (99.5, 10.0)],
            vec![(100.1, 2.0), (100.2, 3.0), (100.6, 10.0)],
            42,
        );
        let ts = ob.alive_us;

        // Exact full sweep of 5.0 asks: 2 @ 100.1 + 3 @ 100.2 => notional = 500.8, vwap = 100.16
        let q = ob.sweep_by_qty(Side::Buy, 5.0, Some(5_000), ts + 1_000_000).unwrap();
        assert!((q.vwap_px - 100.16).abs() < 1e-9);
        assert_eq!(q.best_px, 100.1);
        assert_eq!(q.worst_px, 100.2);
        assert_eq!(q.levels_consumed, 2);
        assert_eq!(q.book_sequence, 42);
        assert!((q.impact_bps - ((100.16 - 100.1) / 100.1 * 1e4)).abs() < 1e-6);

        // Insufficient depth returns explicit InsufficientDepth error with available qty
        let err = ob.sweep_by_qty(Side::Buy, 20.0, Some(5_000), ts).unwrap_err();
        match err {
            BookSweepError::InsufficientDepth {
                requested_qty,
                available_qty,
                partial_vwap_px,
            } => {
                assert!((requested_qty - 20.0).abs() < 1e-9);
                assert!((available_qty - 15.0).abs() < 1e-9);
                assert!(partial_vwap_px.is_some());
            }
            other => panic!("expected InsufficientDepth, got {other:?}"),
        }

        // Stale book returns explicit StaleBook error
        assert!(matches!(
            ob.sweep_by_qty(Side::Sell, 1.0, Some(1_000), ts + 2_500_000),
            Err(BookSweepError::StaleBook { age_ms: 2500 })
        ));

        // Analytical max_qty_within_impact:
        // On sell side, best_bid=100.0; max_impact=5bp => min vwap = 99.95.
        // Taking 2 @ 100.0 + x @ 99.9 gives (200 + 99.9x)/(2 + x) = 99.95 => 0.05x = 0.10 => x = 2.0 => total 4.0!
        let max_q = ob.max_qty_within_impact(Side::Sell, 5.0);
        assert!((max_q - 4.0).abs() < 1e-6, "max_q={max_q}");
        let verified = ob.sweep_by_qty(Side::Sell, max_q, None, ts).unwrap();
        assert!(verified.impact_bps <= 5.0 + 1e-6);

        // Snapshot sweep matches OrderBook sweep identically
        let snap = ob.depth_snapshot(10);
        let q_snap = snap.sweep_by_qty(Side::Buy, 5.0, Some(5_000), ts + 1_000_000).unwrap();
        assert_eq!(q_snap, q);
        assert!((snap.max_qty_within_impact(Side::Sell, 5.0) - max_q).abs() < 1e-9);
    }
}
