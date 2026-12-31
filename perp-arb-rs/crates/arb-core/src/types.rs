use chrono::{DateTime, Datelike, Timelike, Utc, Weekday};
use chrono_tz::America::New_York;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VenueId {
    Arcus,
    LighterRh,
    LighterMain,
    EntropyIo,
    HlMain,
    BinanceF,
    #[serde(rename = "popdex")]
    PopDex,
    Bulk,
    Backpack,
    Ondo,
    HlXyz,
}

impl VenueId {
    pub fn as_str(&self) -> &'static str {
        match self {
            VenueId::Arcus => "arcus",
            VenueId::LighterRh => "lighter-rh",
            VenueId::LighterMain => "lighter-main",
            VenueId::EntropyIo => "entropy-io",
            VenueId::HlMain => "hl-main",
            VenueId::BinanceF => "binance-f",
            VenueId::PopDex => "popdex",
            VenueId::Bulk => "bulk",
            VenueId::Backpack => "backpack",
            VenueId::Ondo => "ondo",
            VenueId::HlXyz => "hl-xyz",
        }
    }

    pub fn is_usdg(&self) -> bool {
        matches!(self, VenueId::LighterRh)
    }

    /// True if this venue settles into the single Hyperliquid Unified USDC Account
    /// (`HlMain` + `EntropyIo` + `HlXyz`).
    pub fn is_hl_unified(&self) -> bool {
        matches!(self, VenueId::HlMain | VenueId::EntropyIo | VenueId::HlXyz)
    }

    /// Settlement quote currency for this venue (`USDT`, `USDG`, or `USDC`).
    pub fn settlement_currency(&self) -> &'static str {
        match self {
            VenueId::PopDex => "USDT",
            VenueId::LighterRh => "USDG",
            _ => "USDC",
        }
    }

    /// Safe internal account alias for telemetry/ledger deduplication (never stores credentials).
    pub fn account_alias(&self) -> &'static str {
        match self {
            VenueId::HlMain | VenueId::EntropyIo | VenueId::HlXyz => "hl_unified",
            VenueId::LighterMain => "lighter_main",
            VenueId::LighterRh => "lighter_rh",
            VenueId::Arcus => "arcus_main",
            VenueId::PopDex => "popdex_main",
            VenueId::Bulk => "bulk_main",
            VenueId::Backpack => "backpack_main",
            VenueId::Ondo => "ondo_main",
            VenueId::BinanceF => "binance_leader",
        }
    }
}

impl fmt::Display for VenueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AssetClass {
    Crypto,
    UsEquity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    #[inline]
    pub fn opposite(self) -> Self {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }

    #[inline]
    pub fn sign(self) -> f64 {
        match self {
            Side::Buy => 1.0,
            Side::Sell => -1.0,
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Side::Buy => f.write_str("buy"),
            Side::Sell => f.write_str("sell"),
        }
    }
}

/// Fixed-point price scaled by `10^PRICE_SCALE_DECIMALS` (1e8) for zero-drift BTreeMap keys.
pub const PRICE_SCALE: f64 = 1e8;
pub const QTY_SCALE: f64 = 1e8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PriceScaled(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct QtyScaled(pub i64);

impl PriceScaled {
    #[inline]
    pub fn from_f64(px: f64) -> Self {
        Self((px * PRICE_SCALE).round() as i64)
    }

    #[inline]
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / PRICE_SCALE
    }
}

impl QtyScaled {
    #[inline]
    pub fn from_f64(qty: f64) -> Self {
        Self((qty * QTY_SCALE).round() as i64)
    }

    #[inline]
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / QTY_SCALE
    }
}

/// Venue-specific market precision, fees, and identifiers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstrumentSpec {
    pub venue: VenueId,
    /// Canonical symbol, e.g. "HYPE", "MU"
    pub symbol: String,
    /// Exchange wire symbol, e.g. "HYPE-USD", "io:MU", "MU"
    pub venue_symbol: String,
    /// Numeric market/asset id where applicable (Lighter market_id, Arcus marketId, HL asset_id)
    pub market_id: i64,
    pub price_decimals: u32,
    pub size_decimals: u32,
    pub tick_size: f64,
    pub step_size: f64,
    pub min_base: f64,
    pub min_notional: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub max_leverage: f64,
    /// Hyperliquid uses 5 significant figures capped by (6 - sz_decimals)
    pub use_hl_sigfig: bool,
    /// Optional price-tiered tick schedule (e.g. Arcus `tickTiers`: sorted `(up_to_price, tick)` where
    /// `f64::INFINITY` denotes the open top tier). `tick_size` stays the base atomic tick for signing.
    #[serde(default)]
    pub tick_tiers: Vec<(f64, f64)>,
}

impl InstrumentSpec {
    /// Round price onto the exchange's valid tick grid.
    /// `round_up = true` rounds towards +infinity (for sells or buy slippage bounds).
    pub fn round_price(&self, px: f64, round_up: bool) -> f64 {
        if px <= 0.0 || !px.is_finite() {
            return px;
        }
        if self.use_hl_sigfig {
            let max_dec = 6i32.saturating_sub(self.size_decimals as i32).max(0);
            let sig_dec = 4 - px.log10().floor() as i32;
            let dec = max_dec.min(sig_dec).max(0);
            let factor = 10f64.powi(dec);
            let v = if round_up {
                (px * factor - 1e-9).ceil() / factor
            } else {
                (px * factor + 1e-9).floor() / factor
            };
            (v * 1e8).round() / 1e8
        } else if !self.tick_tiers.is_empty() || self.tick_size > 0.0 {
            let mut tick = self.effective_tick(px);
            let mut ticks = if round_up {
                (px / tick - 1e-9).ceil()
            } else {
                (px / tick + 1e-9).floor()
            };
            let mut v = ticks * tick;
            // Re-snap if rounding crossed into a coarser price tier (e.g. Arcus tier boundary)
            if !self.tick_tiers.is_empty() && v > 0.0 {
                let tick2 = self.effective_tick(v);
                if tick2 > tick * (1.0 + 1e-9) {
                    tick = tick2;
                    ticks = if round_up {
                        (v / tick - 1e-9).ceil()
                    } else {
                        (v / tick + 1e-9).floor()
                    };
                    v = ticks * tick;
                }
            }
            let f = 10f64.powi(self.price_decimals.min(10) as i32);
            (v * f).round() / f
        } else {
            let f = 10f64.powi(self.price_decimals as i32);
            let v = if round_up {
                (px * f - 1e-9).ceil() / f
            } else {
                (px * f + 1e-9).floor() / f
            };
            (v * f).round() / f
        }
    }

    pub fn floor_qty(&self, qty: f64) -> f64 {
        if qty <= 0.0 || !qty.is_finite() {
            return 0.0;
        }
        let step = if self.step_size > 0.0 {
            self.step_size
        } else {
            10f64.powi(-(self.size_decimals as i32))
        };
        let lots = (qty / step + 1e-9).floor();
        let v = lots * step;
        let f = 10f64.powi(self.size_decimals.min(10) as i32);
        (v * f).round() / f
    }

    pub fn format_price(&self, px: f64) -> String {
        if self.use_hl_sigfig {
            let s = format!("{:.8}", px);
            let s = s.trim_end_matches('0').trim_end_matches('.');
            s.to_string()
        } else {
            format!("{:.prec$}", px, prec = self.price_decimals as usize)
        }
    }

    pub fn format_qty(&self, qty: f64) -> String {
        if self.use_hl_sigfig {
            let s = format!("{:.prec$}", qty, prec = self.size_decimals as usize);
            let s = if s.contains('.') {
                s.trim_end_matches('0').trim_end_matches('.')
            } else {
                &s
            };
            s.to_string()
        } else {
            format!("{:.prec$}", qty, prec = self.size_decimals as usize)
        }
    }

    pub fn effective_tick(&self, ref_px: f64) -> f64 {
        if self.use_hl_sigfig && ref_px > 0.0 {
            let max_dec = 6i32.saturating_sub(self.size_decimals as i32).max(0);
            let sig_dec = 4 - ref_px.log10().floor() as i32;
            let dec = max_dec.min(sig_dec).max(0);
            10f64.powi(-dec)
        } else if !self.tick_tiers.is_empty() && ref_px > 0.0 {
            for &(up_to, t) in &self.tick_tiers {
                if ref_px < up_to && t > 0.0 {
                    return t;
                }
            }
            if let Some(&(_, t)) = self.tick_tiers.last() {
                if t > 0.0 {
                    return t;
                }
            }
            if self.tick_size > 0.0 {
                self.tick_size
            } else {
                10f64.powi(-(self.price_decimals as i32))
            }
        } else if self.tick_size > 0.0 {
            self.tick_size
        } else {
            10f64.powi(-(self.price_decimals as i32))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    PendingNew,
    Open,
    PendingModify,
    PendingCancel,
    PartiallyFilled,
    Filled,
    Canceled,
    Rejected,
    WouldCross,
    Unknown,
}

impl OrderStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            OrderStatus::Filled
                | OrderStatus::Canceled
                | OrderStatus::Rejected
                | OrderStatus::WouldCross
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillEvent {
    pub venue: VenueId,
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: String,
    /// Globally unique per-venue fill/trade id for idempotent deduplication
    pub trade_id: String,
    pub side: Side,
    /// Incremental newly filled base qty (never cumulative)
    pub qty_delta: f64,
    pub price: f64,
    pub fee_usd: f64,
    pub is_maker: bool,
    pub exchange_ts_us: i64,
    pub recv_ts_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderUpdateEvent {
    pub venue: VenueId,
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: String,
    pub side: Side,
    pub status: OrderStatus,
    pub price: f64,
    pub orig_qty: f64,
    pub filled_qty: f64,
    pub avg_px: Option<f64>,
    pub reason: Option<String>,
    pub recv_ts_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FundingUpdate {
    pub venue: VenueId,
    pub symbol: String,
    /// Hourly funding rate as a fraction (e.g. +0.0000125 = +0.125 bps/hr; positive = longs pay shorts)
    pub hourly_rate: f64,
    pub mark_px: Option<f64>,
    pub recv_ts_us: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VenuePosition {
    pub symbol: String,
    /// Signed base size (+long, -short)
    pub size: f64,
    pub entry_px: Option<f64>,
    pub unrealized_pnl: Option<f64>,
    pub liq_px: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub venue: Option<VenueId>,
    pub equity_usd: f64,
    pub free_collateral_usd: f64,
    pub margin_used_usd: f64,
    pub positions: Vec<VenuePosition>,
    pub ts_us: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsEquitySession {
    Regular,  // Mon-Fri 09:30 - 15:50 ET (10-min pre-close MOC auction guard)
    Extended, // Mon-Fri 04:00 - 09:30 & 15:50 - 20:00 ET
    Closed,   // Overnight 20:00 - 04:00 ET or Weekend
}

impl UsEquitySession {
    pub fn at(utc: DateTime<Utc>) -> Self {
        let et = utc.with_timezone(&New_York);
        match et.weekday() {
            Weekday::Sat | Weekday::Sun => return UsEquitySession::Closed,
            _ => {}
        }
        let mins = et.hour() * 60 + et.minute();
        if (9 * 60 + 30..15 * 60 + 50).contains(&mins) {
            UsEquitySession::Regular
        } else if (4 * 60..9 * 60 + 30).contains(&mins) || (15 * 60 + 50..20 * 60).contains(&mins) {
            UsEquitySession::Extended
        } else {
            UsEquitySession::Closed
        }
    }
}

#[inline]
pub fn now_us() -> i64 {
    Utc::now().timestamp_micros()
}

#[inline]
pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

#[inline]
pub fn now_ns() -> i64 {
    Utc::now().timestamp_nanos_opt().unwrap_or_else(|| now_us() * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_hl_sigfig_rounding() {
        let spec = InstrumentSpec {
            venue: VenueId::EntropyIo,
            symbol: "MU".into(),
            venue_symbol: "io:MU".into(),
            market_id: 110001,
            price_decimals: 2,
            size_decimals: 2,
            tick_size: 0.01,
            step_size: 0.01,
            min_base: 0.01,
            min_notional: 10.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.9,
            max_leverage: 10.0,
            use_hl_sigfig: true,
            tick_tiers: Vec::new(),
        };
        assert_eq!(spec.round_price(105.129, false), 105.12);
        assert_eq!(spec.round_price(105.121, true), 105.13);
        assert_eq!(spec.round_price(1812.34, false), 1812.3);
        assert_eq!(spec.round_price(1812.34, true), 1812.4);

        // Arcus USELESS tickTiers regression: $0.11948 must snap to 0.00005 tier (0.11950 up / 0.11945 down)
        let arcus_spec = InstrumentSpec {
            venue: VenueId::Arcus,
            symbol: "USELESS".into(),
            venue_symbol: "USELESS-USD".into(),
            market_id: 66,
            price_decimals: 5,
            size_decimals: 4,
            tick_size: 0.00001,
            step_size: 0.0001,
            min_base: 0.1,
            min_notional: 5.0,
            maker_fee_bps: 1.5,
            taker_fee_bps: 4.5,
            max_leverage: 5.0,
            use_hl_sigfig: false,
            tick_tiers: vec![
                (0.05, 0.00001),
                (0.10, 0.00002),
                (0.20, 0.00005),
                (f64::INFINITY, 0.0001),
            ],
        };
        assert!((arcus_spec.effective_tick(0.11948) - 0.00005).abs() < 1e-12);
        assert!((arcus_spec.round_price(0.11948, true) - 0.11950).abs() < 1e-9);
        assert!((arcus_spec.round_price(0.11948, false) - 0.11945).abs() < 1e-9);
        assert!((arcus_spec.round_price(0.11817, true) - 0.11820).abs() < 1e-9);
        assert!((arcus_spec.round_price(0.04123, true) - 0.04123).abs() < 1e-9);
        assert!((arcus_spec.round_price(0.09999, true) - 0.10000).abs() < 1e-9);
        // Base tick_size stays atomic 0.00001 for Ed25519 px_ticks signing
        assert_eq!((arcus_spec.round_price(0.11948, true) / arcus_spec.tick_size).round() as i64, 11950);
    }

    #[test]
    fn test_us_equity_session() {
        // 2026-12-10 is Thursday (EST = UTC-5)
        let reg = Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap(); // 10:00 ET
        let moc = Utc.with_ymd_and_hms(2026, 12, 10, 20, 55, 0).unwrap(); // 15:55 ET (MOC guard)
        let ext = Utc.with_ymd_and_hms(2026, 12, 10, 13, 0, 0).unwrap(); // 08:00 ET
        let cls = Utc.with_ymd_and_hms(2026, 12, 10, 4, 0, 0).unwrap();  // 23:00 ET prev day
        let sat = Utc.with_ymd_and_hms(2026, 12, 12, 15, 0, 0).unwrap(); // Saturday
        assert_eq!(UsEquitySession::at(reg), UsEquitySession::Regular);
        assert_eq!(UsEquitySession::at(moc), UsEquitySession::Extended);
        assert_eq!(UsEquitySession::at(ext), UsEquitySession::Extended);
        assert_eq!(UsEquitySession::at(cls), UsEquitySession::Closed);
        assert_eq!(UsEquitySession::at(sat), UsEquitySession::Closed);
    }
}
