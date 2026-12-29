use arb_core::{BboSnapshot, InstrumentSpec, Side, VenueId};
use crate::config::ShadowConfig;
use crate::quoter::{needs_requote, QuoteDecision};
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

/// Per-symbol Shadow order book state (L0 Bid/Ask plus optional outer grid levels).
#[derive(Debug, Default, Clone)]
pub struct ShadowOrders {
    pub bid: Option<ShadowOrder>,
    pub ask: Option<ShadowOrder>,
    pub extra_bids: Vec<ShadowOrder>,
    pub extra_asks: Vec<ShadowOrder>,
    pub last_action_ms: i64,
    pub stats: SimExecStats,
    flow: VecDeque<(i64, Side, f64)>,
    pub thin_market: bool,
}

impl ShadowOrders {
    pub fn reset_flow(&mut self) {
        self.flow.clear();
    }

    fn prune_flow(&mut self, now: i64, window_ms: i64) {
        while self.flow.front().is_some_and(|(t, _, _)| *t <= now - window_ms) {
            self.flow.pop_front();
        }
    }

    fn enough_flow(&mut self, now: i64, window_ms: i64, clip: f64) -> bool {
        self.prune_flow(now, window_ms);
        let mut buy = 0.0;
        let mut sell = 0.0;
        for &(ts, side, amount) in self.flow.iter().rev() {
            if ts > now || ts <= now - window_ms { continue; }
            match side { Side::Buy => buy += amount, Side::Sell => sell += amount }
            if buy >= clip && sell >= clip { return true; }
        }
        false
    }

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
        let mut issued = false;
        let (slot, extras) = match side {
            Side::Buy => (&mut self.bid, &mut self.extra_bids),
            Side::Sell => (&mut self.ask, &mut self.extra_asks),
        };
        if let Some(ord) = slot.as_mut() {
            if ord.cancel_effective_at_ms.is_none() {
                if cancel_latency_ms <= 0 {
                    *slot = None;
                } else {
                    ord.cancel_effective_at_ms = Some(now_ms + cancel_latency_ms);
                }
                issued = true;
            }
        }
        if !extras.is_empty() {
            if cancel_latency_ms <= 0 {
                extras.clear();
                issued = true;
            } else {
                for ord in extras.iter_mut() {
                    if ord.cancel_effective_at_ms.is_none() {
                        ord.cancel_effective_at_ms = Some(now_ms + cancel_latency_ms);
                        issued = true;
                    }
                }
            }
        }
        issued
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
        let mut poll_one = |ord: &mut ShadowOrder| -> bool {
            if let Some(ct) = ord.cancel_effective_at_ms {
                if now_ms >= ct {
                    return false;
                }
            }
            if !ord.alo_validated && now_ms - ord.placed_ts_ms >= order_latency_ms {
                let crosses = match ord.side {
                    Side::Buy => bbo.ask_px > 0.0 && ord.price >= bbo.ask_px - 1e-12,
                    Side::Sell => bbo.bid_px > 0.0 && ord.price <= bbo.bid_px + 1e-12,
                };
                if simulate_alo_reject && crosses {
                    self.stats.alo_rejections += 1;
                    alo_rejs += 1;
                    return false;
                }
                ord.alo_validated = true;
            }
            true
        };
        if let Some(ord) = &mut self.bid {
            if !poll_one(ord) {
                self.bid = None;
            }
        }
        if let Some(ord) = &mut self.ask {
            if !poll_one(ord) {
                self.ask = None;
            }
        }
        self.extra_bids.retain_mut(|ord| poll_one(ord));
        self.extra_asks.retain_mut(|ord| poll_one(ord));
        alo_rejs
    }

    /// Use the same queue, cancellation and residual-order rules online and in replay.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_quotes(
        &mut self, dec: &QuoteDecision, bbo: &BboSnapshot, spec: &InstrumentSpec,
        position: f64, now: i64, min_ms: i64, deadband: f64, cfg: &ShadowConfig,
    ) -> (bool, bool) {
        let mut action = false;
        let mut toxic = false;
        self.thin_market = spec.venue == VenueId::HlMain
            && cfg.alt_flow.is_some_and(|(ms, clip)| !self.enough_flow(now, ms, clip));
        for (side, target, urgent, reducing) in [
            (Side::Buy, dec.bid, dec.urgent_cancel_bid, position < 0.0),
            (Side::Sell, dec.ask, dec.urgent_cancel_ask, position > 0.0),
        ] {
            let slot = match side { Side::Buy => &mut self.bid, Side::Sell => &mut self.ask };
            if slot.as_ref().is_some_and(|o| o.cancel_effective_at_ms.is_some()) {
                continue;
            }
            // A partial fill can leave less than the minimum for a NEW order (even < min_notional * 0.5
            // where quoter treats position as flat and proposes a fresh opening order!).
            // Preserve an existing resting reduce-only remainder unless urgently canceled.
            let keep_dust_exit = reducing
                && slot.as_ref().is_some_and(|order| {
                    order.reduce_only
                        && order.qty <= position.abs() + 1e-10
                        && spec.floor_qty(position.abs()) * order.price < spec.min_notional
                });
            if keep_dust_exit && !urgent {
                continue;
            }
            // Withdraw only opening orders. Neither hard stops nor passive exits
            // require a two-sided market, even during a prolonged trading lull.
            let target = target.filter(|t| !self.thin_market || t.reduce_only);
            let Some(t) = target else {
                let Some(order) = slot.as_ref() else { continue };
                let withdraw_open = self.thin_market && !order.reduce_only;
                if !urgent && !withdraw_open && now - self.last_action_ms < min_ms {
                    continue;
                }
                if self.request_cancel(side, now, cfg.cancel_latency_ms) {
                    action = true;
                    toxic |= urgent;
                }
                continue;
            };
            let replace = match slot.as_ref() {
                None => t.reduce_only || self.last_action_ms == 0 || now - self.last_action_ms >= min_ms,
                Some(r) => r.reduce_only != t.reduce_only || needs_requote(
                    r.price, r.qty, &t, self.last_action_ms, now, min_ms, deadband,
                ),
            };
            if !replace { continue; }
            // Never reset the OTHER side's time priority or replenish its partial fill.
            let keep_queue = slot.as_ref().filter(|o| o.reduce_only == t.reduce_only
                && (o.price - t.price).abs() <= 1e-12 && o.qty >= t.qty);
            let (queue, placed, validated) = keep_queue
                .map(|o| (o.queue_ahead_qty, o.placed_ts_ms, o.alo_validated))
                .unwrap_or_else(|| (Self::estimate_queue_ahead(
                    side, t.price, bbo, cfg.join_queue_fraction,
                ), now, false));
            *slot = Some(ShadowOrder {
                side, price: t.price, qty: t.qty, reduce_only: t.reduce_only,
                placed_ts_ms: placed, queue_ahead_qty: queue, alo_validated: validated,
                cancel_effective_at_ms: None,
            });
            action = true;
        }
        // Reconcile optional outer multi-level grid orders (`extra_bids` / `extra_asks`) with calm
        // outer deadband so deep ladder levels preserve queue priority and avoid request churn.
        let outer_deadband = deadband.max(6.0);
        for (side, targets, urgent) in [
            (Side::Buy, &dec.extra_bids, dec.urgent_cancel_bid),
            (Side::Sell, &dec.extra_asks, dec.urgent_cancel_ask),
        ] {
            let extras = match side {
                Side::Buy => &mut self.extra_bids,
                Side::Sell => &mut self.extra_asks,
            };
            if targets.is_empty() && extras.is_empty() {
                continue;
            }
            if targets.is_empty() {
                if !urgent && now - self.last_action_ms < min_ms {
                    continue;
                }
                if cfg.cancel_latency_ms <= 0 {
                    extras.clear();
                    action = true;
                } else {
                    for o in extras.iter_mut() {
                        if o.cancel_effective_at_ms.is_none() {
                            o.cancel_effective_at_ms = Some(now + cfg.cancel_latency_ms);
                            action = true;
                        }
                    }
                }
                continue;
            }
            if self.last_action_ms > 0 && now - self.last_action_ms < min_ms {
                continue;
            }
            let active_count = extras.iter().filter(|o| o.cancel_effective_at_ms.is_none()).count();
            let mut need_sync = active_count != targets.len();
            if !need_sync {
                for (o, t) in extras.iter().filter(|o| o.cancel_effective_at_ms.is_none()).zip(targets.iter()) {
                    if needs_requote(o.price, o.qty, t, self.last_action_ms, now, min_ms, outer_deadband) {
                        need_sync = true;
                        break;
                    }
                }
            }
            if need_sync {
                let mut next = Vec::with_capacity(targets.len());
                for t in targets {
                    let prev = extras.iter().find(|o| {
                        o.cancel_effective_at_ms.is_none()
                            && o.reduce_only == t.reduce_only
                            && (o.price - t.price).abs() <= 1e-12
                            && o.qty >= t.qty
                    });
                    let (queue, placed, validated) = prev
                        .map(|o| (o.queue_ahead_qty, o.placed_ts_ms, o.alo_validated))
                        .unwrap_or_else(|| (
                            Self::estimate_queue_ahead(side, t.price, bbo, cfg.join_queue_fraction),
                            now,
                            false,
                        ));
                    next.push(ShadowOrder {
                        side,
                        price: t.price,
                        qty: t.qty,
                        reduce_only: t.reduce_only,
                        placed_ts_ms: placed,
                        queue_ahead_qty: queue,
                        alo_validated: validated,
                        cancel_effective_at_ms: None,
                    });
                }
                *extras = next;
                action = true;
            }
        }
        if action { self.last_action_ms = now; }
        (action, toxic)
    }

    /// Bound a reduce-only order by actual inventory, even during a cancel race.
    pub fn cap_reductions(&mut self, position: f64, spec: &InstrumentSpec) {
        for (slot, limit) in [(&mut self.bid, -position), (&mut self.ask, position)] {
            if let Some(o) = slot.as_mut().filter(|o| o.reduce_only) {
                o.qty = spec.floor_qty(o.qty.min(limit.max(0.0)));
                if o.qty < spec.min_base { *slot = None; }
            }
        }
    }

    /// Conservative volume-capped matching across L0 and any outer grid levels on the hit side.
    /// A single trade print can never fill more total base qty than `qty * cap` across ALL levels!
    #[allow(clippy::too_many_arguments)]
    pub fn match_print_all(
        &mut self, aggressor: Side, px: f64, qty: f64, trade_ts: i64, now: i64,
        spec: &InstrumentSpec, position: f64, cfg: &ShadowConfig,
    ) -> Vec<SimFill> {
        self.cap_reductions(position, spec);
        let fills = self.on_live_trade_all(
            aggressor, px, qty, trade_ts, now, cfg.order_latency_ms,
            spec.maker_fee_bps, cfg.trade_through_cap_mult, Some(spec),
        );
        // Record after matching so a public print can never fill a quote it just enabled.
        if let Some((window, _)) = cfg.alt_flow.filter(|_| spec.venue == VenueId::HlMain) {
            let usd = px * qty;
            if px > 0.0 && qty > 0.0 && usd.is_finite() {
                self.prune_flow(now, window);
                self.flow.push_back((now, aggressor, usd));
            }
        }
        fills
    }

    /// A queue estimate may include a fractional lot, but an exchange fill cannot.
    #[allow(clippy::too_many_arguments)]
    pub fn match_print(
        &mut self, aggressor: Side, px: f64, qty: f64, trade_ts: i64, now: i64,
        spec: &InstrumentSpec, position: f64, cfg: &ShadowConfig,
    ) -> Option<SimFill> {
        self.match_print_all(aggressor, px, qty, trade_ts, now, spec, position, cfg)
            .into_iter()
            .next()
    }

    #[allow(clippy::too_many_arguments)]
    fn on_live_trade_all(
        &mut self, aggressor: Side, px: f64, size: f64, trade_ts: i64, now: i64,
        latency: i64, fee_bps: f64, cap: f64, spec: Option<&InstrumentSpec>,
    ) -> Vec<SimFill> {
        let mut out = Vec::new();
        if !(px.is_finite() && px > 0.0 && size.is_finite() && size > 0.0) {
            return out;
        }
        let mut rem_trade_vol = size;
        let (slot, extras) = match aggressor {
            Side::Sell => (&mut self.bid, &mut self.extra_bids),
            Side::Buy => (&mut self.ask, &mut self.extra_asks),
        };
        let mut stats_delta = SimExecStats::default();
        let mut try_match = |ord: &mut ShadowOrder| -> (Option<SimFill>, bool) {
            if ord.cancel_effective_at_ms.is_some_and(|t| now >= t || trade_ts >= t) {
                return (None, false);
            }
            if rem_trade_vol <= 1e-12 {
                return (None, true);
            }
            let arrival = ord.placed_ts_ms + latency;
            if now < arrival || trade_ts < arrival {
                return (None, true);
            }
            let through = match aggressor {
                Side::Sell => px < ord.price - 1e-12,
                Side::Buy => px > ord.price + 1e-12,
            };
            let available = if through {
                ord.queue_ahead_qty = 0.0;
                if cap > 0.0 { rem_trade_vol * cap } else { ord.qty }
            } else if (px - ord.price).abs() <= 1e-12 {
                let ahead = ord.queue_ahead_qty.min(rem_trade_vol);
                ord.queue_ahead_qty -= ahead;
                rem_trade_vol - ahead
            } else {
                return (None, true);
            };
            let raw = available.min(ord.qty);
            let qty = spec.map_or(raw, |sp| sp.floor_qty(raw));
            if qty <= 1e-12 {
                return (None, true);
            }
            let trigger = if ord.cancel_effective_at_ms.is_some() {
                stats_delta.cancel_race_fills += 1;
                "cancel_race"
            } else if through {
                stats_delta.trade_through_fills += 1;
                "trade_through"
            } else {
                stats_delta.queue_fills += 1;
                "queue_fill"
            };
            let fill = SimFill { side: ord.side, price: ord.price, qty, fee_bps, is_taker: false, trigger };
            ord.qty -= qty;
            if cap > 0.0 {
                rem_trade_vol = (rem_trade_vol - qty / cap).max(0.0);
            }
            (Some(fill), ord.qty > 1e-12)
        };

        if let Some(ord) = slot.as_mut() {
            let (fill, keep) = try_match(ord);
            if let Some(f) = fill {
                out.push(f);
            }
            if !keep {
                *slot = None;
            }
        }
        if !extras.is_empty() {
            extras.retain_mut(|ord| {
                let (fill, keep) = try_match(ord);
                if let Some(f) = fill {
                    out.push(f);
                }
                keep
            });
        }
        self.stats.cancel_race_fills += stats_delta.cancel_race_fills;
        self.stats.trade_through_fills += stats_delta.trade_through_fills;
        self.stats.queue_fills += stats_delta.queue_fills;
        out
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn on_live_trade(
        &mut self, aggressor: Side, px: f64, size: f64, trade_ts: i64, now: i64,
        latency: i64, fee_bps: f64, cap: f64, spec: Option<&InstrumentSpec>,
    ) -> Option<SimFill> {
        self.on_live_trade_all(aggressor, px, size, trade_ts, now, latency, fee_bps, cap, spec)
            .into_iter()
            .next()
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
            .on_live_trade(Side::Sell, 99.95, 0.4, 1100, 1100, 18, 0.30, 1.0, None)
            .unwrap();
        assert!((f1.qty - 0.4).abs() < 1e-9);
        assert_eq!(f1.trigger, "trade_through");
        // Remaining 1.1 stays resting with queue_ahead cleared
        let rem = so.bid.as_ref().unwrap();
        assert!((rem.qty - 1.1).abs() < 1e-9);
        assert!((rem.queue_ahead_qty).abs() < 1e-9);

        // Next 2.0 trade clears the remaining 1.1
        let f2 = so
            .on_live_trade(Side::Sell, 99.94, 2.0, 1150, 1150, 18, 0.30, 1.0, None)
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
            .on_live_trade(Side::Sell, 99.95, 0.6, 2010, 2010, 18, 0.30, 1.0, None)
            .unwrap();
        assert_eq!(race.trigger, "cancel_race");
        assert!((race.qty - 0.6).abs() < 1e-9);
        // At t=2020 (after cancel effective), remaining 0.4 is gone and cannot fill!
        assert!(so
            .on_live_trade(Side::Sell, 99.90, 5.0, 2020, 2020, 18, 0.30, 1.0, None)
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

    #[test]
    fn test_multi_level_grid_sweep_is_strictly_volume_capped() {
        let mut so = ShadowOrders::default();
        so.bid = Some(ShadowOrder {
            side: Side::Buy, price: 99.80, qty: 1.0, reduce_only: false,
            placed_ts_ms: 1000, queue_ahead_qty: 0.0, alo_validated: true, cancel_effective_at_ms: None,
        });
        so.extra_bids = vec![
            ShadowOrder {
                side: Side::Buy, price: 99.60, qty: 1.0, reduce_only: false,
                placed_ts_ms: 1000, queue_ahead_qty: 0.0, alo_validated: true, cancel_effective_at_ms: None,
            },
            ShadowOrder {
                side: Side::Buy, price: 99.40, qty: 1.0, reduce_only: false,
                placed_ts_ms: 1000, queue_ahead_qty: 0.0, alo_validated: true, cancel_effective_at_ms: None,
            },
        ];
        // A single 1.4-unit sell sweeps down to 99.30 -> MUST fill L0 (1.0) + partial L1 (0.4) = 1.4 total,
        // NEVER 3.0 across all 3 levels!
        let fills = so.on_live_trade_all(Side::Sell, 99.30, 1.4, 1100, 1100, 18, 0.30, 1.0, None);
        assert_eq!(fills.len(), 2);
        assert!((fills[0].price - 99.80).abs() < 1e-9 && (fills[0].qty - 1.0).abs() < 1e-9);
        assert!((fills[1].price - 99.60).abs() < 1e-9 && (fills[1].qty - 0.4).abs() < 1e-9);
        assert!(so.bid.is_none());
        assert_eq!(so.extra_bids.len(), 2);
        assert!((so.extra_bids[0].qty - 0.6).abs() < 1e-9);
        assert!((so.extra_bids[1].qty - 1.0).abs() < 1e-9);
    }
}
