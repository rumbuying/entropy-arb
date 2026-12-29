use crate::config::{MmConfig, ShadowConfig, TrackConfig};
use crate::quoter::{compute_quote, SymbolSignalState, TrackKind};
use crate::sim::{MarkoutTracker, ShadowOrders};
use crate::state::SymbolLedger;
use anyhow::{Context, Result};
use arb_core::{BboSnapshot, InstrumentSpec, Side, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Compact single-line tape event for authentic offline same-tape A/B replay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "k")]
pub enum TapeEvent {
    #[serde(rename = "b")]
    Bbo {
        ts: i64,
        v: String,
        s: String,
        bid: f64,
        bsz: f64,
        ask: f64,
        asz: f64,
    },
    #[serde(rename = "t")]
    Trade {
        ts: i64,
        v: String,
        s: String,
        side: String,
        px: f64,
        qty: f64,
    },
}

pub struct TapeRecorder {
    path: PathBuf,
    max_bytes: u64,
    last_bbo: HashMap<(String, String), (f64, f64, i64)>,
    writes: u64,
}

impl TapeRecorder {
    pub fn new(path: impl AsRef<Path>, max_mb: u64) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            max_bytes: max_mb.max(4) * 1024 * 1024,
            last_bbo: HashMap::new(),
            writes: 0,
        }
    }

    pub fn record_bbo(&mut self, venue: VenueId, sym: &str, bbo: &BboSnapshot, ts_ms: i64) {
        let key = (venue.as_str().to_string(), sym.to_string());
        // Deduplicate unchanged BBO unless >= 2s elapsed (keeps tape crisp & small!)
        if let Some(&(lb, la, lts)) = self.last_bbo.get(&key) {
            if (lb - bbo.bid_px).abs() <= 1e-12
                && (la - bbo.ask_px).abs() <= 1e-12
                && ts_ms - lts < 2_000
            {
                return;
            }
        }
        self.last_bbo.insert(key, (bbo.bid_px, bbo.ask_px, ts_ms));
        self.append(&TapeEvent::Bbo {
            ts: ts_ms,
            v: venue.as_str().to_string(),
            s: sym.to_string(),
            bid: bbo.bid_px,
            bsz: bbo.bid_sz,
            ask: bbo.ask_px,
            asz: bbo.ask_sz,
        });
    }

    pub fn record_trade(&mut self, venue: VenueId, sym: &str, side: Side, px: f64, qty: f64, ts_ms: i64) {
        self.append(&TapeEvent::Trade {
            ts: ts_ms,
            v: venue.as_str().to_string(),
            s: sym.to_string(),
            side: if side == Side::Buy { "B".into() } else { "S".into() },
            px,
            qty,
        });
    }

    fn append(&mut self, ev: &TapeEvent) {
        self.writes += 1;
        if self.writes % 2000 == 0 {
            if let Ok(md) = fs::metadata(&self.path) {
                if md.len() >= self.max_bytes {
                    let prev = self.path.with_extension("jsonl.prev");
                    let _ = fs::rename(&self.path, &prev);
                }
            }
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            if let Ok(line) = serde_json::to_string(ev) {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct ReplaySummary {
    pub label: String,
    pub fills: u64,
    pub taker_fills: u64,
    pub queue_fills: u64,
    pub through_fills: u64,
    pub cancel_race_fills: u64,
    pub alo_rejections: u64,
    pub requests: u64,
    pub volume_usd: f64,
    pub completed_cycles: u64,
    pub win_cycles: u64,
    pub fast_15s_cycles: u64,
    pub closed_15s_notional_pct: f64,
    pub completed_net_pnl_usd: f64,
    pub ex_best_cycle_net_pnl_usd: f64,
    pub exec_total_net_pnl_usd: f64,
    pub open_m5_bps: f64,
    pub open_m15_bps: f64,
    pub open_m60_bps: f64,
    pub hold_p50_sec: f64,
    pub exit_target_vs_resting_bps: f64,
    pub io_fills: u64,
    pub io_exec_net_usd: f64,
    pub io_grid_fills: u64,
    pub io_grid_exec_net_usd: f64,
    pub alt_fills: u64,
    pub alt_exec_net_usd: f64,
    pub xyz_fills: u64,
    pub xyz_exec_net_usd: f64,
    pub arcus_fills: u64,
    pub arcus_exec_net_usd: f64,
    pub bulk_fills: u64,
    pub bulk_exec_net_usd: f64,
}

fn parse_venue(s: &str) -> Option<VenueId> {
    match s {
        "entropy-io" => Some(VenueId::EntropyIo),
        "hl-main" => Some(VenueId::HlMain),
        "hl-xyz" => Some(VenueId::HlXyz),
        "binance-f" => Some(VenueId::BinanceF),
        "arcus" => Some(VenueId::Arcus),
        "bulk" => Some(VenueId::Bulk),
        _ => None,
    }
}

fn synthetic_spec(venue: VenueId, sym: &str, sample_px: f64, decimals: Option<u32>) -> InstrumentSpec {
    let sz_dec = decimals.unwrap_or(if sample_px >= 100.0 {
        3
    } else if sample_px >= 1.0 {
        1
    } else {
        0
    });
    let min_base = 10f64.powi(-(sz_dec as i32));
    let (maker_fee, taker_fee) = match venue {
        VenueId::EntropyIo if sym.eq_ignore_ascii_case("PRL") => (3.00, 9.00),
        VenueId::EntropyIo | VenueId::HlXyz => (0.30, 0.90),
        VenueId::Bulk => (0.0, 3.50),
        VenueId::Arcus => (1.50, 4.50),
        _ => (1.50, 4.50),
    };
    InstrumentSpec {
        venue,
        symbol: sym.to_string(),
        venue_symbol: sym.to_string(),
        market_id: 0,
        price_decimals: 6u32.saturating_sub(sz_dec),
        size_decimals: sz_dec,
        tick_size: 0.0,
        step_size: min_base,
        min_base,
        min_notional: 10.0,
        maker_fee_bps: maker_fee,
        taker_fee_bps: taker_fee,
        max_leverage: 10.0,
        use_hl_sigfig: matches!(venue, VenueId::EntropyIo | VenueId::HlMain | VenueId::HlXyz),
        tick_tiers: Vec::new(),
    }
}

/// Deterministic offline replay of a tick+trade tape under a specific `(TrackConfig, ShadowConfig)`
/// variant so two exit-parameter sets can be compared apples-to-apples on the EXACT same tape!
pub fn replay_tape_variant(
    label: &str,
    events: &[TapeEvent],
    base_cfg: &MmConfig,
    override_io: Option<TrackConfig>,
    override_alt: Option<TrackConfig>,
    override_shadow: Option<ShadowConfig>,
) -> ReplaySummary {
    let mut cfg = base_cfg.clone();
    if let Some(t) = override_io {
        cfg.track_io = t;
    }
    if let Some(t) = override_alt {
        cfg.track_alt = t;
    }
    if let Some(s) = override_shadow {
        cfg.shadow = s;
    }

    let mut books: HashMap<(VenueId, String), BboSnapshot> = HashMap::new();
    let mut specs: HashMap<(VenueId, String), InstrumentSpec> = HashMap::new();
    let mut ledgers: HashMap<String, SymbolLedger> = HashMap::new();
    let mut signals: HashMap<String, SymbolSignalState> = HashMap::new();
    let mut orders: HashMap<String, ShadowOrders> = HashMap::new();
    let mut markouts = MarkoutTracker::default();

    let mut sym_meta: HashMap<String, (String, TrackKind, VenueId, Option<(VenueId, String)>)> =
        HashMap::new();
    let mut leader_map: HashMap<(VenueId, String), Vec<String>> = HashMap::new();

    if cfg.track_io.enabled {
        for s in &cfg.track_io.symbols {
            let su = s.to_uppercase();
            let lsym = cfg
                .track_io
                .leader_overrides
                .get(&su)
                .map(|x| x.to_uppercase())
                .unwrap_or_else(|| su.clone());
            let k = format!("{}:{}", VenueId::EntropyIo, su);
            sym_meta.insert(k.clone(), (su.clone(), TrackKind::IoMaker, VenueId::EntropyIo, Some((VenueId::HlXyz, lsym.clone()))));
            leader_map.entry((VenueId::HlXyz, lsym)).or_default().push(k.clone());
            ledgers.insert(k.clone(), SymbolLedger::new(su, TrackKind::IoMaker, "entropy-io", "hl-xyz", 0.30));
            signals.insert(k.clone(), SymbolSignalState::default());
            orders.insert(k, ShadowOrders::default());
        }
    }
    if cfg.track_io_grid.enabled {
        for s in &cfg.track_io_grid.symbols {
            let su = s.to_uppercase();
            let k = format!("{}:{}", VenueId::EntropyIo, su);
            let mfee = if su == "PRL" { 3.00 } else { 0.30 };
            sym_meta.insert(k.clone(), (su.clone(), TrackKind::IoGrid, VenueId::EntropyIo, None));
            ledgers.insert(k.clone(), SymbolLedger::new(su, TrackKind::IoGrid, "entropy-io", "self-ema", mfee));
            signals.insert(k.clone(), SymbolSignalState::default());
            orders.insert(k, ShadowOrders::default());
        }
    }
    if cfg.track_alt.enabled {
        for s in &cfg.track_alt.symbols {
            let su = s.to_uppercase();
            let k = format!("{}:{}", VenueId::HlMain, su);
            sym_meta.insert(k.clone(), (su.clone(), TrackKind::AltSpike, VenueId::HlMain, Some((VenueId::BinanceF, su.clone()))));
            leader_map.entry((VenueId::BinanceF, su.clone())).or_default().push(k.clone());
            ledgers.insert(k.clone(), SymbolLedger::new(su, TrackKind::AltSpike, "hl-main", "binance-f", 1.50));
            signals.insert(k.clone(), SymbolSignalState::default());
            orders.insert(k, ShadowOrders::default());
        }
    }
    if cfg.track_xyz.enabled {
        for s in &cfg.track_xyz.symbols {
            let su = s.to_uppercase();
            let k = format!("{}:{}", VenueId::HlXyz, su);
            sym_meta.insert(k.clone(), (su.clone(), TrackKind::XyzSpike, VenueId::HlXyz, None));
            ledgers.insert(k.clone(), SymbolLedger::new(su, TrackKind::XyzSpike, "hl-xyz", "self-ema", 0.30));
            signals.insert(k.clone(), SymbolSignalState::default());
            orders.insert(k, ShadowOrders::default());
        }
    }
    if cfg.track_arcus.enabled {
        for s in &cfg.track_arcus.symbols {
            let su = s.to_uppercase();
            let lsym = cfg.track_arcus.leader_overrides.get(&su).map(|x| x.to_uppercase()).unwrap_or_else(|| su.clone());
            let k = format!("{}:{}", VenueId::Arcus, su);
            sym_meta.insert(k.clone(), (su.clone(), TrackKind::ArcusSpike, VenueId::Arcus, Some((VenueId::BinanceF, lsym.clone()))));
            leader_map.entry((VenueId::BinanceF, lsym)).or_default().push(k.clone());
            ledgers.insert(k.clone(), SymbolLedger::new(su, TrackKind::ArcusSpike, "arcus", "binance-f", 1.50));
            signals.insert(k.clone(), SymbolSignalState::default());
            orders.insert(k, ShadowOrders::default());
        }
    }
    if cfg.track_bulk.enabled {
        for s in &cfg.track_bulk.symbols {
            let su = s.to_uppercase();
            let lsym = cfg.track_bulk.leader_overrides.get(&su).map(|x| x.to_uppercase()).unwrap_or_else(|| su.clone());
            let k = format!("{}:{}", VenueId::Bulk, su);
            sym_meta.insert(k.clone(), (su.clone(), TrackKind::BulkMaker, VenueId::Bulk, Some((VenueId::BinanceF, lsym.clone()))));
            leader_map.entry((VenueId::BinanceF, lsym)).or_default().push(k.clone());
            ledgers.insert(k.clone(), SymbolLedger::new(su, TrackKind::BulkMaker, "bulk", "binance-f", 0.0));
            signals.insert(k.clone(), SymbolSignalState::default());
            orders.insert(k, ShadowOrders::default());
        }
    }

    let mut exit_gap_sum_bps = 0.0f64;
    let mut exit_gap_cnt = 0u64;

    let eval_one = |k: &str,
                    now: i64,
                    cfg: &MmConfig,
                    books: &HashMap<(VenueId, String), BboSnapshot>,
                    specs: &HashMap<(VenueId, String), InstrumentSpec>,
                    sym_meta: &HashMap<String, (String, TrackKind, VenueId, Option<(VenueId, String)>)>,
                    ledgers: &mut HashMap<String, SymbolLedger>,
                    signals: &mut HashMap<String, SymbolSignalState>,
                    orders: &mut HashMap<String, ShadowOrders>,
                    exit_gap_sum_bps: &mut f64,
                    exit_gap_cnt: &mut u64| {
        let Some((sym, tk, mv, leader)) = sym_meta.get(k) else {
            return;
        };
        let Some(mb) = books.get(&(*mv, sym.clone())) else {
            return;
        };
        let lb = leader.as_ref().and_then(|(lv, ls)| books.get(&(*lv, ls.clone())));
        if leader.is_some() && lb.is_none() {
            return;
        }
        let Some(spec) = specs.get(&(*mv, sym.clone())) else {
            return;
        };
        let tcfg = match tk {
            TrackKind::IoMaker => &cfg.track_io,
            TrackKind::IoGrid => &cfg.track_io_grid,
            TrackKind::AltSpike => &cfg.track_alt,
            TrackKind::XyzSpike => &cfg.track_xyz,
            TrackKind::ArcusSpike => &cfg.track_arcus,
            TrackKind::BulkMaker => &cfg.track_bulk,
        };
        if let Some(so) = orders.get_mut(k) {
            let rejs = so.poll_lifecycle(mb, now, cfg.shadow.order_latency_ms, cfg.shadow.simulate_alo_reject);
            if rejs > 0 {
                if let Some(l) = ledgers.get_mut(k) {
                    l.alo_rejections += rejs;
                }
            }
        }
        let stale_us = cfg.risk.max_book_stale_ms * 1000;
        if now * 1000 - mb.last_update_us > stale_us
            || lb.is_some_and(|b| now * 1000 - b.last_update_us > stale_us)
        {
            if let Some(so) = orders.get_mut(k) {
                let bid = so.request_cancel(Side::Buy, now, cfg.shadow.cancel_latency_ms);
                let ask = so.request_cancel(Side::Sell, now, cfg.shadow.cancel_latency_ms);
                if bid || ask {
                    so.last_action_ms = now;
                    if let Some(l) = ledgers.get_mut(k) { l.sim_requests += 1; }
                }
            }
            return;
        }
        let total_gross: f64 = ledgers.values().map(|l| (l.qty * l.last_maker_mid).abs()).sum();
        let pos = ledgers.get(k).map(|l| l.pos_view()).unwrap_or_default();
        let sig = signals.get(k).cloned().unwrap_or_default();
        let dec = compute_quote(now, mb, lb, spec, &sig, pos, total_gross, false, false, tcfg, &cfg.risk);
        if let Some(l) = ledgers.get_mut(k) {
            l.last_maker_bid = mb.bid_px;
            l.last_maker_ask = mb.ask_px;
            l.last_maker_mid = mb.mid;
        }
        // Use fast exit cadence ONLY when actually quoting an active reducing exit leg!
        // Sub-min_notional dust (< $5) is treated as flat by quoter and emits opening quotes;
        // using 350ms/0.6bp on dust caused massive request-quota burn (e.g. MON dust_wait 5+ req/$v).
        let is_active_exit = dec.bid.is_some_and(|b| b.reduce_only)
            || dec.ask.is_some_and(|a| a.reduce_only);
        let eff_min_ms = if is_active_exit {
            tcfg.exit_min_requote_ms.max(100)
        } else {
            tcfg.min_requote_ms
        };
        let eff_deadband = if is_active_exit {
            tcfg.exit_deadband_bps.max(0.1)
        } else {
            tcfg.requote_deadband_bps
        };
        let so = orders.entry(k.to_string()).or_default();
        if let Some((side, qty, _)) = dec.emergency_flatten {
            // The shadow engine crosses at the executable touch, pays the taker
            // fee and observes a cooldown. Omitting this inflated replay PnL.
            so.bid = None;
            so.ask = None;
            so.extra_bids.clear();
            so.extra_asks.clear();
            let px = if side == Side::Sell { mb.bid_px } else { mb.ask_px };
            if let Some(l) = ledgers.get_mut(k) {
                l.sim_requests += 1;
                l.apply_fill(side, px, qty, spec.taker_fee_bps, true, now);
            }
            if let Some(sig) = signals.get_mut(k) {
                sig.record_fill_cooldown(side, now, tcfg.post_fill_cooldown_ms);
                sig.disarm();
                if dec.status_note == "hard_stop_flatten" {
                    sig.record_hard_stop(now, cfg.risk.hard_stop_cooldown_sec);
                } else if dec.status_note == "max_hold_flatten" {
                    sig.record_fill_cooldown(Side::Buy, now, 5_000);
                    sig.record_fill_cooldown(Side::Sell, now, 5_000);
                }
            }
            return;
        }
        let (action, toxic) = so.sync_quotes(
            &dec, mb, spec, pos.qty, now, eff_min_ms, eff_deadband, &cfg.shadow,
        );
        if action {
            if let Some(l) = ledgers.get_mut(k) {
                l.sim_requests += 1;
                if toxic { l.toxic_pulls += 1; }
            }
        }
        // Track divergence between ideal exit target price and actual resting exit quote
        if is_active_exit {
            if pos.qty > 0.0 {
                if let (Some(t), Some(r)) = (dec.ask, &so.ask) {
                    *exit_gap_sum_bps += ((r.price - t.price).abs() / t.price.max(1e-9)) * 1e4;
                    *exit_gap_cnt += 1;
                }
            } else if let (Some(t), Some(r)) = (dec.bid, &so.bid) {
                *exit_gap_sum_bps += ((r.price - t.price).abs() / t.price.max(1e-9)) * 1e4;
                *exit_gap_cnt += 1;
            }
        }
    };

    for ev in events {
        match ev {
            TapeEvent::Bbo { ts, v, s, bid, bsz, ask, asz } => {
                let Some(venue) = parse_venue(v) else { continue };
                let mid = 0.5 * (*bid + *ask);
                if mid <= 0.0 { continue; }
                let bbo = BboSnapshot {
                    bid_px: *bid,
                    bid_sz: *bsz,
                    ask_px: *ask,
                    ask_sz: *asz,
                    mid,
                    microprice: if bsz + asz > 0.0 { (bid * asz + ask * bsz) / (bsz + asz) } else { mid },
                    spread_bps: ((ask - bid) / mid) * 1e4,
                    ofi: 0.0,
                    last_update_us: ts * 1000,
                };
                let su = s.to_uppercase();
                specs.entry((venue, su.clone())).or_insert_with(|| synthetic_spec(venue, &su, mid, cfg.shadow.replay_size_decimals.get(&su).copied()));
                books.insert((venue, su.clone()), bbo);

                if let Some(mapped) = leader_map.get(&(venue, su.clone())).cloned() {
                    for k in mapped {
                        if let Some((msym, tk, mv, _)) = sym_meta.get(&k).cloned() {
                            let tcfg = match tk {
                                TrackKind::IoMaker => &cfg.track_io,
                                TrackKind::IoGrid => &cfg.track_io_grid,
                                TrackKind::AltSpike => &cfg.track_alt,
                                TrackKind::XyzSpike => &cfg.track_xyz,
                                TrackKind::ArcusSpike => &cfg.track_arcus,
                                TrackKind::BulkMaker => &cfg.track_bulk,
                            };
                            if let Some(sig) = signals.get_mut(&k) {
                                let jump = sig.on_leader_tick(bbo.microprice, *ts, tcfg);
                                if let Some(mb) = books.get(&(mv, msym)) {
                                    sig.on_leader_lag_check(mb.mid, bbo.microprice, jump, *ts, tcfg);
                                }
                            }
                            eval_one(&k, *ts, &cfg, &books, &specs, &sym_meta, &mut ledgers, &mut signals, &mut orders, &mut exit_gap_sum_bps, &mut exit_gap_cnt);
                        }
                    }
                }
                let mk = format!("{}:{}", venue, su);
                if let Some((_, tk, mv, leader)) = sym_meta.get(&mk).cloned() {
                    let tcfg = match tk {
                        TrackKind::IoMaker => &cfg.track_io,
                        TrackKind::IoGrid => &cfg.track_io_grid,
                        TrackKind::AltSpike => &cfg.track_alt,
                        TrackKind::XyzSpike => &cfg.track_xyz,
                        TrackKind::ArcusSpike => &cfg.track_arcus,
                        TrackKind::BulkMaker => &cfg.track_bulk,
                    };
                    match leader {
                        Some((lv, ls)) => {
                            if let Some(lb) = books.get(&(lv, ls)) {
                                if let Some(sig) = signals.get_mut(&mk) {
                                    let pre_fair = if sig.ratio_init { lb.microprice * sig.effective_ratio() } else { bbo.mid };
                                    sig.on_maker_tick(bbo.mid, pre_fair, *ts, true, tcfg);
                                    sig.update_ratio(bbo.mid, lb.microprice, *ts, tcfg);
                                }
                            }
                        }
                        None => {
                            if let Some(sig) = signals.get_mut(&mk) {
                                let pre_fair = sig.self_fair_px();
                                sig.on_maker_tick(bbo.mid, pre_fair, *ts, false, tcfg);
                                sig.on_self_mid_tick(bbo.mid, *ts, tcfg);
                            }
                        }
                    }
                    let _ = mv;
                    eval_one(&mk, *ts, &cfg, &books, &specs, &sym_meta, &mut ledgers, &mut signals, &mut orders, &mut exit_gap_sum_bps, &mut exit_gap_cnt);
                }
                for (k, h, bps, is_open) in markouts.poll(*ts, |k| ledgers.get(k).map(|l| l.last_maker_mid)) {
                    if let Some(l) = ledgers.get_mut(&k) {
                        l.markout.record(h, bps, is_open);
                        if h == 15 {
                            if let Some(sig) = signals.get_mut(&k) { sig.record_markout_15s(bps); }
                        }
                    }
                }
            }
            TapeEvent::Trade { ts, v, s, side, px, qty } => {
                let Some(venue) = parse_venue(v) else { continue };
                let su = s.to_uppercase();
                let mk = format!("{}:{}", venue, su);
                let Some((_, tk, mv, _)) = sym_meta.get(&mk).cloned() else { continue };
                let Some(spec) = specs.get(&(mv, su)) else { continue };
                let agg_side = if side == "B" { Side::Buy } else { Side::Sell };
                let position = ledgers.get(&mk).map_or(0.0, |l| l.qty);
                let fills = orders
                    .get_mut(&mk)
                    .map(|so| so.match_print_all(agg_side, *px, *qty, *ts, *ts, spec, position, &cfg.shadow))
                    .unwrap_or_default();
                if !fills.is_empty() {
                    let tcfg = match tk {
                        TrackKind::IoMaker => &cfg.track_io,
                        TrackKind::IoGrid => &cfg.track_io_grid,
                        TrackKind::AltSpike => &cfg.track_alt,
                        TrackKind::XyzSpike => &cfg.track_xyz,
                        TrackKind::ArcusSpike => &cfg.track_arcus,
                        TrackKind::BulkMaker => &cfg.track_bulk,
                    };
                    for sf in fills {
                        if let Some(sig) = signals.get_mut(&mk) {
                            sig.record_fill_cooldown(sf.side, *ts, tcfg.post_fill_cooldown_ms);
                        }
                        if let Some(l) = ledgers.get_mut(&mk) {
                            let is_open = l.is_opening_fill(sf.side);
                            l.apply_fill(sf.side, sf.price, sf.qty, sf.fee_bps, sf.is_taker, *ts);
                            match sf.trigger {
                                "queue_fill" => l.queue_fills += 1,
                                "trade_through" => l.trade_through_fills += 1,
                                "cancel_race" => l.cancel_race_fills += 1,
                                _ => {}
                            }
                            markouts.push(mk.clone(), sf.side, sf.price, *ts, is_open);
                        }
                    }
                    eval_one(&mk, *ts, &cfg, &books, &specs, &sym_meta, &mut ledgers, &mut signals, &mut orders, &mut exit_gap_sum_bps, &mut exit_gap_cnt);
                }
            }
        }
    }

    let mut sum = ReplaySummary {
        label: label.to_string(),
        ..Default::default()
    };
    let mut best_cycle = 0.0f64;
    let mut opened_tot = 0.0f64;
    let mut closed15_tot = 0.0f64;
    let mut m5_s = 0.0; let mut m5_c = 0u64;
    let mut m15_s = 0.0; let mut m15_c = 0u64;
    let mut m60_s = 0.0; let mut m60_c = 0u64;
    let mut holds = Vec::new();
    for l in ledgers.values() {
        sum.fills += l.fill_count;
        sum.taker_fills += l.taker_fills;
        sum.queue_fills += l.queue_fills;
        sum.through_fills += l.trade_through_fills;
        sum.cancel_race_fills += l.cancel_race_fills;
        sum.alo_rejections += l.alo_rejections;
        sum.requests += l.sim_requests;
        sum.volume_usd += l.volume_usd;
        sum.completed_cycles += l.completed_cycles;
        sum.win_cycles += l.win_cycles;
        sum.fast_15s_cycles += l.fast_15s_cycles;
        sum.completed_net_pnl_usd += l.completed_cycles_net_pnl_usd;
        sum.exec_total_net_pnl_usd += l.exec_net_pnl_usd();
        match l.track {
            TrackKind::IoMaker => {
                sum.io_fills += l.fill_count;
                sum.io_exec_net_usd += l.exec_net_pnl_usd();
            }
            TrackKind::IoGrid => {
                sum.io_grid_fills += l.fill_count;
                sum.io_grid_exec_net_usd += l.exec_net_pnl_usd();
            }
            TrackKind::AltSpike => {
                sum.alt_fills += l.fill_count;
                sum.alt_exec_net_usd += l.exec_net_pnl_usd();
            }
            TrackKind::XyzSpike => {
                sum.xyz_fills += l.fill_count;
                sum.xyz_exec_net_usd += l.exec_net_pnl_usd();
            }
            TrackKind::ArcusSpike => {
                sum.arcus_fills += l.fill_count;
                sum.arcus_exec_net_usd += l.exec_net_pnl_usd();
            }
            TrackKind::BulkMaker => {
                sum.bulk_fills += l.fill_count;
                sum.bulk_exec_net_usd += l.exec_net_pnl_usd();
            }
        }
        best_cycle = best_cycle.max(l.max_single_cycle_profit_usd);
        opened_tot += l.cycle_opened_notional_total_usd;
        closed15_tot += l.cycle_closed_15s_notional_total_usd;
        m5_s += l.markout.open_sum_5s_bps; m5_c += l.markout.open_cnt_5s;
        m15_s += l.markout.open_sum_15s_bps; m15_c += l.markout.open_cnt_15s;
        m60_s += l.markout.open_sum_60s_bps; m60_c += l.markout.open_cnt_60s;
        holds.extend(l.cycle_hold_secs.iter().copied());
    }
    sum.ex_best_cycle_net_pnl_usd = sum.completed_net_pnl_usd - best_cycle;
    sum.closed_15s_notional_pct = if opened_tot > 0.0 { (closed15_tot / opened_tot) * 100.0 } else { 0.0 };
    sum.open_m5_bps = if m5_c > 0 { m5_s / m5_c as f64 } else { 0.0 };
    sum.open_m15_bps = if m15_c > 0 { m15_s / m15_c as f64 } else { 0.0 };
    sum.open_m60_bps = if m60_c > 0 { m60_s / m60_c as f64 } else { 0.0 };
    if !holds.is_empty() {
        holds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        sum.hold_p50_sec = holds[holds.len() / 2];
    }
    sum.exit_target_vs_resting_bps = if exit_gap_cnt > 0 {
        exit_gap_sum_bps / exit_gap_cnt as f64
    } else {
        0.0
    };
    sum
}

pub fn run_ab_replay_cli(cfg: &MmConfig, tape_path: &Path) -> Result<()> {
    let f = fs::File::open(tape_path)
        .with_context(|| format!("failed to open tape {}", tape_path.display()))?;
    let mut events = Vec::new();
    for line in BufReader::new(f).lines() {
        let s = line?;
        if s.trim().is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<TapeEvent>(&s) {
            events.push(ev);
        }
    }
    println!(
        "=== hl-mm Offline Same-Tape A/B Replay | events={} | tape={} ===",
        events.len(),
        tape_path.display()
    );

    // Use identical execution assumptions in both arms. Only the quote profile changes.
    anyhow::ensure!(!events.is_empty(), "no usable events in tape");
    let tuned = cfg.for_shadow()?;
    let res = [
        replay_tape_variant("A: baseline", &events, cfg, None, None, None),
        replay_tape_variant("B: shadow", &events, &tuned, None, None, None),
    ];

    println!(
        "{:<30} {:>6} {:>10} {:>10} {:>8} {:>9} {:>9} {:>9} {:>7}",
        "Variant", "Fills", "Cycles(W)", "<=15s(%)", "P50(s)", "CycNet$", "ExBest$", "ExecNet$", "GapBp"
    );
    for r in res {
        println!(
            "{:<30} {:>6} {:>5}({:>3}) {:>4}({:>4.0}%) {:>8.1} {:>+9.4} {:>+9.4} {:>+9.4} {:>7.2}",
            r.label,
            r.fills,
            r.completed_cycles,
            r.win_cycles,
            r.fast_15s_cycles,
            r.closed_15s_notional_pct,
            r.hold_p50_sec,
            r.completed_net_pnl_usd,
            r.ex_best_cycle_net_pnl_usd,
            r.exec_total_net_pnl_usd,
            r.exit_target_vs_resting_bps,
        );
        println!(
            "    taker={} q={} thr={} race={} alo_rej={} | req={} req/$v={:.2} | openM5={:+.2} M15={:+.2} M60={:+.2} | io:{}(${:+.3}) grid:{}(${:+.3}) alt:{}(${:+.3}) xyz:{}(${:+.3}) arc:{}(${:+.3}) blk:{}(${:+.3})",
            r.taker_fills,
            r.queue_fills,
            r.through_fills,
            r.cancel_race_fills,
            r.alo_rejections,
            r.requests,
            if r.volume_usd > 1.0 { r.requests as f64 / r.volume_usd } else { 0.0 },
            r.open_m5_bps,
            r.open_m15_bps,
            r.open_m60_bps,
            r.io_fills,
            r.io_exec_net_usd,
            r.io_grid_fills,
            r.io_grid_exec_net_usd,
            r.alt_fills,
            r.alt_exec_net_usd,
            r.xyz_fills,
            r.xyz_exec_net_usd,
            r.arcus_fills,
            r.arcus_exec_net_usd,
            r.bulk_fills,
            r.bulk_exec_net_usd,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_same_tape_ab_replay_executes_and_differentiates_exit_configs() {
        let cfg = toml::from_str::<MmConfig>(include_str!("../../../config/mm.toml"))
            .expect("load mm.toml");
        // Deterministic realistic MON spike-and-revert tape (spike up +12bp -> revert back to 100.00 in 6s!)
        let mut events = Vec::new();
        // Warmup ratio at 100.00
        for i in 0..5 {
            let ts = 1_000 + i * 500;
            events.push(TapeEvent::Bbo { ts, v: "binance-f".into(), s: "MON".into(), bid: 99.99, bsz: 20.0, ask: 100.01, asz: 20.0 });
            events.push(TapeEvent::Bbo { ts: ts + 10, v: "hl-main".into(), s: "MON".into(), bid: 99.99, bsz: 5.0, ask: 100.01, asz: 5.0 });
        }
        // Retail sweep hits HL Main Ask @ 100.14 (+14bp above fair) -> fills our resting outer Ask!
        events.push(TapeEvent::Trade { ts: 4_000, v: "hl-main".into(), s: "MON".into(), side: "B".into(), px: 100.15, qty: 2.0 });
        // Spread widens slightly (100.00 / 100.04 = 4bp) during reversion at t=6s
        events.push(TapeEvent::Bbo { ts: 6_000, v: "hl-main".into(), s: "MON".into(), bid: 100.00, bsz: 2.0, ask: 100.04, asz: 2.0 });
        // Seller prints @ 100.01 (inside old BBO 100.00, catches our front-of-queue stepped exit Bid!)
        events.push(TapeEvent::Trade { ts: 7_500, v: "hl-main".into(), s: "MON".into(), side: "S".into(), px: 100.00, qty: 3.0 });
        events.push(TapeEvent::Bbo { ts: 25_000, v: "hl-main".into(), s: "MON".into(), bid: 99.99, bsz: 5.0, ask: 100.01, asz: 5.0 });

        let mut alt_v23 = cfg.track_alt.clone();
        alt_v23.symbols = vec!["MON".into()];
        alt_v23.spike_arm_bps = 0.0;
        alt_v23.soft_time_stop_sec = 0.0;
        alt_v23.max_hold_sec = 0.0;
        alt_v23.spike_entry_offset_bps = 7.0;
        alt_v23.exit_target_edge_bps = -0.50;
        alt_v23.exit_urgency_extra_bps = 1.0;
        alt_v23.step_inside_spread_bps = 0.60;
        let mut sh = cfg.shadow.clone();
        sh.trade_through_cap_mult = 1.0;
        sh.cancel_latency_ms = 18;
        sh.simulate_alo_reject = true;

        let res = replay_tape_variant("v2.3_mon_spike", &events, &cfg, None, Some(alt_v23.clone()), Some(sh));
        assert!(res.fills >= 2, "expected open+close fills on spike-revert tape, got {}", res.fills);
        assert_eq!(res.completed_cycles, 1);
        assert_eq!(res.win_cycles, 1);
        assert_eq!(res.fast_15s_cycles, 1);
        // MON has whole lots. The synthetic $100 market admits exactly one unit per $150 clip.
        assert!((res.completed_net_pnl_usd - 0.0399895).abs() < 1e-8);
        let mut falling = events[..11].to_vec();
        falling.push(TapeEvent::Bbo { ts: 5_000, v: "hl-main".into(), s: "MON".into(),
            bid: 101.3, bsz: 2.0, ask: 101.4, asz: 2.0 });
        let stopped = replay_tape_variant("stop", &falling, &cfg, None, Some(alt_v23), None);
        assert_eq!(stopped.taker_fills, 1);
        assert!(stopped.exec_total_net_pnl_usd < -1.0);
    }

    #[test]
    fn profile_does_not_mutate_live_tracks_or_allow_larger_orders() {
        let mut cfg: MmConfig = toml::from_str(include_str!("../../../config/mm.toml")).unwrap();
        let tuned = cfg.for_shadow().unwrap();
        assert_eq!(cfg.track_alt.clip_notional_usd, 150.0);
        assert_eq!(tuned.track_alt.clip_notional_usd, 75.0);
        assert_eq!(tuned.track_alt.max_sym_notional_usd, 225.0);
        assert_eq!(tuned.risk.max_daily_loss_usd, cfg.risk.max_daily_loss_usd);
        cfg.shadow.profile.as_mut().unwrap().alt_size_fraction = 1.01;
        assert!(cfg.for_shadow().is_err());
    }

    #[test]
    fn partial_exit_preserves_queue_without_flipping_or_filling_fractional_lots() {
        use crate::quoter::QuoteSideTarget;
        use crate::sim::ShadowOrder;
        let cfg: MmConfig = toml::from_str(include_str!("../../../config/mm.toml")).unwrap();
        let spec = synthetic_spec(VenueId::HlMain, "MON", 1.0, Some(0));
        let mut so = ShadowOrders::default();
        so.ask = Some(ShadowOrder {
            side: Side::Sell, price: 1.0, qty: 20.0, reduce_only: true, placed_ts_ms: 100,
            queue_ahead_qty: 2.5, alo_validated: true, cancel_effective_at_ms: None,
        });
        let f = so.match_print(Side::Buy, 1.0, 18.0, 200, 200, &spec, 20.0, &cfg.shadow).unwrap();
        assert_eq!(f.qty, 15.0);
        let bbo = BboSnapshot { bid_px: 0.999, bid_sz: 20.0, ask_px: 1.0, ask_sz: 15.0,
            microprice: 0.9995, mid: 0.9995, spread_bps: 10.0, ofi: 0.0, last_update_us: 1000000 };
        let mut dec = compute_quote(1000, &bbo, None, &spec, &SymbolSignalState::default(),
            crate::quoter::PositionView::default(), 0.0, false, false, &cfg.track_alt, &cfg.risk);
        dec.ask = None;
        dec.bid = Some(QuoteSideTarget { price: 0.95, qty: 15.0, reduce_only: false });
        so.sync_quotes(&dec, &bbo, &spec, 5.0, 1000, 350, 0.6, &cfg.shadow);
        let exit = so.ask.as_ref().unwrap();
        assert!(exit.cancel_effective_at_ms.is_none());
        assert_eq!(exit.placed_ts_ms, 100);
        assert_eq!(exit.qty, 5.0);
        let last = so.match_print(Side::Buy, 1.1, 10.0, 1200, 1200, &spec, 3.0, &cfg.shadow).unwrap();
        assert_eq!(last.qty, 3.0);
        assert!(so.ask.is_none());
    }

    #[test]
    fn sub_half_min_notional_dust_preserves_resting_exit_and_never_uses_fast_opening_cadence() {
        use crate::quoter::QuoteSideTarget;
        use crate::sim::ShadowOrder;
        let cfg: MmConfig = toml::from_str(include_str!("../../../config/mm.toml")).unwrap();
        let spec = synthetic_spec(VenueId::HlMain, "MON", 0.00885, Some(0));
        let bbo = BboSnapshot {
            bid_px: 0.008853, bid_sz: 20_000.0, ask_px: 0.008856, ask_sz: 20_000.0,
            microprice: 0.0088545, mid: 0.0088545, spread_bps: 3.39, ofi: 0.0, last_update_us: 1_000_000,
        };
        // Dust position: 536 MON (~$4.75 < $5.00 = min_notional * 0.5) -> quoter treats as flat & proposes opening Ask!
        let mut alt_open = cfg.track_alt.clone();
        alt_open.spike_arm_bps = 0.0;
        let pos = crate::quoter::PositionView { qty: 536.0, avg_entry_px: 0.008678, open_ts_ms: 100 };
        let dec = compute_quote(
            2_000, &bbo, None, &spec, &SymbolSignalState::default(),
            pos, 4.75, false, false, &alt_open, &cfg.risk,
        );
        // Verify neither leg is reduce_only -> engine MUST keep idle 4500ms/6.0bp cadence, NOT 350ms/0.6bp!
        assert!(!dec.bid.is_some_and(|b| b.reduce_only) && !dec.ask.is_some_and(|a| a.reduce_only));
        assert!(dec.ask.is_some() && !dec.ask.unwrap().reduce_only);

        // If a resting reduce_only exit remainder (536 MON) is still on book, sync_quotes MUST preserve it
        // instead of overwriting it with an opening Ask!
        let mut so = ShadowOrders::default();
        so.ask = Some(ShadowOrder {
            side: Side::Sell, price: 0.008662, qty: 536.0, reduce_only: true, placed_ts_ms: 100,
            queue_ahead_qty: 0.0, alo_validated: true, cancel_effective_at_ms: None,
        });
        so.sync_quotes(&dec, &bbo, &spec, pos.qty, 2_000, cfg.track_alt.min_requote_ms, cfg.track_alt.requote_deadband_bps, &cfg.shadow);
        let ask = so.ask.as_ref().expect("resting reduce_only dust remainder must survive");
        assert!(ask.reduce_only);
        assert_eq!(ask.qty, 536.0);
        assert_eq!(ask.placed_ts_ms, 100);
        let _ = QuoteSideTarget { price: 0.0, qty: 0.0, reduce_only: false };
    }
}

#[cfg(test)]
mod flow_tests {
    use super::*;
    use crate::quoter::{PositionView, QuoteSideTarget};

    #[test]
    fn thin_alt_market_pauses_entries_but_never_blocks_reductions() {
        let mut cfg: MmConfig = toml::from_str(include_str!("../../../config/mm.toml")).unwrap();
        cfg.shadow.profile.as_mut().unwrap().alt_flow_window_sec = 60;
        let mut tuned = cfg.for_shadow().unwrap();
        tuned.track_alt.spike_arm_bps = 0.0;
        assert_eq!(cfg.shadow.alt_flow, None);
        assert_eq!(tuned.shadow.alt_flow, Some((60_000, 75.0)));
        let spec = synthetic_spec(VenueId::HlMain, "MON", 1.0, Some(0));
        let bbo = BboSnapshot { bid_px: 0.999, bid_sz: 20.0, ask_px: 1.001, ask_sz: 15.0,
            microprice: 1.0, mid: 1.0, spread_bps: 20.0, ofi: 0.0, last_update_us: 1000000 };
        let mut dec = compute_quote(1000, &bbo, None, &spec, &SymbolSignalState::default(),
            PositionView::default(), 0.0, false, false, &tuned.track_alt, &tuned.risk);
        let mut so = ShadowOrders::default();
        assert!(dec.bid.is_some() && dec.ask.is_some());
        let sh = &tuned.shadow;
        so.match_print(Side::Buy, 1.0, 200.0, 1000, 1000, &spec, 0.0, sh);
        so.sync_quotes(&dec, &bbo, &spec, 0.0, 1000, 350, 0.6, sh);
        assert!(so.thin_market && so.bid.is_none() && so.ask.is_none());
        // The trade completing the two-sided threshold cannot fill a newly enabled bid.
        assert!(so.match_print(Side::Sell, 0.9, 100.0, 1100, 1100, &spec, 0.0, sh).is_none());
        so.sync_quotes(&dec, &bbo, &spec, 0.0, 1100, 350, 0.6, sh);
        assert!(!so.thin_market && so.bid.is_some() && so.ask.is_some());
        dec.ask = Some(QuoteSideTarget { price: 1.001, qty: 30.0, reduce_only: true });
        so.sync_quotes(&dec, &bbo, &spec, 30.0, 61_000, 350, 0.6, sh);
        assert!(so.thin_market);
        assert!(so.bid.as_ref().unwrap().cancel_effective_at_ms.is_some());
        assert!(so.ask.as_ref().unwrap().reduce_only);
        assert!(so.match_print(Side::Buy, 1.01, 50.0, 61_100, 61_100, &spec, 30.0, sh).is_some());
        so.reset_flow();
        so.sync_quotes(&dec, &bbo, &spec, 30.0, 61_101, 350, 0.6, sh);
        assert!(so.thin_market);
    }
}
