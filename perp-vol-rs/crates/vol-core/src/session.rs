use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc, Weekday};
use serde::{Deserialize, Serialize};

/// US Equity Regular / PreClose / Extended / Closed session FSM (America/New_York with auto-DST).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum UsEquitySession {
    /// Mon-Fri 09:30 - 15:48 ET (tightest RWA liquidity; new entries allowed)
    Regular,
    /// Mon-Fri 15:48 - 15:58 ET (10-min pre-close EOD unwind window; no new entries, flatten open OI)
    PreClose,
    /// Mon-Fri 04:00 - 09:30 ET & 15:58 - 20:00 ET (thin extended hours; reduce-only)
    Extended,
    /// Overnight 20:00 - 04:00 ET or Saturday/Sunday
    Closed,
}

impl UsEquitySession {
    pub fn as_str(self) -> &'static str {
        match self {
            UsEquitySession::Regular => "REGULAR",
            UsEquitySession::PreClose => "PRE_CLOSE",
            UsEquitySession::Extended => "EXTENDED",
            UsEquitySession::Closed => "CLOSED",
        }
    }

    pub fn now() -> Self {
        Self::at(Utc::now())
    }

    /// Mon-Fri 09:30 - 09:40 ET opening bell volatility buffer (no new US equity entries).
    pub fn is_opening_buffer_at(utc: DateTime<Utc>) -> bool {
        let offset_hours = if is_us_eastern_dst(utc) { -4 } else { -5 };
        let et = utc + Duration::hours(offset_hours);
        if matches!(et.weekday(), Weekday::Sat | Weekday::Sun) {
            return false;
        }
        let mins = et.hour() * 60 + et.minute();
        (9 * 60 + 30..9 * 60 + 40).contains(&mins)
    }

    /// Whether new US equity entries are allowed (Mon-Fri 09:40 - 15:48 ET, avoiding opening bell).
    pub fn allows_new_entry_at(utc: DateTime<Utc>) -> bool {
        Self::at(utc) == UsEquitySession::Regular && !Self::is_opening_buffer_at(utc)
    }

    pub fn at(utc: DateTime<Utc>) -> Self {
        let offset_hours = if is_us_eastern_dst(utc) { -4 } else { -5 };
        let et = utc + Duration::hours(offset_hours);
        match et.weekday() {
            Weekday::Sat | Weekday::Sun => return UsEquitySession::Closed,
            _ => {}
        }
        let mins = et.hour() * 60 + et.minute();
        if (9 * 60 + 30..15 * 60 + 48).contains(&mins) {
            UsEquitySession::Regular
        } else if (15 * 60 + 48..15 * 60 + 58).contains(&mins) {
            UsEquitySession::PreClose
        } else if (4 * 60..9 * 60 + 30).contains(&mins) || (15 * 60 + 58..20 * 60).contains(&mins) {
            UsEquitySession::Extended
        } else {
            UsEquitySession::Closed
        }
    }
}

/// TradFi precious-metal perps (`XAU`, `XAG`) whose underlying spot/COMEX markets close
/// over the weekend (Fri 17:00 ET -> Sun 18:00 ET).
pub fn is_tradfi_metal_symbol(symbol: &str) -> bool {
    matches!(symbol.trim().to_ascii_uppercase().as_str(), "XAU" | "XAG")
}

/// Whether TradFi precious-metal spot/COMEX markets are in weekend closure at `utc`
/// (Fri 16:45 ET through Sun 18:15 ET, America/New_York auto-DST, including 15-min
/// liquidity ramp buffers on both ends).
pub fn is_tradfi_metal_weekend_closed_at(utc: DateTime<Utc>) -> bool {
    let offset_hours = if is_us_eastern_dst(utc) { -4 } else { -5 };
    let et = utc + Duration::hours(offset_hours);
    let mins = et.hour() * 60 + et.minute();
    match et.weekday() {
        Weekday::Sat => true,
        Weekday::Fri => mins >= 16 * 60 + 45,
        Weekday::Sun => mins < 18 * 60 + 15,
        _ => false,
    }
}

pub fn is_tradfi_metal_weekend_closed() -> bool {
    is_tradfi_metal_weekend_closed_at(Utc::now())
}

/// Exact US Eastern Time DST rule (since 2007):
/// Starts 2nd Sunday of March at 07:00 UTC (02:00 EST -> 03:00 EDT).
/// Ends 1st Sunday of November at 06:00 UTC (02:00 EDT -> 01:00 EST).
pub fn is_us_eastern_dst(utc: DateTime<Utc>) -> bool {
    let year = utc.year();
    let dst_start_day = nth_sunday_of_month(year, 3, 2);
    let dst_end_day = nth_sunday_of_month(year, 11, 1);
    let start_utc = Utc
        .with_ymd_and_hms(year, 3, dst_start_day, 7, 0, 0)
        .unwrap();
    let end_utc = Utc
        .with_ymd_and_hms(year, 11, dst_end_day, 6, 0, 0)
        .unwrap();
    utc >= start_utc && utc < end_utc
}

fn nth_sunday_of_month(year: i32, month: u32, nth: u32) -> u32 {
    let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
    let wd = first.weekday().num_days_from_sunday(); // Sun=0..Sat=6
    let first_sun = if wd == 0 { 1 } else { 8 - wd };
    first_sun + (nth - 1) * 7
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_equity_session_handles_winter_est_and_summer_edt() {
        // 2026-12-10 Thu (EST = UTC-5)
        let reg_est = Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap(); // 10:00 ET
        let pre_est = Utc.with_ymd_and_hms(2026, 12, 10, 20, 50, 0).unwrap(); // 15:50 ET
        let ext_est = Utc.with_ymd_and_hms(2026, 12, 10, 13, 0, 0).unwrap(); // 08:00 ET
        let cls_est = Utc.with_ymd_and_hms(2026, 12, 10, 4, 0, 0).unwrap(); // 23:00 ET prev day
        let sat_est = Utc.with_ymd_and_hms(2026, 12, 12, 15, 0, 0).unwrap(); // Sat
        assert_eq!(UsEquitySession::at(reg_est), UsEquitySession::Regular);
        assert_eq!(UsEquitySession::at(pre_est), UsEquitySession::PreClose);
        assert_eq!(UsEquitySession::at(ext_est), UsEquitySession::Extended);
        assert_eq!(UsEquitySession::at(cls_est), UsEquitySession::Closed);
        assert_eq!(UsEquitySession::at(sat_est), UsEquitySession::Closed);

        // 2026-07-15 Wed (EDT = UTC-4): 13:35 UTC = 09:35 ET (Regular, but in 10-min opening buffer!),
        // 13:40 UTC = 09:40 ET (new entries allowed!), 19:50 UTC = 15:50 ET (PreClose!)
        let open_buf_edt = Utc.with_ymd_and_hms(2026, 7, 15, 13, 35, 0).unwrap();
        let entry_ok_edt = Utc.with_ymd_and_hms(2026, 7, 15, 13, 40, 0).unwrap();
        let pre_edt = Utc.with_ymd_and_hms(2026, 7, 15, 19, 50, 0).unwrap();
        assert!(is_us_eastern_dst(open_buf_edt));
        assert_eq!(UsEquitySession::at(open_buf_edt), UsEquitySession::Regular);
        assert!(UsEquitySession::is_opening_buffer_at(open_buf_edt));
        assert!(!UsEquitySession::allows_new_entry_at(open_buf_edt));
        assert!(!UsEquitySession::is_opening_buffer_at(entry_ok_edt));
        assert!(UsEquitySession::allows_new_entry_at(entry_ok_edt));
        assert_eq!(UsEquitySession::at(pre_edt), UsEquitySession::PreClose);
        assert!(!UsEquitySession::allows_new_entry_at(pre_edt));
    }

    #[test]
    fn tradfi_metal_weekend_gate_matches_comex_hours() {
        assert!(is_tradfi_metal_symbol("XAU"));
        assert!(is_tradfi_metal_symbol("xag"));
        assert!(!is_tradfi_metal_symbol("HYPE"));
        assert!(!is_tradfi_metal_symbol("SOL"));

        // 2026-12-18 Fri (EST = UTC-5): 21:40 UTC = 16:40 ET (open), 21:45 UTC = 16:45 ET (closed)
        let fri_open = Utc.with_ymd_and_hms(2026, 12, 18, 21, 40, 0).unwrap();
        let fri_closed = Utc.with_ymd_and_hms(2026, 12, 18, 21, 45, 0).unwrap();
        // 2026-12-19 Sat (closed all day)
        let sat = Utc.with_ymd_and_hms(2026, 12, 19, 16, 40, 0).unwrap();
        // 2026-12-20 Sun (EST = UTC-5): 23:10 UTC = 18:10 ET (closed), 23:15 UTC = 18:15 ET (open)
        let sun_closed = Utc.with_ymd_and_hms(2026, 12, 20, 23, 10, 0).unwrap();
        let sun_open = Utc.with_ymd_and_hms(2026, 12, 20, 23, 15, 0).unwrap();
        assert!(!is_tradfi_metal_weekend_closed_at(fri_open));
        assert!(is_tradfi_metal_weekend_closed_at(fri_closed));
        assert!(is_tradfi_metal_weekend_closed_at(sat));
        assert!(is_tradfi_metal_weekend_closed_at(sun_closed));
        assert!(!is_tradfi_metal_weekend_closed_at(sun_open));

        // 2026-07-17 Fri (EDT = UTC-4): 20:45 UTC = 16:45 ET (closed)
        let fri_edt_closed = Utc.with_ymd_and_hms(2026, 7, 17, 20, 45, 0).unwrap();
        let sun_edt_open = Utc.with_ymd_and_hms(2026, 7, 19, 22, 15, 0).unwrap(); // 18:15 EDT
        assert!(is_tradfi_metal_weekend_closed_at(fri_edt_closed));
        assert!(!is_tradfi_metal_weekend_closed_at(sun_edt_open));
    }
}
