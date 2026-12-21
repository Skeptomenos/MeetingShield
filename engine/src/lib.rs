//! Meeting Shield's local calendar and reminder engine. Times are Unix seconds.
#![forbid(unsafe_code)]

pub mod calendar;
pub mod display;
pub mod import;
pub mod links;
pub mod material;
pub mod migration;
pub mod preferences;
pub mod rules;
pub mod scheduler;
pub mod storage;
pub mod sync;

pub use preferences::Preferences;
pub use scheduler::Scheduler;
use serde::{Deserialize, Serialize};

/// One timed occurrence. IDs are scoped to the account and calendar.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meeting {
    pub id: String,
    pub account: String,
    pub calendar: String,
    pub title: String,
    pub start: i64,
    pub end: i64,
    pub join_url: Option<String>,
}
