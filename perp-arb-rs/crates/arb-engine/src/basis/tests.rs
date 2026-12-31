//! Pre-merge verification suite covering all fixed test cases from CARRY_BASIS_PLAN.md §08
//! plus config validation, cross-currency FX isolation, lookahead isolation, and fault resilience.

use super::*;
use crate::carry::{
    check_post_open_liq_headroom, evaluate_single_leg_safety_with_collateral,
    max_notional_for_liq_headroom, CarryPosition, CarryStateFile, ExitDecision,
};
use crate::risk::{effective_initial_margin_rate, RiskManager};
use arb_core::{
    AccountSnapshot, BasisMode, CarryBasisConfig, CarryStrategyConfig, InstrumentSpec, OrderBook,
    RiskConfig, Side, VenueId,
};

fn mk_spec(
    venue: VenueId,
    symbol: &str,
    step: f64,
    min_base: f64,
    min_notional: f64,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
) -> InstrumentSpec {
    InstrumentSpec {
        venue,
        symbol: symbol.into(),
        venue_symbol: symbol.into(),
        market_id: 1,
        price_decimals: 5,
        size_decimals: 4,
        tick_size: 0.0001,
        step_size: step,
        min_base,
        min_notional,
        maker_fee_bps,
        taker_fee_bps,
        max_leverage: 5.0,
        use_hl_sigfig: false,
        tick_tiers: Vec::new(),
    }
}

fn mk_book_snap(bids: Vec<(f64, f64)>, asks: Vec<(f64, f64)>, seq: u64, ts_us: i64) -> arb_core::BookDepthSnapshot {
    let mut ob = OrderBook::new();
    ob.apply_snapshot(bids, asks, seq);
    ob.last_update_us = ts_us;
    ob.alive_us = ts_us;
    ob.depth_snapshot(20)
}

/// §08 Case 1: XTEN two partial closes, duplicate receipts/WS fills, out-of-order arrival, and restart replay.
#[test]
fn test_01_xten_two_closes_duplicates_out_of_order_and_replay() {
    let t0 = 1_798_186_501_973_343i64;
    let t1 = 1_798_194_124_819_785i64;
    let t2 = 1_798_194_414_841_608i64;
    let pid = "pos-XTEN-hl-main-lighter-main-20261225";

    let fills = vec![
        // Open 287 XTEN: S0 = 0.17522 (hl-main), L0 = 0.17456 (lighter-main), diff = 0.00066
        LedgerFillInput {
            position_id: pid.into(),
            account_alias: "hl_unified".into(),
            venue: VenueId::HlMain,
            market: "XTEN".into(),
            symbol: "XTEN".into(),
            trade_id: "hl-open-1".into(),
            order_id: "o-hl-1".into(),
            client_order_id: "c1".into(),
            side: Side::Sell,
            qty_input: FillQtyInput::Delta { qty_delta: 287.0 },
            price_quote: 0.17522,
            fee_quote: 0.007543221,
            fee_source: FeeSource::Actual,
            is_maker: true,
            fx_to_usd: 1.0,
            fx_reliable: true,
            exchange_ts_us: t0,
            recv_ts_us: t0,
        },
        LedgerFillInput {
            position_id: pid.into(),
            account_alias: "lighter_main".into(),
            venue: VenueId::LighterMain,
            market: "XTEN".into(),
            symbol: "XTEN".into(),
            trade_id: "lm-open-1".into(),
            order_id: "o-lm-1".into(),
            client_order_id: "c2".into(),
            side: Side::Buy,
            qty_input: FillQtyInput::Delta { qty_delta: 287.0 },
            price_quote: 0.17456,
            fee_quote: 0.0140276416,
            fee_source: FeeSource::Actual,
            is_maker: false,
            fx_to_usd: 1.0,
            fx_reliable: true,
            exchange_ts_us: t0,
            recv_ts_us: t0,
        },
        // Close 1: 200 XTEN, S1 = 0.17856, L1 = 0.17848 (exit spread = 0.00008, gross = $0.11600)
        LedgerFillInput {
            position_id: pid.into(),
            account_alias: "hl_unified".into(),
            venue: VenueId::HlMain,
            market: "XTEN".into(),
            symbol: "XTEN".into(),
            trade_id: "hl-close-1".into(),
            order_id: "o-hl-2".into(),
            client_order_id: "c3".into(),
            side: Side::Buy,
            qty_input: FillQtyInput::Delta { qty_delta: 200.0 },
            price_quote: 0.17856,
            fee_quote: 0.0053568,
            fee_source: FeeSource::Actual,
            is_maker: true,
            fx_to_usd: 1.0,
            fx_reliable: true,
            exchange_ts_us: t1,
            recv_ts_us: t1,
        },
        LedgerFillInput {
            position_id: pid.into(),
            account_alias: "lighter_main".into(),
            venue: VenueId::LighterMain,
            market: "XTEN".into(),
            symbol: "XTEN".into(),
            trade_id: "lm-close-1".into(),
            order_id: "o-lm-2".into(),
            client_order_id: "c4".into(),
            side: Side::Sell,
            qty_input: FillQtyInput::Delta { qty_delta: 200.0 },
            price_quote: 0.17848,
            fee_quote: 0.00999488,
            fee_source: FeeSource::Actual,
            is_maker: false,
            fx_to_usd: 1.0,
            fx_reliable: true,
            exchange_ts_us: t1,
            recv_ts_us: t1,
        },
        // Close 2: 87 XTEN, S1 = 0.17850, L1 = 0.17836 (exit spread = 0.00014, gross = $0.04524)
        LedgerFillInput {
            position_id: pid.into(),
            account_alias: "hl_unified".into(),
            venue: VenueId::HlMain,
            market: "XTEN".into(),
            symbol: "XTEN".into(),
            trade_id: "hl-close-2".into(),
            order_id: "o-hl-3".into(),
            client_order_id: "c5".into(),
            side: Side::Buy,
            qty_input: FillQtyInput::Delta { qty_delta: 87.0 },
            price_quote: 0.17850,
            fee_quote: 0.002329425,
            fee_source: FeeSource::Actual,
            is_maker: true,
            fx_to_usd: 1.0,
            fx_reliable: true,
            exchange_ts_us: t2,
            recv_ts_us: t2,
        },
        LedgerFillInput {
            position_id: pid.into(),
            account_alias: "lighter_main".into(),
            venue: VenueId::LighterMain,
            market: "XTEN".into(),
            symbol: "XTEN".into(),
            trade_id: "lm-close-2".into(),
            order_id: "o-lm-3".into(),
            client_order_id: "c6".into(),
            side: Side::Sell,
            qty_input: FillQtyInput::Delta { qty_delta: 87.0 },
            price_quote: 0.17836,
            fee_quote: 0.0043448496,
            fee_source: FeeSource::Actual,
            is_maker: false,
            fx_to_usd: 1.0,
            fx_reliable: true,
            exchange_ts_us: t2,
            recv_ts_us: t2,
        },
    ];
    let funding = LedgerFundingInput {
        position_id: pid.into(),
        account_alias: "hl_unified".into(),
        venue: VenueId::HlMain,
        symbol: "XTEN".into(),
        settlement_id: "est-xten-1".into(),
        window_id: (t1 / 1_000_000) / 3600 * 3600,
        amount_quote: 0.013787946010489784,
        fx_to_usd: 1.0,
        fx_reliable: true,
        is_settled: false,
        ts_us: t0 + 3_600_000_000,
    };

    // 1. Clean in-order ingestion
    let mut led_in_order = CashflowLedger::new();
    led_in_order.register_position(
        pid,
        "XTEN",
        LegContractSpec::linear_1x(VenueId::HlMain, "XTEN"),
        LegContractSpec::linear_1x(VenueId::LighterMain, "XTEN"),
        false,
    );
    led_in_order.ingest_funding(funding.clone());
    for f in &fills {
        assert!(led_in_order.ingest_fill(f.clone()));
    }
    let sum1 = led_in_order.summary(pid).unwrap();
    let closes1 = led_in_order.realized_closes(pid);
    assert_eq!(closes1.len(), 2);
    assert!((closes1[0].gross_basis_usd - 0.11600).abs() < 1e-10);
    assert!((closes1[1].gross_basis_usd - 0.04524).abs() < 1e-10);
    assert!((sum1.realized_gross_basis_usd - 0.16124).abs() < 1e-10);
    assert!((sum1.realized_fees_usd - 0.0435968172).abs() < 1e-10);
    assert!((sum1.realized_net_basis_usd - 0.1176431828).abs() < 1e-10);
    assert!((sum1.realized_funding_usd - 0.013787946010489784).abs() < 1e-10);
    assert!((sum1.matched_qty).abs() < 1e-12);
    assert!((sum1.unamortized_open_fee_usd).abs() < 1e-12);

    // 2. Duplicate receipts + out-of-order arrival (Close 2 before Close 1 before Open!)
    let mut led_chaotic = CashflowLedger::new();
    led_chaotic.register_position(
        pid,
        "XTEN",
        LegContractSpec::linear_1x(VenueId::HlMain, "XTEN"),
        LegContractSpec::linear_1x(VenueId::LighterMain, "XTEN"),
        false,
    );
    let chaotic_order = [5, 4, 2, 3, 5, 1, 0, 2, 0, 4]; // reversed + duplicated!
    for &idx in &chaotic_order {
        led_chaotic.ingest_fill(fills[idx].clone());
    }
    // Duplicate funding ingest is also idempotent
    assert!(led_chaotic.ingest_funding(funding.clone()));
    assert!(!led_chaotic.ingest_funding(funding));

    let sum2 = led_chaotic.summary(pid).unwrap();
    assert!((sum2.realized_gross_basis_usd - sum1.realized_gross_basis_usd).abs() < 1e-12);
    assert!((sum2.realized_fees_usd - sum1.realized_fees_usd).abs() < 1e-12);
    assert!((sum2.realized_net_basis_usd - sum1.realized_net_basis_usd).abs() < 1e-12);
    assert!((sum2.realized_funding_usd - sum1.realized_funding_usd).abs() < 1e-12);
    assert!((sum2.realized_total_pnl_usd - sum1.realized_total_pnl_usd).abs() < 1e-12);

    // 3. Legacy comparison captures exact difference vs legacy bps approximation
    let diff1 = compare_with_legacy_close(&closes1[0], 0.0882926446876924, 0.009607873779211656);
    assert!(diff1.basis_diff_usd.is_finite());
    assert_eq!(diff1.fee_source, FeeSource::Actual);
    assert_eq!(diff1.funding_source, FundingSource::Estimated);

    // 4. Cross-currency FX isolation & cumulative fill delta conversion
    let mut led_fx = CashflowLedger::new();
    led_fx.register_position(
        "pos-fx",
        "TEST",
        LegContractSpec::linear_1x(VenueId::PopDex, "TEST"),
        LegContractSpec::linear_1x(VenueId::HlMain, "TEST"),
        false,
    );
    // Open 10 units: PopDEX USDT @ 100.0 (fx0 = 0.999 -> $99.90), HL USDC @ 99.90 (fx = 1.0)
    assert!(led_fx.ingest_fill(LedgerFillInput {
        position_id: "pos-fx".into(),
        account_alias: "popdex_main".into(),
        venue: VenueId::PopDex,
        market: "TEST".into(),
        symbol: "TEST".into(),
        trade_id: String::new(), // missing trade_id -> flags pending_reconcile!
        order_id: "ord-pd-1".into(),
        client_order_id: String::new(),
        side: Side::Sell,
        qty_input: FillQtyInput::Cumulative { cum_qty: 4.0 },
        price_quote: 100.0,
        fee_quote: 0.0,
        fee_source: FeeSource::Actual,
        is_maker: true,
        fx_to_usd: 0.999,
        fx_reliable: true,
        exchange_ts_us: t0,
        recv_ts_us: t0,
    }));
    // Cumulative 10.0 adds only delta 6.0 (never double-counts initial 4.0!)
    assert!(led_fx.ingest_fill(LedgerFillInput {
        position_id: "pos-fx".into(),
        account_alias: "popdex_main".into(),
        venue: VenueId::PopDex,
        market: "TEST".into(),
        symbol: "TEST".into(),
        trade_id: String::new(),
        order_id: "ord-pd-1".into(),
        client_order_id: String::new(),
        side: Side::Sell,
        qty_input: FillQtyInput::Cumulative { cum_qty: 10.0 },
        price_quote: 100.0,
        fee_quote: 0.0,
        fee_source: FeeSource::Actual,
        is_maker: true,
        fx_to_usd: 0.999,
        fx_reliable: true,
        exchange_ts_us: t0 + 1,
        recv_ts_us: t0 + 1,
    }));
    assert!(led_fx.ingest_fill(LedgerFillInput {
        position_id: "pos-fx".into(),
        account_alias: "hl_unified".into(),
        venue: VenueId::HlMain,
        market: "TEST".into(),
        symbol: "TEST".into(),
        trade_id: "hl-fx-open".into(),
        order_id: "ord-hl-1".into(),
        client_order_id: String::new(),
        side: Side::Buy,
        qty_input: FillQtyInput::Delta { qty_delta: 10.0 },
        price_quote: 99.90,
        fee_quote: 0.0,
        fee_source: FeeSource::Actual,
        is_maker: false,
        fx_to_usd: 1.0,
        fx_reliable: true,
        exchange_ts_us: t0,
        recv_ts_us: t0,
    }));
    // Close 10 units: PopDEX USDT @ 100.0 (fx1 = 1.000), HL USDC @ 100.0 (fx = 1.0)
    // Actual cashflow = 0 USDT + $1.00 USDC = +$1.00, pure USD spread = 0, FX impact = +$1.00!
    assert!(led_fx.ingest_fill(LedgerFillInput {
        position_id: "pos-fx".into(),
        account_alias: "popdex_main".into(),
        venue: VenueId::PopDex,
        market: "TEST".into(),
        symbol: "TEST".into(),
        trade_id: "pd-fx-close".into(),
        order_id: "ord-pd-2".into(),
        client_order_id: String::new(),
        side: Side::Buy,
        qty_input: FillQtyInput::Delta { qty_delta: 10.0 },
        price_quote: 100.0,
        fee_quote: 0.0,
        fee_source: FeeSource::Actual,
        is_maker: true,
        fx_to_usd: 1.000,
        fx_reliable: true,
        exchange_ts_us: t1,
        recv_ts_us: t1,
    }));
    assert!(led_fx.ingest_fill(LedgerFillInput {
        position_id: "pos-fx".into(),
        account_alias: "hl_unified".into(),
        venue: VenueId::HlMain,
        market: "TEST".into(),
        symbol: "TEST".into(),
        trade_id: "hl-fx-close".into(),
        order_id: "ord-hl-2".into(),
        client_order_id: String::new(),
        side: Side::Sell,
        qty_input: FillQtyInput::Delta { qty_delta: 10.0 },
        price_quote: 100.0,
        fee_quote: 0.0,
        fee_source: FeeSource::Actual,
        is_maker: false,
        fx_to_usd: 1.0,
        fx_reliable: true,
        exchange_ts_us: t1,
        recv_ts_us: t1,
    }));
    let fx_sum = led_fx.summary("pos-fx").unwrap();
    assert!(fx_sum.pending_reconcile);
    assert_eq!(fx_sum.status, AccountingStatus::PendingReconcile);
    assert!((fx_sum.realized_gross_basis_usd - 1.0).abs() < 1e-9);
    assert!((fx_sum.realized_fx_impact_usd - 1.0).abs() < 1e-9);
}

/// §08 Case 2: PENGU, PUMP top-ups & SOXL same-pool isolated leverage budget remain intact.
#[test]
fn test_02_pengu_pump_topup_and_soxl_isolated_pool_budget_preserved() {
    // Verify 30% exit threshold + 10pp entry buffer (40%) on PENGU & PUMP top-ups
    for (held, add, distance, gross, longs) in [
        (139.8, 129.6, 29.9, 429.6, 239.6), // PENGU
        (99.8, 169.8, 27.8, 289.8, 99.8),   // PUMP
    ] {
        let after = (held + add) * distance / 100.0;
        let free = after + 0.20 * add;
        // Post-open liq ratio on merged leg must stay >= 40% (30% + 10pp entry buffer)
        let cap = (free - 0.40 * held) / (0.20 + 0.40);
        assert!(cap < add, "excess topup must be rejected or scaled");
        let scaled = max_notional_for_liq_headroom(
            VenueId::Backpack,
            162.0,
            free,
            gross,
            longs,
            cap,
            100.0,
            30.0,
        );
        assert!(
            scaled == 0.0
                || (scaled >= 100.0 && (free - 0.20 * scaled) / (held + scaled) >= 0.40 - 1e-9)
        );
        assert!(check_post_open_liq_headroom(
            VenueId::Backpack,
            162.0,
            free,
            gross,
            longs,
            scaled.max(1.0),
            30.0
        )
        .is_ok());
    }

    // SOXL same HL unified pool with 2x isolated leverage (0.50 IMR per leg => 1.00 combined)
    let rcfg = toml::from_str::<RiskConfig>("min_free_margin_ratio = 0.30").unwrap();
    let mut rm = RiskManager::new(rcfg, vec![]);
    let ts = arb_core::now_us();
    rm.adopt_snapshot(
        &AccountSnapshot {
            venue: Some(VenueId::EntropyIo),
            equity_usd: 1100.0,
            free_collateral_usd: 480.0,
            margin_used_usd: 220.0,
            positions: vec![],
            ts_us: ts,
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
            ts_us: ts,
        },
        5,
        &[],
    );
    let iso_im = effective_initial_margin_rate(VenueId::HlXyz, Some(2.0));
    assert!((iso_im - 0.50).abs() < 1e-9);
    // $220 requires $220 IM > $180 budget (480 - 0.25*1200) -> rejected!
    assert_eq!(
        rm.can_open_carry_with_imr(
            VenueId::EntropyIo,
            VenueId::HlXyz,
            "SOXL",
            220.0,
            true,
            iso_im,
            iso_im
        ),
        Err("low_post_open_free_margin")
    );
    // PostRiskScale second score evaluates the actual scaled size, never small BBO for full size
    let safe_ntl = rm.max_safe_carry_notional_with_imr(
        VenueId::EntropyIo,
        VenueId::HlXyz,
        220.0,
        100.0,
        iso_im,
        iso_im,
    );
    assert!(safe_ntl >= 100.0 && safe_ntl <= 180.0);

    let ss = mk_spec(VenueId::EntropyIo, "SOXL", 0.01, 0.1, 10.0, 0.0, 0.9);
    let ls = mk_spec(VenueId::HlXyz, "SOXL", 0.01, 0.1, 10.0, 0.0, 0.9);
    let sc = LegContractSpec::linear_1x(VenueId::EntropyIo, "SOXL");
    let lc = LegContractSpec::linear_1x(VenueId::HlXyz, "SOXL");
    // Book has 4 units @ top, thin beyond (so scaled ~4.0 units fits cleanly, 10.0 units fails depth!)
    let sb = mk_book_snap(vec![(40.08, 4.5)], vec![(40.10, 4.5)], 1, ts);
    let lb = mk_book_snap(vec![(39.98, 4.5)], vec![(40.00, 4.5)], 1, ts);
    let qctx = PairQuoteContext {
        symbol: "SOXL",
        short_spec: &ss,
        long_spec: &ls,
        short_contract: &sc,
        long_contract: &lc,
        short_book: &sb,
        long_book: &lb,
        short_stream_ok: true,
        long_stream_ok: true,
        usdt_usd_rate: 1.0,
        fx_updated_ts_us: ts,
        now_us: ts,
        book_stale_ms: 20_000,
        max_leg_skew_ms: 5_000,
        fx_stale_ms: 120_000,
        short_fee_bps: 0.9,
        long_fee_bps: 0.9,
        fee_source: FeeSource::Estimated,
    };
    let forecast = ExitSpreadForecast::Ready {
        completed_samples: 40,
        matched_samples: 20,
        conditional_on_entry_quantile: true,
        p50_exit_x_bps: 0.0,
        p75_exit_x_bps: 2.0,
        window_stats: vec![],
    };
    let sched_s = LegFundingSchedule::hourly_top_of_hour(VenueId::EntropyIo, 40.0, ts);
    let sched_l = LegFundingSchedule::hourly_top_of_hour(VenueId::HlXyz, 0.0, ts);
    let cfg = CarryBasisConfig::default();
    let exec_cost = ExecutionStatsTracker::unobserved_default(ExecMode::DualTaker);

    let full_res = evaluate_entry_second_score(
        &cfg,
        EntryDecisionPoint::CandidateRank,
        true,
        10.0,
        true,
        "ok",
        &qctx,
        &sched_s,
        &sched_l,
        &forecast,
        &exec_cost,
        None,
        false,
        None,
    );
    assert!(matches!(
        full_res.shadow_action,
        EntryShadowAction::WouldSkipOrCancel { .. }
    ));

    let scaled_qty = safe_ntl / 40.0;
    let scaled_res = evaluate_entry_second_score(
        &cfg,
        EntryDecisionPoint::PostRiskScale,
        true,
        scaled_qty,
        true,
        "ok",
        &qctx,
        &sched_s,
        &sched_l,
        &forecast,
        &exec_cost,
        None,
        false,
        None,
    );
    assert_eq!(scaled_res.shadow_action, EntryShadowAction::Proceed);
}

/// §08 Case 3: KIOXIA full position too thin, half size valid; wait when no tier or residual tail is valid.
#[test]
fn test_03_kioxia_full_too_thin_half_valid_and_untradeable_tail_wait() {
    let ts = 1_798_500_000_000_000i64;
    let ss = mk_spec(VenueId::PopDex, "KIOXIA", 0.01, 0.1, 10.0, 1.0, 3.2);
    let ls = mk_spec(VenueId::LighterMain, "KIOXIA", 0.01, 0.1, 10.0, 0.0, 0.0);
    let sc = LegContractSpec::linear_1x(VenueId::PopDex, "KIOXIA");
    let lc = LegContractSpec::linear_1x(VenueId::LighterMain, "KIOXIA");

    // Position: 10.0 KIOXIA, S0=57.38, L0=57.245 (entry spread = +0.135/unit = +23.5bp)
    // Current exit book:
    // - Short buy asks (PopDEX): 5.0 @ 51.50, 5.0 @ 52.80 (full 10.0 sweeps high impact > 120bp!)
    // - Long sell bids (Lighter): 6.0 @ 51.62, 5.0 @ 50.40 (5.0 gets favorable X = -0.12/unit!)
    let sb = mk_book_snap(
        vec![(51.48, 5.0)],
        vec![(51.50, 5.2), (52.80, 6.0)],
        10,
        ts,
    );
    let lb = mk_book_snap(
        vec![(51.62, 5.5), (50.40, 6.0)],
        vec![(51.64, 5.0)],
        11,
        ts,
    );
    let qctx = PairQuoteContext {
        symbol: "KIOXIA",
        short_spec: &ss,
        long_spec: &ls,
        short_contract: &sc,
        long_contract: &lc,
        short_book: &sb,
        long_book: &lb,
        short_stream_ok: true,
        long_stream_ok: true,
        usdt_usd_rate: 1.0,
        fx_updated_ts_us: ts,
        now_us: ts,
        book_stale_ms: 20_000,
        max_leg_skew_ms: 5_000,
        fx_stale_ms: 120_000,
        short_fee_bps: 3.2,
        long_fee_bps: 0.0,
        fee_source: FeeSource::Estimated,
    };
    let cfg = CarryBasisConfig {
        mode: BasisMode::Observe,
        max_exit_impact_bps: 12.0,
        exit_sizes_pct: vec![100, 50, 25],
        exit_tp_thresholds_bps: vec![5.0, 15.0],
        exit_error_buffer_bps: 2.0,
        ..Default::default()
    };
    // Forecast 1h later: exit_x widens to +10bp (worse than current -23bp => hold_delta << -error_buffer!)
    let forecast = ExitSpreadForecast::Ready {
        completed_samples: 60,
        matched_samples: 30,
        conditional_on_entry_quantile: true,
        p50_exit_x_bps: 5.0,
        p75_exit_x_bps: 10.0,
        window_stats: vec![],
    };
    let short_sched = LegFundingSchedule::hourly_top_of_hour(VenueId::PopDex, 5.0, ts);
    let long_sched = LegFundingSchedule::hourly_top_of_hour(VenueId::LighterMain, 0.0, ts);
    let exec_cost = ExecutionStatsTracker::unobserved_default(ExecMode::DualTaker);

    let pos_in = ExitPositionInput {
        position_id: "pos-kioxia".into(),
        position_version: 1,
        strategy_pos_qty: 10.0,
        short_reducible_qty: 10.0,
        long_reducible_qty: 10.0,
        open_reduce_orders_qty: 0.0,
        s0_usd: 57.38,
        l0_usd: 57.245,
        unamortized_open_fee_usd: 0.18,
        remaining_net_funding_usd: 1.50,
        cost_basis_known: true,
        original_decision: "exit:basis_take_profit".into(),
    };
    let mut tracker = ExitSignalWaitTracker::default();
    let res = evaluate_exit_observation(
        &cfg,
        &pos_in,
        &qctx,
        &short_sched,
        &long_sched,
        &forecast,
        &exec_cost,
        0.0,
        false,
        Some(&mut tracker),
    );
    // Full 100pct tier must be rejected for excess impact; half tier (5.0 or max_impact ~5.2) recommended!
    let full_tier = res.tiers.iter().find(|t| t.tier_label == "100pct").unwrap();
    assert!(!full_tier.qualified);
    assert!(full_tier
        .reject_reason
        .as_deref()
        .unwrap_or("")
        .contains("impact_exceeded"));
    match &res.decision {
        ExitObservationDecision::RecommendReduce {
            qty,
            remaining_qty,
            trade_net_pnl_usd,
            ..
        } => {
            assert!(*qty >= 5.0 && *qty <= 5.21, "expected half-size band, got {qty}");
            assert!(*remaining_qty >= 4.79);
            assert!(*trade_net_pnl_usd > 0.0);
        }
        other => panic!("expected RecommendReduce on half size, got {other:?}"),
    }

    // Repeated trigger 30s later tracks continuous wait duration on the SAME position cycle!
    let mut qctx_later = qctx.clone();
    qctx_later.now_us = ts + 30_000_000;
    let res2 = evaluate_exit_observation(
        &cfg,
        &pos_in,
        &qctx_later,
        &short_sched,
        &long_sched,
        &forecast,
        &exec_cost,
        0.0,
        false,
        Some(&mut tracker),
    );
    assert_eq!(res2.first_signal_ts_us, Some(ts));
    assert!((res2.wait_secs_since_first_signal - 30.0).abs() < 1e-6);

    // Untradeable residual tail test: if min_notional = $300 on a 6.0-unit ($309) position,
    // full is too thin (>5.2 qty) and 50% (3.0) leaves $154 < $300 dust tail => MUST WAIT!
    let ss_strict = mk_spec(VenueId::PopDex, "KIOXIA", 0.01, 0.1, 300.0, 1.0, 3.2);
    let ls_strict = mk_spec(VenueId::LighterMain, "KIOXIA", 0.01, 0.1, 300.0, 0.0, 0.0);
    let mut pos_tail = pos_in.clone();
    pos_tail.strategy_pos_qty = 6.0;
    pos_tail.short_reducible_qty = 6.0;
    pos_tail.long_reducible_qty = 6.0;
    let qctx_tail = PairQuoteContext {
        short_spec: &ss_strict,
        long_spec: &ls_strict,
        ..qctx
    };
    let res_wait = evaluate_exit_observation(
        &cfg,
        &pos_tail,
        &qctx_tail,
        &short_sched,
        &long_sched,
        &forecast,
        &exec_cost,
        0.0,
        false,
        None,
    );
    assert!(matches!(res_wait.decision, ExitObservationDecision::Wait { .. }));
}

/// §08 Case 4: 100-unit pos planned reduce 25, legs fill 25 / 20 -> repair net long 5, dedup reconnects/late fills, never release slot.
#[test]
fn test_04_partial_close_100_target_25_fills_25_20_repair_and_reconnect_dedup() {
    // Subcase A: 100 plan 25 -> 25 / 25
    let mut t_full = PartialCloseTracker::new(
        "p1".into(),
        1,
        VenueId::PopDex,
        VenueId::LighterMain,
        100.0,
        100.0,
        25.0,
        1.0,
    );
    t_full.apply_fill(&CloseLegFill {
        trade_id: "s1".into(),
        venue: VenueId::PopDex,
        side: Side::Buy,
        qty_delta: 25.0,
    });
    t_full.apply_fill(&CloseLegFill {
        trade_id: "l1".into(),
        venue: VenueId::LighterMain,
        side: Side::Sell,
        qty_delta: 25.0,
    });
    let tr_a = t_full.evaluate();
    assert!(!tr_a.release_slot);
    assert!((tr_a.matched_fee_funding_frac - 0.25).abs() < 1e-9);
    assert_eq!(
        tr_a.outcome,
        CloseOutcome::PartiallyReduced {
            matched_qty: 25.0,
            order_unmatched_qty: 0.0,
            position_remaining_qty: 75.0,
            dust_remaining: false,
        }
    );

    // Subcase B: 100 plan 25 -> 10 / 10 (separates order_unmatched=15 from pos_remaining=90!)
    let mut t_part = PartialCloseTracker::new(
        "p2".into(),
        1,
        VenueId::PopDex,
        VenueId::LighterMain,
        100.0,
        100.0,
        25.0,
        1.0,
    );
    t_part.apply_fill(&CloseLegFill {
        trade_id: "s2".into(),
        venue: VenueId::PopDex,
        side: Side::Buy,
        qty_delta: 10.0,
    });
    t_part.apply_fill(&CloseLegFill {
        trade_id: "l2".into(),
        venue: VenueId::LighterMain,
        side: Side::Sell,
        qty_delta: 10.0,
    });
    let tr_b = t_part.evaluate();
    assert!(!tr_b.release_slot);
    assert_eq!(
        tr_b.outcome,
        CloseOutcome::PartiallyReduced {
            matched_qty: 10.0,
            order_unmatched_qty: 15.0,
            position_remaining_qty: 90.0,
            dust_remaining: false,
        }
    );

    // Subcase C: 100 plan 25 -> short 25, long 20 => short rem 75, long rem 80, net long +5!
    let mut t_imb = PartialCloseTracker::new(
        "p3".into(),
        1,
        VenueId::PopDex,
        VenueId::LighterMain,
        100.0,
        100.0,
        25.0,
        1.0,
    );
    assert!(t_imb.apply_fill(&CloseLegFill {
        trade_id: "s3".into(),
        venue: VenueId::PopDex,
        side: Side::Buy,
        qty_delta: 25.0,
    }));
    assert!(t_imb.apply_fill(&CloseLegFill {
        trade_id: "l3".into(),
        venue: VenueId::LighterMain,
        side: Side::Sell,
        qty_delta: 20.0,
    }));
    let tr_c = t_imb.evaluate();
    assert!(!tr_c.release_slot);
    assert_eq!(
        tr_c.outcome,
        CloseOutcome::NeedsReconcile {
            matched_qty: 20.0,
            order_unmatched_qty: 5.0,
            short_remaining_qty: 75.0,
            long_remaining_qty: 80.0,
            net_imbalance_signed: 5.0,
            repair_venue: VenueId::LighterMain,
            repair_side: Side::Sell,
            repair_qty: 5.0,
        }
    );

    // Reconnect replays duplicate fills -> ignored!
    assert!(!t_imb.apply_fill(&CloseLegFill {
        trade_id: "s3".into(),
        venue: VenueId::PopDex,
        side: Side::Buy,
        qty_delta: 25.0,
    }));
    // Repair order submitted -> further checks show repair_qty == 0.0 (no duplicate repair order!)
    t_imb.record_repair_submitted(VenueId::LighterMain, 5.0);
    match t_imb.evaluate().outcome {
        CloseOutcome::NeedsReconcile { repair_qty, .. } => assert!(repair_qty.abs() < 1e-12),
        other => panic!("expected NeedsReconcile with 0 pending repair, got {other:?}"),
    }
    // Late fill of 5.0 arrives on long leg -> aligned cleanly at remaining 75, slot STILL NOT released!
    assert!(t_imb.apply_fill(&CloseLegFill {
        trade_id: "l3-late".into(),
        venue: VenueId::LighterMain,
        side: Side::Sell,
        qty_delta: 5.0,
    }));
    let tr_done = t_imb.evaluate();
    assert!(!tr_done.release_slot);
    assert_eq!(
        tr_done.outcome,
        CloseOutcome::PartiallyReduced {
            matched_qty: 25.0,
            order_unmatched_qty: 0.0,
            position_remaining_qty: 75.0,
            dust_remaining: false,
        }
    );

    // Intent guard rejects stale versions, unconfirmed cancels, unknown fills, active intent collisions
    let intent = VersionedIntent {
        decision_id: "d1".into(),
        position_id: "p3".into(),
        position_version: 1,
        short_book_seq: 10,
        long_book_seq: 11,
        valid_until_us: 1_000_000,
    };
    assert_eq!(
        validate_versioned_intent(&intent, "p3", 2, 500_000, false, false, false),
        Err(IntentRejectReason::StalePositionVersion)
    );
    assert_eq!(
        validate_versioned_intent(&intent, "p3", 1, 500_000, true, false, false),
        Err(IntentRejectReason::CancelUnconfirmed)
    );
    assert_eq!(
        validate_versioned_intent(&intent, "p3", 1, 500_000, false, true, false),
        Err(IntentRejectReason::UnknownFillPending)
    );
    assert_eq!(
        validate_versioned_intent(&intent, "p3", 1, 500_000, false, false, true),
        Err(IntentRejectReason::ActiveIntentInFlight)
    );
}

/// §08 Case 5: One leg stream down, FX timeout, or insufficient depth blocks profit intents without affecting filled-leg risk handling.
#[test]
fn test_05_stream_down_fx_timeout_insufficient_depth_blocks_profit_not_risk() {
    let ts = 1_798_500_000_000_000i64;
    let ss = mk_spec(VenueId::PopDex, "KIOXIA", 0.01, 0.1, 10.0, 1.0, 3.2);
    let ls = mk_spec(VenueId::LighterMain, "KIOXIA", 0.01, 0.1, 10.0, 0.0, 0.0);
    let sc = LegContractSpec::linear_1x(VenueId::PopDex, "KIOXIA");
    let lc = LegContractSpec::linear_1x(VenueId::LighterMain, "KIOXIA");
    let sb = mk_book_snap(vec![(50.00, 10.0)], vec![(50.02, 10.0)], 1, ts);
    let lb = mk_book_snap(vec![(50.20, 10.0)], vec![(50.22, 10.0)], 1, ts);
    let base_ctx = PairQuoteContext {
        symbol: "KIOXIA",
        short_spec: &ss,
        long_spec: &ls,
        short_contract: &sc,
        long_contract: &lc,
        short_book: &sb,
        long_book: &lb,
        short_stream_ok: true,
        long_stream_ok: true,
        usdt_usd_rate: 1.0,
        fx_updated_ts_us: ts,
        now_us: ts,
        book_stale_ms: 20_000,
        max_leg_skew_ms: 5_000,
        fx_stale_ms: 60_000,
        short_fee_bps: 3.2,
        long_fee_bps: 0.0,
        fee_source: FeeSource::Estimated,
    };
    let forecast = ExitSpreadForecast::Ready {
        completed_samples: 50,
        matched_samples: 25,
        conditional_on_entry_quantile: true,
        p50_exit_x_bps: 10.0,
        p75_exit_x_bps: 15.0,
        window_stats: vec![],
    };
    let s_sched = LegFundingSchedule::hourly_top_of_hour(VenueId::PopDex, 5.0, ts);
    let l_sched = LegFundingSchedule::hourly_top_of_hour(VenueId::LighterMain, 0.0, ts);
    let exec_cost = ExecutionStatsTracker::unobserved_default(ExecMode::DualTaker);
    let cfg = CarryBasisConfig::default();
    let pos_in = ExitPositionInput {
        position_id: "p5".into(),
        position_version: 1,
        strategy_pos_qty: 5.0,
        short_reducible_qty: 5.0,
        long_reducible_qty: 5.0,
        open_reduce_orders_qty: 0.0,
        s0_usd: 52.0,
        l0_usd: 51.9,
        unamortized_open_fee_usd: 0.05,
        remaining_net_funding_usd: 1.0,
        cost_basis_known: true,
        original_decision: "hold".into(),
    };

    // 1. Stream down on short leg -> NO profit exit or entry intent
    let mut ctx_down = base_ctx.clone();
    ctx_down.short_stream_ok = false;
    let ex_down = evaluate_exit_observation(
        &cfg, &pos_in, &ctx_down, &s_sched, &l_sched, &forecast, &exec_cost, 0.0, false, None,
    );
    assert!(matches!(ex_down.decision, ExitObservationDecision::Wait { .. }));
    let en_down = evaluate_entry_second_score(
        &cfg, EntryDecisionPoint::PreMakerPlace, false, 5.0, true, "ok", &ctx_down, &s_sched,
        &l_sched, &forecast, &exec_cost, None, false, None,
    );
    assert!(matches!(en_down.shadow_action, EntryShadowAction::WouldSkipOrCancel { .. }));

    // 2. FX stale on PopDEX USDT leg -> NO profit exit or entry intent
    let mut ctx_fx = base_ctx.clone();
    ctx_fx.fx_updated_ts_us = ts - 180_000_000; // 180s > 60s fx_stale_ms
    let ex_fx = evaluate_exit_observation(
        &cfg, &pos_in, &ctx_fx, &s_sched, &l_sched, &forecast, &exec_cost, 0.0, false, None,
    );
    assert!(matches!(ex_fx.decision, ExitObservationDecision::Wait { .. }));

    // 3. Insufficient depth on exit & entry -> NO profit intent (0.05 units = $2.50 < $10 min_notional)
    let thin_sb = mk_book_snap(vec![(50.00, 0.05)], vec![(50.02, 0.05)], 1, ts);
    let mut ctx_thin = base_ctx.clone();
    ctx_thin.short_book = &thin_sb;
    let ex_thin = evaluate_exit_observation(
        &cfg, &pos_in, &ctx_thin, &s_sched, &l_sched, &forecast, &exec_cost, 0.0, false, None,
    );
    assert!(matches!(ex_thin.decision, ExitObservationDecision::Wait { .. }));
    assert!(
        ex_thin.tiers.iter().any(|t| t.reject_reason.as_deref().unwrap_or("").contains("InsufficientDepth")),
        "expected InsufficientDepth rejection on full tier: {:?}",
        ex_thin.tiers
    );
    let en_thin = evaluate_entry_second_score(
        &cfg, EntryDecisionPoint::PreMakerPlace, false, 5.0, true, "ok", &ctx_thin, &s_sched,
        &l_sched, &forecast, &exec_cost, None, false, None,
    );
    assert!(matches!(en_thin.shadow_action, EntryShadowAction::WouldSkipOrCancel { .. }));

    // 4. FirstLegFilled STILL unconditionally proceeds to hedge even under stream down / FX stale / thin book!
    let hedge_res = evaluate_entry_second_score(
        &cfg,
        EntryDecisionPoint::FirstLegFilled,
        false,
        5.0,
        true,
        "ok",
        &ctx_down,
        &s_sched,
        &l_sched,
        &forecast,
        &exec_cost,
        None,
        true, // even with fill gap active!
        Some(FirstLegFillContext {
            matched_qty: 0.0,
            unhedged_exposure_qty: 5.0,
            reserved_hedge_budget_usd: 250.0,
        }),
    );
    assert!(matches!(
        hedge_res.shadow_action,
        EntryShadowAction::ProceedHedge { unhedged_exposure_qty, .. } if (unhedged_exposure_qty - 5.0).abs() < 1e-9
    ));

    // 5. Emergency single-leg safety guard still triggers regardless of stream/depth issues
    let mut carry_cfg = CarryStrategyConfig::default();
    carry_cfg.max_adverse_move_pct = 45.0;
    let carry_pos = CarryPosition {
        symbol: "KIOXIA".into(),
        short_venue: VenueId::PopDex,
        long_venue: VenueId::LighterMain,
        qty: 5.0,
        notional_usd: 250.0,
        short_entry_px: 50.0,
        long_entry_px: 50.0,
        entry_basis_bps: 0.0,
        roundtrip_fee_bps: 3.2,
        opened_ts_us: ts,
        last_update_ts_us: ts,
        last_live_apr_pct: 10.0,
        last_hist24_apr_pct: 10.0,
        last_hist72_apr_pct: 10.0,
        last_exit_basis_bps: 0.0,
        est_cum_funding_usd: 0.0,
        short_move_pct: 0.0,
        min_liq_dist_pct: None,
        min_venue_free_ratio: None,
        stale_live_streak: 0,
        severe_flip_streak: 0,
        last_trade_ts_us: ts,
        position_id: "p5".into(),
        version: 1,
    };
    let (dec, _) = evaluate_single_leg_safety_with_collateral(
        &carry_cfg,
        &carry_pos,
        Some(75.0), // +50% short squeeze!
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    assert_eq!(dec, ExitDecision::Exit("short_squeeze_guard"));
}

/// §08 Case 6: Before top-of-hour one leg pays while the other has not settled; settled flows replace estimates without double-deducting.
#[test]
fn test_06_funding_before_top_of_hour_one_leg_settled_other_unsettled() {
    // 10:50 UTC -> wait 1h until 11:50 UTC:
    // - Short leg (1h discrete, settles at 11:00 UTC) settles ONCE in window (+30% APR => +$0.3425 on $10k)
    // - Long leg (8h discrete, next settlement 16:00 UTC) does NOT settle in window => $0.00!
    let t_1050 = 1_798_541_400_000_000i64; // exact 10:50:00
    let t_1100 = t_1050 + 600_000_000;
    let t_1600 = t_1100 + 5 * 3_600_000_000;
    let short_sched = LegFundingSchedule {
        venue: VenueId::HlMain,
        live_apr_pct: 30.0,
        interval_hours: 1,
        next_settlement_ts_us: t_1100,
        is_continuous: false,
    };
    let long_sched = LegFundingSchedule {
        venue: VenueId::PopDex,
        live_apr_pct: 20.0,
        interval_hours: 8,
        next_settlement_ts_us: t_1600,
        is_continuous: false,
    };
    let (wait_usd, s_hits, l_hits) = expected_wait_net_funding_usd(
        100.0,
        100.0, // $10,000 notional
        t_1050,
        3_600_000_000,
        &short_sched,
        &long_sched,
    );
    assert_eq!(s_hits, 1);
    assert_eq!(l_hits, 0);
    let expected_s = 10_000.0 * 0.30 / 8760.0;
    assert!((wait_usd - expected_s).abs() < 1e-9);

    // Holding window attribution: position held 10:40..10:55 (closed before 11:00) gets 0 on discrete 1h leg!
    assert_eq!(
        attribute_window_leg_funding(t_1050 - 600_000_000, t_1050 + 300_000_000, t_1100, 3600, false, 0.50),
        0.0
    );
    // Position held 10:40..11:05 captures the 11:00 settlement!
    assert_eq!(
        attribute_window_leg_funding(t_1050 - 600_000_000, t_1100 + 300_000_000, t_1100, 3600, false, 0.50),
        0.50
    );

    // Ledger replacement: estimate +$0.34 for window 11:00 is REPLACED (never added twice!) when settled +$0.31 arrives
    let mut led = CashflowLedger::new();
    let pid = "pos-fund-replace";
    led.register_position(
        pid,
        "ETH",
        LegContractSpec::linear_1x(VenueId::HlMain, "ETH"),
        LegContractSpec::linear_1x(VenueId::PopDex, "ETH"),
        false,
    );
    let win_id = (t_1100 / 1_000_000) / 3600 * 3600;
    led.ingest_funding(LedgerFundingInput {
        position_id: pid.into(),
        account_alias: "hl_unified".into(),
        venue: VenueId::HlMain,
        symbol: "ETH".into(),
        settlement_id: "est-1100".into(),
        window_id: win_id,
        amount_quote: 0.34,
        fx_to_usd: 1.0,
        fx_reliable: true,
        is_settled: false,
        ts_us: t_1100,
    });
    assert!((led.summary(pid).unwrap().remaining_net_funding_usd - 0.34).abs() < 1e-9);

    // Authoritative settlement arrives for the same window -> replaces 0.34 with 0.31 (NOT 0.65!)
    led.ingest_funding(LedgerFundingInput {
        position_id: pid.into(),
        account_alias: "hl_unified".into(),
        venue: VenueId::HlMain,
        symbol: "ETH".into(),
        settlement_id: "hl-settle-1100".into(),
        window_id: win_id,
        amount_quote: 0.31,
        fx_to_usd: 1.0,
        fx_reliable: true,
        is_settled: true,
        ts_us: t_1100 + 5_000_000,
    });
    // Replaying the same settlement ID is a no-op
    assert!(!led.ingest_funding(LedgerFundingInput {
        position_id: pid.into(),
        account_alias: "hl_unified".into(),
        venue: VenueId::HlMain,
        symbol: "ETH".into(),
        settlement_id: "hl-settle-1100".into(),
        window_id: win_id,
        amount_quote: 0.31,
        fx_to_usd: 1.0,
        fx_reliable: true,
        is_settled: true,
        ts_us: t_1100 + 5_000_000,
    }));
    let sum = led.summary(pid).unwrap();
    assert!((sum.remaining_net_funding_usd - 0.31).abs() < 1e-9);
    assert_eq!(sum.funding_source, FundingSource::Settled);

    // §04 worked example verification: X widens 6bp, funding 30% APR (0.3425bp/h) => hold_delta ~ -5.66bp
    let hd = compute_hold_delta_usd(100.0, 0.0, 0.06, expected_s, 0.0, 0.0, 0.0);
    assert!((hd - (-6.0 + expected_s)).abs() < 1e-9);
    assert!(((hd / 10_000.0 * 1e4) - (-5.6575)).abs() < 0.01);
}

/// §08 Case 8 + §03/§07 history invariants: config gating, legacy state restart, full-disk sink isolation, lookahead isolation.
#[test]
fn test_08_config_off_legacy_state_full_disk_and_lookahead_isolation() {
    // 1. Omitting `[carry.basis]` defaults strictly to `BasisMode::Off`
    let cfg_default: CarryStrategyConfig = toml::from_str("enabled = true\n").unwrap();
    assert_eq!(cfg_default.basis.mode, BasisMode::Off);

    // 2. `[carry.basis]` with `mode = "observe"` parses cleanly
    let cfg_obs: CarryStrategyConfig = toml::from_str(
        r#"
enabled = true
[basis]
mode = "observe"
observe_interval_ms = 1000
history_hours = [6, 24, 72]
forecast_minutes = 60
exit_sizes_pct = [100, 50, 25]
"#,
    )
    .unwrap();
    assert_eq!(cfg_obs.basis.mode, BasisMode::Observe);
    assert_eq!(cfg_obs.basis.history_hours, vec![6, 24, 72]);
    assert_eq!(cfg_obs.basis.exit_sizes_pct, vec![100, 50, 25]);

    // 3. First version strictly rejects any mode other than `off` / `observe`!
    let bad_mode = toml::from_str::<CarryStrategyConfig>(
        r#"
[basis]
mode = "live"
"#,
    );
    assert!(bad_mode.is_err(), "v1 must reject non off/observe modes");

    // 4. Legacy `carry_state.json` (missing `position_id` and `version`) parses cleanly & adopts existing positions
    let legacy_json = r#"{
        "updated_ts_us": 1798559677712284,
        "enabled": true,
        "rebalance_interval_sec": 300,
        "max_active_positions": 15,
        "max_equity_positions": 4,
        "position_notional_usd": 450.0,
        "portfolio_notional_usd": 322.8,
        "weighted_live_apr_pct": 10.0,
        "weighted_hist_apr_pct": 20.0,
        "est_daily_usd": 0.1,
        "total_est_accrued_usd": 3.76,
        "active_positions": [{
            "symbol": "KIOXIA",
            "short_venue": "popdex",
            "long_venue": "lighter-main",
            "qty": 6.22,
            "notional_usd": 322.8,
            "short_entry_px": 57.38,
            "long_entry_px": 57.245,
            "entry_basis_bps": 15.75,
            "roundtrip_fee_bps": 2.0,
            "opened_ts_us": 1798039868849841,
            "last_update_ts_us": 1798559564891582,
            "last_live_apr_pct": -10.0,
            "last_hist24_apr_pct": 19.8,
            "last_hist72_apr_pct": 47.6,
            "last_exit_basis_bps": 14.34,
            "est_cum_funding_usd": 3.76
        }],
        "top_candidates": []
    }"#;
    let mut parsed: CarryStateFile = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(parsed.active_positions.len(), 1);
    parsed.active_positions[0].ensure_identity();
    assert!(!parsed.active_positions[0].position_id.is_empty());
    assert_eq!(parsed.active_positions[0].version, 1);

    // 5. Full/unwritable log sink (`/dev/full` triggers ENOSPC on Linux): never panics, never blocks!
    let full_sink = BasisEventSink::new("/dev", "full", "full", 32, 64);
    let hdr = BasisEventHeader::new(
        1_798_500_000_000_000,
        "deadbeef01234567",
        "dec-1".into(),
        Some("p1".into()),
        1,
        "KIOXIA",
        VenueId::PopDex,
        VenueId::LighterMain,
    );
    let env = BasisEventEnvelope {
        event_kind: "exit_observation".into(),
        header: hdr,
        payload: serde_json::json!({"ok": true}),
    };
    for i in 0..40 {
        full_sink.enqueue_observation(format!("k{i}"), &env);
    }
    full_sink.enqueue_ledger(&env);
    full_sink.flush_all_sync();
    let health = full_sink.health();
    assert!(health.quote_dropped > 0, "bounded queue must drop/bound without growing unboundedly");
    assert!(health.write_errors >= 1, "ENOSPC must be counted cleanly");
    assert!(health.fill_gap_active, "ledger write failure must flag fill gap");

    // 6. Strict lookahead isolation & session/direction separation in BasisHistoryStore
    let mut hist = BasisHistoryStore::new();
    let key_fwd = HistoryGroupKey {
        symbol: "ETH".into(),
        short_venue: VenueId::HlMain,
        long_venue: VenueId::LighterMain,
        session: SessionBucket::Crypto24h,
        size_bucket_usd: 450,
    };
    let key_rev = HistoryGroupKey {
        short_venue: VenueId::LighterMain,
        long_venue: VenueId::HlMain,
        ..key_fwd.clone()
    };
    let base_s = 1_798_500_000i64 - (1_798_500_000i64 % 60);
    // Record 90 minutes of samples (0..90), then ask for forecast at minute 65 (only 0..5 -> 60..65 completed!)
    for m in 0..90i64 {
        let ts_us = (base_s + m * 60) * 1_000_000;
        // Future samples (m >= 70) have extreme exit_x = +500bp to prove zero leakage!
        let exit_x = if m >= 70 { 500.0 } else { 2.0 };
        hist.record_sample(key_fwd.clone(), ts_us, 10.0, exit_x, 72);
    }
    let now_65 = (base_s + 65 * 60) * 1_000_000;
    // At minute 65, only 6 completed 60-min pairs (0->60 .. 5->65) exist -> < 24 required -> InsufficientHistory!
    let fc_early = hist.forecast_exit_x(&key_fwd, now_65, 10.0, &[6, 24, 72], 60, 24);
    assert!(matches!(
        fc_early,
        ExitSpreadForecast::InsufficientHistory { available_samples: 6, .. }
    ));
    // With min_samples = 5 at minute 65, forecast must ONLY see exit_x == 2.0 (never future 500.0!)
    let fc_safe = hist.forecast_exit_x(&key_fwd, now_65, 10.0, &[6, 24, 72], 60, 5);
    match fc_safe {
        ExitSpreadForecast::Ready {
            p50_exit_x_bps,
            p75_exit_x_bps,
            ..
        } => {
            assert!((p50_exit_x_bps - 2.0).abs() < 1e-9);
            assert!((p75_exit_x_bps - 2.0).abs() < 1e-9);
        }
        other => panic!("expected Ready with zero lookahead, got {other:?}"),
    }
    // Reverse direction has 0 samples (strictly separate!)
    let fc_rev = hist.forecast_exit_x(&key_rev, now_65, 10.0, &[6, 24, 72], 60, 1);
    assert!(matches!(
        fc_rev,
        ExitSpreadForecast::InsufficientHistory { available_samples: 0, .. }
    ));
}

#[test]
fn test_09_disk_throttle_gzip_rotation_and_live_funding_accrual_sync() {
    // 1. Coarse action_sig prevents floating-point jitter in InsufficientDepth / max_impact from spamming 1Hz writes.
    let tmp_dir = std::env::temp_dir().join(format!("arb_basis_t09_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let _ = std::fs::create_dir_all(&tmp_dir);

    let mut cfg = CarryBasisConfig::default();
    cfg.mode = BasisMode::Observe;
    let obs = BasisObserver::new(cfg, tmp_dir.to_str().unwrap());

    let base_ts = 1_798_600_000_000_000i64;
    let make_res = |decision: ExitObservationDecision, net_bps: f64| ExitObservationResult {
        symbol: "LIT".into(),
        short_venue: VenueId::HlMain,
        long_venue: VenueId::Arcus,
        strategy_pos_qty: 74.0,
        safe_reducible_cap_qty: 74.0,
        max_impact_feasible_qty: 30.0,
        forecast: ExitSpreadForecast::InsufficientHistory {
            available_samples: 0,
            required_samples: 24,
            window_stats: vec![],
        },
        exec_cost: ExecutionStatsTracker::unobserved_default(ExecMode::DualTaker),
        short_settlement_hits_in_horizon: 1,
        long_settlement_hits_in_horizon: 1,
        tiers: vec![ExitTierEval {
            tier_label: "100pct".into(),
            qty: 74.0,
            remaining_qty: 0.0,
            quote_ok: true,
            short_vwap_usd: Some(2.2),
            long_vwap_usd: Some(2.2),
            short_impact_bps: Some(1.0),
            long_impact_bps: Some(1.0),
            exit_x_bps: Some(0.0),
            gross_basis_usd: Some(0.0),
            allocated_open_fee_usd: Some(0.0),
            exit_fee_usd: Some(0.0),
            net_basis_usd: Some(0.0),
            net_basis_bps: Some(net_bps),
            allocated_funding_usd: Some(0.0),
            trade_net_pnl_usd: Some(0.0),
            expected_wait_funding_usd: Some(0.0),
            hold_delta_p50_usd: None,
            hold_delta_p75_usd: None,
            expected_realizable_usd: None,
            threshold_evals: vec![],
            qualified: false,
            reject_reason: None,
        }],
        original_decision: "hold".into(),
        decision,
        first_signal_ts_us: None,
        wait_secs_since_first_signal: 0.0,
    };

    // Emit 10 consecutive 1s updates with jittering InsufficientDepth VWAP -> ONLY first writes!
    for i in 0..10i64 {
        let r = make_res(
            ExitObservationDecision::Wait {
                reason: format!(
                    "short_book:hl-main:InsufficientDepth {{ requested_qty: 74.0, available_qty: 52.0, partial_vwap_px: Some({:.6}) }}",
                    2.2000 + i as f64 * 0.0001
                ),
            },
            -10.0 + i as f64 * 0.1,
        );
        obs.record_exit_observation("pos-lit", 1, base_ts + i * 1_000_000, &r, None, None);
        obs.sink.flush_all_sync();
    }
    assert_eq!(
        obs.sink.health().events_written,
        1,
        "jittering float details inside Wait reason must not spam 1Hz disk writes"
    );

    // Emit 10 consecutive 1s updates of RecommendReduce max_impact with jittering qty -> writes once on transition!
    for i in 0..10i64 {
        let r = make_res(
            ExitObservationDecision::RecommendReduce {
                tier_label: "max_impact".into(),
                qty: 30.0 + i as f64 * 0.1,
                remaining_qty: 44.0 - i as f64 * 0.1,
                expected_realizable_usd: 0.5,
                trade_net_pnl_usd: 1.0,
                net_basis_bps: 8.0,
                hold_delta_p75_usd: -0.1,
                triggered_threshold_bps: 5.0,
            },
            8.0,
        );
        obs.record_exit_observation("pos-lit", 1, base_ts + (15 + i) * 1_000_000, &r, None, None);
        obs.sink.flush_all_sync();
    }
    assert_eq!(
        obs.sink.health().events_written,
        2,
        "transition to max_impact writes once; jittering qty within 30s is throttled"
    );

    // At +60s heartbeat -> writes cleanly
    let r_hb = make_res(
        ExitObservationDecision::RecommendReduce {
            tier_label: "max_impact".into(),
            qty: 31.0,
            remaining_qty: 43.0,
            expected_realizable_usd: 0.5,
            trade_net_pnl_usd: 1.0,
            net_basis_bps: 8.0,
            hold_delta_p75_usd: -0.1,
            triggered_threshold_bps: 5.0,
        },
        8.0,
    );
    obs.record_exit_observation("pos-lit", 1, base_ts + 80 * 1_000_000, &r_hb, None, None);
    obs.sink.flush_all_sync();
    assert_eq!(obs.sink.health().events_written, 3);

    // 2. Test shard rotation + gzip compression
    let rotated = obs.sink.rotate_event_log_if_over(10, 4);
    assert!(rotated.is_some(), "file over threshold must rotate");
    // Wait briefly for background gzip thread
    let rot_path = rotated.unwrap();
    let gz_path = PathBuf::from(format!("{}.gz", rot_path.display()));
    for _ in 0..40 {
        if gz_path.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(gz_path.exists(), "rotated shard should be gzip-compressed");
    assert!(!rot_path.exists(), "uncompressed rotated file replaced by .gz");

    // 3. Test live negative funding accrual sync & settled replacement in CashflowLedger
    let mut ledger = CashflowLedger::new();
    let s_spec = LegContractSpec::linear_1x(VenueId::PopDex, "DRAM");
    let l_spec = LegContractSpec::linear_1x(VenueId::HlXyz, "DRAM");
    ledger.register_position("pos-dram", "DRAM", s_spec, l_spec, false);
    ledger.ingest_funding(LedgerFundingInput {
        position_id: "pos-dram".into(),
        symbol: "DRAM".into(),
        account_alias: VenueId::PopDex.account_alias().into(),
        venue: VenueId::PopDex,
        window_id: 0,
        settlement_id: "seed-est".into(),
        ts_us: base_ts - 3600 * 1_000_000,
        amount_quote: 0.04,
        fx_to_usd: 1.0,
        fx_reliable: true,
        is_settled: false,
    });
    // Negative funding flip accrual on window 500_000 (short leg paying -0.168)
    let win = base_ts / 3_600_000_000;
    ledger.ingest_funding(LedgerFundingInput {
        position_id: "pos-dram".into(),
        symbol: "DRAM".into(),
        account_alias: VenueId::PopDex.account_alias().into(),
        venue: VenueId::PopDex,
        window_id: win,
        settlement_id: "est-accrual-1".into(),
        ts_us: base_ts,
        amount_quote: -0.168,
        fx_to_usd: 1.0,
        fx_reliable: true,
        is_settled: false,
    });
    let sum_est = ledger.summary("pos-dram").unwrap();
    assert!((sum_est.remaining_net_funding_usd - (0.04 - 0.168)).abs() < 1e-9);

    // Authoritative settled flow arrives for same (venue, window_id) -> replaces -0.168 cleanly!
    ledger.ingest_funding(LedgerFundingInput {
        position_id: "pos-dram".into(),
        symbol: "DRAM".into(),
        account_alias: VenueId::PopDex.account_alias().into(),
        venue: VenueId::PopDex,
        window_id: win,
        settlement_id: "settled-1".into(),
        ts_us: base_ts + 1000,
        amount_quote: -0.150,
        fx_to_usd: 1.0,
        fx_reliable: true,
        is_settled: true,
    });
    let sum_set = ledger.summary("pos-dram").unwrap();
    assert!((sum_set.remaining_net_funding_usd - (0.04 - 0.150)).abs() < 1e-9);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_10_exit_live_config_and_history_persistence_roundtrip() {
    let cfg: CarryStrategyConfig = toml::from_str(
        r#"
enabled = true
[basis]
mode = "exit_live"
entry_eval_hold_hours = 24.0
live_exit_min_threshold_bps = 10.0
live_exit_confirm_secs = 3
live_exit_retry_cooldown_sec = 90
live_exit_reopen_cooldown_sec = 1800
live_exit_max_per_hour = 6
live_exit_whitelist = ["KIOXIA", "DRAM"]
"#,
    )
    .unwrap();
    assert_eq!(cfg.basis.mode, BasisMode::ExitLive);
    assert!(cfg.basis.mode.is_active());
    assert!(cfg.basis.mode.is_exit_live());
    assert!((cfg.basis.entry_eval_hold_hours - 24.0).abs() < 1e-9);
    assert!((cfg.basis.live_exit_min_threshold_bps - 10.0).abs() < 1e-9);
    assert_eq!(cfg.basis.live_exit_confirm_secs, 3);
    assert_eq!(cfg.basis.live_exit_max_per_hour, 6);
    assert_eq!(cfg.basis.live_exit_whitelist, vec!["KIOXIA", "DRAM"]);

    // History store persists fresh samples atomically and prunes stale slots on reload
    let tmp_dir = std::env::temp_dir().join(format!("arb_basis_t10_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let _ = std::fs::create_dir_all(&tmp_dir);
    let hist_path = tmp_dir.join("basis_history.json");

    let mut store = BasisHistoryStore::new();
    let k = HistoryGroupKey {
        symbol: "KIOXIA".into(),
        short_venue: VenueId::PopDex,
        long_venue: VenueId::LighterMain,
        session: SessionBucket::Crypto24h,
        size_bucket_usd: 300,
    };
    let base_s = 1_798_600_000i64 - (1_798_600_000i64 % 60);
    // Old slot 80h ago + 75 fresh consecutive minutes
    store.record_sample(k.clone(), (base_s - 80 * 3600) * 1_000_000, 12.0, 4.0, 100);
    for m in 0..75i64 {
        store.record_sample(
            k.clone(),
            (base_s + m * 60) * 1_000_000,
            10.0 + (m % 5) as f64,
            3.0,
            100,
        );
    }
    store.save_to_file(&hist_path).unwrap();

    let now_us = (base_s + 74 * 60) * 1_000_000;
    let loaded = BasisHistoryStore::load_from_file(&hist_path, now_us, 72);
    assert_eq!(loaded.total_groups(), 1);
    assert_eq!(
        loaded.total_samples(),
        75,
        "expired 80h-old slot must be pruned while 75 fresh slots survive restart"
    );
    let fc = loaded.forecast_exit_x(&k, now_us, 11.0, &[6, 24, 72], 60, 10);
    assert!(matches!(fc, ExitSpreadForecast::Ready { .. }));

    // Corrupt file falls back cleanly to empty store without panic
    std::fs::write(&hist_path, "{broken-json").unwrap();
    let corrupt_loaded = BasisHistoryStore::load_from_file(&hist_path, now_us, 72);
    assert_eq!(corrupt_loaded.total_samples(), 0);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_11_entry_second_score_24h_carry_horizon() {
    let ts = 1_798_600_000_000_000i64;
    let ss = mk_spec(VenueId::HlMain, "ETH", 0.01, 0.01, 10.0, 1.0, 3.0);
    let ls = mk_spec(VenueId::LighterMain, "ETH", 0.01, 0.01, 10.0, 0.0, 0.0);
    let sc = LegContractSpec::linear_1x(VenueId::HlMain, "ETH");
    let lc = LegContractSpec::linear_1x(VenueId::LighterMain, "ETH");
    let sb = mk_book_snap(vec![(3000.0, 10.0)], vec![(3000.5, 10.0)], 1, ts);
    let lb = mk_book_snap(vec![(2999.5, 10.0)], vec![(3000.0, 10.0)], 1, ts);
    let ctx = PairQuoteContext {
        symbol: "ETH",
        short_spec: &ss,
        long_spec: &ls,
        short_contract: &sc,
        long_contract: &lc,
        short_book: &sb,
        long_book: &lb,
        short_stream_ok: true,
        long_stream_ok: true,
        usdt_usd_rate: 1.0,
        fx_updated_ts_us: ts,
        now_us: ts,
        book_stale_ms: 20_000,
        max_leg_skew_ms: 5_000,
        fx_stale_ms: 60_000,
        short_fee_bps: 1.0,
        long_fee_bps: 0.0,
        fee_source: FeeSource::Estimated,
    };
    let forecast = ExitSpreadForecast::Ready {
        completed_samples: 40,
        matched_samples: 20,
        conditional_on_entry_quantile: true,
        p50_exit_x_bps: 0.5,
        p75_exit_x_bps: 1.5,
        window_stats: vec![],
    };
    let exec_cost = ExecutionStatsTracker::unobserved_default(ExecMode::MakerHedge);
    let cfg = CarryBasisConfig::default(); // entry_eval_hold_hours = 24.0

    // Positive 40% APR Carry (~10.96bp/24h) vs 2bp roundtrip fees + 1.5bp exit_x + 2bp slippage -> Proceed!
    let s_good = LegFundingSchedule::hourly_top_of_hour(VenueId::HlMain, 45.0, ts);
    let l_good = LegFundingSchedule::hourly_top_of_hour(VenueId::LighterMain, 5.0, ts);
    let good = evaluate_entry_second_score(
        &cfg,
        EntryDecisionPoint::CandidateRank,
        false,
        0.1,
        true,
        "ok",
        &ctx,
        &s_good,
        &l_good,
        &forecast,
        &exec_cost,
        None,
        false,
        None,
    );
    assert!((good.eval_hold_hours - 24.0).abs() < 1e-9);
    assert!(
        matches!(good.shadow_action, EntryShadowAction::Proceed),
        "expected Proceed on +40% APR Carry over 24h horizon, got {:?}",
        good
    );
    assert!(good.expected_net_p75_bps.unwrap() > 0.0);

    // Bad entry trap: huge -25bp adverse entry spread + low +5% APR -> WouldSkipOrCancel!
    let sb_bad = mk_book_snap(vec![(2992.5, 10.0)], vec![(2993.0, 10.0)], 1, ts);
    let mut ctx_bad = ctx.clone();
    ctx_bad.short_book = &sb_bad;
    let s_low = LegFundingSchedule::hourly_top_of_hour(VenueId::HlMain, 5.0, ts);
    let l_low = LegFundingSchedule::hourly_top_of_hour(VenueId::LighterMain, 0.0, ts);
    let bad = evaluate_entry_second_score(
        &cfg,
        EntryDecisionPoint::CandidateRank,
        false,
        0.1,
        true,
        "ok",
        &ctx_bad,
        &s_low,
        &l_low,
        &forecast,
        &exec_cost,
        None,
        false,
        None,
    );
    assert!(
        matches!(bad.shadow_action, EntryShadowAction::WouldSkipOrCancel { .. }),
        "expected WouldSkipOrCancel on -25bp adverse spread trap, got {:?}",
        bad
    );
}

#[test]
fn test_12_live_exit_intent_confirm_dynamic_apr_whitelist_cooldown_and_rate_limit() {
    let tmp_dir = std::env::temp_dir().join(format!("arb_basis_t12_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let _ = std::fs::create_dir_all(&tmp_dir);

    let mk_decision = |net_bps: f64| ExitObservationDecision::RecommendReduce {
        tier_label: "100pct".into(),
        qty: 10.0,
        remaining_qty: 0.0,
        expected_realizable_usd: 0.50,
        trade_net_pnl_usd: 0.60,
        net_basis_bps: net_bps,
        hold_delta_p75_usd: -0.25,
        triggered_threshold_bps: 5.0,
    };
    let t0 = 1_798_600_000_000_000i64;

    // 1. Observe mode never emits a live exit intent.
    let mut cfg_obs = CarryBasisConfig::default();
    cfg_obs.mode = BasisMode::Observe;
    let obs_ro = BasisObserver::new(cfg_obs, tmp_dir.to_str().unwrap());
    assert!(obs_ro
        .check_live_exit_intent(
            "p1",
            1,
            "KIOXIA",
            VenueId::PopDex,
            VenueId::LighterMain,
            1,
            1,
            5.0,
            25.0,
            3.0,
            &mk_decision(20.0),
            t0 + 10_000_000,
        )
        .is_none());

    // 2. ExitLive mode: 3s confirmation, dynamic high-APR re-entry guard, retry cooldown, hourly rate limit.
    let mut cfg = CarryBasisConfig::default();
    cfg.mode = BasisMode::ExitLive;
    cfg.live_exit_min_threshold_bps = 10.0;
    cfg.live_exit_confirm_secs = 3;
    cfg.live_exit_retry_cooldown_sec = 90;
    cfg.live_exit_max_per_hour = 2;
    let obs = BasisObserver::new(cfg, tmp_dir.to_str().unwrap());

    // Low APR (5% < 25% min_entry): req = 10.0bp; 12.0bp passes ONLY after 3s sustained!
    assert!(obs
        .check_live_exit_intent(
            "p1", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 4.0,
            &mk_decision(12.0), t0,
        )
        .is_none());
    assert!(obs
        .check_live_exit_intent(
            "p1", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 4.0,
            &mk_decision(12.0), t0 + 2_000_000,
        )
        .is_none());
    let intent_low = obs
        .check_live_exit_intent(
            "p1", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 4.0,
            &mk_decision(12.0), t0 + 3_000_000,
        )
        .expect("should confirm after 3s sustained");
    assert!((intent_low.required_net_basis_bps - 10.0).abs() < 1e-9);
    assert_eq!(intent_low.tier_label, "100pct");

    // High APR (60% >= 25% min_entry, roundtrip_fee = 5bp): req = 10 + 5 = 15bp!
    // 12bp is rejected; 16bp confirms after 3s with required_net_basis_bps = 15bp.
    assert!(obs
        .check_live_exit_intent(
            "p2", 1, "DRAM", VenueId::PopDex, VenueId::HlXyz, 1, 1, 60.0, 25.0, 5.0,
            &mk_decision(12.0), t0,
        )
        .is_none());
    assert!(obs
        .check_live_exit_intent(
            "p2", 1, "DRAM", VenueId::PopDex, VenueId::HlXyz, 1, 1, 60.0, 25.0, 5.0,
            &mk_decision(16.0), t0,
        )
        .is_none());
    let intent_hi = obs
        .check_live_exit_intent(
            "p2", 1, "DRAM", VenueId::PopDex, VenueId::HlXyz, 1, 1, 60.0, 25.0, 5.0,
            &mk_decision(16.0), t0 + 3_000_000,
        )
        .expect("high-APR position must clear 10 + roundtrip_fee=15bp");
    assert!((intent_hi.required_net_basis_bps - 15.0).abs() < 1e-9);

    // Retry cooldown blocks p1 for 90s, then allows re-confirmation
    obs.record_live_exit_cooldown("p1", t0 + 3_000_000);
    assert!(obs
        .check_live_exit_intent(
            "p1", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 4.0,
            &mk_decision(12.0), t0 + 30_000_000,
        )
        .is_none());
    let t_after_cd = t0 + 95_000_000;
    assert!(obs
        .check_live_exit_intent(
            "p1", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 4.0,
            &mk_decision(12.0), t_after_cd,
        )
        .is_none());
    assert!(obs
        .check_live_exit_intent(
            "p1", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 4.0,
            &mk_decision(12.0), t_after_cd + 3_000_000,
        )
        .is_some());

    // Rolling 1h rate limit (max = 2) blocks 3rd exit and increments skipped_rate_limit
    obs.record_live_exit_fill_ts(t_after_cd);
    obs.record_live_exit_fill_ts(t_after_cd + 1_000_000);
    assert!(obs
        .check_live_exit_intent(
            "p1", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 4.0,
            &mk_decision(12.0), t_after_cd + 4_000_000,
        )
        .is_none());
    assert_eq!(obs.live_exit_stats.lock().skipped_rate_limit, 1);

    // Whitelist filter
    let mut cfg_wl = CarryBasisConfig::default();
    cfg_wl.mode = BasisMode::ExitLive;
    cfg_wl.live_exit_confirm_secs = 0;
    cfg_wl.live_exit_whitelist = vec!["KIOXIA".into()];
    let obs_wl = BasisObserver::new(cfg_wl, tmp_dir.to_str().unwrap());
    assert!(obs_wl
        .check_live_exit_intent(
            "p3", 1, "DRAM", VenueId::PopDex, VenueId::HlXyz, 1, 1, 5.0, 25.0, 3.0,
            &mk_decision(20.0), t0,
        )
        .is_none());
    assert!(obs_wl
        .check_live_exit_intent(
            "p4", 1, "KIOXIA", VenueId::PopDex, VenueId::LighterMain, 1, 1, 5.0, 25.0, 3.0,
            &mk_decision(20.0), t0,
        )
        .is_some());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
