use crate::engine::{make_vol_cloid, OrderOwnership, TrackedOrder, VolEngine};
use chrono::{Timelike, Utc};
use tracing::{info, warn};
use vol_core::{
    compute_ioc_price, compute_mm_quote, now_ms, pacer_allows_new_cycle, CyclePhase, CycleRecord,
    FillEvent, MmPosition, MmQuoteTarget, MmSymbolSignal, OrderPolicy, Side, TaskStatus, VenueId,
    VolMode, VolTaskConfig,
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
    /// Closed / IOC orders retained until per-order fills are authoritatively confirmed.
    pub pending_confirm_orders: Vec<TrackedOrder>,
    pub active_cycle: Option<CycleRecord>,
    pub last_bid_req_ms: i64,
    pub last_ask_req_ms: i64,
    pub last_flatten_ms: i64,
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
                        urgent_cancels.push((tid.clone(), ord.clone()));
                    }
                }
            }
            if mm.signal.is_ask_toxic(now) {
                if let Some(ref ord) = mm.ask_order {
                    if !ord.reduce_only {
                        urgent_cancels.push((tid.clone(), ord.clone()));
                    }
                }
            }
        }
        for (tid, ord) in urgent_cancels {
            if self.cancel_tracked_order(&ord).await {
                self.clear_mm_order_slot_if_id(&tid, &ord.symbol, ord.side, &ord.order_id);
                self.reconcile_closed_mm_order(&tid, &ord).await;
                info!(
                    "[vol-mm] [{}] toxic hard-pull {} {:?}",
                    tid, ord.symbol, ord.side
                );
            }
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
                            || !mm.pending_confirm_orders.is_empty()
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

            // Reconcile any pending-confirmation orders on this symbol BEFORE deciding new quotes!
            let pending_for_sym: Vec<TrackedOrder> = self
                .tasks
                .get(task_id)
                .and_then(|tr| tr.mm_syms.get(&sym))
                .map(|mm| mm.pending_confirm_orders.clone())
                .unwrap_or_default();
            for ord in pending_for_sym {
                self.reconcile_closed_mm_order(task_id, &ord).await;
            }
            let has_pending_confirm = self
                .tasks
                .get(task_id)
                .and_then(|tr| tr.mm_syms.get(&sym))
                .map(|mm| !mm.pending_confirm_orders.is_empty())
                .unwrap_or(false);

            // Check SharedAccountGuard conflict, pending fill confirmation, and optional 0bp fee enforcement
            let conflict = self.candidate_conflict(task_id, venue, venue, &sym);
            let fee_blocked = cfg.require_zero_fee_hedge
                && (spec.maker_fee_bps > 0.05
                    || (matches!(venue, VenueId::Lighter | VenueId::LighterRh)
                        && spec.taker_fee_bps > 0.05));
            let sym_allow_open =
                allow_open && conflict.is_none() && !fee_blocked && !has_pending_confirm;
            if has_pending_confirm && block_reason.is_none() {
                block_reason = Some(format!("pending_fill_confirm({sym})"));
            }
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

            // 1. Emergency hard-stop flatten (deducting any already-in-flight / pending-confirm close qty!)
            if let Some((close_side, _qty, ioc_px)) = dec.emergency_flatten {
                if now - last_flat_ms >= 2_500 || self.sim_mode {
                    if let Some(ord) = cur_bid {
                        if self.cancel_tracked_order(&ord).await {
                            self.clear_mm_order_slot_if_id(task_id, &sym, Side::Buy, &ord.order_id);
                            self.reconcile_closed_mm_order(task_id, &ord).await;
                        }
                    }
                    if let Some(ord) = cur_ask {
                        if self.cancel_tracked_order(&ord).await {
                            self.clear_mm_order_slot_if_id(task_id, &sym, Side::Sell, &ord.order_id);
                            self.reconcile_closed_mm_order(task_id, &ord).await;
                        }
                    }
                    let rem_qty = self
                        .tasks
                        .get_mut(task_id)
                        .and_then(|tr| tr.mm_syms.get_mut(&sym))
                        .map(|mm| {
                            mm.last_flatten_ms = now;
                            mm.signal.record_hard_stop(now, 300);
                            let pending_close: f64 = mm
                                .pending_confirm_orders
                                .iter()
                                .filter(|o| o.side == close_side && (o.reduce_only || o.is_exit))
                                .map(|o| o.qty)
                                .sum();
                            let resting_close: f64 = match close_side {
                                Side::Buy => mm
                                    .bid_order
                                    .as_ref()
                                    .filter(|o| o.reduce_only || o.is_exit)
                                    .map(|o| o.qty)
                                    .unwrap_or(0.0),
                                Side::Sell => mm
                                    .ask_order
                                    .as_ref()
                                    .filter(|o| o.reduce_only || o.is_exit)
                                    .map(|o| o.qty)
                                    .unwrap_or(0.0),
                            };
                            (mm.pos.qty.abs() - pending_close - resting_close).max(0.0)
                        })
                        .unwrap_or(0.0);
                    let dust = Self::qty_step_for(&self.specs, venue, &sym);
                    if rem_qty >= dust {
                        warn!(
                            "[vol-mm] [{}] HARD STOP flatten {} {:?} qty={:.6} @ {:.5}",
                            task_id, sym, close_side, rem_qty, ioc_px
                        );
                        self.store.log_event(
                            "WARN",
                            Some(task_id),
                            &format!(
                                "M5 hard-stop IOC flatten {sym} {close_side:?} qty={rem_qty:.5}"
                            ),
                        );
                        self.place_mm_order(
                            task_id,
                            &cfg,
                            &sym,
                            close_side,
                            ioc_px,
                            rem_qty,
                            OrderPolicy::Ioc,
                            true,
                        )
                        .await;
                    }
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
                    if self.cancel_tracked_order(&ord).await {
                        self.clear_mm_order_slot_if_id(task_id, symbol, side, &ord.order_id);
                        self.reconcile_closed_mm_order(task_id, &ord).await;
                    }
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
                    if self.cancel_tracked_order(&ord).await {
                        self.clear_mm_order_slot_if_id(task_id, symbol, side, &ord.order_id);
                        let confirmed = self.reconcile_closed_mm_order(task_id, &ord).await;
                        if confirmed && self.sim_mode {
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
            }
            (None, None) => {}
        }
    }

    pub(crate) fn clear_mm_order_slot_if_id(
        &mut self,
        task_id: &str,
        symbol: &str,
        side: Side,
        order_id: &str,
    ) {
        if let Some(tr) = self.tasks.get_mut(task_id) {
            if let Some(mm) = tr.mm_syms.get_mut(symbol) {
                let slot = match side {
                    Side::Buy => &mut mm.bid_order,
                    Side::Sell => &mut mm.ask_order,
                };
                if slot.as_ref().map(|o| o.order_id == order_id).unwrap_or(false) {
                    *slot = None;
                }
            }
        }
    }

    pub(crate) fn persist_mm_tracked_order(
        &self,
        task_id: &str,
        ord: &TrackedOrder,
        pending_confirm: bool,
    ) {
        let _ = self.store.upsert_tracked_order(&StoredTrackedOrder {
            task_id: task_id.to_string(),
            cycle_id: format!("mm:{task_id}:{}", ord.symbol),
            venue: ord.venue,
            symbol: ord.symbol.clone(),
            order_id: ord.order_id.clone(),
            client_order_id: ord.client_order_id.clone(),
            side: ord.side,
            price: ord.price,
            qty: ord.qty,
            reduce_only: ord.reduce_only,
            is_hedge: ord.is_hedge,
            is_exit: ord.is_exit,
            placed_ts_ms: ord.placed_ts_ms,
            pending_confirm,
            recorded_filled_qty: ord.recorded_filled_qty,
        });
    }

    fn retain_mm_pending_confirm(&mut self, task_id: &str, ord: &TrackedOrder) {
        let owner = OrderOwnership {
            task_id: task_id.to_string(),
            cycle_id: format!("mm:{task_id}:{}", ord.symbol),
            symbol: ord.symbol.clone(),
            side: ord.side,
            is_hedge: ord.is_hedge,
            is_exit: ord.is_exit,
        };
        let cloid_slice: [&str; 1] = [ord.client_order_id.as_str()];
        let cloids: &[&str] = if ord.client_order_id.is_empty() {
            &[]
        } else {
            &cloid_slice
        };
        self.register_owned_order(ord.venue, Some(&ord.order_id), cloids, owner);
        let mut to_persist = ord.clone();
        if let Some(tr) = self.tasks.get_mut(task_id) {
            let mm = tr.mm_syms.entry(ord.symbol.clone()).or_default();
            if let Some(existing) = mm
                .pending_confirm_orders
                .iter()
                .find(|existing| existing.order_id == ord.order_id)
            {
                to_persist = existing.clone();
            } else {
                mm.pending_confirm_orders.push(ord.clone());
            }
        }
        self.persist_mm_tracked_order(task_id, &to_persist, true);
    }

    pub(crate) fn clear_mm_pending_confirm(
        &mut self,
        task_id: &str,
        symbol: &str,
        venue: VenueId,
        order_id: &str,
    ) {
        if let Some(tr) = self.tasks.get_mut(task_id) {
            if let Some(mm) = tr.mm_syms.get_mut(symbol) {
                mm.pending_confirm_orders
                    .retain(|existing| existing.order_id != order_id);
            }
        }
        self.pending_confirm_alerted
            .remove(&(venue, order_id.to_string()));
        let _ = self.store.delete_tracked_order(venue, order_id);
    }

    fn record_pending_confirm_alert(&mut self, task_id: &str, ord: &TrackedOrder, reason: &str) {
        self.set_task_note(
            task_id,
            format!("pending_fill_confirm({}:{})", ord.symbol, ord.order_id),
        );
        let key = (ord.venue, ord.order_id.clone());
        if self.pending_confirm_alerted.insert(key) {
            let msg = format!(
                "M5 order {} ({} {} {:?} qty={:.6}) awaiting fill confirmation: {} — use POST /api/tasks/{}/resolve-pending-order after verifying on exchange",
                ord.order_id, ord.venue, ord.symbol, ord.side, ord.qty, reason, task_id
            );
            warn!("[vol-mm] [{}] {}", task_id, msg);
            self.store.log_event("ERROR", Some(task_id), &msg);
            self.notify_telegram(
                "vol.pending_confirm",
                format!("⚠️ [M5 订单待人工核对] 任务 {task_id}\n{msg}"),
            );
        }
    }

    /// Authoritatively reconcile a closed/IOC M5 order via per-order fill lookup or terminal order summary.
    /// Replays any unconsumed fills idempotently and removes ownership ONLY once confirmed.
    /// Returns `true` if confirmed (0 or more fills reconciled), `false` if kept pending.
    pub(crate) async fn reconcile_closed_mm_order(
        &mut self,
        task_id: &str,
        ord: &TrackedOrder,
    ) -> bool {
        if self.risk.dry_run {
            self.clear_mm_pending_confirm(task_id, &ord.symbol, ord.venue, &ord.order_id);
            return true;
        }
        self.retain_mm_pending_confirm(task_id, ord);
        let Some(v) = self.venues.get(&ord.venue).cloned() else {
            self.record_pending_confirm_alert(task_id, ord, "venue_missing");
            return false;
        };
        let cloid_opt = (!ord.client_order_id.is_empty()).then_some(ord.client_order_id.as_str());
        match v.fetch_order_fills(&ord.symbol, &ord.order_id, cloid_opt).await {
            Ok(Some(fills)) => {
                for mut fill in fills {
                    if fill.venue != ord.venue
                        || fill.symbol != ord.symbol
                        || fill.side != ord.side
                        || (!fill.order_id.is_empty() && fill.order_id != ord.order_id)
                    {
                        self.record_pending_confirm_alert(task_id, ord, "order fill identity mismatch");
                        return false;
                    }
                    if fill.order_id.is_empty() {
                        fill.order_id = ord.order_id.clone();
                    }
                    if let Err(err) = self.handle_mm_fill_with_source(task_id, fill, false).await {
                        self.record_pending_confirm_alert(task_id, ord, &err.to_string());
                        return false;
                    }
                }
                self.clear_mm_pending_confirm(task_id, &ord.symbol, ord.venue, &ord.order_id);
                return true;
            }
            Ok(None) => {}
            Err(e) => {
                self.record_pending_confirm_alert(
                    task_id,
                    ord,
                    &format!("fetch_order_fills failed: {e}"),
                );
                return false;
            }
        }

        // Fallback: venues exposing `/order/{id}` cumulative terminal summary without individual fill IDs
        match v
            .fetch_order_terminal_summary(&ord.symbol, &ord.order_id, cloid_opt)
            .await
        {
            Ok(Some(summary)) => {
                if !summary.terminal {
                    return false;
                }
                let recorded_mem = self
                    .tasks
                    .get(task_id)
                    .and_then(|tr| tr.mm_syms.get(&ord.symbol))
                    .and_then(|mm| {
                        mm.pending_confirm_orders
                            .iter()
                            .find(|o| o.order_id == ord.order_id)
                            .map(|o| o.recorded_filled_qty)
                    })
                    .unwrap_or(ord.recorded_filled_qty);
                let recorded_store = match self.store.load_order_recorded_fill_qty(ord.venue, &ord.order_id) {
                    Ok(qty) => qty,
                    Err(err) => {
                        self.record_pending_confirm_alert(task_id, ord, &err.to_string());
                        return false;
                    }
                };
                let recorded = recorded_mem.max(recorded_store);
                let dust = Self::qty_step_for(&self.specs, ord.venue, &ord.symbol);
                let missing_qty = (summary.cum_filled_qty - recorded).max(0.0);
                if missing_qty >= dust {
                    let px = if summary.avg_px > 0.0 {
                        summary.avg_px
                    } else {
                        ord.price
                    };
                    let fee_frac = if summary.cum_filled_qty > 1e-12 {
                        (missing_qty / summary.cum_filled_qty).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    let fill = FillEvent {
                        venue: ord.venue,
                        symbol: ord.symbol.clone(),
                        trade_id: format!(
                            "term:{}:{}:{:.8}",
                            ord.venue, ord.order_id, summary.cum_filled_qty
                        ),
                        order_id: ord.order_id.clone(),
                        client_order_id: cloid_opt.map(|s| s.to_string()),
                        side: ord.side,
                        price: px,
                        qty: missing_qty,
                        fee_usd: summary.fee_usd * fee_frac,
                        is_maker: summary.is_maker,
                        ts_ms: summary.ts_ms,
                    };
                    if let Err(err) = self.handle_mm_fill_with_source(task_id, fill, true).await {
                        self.record_pending_confirm_alert(task_id, ord, &err.to_string());
                        return false;
                    }
                }
                self.clear_mm_pending_confirm(task_id, &ord.symbol, ord.venue, &ord.order_id);
                true
            }
            Ok(None) => {
                self.record_pending_confirm_alert(
                    task_id,
                    ord,
                    &format!("venue {} does not support per-order fill/terminal lookup", ord.venue),
                );
                false
            }
            Err(e) => {
                self.record_pending_confirm_alert(
                    task_id,
                    ord,
                    &format!("fetch_order_terminal_summary failed: {e}"),
                );
                false
            }
        }
    }

    /// Reconcile all tracked & pending-confirm M5 orders against live exchange open orders and
    /// authoritative per-order fills. Called BEFORE `collect_vol_ownership()` / `guard.update_venue_snapshot()`
    /// so unconsumed fills from before a crash/restart are attributed to M5 instead of foreign occupancy!
    pub(crate) async fn reconcile_mm_tracked_orders(&mut self) {
        if self.risk.dry_run {
            return;
        }
        let mut by_venue: std::collections::HashMap<
            VenueId,
            (
                Vec<(String, TrackedOrder)>,
                Vec<(String, TrackedOrder)>,
                std::collections::HashSet<String>,
            ),
        > = std::collections::HashMap::new();

        for (tid, tr) in &self.tasks {
            if tr.stored.config.mode != VolMode::SingleVenueMm {
                continue;
            }
            let pv = tr.stored.config.primary_venue;
            for (sym, mm) in &tr.mm_syms {
                if let Some(ref o) = mm.bid_order {
                    let entry = by_venue.entry(pv).or_default();
                    entry.0.push((tid.clone(), o.clone()));
                    entry.2.insert(sym.clone());
                }
                if let Some(ref o) = mm.ask_order {
                    let entry = by_venue.entry(pv).or_default();
                    entry.0.push((tid.clone(), o.clone()));
                    entry.2.insert(sym.clone());
                }
                for o in &mm.pending_confirm_orders {
                    let entry = by_venue.entry(pv).or_default();
                    entry.1.push((tid.clone(), o.clone()));
                    entry.2.insert(sym.clone());
                }
            }
        }

        for (vid, (resting, pending, syms)) in by_venue {
            let Some(v) = self.venues.get(&vid).cloned() else {
                continue;
            };
            if !v.has_credentials() {
                continue;
            }
            if !resting.is_empty() {
                let open_res = if matches!(vid, VenueId::Lighter | VenueId::LighterRh) {
                    let mut acc = Vec::new();
                    let mut ok = true;
                    for sym in &syms {
                        match v.fetch_open_orders(Some(sym)).await {
                            Ok(mut os) => acc.append(&mut os),
                            Err(e) => {
                                warn!(
                                    "[vol-mm] reconcile open_orders failed for {} {}: {}",
                                    vid, sym, e
                                );
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        Ok(acc)
                    } else {
                        Err(anyhow::anyhow!("lighter open_orders partial read failure"))
                    }
                } else {
                    v.fetch_open_orders(None).await
                };
                match open_res {
                    Ok(open_orders) => {
                        for (tid, ord) in resting {
                            let still_open = open_orders.iter().any(|o| {
                                o.order_id == ord.order_id
                                    || (!ord.client_order_id.is_empty()
                                        && o.client_order_id.as_deref()
                                            == Some(ord.client_order_id.as_str()))
                            });
                            if !still_open {
                                self.clear_mm_order_slot_if_id(
                                    &tid,
                                    &ord.symbol,
                                    ord.side,
                                    &ord.order_id,
                                );
                                self.reconcile_closed_mm_order(&tid, &ord).await;
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "[vol-mm] reconcile open_orders failed for {}: {}",
                            vid, e
                        );
                    }
                }
            }
            for (tid, ord) in pending {
                self.reconcile_closed_mm_order(&tid, &ord).await;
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
            recorded_filled_qty: 0.0,
        };
        if policy != OrderPolicy::Ioc {
            self.persist_mm_tracked_order(task_id, &tracked, false);
            if let Some(tr) = self.tasks.get_mut(task_id) {
                let mm = tr.mm_syms.entry(symbol.to_string()).or_default();
                match side {
                    Side::Buy => mm.bid_order = Some(tracked),
                    Side::Sell => mm.ask_order = Some(tracked),
                }
            }
        } else {
            // Track accepted IOC orders as pending fill confirmation until their fills are
            // consumed via WS or reconciled via `fetch_order_fills` (survives restarts!).
            self.retain_mm_pending_confirm(task_id, &tracked);
        }
        self.replay_buffered_fills(cfg.primary_venue, &oid, &[cloid.as_str(), norm_cloid.as_str()])
            .await;
    }

    /// Apply only the quantity not already covered by a real or provisional fill.
    pub(crate) async fn handle_mm_fill_with_source(
        &mut self,
        task_id: &str,
        mut fill: FillEvent,
        is_synthetic: bool,
    ) -> anyhow::Result<()> {
        let now = now_ms();
        let (cfg, settled_opt) = {
            let Some(tr) = self.tasks.get_mut(task_id) else {
                anyhow::bail!("unknown M5 task {task_id}");
            };
            let cfg = tr.stored.config.clone();
            let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, &fill.symbol);

            // Atomic trade_id dedup + persistent per-order watermark reconciliation FIRST so
            // duplicate WS fills OR delayed real WS fills after summary/manual booking NEVER
            // double-apply inventory, cycles, or fees!
            let preview_cid = tr
                .mm_syms
                .get(&fill.symbol)
                .and_then(|m| m.active_cycle.as_ref())
                .map(|c| c.cycle_id.clone())
                .unwrap_or_else(|| format!("vmm_{}_{}", cfg.id, tr.stored.cycle_seq + 1));
            let booking = self.store.record_order_fill_with_watermark(
                task_id, &preview_cid, &fill, is_synthetic, dust,
            )?;
            if let Some(corrected) = booking.corrected_cycle {
                if let Some(active) = tr.mm_syms.get_mut(&fill.symbol)
                    .and_then(|mm| mm.active_cycle.as_mut())
                    .filter(|c| c.cycle_id == corrected.cycle_id)
                {
                    *active = corrected;
                }
                if booking.qty < dust {
                    self.refresh_task_stats();
                    let _ = self.store.compute_and_write_venue_ledger();
                    return Ok(());
                }
            }
            if booking.qty < dust {
                return Ok(());
            }
            fill.qty = booking.qty;
            fill.fee_usd = booking.fee_usd;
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
            let mut updated_resting: Option<TrackedOrder> = None;
            let clear_if_match = |slot: &mut Option<TrackedOrder>,
                                  out_oid: &mut Option<String>,
                                  out_upd: &mut Option<TrackedOrder>| {
                let matched = slot.as_ref().map(|o| {
                    o.order_id == fill.order_id
                        || fill
                            .client_order_id
                            .as_deref()
                            .map(|c| !c.is_empty() && c == o.client_order_id)
                            .unwrap_or(false)
                });
                if matched == Some(true) {
                    if let Some(ref mut o) = slot {
                        o.recorded_filled_qty += fill.qty;
                        if fill.qty + dust >= o.qty {
                            *out_oid = Some(o.order_id.clone());
                            *slot = None;
                        } else {
                            o.qty = (o.qty - fill.qty).max(0.0);
                            *out_upd = Some(o.clone());
                        }
                    }
                }
            };
            match fill.side {
                Side::Buy => clear_if_match(&mut mm.bid_order, &mut cleared_oid, &mut updated_resting),
                Side::Sell => clear_if_match(&mut mm.ask_order, &mut cleared_oid, &mut updated_resting),
            }
            if let Some(oid) = cleared_oid {
                self.pending_confirm_alerted.remove(&(fill.venue, oid.clone()));
                let _ = self.store.delete_tracked_order(fill.venue, &oid);
            }
            if let Some(ref upd) = updated_resting {
                let _ = self.store.upsert_tracked_order(&StoredTrackedOrder {
                    task_id: task_id.to_string(),
                    cycle_id: format!("mm:{task_id}:{}", upd.symbol),
                    venue: upd.venue,
                    symbol: upd.symbol.clone(),
                    order_id: upd.order_id.clone(),
                    client_order_id: upd.client_order_id.clone(),
                    side: upd.side,
                    price: upd.price,
                    qty: upd.qty,
                    reduce_only: upd.reduce_only,
                    is_hedge: upd.is_hedge,
                    is_exit: upd.is_exit,
                    placed_ts_ms: upd.placed_ts_ms,
                    pending_confirm: false,
                    recorded_filled_qty: upd.recorded_filled_qty,
                });
            }
            // Also clear/decrement any matching order in `pending_confirm_orders`
            let mut cleared_pending: Vec<String> = Vec::new();
            let mut updated_pending: Vec<TrackedOrder> = Vec::new();
            mm.pending_confirm_orders.retain_mut(|o| {
                let matched = o.order_id == fill.order_id
                    || fill
                        .client_order_id
                        .as_deref()
                        .map(|c| !c.is_empty() && c == o.client_order_id)
                        .unwrap_or(false);
                if matched {
                    o.recorded_filled_qty += fill.qty;
                    if fill.qty + dust >= o.qty {
                        cleared_pending.push(o.order_id.clone());
                        return false;
                    } else {
                        o.qty = (o.qty - fill.qty).max(0.0);
                        updated_pending.push(o.clone());
                    }
                }
                true
            });
            for oid in cleared_pending {
                self.pending_confirm_alerted.remove(&(fill.venue, oid.clone()));
                let _ = self.store.delete_tracked_order(fill.venue, &oid);
            }
            for upd in updated_pending {
                let _ = self.store.upsert_tracked_order(&StoredTrackedOrder {
                    task_id: task_id.to_string(),
                    cycle_id: format!("mm:{task_id}:{}", upd.symbol),
                    venue: upd.venue,
                    symbol: upd.symbol.clone(),
                    order_id: upd.order_id.clone(),
                    client_order_id: upd.client_order_id.clone(),
                    side: upd.side,
                    price: upd.price,
                    qty: upd.qty,
                    reduce_only: upd.reduce_only,
                    is_hedge: upd.is_hedge,
                    is_exit: upd.is_exit,
                    placed_ts_ms: upd.placed_ts_ms,
                    pending_confirm: true,
                    recorded_filled_qty: upd.recorded_filled_qty,
                });
            }

            // Determine whether this fill is opening/adding vs reducing
            let prev_qty = mm.pos.qty;
            let is_opening = prev_qty.abs() < dust || prev_qty.signum() == fill.side.sign();
            if is_opening {
                mm.signal.record_fill_cooldown(fill.side, now, 2_000);
            }
            let (_closed, _rpnl) = mm.pos.apply_fill(fill.side, fill.price, fill.qty, fill.ts_ms);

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
        Ok(())
    }

    /// Reliably cancel all resting M5 orders, reconcile closed-order fills, and (when
    /// `stop_flatten || HaltedRisk`) IOC-flatten ONLY confirmed task-owned inventory before
    /// transitioning `Stopping -> Stopped`.
    /// Never flattens unattributed shared-account positions (`#04c`), and never transitions
    /// `Stopping -> Stopped` while any owned order is still open or pending fill confirmation (`#04d`).
    pub(crate) async fn tick_mm_flatten_all(&mut self, task_id: &str, cfg: &VolTaskConfig, now: i64) {
        let mut pending_to_check: Vec<TrackedOrder> = Vec::new();
        let mut cancels: Vec<(String, bool, TrackedOrder)> = Vec::new();
        let should_flatten = self
            .tasks
            .get(task_id)
            .map(|tr| tr.stored.status == TaskStatus::HaltedRisk || tr.stop_flatten)
            .unwrap_or(true);

        if let Some(tr) = self.tasks.get(task_id) {
            for (sym, mm) in &tr.mm_syms {
                for o in &mm.pending_confirm_orders {
                    pending_to_check.push(o.clone());
                }
                // Clone (do NOT `.take()`) so failed/timed-out cancels stay tracked for retry & fill matching!
                if let Some(ref o) = mm.bid_order {
                    cancels.push((sym.clone(), true, o.clone()));
                }
                if let Some(ref o) = mm.ask_order {
                    cancels.push((sym.clone(), false, o.clone()));
                }
            }
        }

        // 0. Reconcile any previously closed/IOC orders awaiting per-order fill confirmation.
        for ord in pending_to_check {
            self.reconcile_closed_mm_order(task_id, &ord).await;
        }

        // 1. Cancel tracked resting orders and reconcile their authoritative fills BEFORE clearing!
        for (sym, is_bid, ord) in cancels {
            let confirmed = self.cancel_tracked_order(&ord).await;
            if confirmed {
                let side = if is_bid { Side::Buy } else { Side::Sell };
                self.clear_mm_order_slot_if_id(task_id, &sym, side, &ord.order_id);
                self.reconcile_closed_mm_order(task_id, &ord).await;
            }
        }

        // 2. Reconcile against exchange open orders for this task so zero stray owned quotes survive!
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
                                    .and_then(|c| {
                                        self.owned_orders_by_cloid
                                            .get(&(cfg.primary_venue, c.to_string()))
                                    })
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
                                    .cancel_order(
                                        &o.symbol,
                                        &o.order_id,
                                        o.client_order_id.as_deref(),
                                    )
                                    .await
                                    .is_ok()
                                {
                                    let tracked = TrackedOrder {
                                        venue: cfg.primary_venue,
                                        symbol: o.symbol.clone(),
                                        order_id: o.order_id.clone(),
                                        client_order_id: o
                                            .client_order_id
                                            .clone()
                                            .unwrap_or_default(),
                                        side: o.side,
                                        price: o.price,
                                        qty: o.qty,
                                        reduce_only: o.reduce_only,
                                        is_hedge: false,
                                        is_exit: o.reduce_only,
                                        is_chase_maker: false,
                                        placed_ts_ms: o.ts_ms,
                                        recorded_filled_qty: 0.0,
                                    };
                                    self.reconcile_closed_mm_order(task_id, &tracked).await;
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

        // 3. Collect ONLY confirmed task-owned positions (`mm.pos.qty` from reconciled fills /
        //    open CycleRecords) to flatten when `stop_flatten / HaltedRisk` is requested,
        //    STRICTLY subtracting any unconfirmed/in-flight exit quantity on the same symbol &
        //    close side so delayed fill confirmation NEVER triggers duplicate flatten orders (#04e)!
        //    Never infer ownership by subtracting cached `foreign_pos_qty` from live net position!
        let mut to_flatten: Vec<(String, Side, f64)> = Vec::new();
        if should_flatten {
            if let Some(tr) = self.tasks.get_mut(task_id) {
                for (sym, mm) in &mut tr.mm_syms {
                    let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, sym);
                    if mm.has_open_pos(dust) && (now - mm.last_flatten_ms >= 2_500 || self.sim_mode) {
                        let close_side = if mm.pos.qty > 0.0 {
                            Side::Sell
                        } else {
                            Side::Buy
                        };
                        let pending_close_qty: f64 = mm
                            .pending_confirm_orders
                            .iter()
                            .filter(|o| o.side == close_side && (o.reduce_only || o.is_exit))
                            .map(|o| o.qty)
                            .sum();
                        let resting_close_qty: f64 = match close_side {
                            Side::Buy => mm
                                .bid_order
                                .as_ref()
                                .filter(|o| o.reduce_only || o.is_exit)
                                .map(|o| o.qty)
                                .unwrap_or(0.0),
                            Side::Sell => mm
                                .ask_order
                                .as_ref()
                                .filter(|o| o.reduce_only || o.is_exit)
                                .map(|o| o.qty)
                                .unwrap_or(0.0),
                        };
                        let rem_qty =
                            (mm.pos.qty.abs() - pending_close_qty - resting_close_qty).max(0.0);
                        if rem_qty >= dust {
                            mm.last_flatten_ms = now;
                            to_flatten.push((sym.clone(), close_side, rem_qty));
                        }
                    }
                }
            }
        }

        // 4. Execute reduce-only IOC flatten for confirmed task-owned inventory.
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

        // 5. Transition Stopping -> Stopped ONLY after ALL resting orders are confirmed cleared,
        //    ALL closed/IOC orders have confirmed fills (`pending_confirm_orders` empty),
        //    and (when `should_flatten`) confirmed task-owned inventory is flat!
        let ready_to_stop = exchange_orders_clear
            && to_flatten.is_empty()
            && self
                .tasks
                .get(task_id)
                .map(|tr| {
                    tr.mm_syms.iter().all(|(sym, mm)| {
                        let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, sym);
                        let orders_gone = mm.bid_order.is_none()
                            && mm.ask_order.is_none()
                            && mm.pending_confirm_orders.is_empty();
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
                let side = if is_bid { Side::Buy } else { Side::Sell };
                self.clear_mm_order_slot_if_id(task_id, &sym, side, &o.order_id);
                self.reconcile_closed_mm_order(task_id, &o).await;
            }
        }
    }
}
