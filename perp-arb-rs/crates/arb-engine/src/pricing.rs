use arb_core::{
    AssetClass, BboSnapshot, InstrumentSpec, MakerStrategyConfig, UsEquitySession,
};
use chrono::Utc;
use std::collections::{HashMap, VecDeque};

/// Dual-horizon EWMA tracker for live fair basis (maker_mid / hedge_mid - 1) in bps,
/// plus rolling basis volatility & trend divergence.
#[derive(Debug, Clone)]
pub struct DualEwmaBasis {
    fast_hl_sec: f64,
    slow_hl_sec: f64,
    pub fast_bps: f64,
    pub slow_bps: f64,
    pub var_bps2: f64,
    last_ts_us: i64,
    pub samples: u64,
}

impl DualEwmaBasis {
    pub fn new(fast_hl_sec: f64, slow_hl_sec: f64) -> Self {
        Self {
            fast_hl_sec: fast_hl_sec.max(5.0),
            slow_hl_sec: slow_hl_sec.max(60.0),
            fast_bps: 0.0,
            slow_bps: 0.0,
            var_bps2: 0.0,
            last_ts_us: 0,
            samples: 0,
        }
    }

    pub fn update(&mut self, obs_basis_bps: f64, ts_us: i64) {
        if !obs_basis_bps.is_finite() || obs_basis_bps.abs() > 5000.0 {
            return;
        }
        if self.samples == 0 {
            self.fast_bps = obs_basis_bps;
            self.slow_bps = obs_basis_bps;
            self.var_bps2 = 0.0;
            self.last_ts_us = ts_us;
            self.samples = 1;
            return;
        }
        let dt_sec = ((ts_us - self.last_ts_us).max(0) as f64 / 1e6).min(300.0);
        self.last_ts_us = ts_us;
        let alpha_fast = 1.0 - 0.5f64.powf(dt_sec / self.fast_hl_sec);
        let alpha_slow = 1.0 - 0.5f64.powf(dt_sec / self.slow_hl_sec);

        let diff = obs_basis_bps - self.fast_bps;
        self.fast_bps += alpha_fast * diff;
        self.slow_bps += alpha_slow * (obs_basis_bps - self.slow_bps);
        // EWMA variance around fast fair basis
        let alpha_var = 1.0 - 0.5f64.powf(dt_sec / (self.fast_hl_sec * 2.0));
        self.var_bps2 = (1.0 - alpha_var) * self.var_bps2 + alpha_var * diff * diff;
        self.samples += 1;
    }

    pub fn stdev_bps(&self) -> f64 {
        if self.samples < 20 {
            return 0.0;
        }
        self.var_bps2.max(0.0).sqrt()
    }

    pub fn trend_divergence_bps(&self) -> f64 {
        if self.samples < 30 {
            return 0.0;
        }
        (self.fast_bps - self.slow_bps).abs()
    }
}

/// Tracks cross-sectional USDG vs USDC basis across all active symbols paired with Lighter-RH.
#[derive(Debug, Default)]
pub struct UsdgBasisTracker {
    latest_pair_basis: HashMap<String, f64>,
    pub implied_usdc_over_usdg_bps: f64,
}

impl UsdgBasisTracker {
    pub fn update_symbol(&mut self, symbol: &str, usdc_mid: f64, usdg_mid: f64) {
        if usdc_mid > 0.0 && usdg_mid > 0.0 {
            let bps = (usdc_mid / usdg_mid - 1.0) * 1e4;
            if bps.abs() < 500.0 {
                self.latest_pair_basis.insert(symbol.to_string(), bps);
                self.recompute();
            }
        }
    }

    fn recompute(&mut self) {
        if self.latest_pair_basis.is_empty() {
            return;
        }
        let mut vals: Vec<f64> = self.latest_pair_basis.values().copied().collect();
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = vals.len();
        self.implied_usdc_over_usdg_bps = if n % 2 == 1 {
            vals[n / 2]
        } else {
            0.5 * (vals[n / 2 - 1] + vals[n / 2])
        };
    }

    /// Returns cross-sectional USDC/USDG FX basis (bps) once at least 3 pairs are active, clamped to [-50, 50] bp.
    pub fn stable_usdg_fx_bps(&self) -> f64 {
        if self.latest_pair_basis.len() < 3 {
            return 0.0;
        }
        self.implied_usdc_over_usdg_bps.clamp(-50.0, 50.0)
    }
}

/// Asymmetric toxic-flow defense + signed short-horizon alpha signal from the primary Leader
/// (e.g. Binance Futures 5.6ms Tokyo WS, or HL Main fallback).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ToxicSignal {
    pub widen_bid_bps: f64,
    pub widen_ask_bps: f64,
    pub pull_bid: bool,
    pub pull_ask: bool,
    /// Signed short-horizon leader impulse (bps): >0 means leader jumped UP ahead of lagging venues
    pub alpha_bps: f64,
}

/// Lead-Lag toxic-flow & directional alpha detector driven by the primary price-discovery venue.
#[derive(Debug)]
pub struct LeaderToxicGuard {
    window: VecDeque<(i64, f64)>, // (ts_us, microprice)
    window_us: i64,
    ema_px: f64,
    last_ts_us: i64,
    alpha_halflife_ms: f64,
}

impl LeaderToxicGuard {
    pub fn new(window_ms: i64, alpha_halflife_ms: f64) -> Self {
        Self {
            window: VecDeque::with_capacity(64),
            window_us: window_ms * 1000,
            ema_px: 0.0,
            last_ts_us: 0,
            alpha_halflife_ms: alpha_halflife_ms.max(50.0),
        }
    }

    /// Push latest leader tick and return an asymmetric `ToxicSignal` with signed `alpha_bps`.
    /// - Fast EWMA impulse (`micro / ema - 1`) feeds reservation-price alpha and decays naturally as lagging venues catch up.
    /// - Moderate 250ms jump (`>= jump_bps`): widen the threatened side proportionally (at least `1.5 * |move|`).
    /// - Violent 250ms jump (`>= max(2 * jump_bps, 3.0)`): hard-pull (cancel immediately) the threatened side!
    pub fn update_and_eval(
        &mut self,
        bbo: &BboSnapshot,
        ts_us: i64,
        jump_bps: f64,
        widen_bps: f64,
    ) -> ToxicSignal {
        let mut sig = ToxicSignal::default();
        if bbo.microprice <= 0.0 || !bbo.microprice.is_finite() {
            return sig;
        }

        // 1. Update fast EWMA baseline for signed lead-lag alpha impulse
        if self.ema_px <= 0.0 {
            self.ema_px = bbo.microprice;
            self.last_ts_us = ts_us;
        } else {
            let dt_ms = ((ts_us - self.last_ts_us).max(0) as f64 / 1000.0).min(5000.0);
            let a = 1.0 - 0.5f64.powf(dt_ms / self.alpha_halflife_ms);
            self.ema_px += a * (bbo.microprice - self.ema_px);
            self.last_ts_us = ts_us;
            sig.alpha_bps = ((bbo.microprice / self.ema_px - 1.0) * 1e4).clamp(-15.0, 15.0);
        }

        // 2. Rolling 250ms window for asymmetric widen & violent-move hard-pull
        self.window.push_back((ts_us, bbo.microprice));
        while let Some(&(t0, _)) = self.window.front() {
            if ts_us - t0 > self.window_us {
                self.window.pop_front();
            } else {
                break;
            }
        }
        let Some(&(_, old_px)) = self.window.front() else {
            return sig;
        };
        if old_px <= 0.0 {
            return sig;
        }
        let move_bps = (bbo.microprice / old_px - 1.0) * 1e4;
        let hard_pull_bps = (jump_bps * 2.0).max(3.0);
        // Only apply L1 OFI boost when confirmed by an actual aligned directional micro-move
        // (avoids firing on normal static L1 queue asymmetry in 1,000Hz Binance bookTicker feeds!).
        let ofi_boost = if bbo.ofi.abs() > 0.7
            && move_bps.abs() >= 0.5 * jump_bps
            && bbo.ofi.signum() == move_bps.signum()
        {
            0.5 * widen_bps * bbo.ofi.signum()
        } else {
            0.0
        };

        if move_bps >= jump_bps {
            // Sharp rally on leader -> ASK is in danger of toxic sweep
            sig.widen_ask_bps =
                (widen_bps * (move_bps / jump_bps).min(3.0)).max(1.5 * move_bps);
            if move_bps >= hard_pull_bps {
                sig.pull_ask = true;
            }
        } else if move_bps <= -jump_bps {
            // Sharp selloff on leader -> BID is in danger of toxic sweep
            let mag = move_bps.abs();
            sig.widen_bid_bps = (widen_bps * (mag / jump_bps).min(3.0)).max(1.5 * mag);
            if mag >= hard_pull_bps {
                sig.pull_bid = true;
            }
        }
        if ofi_boost > 0.0 {
            sig.widen_ask_bps = sig.widen_ask_bps.max(ofi_boost);
        } else if ofi_boost < 0.0 {
            sig.widen_bid_bps = sig.widen_bid_bps.max(-ofi_boost);
        }
        sig
    }
}

#[derive(Debug, Clone)]
pub struct QuotePlan {
    pub bid_px: Option<f64>,
    pub ask_px: Option<f64>,
    pub bid_qty: f64,
    pub ask_qty: f64,
    pub bid_reduce_only: bool,
    pub ask_reduce_only: bool,
    pub fair_mid: f64,
    pub eff_edge_bps: f64,
    pub toxic_triggered: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_maker_quotes(
    cfg: &MakerStrategyConfig,
    asset_class: AssetClass,
    maker_spec: &InstrumentSpec,
    hedge_spec: &InstrumentSpec,
    maker_bbo: &BboSnapshot,
    hedge_bbo: &BboSnapshot,
    basis: &DualEwmaBasis,
    maker_venue_pos: f64,
    total_usdc_maker_pos: f64,
    max_pos_usd: f64,
    base_notional_usd: f64,
    edge_override_bps: Option<f64>,
    funding_diff_hourly_bps: f64, // (maker_hourly - hedge_hourly) * 1e4; >0 means longs on maker pay more
    toxic_widen: (f64, f64),
    leader_alpha_bps: f64, // signed leader impulse (bps); >0 shifts fair_mid UP
    markout_widen: (f64, f64), // independent per-side EWMA markout widen (bid_bps, ask_bps)
    usdg_fx_bps: f64, // cross-sectional implied (usdc/usdg - 1)*1e4 when hedging on USDG venue (0.0 otherwise)
    entry_basis_bps: Option<f64>, // weighted-avg entry basis (maker_px/hedge_px - 1)*1e4 for current open lot
    symbol_reduce_only: bool, // per-symbol hard reduce-only flag (e.g. negative-EV 1.50bp crypto pairs)
    allow_bid_open: bool,
    allow_ask_open: bool,
) -> QuotePlan {
    compute_maker_quotes_for_session(
        cfg,
        asset_class,
        UsEquitySession::at(Utc::now()),
        maker_spec,
        hedge_spec,
        maker_bbo,
        hedge_bbo,
        basis,
        maker_venue_pos,
        total_usdc_maker_pos,
        max_pos_usd,
        base_notional_usd,
        edge_override_bps,
        funding_diff_hourly_bps,
        toxic_widen,
        leader_alpha_bps,
        markout_widen,
        usdg_fx_bps,
        entry_basis_bps,
        symbol_reduce_only,
        allow_bid_open,
        allow_ask_open,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn compute_maker_quotes_for_session(
    cfg: &MakerStrategyConfig,
    asset_class: AssetClass,
    equity_session: UsEquitySession,
    maker_spec: &InstrumentSpec,
    hedge_spec: &InstrumentSpec,
    maker_bbo: &BboSnapshot,
    hedge_bbo: &BboSnapshot,
    basis: &DualEwmaBasis,
    maker_venue_pos: f64,
    total_usdc_maker_pos: f64,
    max_pos_usd: f64,
    base_notional_usd: f64,
    edge_override_bps: Option<f64>,
    funding_diff_hourly_bps: f64,
    toxic_widen: (f64, f64),
    leader_alpha_bps: f64,
    markout_widen: (f64, f64),
    usdg_fx_bps: f64,
    entry_basis_bps: Option<f64>,
    symbol_reduce_only: bool,
    allow_bid_open: bool,
    allow_ask_open: bool,
) -> QuotePlan {
    // 1. Session & per-symbol reduce-only adjustment
    // During US equity Closed hours (20:00-04:00 ET & weekends), stay completely silent
    // (cancel resting quotes) to avoid burning Arcus modify quota and crossed-book orphans.
    if asset_class == AssetClass::UsEquity && equity_session == UsEquitySession::Closed {
        return QuotePlan {
            bid_px: None,
            ask_px: None,
            bid_qty: 0.0,
            ask_qty: 0.0,
            bid_reduce_only: true,
            ask_reduce_only: true,
            fair_mid: hedge_bbo.mid,
            eff_edge_bps: 0.0,
            toxic_triggered: false,
        };
    }
    let (session_edge_mult, session_size_mult, session_reduce_only) = match asset_class {
        AssetClass::Crypto => (1.0, 1.0, false),
        AssetClass::UsEquity => match equity_session {
            UsEquitySession::Regular => (1.0, 1.0, false),
            UsEquitySession::Extended => (
                cfg.equity_extended_edge_mult,
                cfg.equity_extended_size_mult,
                cfg.equity_extended_reduce_only,
            ),
            UsEquitySession::Closed => (
                cfg.equity_extended_edge_mult * 1.5,
                cfg.equity_extended_size_mult,
                cfg.equity_closed_reduce_only,
            ),
        },
    };
    let effective_reduce_only = session_reduce_only || symbol_reduce_only;

    // 2. FX-adjusted USDC-equivalent hedge BBO (strips static USDG/USDC FX discount so opening
    // legs NEVER mistake a persistent -3.5bp USDG FX spread for real arbitrage edge!)
    let fx_mult = 1.0 + usdg_fx_bps.clamp(-50.0, 50.0) / 1e4;
    let fx_hedge_bid = hedge_bbo.bid_px * fx_mult;
    let fx_hedge_ask = hedge_bbo.ask_px * fx_mult;

    // Fair mid anchored to hedge mid + live EWMA basis + signed Leader lead-lag alpha impulse
    let fair_basis_bps = if basis.samples >= 3 {
        basis.fast_bps
    } else {
        (maker_bbo.mid / hedge_bbo.mid - 1.0) * 1e4
    };
    let alpha_shift_bps = (leader_alpha_bps * cfg.leader_alpha_weight).clamp(-12.0, 12.0);
    let alpha_mult = 1.0 + alpha_shift_bps / 1e4;
    let fair_mid = hedge_bbo.mid * (1.0 + fair_basis_bps / 1e4) * alpha_mult;

    // For reducing legs, resist sudden unfavorable basis blow-outs by anchoring to the
    // more favorable of fast vs slow basis (e.g., when long maker / short hedge and basis
    // plunges from -2bp to -8bp, do not panic-dump the unwind ask at -8bp!).
    let reduce_bid_basis_bps = if basis.samples >= 10 {
        basis.fast_bps.min(basis.slow_bps)
    } else {
        fair_basis_bps
    };
    let reduce_ask_basis_bps = if basis.samples >= 10 {
        basis.fast_bps.max(basis.slow_bps)
    } else {
        fair_basis_bps
    };
    let reduce_bid_fair_mid = hedge_bbo.mid * (1.0 + reduce_bid_basis_bps / 1e4) * alpha_mult;
    let reduce_ask_fair_mid = hedge_bbo.mid * (1.0 + reduce_ask_basis_bps / 1e4) * alpha_mult;

    // 3. Costs: maker fee + hedge taker fee + half hedge spread (expected taker crossing cost)
    let fee_bps = maker_spec.maker_fee_bps + hedge_spec.taker_fee_bps;
    let costs_bps = fee_bps + 0.5 * hedge_bbo.spread_bps;

    // 4. Volatility + trend divergence widen
    let vol_widen = (cfg.vol_widen_k * basis.stdev_bps()).min(cfg.vol_widen_cap_bps);
    let trend_widen = (cfg.trend_widen_mult * basis.trend_divergence_bps()).min(cfg.vol_widen_cap_bps);
    let dyn_widen = (vol_widen + trend_widen).min(cfg.vol_widen_cap_bps);

    // 5. Funding carry shift: if longs on maker pay more than hedge (funding_diff > 0),
    // shift quotes DOWN so we prefer selling maker / buying hedge (receiving funding!)
    let funding_shift_bps = (funding_diff_hourly_bps * cfg.funding_horizon_hours).clamp(-8.0, 8.0);

    // 6. Triangle inventory skew: use combined USDC-side inventory so Arcus & Entropy help unwind each other!
    let ref_pos = if total_usdc_maker_pos.abs() > maker_venue_pos.abs() {
        total_usdc_maker_pos
    } else {
        maker_venue_pos
    };
    let util = if max_pos_usd > 0.0 {
        (ref_pos.abs() * fair_mid / max_pos_usd).min(1.0)
    } else {
        0.0
    };
    // Convex inventory skew: gentle at light inventory, sharply protective near max position cap
    let inv_ramp = if util > cfg.inv_floor_frac && cfg.inv_skew_bps > 0.0 {
        let norm = ((util - cfg.inv_floor_frac) / (1.0 - cfg.inv_floor_frac).max(0.01))
            .clamp(0.0, 1.0);
        cfg.inv_skew_bps * norm.powf(cfg.inv_skew_convexity.max(0.5))
    } else {
        0.0
    };

    let base_edge = edge_override_bps.unwrap_or(cfg.default_edge_bps) * session_edge_mult;
    let eff_notional = (base_notional_usd * session_size_mult)
        .max(maker_spec.min_notional.max(hedge_spec.min_notional) * 1.15);

    // Determine reduce-only intent on this maker venue.
    // Only treat a quote as a reducing leg when either effective_reduce_only clamps qty <= position
    // OR existing position covers >= 75% of quote notional (preventing tiny $5-$8 residuals from
    // flipping into a negative-basis position!).
    let bid_reduce = maker_venue_pos < -1e-12;
    let ask_reduce = maker_venue_pos > 1e-12;
    let bid_price_reduce =
        bid_reduce && (effective_reduce_only || (-maker_venue_pos * fair_mid >= 0.75 * eff_notional));
    let ask_price_reduce =
        ask_reduce && (effective_reduce_only || (maker_venue_pos * fair_mid >= 0.75 * eff_notional));

    // Inventory skew applies ONLY to the adding side; reducing side gets a gentle rebate
    // while strictly obeying the Entry-Basis iron floor below!
    let bid_adds = ref_pos >= 0.0;
    let ask_adds = ref_pos <= 0.0;
    let bid_inv = if bid_adds { inv_ramp } else { -0.25 * inv_ramp };
    let ask_inv = if ask_adds { inv_ramp } else { -0.25 * inv_ramp };

    // Half-widen on reducing side so we never deadlock an unwind
    let bid_widen = if bid_adds { dyn_widen } else { 0.5 * dyn_widen };
    let ask_widen = if ask_adds { dyn_widen } else { 0.5 * dyn_widen };

    // On reducing legs, use a leaner unwind edge so wide-basis entries (6bp) can actually exit
    // smoothly once basis reverts to parity — while the Entry-Basis hard floor guarantees net profit!
    let bid_edge = if bid_price_reduce {
        if entry_basis_bps.is_some() {
            base_edge.min(cfg.min_roundtrip_profit_bps.max(1.5))
        } else {
            base_edge.min(3.5)
        }
    } else {
        base_edge
    };
    let ask_edge = if ask_price_reduce {
        if entry_basis_bps.is_some() {
            base_edge.min(cfg.min_roundtrip_profit_bps.max(1.5))
        } else {
            base_edge.min(3.5)
        }
    } else {
        base_edge
    };

    let bid_min_offset = costs_bps + (0.5 * bid_edge).max(0.5);
    let ask_min_offset = costs_bps + (0.5 * ask_edge).max(0.5);
    let bid_offset_bps = (costs_bps
        + bid_edge
        + bid_widen
        + bid_inv
        + funding_shift_bps
        + toxic_widen.0
        + markout_widen.0)
        .max(bid_min_offset);
    let ask_offset_bps = (costs_bps
        + ask_edge
        + ask_widen
        + ask_inv
        - funding_shift_bps
        + toxic_widen.1
        + markout_widen.1)
        .max(ask_min_offset);

    let basis_bid = (if bid_price_reduce { reduce_bid_fair_mid } else { fair_mid }) * (1.0 - bid_offset_bps / 1e4);
    let basis_ask = (if ask_price_reduce { reduce_ask_fair_mid } else { fair_mid }) * (1.0 + ask_offset_bps / 1e4);

    // Direct-hedge profitability floor for OPENING legs (FX-adjusted to USDC-equiv + leader alpha & markout!):
    // Never open a new position on phantom USDG FX spread or at an instant realized loss!
    let direct_bid_alpha_guard = alpha_shift_bps.min(0.0); // shifts BID down when leader drops
    let direct_ask_alpha_guard = alpha_shift_bps.max(0.0); // shifts ASK up when leader jumps
    let direct_bid_cap = fx_hedge_bid
        * (1.0 + direct_bid_alpha_guard / 1e4)
        * (1.0 - (fee_bps + base_edge + bid_widen + toxic_widen.0 + markout_widen.0) / 1e4);
    let direct_ask_floor = fx_hedge_ask
        * (1.0 + direct_ask_alpha_guard / 1e4)
        * (1.0 + (fee_bps + base_edge + ask_widen + toxic_widen.1 + markout_widen.1) / 1e4);

    // Entry-Basis iron floor/cap for REDUCING legs: strictly forbids panic-loss unwinds!
    // Round-trip fees cover BOTH entry & exit legs: 2 * (maker_fee + hedge_taker_fee).
    let rt_fees_bps = 2.0 * fee_bps;
    let min_rt_bps = cfg.min_roundtrip_profit_bps.max(0.5);
    let reduce_bid_cap = match entry_basis_bps {
        // Unwinding Short Maker entered at eb: require exit_basis <= eb - rt_fees - min_rt_profit
        Some(eb) => {
            hedge_bbo.bid_px
                * (1.0 + direct_bid_alpha_guard / 1e4)
                * (1.0 + (eb - rt_fees_bps - min_rt_bps - toxic_widen.0 - markout_widen.0) / 1e4)
        }
        // Legacy unknown entry basis: never unwind worse than FX-adjusted parity minus fees + 1bp
        None => {
            fx_hedge_bid
                * (1.0 + direct_bid_alpha_guard / 1e4)
                * (1.0 - (fee_bps + 1.0 + toxic_widen.0) / 1e4)
        }
    };
    let reduce_ask_floor = match entry_basis_bps {
        // Unwinding Long Maker entered at eb: require exit_basis >= eb + rt_fees + min_rt_profit
        Some(eb) => {
            hedge_bbo.ask_px
                * (1.0 + direct_ask_alpha_guard / 1e4)
                * (1.0 + (eb + rt_fees_bps + min_rt_bps + toxic_widen.1 + markout_widen.1) / 1e4)
        }
        // Legacy unknown entry basis: never unwind worse than FX-adjusted parity plus fees + 1bp
        None => {
            fx_hedge_ask
                * (1.0 + direct_ask_alpha_guard / 1e4)
                * (1.0 + (fee_bps + 1.0 + toxic_widen.1) / 1e4)
        }
    };

    let raw_bid = if bid_price_reduce {
        basis_bid.min(reduce_bid_cap)
    } else {
        basis_bid.min(direct_bid_cap)
    };
    let raw_ask = if ask_price_reduce {
        basis_ask.max(reduce_ask_floor)
    } else {
        basis_ask.max(direct_ask_floor)
    };

    // 7. Clamp strictly inside maker book touch (prevents POST_ONLY_WOULD_CROSS spam!)
    let tick = maker_spec.effective_tick(fair_mid);
    let clamped_bid = maker_spec.round_price(raw_bid.min(maker_bbo.ask_px - tick), false);
    let clamped_ask = maker_spec.round_price(raw_ask.max(maker_bbo.bid_px + tick), true);

    // Verify clamped price still covers real costs + Entry-Basis (reducing) or FX-adjusted hedge (opening)
    let bid_ref = if bid_price_reduce { reduce_bid_fair_mid } else { fair_mid };
    let ask_ref = if ask_price_reduce { reduce_ask_fair_mid } else { fair_mid };
    let bid_profitable = clamped_bid > 0.0
        && (bid_ref / clamped_bid - 1.0) * 1e4 >= costs_bps
        && if bid_price_reduce {
            match entry_basis_bps {
                Some(eb) => (clamped_bid / hedge_bbo.bid_px - 1.0) * 1e4 <= eb - rt_fees_bps - 0.5,
                None => (fx_hedge_bid / clamped_bid - 1.0) * 1e4 >= fee_bps + 0.5,
            }
        } else {
            (fx_hedge_bid / clamped_bid - 1.0) * 1e4 >= fee_bps + 0.5
        };
    let ask_profitable = clamped_ask > 0.0
        && (clamped_ask / ask_ref - 1.0) * 1e4 >= costs_bps
        && if ask_price_reduce {
            match entry_basis_bps {
                Some(eb) => (clamped_ask / hedge_bbo.ask_px - 1.0) * 1e4 >= eb + rt_fees_bps + 0.5,
                None => (clamped_ask / fx_hedge_ask - 1.0) * 1e4 >= fee_bps + 0.5,
            }
        } else {
            (clamped_ask / fx_hedge_ask - 1.0) * 1e4 >= fee_bps + 0.5
        };

    // 8. Sizing & reduce-only gating
    let bid_allowed = bid_profitable && (bid_reduce || (!effective_reduce_only && allow_bid_open));
    let ask_allowed = ask_profitable && (ask_reduce || (!effective_reduce_only && allow_ask_open));

    let qty_for = |px: f64, is_price_reduce: bool, cur_pos_abs: f64| -> f64 {
        if px <= 0.0 {
            return 0.0;
        }
        let step = maker_spec.step_size.max(hedge_spec.step_size);
        let min_b = maker_spec.min_base.max(hedge_spec.min_base);
        let min_ntl = maker_spec.min_notional.max(hedge_spec.min_notional);
        let target_base = eff_notional / px;
        let q = if is_price_reduce {
            let mut rq = target_base.min(cur_pos_abs);
            // Dust-free clean close: if partial unwind would leave trapped sub-minimum dust,
            // sweep the entire position in one clean reduce order (bounded by max_pos_usd).
            let rem_ntl = (cur_pos_abs - rq).max(0.0) * px;
            if rem_ntl > 0.0
                && rem_ntl < min_ntl * 1.15
                && (max_pos_usd <= 0.0 || cur_pos_abs * px <= max_pos_usd * 1.15)
            {
                rq = cur_pos_abs;
            }
            rq
        } else {
            target_base
        };
        let floored = (q / step + 1e-9).floor() * step;
        let floored = maker_spec.floor_qty(hedge_spec.floor_qty(floored));
        if floored >= min_b && floored * px >= min_ntl {
            floored
        } else {
            0.0
        }
    };

    let bid_qty = if bid_allowed {
        qty_for(clamped_bid, bid_price_reduce, maker_venue_pos.abs())
    } else {
        0.0
    };
    let ask_qty = if ask_allowed {
        qty_for(clamped_ask, ask_price_reduce, maker_venue_pos.abs())
    } else {
        0.0
    };

    QuotePlan {
        bid_px: if bid_qty > 0.0 { Some(clamped_bid) } else { None },
        ask_px: if ask_qty > 0.0 { Some(clamped_ask) } else { None },
        bid_qty,
        ask_qty,
        bid_reduce_only: bid_reduce && effective_reduce_only,
        ask_reduce_only: ask_reduce && effective_reduce_only,
        fair_mid,
        eff_edge_bps: base_edge,
        toxic_triggered: toxic_widen.0 > 0.0 || toxic_widen.1 > 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_core::VenueId;

    fn mk_spec(venue: VenueId, maker_fee: f64, taker_fee: f64) -> InstrumentSpec {
        InstrumentSpec {
            venue,
            symbol: "SUI".into(),
            venue_symbol: "SUI-USD".into(),
            market_id: 1,
            price_decimals: 4,
            size_decimals: 1,
            tick_size: 0.0001,
            step_size: 0.1,
            min_base: 0.1,
            min_notional: 10.0,
            maker_fee_bps: maker_fee,
            taker_fee_bps: taker_fee,
            max_leverage: 10.0,
            use_hl_sigfig: false,
            tick_tiers: Vec::new(),
        }
    }

    #[test]
    fn test_toxic_guard_asymmetric_defense() {
        let mut g = LeaderToxicGuard::new(250, 400.0);
        let b0 = BboSnapshot {
            bid_px: 100.0,
            bid_sz: 10.0,
            ask_px: 100.02,
            ask_sz: 10.0,
            mid: 100.01,
            microprice: 100.01,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 1_000_000,
        };
        assert_eq!(
            g.update_and_eval(&b0, 1_000_000, 1.5, 6.0),
            ToxicSignal::default()
        );
        // Moderate +2bp rally on Binance Futures -> widen ASK + positive alpha, no hard pull yet
        let b_mid = BboSnapshot {
            microprice: 100.03,
            ..b0
        };
        let sig_mid = g.update_and_eval(&b_mid, 1_050_000, 1.5, 6.0);
        assert_eq!(sig_mid.widen_bid_bps, 0.0);
        assert!(sig_mid.widen_ask_bps >= 7.5);
        assert!(sig_mid.alpha_bps > 1.5);
        assert!(!sig_mid.pull_ask && !sig_mid.pull_bid);

        // Violent +4bp rally on Binance Futures -> hard-pull ASK immediately!
        let b1 = BboSnapshot {
            microprice: 100.05,
            ..b0
        };
        let sig_up = g.update_and_eval(&b1, 1_100_000, 1.5, 6.0);
        assert_eq!(sig_up.widen_bid_bps, 0.0);
        assert!(sig_up.widen_ask_bps >= 15.0);
        assert!(sig_up.alpha_bps > 3.0);
        assert!(sig_up.pull_ask);
        assert!(!sig_up.pull_bid);

        // Violent -5bp dump after window rolls -> hard-pull BID + negative alpha immediately!
        let mut g2 = LeaderToxicGuard::new(250, 400.0);
        g2.update_and_eval(&b0, 2_000_000, 1.5, 6.0);
        let b2 = BboSnapshot {
            microprice: 99.96,
            ..b0
        };
        let sig_dn = g2.update_and_eval(&b2, 2_100_000, 1.5, 6.0);
        assert_eq!(sig_dn.widen_ask_bps, 0.0);
        assert!(sig_dn.widen_bid_bps >= 15.0);
        assert!(sig_dn.alpha_bps < -3.5);
        assert!(sig_dn.pull_bid);
        assert!(!sig_dn.pull_ask);
    }

    #[test]
    fn test_compute_maker_quotes_absorbs_persistent_basis() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        let ms = mk_spec(VenueId::Arcus, 0.0, 2.25);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        // Persistent -8 bps USDG basis: Arcus mid=1.9984, Lighter-RH mid=2.0000
        let maker_bbo = BboSnapshot {
            bid_px: 1.9970,
            bid_sz: 1000.0,
            ask_px: 1.9998,
            ask_sz: 1000.0,
            mid: 1.9984,
            microprice: 1.9984,
            spread_bps: 14.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let hedge_bbo = BboSnapshot {
            bid_px: 1.9998,
            bid_sz: 1000.0,
            ask_px: 2.0002,
            ask_sz: 1000.0,
            mid: 2.0000,
            microprice: 2.0000,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let mut basis = DualEwmaBasis::new(600.0, 14400.0);
        for i in 0..10 {
            basis.update(-8.0, i * 1_000_000);
        }
        let plan = compute_maker_quotes(
            &cfg,
            AssetClass::Crypto,
            &ms,
            &hs,
            &maker_bbo,
            &hedge_bbo,
            &basis,
            0.0,
            0.0,
            200.0,
            40.0,
            Some(2.0),
            0.0,
            (0.0, 0.0),
            0.0,
            (0.0, 0.0),
            0.0,
            None,
            false,
            true,
            true,
        );
        // Both sides must be valid and strictly inside Arcus touch (no GTX rejection!)
        let bp = plan.bid_px.expect("bid must quote");
        let ap = plan.ask_px.expect("ask must quote");
        assert!(bp < maker_bbo.ask_px);
        assert!(ap > maker_bbo.bid_px);
        assert!(bp < ap);
        // Opening ASK must never quote below hedge_ask (no instant realized loss!)
        assert!(ap > hedge_bbo.ask_px);
    }

    #[test]
    fn test_opening_ask_never_crosses_below_hedge_ask_with_maker_fee() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        // Arcus crypto real fee: 1.50bp maker; Lighter-RH: 0bp taker
        let ms = mk_spec(VenueId::Arcus, 1.5, 4.5);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        let maker_bbo = BboSnapshot {
            bid_px: 59.820,
            bid_sz: 50.0,
            ask_px: 59.840,
            ask_sz: 50.0,
            mid: 59.830,
            microprice: 59.830,
            spread_bps: 3.3,
            ofi: 0.0,
            last_update_us: 0,
        };
        let hedge_bbo = BboSnapshot {
            bid_px: 59.880,
            bid_sz: 50.0,
            ask_px: 59.890,
            ask_sz: 50.0,
            mid: 59.885,
            microprice: 59.885,
            spread_bps: 1.67,
            ofi: 0.0,
            last_update_us: 0,
        };
        let mut basis = DualEwmaBasis::new(600.0, 3600.0);
        for i in 0..20 {
            basis.update(-9.2, i * 1_000_000);
        }
        let plan = compute_maker_quotes(
            &cfg,
            AssetClass::Crypto,
            &ms,
            &hs,
            &maker_bbo,
            &hedge_bbo,
            &basis,
            0.0,
            0.0,
            150.0,
            35.0,
            Some(3.0),
            0.0,
            (0.0, 0.0),
            0.0,
            (0.0, 0.0),
            0.0,
            None,
            false,
            true,
            true,
        );
        let ap = plan.ask_px.expect("ask should quote safely above hedge ask");
        let direct_net_bps = (ap / hedge_bbo.ask_px - 1.0) * 1e4 - ms.maker_fee_bps;
        assert!(
            direct_net_bps >= 2.5,
            "opening ask must earn positive direct edge after 1.5bp fee, got {direct_net_bps:.2}bp"
        );
    }

    #[test]
    fn test_reducing_ask_resists_sudden_negative_basis_drop() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        let ms = mk_spec(VenueId::Arcus, 1.5, 4.5);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        let maker_bbo = BboSnapshot {
            bid_px: 59.830,
            bid_sz: 50.0,
            ask_px: 59.850,
            ask_sz: 50.0,
            mid: 59.840,
            microprice: 59.840,
            spread_bps: 3.3,
            ofi: 0.0,
            last_update_us: 0,
        };
        let hedge_bbo = BboSnapshot {
            bid_px: 59.880,
            bid_sz: 50.0,
            ask_px: 59.890,
            ask_sz: 50.0,
            mid: 59.885,
            microprice: 59.885,
            spread_bps: 1.67,
            ofi: 0.0,
            last_update_us: 0,
        };
        let mut basis = DualEwmaBasis::new(600.0, 3600.0);
        // Simulate normal -2bp basis followed by a sudden plunge to -10bp
        basis.fast_bps = -9.0;
        basis.slow_bps = -2.0;
        basis.samples = 50;

        // Holding +1.0 long on maker -> ask is reducing!
        let plan = compute_maker_quotes(
            &cfg,
            AssetClass::Crypto,
            &ms,
            &hs,
            &maker_bbo,
            &hedge_bbo,
            &basis,
            1.0,
            1.0,
            150.0,
            35.0,
            Some(3.0),
            0.0,
            (0.0, 0.0),
            0.0,
            (0.0, 0.0),
            0.0,
            None,
            false,
            true,
            true,
        );
        let ap = plan.ask_px.expect("reducing ask must quote");
        // Anchored to slow_bps (-2bp) + costs (2.33bp) + edge (3bp) => must sit ABOVE hedge_mid!
        assert!(
            ap > hedge_bbo.mid,
            "reducing ask ({ap}) should resist sudden -9bp basis plunge and stay above hedge_mid ({})",
            hedge_bbo.mid
        );
    }

    #[test]
    fn test_leader_alpha_and_per_side_markout_widen() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        let ms = mk_spec(VenueId::Arcus, 0.0, 2.25);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        let maker_bbo = BboSnapshot {
            bid_px: 99.99,
            bid_sz: 50.0,
            ask_px: 100.01,
            ask_sz: 50.0,
            mid: 100.00,
            microprice: 100.00,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let hedge_bbo = maker_bbo;
        let mut basis = DualEwmaBasis::new(600.0, 3600.0);
        for i in 0..15 {
            basis.update(0.0, i * 1_000_000);
        }

        let base = compute_maker_quotes(
            &cfg, AssetClass::Crypto, &ms, &hs, &maker_bbo, &hedge_bbo, &basis,
            0.0, 0.0, 200.0, 40.0, Some(3.0), 0.0, (0.0, 0.0), 0.0, (0.0, 0.0), 0.0, None, false, true, true,
        );
        // 1. Positive +6bp Binance Futures impulse shifts ASK UP strongly!
        let up = compute_maker_quotes(
            &cfg, AssetClass::Crypto, &ms, &hs, &maker_bbo, &hedge_bbo, &basis,
            0.0, 0.0, 200.0, 40.0, Some(3.0), 0.0, (0.0, 0.0), 6.0, (0.0, 0.0), 0.0, None, false, true, true,
        );
        assert!(up.ask_px.unwrap() > base.ask_px.unwrap() + 0.03);

        // 2. Per-side Bid markout penalty (+6bp) widens ONLY Bid, leaves Ask identical!
        let mk_bid = compute_maker_quotes(
            &cfg, AssetClass::Crypto, &ms, &hs, &maker_bbo, &hedge_bbo, &basis,
            0.0, 0.0, 200.0, 40.0, Some(3.0), 0.0, (0.0, 0.0), 0.0, (6.0, 0.0), 0.0, None, false, true, true,
        );
        assert!(mk_bid.bid_px.unwrap() < base.bid_px.unwrap() - 0.04);
        assert!((mk_bid.ask_px.unwrap() - base.ask_px.unwrap()).abs() < 1e-9);
    }

    #[test]
    fn test_tiny_residual_position_does_not_bypass_opening_profitability_floor() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        let ms = mk_spec(VenueId::Arcus, 1.5, 4.5);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        // Reproduces live HYPE case: -3.5bp negative basis, tiny +0.10 ($5.9) residual vs $28 quote
        let maker_bbo = BboSnapshot {
            bid_px: 58.890,
            bid_sz: 50.0,
            ask_px: 58.905,
            ask_sz: 50.0,
            mid: 58.8975,
            microprice: 58.8975,
            spread_bps: 2.5,
            ofi: 0.0,
            last_update_us: 0,
        };
        let hedge_bbo = BboSnapshot {
            bid_px: 58.915,
            bid_sz: 50.0,
            ask_px: 58.925,
            ask_sz: 50.0,
            mid: 58.920,
            microprice: 58.920,
            spread_bps: 1.7,
            ofi: 0.0,
            last_update_us: 0,
        };
        let mut basis = DualEwmaBasis::new(600.0, 3600.0);
        for i in 0..20 {
            basis.update(-3.8, i * 1_000_000);
        }
        let plan = compute_maker_quotes(
            &cfg, AssetClass::Crypto, &ms, &hs, &maker_bbo, &hedge_bbo, &basis,
            0.10, 0.10, 110.0, 28.0, Some(2.5), 0.2, (0.0, 0.0), 0.0, (0.0, 0.0), 0.0, None, false, true, true,
        );
        let ap = plan.ask_px.expect("ask should still quote safely above hedge ask");
        let direct_net_bps = (ap / hedge_bbo.ask_px - 1.0) * 1e4 - ms.maker_fee_bps;
        assert!(
            direct_net_bps >= 2.0,
            "tiny $5.9 residual must NOT let $28 ask sell below hedge_ask; got net={direct_net_bps:.2}bp"
        );
    }

    #[test]
    fn test_usdg_fx_stripping_prevents_fake_bid_profit() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        let ms = mk_spec(VenueId::Arcus, 0.0, 0.0);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        // Zero real arbitrage: Arcus(USDC) = 100.00, Lighter-RH(USDG) = 100.04 => pure -4.0bp USDG FX!
        let maker_bbo = BboSnapshot {
            bid_px: 99.99,
            bid_sz: 50.0,
            ask_px: 100.01,
            ask_sz: 50.0,
            mid: 100.00,
            microprice: 100.00,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let hedge_bbo = BboSnapshot {
            bid_px: 100.03,
            bid_sz: 50.0,
            ask_px: 100.05,
            ask_sz: 50.0,
            mid: 100.04,
            microprice: 100.04,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let mut basis = DualEwmaBasis::new(600.0, 3600.0);
        for i in 0..20 {
            basis.update(-4.0, i * 1_000_000);
        }
        let plan = compute_maker_quotes_for_session(
            &cfg,
            AssetClass::UsEquity,
            UsEquitySession::Regular,
            &ms,
            &hs,
            &maker_bbo,
            &hedge_bbo,
            &basis,
            0.0,
            0.0,
            100.0,
            30.0,
            Some(6.0),
            0.0,
            (0.0, 0.0),
            0.0,
            (0.0, 0.0),
            -4.0, // cross-sectional USDG FX = -4.0bp
            None,
            false,
            true,
            true,
        );
        let bp = plan.bid_px.expect("bid must quote");
        let ap = plan.ask_px.expect("ask must quote");
        let fx_hedge_bid = hedge_bbo.bid_px * (1.0 - 4.0 / 1e4);
        let fx_hedge_ask = hedge_bbo.ask_px * (1.0 - 4.0 / 1e4);
        // Opening BID must earn >= 6bp against FX-adjusted USDC hedge bid (NOT fake +4bp raw USDG!)
        let real_bid_edge = (fx_hedge_bid / bp - 1.0) * 1e4;
        let real_ask_edge = (ap / fx_hedge_ask - 1.0) * 1e4;
        assert!(
            real_bid_edge >= 5.9,
            "opening bid must strip -4bp USDG FX and demand >=6bp true edge; got {real_bid_edge:.2}bp"
        );
        assert!(
            real_ask_edge >= 5.9,
            "opening ask must be symmetric after USDG FX strip; got {real_ask_edge:.2}bp"
        );
    }

    #[test]
    fn test_entry_basis_hard_floor_forbids_loss_unwind() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        let ms = mk_spec(VenueId::Arcus, 0.0, 0.0);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        // Entered Long Maker at entry_basis = -3.0bp. Now basis plunged to -11.0bp!
        let maker_bbo = BboSnapshot {
            bid_px: 99.88,
            bid_sz: 50.0,
            ask_px: 99.90,
            ask_sz: 50.0,
            mid: 99.89,
            microprice: 99.89,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let hedge_bbo = BboSnapshot {
            bid_px: 99.99,
            bid_sz: 50.0,
            ask_px: 100.01,
            ask_sz: 50.0,
            mid: 100.00,
            microprice: 100.00,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let mut basis = DualEwmaBasis::new(600.0, 3600.0);
        basis.fast_bps = -11.0;
        basis.slow_bps = -10.0;
        basis.samples = 50;

        // Holding +0.50 ($50) Long Maker (near max_pos $60 => heavy inventory skew!)
        let plan_long = compute_maker_quotes_for_session(
            &cfg,
            AssetClass::UsEquity,
            UsEquitySession::Regular,
            &ms,
            &hs,
            &maker_bbo,
            &hedge_bbo,
            &basis,
            0.50,
            0.50,
            60.0,
            30.0,
            Some(6.0),
            0.0,
            (0.0, 0.0),
            0.0,
            (0.0, 0.0),
            -3.5,
            Some(-3.0), // entry basis = -3.0bp
            false,
            true,
            true,
        );
        let ap = plan_long.ask_px.expect("reducing ask should rest at Entry-Basis floor");
        let exit_basis_bps = (ap / hedge_bbo.ask_px - 1.0) * 1e4;
        assert!(
            exit_basis_bps >= -3.0 + cfg.min_roundtrip_profit_bps - 0.05,
            "Long Maker unwind MUST respect Entry-Basis iron floor (>=-1.0bp), got {exit_basis_bps:.2}bp"
        );

        // Symmetric Short Maker entered at entry_basis = +2.0bp when basis blows out to +10.0bp
        let maker_hi = BboSnapshot {
            bid_px: 100.09,
            bid_sz: 50.0,
            ask_px: 100.11,
            ask_sz: 50.0,
            mid: 100.10,
            microprice: 100.10,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        basis.fast_bps = 10.0;
        basis.slow_bps = 9.0;
        let plan_short = compute_maker_quotes_for_session(
            &cfg,
            AssetClass::UsEquity,
            UsEquitySession::Regular,
            &ms,
            &hs,
            &maker_hi,
            &hedge_bbo,
            &basis,
            -0.50,
            -0.50,
            60.0,
            30.0,
            Some(6.0),
            0.0,
            (0.0, 0.0),
            0.0,
            (0.0, 0.0),
            -3.5,
            Some(2.0), // entry basis = +2.0bp
            false,
            true,
            true,
        );
        let bp = plan_short.bid_px.expect("reducing bid should rest at Entry-Basis cap");
        let bid_exit_bps = (bp / hedge_bbo.bid_px - 1.0) * 1e4;
        assert!(
            bid_exit_bps <= 2.0 - cfg.min_roundtrip_profit_bps + 0.05,
            "Short Maker unwind MUST respect Entry-Basis iron cap (<=0.0bp), got {bid_exit_bps:.2}bp"
        );
    }

    #[test]
    fn test_equity_extended_and_symbol_reduce_only_gating() {
        let cfg = toml::from_str::<MakerStrategyConfig>("").unwrap();
        let ms = mk_spec(VenueId::Arcus, 0.0, 0.0);
        let hs = mk_spec(VenueId::LighterRh, 0.0, 0.0);
        let bbo = BboSnapshot {
            bid_px: 99.99,
            bid_sz: 50.0,
            ask_px: 100.01,
            ask_sz: 50.0,
            mid: 100.00,
            microprice: 100.00,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let mut basis = DualEwmaBasis::new(600.0, 3600.0);
        for i in 0..20 {
            basis.update(0.0, i * 1_000_000);
        }

        // 1. Flat US equity in Extended hours (equity_extended_reduce_only=true) => NO opens!
        let ext_flat = compute_maker_quotes_for_session(
            &cfg, AssetClass::UsEquity, UsEquitySession::Extended, &ms, &hs, &bbo, &bbo, &basis,
            0.0, 0.0, 60.0, 30.0, Some(6.0), 0.0, (0.0, 0.0), 0.0, (0.0, 0.0), 0.0, None, false, true, true,
        );
        assert!(ext_flat.bid_px.is_none() && ext_flat.ask_px.is_none());

        // 2. Long US equity in Extended hours => ONLY reduce-only Ask clamped to position!
        let ext_long = compute_maker_quotes_for_session(
            &cfg, AssetClass::UsEquity, UsEquitySession::Extended, &ms, &hs, &bbo, &bbo, &basis,
            0.20, 0.20, 60.0, 30.0, Some(6.0), 0.0, (0.0, 0.0), 0.0, (0.0, 0.0), 0.0, Some(-4.0), false, true, true,
        );
        assert!(ext_long.bid_px.is_none());
        assert!(ext_long.ask_px.is_some());
        assert!(ext_long.ask_reduce_only);
        assert!((ext_long.ask_qty - 0.20).abs() < 1e-6);

        // 3. Same US equity in Regular session => BOTH sides open!
        let reg_flat = compute_maker_quotes_for_session(
            &cfg, AssetClass::UsEquity, UsEquitySession::Regular, &ms, &hs, &bbo, &bbo, &basis,
            0.0, 0.0, 60.0, 30.0, Some(6.0), 0.0, (0.0, 0.0), 0.0, (0.0, 0.0), 0.0, None, false, true, true,
        );
        assert!(reg_flat.bid_px.is_some() && reg_flat.ask_px.is_some());

        // 4. Crypto with symbol_reduce_only=true => NO opens when flat, ONLY clamped reduce-only unwind when holding!
        let crypto_flat = compute_maker_quotes_for_session(
            &cfg, AssetClass::Crypto, UsEquitySession::Regular, &ms, &hs, &bbo, &bbo, &basis,
            0.0, 0.0, 55.0, 28.0, Some(2.0), 0.0, (0.0, 0.0), 0.0, (0.0, 0.0), 0.0, None, true, true, true,
        );
        assert!(crypto_flat.bid_px.is_none() && crypto_flat.ask_px.is_none());
        let crypto_short = compute_maker_quotes_for_session(
            &cfg, AssetClass::Crypto, UsEquitySession::Regular, &ms, &hs, &bbo, &bbo, &basis,
            -0.20, -0.20, 55.0, 28.0, Some(2.0), 0.0, (0.0, 0.0), 0.0, (0.0, 0.0), 0.0, Some(4.0), true, true, true,
        );
        assert!(crypto_short.bid_px.is_some() && crypto_short.ask_px.is_none());
        assert!(crypto_short.bid_reduce_only);
        assert!((crypto_short.bid_qty - 0.20).abs() < 1e-6);
    }
}
