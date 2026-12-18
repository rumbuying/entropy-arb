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
}
