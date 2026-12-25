use arb_core::{BboSnapshot, Side};
use std::collections::VecDeque;

/// Resting simulated PostOnly order with explicit queue-ahead tracking and placement latency guard.
#[derive(Debug, Clone)]
pub struct ShadowOrder {
    #[allow(dead_code)]
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    #[allow(dead_code)]
    pub reduce_only: bool,
    pub placed_ts_ms: i64,
    pub queue_ahead_qty: f64,
}

#[derive(Debug, Clone)]
pub struct SimFill {
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub fee_bps: f64,
    pub is_taker: bool,
    pub trigger: &'static str,
}

/// Per-symbol Shadow order book state (at most 1 resting Bid + 1 resting Ask).
#[derive(Debug, Default, Clone)]
pub struct ShadowOrders {
    pub bid: Option<ShadowOrder>,
    pub ask: Option<ShadowOrder>,
    pub last_action_ms: i64,
}

impl ShadowOrders {
    /// Estimate conservative queue ahead when placing a passive order at `px` against current `bbo`.
    pub fn estimate_queue_ahead(
        side: Side,
        px: f64,
        bbo: &BboSnapshot,
        join_queue_fraction: f64,
    ) -> f64 {
        let frac = join_queue_fraction.max(0.0).min(2.0);
        match side {
            Side::Buy => {
                if px > bbo.bid_px + 1e-12 {
                    // Stepped strictly inside BBO -> top of queue!
                    0.0
                } else if (px - bbo.bid_px).abs() <= 1e-12 {
                    bbo.bid_sz * frac
                } else {
                    // Behind BBO -> at least 2x BBO depth ahead
                    bbo.bid_sz * (1.5 * frac).max(0.5)
                }
            }
            Side::Sell => {
                if px < bbo.ask_px - 1e-12 {
                    0.0
                } else if (px - bbo.ask_px).abs() <= 1e-12 {
                    bbo.ask_sz * frac
                } else {
                    bbo.ask_sz * (1.5 * frac).max(0.5)
                }
            }
        }
    }

    /// Process a live exchange trade print against resting simulated PostOnly orders.
    /// Enforces BOTH local clock latency (`now_ms`) AND exchange trade timestamp (`trade_ts_ms`)
    /// >= `placed_ts_ms + latency_ms` so historical WS trade snapshots can NEVER cause phantom fills!
    pub fn on_live_trade(
        &mut self,
        aggressor_side: Side,
        trade_px: f64,
        trade_sz: f64,
        trade_ts_ms: i64,
        now_ms: i64,
        latency_ms: i64,
        maker_fee_bps: f64,
    ) -> Option<SimFill> {
        if trade_px <= 0.0 || trade_sz <= 0.0 {
            return None;
        }
        match aggressor_side {
            // Seller aggressor hits resting Bids
            Side::Sell => {
                let ord = self.bid.as_mut()?;
                if now_ms - ord.placed_ts_ms < latency_ms || trade_ts_ms < ord.placed_ts_ms + latency_ms {
                    return None;
                }
                if trade_px < ord.price - 1e-12 {
                    // Trade printed strictly BELOW our Bid -> 100% filled at our limit price!
                    let filled = self.bid.take()?;
                    return Some(SimFill {
                        side: Side::Buy,
                        price: filled.price,
                        qty: filled.qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger: "trade_through",
                    });
                } else if (trade_px - ord.price).abs() <= 1e-12 {
                    // Trade at our exact Bid price -> deplete queue ahead first
                    if ord.queue_ahead_qty >= trade_sz {
                        ord.queue_ahead_qty -= trade_sz;
                        return None;
                    }
                    let leftover = trade_sz - ord.queue_ahead_qty;
                    ord.queue_ahead_qty = 0.0;
                    let fill_qty = leftover.min(ord.qty);
                    if fill_qty <= 1e-12 {
                        return None;
                    }
                    let px = ord.price;
                    ord.qty -= fill_qty;
                    if ord.qty <= 1e-12 {
                        self.bid = None;
                    }
                    return Some(SimFill {
                        side: Side::Buy,
                        price: px,
                        qty: fill_qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger: "queue_fill",
                    });
                }
                None
            }
            // Buyer aggressor lifts resting Asks
            Side::Buy => {
                let ord = self.ask.as_mut()?;
                if now_ms - ord.placed_ts_ms < latency_ms || trade_ts_ms < ord.placed_ts_ms + latency_ms {
                    return None;
                }
                if trade_px > ord.price + 1e-12 {
                    let filled = self.ask.take()?;
                    return Some(SimFill {
                        side: Side::Sell,
                        price: filled.price,
                        qty: filled.qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger: "trade_through",
                    });
                } else if (trade_px - ord.price).abs() <= 1e-12 {
                    if ord.queue_ahead_qty >= trade_sz {
                        ord.queue_ahead_qty -= trade_sz;
                        return None;
                    }
                    let leftover = trade_sz - ord.queue_ahead_qty;
                    ord.queue_ahead_qty = 0.0;
                    let fill_qty = leftover.min(ord.qty);
                    if fill_qty <= 1e-12 {
                        return None;
                    }
                    let px = ord.price;
                    ord.qty -= fill_qty;
                    if ord.qty <= 1e-12 {
                        self.ask = None;
                    }
                    return Some(SimFill {
                        side: Side::Sell,
                        price: px,
                        qty: fill_qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger: "queue_fill",
                    });
                }
                None
            }
        }
    }

    /// Strict book-cross check: if live market Ask drops strictly below our resting Bid
    /// (or live Bid rises strictly above our resting Ask) after latency, our passive order
    /// would necessarily have been filled on the matching engine.
    pub fn on_book_cross(
        &mut self,
        bbo: &BboSnapshot,
        now_ms: i64,
        latency_ms: i64,
        maker_fee_bps: f64,
    ) -> Option<SimFill> {
        if let Some(ord) = &self.bid {
            if now_ms - ord.placed_ts_ms >= latency_ms && bbo.ask_px < ord.price - 1e-12 {
                let filled = self.bid.take()?;
                return Some(SimFill {
                    side: Side::Buy,
                    price: filled.price,
                    qty: filled.qty,
                    fee_bps: maker_fee_bps,
                    is_taker: false,
                    trigger: "book_cross",
                });
            }
        }
        if let Some(ord) = &self.ask {
            if now_ms - ord.placed_ts_ms >= latency_ms && bbo.bid_px > ord.price + 1e-12 {
                let filled = self.ask.take()?;
                return Some(SimFill {
                    side: Side::Sell,
                    price: filled.price,
                    qty: filled.qty,
                    fee_bps: maker_fee_bps,
                    is_taker: false,
                    trigger: "book_cross",
                });
            }
        }
        None
    }
}

/// Pending markout measurement scheduled for 5s, 15s, and 60s after a fill.
#[derive(Debug, Clone)]
pub struct PendingMarkout {
    pub symbol_key: String,
    pub side: Side,
    pub fill_px: f64,
    pub fill_ts_ms: i64,
    pub done_5s: bool,
    pub done_15s: bool,
    pub done_60s: bool,
}

#[derive(Debug, Default, Clone)]
pub struct MarkoutAgg {
    pub sum_5s_bps: f64,
    pub cnt_5s: u64,
    pub sum_15s_bps: f64,
    pub cnt_15s: u64,
    pub sum_60s_bps: f64,
    pub cnt_60s: u64,
}

impl MarkoutAgg {
    pub fn mean_5s(&self) -> f64 {
        if self.cnt_5s > 0 { self.sum_5s_bps / self.cnt_5s as f64 } else { 0.0 }
    }
    pub fn mean_15s(&self) -> f64 {
        if self.cnt_15s > 0 { self.sum_15s_bps / self.cnt_15s as f64 } else { 0.0 }
    }
    pub fn mean_60s(&self) -> f64 {
        if self.cnt_60s > 0 { self.sum_60s_bps / self.cnt_60s as f64 } else { 0.0 }
    }
}

#[derive(Debug, Default)]
pub struct MarkoutTracker {
    pending: VecDeque<PendingMarkout>,
}

impl MarkoutTracker {
    pub fn push(&mut self, symbol_key: String, side: Side, fill_px: f64, fill_ts_ms: i64) {
        if self.pending.len() >= 4096 {
            self.pending.pop_front();
        }
        self.pending.push_back(PendingMarkout {
            symbol_key,
            side,
            fill_px,
            fill_ts_ms,
            done_5s: false,
            done_15s: false,
            done_60s: false,
        });
    }

    /// Evaluate due markouts using a callback `mid_lookup(symbol_key) -> Option<f64>`.
    /// Returns completed `(symbol_key, horizon_sec, markout_bps)` tuples.
    pub fn poll<F>(&mut self, now_ms: i64, mut mid_lookup: F) -> Vec<(String, u64, f64)>
    where
        F: FnMut(&str) -> Option<f64>,
    {
        let mut out = Vec::new();
        for item in &mut self.pending {
            let age = now_ms - item.fill_ts_ms;
            if age < 5_000 {
                continue;
            }
            let Some(mid) = mid_lookup(&item.symbol_key) else {
                continue;
            };
            if mid <= 0.0 || item.fill_px <= 0.0 {
                continue;
            }
            let sign = match item.side {
                Side::Buy => 1.0,
                Side::Sell => -1.0,
            };
            let bps = sign * (mid / item.fill_px - 1.0) * 1e4;
            if !item.done_5s && age >= 5_000 {
                item.done_5s = true;
                out.push((item.symbol_key.clone(), 5, bps));
            }
            if !item.done_15s && age >= 15_000 {
                item.done_15s = true;
                out.push((item.symbol_key.clone(), 15, bps));
            }
            if !item.done_60s && age >= 60_000 {
                item.done_60s = true;
                out.push((item.symbol_key.clone(), 60, bps));
            }
        }
        while let Some(front) = self.pending.front() {
            if front.done_60s || now_ms - front.fill_ts_ms > 120_000 {
                self.pending.pop_front();
            } else {
                break;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bbo(bid: f64, bid_sz: f64, ask: f64, ask_sz: f64) -> BboSnapshot {
        let mid = 0.5 * (bid + ask);
        BboSnapshot {
            bid_px: bid,
            bid_sz,
            ask_px: ask,
            ask_sz,
            mid,
            microprice: mid,
            spread_bps: (ask - bid) / mid * 1e4,
            ofi: 0.0,
            last_update_us: 0,
        }
    }

    #[test]
    fn test_shadow_latency_and_queue_depletion() {
        let mut so = ShadowOrders::default();
        let book = bbo(100.00, 5.0, 100.05, 5.0);
        let q = ShadowOrders::estimate_queue_ahead(Side::Buy, 100.00, &book, 1.0);
        assert!((q - 5.0).abs() < 1e-9);
        so.bid = Some(ShadowOrder {
            side: Side::Buy,
            price: 100.00,
            qty: 1.5,
            reduce_only: false,
            placed_ts_ms: 1000,
            queue_ahead_qty: q,
        });

        // Historical snapshot trade (exchange timestamp before order placement) -> MUST ignore!
        assert!(so.on_live_trade(Side::Sell, 99.90, 10.0, 950, 1050, 18, 0.30).is_none());

        // Too early (< 18ms latency) -> no fill even on trade-through
        assert!(so.on_live_trade(Side::Sell, 99.95, 10.0, 1010, 1010, 18, 0.30).is_none());

        // Trade at exact bid depletes 3.0 of 5.0 queue -> no fill yet
        assert!(so.on_live_trade(Side::Sell, 100.00, 3.0, 1050, 1050, 18, 0.30).is_none());
        assert!((so.bid.as_ref().unwrap().queue_ahead_qty - 2.0).abs() < 1e-9);

        // Next 3.0 sell at 100.00 clears remaining 2.0 queue + fills 1.0 of our 1.5 qty
        let f1 = so.on_live_trade(Side::Sell, 100.00, 3.0, 1100, 1100, 18, 0.30).unwrap();
        assert!((f1.qty - 1.0).abs() < 1e-9);
        assert_eq!(f1.trigger, "queue_fill");
        assert!((so.bid.as_ref().unwrap().qty - 0.5).abs() < 1e-9);

        // Trade strictly below 100.00 fills remaining 0.5 immediately
        let f2 = so.on_live_trade(Side::Sell, 99.99, 0.1, 1200, 1200, 18, 0.30).unwrap();
        assert!((f2.qty - 0.5).abs() < 1e-9);
        assert_eq!(f2.trigger, "trade_through");
        assert!(so.bid.is_none());
    }

    #[test]
    fn test_markout_tracker_5s_15s_60s() {
        let mut mt = MarkoutTracker::default();
        mt.push("io:NVDA".into(), Side::Buy, 100.0, 1_000);
        // At +5s mid moved up to 100.05 -> +5.0bp markout
        let r5 = mt.poll(6_000, |_| Some(100.05));
        assert_eq!(r5.len(), 1);
        assert_eq!(r5[0].1, 5);
        assert!((r5[0].2 - 5.0).abs() < 1e-6);

        // At +16s mid moved down to 99.98 -> -2.0bp markout
        let r15 = mt.poll(17_000, |_| Some(99.98));
        assert_eq!(r15.len(), 1);
        assert_eq!(r15[0].1, 15);
        assert!((r15[0].2 - (-2.0)).abs() < 1e-6);

        // At +61s mid at 100.02 -> +2.0bp markout and item pruned
        let r60 = mt.poll(62_000, |_| Some(100.02));
        assert_eq!(r60.len(), 1);
        assert_eq!(r60[0].1, 60);
        assert!((r60[0].2 - 2.0).abs() < 1e-6);
        assert!(mt.pending.is_empty());
    }
}
