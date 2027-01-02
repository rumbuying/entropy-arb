use crate::engine::{make_vol_cloid, OrderOwnership, TrackedOrder, VolEngine};
use chrono::{Timelike, Utc};
use tracing::{info, warn};
use vol_core::{
    canonical_symbol, compute_ioc_price, compute_mm_quote, now_ms, pacer_allows_new_cycle,
    CyclePhase, CycleRecord, FillEvent, MmPosition, MmQuoteTarget, MmSymbolSignal, OrderPolicy,
    Side, TaskStatus, VenueId, VolMode, VolTaskConfig,
};
use vol_store::StoredTrackedOrder;
use vol_venues::PlaceLimitReq;

/// Per-symbol runtime state for Mode M5 (`VolMode::SingleVenueMm`).
#[derive(Debug, Clone, Default)]
pub(crate) struct MmSymbolRuntime {
    pub signal: MmSymbolSignal,
    pub pos: MmPosition,
    pub bid_order: Option<TrackedOrder>,
    pub ask_order: Option<TrackedOrder>,
    pub active_cycle: Option<CycleRecord>,
    pub last_bid_req_ms: i64,
    pub last_ask_req_ms: i64,
    pub last_flatten_ms: i64,
    pub unaccounted_stop_seen: bool,
    pub last_note: String,
}

impl MmSymbolRuntime {
    pub fn has_open_pos(&self, dust: f64) -> bool {
        self.pos.qty.abs() >= dust
    }
}

impl VolEngine {
    /// Update M5 signal state on a Binance-F leader tick and IMMEDIATELY hard-pull any
    /// threatened resting bid/ask order (sub-10ms toxic defense).
    pub(crate) async fn on_mm_leader_tick(&mut self, symbol: &str, leader_mid: f64, now: i64) {
        let mut urgent_cancels: Vec<(String, TrackedOrder)> = Vec::new();
        for (tid, tr) in &mut self.tasks {
            if tr.stored.config.mode != VolMode::SingleVenueMm {
                continue;
            }
            let watches = tr
                .stored
                .config
                .canonical_symbols()
                .iter()
                .any(|s| s == symbol)
                || tr.mm_syms.contains_key(symbol);
            if !watches {
                continue;
            }
            let tox_bp = tr.stored.config.toxic_jump_bps.max(0.4);
            let mm = tr.mm_syms.entry(symbol.to_string()).or_default();
            mm.signal.on_leader_tick(leader_mid, now, tox_bp, 2_500);

            if mm.signal.is_bid_toxic(now) {
                if let Some(ref ord) = mm.bid_order {
                    if !ord.reduce_only {
                        let o = mm.bid_order.take().unwrap();
                        urgent_cancels.push((tid.clone(), o));
                    }
                }
            }
            if mm.signal.is_ask_toxic(now) {
                if let Some(ref ord) = mm.ask_order {
                    if !ord.reduce_only {
                        let o = mm.ask_order.take().unwrap();
                        urgent_cancels.push((tid.clone(), o));
                    }
                }
            }
        }
        for (tid, ord) in urgent_cancels {
            self.cancel_tracked_order(&ord).await;
            info!(
                "[vol-mm] [{}] toxic hard-pull {} {:?}",
                tid, ord.symbol, ord.side
            );
        }
    }

    /// Update M5 persistent cross-venue log ratio `ln(maker_mid / leader_mid)` when maker BBO ticks.
    pub(crate) fn on_mm_bbo_updated(
        &mut self,
        venue: VenueId,
        symbol: &str,
        maker_mid: f64,
        ts_ms: i64,
    ) {
        if !(maker_mid > 0.0) {
            return;
        }
        let leader_mid = self
            .bbos
            .read()
            .get(&(VenueId::BinanceF, symbol.to_string()))
            .filter(|b| b.is_valid())
            .map(|b| b.mid());
        let Some(lmid) = leader_mid else {
            return;
        };
        for tr in self.tasks.values_mut() {
            if tr.stored.config.mode != VolMode::SingleVenueMm
                || tr.stored.config.primary_venue != venue
            {
                continue;
            }
            if tr
                .stored
                .config
                .canonical_symbols()
                .iter()
                .any(|s| s == symbol)
                || tr.mm_syms.contains_key(symbol)
            {
                let mm = tr.mm_syms.entry(symbol.to_string()).or_default();
                mm.signal.update_ratio(maker_mid, lmid, ts_ms);
            }
        }
    }

    /// Drive a single Mode M5 (`SingleVenueMm`) task across all its configured symbols concurrently.
    pub(crate) async fn tick_mm_task(&mut self, task_id: &str, now: i64) {
        let (cfg, status, today_vol, today_pnl, wear_widen) = {
            let Some(tr) = self.tasks.get(task_id) else {
                return;
            };
            (
                tr.stored.config.clone(),
                tr.stored.status,
                tr.today_target_vol_usd,
                tr.today_net_pnl_usd,
                tr.wear_widen_bps,
            )
        };

        // Idle -> skip; Stopped -> normally skip, EXCEPT if a delayed fill/order appeared after
        // stop (e.g. flatten=true with open inventory, or lingering resting order) -> re-arm Stopping!
        if status == TaskStatus::Idle {
            return;
        }
        if status == TaskStatus::Stopped {
            let needs_rearm = self
                .tasks
                .get(task_id)
                .map(|tr| {
                    tr.mm_syms.iter().any(|(sym, mm)| {
                        let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, sym);
                        mm.bid_order.is_some()
                            || mm.ask_order.is_some()
                            || (tr.stop_flatten && mm.has_open_pos(dust))
                    })
                })
                .unwrap_or(false);
            if !needs_rearm {
                return;
            }
            if let Some(tr) = self.tasks.get_mut(task_id) {
                tr.stored.status = TaskStatus::Stopping;
                tr.stored.updated_ts_ms = now;
                let _ = self.store.upsert_task(&tr.stored);
            }
            self.tick_mm_flatten_all(task_id, &cfg, now).await;
            return;
        }

        let venue = cfg.primary_venue;
        let Some(v_arc) = self.venues.get(&venue).cloned() else {
            self.set_task_note(task_id, format!("venue_{venue}_missing"));
            return;
        };
        if !v_arc.is_stream_healthy() {
            self.set_task_note(task_id, format!("venue_{venue}_stream_down"));
            return;
        }
        if !self.risk.dry_run && !v_arc.has_credentials() {
            self.set_task_note(task_id, format!("venue_{venue}_no_creds"));
            return;
        }

        // Handle Stopping or HaltedRisk: cancel all resting orders & flatten any open inventory via IOC
        if matches!(status, TaskStatus::Stopping | TaskStatus::HaltedRisk) {
            self.tick_mm_flatten_all(task_id, &cfg, now).await;
            return;
        }

        // Determine whether new opening entries are allowed
        let mut allow_open = status == TaskStatus::Running;
        let mut block_reason: Option<String> = None;

        if allow_open {
            let (today_sum, _) = self.compute_summaries();
            let global_loss = (-today_sum.net_pnl_usd).max(0.0);
            if global_loss >= self.risk.max_global_daily_burn_usd {
                allow_open = false;
                block_reason = Some(format!(
                    "global_burn_cap (${:.2} >= ${:.2})",
                    global_loss, self.risk.max_global_daily_burn_usd
                ));
            }
        }
        if allow_open {
            let secs_today = Utc::now().num_seconds_from_midnight() as u64;
            let (ok, reason) = pacer_allows_new_cycle(&cfg, today_vol, today_pnl, secs_today);
            if !ok {
                allow_open = false;
                block_reason = Some(reason);
            }
        }
        if allow_open {
            if let Some(acc) = self.accounts.get(&venue) {
                if acc.equity_usd > 10.0
                    && acc.free_margin_ratio() < self.risk.min_free_margin_open_ratio
                {
                    allow_open = false;
                    block_reason = Some(format!(
                        "low_free_margin_{venue}({:.1}%)",
                        acc.free_margin_ratio() * 100.0
                    ));
                }
            }
        }

        // Gather all symbols to drive (configured + any with lingering inventory/orders)
        let mut syms = cfg.canonical_symbols();
        if let Some(tr) = self.tasks.get(task_id) {
            for s in tr.mm_syms.keys() {
                if !syms.contains(s) {
                    syms.push(s.clone());
                }
            }
        }

        let mut active_quotes = 0usize;
        let mut open_pos_ntl = 0.0f64;
        let mut open_syms = 0usize;
        let mut dry_preview: Option<String> = None;

        for sym in syms {
            let spec = self.specs.read().get(&(venue, sym.clone())).cloned();
            let bbo = self.bbos.read().get(&(venue, sym.clone())).copied();
            let (Some(spec), Some(bbo)) = (spec, bbo) else {
                continue;
            };
            if !bbo.is_valid() {
                continue;
            }
            let leader_mid = self
                .bbos
                .read()
                .get(&(VenueId::BinanceF, sym.clone()))
                .filter(|b| b.is_valid())
                .map(|b| b.mid());

            // Check SharedAccountGuard conflict and optional 0bp fee enforcement
            let conflict = self.candidate_conflict(task_id, venue, venue, &sym);
            let fee_blocked = cfg.require_zero_fee_hedge
                && (spec.maker_fee_bps > 0.05
                    || (matches!(venue, VenueId::Lighter | VenueId::LighterRh)
                        && spec.taker_fee_bps > 0.05));
            let sym_allow_open = allow_open && conflict.is_none() && !fee_blocked;
            if fee_blocked && block_reason.is_none() {
                block_reason = Some(format!(
                    "fee_gate_{venue}({}: m={:.2}bp t={:.2}bp)",
                    sym, spec.maker_fee_bps, spec.taker_fee_bps
                ));
            }

            // Ensure signal ratio warms up on tick even if BBO didn't change
            let (sig_clone, pos_copy, cur_bid, cur_ask, last_bid_ms, last_ask_ms, last_flat_ms) = {
                let Some(tr) = self.tasks.get_mut(task_id) else {
                    return;
                };
                let mm = tr.mm_syms.entry(sym.clone()).or_default();
                if let Some(lm) = leader_mid {
                    if !mm.signal.ratio_init {
                        mm.signal.update_ratio(bbo.mid(), lm, now);
                    }
                }
                (
                    mm.signal.clone(),
                    mm.pos,
                    mm.bid_order.clone(),
                    mm.ask_order.clone(),
                    mm.last_bid_req_ms,
                    mm.last_ask_req_ms,
                    mm.last_flatten_ms,
                )
            };

            let pos_ntl = pos_copy.qty.abs() * bbo.mid();
            if pos_copy.qty.abs() >= spec.qty_step * 0.5 {
                open_pos_ntl += pos_ntl;
                open_syms += 1;
            }

            let dec = compute_mm_quote(
                now,
                &bbo,
                leader_mid,
                &spec,
                &sig_clone,
                pos_copy,
                sym_allow_open,
                wear_widen,
                &cfg,
            );

            if let Some(tr) = self.tasks.get_mut(task_id) {
                if let Some(mm) = tr.mm_syms.get_mut(&sym) {
                    mm.last_note = format!("{} (disloc={:+.2}bp)", dec.note, dec.disloc_bps);
                }
            }

            if self.risk.dry_run {
                if dry_preview.is_none() && (dec.bid.is_some() || dec.ask.is_some()) {
                    dry_preview = Some(format!(
                        "DRY_RUN M5 {} {} bid={:?} ask={:?} (disloc={:+.2}bp)",
                        sym,
                        dec.note,
                        dec.bid.map(|b| format!("{:.5}x{:.3}", b.price, b.qty)),
                        dec.ask.map(|a| format!("{:.5}x{:.3}", a.price, a.qty)),
                        dec.disloc_bps
                    ));
                }
                if dec.bid.is_some() || dec.ask.is_some() {
                    active_quotes += 1;
                }
                continue;
            }

            // 1. Emergency hard-stop flatten
            if let Some((close_side, qty, ioc_px)) = dec.emergency_flatten {
                if now - last_flat_ms >= 2_500 || self.sim_mode {
                    if let Some(ord) = cur_bid {
                        self.cancel_tracked_order(&ord).await;
                    }
                    if let Some(ord) = cur_ask {
                        self.cancel_tracked_order(&ord).await;
                    }
                    if let Some(tr) = self.tasks.get_mut(task_id) {
                        if let Some(mm) = tr.mm_syms.get_mut(&sym) {
                            mm.bid_order = None;
                            mm.ask_order = None;
                            mm.last_flatten_ms = now;
                            mm.signal.record_hard_stop(now, 300);
                        }
                    }
                    warn!(
                        "[vol-mm] [{}] HARD STOP flatten {} {:?} qty={:.6} @ {:.5}",
                        task_id, sym, close_side, qty, ioc_px
                    );
                    self.store.log_event(
                        "WARN",
                        Some(task_id),
                        &format!("M5 hard-stop IOC flatten {sym} {close_side:?} qty={qty:.5}"),
                    );
                    self.place_mm_order(
                        task_id,
                        &cfg,
                        &sym,
                        close_side,
                        ioc_px,
                        qty,
                        OrderPolicy::Ioc,
                        true,
                    )
                    .await;
                }
                continue;
            }

            // 2. Reconcile Bid & Ask quotes cleanly
            self.reconcile_mm_side(
                task_id,
                &cfg,
                &sym,
                Side::Buy,
                cur_bid,
                dec.bid,
                dec.urgent_cancel_bid,
                last_bid_ms,
                now,
            )
            .await;

            self.reconcile_mm_side(
                task_id,
                &cfg,
                &sym,
                Side::Sell,
                cur_ask,
                dec.ask,
                dec.urgent_cancel_ask,
                last_ask_ms,
                now,
            )
            .await;

            if let Some(tr) = self.tasks.get(task_id) {
                if let Some(mm) = tr.mm_syms.get(&sym) {
                    if mm.bid_order.is_some() || mm.ask_order.is_some() {
                        active_quotes += 1;
                    }
                }
            }
        }

        let summary_note = if let Some(dp) = dry_preview {
            dp
        } else if let Some(br) = block_reason {
            format!("M5 {} (pos=${:.0})", br, open_pos_ntl)
        } else {
            format!(
                "M5 quoting {}/{} syms · open={} (${:.0})",
                active_quotes,
                cfg.symbols.len(),
                open_syms,
                open_pos_ntl
            )
        };
        self.set_task_note(task_id, summary_note);
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_mm_side(
        &mut self,
        task_id: &str,
        cfg: &VolTaskConfig,
        symbol: &str,
        side: Side,
        current: Option<TrackedOrder>,
        target: Option<MmQuoteTarget>,
        urgent_cancel: bool,
        last_req_ms: i64,
        now: i64,
    ) {
        let is_exit = target.map(|t| t.reduce_only).unwrap_or(false);
        let base_req_ms = cfg.mm_min_requote_ms.max(400) as i64;
        let req_ms = if self.sim_mode {
            0
        } else if is_exit {
            (base_req_ms / 2).max(400)
        } else {
            base_req_ms
        };
        let db_bps = if is_exit {
            (cfg.mm_deadband_bps * 0.6).max(0.25)
        } else {
            cfg.mm_deadband_bps.max(0.3)
        };

        match (current, target) {
            (Some(ord), None) => {
                // Cancel resting order no longer desired
                if urgent_cancel || now - ord.placed_ts_ms >= 300 || self.sim_mode {
                    self.clear_mm_order_slot(task_id, symbol, side);
                    self.cancel_tracked_order(&ord).await;
                }
            }
            (None, Some(tgt)) => {
                if now - last_req_ms >= req_ms {
                    self.place_mm_order(
                        task_id,
                        cfg,
                        symbol,
                        side,
                        tgt.price,
                        tgt.qty,
                        OrderPolicy::PostOnly,
                        tgt.reduce_only,
                    )
                    .await;
                }
            }
            (Some(ord), Some(tgt)) => {
                let price_diff_bps = ((tgt.price - ord.price).abs() / ord.price) * 10_000.0;
                let qty_changed = (tgt.qty - ord.qty).abs() > ord.qty * 0.25;
                if (price_diff_bps >= db_bps || qty_changed) && now - ord.placed_ts_ms >= req_ms {
                    // Cancel-first to guarantee zero duplicate resting orders on exchange!
                    self.clear_mm_order_slot(task_id, symbol, side);
                    self.cancel_tracked_order(&ord).await;
                    if self.sim_mode {
                        self.place_mm_order(
                            task_id,
                            cfg,
                            symbol,
                            side,
                            tgt.price,
                            tgt.qty,
                            OrderPolicy::PostOnly,
                            tgt.reduce_only,
                        )
                        .await;
                    }
                }
            }
            (None, None) => {}
        }
    }

    fn clear_mm_order_slot(&mut self, task_id: &str, symbol: &str, side: Side) {
        if let Some(tr) = self.tasks.get_mut(task_id) {
            if let Some(mm) = tr.mm_syms.get_mut(symbol) {
                match side {
                    Side::Buy => mm.bid_order = None,
                    Side::Sell => mm.ask_order = None,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn place_mm_order(
        &mut self,
        task_id: &str,
        cfg: &VolTaskConfig,
        symbol: &str,
        side: Side,
        price: f64,
        qty: f64,
        policy: OrderPolicy,
        reduce_only: bool,
    ) {
        let Some(v) = self.venues.get(&cfg.primary_venue).cloned() else {
            return;
        };
        let now = now_ms();
        let suffix = match (side, policy) {
            (Side::Buy, OrderPolicy::PostOnly) => "mb",
            (Side::Sell, OrderPolicy::PostOnly) => "ma",
            _ => "mf",
        };
        let cloid = make_vol_cloid(&cfg.id, now, suffix);
        let mm_cycle_key = format!("mm:{task_id}:{symbol}");
        let owner = OrderOwnership {
            task_id: task_id.to_string(),
            cycle_id: mm_cycle_key,
            symbol: symbol.to_string(),
            side,
            is_hedge: false,
            is_exit: reduce_only,
        };
        self.register_owned_order(cfg.primary_venue, None, &[cloid.as_str()], owner.clone());

        // Stamp last_req_ms before HTTP roundtrip so rapid ticks don't double-send
        if let Some(tr) = self.tasks.get_mut(task_id) {
            let mm = tr.mm_syms.entry(symbol.to_string()).or_default();
            match side {
                Side::Buy => mm.last_bid_req_ms = now,
                Side::Sell => mm.last_ask_req_ms = now,
            }
        }

        let outcome = v
            .place_limit(PlaceLimitReq {
                symbol: symbol.to_string(),
                side,
                price,
                qty,
                policy,
                reduce_only,
                client_order_id: cloid.clone(),
            })
            .await;

        if !outcome.accepted {
            self.owned_orders_by_cloid
                .remove(&(cfg.primary_venue, cloid));
            if !outcome.post_only_rejected {
                let backoff = if outcome.rate_limited { 8_000 } else { 3_000 };
                if let Some(tr) = self.tasks.get_mut(task_id) {
                    let mm = tr.mm_syms.entry(symbol.to_string()).or_default();
                    match side {
                        Side::Buy => mm.last_bid_req_ms = now + backoff,
                        Side::Sell => mm.last_ask_req_ms = now + backoff,
                    }
                }
                warn!(
                    "[vol-mm] [{}] place {} {:?} rejected: {:?}",
                    task_id, symbol, side, outcome.error
                );
            }
            return;
        }

        let oid = outcome.order_id.unwrap_or_else(|| cloid.clone());
        let norm_cloid = outcome.client_order_id.clone();
        self.register_owned_order(
            cfg.primary_venue,
            Some(&oid),
            &[cloid.as_str(), norm_cloid.as_str()],
            owner,
        );

        if policy != OrderPolicy::Ioc {
            let _ = self.store.upsert_tracked_order(&StoredTrackedOrder {
                task_id: task_id.to_string(),
                cycle_id: format!("mm:{task_id}:{symbol}"),
                venue: cfg.primary_venue,
                symbol: symbol.to_string(),
                order_id: oid.clone(),
                client_order_id: norm_cloid.clone(),
                side,
                price,
                qty,
                reduce_only,
                is_hedge: false,
                is_exit: reduce_only,
                placed_ts_ms: now,
            });
            if let Some(tr) = self.tasks.get_mut(task_id) {
                let mm = tr.mm_syms.entry(symbol.to_string()).or_default();
                let tracked = TrackedOrder {
                    venue: cfg.primary_venue,
                    symbol: symbol.to_string(),
                    order_id: oid.clone(),
                    client_order_id: norm_cloid.clone(),
                    side,
                    price,
                    qty,
                    reduce_only,
                    is_hedge: false,
                    is_exit: reduce_only,
                    is_chase_maker: false,
                    placed_ts_ms: now,
                };
                match side {
                    Side::Buy => mm.bid_order = Some(tracked),
                    Side::Sell => mm.ask_order = Some(tracked),
                }
            }
        }
        self.replay_buffered_fills(cfg.primary_venue, &oid, &[cloid.as_str(), norm_cloid.as_str()])
            .await;
    }

    /// Handle an incoming fill owned by a Mode M5 (`SingleVenueMm`) task.
    /// Maintains exact flat-to-flat `CycleRecord` attribution & `venue-ledger.json` cashflow.
    pub(crate) async fn handle_mm_fill(&mut self, task_id: &str, fill: FillEvent) {
        let now = now_ms();
        let (cfg, settled_opt) = {
            let Some(tr) = self.tasks.get_mut(task_id) else {
                return;
            };
            let cfg = tr.stored.config.clone();
            let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, &fill.symbol);

            // Idempotency guard FIRST so duplicate WS trade events NEVER double-apply inventory/PnL!
            let preview_cid = tr
                .mm_syms
                .get(&fill.symbol)
                .and_then(|m| m.active_cycle.as_ref())
                .map(|c| c.cycle_id.clone())
                .unwrap_or_else(|| format!("vmm_{}_{}", cfg.id, tr.stored.cycle_seq + 1));
            let inserted = self
                .store
                .insert_fill_idempotent(task_id, &preview_cid, &fill)
                .unwrap_or(true);
            if !inserted {
                return;
            }
            self.markout.record_fill(
                preview_cid,
                fill.venue,
                fill.symbol.clone(),
                fill.side,
                fill.price,
                fill.ts_ms,
            );

            let mm = tr.mm_syms.entry(fill.symbol.clone()).or_default();

            // Clear matched resting order slot if order_id/cloid matches
            let mut cleared_oid: Option<String> = None;
            let clear_if_match = |slot: &mut Option<TrackedOrder>, out_oid: &mut Option<String>| {
                let matched = slot.as_ref().map(|o| {
                    o.order_id == fill.order_id
                        || fill
                            .client_order_id
                            .as_deref()
                            .map(|c| c == o.client_order_id)
                            .unwrap_or(false)
                });
                if matched == Some(true) {
                    if let Some(ref mut o) = slot {
                        if fill.qty + dust >= o.qty {
                            *out_oid = Some(o.order_id.clone());
                            *slot = None;
                        } else {
                            o.qty = (o.qty - fill.qty).max(0.0);
                        }
                    }
                }
            };
            match fill.side {
                Side::Buy => clear_if_match(&mut mm.bid_order, &mut cleared_oid),
                Side::Sell => clear_if_match(&mut mm.ask_order, &mut cleared_oid),
            }
            if let Some(oid) = cleared_oid {
                let _ = self.store.delete_tracked_order(fill.venue, &oid);
            }

            // Determine whether this fill is opening/adding vs reducing
            let prev_qty = mm.pos.qty;
            let is_opening = prev_qty.abs() < dust || prev_qty.signum() == fill.side.sign();
            if is_opening {
                mm.signal.record_fill_cooldown(fill.side, now, 2_000);
            }
            let (_closed, _rpnl) = mm.pos.apply_fill(fill.side, fill.price, fill.qty, fill.ts_ms);
            mm.unaccounted_stop_seen = false;

            // If a delayed fill arrives AFTER the task transitioned to Stopped under flatten=true,
            // immediately re-enter Stopping so the next tick flattens the residual exposure!
            if tr.stored.status == TaskStatus::Stopped && tr.stop_flatten && mm.has_open_pos(dust)
            {
                warn!(
                    "[vol-mm] [{}] delayed fill arrived after stop (flatten=true) on {} (pos={:+.6}) -> re-entering Stopping",
                    task_id, fill.symbol, mm.pos.qty
                );
                tr.stored.status = TaskStatus::Stopping;
                tr.stored.updated_ts_ms = now;
                let _ = self.store.upsert_task(&tr.stored);
            }

            // Create / update / settle CycleRecord so SQLite, wear_bps, CPM & venue-ledger stay 100% exact!
            let mut settled_cyc: Option<CycleRecord> = None;

            if mm.active_cycle.is_none() {
                tr.stored.cycle_seq += 1;
                let cid = format!("vmm_{}_{}", cfg.id, tr.stored.cycle_seq);
                let mut cyc = CycleRecord::new(
                    cid,
                    &cfg,
                    fill.symbol.clone(),
                    fill.side,
                    fill.qty,
                    0,
                    fill.ts_ms,
                );
                cyc.phase = CyclePhase::Holding;
                cyc.entered_ts_ms = Some(fill.ts_ms);
                cyc.count_hedge_as_target = false;
                cyc.primary_entry_qty = fill.qty;
                cyc.primary_entry_notional = fill.price * fill.qty;
                cyc.primary_fee_usd = fill.fee_usd;
                cyc.entry_hedge_was_maker = fill.is_maker;
                cyc.recompute_attribution(Some(fill.price));
                let _ = self.store.upsert_cycle(&cyc);
                let _ = self.store.upsert_task(&tr.stored);
                mm.active_cycle = Some(cyc);
            } else {
                let mut cyc = mm.active_cycle.take().unwrap();
                if fill.side == cyc.primary_side {
                    // Scaling into same direction
                    cyc.primary_entry_qty += fill.qty;
                    cyc.primary_entry_notional += fill.price * fill.qty;
                    cyc.primary_fee_usd += fill.fee_usd;
                    cyc.recompute_attribution(Some(fill.price));
                    let _ = self.store.upsert_cycle(&cyc);
                    mm.active_cycle = Some(cyc);
                } else {
                    // Reducing, closing, or flipping
                    let open_rem = (cyc.primary_entry_qty - cyc.primary_exit_qty).max(0.0);
                    let close_q = fill.qty.min(open_rem);
                    let close_frac = if fill.qty > 1e-12 {
                        (close_q / fill.qty).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    cyc.primary_exit_qty += close_q;
                    cyc.primary_exit_notional += close_q * fill.price;
                    cyc.primary_fee_usd += fill.fee_usd * close_frac;
                    cyc.exit_hedge_was_maker = fill.is_maker;

                    let rem_after = (cyc.primary_entry_qty - cyc.primary_exit_qty).max(0.0);
                    if rem_after < dust {
                        // Roundtrip flat -> settle!
                        cyc.phase = CyclePhase::Settled;
                        cyc.settled_ts_ms = Some(now);
                        if cyc.close_reason.is_none() {
                            cyc.close_reason = Some(
                                if fill.is_maker {
                                    "mm_roundtrip"
                                } else {
                                    "mm_ioc_flatten"
                                }
                                .into(),
                            );
                        }
                        cyc.recompute_attribution(None);
                        let _ = self.store.upsert_cycle(&cyc);
                        settled_cyc = Some(cyc);

                        // If fill exceeded prior open qty, open fresh cycle on the flipped side!
                        let flip_q = (fill.qty - close_q).max(0.0);
                        if flip_q >= dust {
                            tr.stored.cycle_seq += 1;
                            let new_cid = format!("vmm_{}_{}", cfg.id, tr.stored.cycle_seq);
                            let mut flip_cyc = CycleRecord::new(
                                new_cid,
                                &cfg,
                                fill.symbol.clone(),
                                fill.side,
                                flip_q,
                                0,
                                fill.ts_ms,
                            );
                            flip_cyc.phase = CyclePhase::Holding;
                            flip_cyc.entered_ts_ms = Some(fill.ts_ms);
                            flip_cyc.count_hedge_as_target = false;
                            flip_cyc.primary_entry_qty = flip_q;
                            flip_cyc.primary_entry_notional = flip_q * fill.price;
                            flip_cyc.primary_fee_usd = fill.fee_usd * (1.0 - close_frac);
                            flip_cyc.entry_hedge_was_maker = fill.is_maker;
                            flip_cyc.recompute_attribution(Some(fill.price));
                            let _ = self.store.upsert_cycle(&flip_cyc);
                            let _ = self.store.upsert_task(&tr.stored);
                            mm.active_cycle = Some(flip_cyc);
                        }
                    } else {
                        cyc.recompute_attribution(Some(fill.price));
                        let _ = self.store.upsert_cycle(&cyc);
                        mm.active_cycle = Some(cyc);
                    }
                }
            }
            (cfg, settled_cyc)
        };

        if let Some(sc) = settled_opt {
            info!(
                "[vol-mm] [{}] roundtrip {} SETTLED: vol=${:.1} net=${:+.4} wear={:+.2}bp (CPM=${:+.0}/1M)",
                task_id, sc.symbol, sc.target_volume_usd, sc.net_pnl_usd, sc.wear_bps, sc.cpm_usd_per_m
            );
            self.store.log_event(
                "INFO",
                Some(task_id),
                &format!(
                    "M5 {} roundtrip | vol=${:.0} net=${:+.3} wear={:+.2}bp",
                    sc.symbol, sc.target_volume_usd, sc.net_pnl_usd, sc.wear_bps
                ),
            );
        }
        let _ = cfg;
        self.refresh_task_stats();
        let _ = self.store.compute_and_write_venue_ledger();
    }

    /// Reliably cancel all resting M5 orders and (when `stop_flatten || HaltedRisk`) IOC-flatten
    /// any remaining inventory before transitioning `Stopping -> Stopped`.
    /// Orders remain tracked until cancellation or exchange reconciliation confirms they are gone!
    pub(crate) async fn tick_mm_flatten_all(&mut self, task_id: &str, cfg: &VolTaskConfig, now: i64) {
        let mut cancels: Vec<(String, bool, TrackedOrder)> = Vec::new();
        let mut to_flatten: Vec<(String, Side, f64)> = Vec::new();
        let should_flatten = self
            .tasks
            .get(task_id)
            .map(|tr| tr.stored.status == TaskStatus::HaltedRisk || tr.stop_flatten)
            .unwrap_or(true);

        if let Some(tr) = self.tasks.get_mut(task_id) {
            for (sym, mm) in &mut tr.mm_syms {
                // Clone (do NOT `.take()`) so failed/timed-out cancels stay tracked for retry & fill matching!
                if let Some(ref o) = mm.bid_order {
                    cancels.push((sym.clone(), true, o.clone()));
                }
                if let Some(ref o) = mm.ask_order {
                    cancels.push((sym.clone(), false, o.clone()));
                }
                if should_flatten {
                    let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, sym);
                    if mm.has_open_pos(dust) && (now - mm.last_flatten_ms >= 2_500 || self.sim_mode) {
                        let close_side = if mm.pos.qty > 0.0 {
                            Side::Sell
                        } else {
                            Side::Buy
                        };
                        mm.last_flatten_ms = now;
                        to_flatten.push((sym.clone(), close_side, mm.pos.qty.abs()));
                    }
                }
            }
        }

        // 1. Cancel tracked orders and clear local tracking ONLY upon confirmation!
        for (sym, is_bid, ord) in cancels {
            let confirmed = self.cancel_tracked_order(&ord).await;
            if confirmed {
                if let Some(tr) = self.tasks.get_mut(task_id) {
                    if let Some(mm) = tr.mm_syms.get_mut(&sym) {
                        let slot = if is_bid { &mut mm.bid_order } else { &mut mm.ask_order };
                        if slot.as_ref().map(|o| o.order_id == ord.order_id).unwrap_or(false) {
                            *slot = None;
                        }
                    }
                }
            }
        }

        // 2. Reconcile against exchange open orders for this task so zero stray opening quotes survive!
        let mut exchange_orders_clear = true;
        if !self.risk.dry_run {
            if let Some(v_arc) = self.venues.get(&cfg.primary_venue).cloned() {
                match v_arc.fetch_open_orders(None).await {
                    Ok(open_orders) => {
                        let mut lingering = Vec::new();
                        for o in open_orders {
                            let owned_by_task = self
                                .owned_orders_by_id
                                .get(&(cfg.primary_venue, o.order_id.clone()))
                                .map(|ow| ow.task_id == task_id)
                                .unwrap_or(false)
                                || o.client_order_id
                                    .as_deref()
                                    .and_then(|c| self.owned_orders_by_cloid.get(&(cfg.primary_venue, c.to_string())))
                                    .map(|ow| ow.task_id == task_id)
                                    .unwrap_or(false);
                            if owned_by_task {
                                lingering.push(o);
                            }
                        }
                        if !lingering.is_empty() {
                            exchange_orders_clear = false;
                            for o in lingering {
                                if v_arc
                                    .cancel_order(&o.symbol, &o.order_id, o.client_order_id.as_deref())
                                    .await
                                    .is_ok()
                                {
                                    let _ = self.store.delete_tracked_order(cfg.primary_venue, &o.order_id);
                                }
                            }
                            // Re-verify once after sweep
                            if let Ok(after) = v_arc.fetch_open_orders(None).await {
                                let still_open = after.iter().any(|o| {
                                    self.owned_orders_by_id
                                        .get(&(cfg.primary_venue, o.order_id.clone()))
                                        .map(|ow| ow.task_id == task_id)
                                        .unwrap_or(false)
                                        || o.client_order_id
                                            .as_deref()
                                            .and_then(|c| {
                                                self.owned_orders_by_cloid
                                                    .get(&(cfg.primary_venue, c.to_string()))
                                            })
                                            .map(|ow| ow.task_id == task_id)
                                            .unwrap_or(false)
                                });
                                if !still_open {
                                    exchange_orders_clear = true;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "[vol-mm] [{}] open_orders reconcile during stop failed: {}",
                            task_id, e
                        );
                        exchange_orders_clear = false;
                    }
                }
            }
        }

        // 2b. When flattening, verify ACTUAL exchange position (minus foreign & other-task positions)
        //     before allowing Stopping -> Stopped so queued or delayed fills never slip through!
        let mut exchange_pos_clear = true;
        if should_flatten && !self.risk.dry_run {
            if let Some(v_arc) = self.venues.get(&cfg.primary_venue).cloned() {
                match v_arc.fetch_account_snapshot().await {
                    Ok(snap) => {
                        let mut check_syms: std::collections::HashSet<String> =
                            cfg.canonical_symbols().into_iter().collect();
                        if let Some(tr) = self.tasks.get(task_id) {
                            for s in tr.mm_syms.keys() {
                                check_syms.insert(canonical_symbol(s));
                            }
                        }
                        // Other vol tasks' tracked open positions on this venue
                        let mut other_vol_pos: std::collections::HashMap<String, f64> =
                            std::collections::HashMap::new();
                        for (other_id, otr) in &self.tasks {
                            if other_id == task_id {
                                continue;
                            }
                            if let Some(ref ac) = otr.active_cycle {
                                if ac.cycle.primary_venue == cfg.primary_venue {
                                    *other_vol_pos
                                        .entry(canonical_symbol(&ac.cycle.symbol))
                                        .or_insert(0.0) += ac.cycle.primary_open_qty();
                                }
                                if ac.cycle.hedge_venue == cfg.primary_venue {
                                    *other_vol_pos
                                        .entry(canonical_symbol(&ac.cycle.symbol))
                                        .or_insert(0.0) += ac.cycle.hedge_open_qty();
                                }
                            }
                            if otr.stored.config.primary_venue == cfg.primary_venue {
                                for (s, m) in &otr.mm_syms {
                                    *other_vol_pos.entry(canonical_symbol(s)).or_insert(0.0) +=
                                        m.pos.qty;
                                }
                            }
                        }
                        for sym in check_syms {
                            let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, &sym);
                            let ex_qty = snap
                                .positions
                                .iter()
                                .find(|p| canonical_symbol(&p.symbol) == sym)
                                .map(|p| p.qty)
                                .unwrap_or(0.0);
                            let foreign_q = self.guard.foreign_pos_qty(cfg.primary_venue, &sym);
                            let other_q = other_vol_pos.get(&sym).copied().unwrap_or(0.0);
                            let owned_live_qty = ex_qty - other_q - foreign_q;
                            if owned_live_qty.abs() >= dust {
                                exchange_pos_clear = false;
                                // If local `mm.pos.qty` doesn't reflect this exchange fill yet:
                                // wait 1 tick for queued WS Fill events; if still unaccounted on
                                // a subsequent tick, send protective reduce-only IOC directly!
                                let already_queued_flat =
                                    to_flatten.iter().any(|(s, _, _)| canonical_symbol(s) == sym);
                                if !already_queued_flat {
                                    if let Some(tr) = self.tasks.get_mut(task_id) {
                                        let mm = tr.mm_syms.entry(sym.clone()).or_default();
                                        if mm.unaccounted_stop_seen
                                            && (now - mm.last_flatten_ms >= 2_500 || self.sim_mode)
                                        {
                                            let close_side = if owned_live_qty > 0.0 {
                                                Side::Sell
                                            } else {
                                                Side::Buy
                                            };
                                            mm.last_flatten_ms = now;
                                            to_flatten.push((
                                                sym.clone(),
                                                close_side,
                                                owned_live_qty.abs(),
                                            ));
                                        } else {
                                            mm.unaccounted_stop_seen = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "[vol-mm] [{}] account snapshot verify during stop failed: {}",
                            task_id, e
                        );
                        exchange_pos_clear = false;
                    }
                }
            }
        }

        // 3. Flatten inventory ONLY when stop_flatten / HaltedRisk is requested!
        for (sym, side, qty) in &to_flatten {
            let spec = self.specs.read().get(&(cfg.primary_venue, sym.clone())).cloned();
            let bbo = self.bbos.read().get(&(cfg.primary_venue, sym.clone())).copied();
            if let (Some(spec), Some(bbo)) = (spec, bbo) {
                let px = compute_ioc_price(&spec, &bbo, *side, cfg.ioc_slippage_bps * 1.5);
                self.place_mm_order(
                    task_id,
                    cfg,
                    sym,
                    *side,
                    px,
                    *qty,
                    OrderPolicy::Ioc,
                    true,
                )
                .await;
            }
        }

        // 4. Transition Stopping -> Stopped ONLY after ALL orders are confirmed cleared
        //    (and when should_flatten, BOTH local & exchange positions are confirmed flat)!
        let ready_to_stop = exchange_orders_clear
            && exchange_pos_clear
            && to_flatten.is_empty()
            && self
                .tasks
                .get(task_id)
                .map(|tr| {
                    tr.mm_syms.iter().all(|(sym, mm)| {
                        let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, sym);
                        let orders_gone = mm.bid_order.is_none() && mm.ask_order.is_none();
                        let pos_ok = !should_flatten || !mm.has_open_pos(dust);
                        orders_gone && pos_ok
                    })
                })
                .unwrap_or(true);

        if ready_to_stop {
            if let Some(tr) = self.tasks.get_mut(task_id) {
                if tr.stored.status == TaskStatus::Stopping {
                    tr.stored.status = TaskStatus::Stopped;
                    tr.stored.updated_ts_ms = now;
                    let _ = self.store.upsert_task(&tr.stored);
                }
            }
        }
    }

    /// Cancel ONLY non-reducing resting M5 orders when pausing a task (leaves passive exit orders to unwind).
    pub(crate) async fn pause_mm_task_orders(&mut self, task_id: &str) {
        let mut cancels: Vec<(String, bool, TrackedOrder)> = Vec::new();
        if let Some(tr) = self.tasks.get_mut(task_id) {
            for (sym, mm) in &mut tr.mm_syms {
                if let Some(ref o) = mm.bid_order {
                    if !o.reduce_only {
                        cancels.push((sym.clone(), true, o.clone()));
                    }
                }
                if let Some(ref o) = mm.ask_order {
                    if !o.reduce_only {
                        cancels.push((sym.clone(), false, o.clone()));
                    }
                }
            }
        }
        for (sym, is_bid, o) in cancels {
            if self.cancel_tracked_order(&o).await {
                if let Some(tr) = self.tasks.get_mut(task_id) {
                    if let Some(mm) = tr.mm_syms.get_mut(&sym) {
                        let slot = if is_bid { &mut mm.bid_order } else { &mut mm.ask_order };
                        if slot.as_ref().map(|cur| cur.order_id == o.order_id).unwrap_or(false) {
                            *slot = None;
                        }
                    }
                }
            }
        }
    }
}
