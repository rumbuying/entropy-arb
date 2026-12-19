use crate::types::{MarketBbo, Side, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

/// Dual-EWMA cross-venue basis tracker: tracks `(primary_mid / hedge_mid - 1) * 1e4` in bps.
#[derive(Debug, Clone)]
pub struct DualEwmaBasis {
    pub fast_bps: f64,
    pub slow_bps: f64,
    pub last_bps: f64,
    pub last_ts_ms: i64,
    pub fast_halflife_sec: f64,
    pub slow_halflife_sec: f64,
    pub samples: u64,
}

impl DualEwmaBasis {
    pub fn new(fast_halflife_sec: f64, slow_halflife_sec: f64) -> Self {
        Self {
            fast_bps: 0.0,
            slow_bps: 0.0,
            last_bps: 0.0,
            last_ts_ms: 0,
            fast_halflife_sec: fast_halflife_sec.max(1.0),
            slow_halflife_sec: slow_halflife_sec.max(10.0),
            samples: 0,
        }
    }

    pub fn update(&mut self, primary_mid: f64, hedge_mid: f64, ts_ms: i64) -> f64 {
        if !(primary_mid > 0.0 && hedge_mid > 0.0) {
            return self.fast_bps;
        }
        let raw = ((primary_mid / hedge_mid) - 1.0) * 10_000.0;
        let clamped = raw.clamp(-150.0, 150.0);
        if self.samples == 0 || self.last_ts_ms <= 0 {
            self.fast_bps = clamped;
            self.slow_bps = clamped;
        } else if self.samples < 10 {
            // Running mean during warmup so a single noisy initial WS snapshot cannot poison slow_bps.
            let n = (self.samples + 1) as f64;
            self.fast_bps += (clamped - self.fast_bps) / n;
            self.slow_bps += (clamped - self.slow_bps) / n;
        } else {
            let dt = ((ts_ms - self.last_ts_ms).max(1) as f64) / 1000.0;
            let a_fast = 1.0 - (-dt * std::f64::consts::LN_2 / self.fast_halflife_sec).exp();
            let a_slow = 1.0 - (-dt * std::f64::consts::LN_2 / self.slow_halflife_sec).exp();
            self.fast_bps += a_fast * (clamped - self.fast_bps);
            self.slow_bps += a_slow * (clamped - self.slow_bps);
        }
        self.last_bps = clamped;
        self.last_ts_ms = ts_ms;
        self.samples += 1;
        self.fast_bps
    }

    /// Persistent cross-venue equilibrium basis `(primary_mid / hedge_mid - 1) * 1e4` in bps.
    /// Returns `Some(eq_bps)` once at least 5 ticks are observed and fresh (`<= 120s`),
    /// blending 70% slow EWMA + 30% fast EWMA clamped to `[-40, +40] bp`.
    pub fn persistent_basis_bps(&self, now_ms: i64) -> Option<f64> {
        if self.samples < 5 || self.last_ts_ms <= 0 || now_ms - self.last_ts_ms > 120_000 {
            return None;
        }
        Some((0.7 * self.slow_bps + 0.3 * self.fast_bps).clamp(-40.0, 40.0))
    }

    /// Instantaneous deviation from slow equilibrium basis (positive = primary rich vs hedge).
    pub fn deviation_bps(&self) -> f64 {
        self.last_bps - self.slow_bps
    }
}

/// Cross-sectional median USDG/USDC FX tracker for Lighter-RH vs USDC venues.
#[derive(Debug, Default)]
pub struct UsdgFxTracker {
    samples: HashMap<String, (f64, i64)>,
}

impl UsdgFxTracker {
    pub fn update(&mut self, symbol: &str, usdc_mid: f64, usdg_mid: f64, ts_ms: i64) {
        if usdc_mid > 0.0 && usdg_mid > 0.0 {
            let bps = ((usdc_mid / usdg_mid) - 1.0) * 10_000.0;
            if bps.abs() <= 100.0 {
                self.samples.insert(symbol.to_string(), (bps, ts_ms));
            }
        }
    }

    /// Returns median `(usdc / usdg - 1) * 1e4` clamped to `[-50, +50] bp` once >= 3 fresh symbols exist.
    pub fn stable_fx_bps(&self, now_ms: i64) -> f64 {
        let mut vals: Vec<f64> = self
            .samples
            .values()
            .filter(|(_, ts)| now_ms - *ts <= 60_000)
            .map(|(v, _)| *v)
            .collect();
        if vals.len() < 3 {
            return 0.0;
        }
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mid = vals.len() / 2;
        let med = if vals.len() % 2 == 1 {
            vals[mid]
        } else {
            0.5 * (vals[mid - 1] + vals[mid])
        };
        med.clamp(-50.0, 50.0)
    }
}

/// High-speed Binance Leader toxic jump detector (250ms rolling window + sticky pull timer).
#[derive(Debug, Clone)]
pub struct ToxicGuard {
    window_ms: i64,
    pull_duration_ms: i64,
    /// symbol -> recent (ts_ms, mid)
    history: HashMap<String, VecDeque<(i64, f64)>>,
    /// (symbol, threatened_side) -> pull_until_ms
    pulled_until: HashMap<(String, Side), i64>,
    /// symbol -> latest short-term realized range vol (bps over 15s)
    short_vol_bps: HashMap<String, f64>,
}

impl ToxicGuard {
    pub fn new(window_ms: i64, pull_duration_ms: i64) -> Self {
        Self {
            window_ms: window_ms.max(50),
            pull_duration_ms: pull_duration_ms.max(500),
            history: HashMap::new(),
            pulled_until: HashMap::new(),
            short_vol_bps: HashMap::new(),
        }
    }

    /// Record a leader mid tick and return the signed move in bps over the rolling window.
    /// Positive move = price jumped UP (Ask quotes are threatened -> pull Sell).
    /// Negative move = price jumped DOWN (Bid quotes are threatened -> pull Buy).
    pub fn on_leader_tick(
        &mut self,
        symbol: &str,
        mid: f64,
        ts_ms: i64,
        jump_threshold_bps: f64,
    ) -> f64 {
        if !(mid > 0.0) {
            return 0.0;
        }
        let q = self.history.entry(symbol.to_string()).or_default();
        q.push_back((ts_ms, mid));
        // Keep up to 15s of ticks for short-term volatility estimation
        while let Some(&(t, _)) = q.front() {
            if ts_ms - t > 15_000 {
                q.pop_front();
            } else {
                break;
            }
        }

        // Compute short-term range vol over 15s
        let mut lo = mid;
        let mut hi = mid;
        let mut ref_mid = mid;
        for &(t, p) in q.iter() {
            if p < lo {
                lo = p;
            }
            if p > hi {
                hi = p;
            }
            if ts_ms - t <= self.window_ms {
                ref_mid = p;
                break;
            }
        }
        if lo > 0.0 {
            let range_bps = (hi - lo) / lo * 10_000.0;
            self.short_vol_bps.insert(symbol.to_string(), range_bps);
        }

        // Find oldest point within window_ms for jump calculation
        let mut window_start_mid = mid;
        for &(t, p) in q.iter() {
            if ts_ms - t <= self.window_ms {
                window_start_mid = p;
                break;
            }
        }
        let move_bps = if window_start_mid > 0.0 {
            (mid / window_start_mid - 1.0) * 10_000.0
        } else {
            0.0
        };

        let _ = ref_mid;
        if move_bps >= jump_threshold_bps {
            // Sharp rally -> resting Sell quotes are toxic!
            self.pulled_until
                .insert((symbol.to_string(), Side::Sell), ts_ms + self.pull_duration_ms);
        } else if move_bps <= -jump_threshold_bps {
            // Sharp drop -> resting Buy quotes are toxic!
            self.pulled_until
                .insert((symbol.to_string(), Side::Buy), ts_ms + self.pull_duration_ms);
        }
        move_bps
    }

    pub fn is_side_toxic(&self, symbol: &str, side: Side, now_ms: i64) -> bool {
        self.pulled_until
            .get(&(symbol.to_string(), side))
            .map(|&until| now_ms < until)
            .unwrap_or(false)
    }

    pub fn short_vol_bps(&self, symbol: &str) -> f64 {
        self.short_vol_bps.get(symbol).copied().unwrap_or(0.0)
    }
}

/// Per-(venue, symbol) 1-second post-fill markout EWMA tracker with idle decay.
/// Negative markout means informed counterparties are adversarially picking off our fills.
#[derive(Debug, Default)]
pub struct MarkoutTracker {
    pending: VecDeque<PendingMarkout>,
    ewma: HashMap<(VenueId, String), (f64, i64, u64)>,
}

#[derive(Debug, Clone)]
struct PendingMarkout {
    venue: VenueId,
    symbol: String,
    side: Side,
    fill_price: f64,
    eval_ts_ms: i64,
    cycle_id: String,
}

#[derive(Debug, Clone)]
pub struct SettledMarkout {
    pub cycle_id: String,
    pub venue: VenueId,
    pub symbol: String,
    pub markout_bps: f64,
}

impl MarkoutTracker {
    pub fn record_fill(
        &mut self,
        cycle_id: String,
        venue: VenueId,
        symbol: String,
        side: Side,
        fill_price: f64,
        ts_ms: i64,
    ) {
        if fill_price > 0.0 {
            self.pending.push_back(PendingMarkout {
                venue,
                symbol,
                side,
                fill_price,
                eval_ts_ms: ts_ms + 1000,
                cycle_id,
            });
        }
    }

    /// Evaluate any pending fills whose 1s horizon has elapsed.
    pub fn settle_due<F>(&mut self, now_ms: i64, mut mid_lookup: F) -> Vec<SettledMarkout>
    where
        F: FnMut(VenueId, &str) -> Option<f64>,
    {
        let mut settled = Vec::new();
        while let Some(front) = self.pending.front() {
            if now_ms < front.eval_ts_ms {
                break;
            }
            let item = self.pending.pop_front().unwrap();
            if let Some(mid_after) = mid_lookup(item.venue, &item.symbol).filter(|p| *p > 0.0) {
                let raw_bps = ((mid_after / item.fill_price) - 1.0) * 10_000.0 * item.side.sign();
                let clamped = raw_bps.clamp(-50.0, 50.0);
                let key = (item.venue, item.symbol.clone());
                let entry = self.ewma.entry(key).or_insert((clamped, now_ms, 0));
                if entry.2 == 0 {
                    entry.0 = clamped;
                } else {
                    entry.0 = 0.75 * entry.0 + 0.25 * clamped;
                }
                entry.1 = now_ms;
                entry.2 += 1;
                settled.push(SettledMarkout {
                    cycle_id: item.cycle_id,
                    venue: item.venue,
                    symbol: item.symbol,
                    markout_bps: clamped,
                });
            }
        }
        settled
    }

    /// Decayed EWMA markout (decays toward 0 with 10-min halflife when idle).
    pub fn ewma_bps(&self, venue: VenueId, symbol: &str, now_ms: i64) -> f64 {
        let Some(&(val, ts, _)) = self.ewma.get(&(venue, symbol.to_string())) else {
            return 0.0;
        };
        let dt_sec = ((now_ms - ts).max(0) as f64) / 1000.0;
        let decay = (-dt_sec * std::f64::consts::LN_2 / 600.0).exp();
        val * decay
    }
}

/// Tracks consecutive unfilled `stale_age` timeouts per `(primary_venue, symbol)` so
/// quiet/dead books are temporarily demoted in `score_symbol` instead of hogging the #1
/// slot with `short_vol = 0` and spinning forever without fills.
#[derive(Debug, Default, Clone)]
pub struct StaleQuoteTracker {
    /// (venue, symbol) -> (consecutive_stale_count, last_stale_ts_ms)
    counts: HashMap<(VenueId, String), (u32, i64)>,
}

impl StaleQuoteTracker {
    const PTS_PER_STALE: f64 = 4.0;
    const MAX_PENALTY_PTS: f64 = 24.0;
    const DECAY_WINDOW_MS: i64 = 600_000;
    const RESET_IDLE_MS: i64 = 900_000;

    pub fn record_stale(&mut self, venue: VenueId, symbol: &str, now_ms: i64) -> u32 {
        let key = (venue, symbol.to_string());
        let entry = self.counts.entry(key).or_insert((0, 0));
        if entry.1 > 0 && now_ms - entry.1 > Self::RESET_IDLE_MS {
            entry.0 = 0;
        }
        entry.0 = entry.0.saturating_add(1).min(12);
        entry.1 = now_ms;
        entry.0
    }

    pub fn record_fill(&mut self, venue: VenueId, symbol: &str) {
        self.counts.remove(&(venue, symbol.to_string()));
    }

    pub fn penalty_points(&self, venue: VenueId, symbol: &str, now_ms: i64) -> f64 {
        let Some(&(count, last_ts)) = self.counts.get(&(venue, symbol.to_string())) else {
            return 0.0;
        };
        if count == 0 || last_ts <= 0 {
            return 0.0;
        }
        let age_ms = (now_ms - last_ts).max(0);
        if age_ms >= Self::DECAY_WINDOW_MS {
            return 0.0;
        }
        let base = (count as f64 * Self::PTS_PER_STALE).min(Self::MAX_PENALTY_PTS);
        let decay = 1.0 - (age_ms as f64 / Self::DECAY_WINDOW_MS as f64);
        base * decay
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolScore {
    pub symbol: String,
    pub primary_venue: VenueId,
    pub hedge_venue: VenueId,
    pub primary_spread_bps: f64,
    pub hedge_spread_bps: f64,
    pub basis_bps: f64,
    #[serde(default)]
    pub eq_basis_bps: f64,
    #[serde(default)]
    pub stale_penalty_pts: f64,
    pub short_vol_bps: f64,
    pub markout_ewma_bps: f64,
    /// Net hourly funding carry advantage (bps/hr) in the optimal direction
    pub best_funding_carry_bps_hr: f64,
    pub best_direction: Side,
    pub conflict_reason: Option<String>,
    pub eligible: bool,
    pub score: f64,
}

/// Score a candidate symbol for low-wear volume farming across (primary_venue, hedge_venue).
/// `pair_eq_basis_bps` is the persistent equilibrium `(primary_mid / hedge_mid - 1) * 1e4`
/// (from `DualEwmaBasis`, or USDG/USDC FX fallback before EWMA warms up).
/// `stale_penalty_pts` is a decaying rotation penalty applied after consecutive unfilled `stale_age` timeouts.
#[allow(clippy::too_many_arguments)]
pub fn score_symbol(
    symbol: &str,
    primary_venue: VenueId,
    hedge_venue: VenueId,
    primary_bbo: Option<&MarketBbo>,
    hedge_bbo: Option<&MarketBbo>,
    pair_eq_basis_bps: f64,
    short_vol_bps: f64,
    markout_ewma_bps: f64,
    stale_penalty_pts: f64,
    conflict_reason: Option<String>,
) -> SymbolScore {
    let eq_basis_bps = pair_eq_basis_bps.clamp(-40.0, 40.0);
    let stale_penalty = stale_penalty_pts.clamp(0.0, 30.0);
    let (Some(pb), Some(hb)) = (primary_bbo.filter(|b| b.is_valid()), hedge_bbo.filter(|b| b.is_valid())) else {
        return SymbolScore {
            symbol: symbol.to_string(),
            primary_venue,
            hedge_venue,
            primary_spread_bps: 999.0,
            hedge_spread_bps: 999.0,
            basis_bps: 0.0,
            eq_basis_bps,
            stale_penalty_pts: stale_penalty,
            short_vol_bps,
            markout_ewma_bps,
            best_funding_carry_bps_hr: 0.0,
            best_direction: Side::Buy,
            conflict_reason: conflict_reason.or_else(|| Some("missing_bbo".into())),
            eligible: false,
            score: -9999.0,
        };
    };

    let p_spread = pb.spread_bps();
    let h_spread = hb.spread_bps();
    let basis_mult = 1.0 + eq_basis_bps / 10_000.0;
    let adj_h_mid = hb.mid() * basis_mult;
    let basis_bps = ((pb.mid() / adj_h_mid) - 1.0) * 10_000.0;

    // Funding carry if Primary=Long & Hedge=Short: shorts receive hedge_funding, longs pay primary_funding
    let long_primary_carry_bps_hr = (hb.funding_rate_hourly - pb.funding_rate_hourly) * 10_000.0;
    let (best_direction, best_funding_carry_bps_hr) = if long_primary_carry_bps_hr >= 0.0 {
        (Side::Buy, long_primary_carry_bps_hr)
    } else {
        (Side::Sell, -long_primary_carry_bps_hr)
    };

    let neg_markout_penalty = (-markout_ewma_bps).max(0.0);
    let eligible = conflict_reason.is_none() && p_spread <= 15.0 && h_spread <= 15.0;

    // Higher score = lower expected wear
    let score = if eligible {
        100.0
            - 2.2 * p_spread
            - 2.8 * h_spread
            - 0.6 * basis_bps.abs()
            - 0.8 * short_vol_bps
            - 3.0 * neg_markout_penalty
            - stale_penalty
            + 1.5 * best_funding_carry_bps_hr.min(2.0)
    } else {
        -1000.0
    };

    SymbolScore {
        symbol: symbol.to_string(),
        primary_venue,
        hedge_venue,
        primary_spread_bps: p_spread,
        hedge_spread_bps: h_spread,
        basis_bps,
        eq_basis_bps,
        stale_penalty_pts: stale_penalty,
        short_vol_bps,
        markout_ewma_bps,
        best_funding_carry_bps_hr,
        best_direction,
        conflict_reason,
        eligible,
        score,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toxic_guard_pulls_threatened_side_only() {
        let mut g = ToxicGuard::new(250, 2000);
        g.on_leader_tick("ETH", 3000.0, 1000, 1.8);
        // +3 bp rally threatens Sell quotes, NOT Buy quotes
        let mv = g.on_leader_tick("ETH", 3000.9, 1100, 1.8);
        assert!(mv > 2.9);
        assert!(g.is_side_toxic("ETH", Side::Sell, 1500));
        assert!(!g.is_side_toxic("ETH", Side::Buy, 1500));
        assert!(!g.is_side_toxic("ETH", Side::Sell, 3200));
    }

    #[test]
    fn markout_tracker_settles_after_1s() {
        let mut mt = MarkoutTracker::default();
        mt.record_fill("c1".into(), VenueId::Bulk, "ETH".into(), Side::Buy, 3000.0, 1000);
        assert!(mt.settle_due(1500, |_, _| Some(2999.0)).is_empty());
        let res = mt.settle_due(2000, |_, _| Some(2999.1));
        assert_eq!(res.len(), 1);
        assert!(res[0].markout_bps < -2.9);
        assert!(mt.ewma_bps(VenueId::Bulk, "ETH", 2000) < -2.9);
    }

    #[test]
    fn symbol_scorer_prefers_tighter_clean_market() {
        let tight = MarketBbo {
            bid: 3000.0,
            ask: 3000.3,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 3000.15,
            funding_rate_hourly: 0.00001,
            ts_ms: 1000,
        };
        let wide = MarketBbo {
            bid: 100.0,
            ask: 100.12,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 100.06,
            funding_rate_hourly: 0.00001,
            ts_ms: 1000,
        };
        let s1 = score_symbol("ETH", VenueId::Bulk, VenueId::Arcus, Some(&tight), Some(&tight), 0.0, 0.5, 0.0, 0.0, None);
        let s2 = score_symbol("XRP", VenueId::Bulk, VenueId::Arcus, Some(&wide), Some(&wide), 0.0, 0.5, 0.0, 0.0, None);
        assert!(s1.score > s2.score);
        let s3 = score_symbol("BTC", VenueId::Bulk, VenueId::Arcus, Some(&tight), Some(&tight), 0.0, 0.5, 0.0, 0.0, Some("foreign_grid".into()));
        assert!(!s3.eligible);
    }

    #[test]
    fn dual_ewma_persistent_basis_warms_up_and_strips_steady_offset() {
        let mut ewma = DualEwmaBasis::new(60.0, 600.0);
        // Noisy initial tick (-13bp) followed by steady -10bp persistent offset
        ewma.update(2996.1, 3000.0, 1_000);
        for i in 1..4 {
            ewma.update(2997.0, 3000.0, 1_000 + i * 500);
        }
        // Fewer than 5 samples -> not yet warm
        assert!(ewma.persistent_basis_bps(3_000).is_none());

        // 5th..10th ticks at steady -10bp: running-mean warmup washes out the noisy 1st tick
        for i in 4..10 {
            ewma.update(2997.0, 3000.0, 1_000 + i * 500);
        }
        let eq = ewma.persistent_basis_bps(6_000).expect("should be warm");
        assert!((eq - (-10.3)).abs() < 0.1, "expected ~-10.3bp after warmup, got {eq}");

        // Stale > 120s returns None
        assert!(ewma.persistent_basis_bps(130_000).is_none());

        // Extreme offset clamps to [-40, +40]
        let mut extreme = DualEwmaBasis::new(60.0, 600.0);
        for i in 0..6 {
            extreme.update(2980.0, 3000.0, 1_000 + i * 500); // -66.7bp
        }
        assert_eq!(extreme.persistent_basis_bps(4_000), Some(-40.0));
    }

    #[test]
    fn symbol_scorer_strips_persistent_basis_offset() {
        let primary = MarketBbo {
            bid: 2996.9,
            ask: 2997.1,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 2997.0,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let hedge = MarketBbo {
            bid: 2999.9,
            ask: 3000.1,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 3000.0,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let unstripped = score_symbol("ETH", VenueId::Bulk, VenueId::Lighter, Some(&primary), Some(&hedge), 0.0, 0.5, 0.0, 0.0, None);
        let stripped = score_symbol("ETH", VenueId::Bulk, VenueId::Lighter, Some(&primary), Some(&hedge), -10.0, 0.5, 0.0, 0.0, None);
        assert!((unstripped.basis_bps - (-10.0)).abs() < 0.05);
        assert!(stripped.basis_bps.abs() < 0.05, "stripped basis should be ~0bp, got {}", stripped.basis_bps);
        assert_eq!(stripped.eq_basis_bps, -10.0);
        assert!(stripped.score > unstripped.score + 5.0);
    }

    #[test]
    fn stale_quote_tracker_escalates_decays_and_resets_on_fill() {
        let mut tr = StaleQuoteTracker::default();
        assert_eq!(tr.penalty_points(VenueId::PopDex, "XAU", 1_000), 0.0);

        // 1st timeout -> 4.0 pts immediately, 2.0 pts after 5 min, 0.0 pts after 10 min
        assert_eq!(tr.record_stale(VenueId::PopDex, "XAU", 10_000), 1);
        assert!((tr.penalty_points(VenueId::PopDex, "XAU", 10_000) - 4.0).abs() < 1e-6);
        assert!((tr.penalty_points(VenueId::PopDex, "XAU", 310_000) - 2.0).abs() < 1e-6);
        assert_eq!(tr.penalty_points(VenueId::PopDex, "XAU", 610_000), 0.0);

        // Consecutive timeouts within 15 min escalate up to 24 pts
        assert_eq!(tr.record_stale(VenueId::PopDex, "XAU", 200_000), 2);
        assert!((tr.penalty_points(VenueId::PopDex, "XAU", 200_000) - 8.0).abs() < 1e-6);

        // Any actual fill clears penalty immediately
        tr.record_fill(VenueId::PopDex, "XAU");
        assert_eq!(tr.penalty_points(VenueId::PopDex, "XAU", 200_000), 0.0);
    }

    #[test]
    fn symbol_scorer_demotes_stale_dead_book_below_active_symbol() {
        let dead = MarketBbo {
            bid: 3664.0,
            ask: 3664.4,
            bid_size: 1.0,
            ask_size: 1.0,
            mark: 3664.2,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let active = MarketBbo {
            bid: 66.00,
            ask: 66.01,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 66.005,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let s_dead_fresh = score_symbol("XAU", VenueId::PopDex, VenueId::Lighter, Some(&dead), Some(&dead), 0.0, 0.0, 0.0, 0.0, None);
        let s_active = score_symbol("HYPE", VenueId::PopDex, VenueId::Lighter, Some(&active), Some(&active), 0.0, 2.0, 0.0, 0.0, None);
        assert!(s_dead_fresh.score > s_active.score);
        // After 1 stale timeout (-4 pts), active symbol rotates ahead of dead book
        let s_dead_penalized = score_symbol("XAU", VenueId::PopDex, VenueId::Lighter, Some(&dead), Some(&dead), 0.0, 0.0, 0.0, 4.0, None);
        assert!(s_active.score > s_dead_penalized.score);
        assert_eq!(s_dead_penalized.stale_penalty_pts, 4.0);
    }
}
