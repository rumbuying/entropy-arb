//! Section 05 & 08 — Position identity/versioning, explicit partial-close state machine,
//! intent validation guard, and protection-priority coordination primitives.

use arb_core::{Side, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Explicit close execution state replacing ambiguous booleans (§05).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CloseOutcome {
    NoFill,
    PartiallyReduced {
        matched_qty: f64,
        order_unmatched_qty: f64,
        position_remaining_qty: f64,
        dust_remaining: bool,
    },
    FullyClosed {
        matched_qty: f64,
    },
    NeedsReconcile {
        matched_qty: f64,
        order_unmatched_qty: f64,
        short_remaining_qty: f64,
        long_remaining_qty: f64,
        /// Signed net exposure: `long_remaining - short_remaining` (+ = net long, - = net short).
        net_imbalance_signed: f64,
        repair_venue: VenueId,
        repair_side: Side,
        repair_qty: f64,
    },
    Unknown {
        reason: String,
    },
}

/// Result of reconciling a partial-close attempt against real two-leg fills and remaining position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartialCloseTransition {
    pub outcome: CloseOutcome,
    /// Only true when BOTH legs are confirmed flat (`<= eps`) AND no open orders remain!
    pub release_slot: bool,
    /// Fraction of unamortized open fees & attributed funding consumed by `matched_qty`.
    pub matched_fee_funding_frac: f64,
    /// Whether version must increment (true whenever `matched_qty > 0`).
    pub bump_version: bool,
}

/// Deduplicated leg fill delta used for idempotent partial-close / reconnect / late-fill tracking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseLegFill {
    pub trade_id: String,
    pub venue: VenueId,
    pub side: Side,
    pub qty_delta: f64,
}

/// Stateful idempotent tracker for an active partial-close cycle so reconnects and late fills
/// never trigger duplicate imbalance repair orders or release a slot prematurely (§05 & §08 #4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartialCloseTracker {
    pub position_id: String,
    pub position_version: u64,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub initial_short_open: f64,
    pub initial_long_open: f64,
    pub target_close_qty: f64,
    pub min_tradeable_qty: f64,
    pub short_filled_qty: f64,
    pub long_filled_qty: f64,
    pub short_repair_sent_qty: f64,
    pub long_repair_sent_qty: f64,
    pub open_orders_active: bool,
    pub fill_status_unknown: bool,
    seen_trade_ids: HashSet<String>,
}

impl PartialCloseTracker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        position_id: String,
        position_version: u64,
        short_venue: VenueId,
        long_venue: VenueId,
        initial_short_open: f64,
        initial_long_open: f64,
        target_close_qty: f64,
        min_tradeable_qty: f64,
    ) -> Self {
        Self {
            position_id,
            position_version,
            short_venue,
            long_venue,
            initial_short_open: initial_short_open.max(0.0),
            initial_long_open: initial_long_open.max(0.0),
            target_close_qty: target_close_qty.max(0.0),
            min_tradeable_qty: min_tradeable_qty.max(1e-9),
            short_filled_qty: 0.0,
            long_filled_qty: 0.0,
            short_repair_sent_qty: 0.0,
            long_repair_sent_qty: 0.0,
            open_orders_active: false,
            fill_status_unknown: false,
            seen_trade_ids: HashSet::new(),
        }
    }

    /// Idempotently apply a close leg fill (ignores duplicate `trade_id` from reconnects/replays).
    /// Returns `true` if newly applied.
    pub fn apply_fill(&mut self, fill: &CloseLegFill) -> bool {
        if !(fill.qty_delta > 1e-12 && fill.qty_delta.is_finite()) {
            return false;
        }
        if !fill.trade_id.trim().is_empty() && !self.seen_trade_ids.insert(fill.trade_id.clone()) {
            return false;
        }
        if fill.venue == self.short_venue && fill.side == Side::Buy {
            self.short_filled_qty += fill.qty_delta;
            true
        } else if fill.venue == self.long_venue && fill.side == Side::Sell {
            self.long_filled_qty += fill.qty_delta;
            true
        } else {
            false
        }
    }

    /// Record an in-flight repair order submitted to align a single-leg imbalance so reconnects or
    /// repeated checks never double-send the repair order.
    pub fn record_repair_submitted(&mut self, venue: VenueId, qty: f64) {
        if qty <= 1e-12 {
            return;
        }
        if venue == self.short_venue {
            self.short_repair_sent_qty += qty;
        } else if venue == self.long_venue {
            self.long_repair_sent_qty += qty;
        }
    }

    /// Compute the exact post-fill state transition separating:
    /// - this attempt's unmatched target (`target_close_qty - matched`), and
    /// - original position remaining (`initial - filled` per leg).
    pub fn evaluate(&self) -> PartialCloseTransition {
        let eps = 1e-9;
        if self.fill_status_unknown {
            return PartialCloseTransition {
                outcome: CloseOutcome::Unknown {
                    reason: "unconfirmed_fill_or_cancel".to_string(),
                },
                release_slot: false,
                matched_fee_funding_frac: 0.0,
                bump_version: false,
            };
        }

        let matched_qty = self.short_filled_qty.min(self.long_filled_qty);
        let order_unmatched_qty = (self.target_close_qty - matched_qty).max(0.0);
        let short_rem = (self.initial_short_open - self.short_filled_qty).max(0.0);
        let long_rem = (self.initial_long_open - self.long_filled_qty).max(0.0);
        let initial_matched = self.initial_short_open.min(self.initial_long_open);
        let frac = if initial_matched > eps {
            if short_rem <= eps && long_rem <= eps {
                1.0
            } else {
                (matched_qty / initial_matched).clamp(0.0, 1.0)
            }
        } else {
            0.0
        };

        // Check two-leg imbalance first: NEVER re-close the already-finished leg!
        let net_imbalance = long_rem - short_rem; // + => net long (sell long), - => net short (buy short)
        if net_imbalance.abs() > eps {
            let (repair_venue, repair_side, already_sent) = if net_imbalance > 0.0 {
                (self.long_venue, Side::Sell, self.long_repair_sent_qty)
            } else {
                (self.short_venue, Side::Buy, self.short_repair_sent_qty)
            };
            // Account for any repair already in flight so reconnects/late fills never double-order!
            let pending_repair = (net_imbalance.abs() - already_sent).max(0.0);
            return PartialCloseTransition {
                outcome: CloseOutcome::NeedsReconcile {
                    matched_qty,
                    order_unmatched_qty,
                    short_remaining_qty: short_rem,
                    long_remaining_qty: long_rem,
                    net_imbalance_signed: net_imbalance,
                    repair_venue,
                    repair_side,
                    repair_qty: pending_repair,
                },
                release_slot: false,
                matched_fee_funding_frac: frac,
                bump_version: matched_qty > eps,
            };
        }

        if matched_qty <= eps {
            return PartialCloseTransition {
                outcome: CloseOutcome::NoFill,
                release_slot: false,
                matched_fee_funding_frac: 0.0,
                bump_version: false,
            };
        }

        let pos_rem = short_rem.max(long_rem);
        if pos_rem <= eps {
            return PartialCloseTransition {
                outcome: CloseOutcome::FullyClosed { matched_qty },
                release_slot: !self.open_orders_active,
                matched_fee_funding_frac: 1.0,
                bump_version: true,
            };
        }

        // Remaining inventory exists (including tiny dust < min_tradeable): NEVER silently delete or release slot!
        let dust_remaining = pos_rem < self.min_tradeable_qty;
        PartialCloseTransition {
            outcome: CloseOutcome::PartiallyReduced {
                matched_qty,
                order_unmatched_qty,
                position_remaining_qty: pos_rem,
                dust_remaining,
            },
            release_slot: false,
            matched_fee_funding_frac: frac,
            bump_version: true,
        }
    }
}

/// Strategy intent bound to a specific position version, market snapshot, and expiry (§05).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionedIntent {
    pub decision_id: String,
    pub position_id: String,
    pub position_version: u64,
    pub short_book_seq: u64,
    pub long_book_seq: u64,
    pub valid_until_us: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentRejectReason {
    StalePositionId,
    StalePositionVersion,
    Expired,
    CancelUnconfirmed,
    UnknownFillPending,
    ActiveIntentInFlight,
}

/// Guard verifying an intent is still valid before execution (§05).
#[allow(clippy::too_many_arguments)]
pub fn validate_versioned_intent(
    intent: &VersionedIntent,
    live_position_id: &str,
    live_position_version: u64,
    now_us: i64,
    cancel_unconfirmed: bool,
    unknown_fill_pending: bool,
    has_active_intent: bool,
) -> Result<(), IntentRejectReason> {
    if intent.position_id != live_position_id {
        return Err(IntentRejectReason::StalePositionId);
    }
    if intent.position_version != live_position_version {
        return Err(IntentRejectReason::StalePositionVersion);
    }
    if now_us > intent.valid_until_us {
        return Err(IntentRejectReason::Expired);
    }
    if cancel_unconfirmed {
        return Err(IntentRejectReason::CancelUnconfirmed);
    }
    if unknown_fill_pending {
        return Err(IntentRejectReason::UnknownFillPending);
    }
    if has_active_intent {
        return Err(IntentRejectReason::ActiveIntentInFlight);
    }
    Ok(())
}

/// Generate a deterministic stable `position_id` when migrating a legacy `CarryPosition`
/// that predates `position_id`/`version` persistence (§08 case #8).
pub fn deterministic_legacy_position_id(
    symbol: &str,
    short_venue: VenueId,
    long_venue: VenueId,
    opened_ts_us: i64,
) -> String {
    format!(
        "pos-{}-{}-{}-{}",
        symbol.to_uppercase(),
        short_venue.as_str(),
        long_venue.as_str(),
        opened_ts_us.max(0)
    )
}
