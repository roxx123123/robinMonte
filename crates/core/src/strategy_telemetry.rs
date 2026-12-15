//! Wire types shared between the strategy runtime (publisher) and the live
//! viewer (subscriber) on `strategy.<id>.status`.

use crate::Timestamp;
use serde::{Deserialize, Serialize};

/// Expected operator and lifecycle transitions into Stopped.
pub fn expected_stop_reason(reason: &str) -> bool {
    matches!(reason, "initial mode at startup" | "set by control command" | "shutdown requested" | "flat in ReducePosition")
        || reason.starts_with("flat in ReducePosition: ")
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuoterControlsSnapshot {
    pub half_spread_bps: f64,
    #[serde(default)]
    pub fair_mid_offset_bps: f64,
    /// Maximum notional per order in the instrument's quote currency.
    pub order_notional_limit: Option<f64>,
    /// Maximum absolute position notional at the unshifted fair value, in the instrument’s quote currency.
    pub max_position_notional: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<QuoterTuning>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_notional_settings: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notional_tuning: Option<QuoterNotionalTuning>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoterSettings {
    pub half_spread_bps: f64,
    pub fair_mid_offset_bps: f64,
    pub order_notional_limit: f64,
    pub max_position_notional: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<QuoterNotionalTuning>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoterNotionalTuning {
    pub reprice_outward_bps: f64,
    pub reprice_inward_bps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aster_guard: Option<AsterGuard>,
    pub local: QuoterNotionalSkew,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<QuoterGlobalNotionalSkew>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsterGuard {
    pub adverse_imbalance: f64,
    pub extra_ticks: u8,
    pub inward_hold_ms: u16,
    #[serde(default = "one_tick")]
    pub min_inward_ticks: u8,
    #[serde(default)]
    pub inward_stable_ms: u16,
    #[serde(default)]
    pub single_tick_wait_ms: u16,
}

fn one_tick() -> u8 {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoterNotionalSkew {
    /// Full skew threshold at the unshifted fair value, in quote currency.
    pub full_skew_notional: f64,
    pub entry_skew_bps: f64,
    pub exit_skew_bps: f64,
    pub extra_entry_widen_bps: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoterGlobalNotionalSkew {
    pub skew: QuoterNotionalSkew,
    pub max_position_notional: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoterTuning {
    pub quantity: f64,
    pub prop_maintain: f64,
    pub prop_improve: f64,
    pub prop_skew_entry: f64,
    pub prop_skew_exit: f64,
    pub iterations_widen: f64,
    /// The local iteration cap when the Quoter uses iteration-based limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterations_max: Option<f64>,
    pub prop_skew_entry_widen: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<QuoterGlobalSkew>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoterGlobalSkew {
    pub prop_skew_global_entry: f64,
    pub prop_skew_global_exit: f64,
    pub global_iterations_widen: f64,
    pub global_iterations_max: f64,
    pub prop_skew_global_entry_widen: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyFeedSnapshot {
    pub instrument: String,
    /// Seeded, not stale, not gapped, and not crossed; whether the strategy
    /// may price against it.
    pub valid: bool,
    /// Its data is arriving too old. A stale feed is also invalid.
    #[serde(default)]
    pub stale: bool,
    /// Its best bid is above its best ask. A crossed feed is also invalid.
    #[serde(default)]
    pub crossed: bool,
    /// It lost messages on the way here and is held for a moment. A gapped
    /// feed is also invalid.
    #[serde(default)]
    pub gapped: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrategyPositionSnapshot {
    pub instrument: String,
    pub position: f64,
    pub starting_position: f64,
}

/// The prices and signed contributions to an order's price at submission.
/// All contributions use the same denominator: the instrument's BBO midpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuoteBreakdown {
    pub midpoint: f64,
    pub fair_value: f64,
    pub fair_value_bps: f64,
    pub fair_mid_offset_bps: f64,
    pub half_spread_bps: f64,
    pub local_skew_bps: f64,
    pub local_widen_bps: f64,
    pub global_skew_bps: f64,
    pub global_widen_bps: f64,
    pub price_grid_bps: f64,
    pub post_only_bps: f64,
    pub ladder_bps: f64,
    #[serde(default)]
    pub aster_guard_bps: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrategyOrderSnapshot {
    pub internal_order_id: String,
    pub venue_order_id: Option<String>,
    pub actor_id: String,
    pub instrument: String,
    pub side: String,
    pub order_type: String,
    pub time_in_force: String,
    pub price: f64,
    pub quantity: f64,
    pub remaining_quantity: f64,
    pub filled_quantity: f64,
    pub fee_quote: f64,
    pub status: String,
    pub created_timestamp: Timestamp,
    pub updated_timestamp: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_breakdown: Option<Box<QuoteBreakdown>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_snapshot_defaults_optional_fault_flags_for_legacy_payloads() {
        let feed: StrategyFeedSnapshot =
            serde_json::from_str(r#"{"instrument":"KURU2.MONUSDC","valid":true}"#).unwrap();
        assert_eq!(
            feed,
            StrategyFeedSnapshot {
                instrument: "KURU2.MONUSDC".to_owned(),
                valid: true,
                stale: false,
                crossed: false,
                gapped: false,
            }
        );
    }

    #[test]
    fn telemetry_snapshots_round_trip_json() {
        let feed = StrategyFeedSnapshot {
            instrument: "BINANCE.BTCUSDT".to_owned(),
            valid: false,
            stale: true,
            crossed: false,
            gapped: true,
        };
        assert_eq!(
            serde_json::from_str::<StrategyFeedSnapshot>(&serde_json::to_string(&feed).unwrap())
                .unwrap(),
            feed
        );

        let position = StrategyPositionSnapshot {
            instrument: "BINANCE.BTCUSDT".to_owned(),
            position: -1.5,
            starting_position: 0.25,
        };
        assert_eq!(
            serde_json::from_str::<StrategyPositionSnapshot>(
                &serde_json::to_string(&position).unwrap()
            )
            .unwrap(),
            position
        );

        let order = StrategyOrderSnapshot {
            internal_order_id: "oid-1".to_owned(),
            venue_order_id: Some("vid-9".to_owned()),
            actor_id: "Quoter:q".to_owned(),
            instrument: "BINANCE.BTCUSDT".to_owned(),
            side: "buy".to_owned(),
            order_type: "limit".to_owned(),
            time_in_force: "gtc".to_owned(),
            price: 100_000.5,
            quantity: 0.2,
            remaining_quantity: 0.1,
            filled_quantity: 0.1,
            fee_quote: -0.05,
            status: "partially_filled".to_owned(),
            created_timestamp: 10,
            updated_timestamp: 20,
            quote_breakdown: None,
        };
        assert_eq!(
            serde_json::from_str::<StrategyOrderSnapshot>(&serde_json::to_string(&order).unwrap())
                .unwrap(),
            order
        );
    }
}
