use arb_core::{now_us, AccountSnapshot, RiskConfig, Side, VenueId};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default)]
pub struct VenueAccountState {
    /// Authoritative raw exchange equity (used strictly for real free_margin_ratio & liquidation checks).
    pub equity_usd: f64,
    /// Shared-account isolated arb equity (`equity_usd - foreign_upnl_usd - external_realized_usd`).
    /// Used for arb PnL tracking, equity.jsonl, and Level-4 `daily_loss_limit_usd`.
    pub isolated_equity_usd: f64,
    pub foreign_upnl_usd: f64,
    pub external_realized_usd: f64,
    pub free_collateral_usd: f64,
    pub margin_used_usd: f64,
    pub start_equity_usd: Option<f64>,
    pub last_sync_us: i64,
}

impl VenueAccountState {
    pub fn free_margin_ratio(&self) -> f64 {
        if self.equity_usd <= 1e-6 {
            return 0.0;
        }
        (self.free_collateral_usd / self.equity_usd).clamp(0.0, 1.0)
    }
}

/// Conservative effective initial margin rate (`im_rate` in `[0.20, 1.0]`) for a Carry leg,
/// combining the exchange's per-symbol `max_leverage` with known venue-level margin floors:
/// - HL pools reserve at least 33.3%. Pass the adapter's 1x/2x target for isolated legs.
/// - `LighterRh`: exchange defaults all markets to `default_initial_margin_fraction = 5000` (`50%` IMR / 2x)
/// - Other venues (`LighterMain`, `Arcus`, `PopDex`, `Bulk`): `max(0.20, 1.0 / max_leverage)`
#[inline]
pub fn effective_initial_margin_rate(venue: VenueId, spec_max_leverage: Option<f64>) -> f64 {
    let spec_im = spec_max_leverage
        .filter(|&l| l.is_finite() && l >= 1.0)
        .map(|l| 1.0 / l)
        .unwrap_or(0.25);
    let venue_floor = match venue {
        VenueId::HlMain | VenueId::EntropyIo | VenueId::HlXyz => 1.0 / 3.0,
        VenueId::LighterRh => 0.50,
        _ => 0.20,
    };
    spec_im.max(venue_floor).min(1.0)
}

/// Unified multi-venue inventory, Pre-Trade risk gate, and 4-level Safety Ladder.
#[derive(Debug)]
pub struct RiskManager {
    pub cfg: RiskConfig,
    pub ignored_symbols: HashSet<String>,
    pub ignored_venue_symbols: HashMap<VenueId, HashSet<String>>,
    /// (venue, symbol) -> signed base position
    positions: HashMap<(VenueId, String), f64>,
    /// (venue, symbol) -> authoritative on-chain liquidation price (when reported > 0)
    liq_prices: HashMap<(VenueId, String), f64>,
    /// (venue, symbol) -> last local fill timestamp (protects reconcile grace window)
    last_fill_us: HashMap<(VenueId, String), i64>,
    /// Per-venue account equity / free collateral
    pub accounts: HashMap<VenueId, VenueAccountState>,
    /// Cumulative realized cashflow per venue attributed to co-located `perp-vol-rs` (subtracted from arb PnL)
    external_realized_cashflows: HashMap<VenueId, f64>,
    /// Per-symbol consecutive hedge failures
    hedge_failures: HashMap<String, u32>,
    /// Per-symbol pause deadline (epoch us) — Level 2 breaker
    symbol_paused_until_us: HashMap<String, i64>,
    /// Per-venue circuit open flag — Level 3 breaker
    venue_circuit_open: HashSet<VenueId>,
    /// Global halt flag — Level 4 breaker
    pub global_halted: bool,
    pub halt_reason: Option<String>,
    /// Timestamp when unhedged exposure first exceeded limit
    exposure_breach_since_us: Option<i64>,
    /// Timestamp when daily loss first breached limit (requires >=10s persistence to prevent single-glitch false halts)
    daily_loss_breach_since_us: Option<i64>,
    /// Consecutive unexpected empty-position snapshots per venue while tracked positions exist
    empty_wipe_streak: HashMap<VenueId, u32>,
    day: crate::daily::DayBasis,
}

impl RiskManager {
    pub fn new(cfg: RiskConfig, ignored: Vec<String>) -> Self {
        let ignored_symbols = ignored.into_iter().map(|s| s.to_uppercase()).collect();
        Self {
            cfg,
            ignored_symbols,
            ignored_venue_symbols: HashMap::new(),
            positions: HashMap::new(),
            liq_prices: HashMap::new(),
            last_fill_us: HashMap::new(),
            accounts: HashMap::new(),
            external_realized_cashflows: HashMap::new(),
            hedge_failures: HashMap::new(),
            symbol_paused_until_us: HashMap::new(),
            venue_circuit_open: HashSet::new(),
            global_halted: false,
            halt_reason: None,
            exposure_breach_since_us: None,
            daily_loss_breach_since_us: None,
            empty_wipe_streak: HashMap::new(),
            day: Default::default(),
        }
    }

    pub fn with_ignored_venue_symbols(
        mut self,
        map: HashMap<VenueId, HashSet<String>>,
    ) -> Self {
        self.ignored_venue_symbols = map
            .into_iter()
            .map(|(v, syms)| (v, syms.into_iter().map(|s| s.to_uppercase()).collect()))
            .collect();
        self
    }

    pub fn is_ignored(&self, symbol: &str) -> bool {
        self.ignored_symbols.contains(&symbol.to_uppercase())
    }

    pub fn is_ignored_on_venue(&self, venue: VenueId, symbol: &str) -> bool {
        let su = symbol.to_uppercase();
        if self.ignored_symbols.contains(&su) {
            return true;
        }
        self.ignored_venue_symbols
            .get(&venue)
            .map(|set| set.contains(&su))
            .unwrap_or(false)
    }

    pub fn position(&self, venue: VenueId, symbol: &str) -> f64 {
        *self.positions.get(&(venue, symbol.to_string())).unwrap_or(&0.0)
    }

    pub fn liq_price(&self, venue: VenueId, symbol: &str) -> Option<f64> {
        self.liq_prices
            .get(&(venue, symbol.to_string()))
            .copied()
            .filter(|&p| p > 0.0 && p.is_finite())
    }

    /// Total signed USDC-side maker inventory across Arcus + Entropy (for triangle self-netting!)
    pub fn usdc_maker_inventory(&self, symbol: &str) -> f64 {
        self.position(VenueId::Arcus, symbol) + self.position(VenueId::EntropyIo, symbol)
    }

    /// Net unhedged base delta across all trading venues for a symbol.
    pub fn net_delta(&self, symbol: &str) -> f64 {
        self.position(VenueId::Arcus, symbol)
            + self.position(VenueId::EntropyIo, symbol)
            + self.position(VenueId::HlMain, symbol)
            + self.position(VenueId::HlXyz, symbol)
            + self.position(VenueId::LighterRh, symbol)
            + self.position(VenueId::LighterMain, symbol)
            + self.position(VenueId::PopDex, symbol)
            + self.position(VenueId::Bulk, symbol)
            + self.position(VenueId::Backpack, symbol)
            + self.position(VenueId::Ondo, symbol)
    }

    /// True if ANY trading venue currently holds a non-trivial position (>= `min_usd` notional)
    /// on `symbol`. Used so Mode A never collides with a Mode B lot that is still unwinding.
    pub fn has_any_open_position(&self, symbol: &str, ref_px: f64, min_usd: f64) -> bool {
        if ref_px <= 0.0 {
            return false;
        }
        [
            VenueId::Arcus,
            VenueId::EntropyIo,
            VenueId::HlMain,
            VenueId::HlXyz,
            VenueId::LighterRh,
            VenueId::LighterMain,
            VenueId::PopDex,
            VenueId::Bulk,
            VenueId::Backpack,
            VenueId::Ondo,
        ]
        .iter()
        .any(|&v| self.position(v, symbol).abs() * ref_px >= min_usd)
    }

    pub fn apply_fill(&mut self, venue: VenueId, symbol: &str, side: Side, qty: f64) {
        let entry = self
            .positions
            .entry((venue, symbol.to_string()))
            .or_insert(0.0);
        *entry += qty * side.sign();
        self.last_fill_us
            .insert((venue, symbol.to_string()), now_us());
    }

    /// Most recent local fill timestamp (epoch us) for `(venue, symbol)`, or `0` if none this run.
    pub fn last_fill_ts(&self, venue: VenueId, symbol: &str) -> i64 {
        self.last_fill_us
            .get(&(venue, symbol.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// Most recent local fill timestamp (epoch us) across all venues for `symbol`, or `0` if none.
    pub fn symbol_last_fill_ts(&self, symbol: &str) -> i64 {
        self.last_fill_us
            .iter()
            .filter(|((_, s), _)| s.eq_ignore_ascii_case(symbol))
            .map(|(_, &ts)| ts)
            .max()
            .unwrap_or(0)
    }

    /// Update per-venue cumulative realized cashflows from co-located `perp-vol-rs` ledger
    /// so shared-account vol fees, realized price PnL, and funding never pollute arb PnL or Level-4 stop-loss.
    pub fn set_external_realized_cashflows(&mut self, map: HashMap<VenueId, f64>) {
        self.external_realized_cashflows = map;
    }

    /// Adopt authoritative on-chain snapshot (respecting post-trade grace window).
    /// Adopt a reconciled exchange account snapshot.
    ///
    /// Returns `true` when an unexpected full-venue empty-position wipe is deferred pending a
    /// second confirmation snapshot (preventing a single transient empty REST response from wiping
    /// an entire venue's inventory and tripping the 10s Level-4 exposure breaker).
    pub fn adopt_snapshot(
        &mut self,
        snap: &AccountSnapshot,
        grace_sec: u64,
        tracked_symbols: &[String],
    ) -> bool {
        let Some(venue) = snap.venue else {
            return false;
        };
        let now = now_us();
        let grace_us = (grace_sec as i64) * 1_000_000;

        let mut seen: HashMap<String, f64> = HashMap::new();
        let mut seen_liq: HashMap<String, f64> = HashMap::new();
        for p in &snap.positions {
            if self.is_ignored_on_venue(venue, &p.symbol) {
                continue;
            }
            seen.insert(p.symbol.clone(), p.size);
            if let Some(lp) = p.liq_px {
                if lp > 0.0 && lp.is_finite() {
                    seen_liq.insert(p.symbol.clone(), lp);
                }
            }
        }

        // Guard against a single transient empty-positions snapshot wiping an entire venue's
        // open tracked inventory while no local fill recently closed those positions.
        let prev_open_tracked = tracked_symbols
            .iter()
            .filter(|sym| !self.is_ignored_on_venue(venue, sym))
            .filter(|sym| {
                let last_t = *self.last_fill_us.get(&(venue, (*sym).clone())).unwrap_or(&0);
                now - last_t > grace_us && self.position(venue, sym).abs() > 1e-9
            })
            .count();
        let snap_open_tracked = tracked_symbols
            .iter()
            .filter(|sym| !self.is_ignored_on_venue(venue, sym))
            .filter(|sym| seen.get(*sym).copied().unwrap_or(0.0).abs() > 1e-9)
            .count();

        if prev_open_tracked > 0 && snap_open_tracked == 0 {
            let streak = self.empty_wipe_streak.entry(venue).or_insert(0);
            *streak += 1;
            if *streak < 2 {
                return true;
            }
            *streak = 0;
        } else {
            self.empty_wipe_streak.remove(&venue);
        }

        // Compute live unrealized PnL belonging strictly to ignored/foreign symbols (e.g. perp-vol-rs ETH/SOL/XRP)
        let foreign_upnl: f64 = snap
            .positions
            .iter()
            .filter(|p| self.is_ignored_on_venue(venue, &p.symbol))
            .filter_map(|p| p.unrealized_pnl)
            .filter(|v| v.is_finite())
            .sum();
        let ext_realized = self
            .external_realized_cashflows
            .get(&venue)
            .copied()
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let isolated_eq = snap.equity_usd - foreign_upnl - ext_realized;

        let acct = self.accounts.entry(venue).or_default();
        acct.equity_usd = snap.equity_usd;
        acct.foreign_upnl_usd = foreign_upnl;
        acct.external_realized_usd = ext_realized;
        acct.isolated_equity_usd = isolated_eq;
        acct.free_collateral_usd = snap.free_collateral_usd;
        acct.margin_used_usd = snap.margin_used_usd;
        acct.last_sync_us = snap.ts_us;
        // Note: on HL Unified Accounts, `HlMain` starts at $0.00 before its first position
        // because all idle USDC lives in Spot (counted under `EntropyIo`). Setting `start_equity_usd`
        // to `Some(0.0)` on first sync guarantees that shifting $40 margin from Spot (`EntropyIo` -$40)
        // into `HlMain` (+$40) keeps `total_pnl_delta_usd()` strictly $0.00!
        if acct.start_equity_usd.is_none()
            && (snap.equity_usd > 0.0 || venue == VenueId::HlMain)
        {
            acct.start_equity_usd = Some(isolated_eq);
        }

        for sym in tracked_symbols {
            if self.is_ignored_on_venue(venue, sym) {
                continue;
            }
            if let Some(&lp) = seen_liq.get(sym) {
                self.liq_prices.insert((venue, sym.clone()), lp);
            } else {
                self.liq_prices.remove(&(venue, sym.clone()));
            }
            let last_t = *self.last_fill_us.get(&(venue, sym.clone())).unwrap_or(&0);
            if now - last_t <= grace_us {
                continue; // recently filled locally; skip stale chain overwrite
            }
            let chain_pos = *seen.get(sym).unwrap_or(&0.0);
            self.positions.insert((venue, sym.clone()), chain_pos);
        }
        false
    }

    /// Total arb-isolated equity across venues (excludes foreign ignored-symbol uPnL & external vol realized cashflow).
    pub fn total_equity_usd(&self) -> f64 {
        self.accounts.values().map(|a| a.isolated_equity_usd).sum()
    }

    /// Raw exchange total equity across venues (before subtracting shared-account vol offset).
    pub fn total_raw_equity_usd(&self) -> f64 {
        self.accounts.values().map(|a| a.equity_usd).sum()
    }

    /// Total external (e.g. perp-vol-rs) equity impact currently excluded from arb equity (`raw - isolated`).
    pub fn total_external_offset_usd(&self) -> f64 {
        self.accounts
            .values()
            .map(|a| a.foreign_upnl_usd + a.external_realized_usd)
            .sum()
    }

    /// Isolated arb equity for a single venue.
    pub fn isolated_venue_equity(&self, venue: VenueId) -> f64 {
        self.accounts
            .get(&venue)
            .map(|a| a.isolated_equity_usd)
            .unwrap_or(0.0)
    }

    pub(crate) fn refresh_day(&mut self, date: String, basis: Option<crate::daily::DayBasis>) {
        if self.day.refresh(date, basis, &self.accounts) {
            self.daily_loss_breach_since_us = None;
        }
    }

    fn daily_pnl(&self) -> f64 {
        if self.day.date.is_empty() {
            self.total_pnl_delta_usd()
        } else {
            self.day.pnl(&self.accounts)
        }
    }

    pub fn total_pnl_delta_usd(&self) -> f64 {
        self.accounts
            .values()
            .filter_map(|a| a.start_equity_usd.map(|s| a.isolated_equity_usd - s))
            .sum()
    }

    pub fn set_venue_circuit(&mut self, venue: VenueId, open: bool) {
        if open {
            self.venue_circuit_open.insert(venue);
        } else {
            self.venue_circuit_open.remove(&venue);
        }
    }

    pub fn is_venue_circuit_open(&self, venue: VenueId) -> bool {
        self.venue_circuit_open.contains(&venue)
    }

    pub fn pause_symbol(&mut self, symbol: &str, secs: u64) {
        self.symbol_paused_until_us
            .insert(symbol.to_string(), now_us() + (secs as i64) * 1_000_000);
    }

    pub fn is_symbol_paused(&self, symbol: &str) -> bool {
        if let Some(&until) = self.symbol_paused_until_us.get(symbol) {
            now_us() < until
        } else {
            false
        }
    }

    pub fn record_hedge_result(&mut self, symbol: &str, ok: bool) -> bool {
        if ok {
            self.hedge_failures.insert(symbol.to_string(), 0);
            false
        } else {
            let cnt = self.hedge_failures.entry(symbol.to_string()).or_insert(0);
            *cnt += 1;
            if *cnt >= self.cfg.max_hedge_failures {
                self.pause_symbol(symbol, self.cfg.symbol_cooldown_sec);
                true
            } else {
                false
            }
        }
    }

    /// Effective free margin ratio for a venue, unifying `HlMain` + `EntropyIo` + `HlXyz` collateral.
    pub fn effective_free_margin_ratio(&self, venue: VenueId) -> Option<f64> {
        if venue.is_hl_unified() {
            let hl_m = self.accounts.get(&VenueId::HlMain);
            let hl_i = self.accounts.get(&VenueId::EntropyIo);
            let hl_x = self.accounts.get(&VenueId::HlXyz);
            if hl_m.is_none() && hl_i.is_none() && hl_x.is_none() {
                return None;
            }
            let total_eq = hl_m.map(|a| a.equity_usd).unwrap_or(0.0)
                + hl_i.map(|a| a.equity_usd).unwrap_or(0.0)
                + hl_x.map(|a| a.equity_usd).unwrap_or(0.0);
            let free = hl_m
                .map(|a| a.free_collateral_usd)
                .unwrap_or(0.0)
                .max(hl_i.map(|a| a.free_collateral_usd).unwrap_or(0.0))
                .max(hl_x.map(|a| a.free_collateral_usd).unwrap_or(0.0));
            if total_eq <= 1e-6 {
                return Some(0.0);
            }
            return Some((free / total_eq).clamp(0.0, 1.0));
        }
        self.accounts.get(&venue).and_then(|a| {
            if a.equity_usd > 1e-6 {
                Some(a.free_margin_ratio())
            } else {
                None
            }
        })
    }

    /// Effective total equity (USD) for a venue, unifying `HlMain` + `EntropyIo` + `HlXyz`.
    pub fn effective_equity_usd(&self, venue: VenueId) -> Option<f64> {
        if venue.is_hl_unified() {
            let hl_m = self.accounts.get(&VenueId::HlMain);
            let hl_i = self.accounts.get(&VenueId::EntropyIo);
            let hl_x = self.accounts.get(&VenueId::HlXyz);
            if hl_m.is_none() && hl_i.is_none() && hl_x.is_none() {
                return None;
            }
            return Some(
                hl_m.map(|a| a.equity_usd).unwrap_or(0.0)
                    + hl_i.map(|a| a.equity_usd).unwrap_or(0.0)
                    + hl_x.map(|a| a.equity_usd).unwrap_or(0.0),
            );
        }
        self.accounts.get(&venue).map(|a| a.equity_usd)
    }

    /// Effective available free collateral (USD) for a venue, unifying `HlMain` + `EntropyIo` + `HlXyz`.
    pub fn effective_free_collateral(&self, venue: VenueId) -> Option<f64> {
        if venue.is_hl_unified() {
            let hl_m = self.accounts.get(&VenueId::HlMain);
            let hl_i = self.accounts.get(&VenueId::EntropyIo);
            let hl_x = self.accounts.get(&VenueId::HlXyz);
            if hl_m.is_none() && hl_i.is_none() && hl_x.is_none() {
                return None;
            }
            return Some(
                hl_m.map(|a| a.free_collateral_usd)
                    .unwrap_or(0.0)
                    .max(hl_i.map(|a| a.free_collateral_usd).unwrap_or(0.0))
                    .max(hl_x.map(|a| a.free_collateral_usd).unwrap_or(0.0)),
            );
        }
        self.accounts.get(&venue).map(|a| a.free_collateral_usd)
    }

    /// Pre-trade gate for Mode A Funding Carry: verifies breakers, free margin ratio, and collateral headroom
    /// using default 20% IMR per leg. Prefer `can_open_carry_with_imr` when instrument leverage specs are available.
    pub fn can_open_carry(
        &self,
        short_venue: VenueId,
        long_venue: VenueId,
        symbol: &str,
        notional_usd: f64,
        lrh_rpm_ok: bool,
    ) -> Result<(), &'static str> {
        self.can_open_carry_with_imr(
            short_venue,
            long_venue,
            symbol,
            notional_usd,
            lrh_rpm_ok,
            0.20,
            0.20,
        )
    }

    /// Pre-trade gate for Mode A Funding Carry using each leg's real effective initial margin rate (`im_rate`).
    #[allow(clippy::too_many_arguments)]
    pub fn can_open_carry_with_imr(
        &self,
        short_venue: VenueId,
        long_venue: VenueId,
        symbol: &str,
        notional_usd: f64,
        lrh_rpm_ok: bool,
        short_im_rate: f64,
        long_im_rate: f64,
    ) -> Result<(), &'static str> {
        if self.global_halted {
            return Err("global_halted");
        }
        if self.is_ignored_on_venue(short_venue, symbol)
            || self.is_ignored_on_venue(long_venue, symbol)
        {
            return Err("ignored_symbol");
        }
        if self.is_symbol_paused(symbol) {
            return Err("symbol_paused");
        }
        if self.is_venue_circuit_open(short_venue) || self.is_venue_circuit_open(long_venue) {
            return Err("venue_circuit_open");
        }
        if (matches!(short_venue, VenueId::LighterRh | VenueId::LighterMain)
            || matches!(long_venue, VenueId::LighterRh | VenueId::LighterMain))
            && !lrh_rpm_ok
        {
            return Err("lighter_rate_limit_reserve");
        }
        // Require free margin ratio >= min_free_margin_ratio, projected post-open free margin ratio
        // >= (min_free_margin_ratio - 0.05) (protects co-located perp-vol-rs 30% floor when arb uses 35%),
        // AND >= max(notional / 2.5, notional * im_rate * 1.25) free collateral per leg.
        // When BOTH legs share the Hyperliquid Unified pool (e.g. `HlXyz <-> EntropyIo`), combine both
        // legs' IM requirements against the single pool so we never over-allocate unified margin!
        let min_post_ratio = (self.cfg.min_free_margin_ratio - 0.05).max(0.20);
        let same_hl_pool = short_venue.is_hl_unified() && long_venue.is_hl_unified();
        let leg_checks: Vec<(VenueId, f64)> = if same_hl_pool {
            let s_im = if short_im_rate.is_finite() {
                short_im_rate.clamp(0.20, 1.0)
            } else {
                0.25
            };
            let l_im = if long_im_rate.is_finite() {
                long_im_rate.clamp(0.20, 1.0)
            } else {
                0.25
            };
            vec![(short_venue, s_im + l_im)]
        } else {
            vec![(short_venue, short_im_rate), (long_venue, long_im_rate)]
        };
        for (v, raw_im) in leg_checks {
            let im_rate = if same_hl_pool {
                raw_im.clamp(0.40, 2.0)
            } else if raw_im.is_finite() {
                raw_im.clamp(0.20, 1.0)
            } else {
                0.25
            };
            let min_mult = if same_hl_pool { 0.80 } else { 0.40 };
            let req_free = (notional_usd * (im_rate * 1.25).max(min_mult)).max(35.0);
            let est_im = notional_usd * im_rate;
            let ratio_opt = self.effective_free_margin_ratio(v);
            let free_opt = self.effective_free_collateral(v);
            if let Some(ratio) = ratio_opt {
                if ratio < self.cfg.min_free_margin_ratio {
                    return Err("low_free_margin");
                }
            }
            if let Some(free) = free_opt {
                if free < req_free {
                    return Err("low_free_collateral");
                }
                if let Some(ratio) = ratio_opt {
                    if ratio > 1e-6 {
                        let est_eq = free / ratio;
                        if est_eq > 1e-6 && ((free - est_im) / est_eq) < min_post_ratio {
                            return Err("low_post_open_free_margin");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Compute the largest Carry per-leg notional (`<= desired_notional`) that fits both venues'
    /// free collateral and post-open free margin floor (default 20% IMR).
    pub fn max_safe_carry_notional(
        &self,
        short_venue: VenueId,
        long_venue: VenueId,
        desired_notional: f64,
        min_notional: f64,
    ) -> f64 {
        self.max_safe_carry_notional_with_imr(
            short_venue,
            long_venue,
            desired_notional,
            min_notional,
            0.20,
            0.20,
        )
    }

    /// Compute the largest Carry per-leg notional (`<= desired_notional`) using each leg's real
    /// initial margin rate (`short_im_rate`, `long_im_rate`). Returns `0.0` if below `min_notional`.
    pub fn max_safe_carry_notional_with_imr(
        &self,
        short_venue: VenueId,
        long_venue: VenueId,
        desired_notional: f64,
        min_notional: f64,
        short_im_rate: f64,
        long_im_rate: f64,
    ) -> f64 {
        if desired_notional <= 0.0 || min_notional <= 0.0 {
            return 0.0;
        }
        let min_post_ratio = (self.cfg.min_free_margin_ratio - 0.05).max(0.20);
        let mut cap = desired_notional;
        let same_hl_pool = short_venue.is_hl_unified() && long_venue.is_hl_unified();
        let leg_checks: Vec<(VenueId, f64)> = if same_hl_pool {
            let s_im = if short_im_rate.is_finite() {
                short_im_rate.clamp(0.20, 1.0)
            } else {
                0.25
            };
            let l_im = if long_im_rate.is_finite() {
                long_im_rate.clamp(0.20, 1.0)
            } else {
                0.25
            };
            vec![(short_venue, s_im + l_im)]
        } else {
            vec![(short_venue, short_im_rate), (long_venue, long_im_rate)]
        };
        for (v, raw_im) in leg_checks {
            let im_rate = if same_hl_pool {
                raw_im.clamp(0.40, 2.0)
            } else if raw_im.is_finite() {
                raw_im.clamp(0.20, 1.0)
            } else {
                0.25
            };
            let min_mult = if same_hl_pool { 0.80 } else { 0.40 };
            if let Some(ratio) = self.effective_free_margin_ratio(v) {
                if ratio < self.cfg.min_free_margin_ratio {
                    return 0.0;
                }
                if let Some(free) = self.effective_free_collateral(v) {
                    // Constraint 1: free >= notional * max(min_mult, im_rate * 1.25)
                    let free_mult = (im_rate * 1.25).max(min_mult);
                    let cap_free = free / free_mult;
                    // Constraint 2: (free - im_rate * notional) / eq >= min_post_ratio
                    let est_eq = if ratio > 1e-6 { free / ratio } else { 0.0 };
                    let cap_post = if est_eq > 1e-6 {
                        ((free - min_post_ratio * est_eq) / im_rate).max(0.0)
                    } else {
                        cap_free
                    };
                    cap = cap.min(cap_free).min(cap_post);
                }
            }
        }
        // Round down to nearest $10 for tidy sizing and keep a small 2% safety cushion
        let safe = ((cap * 0.98) / 10.0).floor() * 10.0;
        if safe >= min_notional {
            safe.min(desired_notional)
        } else {
            0.0
        }
    }

    /// Unified per-pool margin snapshots (`(pool_venue, equity_usd, free_usd, free_ratio)`),
    /// consolidating Hyperliquid Unified (`HlMain` + `EntropyIo`) into a single `EntropyIo` pool.
    pub fn pool_margin_snapshots(&self) -> Vec<(VenueId, f64, f64, f64)> {
        let mut out = Vec::new();
        for &v in &[
            VenueId::EntropyIo,
            VenueId::Arcus,
            VenueId::LighterMain,
            VenueId::LighterRh,
            VenueId::PopDex,
            VenueId::Bulk,
            VenueId::Backpack,
            VenueId::Ondo,
        ] {
            let eq = if v == VenueId::EntropyIo {
                let e_io = self.accounts.get(&VenueId::EntropyIo).map(|a| a.equity_usd).unwrap_or(0.0);
                let e_hl = self.accounts.get(&VenueId::HlMain).map(|a| a.equity_usd).unwrap_or(0.0);
                let e_xyz = self.accounts.get(&VenueId::HlXyz).map(|a| a.equity_usd).unwrap_or(0.0);
                e_io + e_hl + e_xyz
            } else {
                self.accounts.get(&v).map(|a| a.equity_usd).unwrap_or(0.0)
            };
            if eq < 10.0 {
                continue;
            }
            let free = self.effective_free_collateral(v).unwrap_or(0.0);
            let ratio = self
                .effective_free_margin_ratio(v)
                .unwrap_or_else(|| (free / eq).clamp(0.0, 1.0));
            out.push((v, eq, free, ratio));
        }
        out
    }

    /// Pre-trade gate: can we post an OPENING maker quote on `maker_venue` hedged by `hedge_venue`?
    #[allow(clippy::too_many_arguments)]
    pub fn can_open_maker(
        &self,
        maker_venue: VenueId,
        hedge_venue: VenueId,
        symbol: &str,
        side: Side,
        ref_px: f64,
        quote_notional: f64,
        max_pos_usd: f64,
        hedge_rpm_ok: bool,
        rolling_markout: (usize, f64),
    ) -> Result<(), &'static str> {
        if self.global_halted {
            return Err("global_halted");
        }
        if self.is_ignored_on_venue(maker_venue, symbol)
            || self.is_ignored_on_venue(hedge_venue, symbol)
        {
            return Err("ignored_symbol");
        }
        if self.is_symbol_paused(symbol) {
            return Err("symbol_paused");
        }
        if self.is_venue_circuit_open(maker_venue) || self.is_venue_circuit_open(hedge_venue) {
            return Err("venue_circuit_open");
        }
        if !hedge_rpm_ok {
            return Err("hedge_rate_limit_reserve");
        }
        // Check toxic markout circuit breaker
        if rolling_markout.0 >= self.cfg.markout_min_fills
            && rolling_markout.1 < self.cfg.markout_halt_bps
        {
            return Err("negative_markout_breaker");
        }
        // Check free margin ratio on both legs (unifying HlMain + EntropyIo collateral!)
        for v in [maker_venue, hedge_venue] {
            if let Some(ratio) = self.effective_free_margin_ratio(v) {
                if ratio < self.cfg.min_free_margin_ratio {
                    return Err("low_free_margin");
                }
            }
        }
        // Check per-symbol headroom on BOTH maker leg and hedge leg
        let m_pos = self.position(maker_venue, symbol);
        let h_pos = self.position(hedge_venue, symbol);
        let next_m_usd = (m_pos * ref_px + quote_notional * side.sign()).abs();
        let next_h_usd = (h_pos * ref_px - quote_notional * side.sign()).abs();
        if next_m_usd > max_pos_usd || next_h_usd > max_pos_usd {
            return Err("position_cap");
        }
        Ok(())
    }

    /// Level-4 global health check: daily stop-loss & sustained unhedged global exposure.
    pub fn check_global_breakers<F>(&mut self, tracked_symbols: &[String], lookup_mid: F) -> Option<String>
    where
        F: Fn(&str) -> Option<f64>,
    {
        if self.global_halted {
            return self.halt_reason.clone();
        }
        // 1. Daily stop-loss check (require >=10s persistence so a transient REST glitch never false-halts!)
        let now = now_us();
        let pnl = self.daily_pnl();
        if self.cfg.daily_loss_limit_usd > 0.0 && pnl <= -self.cfg.daily_loss_limit_usd {
            let since = *self.daily_loss_breach_since_us.get_or_insert(now);
            if now - since >= 10_000_000 {
                let reason = format!(
                    "LEVEL-4 HALT: daily loss ${:.2} breached limit -${:.2} (>10s sustained)",
                    pnl, self.cfg.daily_loss_limit_usd
                );
                self.global_halted = true;
                self.halt_reason = Some(reason.clone());
                return Some(reason);
            }
        } else {
            self.daily_loss_breach_since_us = None;
        }

        // 2. Sustained unhedged exposure check (> 10s above global cap)
        let mut global_exp_usd = 0.0;
        for sym in tracked_symbols {
            if self.is_ignored(sym) {
                continue;
            }
            if let Some(mid) = lookup_mid(sym) {
                global_exp_usd += self.net_delta(sym).abs() * mid;
            }
        }
        if global_exp_usd > self.cfg.max_global_exposure_usd {
            let since = *self.exposure_breach_since_us.get_or_insert(now);
            if now - since > 10_000_000 {
                let reason = format!(
                    "LEVEL-4 HALT: global unhedged exposure ${:.2} > ${:.2} for >10s",
                    global_exp_usd, self.cfg.max_global_exposure_usd
                );
                self.global_halted = true;
                self.halt_reason = Some(reason.clone());
                return Some(reason);
            }
        } else {
            self.exposure_breach_since_us = None;
        }
        None
    }

    /// Build a live snapshot of global unhedged exposure, top contributing symbols,
    /// daily PnL vs stop-loss limit, open Level-3 venue circuits, and Level-2 paused symbols.
    pub fn build_health_snapshot<F>(
        &self,
        tracked_symbols: &[String],
        lookup_mid: F,
    ) -> arb_telemetry::RiskHealthSnapshot
    where
        F: Fn(&str) -> Option<f64>,
    {
        let now = now_us();
        let mut global_exp_usd = 0.0;
        let mut per_sym: Vec<(String, f64)> = Vec::new();
        for sym in tracked_symbols {
            if self.is_ignored(sym) {
                continue;
            }
            if let Some(mid) = lookup_mid(sym) {
                let exp = self.net_delta(sym).abs() * mid;
                if exp.is_finite() {
                    global_exp_usd += exp;
                    if exp >= 0.5 {
                        per_sym.push((sym.clone(), (exp * 100.0).round() / 100.0));
                    }
                }
            }
        }
        per_sym.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        per_sym.truncate(8);

        let mut venue_circuits_open: Vec<String> = self
            .venue_circuit_open
            .iter()
            .map(|v| v.to_string())
            .collect();
        venue_circuits_open.sort();

        let mut paused_symbols: Vec<(String, i64)> = self
            .symbol_paused_until_us
            .iter()
            .filter_map(|(sym, &until)| {
                let rem_s = (until - now) / 1_000_000;
                if rem_s > 0 {
                    Some((sym.clone(), rem_s))
                } else {
                    None
                }
            })
            .collect();
        paused_symbols.sort_by(|a, b| b.1.cmp(&a.1));

        arb_telemetry::RiskHealthSnapshot {
            global_unhedged_exposure_usd: (global_exp_usd * 100.0).round() / 100.0,
            max_global_exposure_usd: self.cfg.max_global_exposure_usd,
            top_unhedged_symbols: per_sym,
            daily_pnl_usd: (self.daily_pnl() * 100.0).round() / 100.0,
            daily_loss_limit_usd: self.cfg.daily_loss_limit_usd,
            venue_circuits_open,
            paused_symbols,
            updated_ts_us: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_breaker_uses_the_same_restart_adjusted_pnl_as_health() {
        let cfg = toml::from_str::<RiskConfig>("daily_loss_limit_usd = 35.0").unwrap();
        let mut rm = RiskManager::new(cfg, vec![]);
        rm.accounts.insert(VenueId::Arcus, VenueAccountState {
            isolated_equity_usd: 714.0,
            start_equity_usd: Some(714.0),
            ..Default::default()
        });
        let basis = serde_json::from_str(r#"{"date":"2026-12-26","open_venues":{"arcus":650},
            "venue_deposits":{"arcus":100}}"#).unwrap();
        rm.refresh_day("2026-12-26".into(), Some(basis));
        assert_eq!(rm.total_pnl_delta_usd(), 0.0);
        assert_eq!(rm.build_health_snapshot(&[], |_| None).daily_pnl_usd, -36.0);
        assert!(rm.check_global_breakers(&[], |_| None).is_none());
        rm.daily_loss_breach_since_us = Some(now_us() - 11_000_000);
        assert!(rm.check_global_breakers(&[], |_| None).is_some());
        assert!(rm.global_halted);
    }

    #[test]
    fn test_risk_breakers_and_triangle_inventory() {
        let cfg = toml::from_str::<RiskConfig>("").unwrap();
        let mut rm = RiskManager::new(cfg, vec!["NEAR".into()]);
        assert!(rm.is_ignored("near"));

        // Triangle netting: +10 on Arcus, -10 on Entropy => usdc_maker_inventory = 0, net_delta = 0!
        rm.apply_fill(VenueId::Arcus, "MU", Side::Buy, 10.0);
        rm.apply_fill(VenueId::EntropyIo, "MU", Side::Sell, 10.0);
        assert!((rm.usdc_maker_inventory("MU")).abs() < 1e-9);
        assert!((rm.net_delta("MU")).abs() < 1e-9);
        assert!(rm.last_fill_ts(VenueId::Arcus, "MU") > 0);
        assert!(rm.symbol_last_fill_ts("MU") >= rm.last_fill_ts(VenueId::Arcus, "MU"));
        assert_eq!(rm.last_fill_ts(VenueId::HlMain, "MU"), 0);

        // Carry HL + Lighter immediate apply_fill clears net_delta in 0ms (prevents 15s phantom exposure halt!)
        rm.apply_fill(VenueId::HlMain, "ONDO", Side::Buy, 2782.0);
        rm.apply_fill(VenueId::LighterMain, "ONDO", Side::Sell, 2782.0);
        assert!((rm.net_delta("ONDO")).abs() < 1e-9);

        // Live health snapshot reports unhedged exposure, top symbols, open venue circuits, and paused symbols
        rm.apply_fill(VenueId::HlMain, "CC", Side::Sell, 3780.0);
        rm.set_venue_circuit(VenueId::Arcus, true);
        rm.pause_symbol("CC", 300);
        let tracked = vec!["ONDO".into(), "CC".into()];
        let snap = rm.build_health_snapshot(&tracked, |s| match s {
            "ONDO" => Some(0.16),
            "CC" => Some(0.08),
            _ => None,
        });
        assert!((snap.global_unhedged_exposure_usd - 302.4).abs() < 0.05);
        assert_eq!(snap.top_unhedged_symbols.len(), 1);
        assert_eq!(snap.top_unhedged_symbols[0].0, "CC");
        assert_eq!(snap.venue_circuits_open, vec!["arcus".to_string()]);
        assert_eq!(snap.paused_symbols.len(), 1);
        assert_eq!(snap.paused_symbols[0].0, "CC");
        assert!(snap.paused_symbols[0].1 > 250);
        rm.set_venue_circuit(VenueId::Arcus, false);

        // Negative markout breaker blocks opening
        let res = rm.can_open_maker(
            VenueId::Arcus,
            VenueId::LighterRh,
            "MU",
            Side::Buy,
            100.0,
            40.0,
            200.0,
            true,
            (20, -6.0),
        );
        assert_eq!(res, Err("negative_markout_breaker"));

        // Consecutive hedge failures trigger Level-2 symbol pause
        assert!(!rm.record_hedge_result("MU", false));
        assert!(!rm.record_hedge_result("MU", false));
        assert!(rm.record_hedge_result("MU", false));
        assert!(rm.is_symbol_paused("MU"));
    }

    #[test]
    fn test_hl_unified_equity_invariance_and_carry_risk() {
        let cfg = toml::from_str::<RiskConfig>("min_free_margin_ratio = 0.28").unwrap();
        let mut rm = RiskManager::new(cfg, vec!["NEAR".into()]);
        let tracked = vec!["XMR".to_string()];

        // Initial boot: EntropyIo holds unified spot ($765), HlMain starts at $0 equity but sees $765 free
        let snap_io_0 = AccountSnapshot {
            venue: Some(VenueId::EntropyIo),
            equity_usd: 765.0,
            free_collateral_usd: 765.0,
            margin_used_usd: 0.0,
            positions: vec![],
            ts_us: now_us(),
        };
        let snap_hl_0 = AccountSnapshot {
            venue: Some(VenueId::HlMain),
            equity_usd: 0.0,
            free_collateral_usd: 765.0,
            margin_used_usd: 0.0,
            positions: vec![],
            ts_us: now_us(),
        };
        let snap_lrh_0 = AccountSnapshot {
            venue: Some(VenueId::LighterRh),
            equity_usd: 420.0,
            free_collateral_usd: 400.0,
            margin_used_usd: 20.0,
            positions: vec![],
            ts_us: now_us(),
        };
        rm.adopt_snapshot(&snap_io_0, 5, &tracked);
        rm.adopt_snapshot(&snap_hl_0, 5, &tracked);
        rm.adopt_snapshot(&snap_lrh_0, 5, &tracked);
        assert!((rm.total_equity_usd() - 1185.0).abs() < 1e-6);
        assert!(rm.total_pnl_delta_usd().abs() < 1e-6);
        // HlMain with $0 local equity MUST still pass can_open_carry using unified $765 free pool!
        assert!(rm
            .can_open_carry(VenueId::HlMain, VenueId::LighterRh, "XMR", 180.0, true)
            .is_ok());

        // After opening a $180 XMR carry (5x -> $36 margin shifts from Spot to HlMain):
        // EntropyIo equity drops $765 -> $729, HlMain rises $0 -> $36 => total & PnL delta strictly invariant!
        let snap_io_1 = AccountSnapshot {
            equity_usd: 729.0,
            free_collateral_usd: 729.0,
            ..snap_io_0
        };
        let snap_hl_1 = AccountSnapshot {
            equity_usd: 36.0,
            free_collateral_usd: 729.0,
            margin_used_usd: 36.0,
            ..snap_hl_0
        };
        rm.adopt_snapshot(&snap_io_1, 5, &tracked);
        rm.adopt_snapshot(&snap_hl_1, 5, &tracked);
        assert!((rm.total_equity_usd() - 1185.0).abs() < 1e-6);
        assert!(rm.total_pnl_delta_usd().abs() < 1e-6);

        // Net delta includes HlMain
        rm.apply_fill(VenueId::HlMain, "XMR", Side::Sell, 0.5);
        rm.apply_fill(VenueId::LighterRh, "XMR", Side::Buy, 0.5);
        assert!(rm.net_delta("XMR").abs() < 1e-9);
    }

    #[test]
    fn test_shared_account_pnl_isolation_across_vol_lifecycle() {
        use arb_core::VenuePosition;

        let cfg = toml::from_str::<RiskConfig>(
            "min_free_margin_ratio = 0.28\ndaily_loss_limit_usd = 25.0",
        )
        .unwrap();
        let mut rm = RiskManager::new(cfg, vec!["ETH".into(), "SOL".into()]);
        let tracked = vec!["AAVE".to_string()];

        // t=0: Arcus starts at $650 with no vol positions
        let snap0 = AccountSnapshot {
            venue: Some(VenueId::Arcus),
            equity_usd: 650.0,
            free_collateral_usd: 550.0,
            margin_used_usd: 100.0,
            positions: vec![],
            ts_us: now_us(),
        };
        rm.adopt_snapshot(&snap0, 5, &tracked);
        assert!((rm.total_equity_usd() - 650.0).abs() < 1e-9);
        assert!(rm.total_pnl_delta_usd().abs() < 1e-9);

        // t=1: vol-bot opens ETH short on Arcus (pays -$0.08 fee) and ETH rallies causing -$30 uPnL on Arcus
        // Raw Arcus equity drops $650 -> $619.92 (would breach -$25 daily_loss_limit without isolation!)
        let mut ext = HashMap::new();
        ext.insert(VenueId::Arcus, -0.08);
        rm.set_external_realized_cashflows(ext);
        let snap1 = AccountSnapshot {
            venue: Some(VenueId::Arcus),
            equity_usd: 619.92,
            free_collateral_usd: 470.0,
            margin_used_usd: 149.92,
            positions: vec![VenuePosition {
                symbol: "ETH".into(),
                size: -0.15,
                entry_px: Some(1350.0),
                unrealized_pnl: Some(-30.0),
                liq_px: None,
            }],
            ts_us: now_us(),
        };
        rm.adopt_snapshot(&snap1, 5, &tracked);
        assert!((rm.total_equity_usd() - 650.0).abs() < 1e-6);
        assert!(rm.total_pnl_delta_usd().abs() < 1e-6);
        assert!((rm.total_raw_equity_usd() - 619.92).abs() < 1e-6);
        assert!((rm.total_external_offset_usd() - (-30.08)).abs() < 1e-6);
        // Real free margin ratio still uses raw exchange equity (470 / 619.92)
        let fmr = rm.effective_free_margin_ratio(VenueId::Arcus).unwrap();
        assert!((fmr - (470.0 / 619.92)).abs() < 1e-6);
        // Level-4 breaker MUST NOT trip!
        assert!(rm.check_global_breakers(&tracked, |_| Some(100.0)).is_none());
        // Ignored ETH position MUST NOT pollute arb net_delta!
        assert!(rm.net_delta("ETH").abs() < 1e-9);

        // t=2: vol-bot closes ETH short on Arcus realizing -$30 price PnL + -$0.08 exit fee (total -$30.16)
        // Foreign uPnL returns to $0, raw equity stays $619.84 -> isolated arb equity STILL $650.00!
        let mut ext2 = HashMap::new();
        ext2.insert(VenueId::Arcus, -30.16);
        rm.set_external_realized_cashflows(ext2);
        let snap2 = AccountSnapshot {
            venue: Some(VenueId::Arcus),
            equity_usd: 619.84,
            free_collateral_usd: 519.84,
            margin_used_usd: 100.0,
            positions: vec![],
            ts_us: now_us(),
        };
        rm.adopt_snapshot(&snap2, 5, &tracked);
        assert!((rm.total_equity_usd() - 650.0).abs() < 1e-6);
        assert!(rm.total_pnl_delta_usd().abs() < 1e-6);
    }

    #[test]
    fn test_venue_scoped_ignored_symbols_unlock_bulk_hl_while_isolating_vol() {
        use arb_core::VenuePosition;

        let cfg = toml::from_str::<RiskConfig>("min_free_margin_ratio = 0.25").unwrap();
        let mut scoped: HashMap<VenueId, HashSet<String>> = HashMap::new();
        scoped.insert(VenueId::PopDex, ["SOL".to_string()].into_iter().collect());
        scoped.insert(VenueId::Arcus, ["SOL".to_string()].into_iter().collect());
        let mut rm = RiskManager::new(cfg, vec!["SPY".into()]).with_ignored_venue_symbols(scoped);

        assert!(rm.is_ignored_on_venue(VenueId::PopDex, "SOL"));
        assert!(rm.is_ignored_on_venue(VenueId::Arcus, "SOL"));
        assert!(!rm.is_ignored_on_venue(VenueId::Bulk, "SOL"));
        assert!(!rm.is_ignored_on_venue(VenueId::HlMain, "SOL"));
        assert!(rm.is_ignored_on_venue(VenueId::Bulk, "SPY"));

        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::PopDex),
                equity_usd: 800.0,
                free_collateral_usd: 700.0,
                margin_used_usd: 100.0,
                positions: vec![VenuePosition {
                    symbol: "SOL".into(),
                    size: 5.0,
                    entry_px: Some(60.0),
                    unrealized_pnl: Some(-12.0),
                    liq_px: None,
                }],
                ts_us: now_us(),
            },
            5,
            &["SOL".into()],
        );
        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::Bulk),
                equity_usd: 850.0,
                free_collateral_usd: 800.0,
                margin_used_usd: 50.0,
                positions: vec![VenuePosition {
                    symbol: "SOL".into(),
                    size: -3.0,
                    entry_px: Some(60.0),
                    unrealized_pnl: Some(1.0),
                    liq_px: None,
                }],
                ts_us: now_us(),
            },
            5,
            &["SOL".into()],
        );
        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::HlMain),
                equity_usd: 1000.0,
                free_collateral_usd: 800.0,
                margin_used_usd: 200.0,
                positions: vec![VenuePosition {
                    symbol: "SOL".into(),
                    size: 3.0,
                    entry_px: Some(60.0),
                    unrealized_pnl: Some(-1.0),
                    liq_px: None,
                }],
                ts_us: now_us(),
            },
            5,
            &["SOL".into()],
        );
        assert_eq!(rm.position(VenueId::PopDex, "SOL"), 0.0);
        assert_eq!(rm.position(VenueId::Bulk, "SOL"), -3.0);
        assert_eq!(rm.position(VenueId::HlMain, "SOL"), 3.0);
        assert!(rm.net_delta("SOL").abs() < 1e-9);
        assert!(rm.can_open_carry(VenueId::Bulk, VenueId::HlMain, "SOL", 200.0, true).is_ok());
        assert_eq!(
            rm.can_open_carry(VenueId::PopDex, VenueId::HlMain, "SOL", 200.0, true),
            Err("ignored_symbol")
        );
    }

    #[test]
    fn test_high_imr_lighter_rh_cashcat_prevents_post_open_margin_breach() {
        // Reproduces 2026-12-23 23:21 CST CASHCAT incident:
        // Lighter-RH had $625 equity, 40% free ($250), and default_imf = 5000 (50% IMR / 2x).
        // Opening $280.5 with hardcoded 20% IMR fooled the gate, then dropped real free margin to 17.4% (<22% guard!).
        let cfg = toml::from_str::<RiskConfig>("min_free_margin_ratio = 0.35").unwrap();
        let mut rm = RiskManager::new(cfg, vec![]);
        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::Arcus),
                equity_usd: 740.0,
                free_collateral_usd: 520.0,
                margin_used_usd: 220.0,
                positions: vec![],
                ts_us: now_us(),
            },
            5,
            &[],
        );
        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::LighterRh),
                equity_usd: 625.0,
                free_collateral_usd: 250.0, // 40% free
                margin_used_usd: 375.0,
                positions: vec![],
                ts_us: now_us(),
            },
            5,
            &[],
        );

        let arc_im = effective_initial_margin_rate(VenueId::Arcus, Some(5.0));
        let lrh_im = effective_initial_margin_rate(VenueId::LighterRh, Some(2.0));
        let hl_im = effective_initial_margin_rate(VenueId::HlMain, Some(10.0));
        let lm_cat_im = effective_initial_margin_rate(VenueId::LighterMain, Some(3.0));
        assert!((arc_im - 0.20).abs() < 1e-6);
        assert!((lrh_im - 0.50).abs() < 1e-6);
        assert!((hl_im - (1.0 / 3.0)).abs() < 1e-6);
        assert!((lm_cat_im - (1.0 / 3.0)).abs() < 1e-6);

        // Full $280.5 MUST be rejected on Lighter-RH's real 50% IMR!
        assert_eq!(
            rm.can_open_carry_with_imr(
                VenueId::Arcus,
                VenueId::LighterRh,
                "CASHCAT",
                280.5,
                true,
                arc_im,
                lrh_im
            ),
            Err("low_post_open_free_margin")
        );

        // Scaled notional caps cleanly at $120 so post-open free margin stays (250 - 60)/625 = 30.4% >= 30%!
        let safe_ntl = rm.max_safe_carry_notional_with_imr(
            VenueId::Arcus,
            VenueId::LighterRh,
            280.5,
            100.0,
            arc_im,
            lrh_im,
        );
        assert_eq!(safe_ntl, 120.0);
        assert!(rm
            .can_open_carry_with_imr(
                VenueId::Arcus,
                VenueId::LighterRh,
                "CASHCAT",
                safe_ntl,
                true,
                arc_im,
                lrh_im
            )
            .is_ok());
    }

    #[test]
    fn test_hl_xyz_entropy_io_same_pool_combined_margin() {
        let cfg = toml::from_str::<RiskConfig>("min_free_margin_ratio = 0.30").unwrap();
        let mut rm = RiskManager::new(cfg, vec![]);

        // Unified HL account: main=$700 + io=$400 (with spot) + xyz=$100 = $1200 total, $480 free (40%)
        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::HlMain),
                equity_usd: 700.0,
                free_collateral_usd: 480.0,
                margin_used_usd: 220.0,
                positions: vec![],
                ts_us: now_us(),
            },
            5,
            &[],
        );
        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::EntropyIo),
                equity_usd: 400.0,
                free_collateral_usd: 480.0,
                margin_used_usd: 50.0,
                positions: vec![],
                ts_us: now_us(),
            },
            5,
            &[],
        );
        rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::HlXyz),
                equity_usd: 100.0,
                free_collateral_usd: 480.0,
                margin_used_usd: 0.0,
                positions: vec![],
                ts_us: now_us(),
            },
            5,
            &[],
        );

        assert!((rm.effective_equity_usd(VenueId::HlXyz).unwrap() - 1200.0).abs() < 1e-6);
        assert!((rm.effective_free_margin_ratio(VenueId::HlXyz).unwrap() - 0.40).abs() < 1e-6);

        let im = effective_initial_margin_rate(VenueId::HlXyz, Some(10.0)); // 1/3
        // Single-leg HL would allow $540, but BOTH legs (HlXyz + EntropyIo) consume 2/3 combined IMR!
        // Post-open floor 25% -> max margin budget = 480 - 0.25*1200 = $180 -> max per-leg = $180 / (2/3) = $270!
        assert_eq!(
            rm.can_open_carry_with_imr(VenueId::EntropyIo, VenueId::HlXyz, "NVDA", 350.0, true, im, im),
            Err("low_post_open_free_margin")
        );
        let safe = rm.max_safe_carry_notional_with_imr(
            VenueId::EntropyIo,
            VenueId::HlXyz,
            450.0,
            100.0,
            im,
            im,
        );
        assert!(safe >= 250.0 && safe <= 270.0, "safe={safe}");
        assert!(rm
            .can_open_carry_with_imr(VenueId::EntropyIo, VenueId::HlXyz, "NVDA", safe, true, im, im)
            .is_ok());

        // Both SOXL legs use 2x isolated margin in one pool. A $220 top-up
        // requires $220, exceeding the $180 budget despite fitting at 3x.
        let iso_im = effective_initial_margin_rate(VenueId::HlXyz, Some(2.0));
        assert_eq!(
            rm.can_open_carry_with_imr(
                VenueId::EntropyIo, VenueId::HlXyz, "SOXL", 220.0, true, iso_im, iso_im,
            ),
            Err("low_post_open_free_margin")
        );
    }

    #[test]
    fn single_transient_empty_snapshot_does_not_wipe_venue_or_trip_level4_halt() {
        use arb_core::VenuePosition;

        // Reproduces 2026-12-30 12:24:48 CST PopDEX incident:
        // 4 hedged PopDEX Carry legs (~$1,546) transiently vanished in one empty snapshot.
        let cfg = toml::from_str::<RiskConfig>("max_global_exposure_usd = 700.0").unwrap();
        let mut rm = RiskManager::new(cfg, vec![]);
        let tracked = vec!["CRWV".into(), "MU".into(), "AAVE".into(), "KIOXIA".into()];
        let t0 = now_us();

        let popdex_full = AccountSnapshot {
            venue: Some(VenueId::PopDex),
            equity_usd: 758.65,
            free_collateral_usd: 620.0,
            margin_used_usd: 138.65,
            positions: vec![
                VenuePosition { symbol: "CRWV".into(), size: -7.62, entry_px: Some(59.0), unrealized_pnl: Some(15.0), liq_px: Some(120.0) },
                VenuePosition { symbol: "MU".into(), size: -0.558, entry_px: Some(748.0), unrealized_pnl: Some(10.0), liq_px: Some(1500.0) },
                VenuePosition { symbol: "AAVE".into(), size: 4.2, entry_px: Some(95.0), unrealized_pnl: Some(-5.0), liq_px: Some(40.0) },
                VenuePosition { symbol: "KIOXIA".into(), size: -6.22, entry_px: Some(52.0), unrealized_pnl: Some(-10.0), liq_px: Some(110.0) },
            ],
            ts_us: t0,
        };
        let counter_full = AccountSnapshot {
            venue: Some(VenueId::Arcus),
            equity_usd: 1000.0,
            free_collateral_usd: 700.0,
            margin_used_usd: 300.0,
            positions: vec![
                VenuePosition { symbol: "CRWV".into(), size: 7.62, entry_px: Some(59.0), unrealized_pnl: Some(-15.0), liq_px: None },
                VenuePosition { symbol: "MU".into(), size: 0.558, entry_px: Some(748.0), unrealized_pnl: Some(-10.0), liq_px: None },
                VenuePosition { symbol: "AAVE".into(), size: -4.2, entry_px: Some(95.0), unrealized_pnl: Some(5.0), liq_px: None },
                VenuePosition { symbol: "KIOXIA".into(), size: 6.22, entry_px: Some(52.0), unrealized_pnl: Some(10.0), liq_px: None },
            ],
            ts_us: t0,
        };
        assert!(!rm.adopt_snapshot(&popdex_full, 5, &tracked));
        assert!(!rm.adopt_snapshot(&counter_full, 5, &tracked));

        let mid = |s: &str| match s {
            "CRWV" => Some(56.5),
            "MU" => Some(713.6),
            "AAVE" => Some(90.0),
            "KIOXIA" => Some(54.6),
            _ => None,
        };

        // Strike 1: transient empty snapshot on PopDEX MUST be deferred (preserve prior positions!)
        let popdex_empty = AccountSnapshot {
            venue: Some(VenueId::PopDex),
            equity_usd: 758.65,
            free_collateral_usd: 620.0,
            margin_used_usd: 138.65,
            positions: vec![],
            ts_us: t0 + 15_000_000,
        };
        assert!(rm.adopt_snapshot(&popdex_empty, 5, &tracked));
        assert!((rm.position(VenueId::PopDex, "CRWV") - (-7.62)).abs() < 1e-9);
        assert!(rm.net_delta("CRWV").abs() < 1e-9);
        assert_eq!(rm.accounts.get(&VenueId::PopDex).unwrap().last_sync_us, t0);
        assert!(rm.check_global_breakers(&tracked, mid).is_none());
        assert!(!rm.global_halted);

        // Recovery fetch restores positions -> resets streak cleanly!
        let popdex_recovered = AccountSnapshot {
            ts_us: t0 + 16_000_000,
            ..popdex_full.clone()
        };
        assert!(!rm.adopt_snapshot(&popdex_recovered, 5, &tracked));
        assert_eq!(rm.accounts.get(&VenueId::PopDex).unwrap().last_sync_us, t0 + 16_000_000);

        // Real liquidation / external close: 2 consecutive empty snapshots DO wipe positions!
        assert!(rm.adopt_snapshot(&popdex_empty, 5, &tracked));
        assert!((rm.position(VenueId::PopDex, "CRWV") - (-7.62)).abs() < 1e-9);
        let popdex_empty_confirm = AccountSnapshot {
            ts_us: t0 + 17_000_000,
            ..popdex_empty
        };
        assert!(!rm.adopt_snapshot(&popdex_empty_confirm, 5, &tracked));
        assert!(rm.position(VenueId::PopDex, "CRWV").abs() < 1e-9);
        assert!(rm.position(VenueId::PopDex, "MU").abs() < 1e-9);
        assert_eq!(rm.accounts.get(&VenueId::PopDex).unwrap().last_sync_us, t0 + 17_000_000);
    }

    #[test]
    fn local_close_then_empty_snapshot_is_adopted_immediately() {
        use arb_core::VenuePosition;

        let cfg = toml::from_str::<RiskConfig>("").unwrap();
        let mut rm = RiskManager::new(cfg, vec![]);
        let tracked = vec!["KIOXIA".into()];
        let t0 = now_us();

        assert!(!rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::PopDex),
                equity_usd: 750.0,
                free_collateral_usd: 650.0,
                margin_used_usd: 100.0,
                positions: vec![VenuePosition {
                    symbol: "KIOXIA".into(),
                    size: -6.22,
                    entry_px: Some(52.0),
                    unrealized_pnl: Some(0.0),
                    liq_px: None,
                }],
                ts_us: t0,
            },
            5,
            &tracked,
        ));

        // Local fill closes position to 0 -> empty snapshot is expected and NOT deferred!
        rm.apply_fill(VenueId::PopDex, "KIOXIA", Side::Buy, 6.22);
        assert!(!rm.adopt_snapshot(
            &AccountSnapshot {
                venue: Some(VenueId::PopDex),
                equity_usd: 750.0,
                free_collateral_usd: 750.0,
                margin_used_usd: 0.0,
                positions: vec![],
                ts_us: t0 + 10_000_000,
            },
            5,
            &tracked,
        ));
    }
}
