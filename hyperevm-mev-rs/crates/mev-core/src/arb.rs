use crate::config::{ResolvedPool, ScannerConfig, TokenConfig};
use crate::math::PoolState;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BboQuote {
    pub bid: f64,
    pub ask: f64,
    pub ts_ms: i64,
}

impl BboQuote {
    pub fn mid(&self) -> f64 {
        0.5 * (self.bid + self.ask)
    }
    pub fn is_valid(&self) -> bool {
        self.bid > 0.0 && self.ask >= self.bid && self.bid.is_finite() && self.ask.is_finite()
    }
}

/// Single price level from HyperCore L2 orderbook (`l2Book` WS channel).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct L2Level {
    pub px: f64,
    pub sz: f64,
}

/// Top-of-book + multi-level HyperCore L2 snapshot for exact executable cross-layer sweep sizing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct L2BookSnapshot {
    /// Descending by price (`bids[0]` is best bid)
    pub bids: Vec<L2Level>,
    /// Ascending by price (`asks[0]` is best ask)
    pub asks: Vec<L2Level>,
    pub ts_ms: i64,
}

impl L2BookSnapshot {
    pub fn bbo(&self) -> Option<BboQuote> {
        let b = self.bids.first()?;
        let a = self.asks.first()?;
        let q = BboQuote {
            bid: b.px,
            ask: a.px,
            ts_ms: self.ts_ms,
        };
        if q.is_valid() {
            Some(q)
        } else {
            None
        }
    }

    pub fn top_bid_depth_usd(&self) -> f64 {
        self.bids
            .first()
            .map(|l| (l.px * l.sz).max(0.0))
            .unwrap_or(0.0)
    }

    pub fn top_ask_depth_usd(&self) -> f64 {
        self.asks
            .first()
            .map(|l| (l.px * l.sz).max(0.0))
            .unwrap_or(0.0)
    }

    /// Simulates selling `base_qty` aggressively into HyperCore `bids`.
    /// Returns `Some((proceeds_quote, vwap_px, impact_bps_vs_best_bid))` or `None` if L2 depth is insufficient.
    pub fn sweep_sell_base(&self, base_qty: f64) -> Option<(f64, f64, f64)> {
        if !(base_qty > 0.0 && base_qty.is_finite()) {
            return None;
        }
        let top_bid = self.bids.first()?.px;
        if !(top_bid > 0.0 && top_bid.is_finite()) {
            return None;
        }
        let mut rem = base_qty;
        let mut proceeds = 0.0_f64;
        for lvl in &self.bids {
            if !(lvl.px > 0.0 && lvl.sz > 0.0) {
                continue;
            }
            let take = rem.min(lvl.sz);
            proceeds += take * lvl.px;
            rem -= take;
            if rem <= 1e-12 {
                break;
            }
        }
        if rem > base_qty * 1e-6 {
            return None;
        }
        let vwap = proceeds / base_qty;
        let impact_bps = ((top_bid - vwap) / top_bid).max(0.0) * 10_000.0;
        Some((proceeds, vwap, impact_bps))
    }

    /// Simulates buying base by spending `quote_spend` aggressively across HyperCore `asks`.
    /// Returns `Some((base_bought, vwap_px, impact_bps_vs_best_ask))` or `None` if L2 depth is insufficient.
    pub fn sweep_buy_with_quote(&self, quote_spend: f64) -> Option<(f64, f64, f64)> {
        if !(quote_spend > 0.0 && quote_spend.is_finite()) {
            return None;
        }
        let top_ask = self.asks.first()?.px;
        if !(top_ask > 0.0 && top_ask.is_finite()) {
            return None;
        }
        let mut rem_q = quote_spend;
        let mut base_bought = 0.0_f64;
        for lvl in &self.asks {
            if !(lvl.px > 0.0 && lvl.sz > 0.0) {
                continue;
            }
            let lvl_q = lvl.px * lvl.sz;
            let spend = rem_q.min(lvl_q);
            base_bought += spend / lvl.px;
            rem_q -= spend;
            if rem_q <= 1e-9 {
                break;
            }
        }
        if rem_q > quote_spend * 1e-6 || base_bought <= 0.0 {
            return None;
        }
        let vwap = quote_spend / base_bought;
        let impact_bps = ((vwap - top_ask) / top_ask).max(0.0) * 10_000.0;
        Some((base_bought, vwap, impact_bps))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum OpportunityKind {
    #[serde(rename = "A1_DEX_2HOP")]
    Dex2Hop,
    #[serde(rename = "A2_DEX_3HOP")]
    Dex3Hop,
    #[serde(rename = "A3_CROSS_LAYER_WS")]
    CrossLayerWs,
    #[serde(rename = "A3_CROSS_LAYER_PRECOMPILE")]
    CrossLayerPrecompile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SizeEval {
    pub notional_usd: f64,
    pub net_bps: f64,
    pub net_profit_usd: f64,
    pub max_leg_impact_bps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbOpportunity {
    /// Deterministic route key used to track multi-block persistence
    pub route_key: String,
    pub kind: OpportunityKind,
    pub block_number: u64,
    pub route_desc: String,
    pub gross_spread_bps: f64,
    pub total_fee_bps: f64,
    pub best_net_bps: f64,
    pub best_net_usd: f64,
    pub best_notional_usd: f64,
    pub evals: Vec<SizeEval>,
    pub detail: String,
}

fn is_canonical_hc_anchor(symbol: &str, hc_symbol: &str) -> bool {
    let s = symbol.trim().to_ascii_uppercase();
    let h = hc_symbol.trim().to_ascii_uppercase();
    if s == h || s == format!("W{h}") || s == format!("U{h}") {
        return true;
    }
    // Coinbase 1:1 wrapped assets (cbBTC/cbXRP/cbDOGE/cbZEC/cbHYPE/cbADA) track spot 1:1,
    // whereas cbETH is a yield-bearing LST (~1.12 ETH) and must derive its price from pools.
    s == format!("CB{h}") && h != "ETH"
}

/// Builds USD reference prices for all configured tokens from HyperCore oracle/BBO + on-chain pools.
/// Yield-bearing LSTs / vault tokens (`wstETH`, `cbETH`, `weETH`, `kHYPE`, `hbUSDT`, etc.) are
/// derived from the highest-liquidity active pool anchored to a canonical asset rather than being
/// pinned 1:1 to their underlying `hc_symbol` (which would underprice them by 5-25%).
pub fn build_usd_prices(
    tokens: &[TokenConfig],
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    hc_oracles: &HashMap<String, f64>,
) -> HashMap<String, f64> {
    let mut prices = HashMap::new();
    // Pass 1: Seed stablecoins and 1:1 canonical/wrapped HyperCore anchors (never yield-bearing LSTs).
    for (hc_sym, &px) in hc_oracles {
        if px > 0.0 && px.is_finite() {
            prices.entry(hc_sym.clone()).or_insert(px);
        }
    }
    for t in tokens {
        if t.is_stable {
            prices.insert(t.symbol.clone(), 1.0);
        } else if let Some(ref hc) = t.hc_symbol {
            if is_canonical_hc_anchor(&t.symbol, hc) {
                if let Some(&px) = hc_oracles.get(hc) {
                    if px > 0.0 && px.is_finite() {
                        prices.insert(t.symbol.clone(), px);
                        prices.entry(hc.clone()).or_insert(px);
                    }
                }
            }
        }
    }
    // Pass 2: Derive LSTs & non-anchored tokens from the deepest active pool linked to a known USD token.
    for _ in 0..3 {
        let mut best_derived: HashMap<String, (f64, f64)> = HashMap::new();
        for p in pools {
            let Some(st) = states.get(&p.id) else {
                continue;
            };
            if st.liquidity <= 0.0 {
                continue;
            }
            let p0 = prices.get(&p.token0.symbol).copied();
            let p1 = prices.get(&p.token1.symbol).copied();
            if p0.is_none() {
                if let Some(u1) = p1 {
                    let derived = st.price_0_in_1 * u1;
                    let depth = st.virtual_res1 * u1;
                    if derived.is_finite() && derived > 0.0 && depth.is_finite() {
                        best_derived
                            .entry(p.token0.symbol.clone())
                            .and_modify(|cur| {
                                if depth > cur.0 {
                                    *cur = (depth, derived);
                                }
                            })
                            .or_insert((depth, derived));
                    }
                }
            } else if p1.is_none() {
                if let Some(u0) = p0 {
                    let derived = st.price_1_in_0 * u0;
                    let depth = st.virtual_res0 * u0;
                    if derived.is_finite() && derived > 0.0 && depth.is_finite() {
                        best_derived
                            .entry(p.token1.symbol.clone())
                            .and_modify(|cur| {
                                if depth > cur.0 {
                                    *cur = (depth, derived);
                                }
                            })
                            .or_insert((depth, derived));
                    }
                }
            }
        }
        if best_derived.is_empty() {
            break;
        }
        for (sym, (_depth, px)) in best_derived {
            prices.insert(sym, px);
        }
    }
    // Pass 3: Fallback to `hc_symbol` oracle only if an LST had no synced active pool.
    for t in tokens {
        if !prices.contains_key(&t.symbol) {
            if let Some(ref hc) = t.hc_symbol {
                if let Some(&px) = hc_oracles.get(hc) {
                    if px > 0.0 && px.is_finite() {
                        prices.insert(t.symbol.clone(), px);
                    }
                }
            }
        }
    }
    prices
}

/// Filters active pools that satisfy minimum virtual USD liquidity.
fn eligible_pools(
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    usd_prices: &HashMap<String, f64>,
    min_liq_usd: f64,
) -> HashSet<usize> {
    let mut ok = HashSet::new();
    for p in pools {
        if let Some(st) = states.get(&p.id) {
            let u0 = usd_prices.get(&p.token0.symbol).copied().unwrap_or(0.0);
            let u1 = usd_prices.get(&p.token1.symbol).copied().unwrap_or(0.0);
            if st.virtual_liq_usd(u0, u1) >= min_liq_usd {
                ok.insert(p.id);
            }
        }
    }
    ok
}

/// Evaluates a closed cycle of directed hops `(pool_id, zero_for_one)` starting with `start_token`.
fn eval_cycle(
    hops: &[(usize, bool)],
    start_token: &str,
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    usd_prices: &HashMap<String, f64>,
    cfg: &ScannerConfig,
    gas_usd: f64,
) -> Option<(f64, f64, Vec<SizeEval>)> {
    let start_usd = usd_prices.get(start_token).copied()?;
    if start_usd <= 0.0 {
        return None;
    }

    // Compute zero-impact gross return and total fee bps
    let mut gross_mult = 1.0_f64;
    let mut total_fee_bps = 0.0_f64;
    for &(pid, zfo) in hops {
        let st = states.get(&pid)?;
        gross_mult *= if zfo { st.price_0_in_1 } else { st.price_1_in_0 };
        total_fee_bps += st.fee_bps;
    }
    let gross_bps = (gross_mult - 1.0) * 10_000.0;
    // Fast-path reject: if zero-impact edge after fees doesn't clear threshold, skip simulation
    if gross_bps - total_fee_bps < cfg.min_atomic_net_bps {
        return None;
    }

    let mut evals = Vec::new();
    for &notional_usd in &cfg.eval_sizes_usd {
        let amt_in = notional_usd / start_usd;
        let mut cur = amt_in;
        let mut max_imp = 0.0_f64;
        let mut ok = true;
        for &(pid, zfo) in hops {
            let Some(st) = states.get(&pid) else {
                ok = false;
                break;
            };
            let Some(q) = st.quote_swap(zfo, cur, cfg.max_sim_price_impact_bps) else {
                ok = false;
                break;
            };
            cur = q.amount_out;
            max_imp = max_imp.max(q.price_impact_bps);
        }
        if !ok {
            continue;
        }
        let profit_tokens = cur - amt_in;
        let net_profit_usd = profit_tokens * start_usd - gas_usd;
        let net_bps = (net_profit_usd / notional_usd) * 10_000.0;
        evals.push(SizeEval {
            notional_usd,
            net_bps,
            net_profit_usd,
            max_leg_impact_bps: max_imp,
        });
    }

    if evals.is_empty() {
        return None;
    }
    let _ = pools;
    Some((gross_bps, total_fee_bps, evals))
}

#[derive(Debug, Clone, Default)]
pub struct NearMissStats {
    pub best_a1_net_bps: Option<(f64, String)>,
    pub best_a2_net_bps: Option<(f64, String)>,
    pub best_a3_ws_net_bps: Option<(f64, String)>,
    pub best_a3_pc_net_bps: Option<(f64, String)>,
}

fn update_near_miss(slot: &mut Option<(f64, String)>, net_bps: f64, label: impl FnOnce() -> String) {
    if !net_bps.is_finite() {
        return;
    }
    let replace = match slot {
        None => true,
        Some((cur, _)) => net_bps > *cur,
    };
    if replace {
        *slot = Some((net_bps, label()));
    }
}

/// Scans Track A1 (same-pair 2-hop cross-pool atomic arb) and Track A2 (3-hop triangle atomic arb).
/// Also records the highest observed zero-impact net edge (even if negative) in `near_miss`
/// for empirical spread distribution monitoring.
pub fn scan_atomic_dex_arbs_with_stats(
    block_number: u64,
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    usd_prices: &HashMap<String, f64>,
    cfg: &ScannerConfig,
    near_miss: &mut NearMissStats,
) -> Vec<ArbOpportunity> {
    let active_ids = eligible_pools(pools, states, usd_prices, cfg.min_pool_virtual_liq_usd);
    let mut opps = Vec::new();

    // -----------------------------------------------------------------------
    // A1: Same-pair 2-hop cross-pool arb (pool_i -> pool_j on same token pair)
    // -----------------------------------------------------------------------
    let mut by_pair: HashMap<(&str, &str), Vec<&ResolvedPool>> = HashMap::new();
    for p in pools {
        if active_ids.contains(&p.id) {
            by_pair
                .entry((p.token0.symbol.as_str(), p.token1.symbol.as_str()))
                .or_default()
                .push(p);
        }
    }

    for ((t0, t1), group) in &by_pair {
        if group.len() < 2 {
            continue;
        }
        for i in 0..group.len() {
            for j in (i + 1)..group.len() {
                let pa = group[i];
                let pb = group[j];
                // Direction 1: t0 --(pa: 0->1)--> t1 --(pb: 1->0)--> t0
                // Direction 2: t0 --(pb: 0->1)--> t1 --(pa: 1->0)--> t0
                for (first, second) in [(pa, pb), (pb, pa)] {
                    let sa = &states[&first.id];
                    let sb = &states[&second.id];
                    let spot_net_bps = (sa.price_0_in_1 * sb.price_1_in_0 - 1.0) * 10_000.0
                        - sa.fee_bps
                        - sb.fee_bps;
                    update_near_miss(&mut near_miss.best_a1_net_bps, spot_net_bps, || {
                        format!("{}->{}", first.name, second.name)
                    });

                    let hops = [(first.id, true), (second.id, false)];
                    if let Some((gross_bps, fee_bps, evals)) = eval_cycle(
                        &hops,
                        t0,
                        pools,
                        states,
                        usd_prices,
                        cfg,
                        cfg.gas_cost_2hop_usd,
                    ) {
                        if let Some(best) = evals
                            .iter()
                            .max_by(|a, b| a.net_profit_usd.total_cmp(&b.net_profit_usd))
                        {
                            if best.net_bps >= cfg.min_atomic_net_bps
                                && best.net_profit_usd >= cfg.min_atomic_net_usd
                            {
                                opps.push(ArbOpportunity {
                                    route_key: format!("A1:{}:{}->{}", t0, first.name, second.name),
                                    kind: OpportunityKind::Dex2Hop,
                                    block_number,
                                    route_desc: format!(
                                        "{} --[{}]--> {} --[{}]--> {}",
                                        t0, first.name, t1, second.name, t0
                                    ),
                                    gross_spread_bps: gross_bps,
                                    total_fee_bps: fee_bps,
                                    best_net_bps: best.net_bps,
                                    best_net_usd: best.net_profit_usd,
                                    best_notional_usd: best.notional_usd,
                                    evals,
                                    detail: format!(
                                        "p_sell={:.6} p_buy={:.6} fees={:.1}+{:.1}bp",
                                        sa.price_0_in_1, sb.price_0_in_1, sa.fee_bps, sb.fee_bps
                                    ),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // A2: 3-hop triangle atomic arb (stables, WHYPE/LST, WHYPE/UBTC/UETH/USOL)
    // -----------------------------------------------------------------------
    let mut adj: HashMap<&str, Vec<(&str, usize, bool)>> = HashMap::new();
    for p in pools {
        if !active_ids.contains(&p.id) {
            continue;
        }
        adj.entry(p.token0.symbol.as_str())
            .or_default()
            .push((p.token1.symbol.as_str(), p.id, true));
        adj.entry(p.token1.symbol.as_str())
            .or_default()
            .push((p.token0.symbol.as_str(), p.id, false));
    }

    let mut seen_routes: HashSet<String> = HashSet::new();
    let mut tokens_sorted: Vec<&str> = adj.keys().copied().collect();
    tokens_sorted.sort_unstable();

    for &tok_a in &tokens_sorted {
        let Some(edges_a) = adj.get(tok_a) else {
            continue;
        };
        for &(tok_b, pid1, zfo1) in edges_a {
            if tok_b <= tok_a {
                continue;
            }
            let Some(edges_b) = adj.get(tok_b) else {
                continue;
            };
            for &(tok_c, pid2, zfo2) in edges_b {
                if tok_c <= tok_a || tok_c == tok_b || pid2 == pid1 {
                    continue;
                }
                let Some(edges_c) = adj.get(tok_c) else {
                    continue;
                };
                for &(tok_back, pid3, zfo3) in edges_c {
                    if tok_back != tok_a || pid3 == pid1 || pid3 == pid2 {
                        continue;
                    }
                    let orientations = [
                        (
                            [(pid1, zfo1), (pid2, zfo2), (pid3, zfo3)],
                            (tok_a, tok_b, tok_c),
                        ),
                        (
                            [(pid3, !zfo3), (pid2, !zfo2), (pid1, !zfo1)],
                            (tok_a, tok_c, tok_b),
                        ),
                    ];
                    for (hops, (ta, tb, tc)) in orientations {
                        let key = format!(
                            "A2:{}->{}:{}->{}:{}->{}",
                            ta, pools[hops[0].0].name, tb, pools[hops[1].0].name, tc, pools[hops[2].0].name
                        );
                        if !seen_routes.insert(key.clone()) {
                            continue;
                        }
                        let mut mult = 1.0_f64;
                        let mut fees = 0.0_f64;
                        for &(pid, zfo) in &hops {
                            let s = &states[&pid];
                            mult *= if zfo { s.price_0_in_1 } else { s.price_1_in_0 };
                            fees += s.fee_bps;
                        }
                        let spot_net_bps = (mult - 1.0) * 10_000.0 - fees;
                        update_near_miss(&mut near_miss.best_a2_net_bps, spot_net_bps, || {
                            format!("{}->{}->{}", ta, tb, tc)
                        });

                        if let Some((gross_bps, fee_bps, evals)) = eval_cycle(
                            &hops,
                            ta,
                            pools,
                            states,
                            usd_prices,
                            cfg,
                            cfg.gas_cost_3hop_usd,
                        ) {
                            if let Some(best) = evals
                                .iter()
                                .max_by(|a, b| a.net_profit_usd.total_cmp(&b.net_profit_usd))
                            {
                                if best.net_bps >= cfg.min_atomic_net_bps
                                    && best.net_profit_usd >= cfg.min_atomic_net_usd
                                {
                                    opps.push(ArbOpportunity {
                                        route_key: key,
                                        kind: OpportunityKind::Dex3Hop,
                                        block_number,
                                        route_desc: format!(
                                            "{} --[{}]--> {} --[{}]--> {} --[{}]--> {}",
                                            ta,
                                            pools[hops[0].0].name,
                                            tb,
                                            pools[hops[1].0].name,
                                            tc,
                                            pools[hops[2].0].name,
                                            ta
                                        ),
                                        gross_spread_bps: gross_bps,
                                        total_fee_bps: fee_bps,
                                        best_net_bps: best.net_bps,
                                        best_net_usd: best.net_profit_usd,
                                        best_notional_usd: best.notional_usd,
                                        evals,
                                        detail: format!("3-hop fees={:.1}bp", fee_bps),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    opps.sort_by(|a, b| b.best_net_usd.total_cmp(&a.best_net_usd));
    opps
}

pub fn scan_atomic_dex_arbs(
    block_number: u64,
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    usd_prices: &HashMap<String, f64>,
    cfg: &ScannerConfig,
) -> Vec<ArbOpportunity> {
    let mut nm = NearMissStats::default();
    scan_atomic_dex_arbs_with_stats(block_number, pools, states, usd_prices, cfg, &mut nm)
}

/// Scans Track A3: HyperEVM AMM <-> HyperCore L1 cross-layer arbitrage.
/// When `hc_l2_by_pair` is supplied, sweeps real 20-level HyperCore L2 orderbook depth for exact
/// executable VWAP & slippage (eliminating L1 thin-book phantom profits on illiquid spot pairs!).
#[allow(clippy::too_many_arguments)]
pub fn scan_cross_layer_arbs_l2(
    block_number: u64,
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    usd_prices: &HashMap<String, f64>,
    hc_bbo_by_pair: &HashMap<(String, String), BboQuote>,
    hc_l2_by_pair: Option<&HashMap<(String, String), L2BookSnapshot>>,
    kind: OpportunityKind,
    source_tag: &str,
    cfg: &ScannerConfig,
    near_miss_slot: &mut Option<(f64, String)>,
) -> Vec<ArbOpportunity> {
    let active_ids = eligible_pools(pools, states, usd_prices, cfg.min_pool_virtual_liq_usd);
    let mut opps = Vec::new();
    let hc_fee = cfg.hypercore_taker_fee_bps / 10_000.0;

    for p in pools {
        if !active_ids.contains(&p.id) {
            continue;
        }
        let Some(st) = states.get(&p.id) else {
            continue;
        };

        // Match EVM pool (base, quote) to a HyperCore BBO key `(base_sym, quote_sym)`
        // Support WHYPE -> HYPE alias and exact symbols (UBTC/UETH/USOL/USDT0/USDC).
        let base_quote = match (p.token0.is_stable, p.token1.is_stable) {
            (false, true) => Some((&p.token0, &p.token1, true)),  // token0 is base, token1 is stable quote
            (true, false) => Some((&p.token1, &p.token0, false)), // token1 is base, token0 is stable quote
            (true, true) => {
                // Also support USDT0/USDC stablecoin cross-layer check!
                if p.token0.symbol == "USDC" && p.token1.symbol == "USDT0" {
                    Some((&p.token1, &p.token0, false))
                } else {
                    None
                }
            }
            _ => None,
        };
        let Some((base_tok, quote_tok, base_is_t0)) = base_quote else {
            continue;
        };
        // Skip LSTs (kHYPE/wstHYPE/beHYPE) vs HyperCore spot HYPE because LSTs trade at staking exchange rate (>1.03x)
        if matches!(base_tok.symbol.as_str(), "kHYPE" | "wstHYPE" | "beHYPE") {
            continue;
        }

        // Look up exact HyperCore Spot pair first, fallback to Perp USDC for USDC-quoted pools
        let hc_base = if base_tok.symbol == "WHYPE" {
            "HYPE"
        } else {
            base_tok.symbol.as_str()
        };
        let lookup_keys = [
            (hc_base.to_string(), quote_tok.symbol.clone()),
            (
                base_tok.hc_symbol.clone().unwrap_or_else(|| hc_base.to_string()),
                quote_tok.symbol.clone(),
            ),
        ];
        let mut matched_bbo: Option<(BboQuote, String, Option<&L2BookSnapshot>)> = None;
        for (kb, kq) in &lookup_keys {
            let key = (kb.clone(), kq.clone());
            if let Some(q) = hc_bbo_by_pair.get(&key) {
                if q.is_valid() {
                    let l2 = hc_l2_by_pair.and_then(|m| m.get(&key));
                    matched_bbo = Some((*q, format!("{}/{}", kb, kq), l2));
                    break;
                }
            }
        }
        let Some((hc_bbo, hc_pair_label, hc_l2)) = matched_bbo else {
            continue;
        };

        let evm_spot_base_in_quote = if base_is_t0 {
            st.price_0_in_1
        } else {
            st.price_1_in_0
        };
        let total_fee_bps = st.fee_bps + cfg.hypercore_taker_fee_bps;

        // Direction 1: BUY base on EVM AMM (spend quote -> get base), SELL base on HyperCore bids
        let buy_evm_zfo = !base_is_t0;
        let gross_buy_evm_bps = (hc_bbo.bid / evm_spot_base_in_quote - 1.0) * 10_000.0;
        update_near_miss(near_miss_slot, gross_buy_evm_bps - total_fee_bps, || {
            format!("BUY_EVM:{}->HC:{}", p.name, hc_pair_label)
        });
        if gross_buy_evm_bps - total_fee_bps >= cfg.min_cross_layer_net_bps {
            let mut evals = Vec::new();
            let mut best_hc_vwap = hc_bbo.bid;
            let mut best_hc_imp = 0.0_f64;
            let mut best_profit_seen = f64::NEG_INFINITY;
            // Include L1 top-of-book depth as a candidate size when it falls within [50, max_notional]
            let mut sizes = cfg.eval_sizes_usd.clone();
            if let Some(l2) = hc_l2 {
                let d1 = l2.top_bid_depth_usd();
                if d1 >= 50.0 && d1 < cfg.max_notional_usd {
                    let rounded = (d1 / 10.0).floor() * 10.0;
                    if rounded >= 50.0 && !sizes.iter().any(|&s| (s - rounded).abs() < 15.0) {
                        sizes.push(rounded);
                    }
                }
            }
            sizes.sort_by(|a, b| a.total_cmp(b));

            for notional_usd in sizes {
                if let Some(q) = st.quote_swap(buy_evm_zfo, notional_usd, cfg.max_sim_price_impact_bps) {
                    let (raw_proceeds, hc_vwap, hc_imp_bps) = if let Some(l2) = hc_l2 {
                        let Some(res) = l2.sweep_sell_base(q.amount_out) else {
                            continue;
                        };
                        res
                    } else {
                        (q.amount_out * hc_bbo.bid, hc_bbo.bid, 0.0)
                    };
                    let hc_proceeds = raw_proceeds * (1.0 - hc_fee);
                    let net_profit_usd = hc_proceeds - notional_usd - cfg.gas_cost_cross_layer_usd;
                    let net_bps = (net_profit_usd / notional_usd) * 10_000.0;
                    if net_profit_usd > best_profit_seen {
                        best_profit_seen = net_profit_usd;
                        best_hc_vwap = hc_vwap;
                        best_hc_imp = hc_imp_bps;
                    }
                    evals.push(SizeEval {
                        notional_usd,
                        net_bps,
                        net_profit_usd,
                        max_leg_impact_bps: q.price_impact_bps.max(hc_imp_bps),
                    });
                }
            }
            if let Some(best) = evals
                .iter()
                .max_by(|a, b| a.net_profit_usd.total_cmp(&b.net_profit_usd))
            {
                if best.net_bps >= cfg.min_cross_layer_net_bps
                    && best.net_profit_usd >= cfg.min_cross_layer_net_usd
                {
                    let depth_note = if let Some(l2) = hc_l2 {
                        format!(
                            " hc_vwap={:.5} hc_imp={:.1}bp hc_l1_usd=${:.0}",
                            best_hc_vwap,
                            best_hc_imp,
                            l2.top_bid_depth_usd()
                        )
                    } else {
                        " hc_mode=L1_ONLY".to_string()
                    };
                    opps.push(ArbOpportunity {
                        route_key: format!("A3:{}:BUY_EVM:{}:SELL_HC:{}", source_tag, p.name, hc_pair_label),
                        kind: kind.clone(),
                        block_number,
                        route_desc: format!(
                            "BUY {} on {} (${:.4}) -> SELL {} on HyperCore-{} (bid=${:.4})",
                            base_tok.symbol, p.name, evm_spot_base_in_quote, hc_pair_label, source_tag, hc_bbo.bid
                        ),
                        gross_spread_bps: gross_buy_evm_bps,
                        total_fee_bps,
                        best_net_bps: best.net_bps,
                        best_net_usd: best.net_profit_usd,
                        best_notional_usd: best.notional_usd,
                        evals,
                        detail: format!(
                            "evm={:.5} hc_bid={:.5} hc_ask={:.5} fees={:.1}+{:.1}bp{}",
                            evm_spot_base_in_quote, hc_bbo.bid, hc_bbo.ask, st.fee_bps, cfg.hypercore_taker_fee_bps, depth_note
                        ),
                    });
                }
            }
        }

        // Direction 2: BUY base on HyperCore asks, SELL base on EVM AMM (spend base -> get quote)
        let sell_evm_zfo = base_is_t0;
        let gross_sell_evm_bps = (evm_spot_base_in_quote / hc_bbo.ask - 1.0) * 10_000.0;
        update_near_miss(near_miss_slot, gross_sell_evm_bps - total_fee_bps, || {
            format!("BUY_HC:{}->SELL_EVM:{}", hc_pair_label, p.name)
        });
        if gross_sell_evm_bps - total_fee_bps >= cfg.min_cross_layer_net_bps {
            let mut evals = Vec::new();
            let mut best_hc_vwap = hc_bbo.ask;
            let mut best_hc_imp = 0.0_f64;
            let mut best_profit_seen = f64::NEG_INFINITY;
            let mut sizes = cfg.eval_sizes_usd.clone();
            if let Some(l2) = hc_l2 {
                let d1 = l2.top_ask_depth_usd();
                if d1 >= 50.0 && d1 < cfg.max_notional_usd {
                    let rounded = (d1 / 10.0).floor() * 10.0;
                    if rounded >= 50.0 && !sizes.iter().any(|&s| (s - rounded).abs() < 15.0) {
                        sizes.push(rounded);
                    }
                }
            }
            sizes.sort_by(|a, b| a.total_cmp(b));

            for notional_usd in sizes {
                let quote_for_hc = notional_usd / (1.0 + hc_fee);
                let (base_bought, hc_vwap, hc_imp_bps) = if let Some(l2) = hc_l2 {
                    let Some(res) = l2.sweep_buy_with_quote(quote_for_hc) else {
                        continue;
                    };
                    res
                } else {
                    (quote_for_hc / hc_bbo.ask, hc_bbo.ask, 0.0)
                };
                if let Some(q) = st.quote_swap(sell_evm_zfo, base_bought, cfg.max_sim_price_impact_bps) {
                    let net_profit_usd = q.amount_out - notional_usd - cfg.gas_cost_cross_layer_usd;
                    let net_bps = (net_profit_usd / notional_usd) * 10_000.0;
                    if net_profit_usd > best_profit_seen {
                        best_profit_seen = net_profit_usd;
                        best_hc_vwap = hc_vwap;
                        best_hc_imp = hc_imp_bps;
                    }
                    evals.push(SizeEval {
                        notional_usd,
                        net_bps,
                        net_profit_usd,
                        max_leg_impact_bps: q.price_impact_bps.max(hc_imp_bps),
                    });
                }
            }
            if let Some(best) = evals
                .iter()
                .max_by(|a, b| a.net_profit_usd.total_cmp(&b.net_profit_usd))
            {
                if best.net_bps >= cfg.min_cross_layer_net_bps
                    && best.net_profit_usd >= cfg.min_cross_layer_net_usd
                {
                    let depth_note = if let Some(l2) = hc_l2 {
                        format!(
                            " hc_vwap={:.5} hc_imp={:.1}bp hc_l1_usd=${:.0}",
                            best_hc_vwap,
                            best_hc_imp,
                            l2.top_ask_depth_usd()
                        )
                    } else {
                        " hc_mode=L1_ONLY".to_string()
                    };
                    opps.push(ArbOpportunity {
                        route_key: format!("A3:{}:BUY_HC:{}:SELL_EVM:{}", source_tag, hc_pair_label, p.name),
                        kind: kind.clone(),
                        block_number,
                        route_desc: format!(
                            "BUY {} on HyperCore-{} (ask=${:.4}) -> SELL {} on {} (${:.4})",
                            hc_pair_label, source_tag, hc_bbo.ask, base_tok.symbol, p.name, evm_spot_base_in_quote
                        ),
                        gross_spread_bps: gross_sell_evm_bps,
                        total_fee_bps,
                        best_net_bps: best.net_bps,
                        best_net_usd: best.net_profit_usd,
                        best_notional_usd: best.notional_usd,
                        evals,
                        detail: format!(
                            "evm={:.5} hc_bid={:.5} hc_ask={:.5} fees={:.1}+{:.1}bp{}",
                            evm_spot_base_in_quote, hc_bbo.bid, hc_bbo.ask, st.fee_bps, cfg.hypercore_taker_fee_bps, depth_note
                        ),
                    });
                }
            }
        }
    }

    opps.sort_by(|a, b| b.best_net_usd.total_cmp(&a.best_net_usd));
    opps
}

/// Backwards-compatible wrapper without HyperCore L2 depth map (uses L1 BBO only).
#[allow(clippy::too_many_arguments)]
pub fn scan_cross_layer_arbs_with_stats(
    block_number: u64,
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    usd_prices: &HashMap<String, f64>,
    hc_bbo_by_pair: &HashMap<(String, String), BboQuote>,
    kind: OpportunityKind,
    source_tag: &str,
    cfg: &ScannerConfig,
    near_miss_slot: &mut Option<(f64, String)>,
) -> Vec<ArbOpportunity> {
    scan_cross_layer_arbs_l2(
        block_number,
        pools,
        states,
        usd_prices,
        hc_bbo_by_pair,
        None,
        kind,
        source_tag,
        cfg,
        near_miss_slot,
    )
}

pub fn scan_cross_layer_arbs(
    block_number: u64,
    pools: &[ResolvedPool],
    states: &HashMap<usize, PoolState>,
    usd_prices: &HashMap<String, f64>,
    hc_bbo_by_pair: &HashMap<(String, String), BboQuote>,
    kind: OpportunityKind,
    source_tag: &str,
    cfg: &ScannerConfig,
) -> Vec<ArbOpportunity> {
    let mut slot = None;
    scan_cross_layer_arbs_with_stats(
        block_number,
        pools,
        states,
        usd_prices,
        hc_bbo_by_pair,
        kind,
        source_tag,
        cfg,
        &mut slot,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::Q96;

    fn test_scanner_cfg() -> ScannerConfig {
        ScannerConfig {
            eval_sizes_usd: vec![500.0, 1500.0],
            max_notional_usd: 5000.0,
            min_pool_virtual_liq_usd: 1000.0,
            max_sim_price_impact_bps: 45.0,
            min_atomic_net_bps: 3.0,
            min_atomic_net_usd: 0.25,
            hypercore_taker_fee_bps: 4.5,
            min_cross_layer_net_bps: 8.0,
            min_cross_layer_net_usd: 0.50,
            gas_cost_2hop_usd: 0.02,
            gas_cost_3hop_usd: 0.035,
            gas_cost_cross_layer_usd: 0.015,
            summary_interval_secs: 60,
            shadow_log_path: "logs/test.jsonl".into(),
            borrowers_store_path: "data/test.json".into(),
        }
    }

    fn tok(sym: &str, addr: &str, dec: u8, stable: bool) -> TokenConfig {
        TokenConfig {
            symbol: sym.into(),
            address: addr.into(),
            decimals: dec,
            is_stable: stable,
            hc_symbol: None,
        }
    }

    fn mk_pool(id: usize, name: &str, t0: TokenConfig, t1: TokenConfig, fee_bps: f64) -> ResolvedPool {
        ResolvedPool {
            id,
            name: name.into(),
            dex: "TestDex".into(),
            kind: "v3".into(),
            address: [id as u8; 20],
            address_hex: format!("0x{:040x}", id),
            token0: t0,
            token1: t1,
            fee_bps,
        }
    }

    fn mk_state(pool: &ResolvedPool, price_0_in_1: f64, virtual_res1_human: f64) -> PoolState {
        let dec_scale = 10.0_f64.powi(pool.token0.decimals as i32 - pool.token1.decimals as i32);
        let p_raw = price_0_in_1 / dec_scale;
        let s = p_raw.sqrt();
        let dec1 = 10.0_f64.powi(pool.token1.decimals as i32);
        let liq = ((virtual_res1_human * dec1) / s) as u128;
        PoolState::from_raw(pool, 1, s * Q96, 0, liq, None).unwrap()
    }

    #[test]
    fn test_stable_triangle_arb_detected() {
        let usdh = tok("USDH", "0x111111a1a0667d36bd57c0a9f569b98057111111", 6, true);
        let usdc = tok("USDC", "0xb88339cb7199b77e23db6e890353e22632ba630f", 6, true);
        let usdt0 = tok("USDT0", "0xb8ce59fc3717ada4c02eadf9682a9e934f625ebb", 6, true);

        let p0 = mk_pool(0, "USDC-USDT0-1bp", usdc.clone(), usdt0.clone(), 1.0);
        let p1 = mk_pool(1, "USDH-USDT0-1bp", usdh.clone(), usdt0.clone(), 1.0);
        let p2 = mk_pool(2, "USDH-USDC-1bp", usdh.clone(), usdc.clone(), 1.0);
        let pools = vec![p0.clone(), p1.clone(), p2.clone()];

        let mut states = HashMap::new();
        // 1 USDC = 1.0010 USDT0; 1 USDH = 0.9974 USDT0 (=> 1 USDT0 = 1.0026 USDH); 1 USDH = 0.9990 USDC
        // Cycle: USDC -> USDT0 (*1.0010) -> USDH (/0.9974 = *1.0026) -> USDC (*0.9990) = 1.00260 => +26bp vs 3bp fees!
        states.insert(0, mk_state(&p0, 1.0010, 50_000_000.0));
        states.insert(1, mk_state(&p1, 0.9974, 5_000_000.0));
        states.insert(2, mk_state(&p2, 0.9990, 5_000_000.0));

        let usd = HashMap::from([
            ("USDC".into(), 1.0),
            ("USDT0".into(), 1.0),
            ("USDH".into(), 1.0),
        ]);
        let opps = scan_atomic_dex_arbs(100, &pools, &states, &usd, &test_scanner_cfg());
        assert!(!opps.is_empty(), "expected 3-hop stablecoin triangle arb");
        assert!(matches!(opps[0].kind, OpportunityKind::Dex3Hop));
        assert!(opps[0].best_net_bps > 15.0);

        // Verify exact constant-L slippage rejects the SAME 26bp spread on shallow $200K virtual pools at $500 size
        let mut shallow = HashMap::new();
        shallow.insert(0, mk_state(&p0, 1.0010, 5_000_000.0));
        shallow.insert(1, mk_state(&p1, 0.9974, 200_000.0));
        shallow.insert(2, mk_state(&p2, 0.9990, 200_000.0));
        let shallow_opps = scan_atomic_dex_arbs(100, &pools, &shallow, &usd, &test_scanner_cfg());
        assert!(shallow_opps.is_empty(), "shallow pools should be unprofitable after real V3 slippage");
    }

    #[test]
    fn test_cross_layer_arb_detected() {
        let whype = tok("WHYPE", "0x5555555555555555555555555555555555555555", 18, false);
        let usdc = tok("USDC", "0xb88339cb7199b77e23db6e890353e22632ba630f", 6, true);
        let p0 = mk_pool(0, "PRJX-WHYPE-USDC-5bp", whype, usdc, 5.0);
        let pools = vec![p0.clone()];

        let mut states = HashMap::new();
        // EVM WHYPE/USDC lagging at $66.00 while HyperCore jumped to bid $66.20 (+30.3bp gross vs 9.5bp fee)
        states.insert(0, mk_state(&p0, 66.00, 10_000_000.0));
        let usd = HashMap::from([("WHYPE".into(), 66.20), ("USDC".into(), 1.0)]);
        let hc = HashMap::from([(
            ("HYPE".into(), "USDC".into()),
            BboQuote {
                bid: 66.20,
                ask: 66.21,
                ts_ms: 0,
            },
        )]);

        let opps = scan_cross_layer_arbs(
            100,
            &pools,
            &states,
            &usd,
            &hc,
            OpportunityKind::CrossLayerWs,
            "WS",
            &test_scanner_cfg(),
        );
        assert_eq!(opps.len(), 1);
        assert!(opps[0].best_net_bps > 18.0);
        assert!(opps[0].best_net_usd > 2.5);
    }

    #[test]
    fn test_cross_layer_l2_depth_rejects_thin_wick_and_sizes_real_depth() {
        // Reproduce blk 54664280 HYPE/USDT0 +600bp spike where top bid $70.62 only has 2.0 HYPE (~$141)
        // and resting bids below sit at $65.60 (500 HYPE).
        let whype = tok("WHYPE", "0x5555555555555555555555555555555555555555", 18, false);
        let usdt0 = tok("USDT0", "0xb8ce59fc3717ada4c02eadf9682a9e934f625ebb", 6, true);
        let p0 = mk_pool(0, "PRJX-WHYPE-USDT0-5bp", whype, usdt0, 5.0);
        let pools = vec![p0.clone()];
        let mut states = HashMap::new();
        states.insert(0, mk_state(&p0, 66.50, 10_000_000.0));
        let usd = HashMap::from([("WHYPE".into(), 66.50), ("USDT0".into(), 1.0)]);

        let l2_book = L2BookSnapshot {
            bids: vec![
                L2Level { px: 70.62, sz: 2.0 },    // only $141.24 thin top-of-book wick!
                L2Level { px: 65.60, sz: 500.0 },  // deeper resting book below EVM price
            ],
            asks: vec![L2Level { px: 76.95, sz: 10.0 }],
            ts_ms: 1,
        };
        let hc_bbo = HashMap::from([(("HYPE".into(), "USDT0".into()), l2_book.bbo().unwrap())]);
        let hc_l2 = HashMap::from([(("HYPE".into(), "USDT0".into()), l2_book)]);

        let mut cfg = test_scanner_cfg();
        cfg.eval_sizes_usd = vec![100.0, 500.0, 1500.0];
        let mut nm = None;
        let opps = scan_cross_layer_arbs_l2(
            54664280,
            &pools,
            &states,
            &usd,
            &hc_bbo,
            Some(&hc_l2),
            OpportunityKind::CrossLayerWs,
            "WS",
            &cfg,
            &mut nm,
        );
        assert_eq!(opps.len(), 1);
        // MUST NOT overstate as $90 @ $1500! Exact realistic best size is ~$130-$140 (~$7.5-$8.5 profit)!
        assert!(
            opps[0].best_notional_usd <= 150.0,
            "expected thin L2 depth cap <= $150, got ${}",
            opps[0].best_notional_usd
        );
        assert!(
            opps[0].best_net_usd > 5.5 && opps[0].best_net_usd < 10.0,
            "expected honest ~$8 profit, got ${:.2}",
            opps[0].best_net_usd
        );
        assert!(opps[0].detail.contains("hc_l1_usd=$141"));
    }

    #[test]
    fn test_build_usd_prices_derives_lst_and_yield_vault_ratios_from_deepest_pool() {
        let mut weth = tok("WETH", "0x82af49447d8a07e3bd95bd0d56f35241523fbab1", 18, false);
        weth.hc_symbol = Some("ETH".into());
        let mut wsteth = tok("wstETH", "0x5979d7b546e38e414f7e9822514be443a4800529", 18, false);
        wsteth.hc_symbol = Some("ETH".into());
        let mut reth = tok("rETH", "0xec70dcb4a1efa46b8f2d97c310c9c4790ba5ffa8", 18, false);
        reth.hc_symbol = Some("ETH".into());
        let usdt0 = tok("USDT0", "0xb8ce59fc3717ada4c02eadf9682a9e934f625ebb", 6, true);
        let hbusdt = tok("hbUSDT", "0x5e105266db42f78fa814322bce7f388b4c2e61eb", 18, false);

        // Pool 0 (shallow stale): 1 wstETH = 1.05 WETH; Pool 1 (deep): 1 wstETH = 1.25 WETH
        let p_shallow = mk_pool(0, "wstETH-WETH-shallow", wsteth.clone(), weth.clone(), 30.0);
        let p_deep = mk_pool(1, "wstETH-WETH-deep", wsteth.clone(), weth.clone(), 1.0);
        // Pool 2: 1 hbUSDT = 1.13 USDT0
        let p_hb = mk_pool(2, "hbUSDT-USDT0-1bp", hbusdt.clone(), usdt0.clone(), 1.0);
        let pools = vec![p_shallow.clone(), p_deep.clone(), p_hb.clone()];

        let mut states = HashMap::new();
        states.insert(0, mk_state(&p_shallow, 1.05, 10.0));
        states.insert(1, mk_state(&p_deep, 1.25, 5_000.0));
        states.insert(2, mk_state(&p_hb, 1.13, 1_000_000.0));

        let hc = HashMap::from([("ETH".to_string(), 2000.0)]);
        let prices = build_usd_prices(&[weth, wsteth, reth, usdt0, hbusdt], &pools, &states, &hc);

        assert!((prices["WETH"] - 2000.0).abs() < 1e-6);
        // Must pick deep pool 1.25 * 2000 = $2500 (NOT 1.0 * $2000 and NOT shallow $2100)!
        assert!((prices["wstETH"] - 2500.0).abs() < 1.0, "got {}", prices["wstETH"]);
        // Yield-bearing vault token derived from USDT0 pool ($1.13)
        assert!((prices["hbUSDT"] - 1.13).abs() < 1e-3, "got {}", prices["hbUSDT"]);
        // Unpooled LST cleanly falls back to ETH oracle ($2000)
        assert!((prices["rETH"] - 2000.0).abs() < 1e-6);
    }
}
