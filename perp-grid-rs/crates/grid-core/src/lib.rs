pub mod backtest;
pub mod indicators;
pub mod overlay;
pub mod planner;
pub mod portfolio;
pub mod precision;
pub mod reconciler;
pub mod trailing;
pub mod types;

pub use backtest::*;
pub use indicators::*;
pub use overlay::*;
pub use planner::*;
pub use portfolio::*;
pub use precision::*;
pub use reconciler::*;
pub use trailing::*;
pub use types::*;

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn now_ns() -> i64 {
    chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() * 1_000_000)
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
