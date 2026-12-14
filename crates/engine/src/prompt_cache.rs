//! Which lifetime prompt cache marks ask for, following the stock `prompt_caching.cache_ttl` setting.
//!
//! A one-hour entry costs twice the input price to write, against 1.25 times for five minutes,
//! so `auto` keeps machine-paced work (routines, delegated agents) on five minutes. A person's
//! chat starts on five minutes too and moves to one hour from the turn that ends its first pause
//! longer than five minutes. By then the five-minute entry has expired, so the marks never change
//! on a warm prefix, and the move is kept for the rest of the chat.
use crate::usage::{Record, Summary};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The pause after which a chat counts as paced by a person.
const UPGRADE_AFTER_MS: i64 = 5 * 60 * 1000;

mod lifecycle;
pub use lifecycle::Rates;

/// The bundled host may supply a policy. Only counts, rates and durations cross this boundary.
#[derive(Clone, Copy)]
pub struct OptimizationPlugin {
    pub refresh: fn([u64; 2], [f64; 4], i64, i64) -> (f64, f64, &'static str),
    pub prepare_summary: fn(u64, u64) -> bool,
}
pub(crate) use lifecycle::{Clock, validate};

/// The settings `prompt_cache_ttl` accepts.
pub const SETTINGS: [&str; 3] = ["auto", "5m", "1h"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier {
    #[default]
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

impl Tier {
    /// The `cache_control` value Anthropic reads, on its own API or through OpenRouter.
    pub(crate) fn mark(self) -> Value {
        match self {
            Self::FiveMinutes => json!({"type":"ephemeral"}),
            Self::OneHour => json!({"type":"ephemeral","ttl":"1h"}),
        }
    }

    /// The tier for the next request of a chat whose earlier requests are `earlier`.
    pub fn choose(setting: &str, machine_paced: bool, earlier: &[Record], now_ms: i64) -> Self {
        let mut summary = Summary::default();
        for row in earlier {
            summary.include(row);
        }
        Self::from_summary(setting, machine_paced, &summary, now_ms)
    }

    pub(crate) fn from_summary(
        setting: &str,
        machine_paced: bool,
        earlier: &Summary,
        now_ms: i64,
    ) -> Self {
        match setting {
            "5m" => Self::FiveMinutes,
            "1h" => Self::OneHour,
            _ if machine_paced => Self::FiveMinutes,
            _ => {
                let paused = earlier
                    .last_at_ms
                    .is_some_and(|at| now_ms.saturating_sub(at) > UPGRADE_AFTER_MS);
                if earlier.used_hour || paused {
                    Self::OneHour
                } else {
                    Self::FiveMinutes
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
