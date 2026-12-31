//! Task A — Exact fill-driven cashflow accounting ledger for Mode A Carry (§02).
//!
//! Core accounting contract:
//! - Unified direction: `S` = short venue (sold on open, bought back on close),
//!   `L` = long venue (bought on open, sold on close).
//! - All quantities converted to identical underlying units via contract multipliers.
//!   First version computes PnL only for comparable equal-underlying linear contracts.
//! - Fees positive, rebates negative, funding income positive.
//! - Deduplicates by `(account_alias, venue, market, trade_id)`. Supports cumulative-to-delta
//!   conversion when only cumulative fills exist, and flags `pending_reconcile` if ID is missing.
//! - Rebuilds deterministically under duplicate or out-of-order fill arrival and across restarts.
//! - Partial exits allocate unamortized open fees & attributed funding pro-rata (`q / matched_before`),
//!   clearing rounding dust on the final close.
//! - Unmatched single-leg fills are tracked as open exposure + unmatched fees, never completed arb PnL.
//! - Cross-currency trades calculate each leg's PnL in its own settlement currency, convert at
//!   cashflow timestamp FX, and isolate `fx_impact_usd`.
//! - Funding attribution strictly covers each leg's holding window; settled exchange flows replace
//!   corresponding estimates without double-counting.

use arb_core::{Side, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeeSource {
    Actual,
    Estimated,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FundingSource {
    Settled,
    Estimated,
    Mixed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountingStatus {
    Complete,
    PendingReconcile,
    CostBasisUnknown,
    FxUnknown,
    FeeUnknown,
    NonComparableContract,
}

/// Linear contract comparability metadata for one leg.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegContractSpec {
    pub venue: VenueId,
    pub market: String,
    pub multiplier: f64,
    pub settlement_ccy: String,
    pub linear_comparable: bool,
}

impl LegContractSpec {
    pub fn linear_1x(venue: VenueId, symbol: &str) -> Self {
        Self {
            venue,
            market: symbol.to_uppercase(),
            multiplier: 1.0,
            settlement_ccy: venue.settlement_currency().to_string(),
            linear_comparable: true,
        }
    }
}

/// Raw fill quantity representation: incremental delta or cumulative order fill.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FillQtyInput {
    Delta { qty_delta: f64 },
    Cumulative { cum_qty: f64 },
}

/// Canonical leg fill ingested into `CashflowLedger`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerFillInput {
    pub position_id: String,
    pub account_alias: String,
    pub venue: VenueId,
    pub market: String,
    pub symbol: String,
    pub trade_id: String,
    pub order_id: String,
    pub client_order_id: String,
    pub side: Side,
    pub qty_input: FillQtyInput,
    /// Fill price in the venue's native settlement currency per raw contract.
    pub price_quote: f64,
    /// Fee in venue's native settlement currency (positive = paid fee, negative = rebate).
    pub fee_quote: f64,
    pub fee_source: FeeSource,
    pub is_maker: bool,
    /// Settlement currency -> USD FX rate at fill time (1.0 for USDC).
    pub fx_to_usd: f64,
    pub fx_reliable: bool,
    pub exchange_ts_us: i64,
    pub recv_ts_us: i64,
}

/// Funding accrual estimate or authoritative exchange settlement cashflow for one leg.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerFundingInput {
    pub position_id: String,
    pub account_alias: String,
    pub venue: VenueId,
    pub symbol: String,
    /// Unique funding flow ID from exchange (or deterministic window key for estimates).
    pub settlement_id: String,
    /// Settlement window bucket (e.g. UTC hour epoch seconds: `ts_sec / 3600 * 3600`).
    pub window_id: i64,
    /// Amount in venue's native settlement currency (positive = received, negative = paid).
    pub amount_quote: f64,
    pub fx_to_usd: f64,
    pub fx_reliable: bool,
    /// Whether this event is an authoritative exchange settlement or a local estimate.
    pub is_settled: bool,
    /// Settlement timestamp (or accrual end timestamp) in UTC microseconds.
    pub ts_us: i64,
}

/// Single matched close realization produced by `CashflowLedger`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RealizedCloseRecord {
    pub position_id: String,
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub close_ts_us: i64,
    pub matched_qty: f64,
    pub remaining_matched_qty: f64,
    pub s0_quote: f64,
    pub l0_quote: f64,
    pub s1_quote: f64,
    pub l1_quote: f64,
    pub s0_usd: f64,
    pub l0_usd: f64,
    pub s1_usd: f64,
    pub l1_usd: f64,
    pub gross_basis_usd: f64,
    pub fx_impact_usd: f64,
    pub allocated_open_fee_usd: f64,
    pub close_fee_usd: f64,
    pub net_basis_usd: f64,
    pub allocated_net_funding_usd: f64,
    pub net_trade_pnl_usd: f64,
    pub display_bps: f64,
    pub fee_source: FeeSource,
    pub funding_source: FundingSource,
    pub status: AccountingStatus,
}

/// Parallel old-vs-new accounting comparison record (§02 & §08).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyCloseComparison {
    pub position_id: String,
    pub symbol: String,
    pub close_ts_us: i64,
    pub matched_qty: f64,
    pub legacy_basis_net_usd: f64,
    pub ledger_basis_net_usd: f64,
    pub basis_diff_usd: f64,
    pub legacy_funding_usd: f64,
    pub ledger_funding_usd: f64,
    pub funding_diff_usd: f64,
    pub legacy_total_pnl_usd: f64,
    pub ledger_total_pnl_usd: f64,
    pub total_diff_usd: f64,
    pub fee_source: FeeSource,
    pub funding_source: FundingSource,
    pub status: AccountingStatus,
}

/// Current live accounting state for one tracked Carry position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionLedgerSummary {
    pub position_id: String,
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub matched_qty: f64,
    pub short_open_qty: f64,
    pub long_open_qty: f64,
    pub unmatched_short_qty: f64,
    pub unmatched_long_qty: f64,
    pub unmatched_fee_usd: f64,
    pub s0_quote: f64,
    pub l0_quote: f64,
    pub s0_fx: f64,
    pub l0_fx: f64,
    pub unamortized_open_fee_usd: f64,
    pub remaining_net_funding_usd: f64,
    pub settled_funding_usd: f64,
    pub estimated_funding_usd: f64,
    pub funding_source: FundingSource,
    pub fee_source: FeeSource,
    pub realized_gross_basis_usd: f64,
    pub realized_fees_usd: f64,
    pub realized_net_basis_usd: f64,
    pub realized_funding_usd: f64,
    pub realized_fx_impact_usd: f64,
    pub realized_total_pnl_usd: f64,
    pub pending_reconcile: bool,
    pub status: AccountingStatus,
    pub close_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredFill {
    dedup_key: String,
    input: LedgerFillInput,
    qty_delta: f64,
    pending_reconcile: bool,
}

#[derive(Debug, Clone, Default)]
struct FundingWindowSlot {
    estimated_usd: f64,
    settled_usd: Option<f64>,
    seen_settlement_ids: HashSet<String>,
}

#[derive(Debug, Clone)]
struct PositionBook {
    position_id: String,
    symbol: String,
    short_spec: LegContractSpec,
    long_spec: LegContractSpec,
    cost_basis_unknown: bool,
    fills: Vec<StoredFill>,
    fill_keys: HashSet<String>,
    /// Cumulative fill watermark per `(account_alias, venue, market, order_id)`.
    cum_order_qty: HashMap<(String, VenueId, String, String), f64>,
    fundings: Vec<LedgerFundingInput>,
    funding_keys: HashSet<String>,
    /// Rebuilt outputs
    realized_closes: Vec<RealizedCloseRecord>,
    summary: PositionLedgerSummary,
}

/// Pure function computing a single close realization under the exact §02 formula.
#[allow(clippy::too_many_arguments)]
pub fn compute_close_cashflow(
    position_id: &str,
    symbol: &str,
    short_venue: VenueId,
    long_venue: VenueId,
    close_ts_us: i64,
    q: f64,
    remaining_matched_qty: f64,
    s0_quote: f64,
    l0_quote: f64,
    s1_quote: f64,
    l1_quote: f64,
    fx_s0: f64,
    fx_l0: f64,
    fx_s1: f64,
    fx_l1: f64,
    allocated_open_fee_usd: f64,
    close_fee_usd: f64,
    allocated_net_funding_usd: f64,
    fee_source: FeeSource,
    funding_source: FundingSource,
    status: AccountingStatus,
) -> RealizedCloseRecord {
    let s0_usd = s0_quote * fx_s0;
    let l0_usd = l0_quote * fx_l0;
    let s1_usd = s1_quote * fx_s1;
    let l1_usd = l1_quote * fx_l1;

    // Each leg's realized linear-perp cashflow in its own settlement currency, converted at close FX.
    let short_pnl_usd = q * (s0_quote - s1_quote) * fx_s1;
    let long_pnl_usd = q * (l1_quote - l0_quote) * fx_l1;
    let gross_basis_usd = short_pnl_usd + long_pnl_usd;

    // Pure USD price-convergence portion vs FX translation effect on settlement quote currency.
    let pure_usd_spread = q * ((s0_usd - s1_usd) + (l1_usd - l0_usd));
    let fx_impact_usd = gross_basis_usd - pure_usd_spread;

    let net_basis_usd = gross_basis_usd - allocated_open_fee_usd - close_fee_usd;
    let net_trade_pnl_usd = net_basis_usd + allocated_net_funding_usd;
    let ref_notional_usd = q * 0.5 * (s0_usd + l0_usd);
    let display_bps = if ref_notional_usd > 1e-12 {
        (net_trade_pnl_usd / ref_notional_usd) * 10_000.0
    } else {
        0.0
    };

    RealizedCloseRecord {
        position_id: position_id.to_string(),
        symbol: symbol.to_uppercase(),
        short_venue,
        long_venue,
        close_ts_us,
        matched_qty: q,
        remaining_matched_qty,
        s0_quote,
        l0_quote,
        s1_quote,
        l1_quote,
        s0_usd,
        l0_usd,
        s1_usd,
        l1_usd,
        gross_basis_usd,
        fx_impact_usd,
        allocated_open_fee_usd,
        close_fee_usd,
        net_basis_usd,
        allocated_net_funding_usd,
        net_trade_pnl_usd,
        display_bps,
        fee_source,
        funding_source,
        status,
    }
}

/// Pure comparison helper for parallel old-vs-new close accounting (§02 & §08).
pub fn compare_with_legacy_close(
    ledger: &RealizedCloseRecord,
    legacy_basis_net_usd: f64,
    legacy_funding_usd: f64,
) -> LegacyCloseComparison {
    let legacy_total_pnl_usd = legacy_basis_net_usd + legacy_funding_usd;
    LegacyCloseComparison {
        position_id: ledger.position_id.clone(),
        symbol: ledger.symbol.clone(),
        close_ts_us: ledger.close_ts_us,
        matched_qty: ledger.matched_qty,
        legacy_basis_net_usd,
        ledger_basis_net_usd: ledger.net_basis_usd,
        basis_diff_usd: ledger.net_basis_usd - legacy_basis_net_usd,
        legacy_funding_usd,
        ledger_funding_usd: ledger.allocated_net_funding_usd,
        funding_diff_usd: ledger.allocated_net_funding_usd - legacy_funding_usd,
        legacy_total_pnl_usd,
        ledger_total_pnl_usd: ledger.net_trade_pnl_usd,
        total_diff_usd: ledger.net_trade_pnl_usd - legacy_total_pnl_usd,
        fee_source: ledger.fee_source,
        funding_source: ledger.funding_source,
        status: ledger.status,
    }
}

/// Holding-window per-leg funding accrual helper (§08 case #6).
/// For discrete settlement venues (e.g. hourly top-of-hour): returns `expected_settlement_usd` ONLY
/// if `settlement_ts_us` falls inside `(hold_start_us, hold_end_us]`; otherwise `0.0`.
/// For continuous accrual venues: returns pro-rata share over `hold_end_us - hold_start_us`.
pub fn attribute_window_leg_funding(
    hold_start_us: i64,
    hold_end_us: i64,
    settlement_ts_us: i64,
    interval_secs: u64,
    is_continuous: bool,
    full_interval_funding_usd: f64,
) -> f64 {
    if hold_end_us <= hold_start_us || interval_secs == 0 || !full_interval_funding_usd.is_finite() {
        return 0.0;
    }
    if is_continuous {
        let dur_s = (hold_end_us - hold_start_us) as f64 / 1e6;
        full_interval_funding_usd * (dur_s / interval_secs as f64).clamp(0.0, 1.0)
    } else if settlement_ts_us > hold_start_us && settlement_ts_us <= hold_end_us {
        full_interval_funding_usd
    } else {
        0.0
    }
}

#[derive(Debug, Default)]
pub struct CashflowLedger {
    positions: HashMap<String, PositionBook>,
}

impl CashflowLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new position with explicit contract specs (idempotent if already registered).
    pub fn register_position(
        &mut self,
        position_id: &str,
        symbol: &str,
        short_spec: LegContractSpec,
        long_spec: LegContractSpec,
        cost_basis_unknown: bool,
    ) {
        self.positions
            .entry(position_id.to_string())
            .or_insert_with(|| {
                let status = if !short_spec.linear_comparable
                    || !long_spec.linear_comparable
                    || !(short_spec.multiplier > 0.0 && long_spec.multiplier > 0.0)
                {
                    AccountingStatus::NonComparableContract
                } else if cost_basis_unknown {
                    AccountingStatus::CostBasisUnknown
                } else {
                    AccountingStatus::Complete
                };
                let summary = PositionLedgerSummary {
                    position_id: position_id.to_string(),
                    symbol: symbol.to_uppercase(),
                    short_venue: short_spec.venue,
                    long_venue: long_spec.venue,
                    matched_qty: 0.0,
                    short_open_qty: 0.0,
                    long_open_qty: 0.0,
                    unmatched_short_qty: 0.0,
                    unmatched_long_qty: 0.0,
                    unmatched_fee_usd: 0.0,
                    s0_quote: 0.0,
                    l0_quote: 0.0,
                    s0_fx: 1.0,
                    l0_fx: 1.0,
                    unamortized_open_fee_usd: 0.0,
                    remaining_net_funding_usd: 0.0,
                    settled_funding_usd: 0.0,
                    estimated_funding_usd: 0.0,
                    funding_source: FundingSource::Unknown,
                    fee_source: FeeSource::Unknown,
                    realized_gross_basis_usd: 0.0,
                    realized_fees_usd: 0.0,
                    realized_net_basis_usd: 0.0,
                    realized_funding_usd: 0.0,
                    realized_fx_impact_usd: 0.0,
                    realized_total_pnl_usd: 0.0,
                    pending_reconcile: false,
                    status,
                    close_count: 0,
                };
                PositionBook {
                    position_id: position_id.to_string(),
                    symbol: symbol.to_uppercase(),
                    short_spec,
                    long_spec,
                    cost_basis_unknown,
                    fills: Vec::new(),
                    fill_keys: HashSet::new(),
                    cum_order_qty: HashMap::new(),
                    fundings: Vec::new(),
                    funding_keys: HashSet::new(),
                    realized_closes: Vec::new(),
                    summary,
                }
            });
    }

    /// Ingest a leg fill idempotently. Returns `true` if the fill was new (not a duplicate) and
    /// deterministically replays the position so out-of-order fills always converge to the exact
    /// same state as a clean restart replay.
    pub fn ingest_fill(&mut self, input: LedgerFillInput) -> bool {
        let Some(book) = self.positions.get_mut(&input.position_id) else {
            return false;
        };

        let pending_reconcile = input.trade_id.trim().is_empty();
        let (qty_delta, dedup_key) = match input.qty_input {
            FillQtyInput::Delta { qty_delta } => {
                if !(qty_delta > 1e-12 && qty_delta.is_finite()) {
                    return false;
                }
                let key = if !pending_reconcile {
                    format!(
                        "{}|{}|{}|{}",
                        input.account_alias,
                        input.venue.as_str(),
                        input.market,
                        input.trade_id
                    )
                } else {
                    format!(
                        "PENDING|{}|{}|{}|{}|{}|{}|{:.8}|{:.8}",
                        input.account_alias,
                        input.venue.as_str(),
                        input.market,
                        input.order_id,
                        input.side,
                        input.exchange_ts_us,
                        qty_delta,
                        input.price_quote
                    )
                };
                (qty_delta, key)
            }
            FillQtyInput::Cumulative { cum_qty } => {
                if !(cum_qty > 1e-12 && cum_qty.is_finite()) {
                    return false;
                }
                let ord_key = (
                    input.account_alias.clone(),
                    input.venue,
                    input.market.clone(),
                    input.order_id.clone(),
                );
                let prev = book.cum_order_qty.get(&ord_key).copied().unwrap_or(0.0);
                let delta = (cum_qty - prev).max(0.0);
                if delta <= 1e-12 {
                    return false;
                }
                book.cum_order_qty.insert(ord_key, cum_qty);
                let key = if !pending_reconcile {
                    format!(
                        "{}|{}|{}|{}",
                        input.account_alias,
                        input.venue.as_str(),
                        input.market,
                        input.trade_id
                    )
                } else {
                    format!(
                        "CUM|{}|{}|{}|{}|{:.8}",
                        input.account_alias,
                        input.venue.as_str(),
                        input.market,
                        input.order_id,
                        cum_qty
                    )
                };
                (delta, key)
            }
        };

        if !book.fill_keys.insert(dedup_key.clone()) {
            return false;
        }
        book.fills.push(StoredFill {
            dedup_key,
            input,
            qty_delta,
            pending_reconcile,
        });
        rebuild_position_book(book);
        true
    }

    /// Ingest a funding estimate or authoritative settlement cashflow idempotently.
    /// Settled flows replace prior estimates for the same `(venue, window_id)` instead of adding twice.
    pub fn ingest_funding(&mut self, input: LedgerFundingInput) -> bool {
        let Some(book) = self.positions.get_mut(&input.position_id) else {
            return false;
        };
        let key = format!(
            "{}|{}|{}|{}|{}|{}",
            input.account_alias,
            input.venue.as_str(),
            input.symbol.to_uppercase(),
            input.window_id,
            if input.is_settled { "S" } else { "E" },
            input.settlement_id
        );
        if !book.funding_keys.insert(key) {
            return false;
        }
        book.fundings.push(input);
        rebuild_position_book(book);
        true
    }

    pub fn summary(&self, position_id: &str) -> Option<&PositionLedgerSummary> {
        self.positions.get(position_id).map(|b| &b.summary)
    }

    pub fn realized_closes(&self, position_id: &str) -> &[RealizedCloseRecord] {
        self.positions
            .get(position_id)
            .map(|b| b.realized_closes.as_slice())
            .unwrap_or(&[])
    }

    pub fn all_summaries(&self) -> Vec<PositionLedgerSummary> {
        let mut out: Vec<PositionLedgerSummary> =
            self.positions.values().map(|b| b.summary.clone()).collect();
        out.sort_by(|a, b| a.position_id.cmp(&b.position_id));
        out
    }
}

fn combine_fee_source(a: FeeSource, b: FeeSource) -> FeeSource {
    match (a, b) {
        (FeeSource::Unknown, _) | (_, FeeSource::Unknown) => FeeSource::Unknown,
        (FeeSource::Estimated, _) | (_, FeeSource::Estimated) => FeeSource::Estimated,
        (FeeSource::Actual, FeeSource::Actual) => FeeSource::Actual,
    }
}

fn rebuild_position_book(book: &mut PositionBook) {
    let comparable = book.short_spec.linear_comparable
        && book.long_spec.linear_comparable
        && book.short_spec.multiplier > 0.0
        && book.long_spec.multiplier > 0.0;

    // Sort fills deterministically so duplicate/out-of-order arrivals produce identical state.
    let mut ordered_fills = book.fills.clone();
    ordered_fills.sort_by(|a, b| {
        a.input
            .exchange_ts_us
            .cmp(&b.input.exchange_ts_us)
            .then_with(|| {
                // Opens before closes at identical timestamp for clean matching
                let is_open = |f: &StoredFill| {
                    (f.input.venue == book.short_spec.venue && f.input.side == Side::Sell)
                        || (f.input.venue == book.long_spec.venue && f.input.side == Side::Buy)
                };
                is_open(b).cmp(&is_open(a))
            })
            .then_with(|| a.dedup_key.cmp(&b.dedup_key))
    });

    // Sort fundings deterministically by timestamp, estimates before settlements.
    let mut ordered_fundings = book.fundings.clone();
    ordered_fundings.sort_by(|a, b| {
        a.ts_us
            .cmp(&b.ts_us)
            .then_with(|| a.is_settled.cmp(&b.is_settled))
            .then_with(|| a.settlement_id.cmp(&b.settlement_id))
    });

    // First pass over funding events: collapse per `(venue, window_id)` so settled replaces estimate.
    // Track chronological funding milestones for allocation at each close timestamp.
    let mut funding_windows: BTreeMap<(&'static str, i64), FundingWindowSlot> = BTreeMap::new();
    let mut funding_idx = 0usize;
    let mut fx_unknown = false;
    let mut fee_unknown = false;
    let mut any_pending_reconcile = ordered_fills.iter().any(|f| f.pending_reconcile);
    let mut overall_fee_source: Option<FeeSource> = None;

    let mut short_open_qty = 0.0f64;
    let mut short_open_px_sum = 0.0f64; // underlying_qty * unit_px_quote
    let mut short_open_fx_sum = 0.0f64; // underlying_qty * fx
    let mut short_open_fee_usd = 0.0f64;

    let mut long_open_qty = 0.0f64;
    let mut long_open_px_sum = 0.0f64;
    let mut long_open_fx_sum = 0.0f64;
    let mut long_open_fee_usd = 0.0f64;

    // Pending close legs waiting for partner leg fill to pair.
    let mut pending_s_close_qty = 0.0f64;
    let mut pending_s_close_px_sum = 0.0f64;
    let mut pending_s_close_fx_sum = 0.0f64;
    let mut pending_s_close_fee_usd = 0.0f64;
    let mut pending_s_close_ts = 0i64;

    let mut pending_l_close_qty = 0.0f64;
    let mut pending_l_close_px_sum = 0.0f64;
    let mut pending_l_close_fx_sum = 0.0f64;
    let mut pending_l_close_fee_usd = 0.0f64;
    let mut pending_l_close_ts = 0i64;

    let mut allocated_funding_so_far_usd = 0.0f64;
    let mut realized_closes: Vec<RealizedCloseRecord> = Vec::new();

    let advance_funding_until = |until_ts_us: i64,
                                 idx: &mut usize,
                                 windows: &mut BTreeMap<(&'static str, i64), FundingWindowSlot>,
                                 fx_unk: &mut bool| {
        while *idx < ordered_fundings.len() && ordered_fundings[*idx].ts_us <= until_ts_us {
            let f = &ordered_fundings[*idx];
            *idx += 1;
            if !f.fx_reliable || !(f.fx_to_usd > 0.0 && f.fx_to_usd.is_finite()) {
                *fx_unk = true;
                continue;
            }
            let usd = f.amount_quote * f.fx_to_usd;
            let slot = windows.entry((f.venue.as_str(), f.window_id)).or_default();
            if f.is_settled {
                if slot.seen_settlement_ids.insert(f.settlement_id.clone()) {
                    *slot.settled_usd.get_or_insert(0.0) += usd;
                }
            } else {
                // Estimate accrues for this window until replaced by settled flow.
                slot.estimated_usd += usd;
            }
        }
    };

    let current_funding_totals =
        |windows: &BTreeMap<(&'static str, i64), FundingWindowSlot>| -> (f64, f64, f64, FundingSource) {
            let mut total = 0.0f64;
            let mut settled = 0.0f64;
            let mut est = 0.0f64;
            let mut has_settled = false;
            let mut has_est = false;
            for slot in windows.values() {
                if let Some(s) = slot.settled_usd {
                    total += s;
                    settled += s;
                    has_settled = true;
                } else {
                    total += slot.estimated_usd;
                    est += slot.estimated_usd;
                    has_est = true;
                }
            }
            let src = match (has_settled, has_est) {
                (true, false) => FundingSource::Settled,
                (false, true) => FundingSource::Estimated,
                (true, true) => FundingSource::Mixed,
                (false, false) => FundingSource::Unknown,
            };
            (total, settled, est, src)
        };

    for sf in &ordered_fills {
        let f = &sf.input;
        advance_funding_until(
            f.exchange_ts_us.max(f.recv_ts_us),
            &mut funding_idx,
            &mut funding_windows,
            &mut fx_unknown,
        );
        if sf.pending_reconcile {
            any_pending_reconcile = true;
        }
        if !f.fx_reliable || !(f.fx_to_usd > 0.0 && f.fx_to_usd.is_finite()) {
            fx_unknown = true;
        }
        if f.fee_source == FeeSource::Unknown {
            fee_unknown = true;
        }
        overall_fee_source = Some(match overall_fee_source {
            Some(prev) => combine_fee_source(prev, f.fee_source),
            None => f.fee_source,
        });

        let (is_short_leg, mult) = if f.venue == book.short_spec.venue {
            (true, book.short_spec.multiplier)
        } else if f.venue == book.long_spec.venue {
            (false, book.long_spec.multiplier)
        } else {
            continue;
        };
        if !(mult > 0.0 && mult.is_finite()) {
            continue;
        }

        let u_qty = sf.qty_delta * mult;
        let unit_px_quote = f.price_quote / mult;
        let fx = if f.fx_to_usd > 0.0 && f.fx_to_usd.is_finite() {
            f.fx_to_usd
        } else {
            1.0
        };
        let fee_usd = f.fee_quote * fx;

        match (is_short_leg, f.side) {
            (true, Side::Sell) => {
                // Short open / add-on
                short_open_qty += u_qty;
                short_open_px_sum += u_qty * unit_px_quote;
                short_open_fx_sum += u_qty * fx;
                short_open_fee_usd += fee_usd;
            }
            (false, Side::Buy) => {
                // Long open / add-on
                long_open_qty += u_qty;
                long_open_px_sum += u_qty * unit_px_quote;
                long_open_fx_sum += u_qty * fx;
                long_open_fee_usd += fee_usd;
            }
            (true, Side::Buy) => {
                // Short close (buy back)
                pending_s_close_qty += u_qty;
                pending_s_close_px_sum += u_qty * unit_px_quote;
                pending_s_close_fx_sum += u_qty * fx;
                pending_s_close_fee_usd += fee_usd;
                pending_s_close_ts = pending_s_close_ts.max(f.exchange_ts_us.max(f.recv_ts_us));
            }
            (false, Side::Sell) => {
                // Long close (sell out)
                pending_l_close_qty += u_qty;
                pending_l_close_px_sum += u_qty * unit_px_quote;
                pending_l_close_fx_sum += u_qty * fx;
                pending_l_close_fee_usd += fee_usd;
                pending_l_close_ts = pending_l_close_ts.max(f.exchange_ts_us.max(f.recv_ts_us));
            }
        }

        // Pair matched close quantity whenever both close legs have quantity and matched open qty exists.
        let matched_open_before = short_open_qty.min(long_open_qty);
        let pairable_close = pending_s_close_qty
            .min(pending_l_close_qty)
            .min(matched_open_before);
        if pairable_close > 1e-12 && comparable && !book.cost_basis_unknown {
            let s0_q = short_open_px_sum / short_open_qty.max(1e-12);
            let l0_q = long_open_px_sum / long_open_qty.max(1e-12);
            let fx_s0 = short_open_fx_sum / short_open_qty.max(1e-12);
            let fx_l0 = long_open_fx_sum / long_open_qty.max(1e-12);

            let s1_q = pending_s_close_px_sum / pending_s_close_qty.max(1e-12);
            let l1_q = pending_l_close_px_sum / pending_l_close_qty.max(1e-12);
            let fx_s1 = pending_s_close_fx_sum / pending_s_close_qty.max(1e-12);
            let fx_l1 = pending_l_close_fx_sum / pending_l_close_qty.max(1e-12);

            let rem_matched_after = (matched_open_before - pairable_close).max(0.0);
            let is_final_matched = rem_matched_after <= 1e-9;

            // Pro-rata share of each leg's open fee (exact clearing on final close)
            let s_open_frac = if (short_open_qty - pairable_close).abs() <= 1e-9 {
                1.0
            } else {
                (pairable_close / short_open_qty.max(1e-12)).clamp(0.0, 1.0)
            };
            let l_open_frac = if (long_open_qty - pairable_close).abs() <= 1e-9 {
                1.0
            } else {
                (pairable_close / long_open_qty.max(1e-12)).clamp(0.0, 1.0)
            };
            let alloc_s_open_fee = short_open_fee_usd * s_open_frac;
            let alloc_l_open_fee = long_open_fee_usd * l_open_frac;
            let alloc_open_fee = alloc_s_open_fee + alloc_l_open_fee;

            // Pro-rata share of pending close fees (exact clearing when fully paired)
            let s_close_frac = if (pending_s_close_qty - pairable_close).abs() <= 1e-9 {
                1.0
            } else {
                (pairable_close / pending_s_close_qty.max(1e-12)).clamp(0.0, 1.0)
            };
            let l_close_frac = if (pending_l_close_qty - pairable_close).abs() <= 1e-9 {
                1.0
            } else {
                (pairable_close / pending_l_close_qty.max(1e-12)).clamp(0.0, 1.0)
            };
            let alloc_s_close_fee = pending_s_close_fee_usd * s_close_frac;
            let alloc_l_close_fee = pending_l_close_fee_usd * l_close_frac;
            let close_fee_usd = alloc_s_close_fee + alloc_l_close_fee;

            // Pro-rata share of remaining attributed net funding up to this close
            let (total_fund_now, _, _, fund_src) = current_funding_totals(&funding_windows);
            let remaining_fund_pool = total_fund_now - allocated_funding_so_far_usd;
            let fund_frac = if is_final_matched {
                1.0
            } else {
                (pairable_close / matched_open_before.max(1e-12)).clamp(0.0, 1.0)
            };
            let alloc_fund_usd = remaining_fund_pool * fund_frac;
            allocated_funding_so_far_usd += alloc_fund_usd;

            let status = if fx_unknown {
                AccountingStatus::FxUnknown
            } else if fee_unknown {
                AccountingStatus::FeeUnknown
            } else if any_pending_reconcile {
                AccountingStatus::PendingReconcile
            } else {
                AccountingStatus::Complete
            };

            realized_closes.push(compute_close_cashflow(
                &book.position_id,
                &book.symbol,
                book.short_spec.venue,
                book.long_spec.venue,
                pending_s_close_ts.max(pending_l_close_ts),
                pairable_close,
                rem_matched_after,
                s0_q,
                l0_q,
                s1_q,
                l1_q,
                fx_s0,
                fx_l0,
                fx_s1,
                fx_l1,
                alloc_open_fee,
                close_fee_usd,
                alloc_fund_usd,
                overall_fee_source.unwrap_or(FeeSource::Unknown),
                fund_src,
                status,
            ));

            // Reduce open & pending close pools accurately
            short_open_qty = (short_open_qty - pairable_close).max(0.0);
            short_open_px_sum = if short_open_qty <= 1e-9 {
                0.0
            } else {
                short_open_qty * s0_q
            };
            short_open_fx_sum = if short_open_qty <= 1e-9 {
                0.0
            } else {
                short_open_qty * fx_s0
            };
            short_open_fee_usd = if s_open_frac >= 1.0 {
                0.0
            } else {
                short_open_fee_usd - alloc_s_open_fee
            };

            long_open_qty = (long_open_qty - pairable_close).max(0.0);
            long_open_px_sum = if long_open_qty <= 1e-9 {
                0.0
            } else {
                long_open_qty * l0_q
            };
            long_open_fx_sum = if long_open_qty <= 1e-9 {
                0.0
            } else {
                long_open_qty * fx_l0
            };
            long_open_fee_usd = if l_open_frac >= 1.0 {
                0.0
            } else {
                long_open_fee_usd - alloc_l_open_fee
            };

            pending_s_close_qty = (pending_s_close_qty - pairable_close).max(0.0);
            pending_s_close_px_sum = if pending_s_close_qty <= 1e-9 {
                0.0
            } else {
                pending_s_close_qty * s1_q
            };
            pending_s_close_fx_sum = if pending_s_close_qty <= 1e-9 {
                0.0
            } else {
                pending_s_close_qty * fx_s1
            };
            pending_s_close_fee_usd = if s_close_frac >= 1.0 {
                0.0
            } else {
                pending_s_close_fee_usd - alloc_s_close_fee
            };

            pending_l_close_qty = (pending_l_close_qty - pairable_close).max(0.0);
            pending_l_close_px_sum = if pending_l_close_qty <= 1e-9 {
                0.0
            } else {
                pending_l_close_qty * l1_q
            };
            pending_l_close_fx_sum = if pending_l_close_qty <= 1e-9 {
                0.0
            } else {
                pending_l_close_qty * fx_l1
            };
            pending_l_close_fee_usd = if l_close_frac >= 1.0 {
                0.0
            } else {
                pending_l_close_fee_usd - alloc_l_close_fee
            };
        }
    }

    // Consume any remaining funding events after the last fill.
    advance_funding_until(
        i64::MAX,
        &mut funding_idx,
        &mut funding_windows,
        &mut fx_unknown,
    );
    let (total_fund, settled_fund, est_fund, fund_src) = current_funding_totals(&funding_windows);

    // Split remaining open inventory into matched core vs unmatched single-leg exposure.
    let eff_short_rem = (short_open_qty - pending_s_close_qty).max(0.0);
    let eff_long_rem = (long_open_qty - pending_l_close_qty).max(0.0);
    let matched_qty = eff_short_rem.min(eff_long_rem);
    let unmatched_short_qty = (eff_short_rem - matched_qty).max(0.0);
    let unmatched_long_qty = (eff_long_rem - matched_qty).max(0.0);

    let s_unmatched_fee = if short_open_qty > 1e-12 {
        short_open_fee_usd * (unmatched_short_qty / short_open_qty).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let l_unmatched_fee = if long_open_qty > 1e-12 {
        long_open_fee_usd * (unmatched_long_qty / long_open_qty).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let unmatched_fee_usd =
        s_unmatched_fee + l_unmatched_fee + pending_s_close_fee_usd + pending_l_close_fee_usd;
    let unamortized_open_fee_usd =
        (short_open_fee_usd - s_unmatched_fee) + (long_open_fee_usd - l_unmatched_fee);

    let realized_gross_basis_usd: f64 = realized_closes.iter().map(|c| c.gross_basis_usd).sum();
    let realized_fees_usd: f64 = realized_closes
        .iter()
        .map(|c| c.allocated_open_fee_usd + c.close_fee_usd)
        .sum();
    let realized_net_basis_usd: f64 = realized_closes.iter().map(|c| c.net_basis_usd).sum();
    let realized_funding_usd: f64 = realized_closes
        .iter()
        .map(|c| c.allocated_net_funding_usd)
        .sum();
    let realized_fx_impact_usd: f64 = realized_closes.iter().map(|c| c.fx_impact_usd).sum();
    let realized_total_pnl_usd: f64 = realized_closes.iter().map(|c| c.net_trade_pnl_usd).sum();

    let status = if !comparable {
        AccountingStatus::NonComparableContract
    } else if book.cost_basis_unknown {
        AccountingStatus::CostBasisUnknown
    } else if fx_unknown {
        AccountingStatus::FxUnknown
    } else if fee_unknown {
        AccountingStatus::FeeUnknown
    } else if any_pending_reconcile {
        AccountingStatus::PendingReconcile
    } else {
        AccountingStatus::Complete
    };

    book.summary = PositionLedgerSummary {
        position_id: book.position_id.clone(),
        symbol: book.symbol.clone(),
        short_venue: book.short_spec.venue,
        long_venue: book.long_spec.venue,
        matched_qty,
        short_open_qty: eff_short_rem,
        long_open_qty: eff_long_rem,
        unmatched_short_qty,
        unmatched_long_qty,
        unmatched_fee_usd,
        s0_quote: if short_open_qty > 1e-12 {
            short_open_px_sum / short_open_qty
        } else {
            0.0
        },
        l0_quote: if long_open_qty > 1e-12 {
            long_open_px_sum / long_open_qty
        } else {
            0.0
        },
        s0_fx: if short_open_qty > 1e-12 {
            short_open_fx_sum / short_open_qty
        } else {
            1.0
        },
        l0_fx: if long_open_qty > 1e-12 {
            long_open_fx_sum / long_open_qty
        } else {
            1.0
        },
        unamortized_open_fee_usd,
        remaining_net_funding_usd: total_fund - allocated_funding_so_far_usd,
        settled_funding_usd: settled_fund,
        estimated_funding_usd: est_fund,
        funding_source: fund_src,
        fee_source: overall_fee_source.unwrap_or(FeeSource::Unknown),
        realized_gross_basis_usd,
        realized_fees_usd,
        realized_net_basis_usd,
        realized_funding_usd,
        realized_fx_impact_usd,
        realized_total_pnl_usd,
        pending_reconcile: any_pending_reconcile,
        status,
        close_count: realized_closes.len(),
    };
    book.realized_closes = realized_closes;
}
