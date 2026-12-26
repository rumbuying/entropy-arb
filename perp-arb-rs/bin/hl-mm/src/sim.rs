use arb_core::{BboSnapshot, Side};
use std::collections::VecDeque;

/// Resting simulated PostOnly order with explicit queue-ahead tracking, ALO arrival validation,
/// and realistic in-flight cancel latency window.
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
    /// Becomes `true` once `now_ms >= placed_ts_ms + latency_ms` and ALO post-only check passes.
    pub alo_validated: bool,
    /// When `Some(t)`, a cancel was sent and will reach the matching engine at `t`.
    /// Trades before `t` can still hit the order (`trigger = "cancel_race"`).
    pub cancel_effective_at_ms: Option<i64>,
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

#[derive(Debug, Default, Clone)]
pub struct SimExecStats {
    pub trade_through_fills: u64,
    pub queue_fills: u64,
    pub cancel_race_fills: u64,
    pub alo_rejections: u64,
}

/// Per-symbol Shadow order book state (at most 1 resting Bid + 1 resting Ask).
#[derive(Debug, Default, Clone)]
pub struct ShadowOrders {
    pub bid: Option<ShadowOrder>,
    pub ask: Option<ShadowOrder>,
    pub last_action_ms: i64,
    pub stats: SimExecStats,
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
                    0.0
                } else if (px - bbo.bid_px).abs() <= 1e-12 {
                    bbo.bid_sz * frac
                } else {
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

    /// Initiate a realistic cancel with `cancel_latency_ms` in-flight window.
    /// Returns `true` if a cancel request was actually issued.
    pub fn request_cancel(&mut self, side: Side, now_ms: i64, cancel_latency_ms: i64) -> bool {
        let slot = match side {
            Side::Buy => &mut self.bid,
            Side::Sell => &mut self.ask,
        };
        let Some(ord) = slot.as_mut() else {
            return false;
        };
        if ord.cancel_effective_at_ms.is_some() {
            return false;
        }
        if cancel_latency_ms <= 0 {
            *slot = None;
        } else {
            ord.cancel_effective_at_ms = Some(now_ms + cancel_latency_ms);
        }
        true
    }

    /// Advance simulated order lifecycle against live BBO:
    /// 1. Finalize any pending cancels whose `cancel_effective_at_ms <= now_ms`.
    /// 2. Perform ALO post-only arrival validation once `now_ms >= placed_ts_ms + latency_ms`
    ///    (rejects orders that would cross the live BBO upon arriving at the matching engine).
    /// Returns number of ALO arrival rejections on this tick.
    pub fn poll_lifecycle(
        &mut self,
        bbo: &BboSnapshot,
        now_ms: i64,
        order_latency_ms: i64,
        simulate_alo_reject: bool,
    ) -> u64 {
        let mut alo_rejs = 0u64;
        if let Some(ord) = &mut self.bid {
            if let Some(ct) = ord.cancel_effective_at_ms {
                if now_ms >= ct {
                    self.bid = None;
                }
            }
        }
        if let Some(ord) = &mut self.bid {
            if !ord.alo_validated && now_ms - ord.placed_ts_ms >= order_latency_ms {
                if simulate_alo_reject && bbo.ask_px > 0.0 && ord.price >= bbo.ask_px - 1e-12 {
                    self.bid = None;
                    self.stats.alo_rejections += 1;
                    alo_rejs += 1;
                } else {
                    ord.alo_validated = true;
                }
            }
        }

        if let Some(ord) = &mut self.ask {
            if let Some(ct) = ord.cancel_effective_at_ms {
                if now_ms >= ct {
                    self.ask = None;
                }
            }
        }
        if let Some(ord) = &mut self.ask {
            if !ord.alo_validated && now_ms - ord.placed_ts_ms >= order_latency_ms {
                if simulate_alo_reject && bbo.bid_px > 0.0 && ord.price <= bbo.bid_px + 1e-12 {
                    self.ask = None;
                    self.stats.alo_rejections += 1;
                    alo_rejs += 1;
                } else {
                    ord.alo_validated = true;
                }
            }
        }
        alo_rejs
    }

    /// Process a live exchange trade print against resting simulated PostOnly orders.
    /// - Enforces BOTH local clock latency (`now_ms`) AND exchange trade timestamp (`trade_ts_ms`)
    ///   >= `placed_ts_ms + latency_ms`.
    /// - Respects in-flight cancel latency (`cancel_effective_at_ms`): cancels completed before
    ///   `trade_ts_ms` cannot fill, while trades hitting BEFORE cancel arrival fill as `"cancel_race"`.
    /// - Caps `trade_through` fill quantity by `trade_sz * trade_through_cap_mult` when `cap_mult > 0`
    ///   so small dust sweeps cannot magically fill an entire `$150` order!
    #[allow(clippy::too_many_arguments)]
    pub fn on_live_trade(
        &mut self,
        aggressor_side: Side,
        trade_px: f64,
        trade_sz: f64,
        trade_ts_ms: i64,
        now_ms: i64,
        latency_ms: i64,
        maker_fee_bps: f64,
        trade_through_cap_mult: f64,
    ) -> Option<SimFill> {
        if trade_px <= 0.0 || trade_sz <= 0.0 {
            return None;
        }
        match aggressor_side {
            Side::Sell => {
                if let Some(ct) = self.bid.as_ref().and_then(|o| o.cancel_effective_at_ms) {
                    if now_ms >= ct || trade_ts_ms >= ct {
                        self.bid = None;
                        return None;
                    }
                }
                let ord = self.bid.as_mut()?;
                if now_ms - ord.placed_ts_ms < latency_ms || trade_ts_ms < ord.placed_ts_ms + latency_ms {
                    return None;
                }
                let is_cancel_race = ord.cancel_effective_at_ms.is_some();
                if trade_px < ord.price - 1e-12 {
                    let cap_qty = if trade_through_cap_mult > 0.0 {
                        (trade_sz * trade_through_cap_mult).min(ord.qty)
                    } else {
                        ord.qty
                    };
                    if cap_qty <= 1e-12 {
                        return None;
                    }
                    let px = ord.price;
                    ord.queue_ahead_qty = 0.0;
                    ord.qty -= cap_qty;
                    if ord.qty <= 1e-12 {
                        self.bid = None;
                    }
                    let trigger = if is_cancel_race {
                        self.stats.cancel_race_fills += 1;
                        "cancel_race"
                    } else {
                        self.stats.trade_through_fills += 1;
                        "trade_through"
                    };
                    return Some(SimFill {
                        side: Side::Buy,
                        price: px,
                        qty: cap_qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger,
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
                        self.bid = None;
                    }
                    let trigger = if is_cancel_race {
                        self.stats.cancel_race_fills += 1;
                        "cancel_race"
                    } else {
                        self.stats.queue_fills += 1;
                        "queue_fill"
                    };
                    return Some(SimFill {
                        side: Side::Buy,
                        price: px,
                        qty: fill_qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger,
                    });
                }
                None
            }
            Side::Buy => {
                if let Some(ct) = self.ask.as_ref().and_then(|o| o.cancel_effective_at_ms) {
                    if now_ms >= ct || trade_ts_ms >= ct {
                        self.ask = None;
                        return None;
                    }
                }
                let ord = self.ask.as_mut()?;
                if now_ms - ord.placed_ts_ms < latency_ms || trade_ts_ms < ord.placed_ts_ms + latency_ms {
                    return None;
                }
                let is_cancel_race = ord.cancel_effective_at_ms.is_some();
                if trade_px > ord.price + 1e-12 {
                    let cap_qty = if trade_through_cap_mult > 0.0 {
                        (trade_sz * trade_through_cap_mult).min(ord.qty)
                    } else {
                        ord.qty
                    };
                    if cap_qty <= 1e-12 {
                        return None;
                    }
                    let px = ord.price;
                    ord.queue_ahead_qty = 0.0;
                    ord.qty -= cap_qty;
                    if ord.qty <= 1e-12 {
                        self.ask = None;
                    }
                    let trigger = if is_cancel_race {
                        self.stats.cancel_race_fills += 1;
                        "cancel_race"
                    } else {
                        self.stats.trade_through_fills += 1;
                        "trade_through"
                    };
                    return Some(SimFill {
                        side: Side::Sell,
                        price: px,
                        qty: cap_qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger,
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
                    let trigger = if is_cancel_race {
                        self.stats.cancel_race_fills += 1;
                        "cancel_race"
                    } else {
                        self.stats.queue_fills += 1;
                        "queue_fill"
                    };
                    return Some(SimFill {
                        side: Side::Sell,
                        price: px,
                        qty: fill_qty,
                        fee_bps: maker_fee_bps,
                        is_taker: false,
                        trigger,
                    });
                }
                None
            }
        }
    }

    pub fn on_book_cross(
        &mut self,
        bbo: &BboSnapshot,
        now_ms: i64,
        latency_ms: i64,
        maker_fee_bps: f64,
    ) -> Option<SimFill> {
        if let Some(ord) = &self.bid {
            if ord.cancel_effective_at_ms.is_none()
                && now_ms - ord.placed_ts_ms >= latency_ms
                && bbo.ask_px < ord.price - 1e-12
            {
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
            if ord.cancel_effective_at_ms.is_none()
                && now_ms - ord.placed_ts_ms >= latency_ms
                && bbo.bid_px > ord.price + 1e-12
            {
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
    pub is_opening: bool,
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
    // Separate opening-entry-only markout (measures pure entry signal quality!)
    pub open_sum_5s_bps: f64,
    pub open_cnt_5s: u64,
    pub open_sum_15s_bps: f64,
    pub open_cnt_15s: u64,
    pub open_sum_60s_bps: f64,
    pub open_cnt_60s: u64,
}

impl MarkoutAgg {
    pub fn record(&mut self, horizon: u64, bps: f64, is_opening: bool) {
        match horizon {
            5 => {
                self.sum_5s_bps += bps;
                self.cnt_5s += 1;
                if is_opening {
                    self.open_sum_5s_bps += bps;
                    self.open_cnt_5s += 1;
                }
            }
            15 => {
                self.sum_15s_bps += bps;
                self.cnt_15s += 1;
                if is_opening {
                    self.open_sum_15s_bps += bps;
                    self.open_cnt_15s += 1;
                }
            }
            60 => {
                self.sum_60s_bps += bps;
                self.cnt_60s += 1;
                if is_opening {
                    self.open_sum_60s_bps += bps;
                    self.open_cnt_60s += 1;
                }
            }
            _ => {}
        }
    }

    pub fn mean_5s(&self) -> f64 {
        if self.cnt_5s > 0 { self.sum_5s_bps / self.cnt_5s as f64 } else { 0.0 }
    }
    pub fn mean_15s(&self) -> f64 {
        if self.cnt_15s > 0 { self.sum_15s_bps / self.cnt_15s as f64 } else { 0.0 }
    }
    pub fn mean_60s(&self) -> f64 {
        if self.cnt_60s > 0 { self.sum_60s_bps / self.cnt_60s as f64 } else { 0.0 }
    }
    pub fn open_mean_5s(&self) -> f64 {
        if self.open_cnt_5s > 0 { self.open_sum_5s_bps / self.open_cnt_5s as f64 } else { 0.0 }
    }
    pub fn open_mean_15s(&self) -> f64 {
        if self.open_cnt_15s > 0 { self.open_sum_15s_bps / self.open_cnt_15s as f64 } else { 0.0 }
    }
    pub fn open_mean_60s(&self) -> f64 {
        if self.open_cnt_60s > 0 { self.open_sum_60s_bps / self.open_cnt_60s as f64 } else { 0.0 }
    }
}

#[derive(Debug, Default)]
pub struct MarkoutTracker {
    pending: VecDeque<PendingMarkout>,
}

impl MarkoutTracker {
    pub fn push(
        &mut self,
        symbol_key: String,
        side: Side,
        fill_px: f64,
        fill_ts_ms: i64,
        is_opening: bool,
    ) {
        if self.pending.len() >= 4096 {
            self.pending.pop_front();
        }
        self.pending.push_back(PendingMarkout {
            symbol_key,
            side,
            fill_px,
            fill_ts_ms,
            is_opening,
            done_5s: false,
            done_15s: false,
            done_60s: false,
        });
    }

    /// Evaluate due markouts using a callback `mid_lookup(symbol_key) -> Option<f64>`.
    /// Returns completed `(symbol_key, horizon_sec, markout_bps, is_opening)` tuples.
    pub fn poll<F>(&mut self, now_ms: i64, mut mid_lookup: F) -> Vec<(String, u64, f64, bool)>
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
                out.push((item.symbol_key.clone(), 5, bps, item.is_opening));
            }
            if !item.done_15s && age >= 15_000 {
                item.done_15s = true;
                out.push((item.symbol_key.clone(), 15, bps, item.is_opening));
            }
            if !item.done_60s && age >= 60_000 {
                item.done_60s = true;
                out.push((item.symbol_key.clone(), 60, bps, item.is_opening));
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
    fn test_conservative_trade_through_caps_by_trade_volume() {
        let mut so = ShadowOrders::default();
        so.bid = Some(ShadowOrder {
            side: Side::Buy,
            price: 100.00,
            qty: 1.5,
            reduce_only: false,
            placed_ts_ms: 1000,
            queue_ahead_qty: 5.0,
            alo_validated: true,
            cancel_effective_at_ms: None,
        });

        // A small 0.4 trade prints strictly below 100.00 -> with cap_mult=1.0, fills ONLY 0.4 (NOT 1.5!)
        let f1 = so
            .on_live_trade(Side::Sell, 99.95, 0.4, 1100, 1100, 18, 0.30, 1.0)
            .unwrap();
        assert!((f1.qty - 0.4).abs() < 1e-9);
        assert_eq!(f1.trigger, "trade_through");
        // Remaining 1.1 stays resting with queue_ahead cleared
        let rem = so.bid.as_ref().unwrap();
        assert!((rem.qty - 1.1).abs() < 1e-9);
        assert!((rem.queue_ahead_qty).abs() < 1e-9);

        // Next 2.0 trade clears the remaining 1.1
        let f2 = so
            .on_live_trade(Side::Sell, 99.94, 2.0, 1150, 1150, 18, 0.30, 1.0)
            .unwrap();
        assert!((f2.qty - 1.1).abs() < 1e-9);
        assert!(so.bid.is_none());
    }

    #[test]
    fn test_cancel_latency_race_and_alo_arrival_rejection() {
        let mut so = ShadowOrders::default();
        // 1. Place Bid @ 100.02 at t=1000 while BBO is 100.00/100.05
        so.bid = Some(ShadowOrder {
            side: Side::Buy,
            price: 100.02,
            qty: 1.0,
            reduce_only: false,
            placed_ts_ms: 1000,
            queue_ahead_qty: 0.0,
            alo_validated: false,
            cancel_effective_at_ms: None,
        });
        // By t=1020 (arrival after 18ms latency), Ask dropped to 100.01 -> ALO MUST reject!
        let rejs = so.poll_lifecycle(&bbo(99.99, 5.0, 100.01, 5.0), 1020, 18, true);
        assert_eq!(rejs, 1);
        assert!(so.bid.is_none());
        assert_eq!(so.stats.alo_rejections, 1);

        // 2. Resting order gets cancel requested at t=2000 with 18ms cancel latency -> effective at 2018
        so.bid = Some(ShadowOrder {
            side: Side::Buy,
            price: 100.00,
            qty: 1.0,
            reduce_only: false,
            placed_ts_ms: 1500,
            queue_ahead_qty: 0.0,
            alo_validated: true,
            cancel_effective_at_ms: None,
        });
        assert!(so.request_cancel(Side::Buy, 2000, 18));
        // Trade arrives at t=2010 BEFORE cancel lands -> adverse fill hits as "cancel_race"!
        let race = so
            .on_live_trade(Side::Sell, 99.95, 0.6, 2010, 2010, 18, 0.30, 1.0)
            .unwrap();
        assert_eq!(race.trigger, "cancel_race");
        assert!((race.qty - 0.6).abs() < 1e-9);
        // At t=2020 (after cancel effective), remaining 0.4 is gone and cannot fill!
        assert!(so
            .on_live_trade(Side::Sell, 99.90, 5.0, 2020, 2020, 18, 0.30, 1.0)
            .is_none());
        assert!(so.bid.is_none());
    }

    #[test]
    fn test_markout_tracker_separates_opening_and_closing_fills() {
        let mut mt = MarkoutTracker::default();
        mt.push("io:NVDA".into(), Side::Buy, 100.0, 1_000, true);
        mt.push("io:NVDA".into(), Side::Sell, 100.05, 1_000, false);
        let r5 = mt.poll(6_000, |_| Some(100.04));
        assert_eq!(r5.len(), 2);
        let mut agg = MarkoutAgg::default();
        for (_, h, bps, is_open) in r5 {
            agg.record(h, bps, is_open);
        }
        assert_eq!(agg.cnt_5s, 2);
        assert_eq!(agg.open_cnt_5s, 1);
        assert!((agg.open_mean_5s() - 4.0).abs() < 1e-6);
    }
}
