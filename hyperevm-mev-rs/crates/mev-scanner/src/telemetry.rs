use anyhow::Result;
use chrono::Utc;
use mev_core::arb::{ArbOpportunity, NearMissStats, OpportunityKind};
use mev_core::lending::{LiquidationCandidate, LiquidationStatus};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use tracing::{info, warn};

use crate::lending_sync::LendingStats;

#[derive(Debug, Clone)]
struct ActiveRoute {
    kind: OpportunityKind,
    route_desc: String,
    first_block: u64,
    last_block: u64,
    first_ts_ms: i64,
    last_ts_ms: i64,
    blocks_seen: u64,
    peak_net_bps: f64,
    peak_net_usd: f64,
    peak_notional_usd: f64,
}

#[derive(Debug, Default)]
struct WindowCounters {
    blocks: u64,
    rpc_errors: u64,
    a1_opens: u64,
    a2_opens: u64,
    a3_ws_opens: u64,
    a3_pc_opens: u64,
    b_ready_events: u64,
    b_watch_events: u64,
    closed_total: u64,
    closed_multi_block: u64,
    max_net_usd: f64,
    max_route_label: String,
    near_miss: NearMissStats,
}

pub struct ShadowTelemetry {
    writer: BufWriter<File>,
    rpc_latencies: VecDeque<f64>,
    active_routes: HashMap<String, ActiveRoute>,
    last_liq_logged: HashMap<String, (u64, LiquidationStatus)>,
    window: WindowCounters,
    total_blocks: u64,
}

impl ShadowTelemetry {
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(p)?;
        Ok(Self {
            writer: BufWriter::new(file),
            rpc_latencies: VecDeque::with_capacity(256),
            active_routes: HashMap::new(),
            last_liq_logged: HashMap::new(),
            window: WindowCounters::default(),
            total_blocks: 0,
        })
    }

    pub fn record_rpc_error(&mut self) {
        self.window.rpc_errors += 1;
    }

    fn write_jsonl(&mut self, val: serde_json::Value) {
        if let Ok(line) = serde_json::to_string(&val) {
            let _ = writeln!(self.writer, "{}", line);
            let _ = self.writer.flush();
        }
    }

    pub fn record_block(
        &mut self,
        block_number: u64,
        rpc_ms: f64,
        opps: &[ArbOpportunity],
        block_nm: &NearMissStats,
    ) {
        self.total_blocks += 1;
        self.window.blocks += 1;
        merge_nm(&mut self.window.near_miss.best_a1_net_bps, &block_nm.best_a1_net_bps);
        merge_nm(&mut self.window.near_miss.best_a2_net_bps, &block_nm.best_a2_net_bps);
        merge_nm(&mut self.window.near_miss.best_a3_ws_net_bps, &block_nm.best_a3_ws_net_bps);
        merge_nm(&mut self.window.near_miss.best_a3_pc_net_bps, &block_nm.best_a3_pc_net_bps);
        if self.rpc_latencies.len() >= 256 {
            self.rpc_latencies.pop_front();
        }
        self.rpc_latencies.push_back(rpc_ms);

        let now_ms = Utc::now().timestamp_millis();
        let mut seen_this_block = HashSet::with_capacity(opps.len());

        for opp in opps {
            seen_this_block.insert(opp.route_key.clone());

            if opp.best_net_usd > self.window.max_net_usd {
                self.window.max_net_usd = opp.best_net_usd;
                self.window.max_route_label = format!(
                    "{} ({:+.1}bp / ${:.2} @${:.0})",
                    opp.route_key, opp.best_net_bps, opp.best_net_usd, opp.best_notional_usd
                );
            }

            if let Some(active) = self.active_routes.get_mut(&opp.route_key) {
                active.last_block = block_number;
                active.last_ts_ms = now_ms;
                active.blocks_seen += 1;
                if opp.best_net_usd > active.peak_net_usd {
                    active.peak_net_usd = opp.best_net_usd;
                    active.peak_net_bps = opp.best_net_bps;
                    active.peak_notional_usd = opp.best_notional_usd;
                }
            } else {
                match opp.kind {
                    OpportunityKind::Dex2Hop => self.window.a1_opens += 1,
                    OpportunityKind::Dex3Hop => self.window.a2_opens += 1,
                    OpportunityKind::CrossLayerWs => self.window.a3_ws_opens += 1,
                    OpportunityKind::CrossLayerPrecompile => self.window.a3_pc_opens += 1,
                }
                self.active_routes.insert(
                    opp.route_key.clone(),
                    ActiveRoute {
                        kind: opp.kind.clone(),
                        route_desc: opp.route_desc.clone(),
                        first_block: block_number,
                        last_block: block_number,
                        first_ts_ms: now_ms,
                        last_ts_ms: now_ms,
                        blocks_seen: 1,
                        peak_net_bps: opp.best_net_bps,
                        peak_net_usd: opp.best_net_usd,
                        peak_notional_usd: opp.best_notional_usd,
                    },
                );
                info!(
                    event = "OPP_OPEN",
                    block = block_number,
                    kind = ?opp.kind,
                    net_bps = format!("{:+.2}", opp.best_net_bps),
                    net_usd = format!("${:.2}", opp.best_net_usd),
                    size_usd = format!("${:.0}", opp.best_notional_usd),
                    gross_bps = format!("{:.2}", opp.gross_spread_bps),
                    fee_bps = format!("{:.1}", opp.total_fee_bps),
                    route = %opp.route_desc,
                    detail = %opp.detail,
                    "shadow opportunity opened"
                );
                self.write_jsonl(json!({
                    "event": "OPP_OPEN",
                    "ts_ms": now_ms,
                    "ts_iso": Utc::now().to_rfc3339(),
                    "block": block_number,
                    "route_key": opp.route_key,
                    "kind": opp.kind,
                    "route_desc": opp.route_desc,
                    "gross_spread_bps": opp.gross_spread_bps,
                    "total_fee_bps": opp.total_fee_bps,
                    "best_net_bps": opp.best_net_bps,
                    "best_net_usd": opp.best_net_usd,
                    "best_notional_usd": opp.best_notional_usd,
                    "evals": opp.evals,
                    "detail": opp.detail,
                }));
            }
        }

        // Close routes that disappeared on this block and record survival duration!
        let disappeared: Vec<String> = self
            .active_routes
            .keys()
            .filter(|k| !seen_this_block.contains(*k))
            .cloned()
            .collect();
        for key in disappeared {
            if let Some(r) = self.active_routes.remove(&key) {
                self.emit_closed(&key, &r, block_number, now_ms);
            }
        }
    }

    fn emit_closed(&mut self, key: &str, r: &ActiveRoute, closed_block: u64, now_ms: i64) {
        let block_span = r.last_block.saturating_sub(r.first_block) + 1;
        let duration_ms = (r.last_ts_ms - r.first_ts_ms).max(0);
        self.window.closed_total += 1;
        if block_span >= 2 || r.blocks_seen >= 2 {
            self.window.closed_multi_block += 1;
        }
        self.write_jsonl(json!({
            "event": "OPP_CLOSED",
            "ts_ms": now_ms,
            "ts_iso": Utc::now().to_rfc3339(),
            "route_key": key,
            "kind": r.kind,
            "route_desc": r.route_desc,
            "first_block": r.first_block,
            "last_block": r.last_block,
            "closed_at_block": closed_block,
            "blocks_seen": r.blocks_seen,
            "block_span": block_span,
            "duration_ms": duration_ms,
            "peak_net_bps": r.peak_net_bps,
            "peak_net_usd": r.peak_net_usd,
            "peak_notional_usd": r.peak_notional_usd,
        }));
    }

    pub fn flush_active_routes(&mut self, block_number: u64) {
        let now_ms = Utc::now().timestamp_millis();
        let keys: Vec<String> = self.active_routes.keys().cloned().collect();
        for k in keys {
            if let Some(r) = self.active_routes.remove(&k) {
                self.emit_closed(&k, &r, block_number, now_ms);
            }
        }
    }

    pub fn record_liquidation_candidate(&mut self, cand: &LiquidationCandidate) {
        let key = format!("{}:{}", cand.protocol, cand.borrower);
        // Deduplicate repetitive watch logs (re-log Ready every >=30 blocks, Watch every >=300 blocks, or on status transition)
        let should_log = match self.last_liq_logged.get(&key) {
            None => true,
            Some((prev_blk, prev_status)) => {
                *prev_status != cand.status
                    || (cand.status == LiquidationStatus::Ready
                        && cand.block_number.saturating_sub(*prev_blk) >= 30)
                    || (cand.status == LiquidationStatus::Watch
                        && cand.block_number.saturating_sub(*prev_blk) >= 300)
            }
        };
        if !should_log {
            return;
        }
        self.last_liq_logged
            .insert(key, (cand.block_number, cand.status.clone()));

        match cand.status {
            LiquidationStatus::Ready => {
                self.window.b_ready_events += 1;
                warn!(
                    event = "B_LIQ_READY",
                    protocol = %cand.protocol,
                    borrower = %cand.borrower,
                    hf = format!("{:.4}", cand.health_factor),
                    debt_usd = format!("${:.1}", cand.debt_usd),
                    est_net_usd = format!("${:.2}", cand.est_net_profit_usd),
                    "SHADOW LIQUIDATION TRIGGERED (HF < 1.0)"
                );
            }
            LiquidationStatus::Watch => {
                self.window.b_watch_events += 1;
                info!(
                    event = "B_LIQ_WATCH",
                    protocol = %cand.protocol,
                    borrower = %cand.borrower,
                    hf = format!("{:.4}", cand.health_factor),
                    debt_usd = format!("${:.1}", cand.debt_usd),
                    est_net_usd = format!("${:.2}", cand.est_net_profit_usd),
                    "borrower entered HF < 1.15 watchlist"
                );
            }
        }
        let now_ms = Utc::now().timestamp_millis();
        self.write_jsonl(json!({
            "event": cand.status,
            "ts_ms": now_ms,
            "ts_iso": Utc::now().to_rfc3339(),
            "block": cand.block_number,
            "protocol": cand.protocol,
            "borrower": cand.borrower,
            "collateral_usd": cand.collateral_usd,
            "debt_usd": cand.debt_usd,
            "health_factor": cand.health_factor,
            "hf_minus_1pct": cand.hf_minus_1pct,
            "close_factor": cand.close_factor,
            "seizable_debt_usd": cand.seizable_debt_usd,
            "est_net_profit_usd": cand.est_net_profit_usd,
        }));
    }

    pub fn emit_summary(
        &mut self,
        block_number: u64,
        active_pools: usize,
        ws_msgs: u64,
        ws_age_ms: i64,
        hype_usd: f64,
        lending_stats: Option<LendingStats>,
    ) {
        let (p50, p95) = self.rpc_percentiles();
        let l_summary = match lending_stats {
            Some(s) => format!(
                "borrowers={}(debt={}) watch={} ready={} minHF={}",
                s.total_borrowers,
                s.active_debt_borrowers,
                s.watch_count,
                s.ready_count,
                s.lowest_hf_desc.unwrap_or_else(|| "n/a".into())
            ),
            None => "disabled".into(),
        };
        let nm = &self.window.near_miss;
        let top_spreads = format!(
            "A1={} A2={} A3_WS={} A3_PC={}",
            fmt_nm(&nm.best_a1_net_bps),
            fmt_nm(&nm.best_a2_net_bps),
            fmt_nm(&nm.best_a3_ws_net_bps),
            fmt_nm(&nm.best_a3_pc_net_bps),
        );
        info!(
            blk = block_number,
            total_blks = self.total_blocks,
            win_blks = self.window.blocks,
            pools = active_pools,
            hype = format!("${:.3}", hype_usd),
            rpc_p50_ms = format!("{:.1}", p50),
            rpc_p95_ms = format!("{:.1}", p95),
            rpc_errs = self.window.rpc_errors,
            hc_ws = format!("{}msgs/{}ms", ws_msgs, ws_age_ms),
            opps = format!(
                "A1={} A2={} A3_WS={} A3_PC={} active={} multiBlk={}/{}",
                self.window.a1_opens,
                self.window.a2_opens,
                self.window.a3_ws_opens,
                self.window.a3_pc_opens,
                self.active_routes.len(),
                self.window.closed_multi_block,
                self.window.closed_total
            ),
            top_spot_net = %top_spreads,
            best = if self.window.max_net_usd > 0.0 {
                self.window.max_route_label.as_str()
            } else {
                "none"
            },
            lending = %l_summary,
            "SHADOW_KPI_SUMMARY"
        );
        let now_ms = Utc::now().timestamp_millis();
        self.write_jsonl(json!({
            "event": "KPI_SUMMARY",
            "ts_ms": now_ms,
            "ts_iso": Utc::now().to_rfc3339(),
            "block": block_number,
            "win_blocks": self.window.blocks,
            "rpc_p50_ms": p50,
            "rpc_p95_ms": p95,
            "rpc_errors": self.window.rpc_errors,
            "hype_usd": hype_usd,
            "a1_opens": self.window.a1_opens,
            "a2_opens": self.window.a2_opens,
            "a3_ws_opens": self.window.a3_ws_opens,
            "a3_pc_opens": self.window.a3_pc_opens,
            "top_a1_net_bps": self.window.near_miss.best_a1_net_bps.as_ref().map(|x| x.0),
            "top_a2_net_bps": self.window.near_miss.best_a2_net_bps.as_ref().map(|x| x.0),
            "top_a3_ws_net_bps": self.window.near_miss.best_a3_ws_net_bps.as_ref().map(|x| x.0),
            "top_a3_pc_net_bps": self.window.near_miss.best_a3_pc_net_bps.as_ref().map(|x| x.0),
            "lending": l_summary,
        }));
        self.window = WindowCounters::default();
    }

    fn rpc_percentiles(&self) -> (f64, f64) {
        if self.rpc_latencies.is_empty() {
            return (0.0, 0.0);
        }
        let mut v: Vec<f64> = self.rpc_latencies.iter().copied().collect();
        v.sort_by(|a, b| a.total_cmp(b));
        let p50 = v[v.len() / 2];
        let p95 = v[((v.len() as f64) * 0.95).floor() as usize % v.len()];
        (p50, p95)
    }
}

fn merge_nm(dst: &mut Option<(f64, String)>, src: &Option<(f64, String)>) {
    if let Some((v, lbl)) = src {
        let replace = match dst {
            None => true,
            Some((cur, _)) => *v > *cur,
        };
        if replace {
            *dst = Some((*v, lbl.clone()));
        }
    }
}

fn fmt_nm(slot: &Option<(f64, String)>) -> String {
    match slot {
        Some((bps, lbl)) => format!("{:+.1}bp({})", bps, lbl),
        None => "n/a".into(),
    }
}
