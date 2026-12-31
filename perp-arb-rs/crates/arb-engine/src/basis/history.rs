//! Historical same-direction, same-size exit-spread distributions & empirical execution statistics (§03 & §04).
//!
//! Strict invariants:
//! - Grouped by `(symbol, short_venue, long_venue, session, size_bucket_usd)`.
//!   Reverse pairs `(L, S)` and different sessions are stored separately.
//! - Fixed time-grid sampling (60s buckets); missing intervals stay missing (never forward-filled).
//! - Forecast horizon (default 60m) uses ONLY samples whose forward horizon ALREADY completed
//!   before `now_us` (zero future information leakage!).
//! - Returns `ForecastStatus::InsufficientHistory` when valid completed samples < `min_samples`
//!   or when crossing session boundaries.
//! - Maker fill statistics stay `MakerEvidence::Unobserved` when no maker fill evidence exists
//!   (never assumes mid-price fills!).

use arb_core::{AssetClass, UsEquitySession, VenueId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;

pub const HISTORY_GRID_SEC: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionBucket {
    Crypto24h,
    UsEquityRegular,
    UsEquityExtended,
    UsEquityClosed,
}

impl SessionBucket {
    pub fn classify(asset_class: AssetClass, ts_us: i64) -> Self {
        match asset_class {
            AssetClass::Crypto => SessionBucket::Crypto24h,
            AssetClass::UsEquity => {
                let secs = ts_us / 1_000_000;
                let nanos = ((ts_us % 1_000_000).max(0) * 1000) as u32;
                let dt = DateTime::<Utc>::from_timestamp(secs, nanos).unwrap_or_else(Utc::now);
                match UsEquitySession::at(dt) {
                    UsEquitySession::Regular => SessionBucket::UsEquityRegular,
                    UsEquitySession::Extended => SessionBucket::UsEquityExtended,
                    UsEquitySession::Closed => SessionBucket::UsEquityClosed,
                }
            }
        }
    }
}

/// Discretize single-leg USD notional into stable size buckets matching Mode A tiers.
pub fn size_bucket_usd(notional_usd: f64) -> u32 {
    if notional_usd <= 150.0 {
        100
    } else if notional_usd <= 350.0 {
        300
    } else if notional_usd <= 520.0 {
        450
    } else {
        600
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HistoryGroupKey {
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub session: SessionBucket,
    pub size_bucket_usd: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SpreadGridSample {
    pub ts_us: i64,
    pub entry_spread_bps: f64,
    /// `X_bps = (S_exit_usd - L_exit_usd) / ref_mid * 1e4` (smaller = better exit).
    pub exit_x_bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowForecastStats {
    pub window_hours: u64,
    pub completed_samples: usize,
    pub p50_exit_x_bps: Option<f64>,
    pub p75_exit_x_bps: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExitSpreadForecast {
    Ready {
        completed_samples: usize,
        matched_samples: usize,
        conditional_on_entry_quantile: bool,
        p50_exit_x_bps: f64,
        p75_exit_x_bps: f64,
        window_stats: Vec<WindowForecastStats>,
    },
    InsufficientHistory {
        available_samples: usize,
        required_samples: usize,
        window_stats: Vec<WindowForecastStats>,
    },
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx_f = (p.clamp(0.0, 1.0)) * ((sorted.len() - 1) as f64);
    let lo = idx_f.floor() as usize;
    let hi = idx_f.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let w = idx_f - lo as f64;
        sorted[lo] * (1.0 - w) + sorted[hi] * w
    }
}

/// Rolling fixed-grid spread history store for Mode A pairs.
#[derive(Debug, Default)]
pub struct BasisHistoryStore {
    /// Per group: `slot_id (ts_sec / 60) -> sample`. Missing slots remain absent (no forward-fill!).
    series: HashMap<HistoryGroupKey, BTreeMap<i64, SpreadGridSample>>,
}

impl BasisHistoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a new grid sample into its `(symbol, S, L, session, size_bucket)` series,
    /// pruning anything older than `max_window_hours`.
    pub fn record_sample(
        &mut self,
        key: HistoryGroupKey,
        ts_us: i64,
        entry_spread_bps: f64,
        exit_x_bps: f64,
        max_window_hours: u64,
    ) {
        if !entry_spread_bps.is_finite() || !exit_x_bps.is_finite() {
            return;
        }
        let slot = ts_us / (HISTORY_GRID_SEC * 1_000_000);
        let map = self.series.entry(key).or_default();
        // Keep first or latest within the 60s slot (overwrite updates the bucket sample cleanly)
        map.insert(
            slot,
            SpreadGridSample {
                ts_us,
                entry_spread_bps,
                exit_x_bps,
            },
        );
        let keep_slots = ((max_window_hours.max(1) as i64) * 3600) / HISTORY_GRID_SEC + 10;
        let min_slot = slot.saturating_sub(keep_slots);
        while let Some(&first_slot) = map.keys().next() {
            if first_slot < min_slot {
                map.remove(&first_slot);
            } else {
                break;
            }
        }
    }

    /// Forecast exit spread `X_bps` `forecast_minutes` ahead using ONLY completed historical horizons
    /// strictly prior to `now_us` (`sample(t + h).ts_us <= now_us`).
    pub fn forecast_exit_x(
        &self,
        key: &HistoryGroupKey,
        now_us: i64,
        current_entry_spread_bps: f64,
        history_hours: &[u64],
        forecast_minutes: u64,
        min_samples: usize,
    ) -> ExitSpreadForecast {
        let horizon_slots = ((forecast_minutes.max(1) * 60) as i64) / HISTORY_GRID_SEC;
        let now_slot = now_us / (HISTORY_GRID_SEC * 1_000_000);
        let Some(map) = self.series.get(key) else {
            return ExitSpreadForecast::InsufficientHistory {
                available_samples: 0,
                required_samples: min_samples,
                window_stats: history_hours
                    .iter()
                    .map(|&h| WindowForecastStats {
                        window_hours: h,
                        completed_samples: 0,
                        p50_exit_x_bps: None,
                        p75_exit_x_bps: None,
                    })
                    .collect(),
            };
        };

        // Gather per-window stats strictly from completed pairs `(t, t + horizon_slots)` with `target.ts_us <= now_us`.
        let max_h = history_hours.iter().copied().max().unwrap_or(72).max(1);
        let mut window_stats = Vec::with_capacity(history_hours.len());
        let mut all_pairs: Vec<(f64, f64)> = Vec::new(); // (entry_bps_t, exit_x_bps_{t+h})

        let max_start_slot = now_slot.saturating_sub(((max_h as i64) * 3600) / HISTORY_GRID_SEC);
        for (&slot, &s0) in map.range(max_start_slot..=now_slot) {
            let target_slot = slot + horizon_slots;
            if let Some(&s1) = map.get(&target_slot) {
                // Zero lookahead: target realization MUST have occurred on or before `now_us`!
                if s1.ts_us <= now_us {
                    all_pairs.push((s0.entry_spread_bps, s1.exit_x_bps));
                }
            }
        }

        for &win_h in history_hours {
            let start_slot = now_slot.saturating_sub(((win_h.max(1) as i64) * 3600) / HISTORY_GRID_SEC);
            let mut vals: Vec<f64> = Vec::new();
            for (&slot, _) in map.range(start_slot..=now_slot) {
                let target_slot = slot + horizon_slots;
                if let Some(&s1) = map.get(&target_slot) {
                    if s1.ts_us <= now_us {
                        vals.push(s1.exit_x_bps);
                    }
                }
            }
            vals.sort_by(|a, b| a.total_cmp(b));
            let (p50, p75) = if !vals.is_empty() {
                (Some(percentile_sorted(&vals, 0.50)), Some(percentile_sorted(&vals, 0.75)))
            } else {
                (None, None)
            };
            window_stats.push(WindowForecastStats {
                window_hours: win_h,
                completed_samples: vals.len(),
                p50_exit_x_bps: p50,
                p75_exit_x_bps: p75,
            });
        }

        let completed_samples = all_pairs.len();
        if completed_samples < min_samples {
            return ExitSpreadForecast::InsufficientHistory {
                available_samples: completed_samples,
                required_samples: min_samples,
                window_stats,
            };
        }

        // Conditional exit distribution: select historical samples in the similar entry-spread
        // quantile band (nearest 40% of samples around current entry spread's empirical quantile).
        let mut by_entry = all_pairs.clone();
        by_entry.sort_by(|a, b| a.0.total_cmp(&b.0));
        let rank = by_entry.partition_point(|&(e, _)| e <= current_entry_spread_bps);
        let half_band = ((completed_samples as f64 * 0.20).ceil() as usize).max(min_samples / 2);
        let lo = rank.saturating_sub(half_band);
        let hi = (rank + half_band).min(completed_samples);
        let (mut exit_vals, conditional) = if hi.saturating_sub(lo) >= (min_samples / 2).max(8) {
            (
                by_entry[lo..hi].iter().map(|&(_, x)| x).collect::<Vec<f64>>(),
                true,
            )
        } else {
            (
                by_entry.iter().map(|&(_, x)| x).collect::<Vec<f64>>(),
                false,
            )
        };
        exit_vals.sort_by(|a, b| a.total_cmp(b));
        let p50_exit_x_bps = percentile_sorted(&exit_vals, 0.50);
        let p75_exit_x_bps = percentile_sorted(&exit_vals, 0.75);

        ExitSpreadForecast::Ready {
            completed_samples,
            matched_samples: exit_vals.len(),
            conditional_on_entry_quantile: conditional,
            p50_exit_x_bps,
            p75_exit_x_bps,
            window_stats,
        }
    }

    pub fn total_groups(&self) -> usize {
        self.series.len()
    }

    pub fn total_samples(&self) -> usize {
        self.series.values().map(|m| m.len()).sum()
    }

    /// Atomically persist rolling 60s history to disk so restarts preserve multi-hour spread distributions.
    pub fn save_to_file(&self, path: &Path) -> std::io::Result<()> {
        #[derive(Serialize)]
        struct PersistedGroup<'a> {
            key: &'a HistoryGroupKey,
            samples: Vec<(i64, i64, f64, f64)>,
        }
        let groups: Vec<PersistedGroup<'_>> = self
            .series
            .iter()
            .filter(|(_, m)| !m.is_empty())
            .map(|(k, m)| PersistedGroup {
                key: k,
                samples: m
                    .iter()
                    .map(|(&slot, s)| (slot, s.ts_us, s.entry_spread_bps, s.exit_x_bps))
                    .collect(),
            })
            .collect();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec(&groups)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, path)
    }

    /// Best-effort load of persisted 60s history, pruning any samples older than `max_window_hours`.
    pub fn load_from_file(path: &Path, now_us: i64, max_window_hours: u64) -> Self {
        #[derive(Deserialize)]
        struct PersistedGroup {
            key: HistoryGroupKey,
            samples: Vec<(i64, i64, f64, f64)>,
        }
        let Ok(raw) = std::fs::read(path) else {
            return Self::new();
        };
        let Ok(groups) = serde_json::from_slice::<Vec<PersistedGroup>>(&raw) else {
            return Self::new();
        };
        let now_slot = now_us / (HISTORY_GRID_SEC * 1_000_000);
        let keep_slots = ((max_window_hours.max(1) as i64) * 3600) / HISTORY_GRID_SEC + 10;
        let min_slot = now_slot.saturating_sub(keep_slots);
        let mut store = Self::new();
        for g in groups {
            let mut map = BTreeMap::new();
            for (slot, ts_us, entry_bps, exit_x_bps) in g.samples {
                if slot >= min_slot
                    && slot <= now_slot + 2
                    && entry_bps.is_finite()
                    && exit_x_bps.is_finite()
                {
                    map.insert(
                        slot,
                        SpreadGridSample {
                            ts_us,
                            entry_spread_bps: entry_bps,
                            exit_x_bps,
                        },
                    );
                }
            }
            if !map.is_empty() {
                store.series.insert(g.key, map);
            }
        }
        store
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecMode {
    MakerHedge,
    DualTaker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionEvidence {
    Observed,
    Unobserved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionCostEstimate {
    pub exec_mode: ExecMode,
    pub evidence: ExecutionEvidence,
    pub attempts: u64,
    pub fills: u64,
    pub fill_prob_conservative: f64,
    pub fill_prob_optimistic: f64,
    /// Empirical adverse basis drift from signal to fill (bps, positive = cost).
    pub extra_slippage_bps: f64,
    pub median_hedge_delay_ms: Option<f64>,
    pub cancel_cost_bps: f64,
}

#[derive(Debug, Default)]
struct ModeStatsBuf {
    attempts: u64,
    fills: u64,
    cancels: u64,
    drifts_bps: VecDeque<f64>,
    hedge_delays_ms: VecDeque<f64>,
    cancel_costs_bps: VecDeque<f64>,
}

/// Separate per-execution-mode empirical cost tracker (§03).
#[derive(Debug, Default)]
pub struct ExecutionStatsTracker {
    stats: HashMap<(String, VenueId, VenueId, ExecMode), ModeStatsBuf>,
}

impl ExecutionStatsTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_attempt(
        &mut self,
        symbol: &str,
        short_venue: VenueId,
        long_venue: VenueId,
        mode: ExecMode,
        filled: bool,
        signal_to_fill_adverse_bps: Option<f64>,
        hedge_delay_ms: Option<f64>,
        cancel_cost_bps: Option<f64>,
    ) {
        let key = (symbol.to_uppercase(), short_venue, long_venue, mode);
        let buf = self.stats.entry(key).or_default();
        buf.attempts += 1;
        if filled {
            buf.fills += 1;
            if let Some(d) = signal_to_fill_adverse_bps.filter(|v| v.is_finite()) {
                if buf.drifts_bps.len() >= 200 {
                    buf.drifts_bps.pop_front();
                }
                buf.drifts_bps.push_back(d);
            }
            if let Some(h) = hedge_delay_ms.filter(|v| v.is_finite() && *v >= 0.0) {
                if buf.hedge_delays_ms.len() >= 200 {
                    buf.hedge_delays_ms.pop_front();
                }
                buf.hedge_delays_ms.push_back(h);
            }
        } else {
            buf.cancels += 1;
            if let Some(c) = cancel_cost_bps.filter(|v| v.is_finite() && *v >= 0.0) {
                if buf.cancel_costs_bps.len() >= 200 {
                    buf.cancel_costs_bps.pop_front();
                }
                buf.cancel_costs_bps.push_back(c);
            }
        }
    }

    pub fn estimate(
        &self,
        symbol: &str,
        short_venue: VenueId,
        long_venue: VenueId,
        mode: ExecMode,
    ) -> ExecutionCostEstimate {
        let key = (symbol.to_uppercase(), short_venue, long_venue, mode);
        let Some(buf) = self.stats.get(&key) else {
            return Self::unobserved_default(mode);
        };
        if buf.fills == 0 {
            return ExecutionCostEstimate {
                exec_mode: mode,
                evidence: ExecutionEvidence::Unobserved,
                attempts: buf.attempts,
                fills: 0,
                fill_prob_conservative: match mode {
                    ExecMode::MakerHedge => 0.0,
                    ExecMode::DualTaker => 0.90,
                },
                fill_prob_optimistic: 1.0,
                extra_slippage_bps: 2.0,
                median_hedge_delay_ms: None,
                cancel_cost_bps: 0.0,
            };
        }

        let rate = (buf.fills as f64 / buf.attempts.max(1) as f64).clamp(0.0, 1.0);
        // Conservative Wilson-like shrink when sample count is modest
        let conservative = (buf.fills as f64 / (buf.attempts as f64 + 2.0)).clamp(0.0, 1.0);
        let mut drifts: Vec<f64> = buf.drifts_bps.iter().copied().collect();
        drifts.sort_by(|a, b| a.total_cmp(b));
        let extra_slippage_bps = if drifts.is_empty() {
            2.0
        } else {
            percentile_sorted(&drifts, 0.50).max(0.0)
        };
        let mut delays: Vec<f64> = buf.hedge_delays_ms.iter().copied().collect();
        delays.sort_by(|a, b| a.total_cmp(b));
        let median_hedge_delay_ms = if delays.is_empty() {
            None
        } else {
            Some(percentile_sorted(&delays, 0.50))
        };
        let mut cancels: Vec<f64> = buf.cancel_costs_bps.iter().copied().collect();
        cancels.sort_by(|a, b| a.total_cmp(b));
        let cancel_cost_bps = if cancels.is_empty() {
            0.0
        } else {
            percentile_sorted(&cancels, 0.50).max(0.0)
        };

        ExecutionCostEstimate {
            exec_mode: mode,
            evidence: ExecutionEvidence::Observed,
            attempts: buf.attempts,
            fills: buf.fills,
            fill_prob_conservative: conservative,
            fill_prob_optimistic: rate.max(conservative),
            extra_slippage_bps,
            median_hedge_delay_ms,
            cancel_cost_bps,
        }
    }

    pub fn unobserved_default(mode: ExecMode) -> ExecutionCostEstimate {
        ExecutionCostEstimate {
            exec_mode: mode,
            evidence: ExecutionEvidence::Unobserved,
            attempts: 0,
            fills: 0,
            // Without maker fill evidence, NEVER assume mid-price / guaranteed maker fill!
            fill_prob_conservative: match mode {
                ExecMode::MakerHedge => 0.0,
                ExecMode::DualTaker => 0.90,
            },
            fill_prob_optimistic: 1.0,
            extra_slippage_bps: 2.0,
            median_hedge_delay_ms: None,
            cancel_cost_bps: 0.0,
        }
    }
}
