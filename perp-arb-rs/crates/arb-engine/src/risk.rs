use arb_core::{now_us, AccountSnapshot, RiskConfig, Side, VenueId};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default)]
pub struct VenueAccountState {
    pub equity_usd: f64,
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
    /// (venue, symbol) -> signed base position
    positions: HashMap<(VenueId, String), f64>,
    /// (venue, symbol) -> last local fill timestamp (protects reconcile grace window)
    last_fill_us: HashMap<(VenueId, String), i64>,
    /// Per-venue account equity / free collateral
    pub accounts: HashMap<VenueId, VenueAccountState>,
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
            positions: HashMap::new(),
            last_fill_us: HashMap::new(),
            accounts: HashMap::new(),
            hedge_failures: HashMap::new(),
            symbol_paused_until_us: HashMap::new(),
            venue_circuit_open: HashSet::new(),
            global_halted: false,
            halt_reason: None,
            exposure_breach_since_us: None,
            daily_loss_breach_since_us: None,
        }
    }

    pub fn is_ignored(&self, symbol: &str) -> bool {
        self.ignored_symbols.contains(&symbol.to_uppercase())
    }

    pub fn position(&self, venue: VenueId, symbol: &str) -> f64 {
        *self.positions.get(&(venue, symbol.to_string())).unwrap_or(&0.0)
    }

    /// Total signed USDC-side maker inventory across Arcus + Entropy (for triangle self-netting!)
    pub fn usdc_maker_inventory(&self, symbol: &str) -> f64 {
        self.position(VenueId::Arcus, symbol) + self.position(VenueId::EntropyIo, symbol)
    }

    /// Net unhedged base delta across all 3 trading venues for a symbol.
    pub fn net_delta(&self, symbol: &str) -> f64 {
        self.position(VenueId::Arcus, symbol)
            + self.position(VenueId::EntropyIo, symbol)
            + self.position(VenueId::LighterRh, symbol)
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

    /// Adopt authoritative on-chain snapshot (respecting post-trade grace window).
    pub fn adopt_snapshot(&mut self, snap: &AccountSnapshot, grace_sec: u64, tracked_symbols: &[String]) {
        let Some(venue) = snap.venue else {
            return;
        };
        let now = now_us();
        let grace_us = (grace_sec as i64) * 1_000_000;

        let acct = self.accounts.entry(venue).or_default();
        acct.equity_usd = snap.equity_usd;
        acct.free_collateral_usd = snap.free_collateral_usd;
        acct.margin_used_usd = snap.margin_used_usd;
        acct.last_sync_us = snap.ts_us;
        if acct.start_equity_usd.is_none() && snap.equity_usd > 0.0 {
            acct.start_equity_usd = Some(snap.equity_usd);
        }

        let mut seen: HashMap<String, f64> = HashMap::new();
        for p in &snap.positions {
            if self.is_ignored(&p.symbol) {
                continue;
            }
            seen.insert(p.symbol.clone(), p.size);
        }
        for sym in tracked_symbols {
            if self.is_ignored(sym) {
                continue;
            }
            let last_t = *self.last_fill_us.get(&(venue, sym.clone())).unwrap_or(&0);
            if now - last_t <= grace_us {
                continue; // recently filled locally; skip stale chain overwrite
            }
            let chain_pos = *seen.get(sym).unwrap_or(&0.0);
            self.positions.insert((venue, sym.clone()), chain_pos);
        }
    }

    pub fn total_equity_usd(&self) -> f64 {
        self.accounts.values().map(|a| a.equity_usd).sum()
    }

    pub fn total_pnl_delta_usd(&self) -> f64 {
        self.accounts
            .values()
            .filter_map(|a| a.start_equity_usd.map(|s| a.equity_usd - s))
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
        if self.is_ignored(symbol) {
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
        // Check free margin ratio on both legs (if snapshots have loaded)
        for v in [maker_venue, hedge_venue] {
            if let Some(a) = self.accounts.get(&v) {
                if a.equity_usd > 0.0 && a.free_margin_ratio() < self.cfg.min_free_margin_ratio {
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
}
