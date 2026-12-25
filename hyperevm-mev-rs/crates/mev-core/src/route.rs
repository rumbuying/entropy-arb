use crate::abi::{parse_address, SwapStep};
use crate::config::ResolvedPool;
use crate::math::PoolState;
use std::collections::HashMap;

/// A candidate multi-hop V3/Algebra swap path for liquidating collateral into debt token.
#[derive(Debug, Clone)]
pub struct SwapRouteCandidate {
    pub steps: Vec<SwapStep>,
    pub est_out_human: f64,
    pub total_fee_bps: f64,
    pub route_desc: String,
}

#[derive(Clone)]
struct Edge {
    pool_id: usize,
    pool_addr: [u8; 20],
    pool_name: String,
    token_in: [u8; 20],
    token_out: [u8; 20],
    zero_for_one: bool,
}

/// Finds up to `max_routes` best atomic V3/Algebra swap paths (up to `max_hops`, typically 3)
/// converting `collateral_token` into `debt_token`, ranked by live simulated output amount.
///
/// If `collateral_token == debt_token`, returns a single empty-steps route (no DEX swap needed).
pub fn find_best_swap_routes(
    collateral_token: [u8; 20],
    debt_token: [u8; 20],
    est_amount_in_human: f64,
    pools: &[ResolvedPool],
    pool_states: &HashMap<usize, PoolState>,
    max_hops: usize,
    max_routes: usize,
) -> Vec<SwapRouteCandidate> {
    if collateral_token == debt_token {
        return vec![SwapRouteCandidate {
            steps: Vec::new(),
            est_out_human: est_amount_in_human.max(0.0),
            total_fee_bps: 0.0,
            route_desc: "SAME_ASSET_NO_SWAP".to_string(),
        }];
    }
    if max_hops == 0 || max_routes == 0 {
        return Vec::new();
    }

    let probe_in = if est_amount_in_human.is_finite() && est_amount_in_human > 0.0 {
        est_amount_in_human
    } else {
        1.0
    };

    // Build adjacency list from live pools (active liquidity > 0)
    let mut adj: HashMap<[u8; 20], Vec<Edge>> = HashMap::new();
    for p in pools {
        let Some(st) = pool_states.get(&p.id) else {
            continue;
        };
        if st.liquidity <= 0.0 {
            continue;
        }
        let Ok(t0) = parse_address(&p.token0.address) else {
            continue;
        };
        let Ok(t1) = parse_address(&p.token1.address) else {
            continue;
        };
        adj.entry(t0).or_default().push(Edge {
            pool_id: p.id,
            pool_addr: p.address,
            pool_name: p.name.clone(),
            token_in: t0,
            token_out: t1,
            zero_for_one: true,
        });
        adj.entry(t1).or_default().push(Edge {
            pool_id: p.id,
            pool_addr: p.address,
            pool_name: p.name.clone(),
            token_in: t1,
            token_out: t0,
            zero_for_one: false,
        });
    }

    let mut results: Vec<SwapRouteCandidate> = Vec::new();
    let mut visited_tokens: Vec<[u8; 20]> = vec![collateral_token];
    let mut path_edges: Vec<Edge> = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        cur_token: [u8; 20],
        target: [u8; 20],
        cur_amt: f64,
        acc_fee_bps: f64,
        depth: usize,
        max_hops: usize,
        adj: &HashMap<[u8; 20], Vec<Edge>>,
        pool_states: &HashMap<usize, PoolState>,
        visited_tokens: &mut Vec<[u8; 20]>,
        path_edges: &mut Vec<Edge>,
        results: &mut Vec<SwapRouteCandidate>,
    ) {
        if depth >= max_hops {
            return;
        }
        let Some(edges) = adj.get(&cur_token) else {
            return;
        };
        for e in edges {
            if visited_tokens.contains(&e.token_out) {
                continue;
            }
            let Some(st) = pool_states.get(&e.pool_id) else {
                continue;
            };
            // Allow up to 1500bp simulated single-tick impact for ranking (real multi-tick output
            // will always be verified on-chain via eth_call before broadcasting!)
            let Some(q) = st.quote_swap(e.zero_for_one, cur_amt, 1500.0) else {
                continue;
            };
            if !q.amount_out.is_finite() || q.amount_out <= 0.0 {
                continue;
            }
            let next_fee = acc_fee_bps + q.fee_bps;
            path_edges.push(e.clone());
            if e.token_out == target {
                let steps = path_edges
                    .iter()
                    .map(|pe| SwapStep {
                        pool: pe.pool_addr,
                        token_in: pe.token_in,
                        zero_for_one: pe.zero_for_one,
                    })
                    .collect();
                let route_desc = path_edges
                    .iter()
                    .map(|pe| pe.pool_name.as_str())
                    .collect::<Vec<_>>()
                    .join(" -> ");
                results.push(SwapRouteCandidate {
                    steps,
                    est_out_human: q.amount_out,
                    total_fee_bps: next_fee,
                    route_desc,
                });
            } else if depth + 1 < max_hops {
                visited_tokens.push(e.token_out);
                dfs(
                    e.token_out,
                    target,
                    q.amount_out,
                    next_fee,
                    depth + 1,
                    max_hops,
                    adj,
                    pool_states,
                    visited_tokens,
                    path_edges,
                    results,
                );
                visited_tokens.pop();
            }
            path_edges.pop();
        }
    }

    dfs(
        collateral_token,
        debt_token,
        probe_in,
        0.0,
        0,
        max_hops.min(3),
        &adj,
        pool_states,
        &mut visited_tokens,
        &mut path_edges,
        &mut results,
    );

    results.sort_by(|a, b| {
        b.est_out_human
            .partial_cmp(&a.est_out_human)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results.truncate(max_routes);
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TokenConfig;
    use crate::math::Q96;

    fn tok(sym: &str, addr: &str, dec: u8, stable: bool) -> TokenConfig {
        TokenConfig {
            symbol: sym.into(),
            address: addr.into(),
            decimals: dec,
            is_stable: stable,
            hc_symbol: None,
        }
    }

    #[test]
    fn test_find_two_hop_khype_whype_usdc_route() {
        let whype = tok("WHYPE", "0x5555555555555555555555555555555555555555", 18, false);
        let usdc = tok("USDC", "0xb88339cb7199b77e23db6e890353e22632ba630f", 6, true);
        let khype = tok("kHYPE", "0xfd739d4e423301ce9385c1fb8850539d657c296d", 18, false);

        let p0 = ResolvedPool {
            id: 0,
            name: "PRJX-WHYPE-USDC-5bp".into(),
            dex: "ProjectXV3".into(),
            kind: "v3".into(),
            address: parse_address("0x6c9a33e3b592c0d65b3ba59355d5be0d38259285").unwrap(),
            address_hex: "0x6c9a33e3b592c0d65b3ba59355d5be0d38259285".into(),
            token0: whype.clone(),
            token1: usdc.clone(),
            fee_bps: 5.0,
        };
        let p1 = ResolvedPool {
            id: 1,
            name: "PRJX-WHYPE-kHYPE-1bp".into(),
            dex: "ProjectXV3".into(),
            kind: "v3".into(),
            address: parse_address("0xbe352daf66af94ccf2012a154a67daef95facb91").unwrap(),
            address_hex: "0xbe352daf66af94ccf2012a154a67daef95facb91".into(),
            token0: whype.clone(),
            token1: khype.clone(),
            fee_bps: 1.0,
        };

        // Pool 0: 1 WHYPE = 70 USDC, $2M virtual reserve
        let s0 = (70.0_f64 * 1e-12).sqrt();
        let st0 = PoolState::from_raw(&p0, 1, s0 * Q96, 0, (2e12 / s0) as u128, None).unwrap();
        // Pool 1: 1 WHYPE = 0.96 kHYPE (so 1 kHYPE = 1.04166 WHYPE), 500k WHYPE virtual reserve
        let s1 = 0.96_f64.sqrt();
        let st1 = PoolState::from_raw(&p1, 1, s1 * Q96, 0, (5e23 * s1) as u128, None).unwrap();

        let mut states = HashMap::new();
        states.insert(0, st0);
        states.insert(1, st1);

        let khype_addr = parse_address(&khype.address).unwrap();
        let usdc_addr = parse_address(&usdc.address).unwrap();
        let routes = find_best_swap_routes(khype_addr, usdc_addr, 100.0, &[p0, p1], &states, 3, 2);

        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].steps.len(), 2);
        assert!(!routes[0].steps[0].zero_for_one); // kHYPE -> WHYPE
        assert!(routes[0].steps[1].zero_for_one); // WHYPE -> USDC
        // 100 kHYPE ~= 104.16 WHYPE ~= $7,291 USDC (minus ~6bp fees & small impact)
        assert!(routes[0].est_out_human > 7200.0 && routes[0].est_out_human < 7300.0);
    }
}
