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
            + self.position(VenueId::LighterRh, symbol)
            + self.position(VenueId::LighterMain, symbol)
            + self.position(VenueId::PopDex, symbol)
            + self.position(VenueId::Bulk, symbol)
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
            VenueId::LighterRh,
            VenueId::LighterMain,
            VenueId::PopDex,
            VenueId::Bulk,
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

    /// Update per-venue cumulative realized cashflows from co-located `perp-vol-rs` ledger
    /// so shared-account vol fees, realized price PnL, and funding never pollute arb PnL or Level-4 stop-loss.
    pub fn set_external_realized_cashflows(&mut self, map: HashMap<VenueId, f64>) {
        self.external_realized_cashflows = map;
    }

    /// Adopt authoritative on-chain snapshot (respecting post-trade grace window).
    pub fn adopt_snapshot(&mut self, snap: &AccountSnapshot, grace_sec: u64, tracked_symbols: &[String]) {
        let Some(venue) = snap.venue else {
            return;
        };
        let now = now_us();
        let grace_us = (grace_sec as i64) * 1_000_000;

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

    /// Effective free margin ratio for a venue, unifying `HlMain` + `EntropyIo` collateral.
    pub fn effective_free_margin_ratio(&self, venue: VenueId) -> Option<f64> {
        if matches!(venue, VenueId::HlMain | VenueId::EntropyIo) {
            let hl_m = self.accounts.get(&VenueId::HlMain);
            let hl_i = self.accounts.get(&VenueId::EntropyIo);
            if hl_m.is_none() && hl_i.is_none() {
                return None;
            }
            let total_eq = hl_m.map(|a| a.equity_usd).unwrap_or(0.0)
                + hl_i.map(|a| a.equity_usd).unwrap_or(0.0);
            let free = hl_m
                .map(|a| a.free_collateral_usd)
                .unwrap_or(0.0)
                .max(hl_i.map(|a| a.free_collateral_usd).unwrap_or(0.0));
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

    /// Effective available free collateral (USD) for a venue, unifying `HlMain` + `EntropyIo`.
    pub fn effective_free_collateral(&self, venue: VenueId) -> Option<f64> {
        if matches!(venue, VenueId::HlMain | VenueId::EntropyIo) {
            let hl_m = self.accounts.get(&VenueId::HlMain);
            let hl_i = self.accounts.get(&VenueId::EntropyIo);
            if hl_m.is_none() && hl_i.is_none() {
                return None;
            }
            return Some(
                hl_m.map(|a| a.free_collateral_usd)
                    .unwrap_or(0.0)
                    .max(hl_i.map(|a| a.free_collateral_usd).unwrap_or(0.0)),
            );
        }
        self.accounts.get(&venue).map(|a| a.free_collateral_usd)
    }

    /// Pre-trade gate for Mode A Funding Carry: verifies breakers, free margin ratio, and collateral headroom.
    pub fn can_open_carry(
        &self,
        short_venue: VenueId,
        long_venue: VenueId,
        symbol: &str,
        notional_usd: f64,
        lrh_rpm_ok: bool,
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
        // AND >= notional / 2.5 free collateral per leg.
        let req_free = (notional_usd / 2.5).max(35.0);
        let min_post_ratio = (self.cfg.min_free_margin_ratio - 0.05).max(0.20);
        for v in [short_venue, long_venue] {
            let im_rate = 0.20;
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
    /// free collateral and post-open free margin floor. Returns `0.0` if below `min_notional`.
    pub fn max_safe_carry_notional(
        &self,
        short_venue: VenueId,
        long_venue: VenueId,
        desired_notional: f64,
        min_notional: f64,
    ) -> f64 {
        if desired_notional <= 0.0 || min_notional <= 0.0 {
            return 0.0;
        }
        let min_post_ratio = (self.cfg.min_free_margin_ratio - 0.05).max(0.20);
        let mut cap = desired_notional;
        for v in [short_venue, long_venue] {
            if let Some(ratio) = self.effective_free_margin_ratio(v) {
                if ratio < self.cfg.min_free_margin_ratio {
                    return 0.0;
                }
                if let Some(free) = self.effective_free_collateral(v) {
                    // Constraint 1: free >= notional / 2.5 => notional <= free * 2.5
                    let cap_free = free * 2.5;
                    // Constraint 2: (free - im_rate * notional) / eq >= min_post_ratio
                    let im_rate = 0.20;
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
        ] {
            let eq = if v == VenueId::EntropyIo {
                let e_io = self.accounts.get(&VenueId::EntropyIo).map(|a| a.equity_usd).unwrap_or(0.0);
                let e_hl = self.accounts.get(&VenueId::HlMain).map(|a| a.equity_usd).unwrap_or(0.0);
                e_io + e_hl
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
        let pnl = self.total_pnl_delta_usd();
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
