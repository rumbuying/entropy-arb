use crate::types::{
    DesiredOrder, ExchangeOrder, GridConfig, GridDirection, InstrumentSpec, Side, StopMode,
};
use serde::{Deserialize, Serialize};

/// Deterministic client order ID prefix per grid so multi-grid / multi-symbol
/// accounts never collide or cancel foreign orders.
pub fn grid_cloid_prefix(grid_id: &str) -> String {
    let clean: String = grid_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    format!("gd{clean}")
}

/// Deterministic HL 16-byte hex cloid (`0x6764...`) carrying a 4-byte grid tag + 8-byte seq.
pub fn make_hl_cloid(grid_id: &str, seq: u64) -> String {
    let tag = hash32(grid_id);
    // Prefix 0x6764 ("gd") + 4-byte grid tag + 2-byte reserved + 8-byte seq = 16 bytes
    format!("0x6764{:08x}0000{:016x}", tag, seq)
}

pub fn hl_cloid_belongs_to_grid(cloid: &str, grid_id: &str) -> bool {
    let tag = hash32(grid_id);
    let expected_prefix = format!("0x6764{:08x}", tag);
    cloid.to_ascii_lowercase().starts_with(&expected_prefix)
}

/// Deterministic numeric client_order_index for Lighter (fits within 48-bit int: `[1..2^48-1]`).
/// Upper 16 bits = grid tag (non-zero), lower 32 bits = monotonic sequence.
pub fn make_lighter_coi(grid_id: &str, seq: u64) -> i64 {
    let tag = ((hash32(grid_id) & 0x7FFF) | 1) as u64; // 15-bit non-zero tag
    let low = (seq & 0xFFFF_FFFF).max(1);
    ((tag << 32) | low) as i64
}

pub fn lighter_coi_belongs_to_grid(coi: i64, grid_id: &str) -> bool {
    let tag = ((hash32(grid_id) & 0x7FFF) | 1) as i64;
    (coi >> 32) == tag
}

/// General string cloid for Arcus / Ondo / Bulk-local-tracking / Sim.
pub fn make_string_cloid(grid_id: &str, level_index: usize, seq: u64) -> String {
    format!("{}_L{}_{}", grid_cloid_prefix(grid_id), level_index, seq)
}

pub fn order_belongs_to_grid(order: &ExchangeOrder, grid_id: &str) -> bool {
    if let Some(cid) = order.client_order_id.as_deref() {
        if cid.starts_with(&grid_cloid_prefix(grid_id)) {
            return true;
        }
        if hl_cloid_belongs_to_grid(cid, grid_id) {
            return true;
        }
        if let Ok(coi) = cid.parse::<i64>() {
            if lighter_coi_belongs_to_grid(coi, grid_id) {
                return true;
            }
        }
    }
    false
}

fn hash32(s: &str) -> u32 {
    // FNV-1a 32-bit
    let mut h: u32 = 0x811c9dc5;
    for b in s.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x01000193);
    }
    h
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NativeStopAction {
    None,
    Place {
        side: Side,
        trigger_price: f64,
        qty: f64,
    },
    Replace {
        cancel_order_ids: Vec<String>,
        side: Side,
        trigger_price: f64,
        qty: f64,
    },
    CancelAll {
        cancel_order_ids: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileDiff {
    pub matched_count: usize,
    pub to_cancel: Vec<ExchangeOrder>,
    pub to_place: Vec<DesiredOrder>,
    pub suppressed_count: usize,
    pub native_stop: Option<NativeStopAction>,
}

/// Pure deterministic diff between desired grid orders and live exchange open orders.
///
/// - Only touches orders for the grid's symbol (and when `exclusive_symbol == false`, only
///   orders whose `client_order_id` matches this grid's prefix/tag!).
/// - In `exclusive_symbol == true` (standard 1-grid-per-symbol mode, also used for Bulk
///   where native order_id doesn't carry a custom client_id string), matches & adopts any
///   resting limit order on the grid's symbol cleanly!
pub fn reconcile_orders(
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    desired: &[DesiredOrder],
    exchange_open: &[ExchangeOrder],
    exchange_pos: f64,
    exclusive_symbol: bool,
) -> ReconcileDiff {
    let price_tol = (spec.tick_size * 0.55).max(1e-9);
    let mut diff = ReconcileDiff::default();

    // Partition live exchange orders for this symbol into regular limit orders vs native stops
    let mut live_limits: Vec<&ExchangeOrder> = Vec::new();
    let mut live_stops: Vec<&ExchangeOrder> = Vec::new();

    for o in exchange_open {
        if o.symbol != cfg.symbol {
            continue;
        }
        if !exclusive_symbol && !order_belongs_to_grid(o, &cfg.id) {
            continue;
        }
        if o.is_stop {
            live_stops.push(o);
        } else {
            live_limits.push(o);
        }
    }

    let mut matched_live = vec![false; live_limits.len()];

    for d in desired {
        if d.suppressed_by_bbo {
            diff.suppressed_count += 1;
            continue;
        }
        // Find an unmatched live order matching side, price within half tick, qty within 2% or 1 step, and reduce_only
        let qty_tol = (spec.qty_step * 1.5).max(d.qty * 0.02);
        let mut found = None;
        for (idx, live) in live_limits.iter().enumerate() {
            if matched_live[idx] {
                continue;
            }
            let remaining = (live.qty - live.filled_qty).max(0.0);
            if live.side == d.side
                && live.reduce_only == d.reduce_only
                && (live.price - d.price).abs() <= price_tol
                && (remaining - d.qty).abs() <= qty_tol
            {
                found = Some(idx);
                break;
            }
        }

        if let Some(idx) = found {
            matched_live[idx] = true;
            diff.matched_count += 1;
        } else {
            diff.to_place.push(d.clone());
        }
    }

    // Any unmatched live limit order belonging to this grid is stale/duplicate -> cancel it
    for (idx, live) in live_limits.iter().enumerate() {
        if !matched_live[idx] {
            diff.to_cancel.push((*live).clone());
        }
    }

    // Reconcile native stop order (ONLY if stop_mode == NativeStop; NEVER panic-flattens!)
    if cfg.stop_mode == StopMode::NativeStop && cfg.venue.supports_native_stop() {
        diff.native_stop = Some(reconcile_native_stop(
            cfg,
            spec,
            exchange_pos,
            &live_stops,
            price_tol,
        ));
    } else if !live_stops.is_empty() && exclusive_symbol {
        // User switched to no-stop or soft-stop: clean up old resting native stops
        diff.native_stop = Some(NativeStopAction::CancelAll {
            cancel_order_ids: live_stops.iter().map(|s| s.order_id.clone()).collect(),
        });
    }

    diff
}

fn reconcile_native_stop(
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    exchange_pos: f64,
    live_stops: &[&ExchangeOrder],
    price_tol: f64,
) -> NativeStopAction {
    let dust = (spec.qty_step * 1.5).max(spec.min_qty * 0.5);
    let (target_side, target_trigger, target_qty) = match cfg.direction {
        GridDirection::Long if exchange_pos > dust => {
            match cfg.stop_lower_price {
                Some(px) => (Side::Sell, px, exchange_pos),
                None => return NativeStopAction::None,
            }
        }
        GridDirection::Short if exchange_pos < -dust => {
            match cfg.stop_upper_price {
                Some(px) => (Side::Buy, px, -exchange_pos),
                None => return NativeStopAction::None,
            }
        }
        _ => {
            if live_stops.is_empty() {
                return NativeStopAction::None;
            }
            return NativeStopAction::CancelAll {
                cancel_order_ids: live_stops.iter().map(|s| s.order_id.clone()).collect(),
            };
        }
    };

    if target_qty < spec.min_qty || target_qty * target_trigger < spec.min_notional {
        return NativeStopAction::None;
    }

    // Check if an existing single native stop already covers the position adequately
    // (within [-1%, +10%] qty tolerance to avoid needless churn on every small fill!)
    if live_stops.len() == 1 {
        let s = live_stops[0];
        let trig = s.trigger_price.unwrap_or(s.price);
        let qty_ok = s.qty >= target_qty * 0.99 && s.qty <= target_qty * 1.10;
        let px_ok = (trig - target_trigger).abs() <= price_tol;
        if s.side == target_side && s.reduce_only && px_ok && qty_ok {
            return NativeStopAction::None;
        }
    }

    if live_stops.is_empty() {
        NativeStopAction::Place {
            side: target_side,
            trigger_price: target_trigger,
            qty: target_qty,
        }
    } else {
        NativeStopAction::Replace {
            cancel_order_ids: live_stops.iter().map(|s| s.order_id.clone()).collect(),
            side: target_side,
            trigger_price: target_trigger,
            qty: target_qty,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::{build_ladder, compute_desired_orders};
    use crate::types::{
        DriftPolicy, GridSpacing, MarketBbo, OrderPolicy, OutOfRangeMode, VenueId,
    };

    #[test]
    fn test_cloid_tags_all_venues() {
        let gid = "g-295bfc0f";
        let hl = make_hl_cloid(gid, 42);
        assert_eq!(hl.len(), 34);
        assert!(hl_cloid_belongs_to_grid(&hl, gid));
        assert!(!hl_cloid_belongs_to_grid(&hl, "g-other999"));

        let coi = make_lighter_coi(gid, 77);
        assert!(coi > 0);
        assert!(lighter_coi_belongs_to_grid(coi, gid));
        assert!(!lighter_coi_belongs_to_grid(coi, "g-other999"));
    }

    #[test]
    fn test_reconciler_idempotent_and_cancels_duplicates() {
        let spec = InstrumentSpec {
            venue: VenueId::Hyperliquid,
            symbol: "ETH".into(),
            base_asset: "ETH".into(),
            quote_asset: "USDC".into(),
            tick_size: 0.1,
            qty_step: 0.001,
            price_decimals: 1,
            size_decimals: 3,
            min_qty: 0.001,
            min_notional: 10.0,
            max_leverage: 20,
            maker_fee_bps: 1.0,
            taker_fee_bps: 3.5,
            market_id: 1,
        };
        let cfg = GridConfig {
            id: "g-eth001".into(),
            name: "ETH Grid".into(),
            venue: VenueId::Hyperliquid,
            symbol: "ETH".into(),
            direction: GridDirection::Long,
            spacing: GridSpacing::Arithmetic,
            lower_price: 3000.0,
            upper_price: 3400.0,
            grid_count: 4,
            total_margin_usd: 500.0,
            margin_buffer_pct: 12.0,
            leverage: 5,
            qty_per_grid: Some(0.1),
            policy: OrderPolicy::PostOnly,
            stop_mode: StopMode::NativeStop,
            stop_lower_price: Some(2900.0),
            stop_upper_price: None,
            soft_stop_confirm_secs: 10,
            out_of_range: OutOfRangeMode::Hold,
            trailing_step_limit: None,
            min_free_margin_usd: 20.0,
            min_liq_distance_pct: 10.0,
            drift_policy: DriftPolicy::Adopt,
            adopt_existing_position: false,
            max_active_orders_per_side: None,
            ..GridConfig::default()
        };
        let levels = build_ladder(3000.0, 3400.0, 4, GridSpacing::Arithmetic, &spec).unwrap();
        let bbo = MarketBbo { bid: 3199.9, ask: 3200.1, mark: 3200.0, ts_ms: 1 };
        let desired = compute_desired_orders(&cfg, &levels, 0.1, &spec, bbo, 0.1, true);
        // Expected: buy@3100, buy@3000, sell@3300
        assert_eq!(desired.len(), 3);

        // Suppose exchange already has buy@3100 (x2 duplicates!) and sell@3300, missing buy@3000 & missing stop
        let open = vec![
            ExchangeOrder {
                venue: VenueId::Hyperliquid,
                symbol: "ETH".into(),
                order_id: "o1".into(),
                client_order_id: Some(make_hl_cloid(&cfg.id, 1)),
                side: Side::Buy,
                price: 3100.0,
                qty: 0.1,
                filled_qty: 0.0,
                reduce_only: false,
                is_stop: false,
                trigger_price: None,
                status: "open".into(),
                ts_ms: 1,
            },
            ExchangeOrder {
                venue: VenueId::Hyperliquid,
                symbol: "ETH".into(),
                order_id: "o2-dup".into(),
                client_order_id: Some(make_hl_cloid(&cfg.id, 2)),
                side: Side::Buy,
                price: 3100.0,
                qty: 0.1,
                filled_qty: 0.0,
                reduce_only: false,
                is_stop: false,
                trigger_price: None,
                status: "open".into(),
                ts_ms: 1,
            },
            ExchangeOrder {
                venue: VenueId::Hyperliquid,
                symbol: "ETH".into(),
                order_id: "o3".into(),
                client_order_id: Some(make_hl_cloid(&cfg.id, 3)),
                side: Side::Sell,
                price: 3300.0,
                qty: 0.1,
                filled_qty: 0.0,
                reduce_only: true,
                is_stop: false,
                trigger_price: None,
                status: "open".into(),
                ts_ms: 1,
            },
        ];

        let diff = reconcile_orders(&cfg, &spec, &desired, &open, 0.1, false);
        assert_eq!(diff.matched_count, 2);
        assert_eq!(diff.to_cancel.len(), 1);
        assert_eq!(diff.to_cancel[0].order_id, "o2-dup");
        assert_eq!(diff.to_place.len(), 1);
        assert_eq!(diff.to_place[0].price, 3000.0);
        assert!(matches!(diff.native_stop, Some(NativeStopAction::Place { .. })));
    }
}
