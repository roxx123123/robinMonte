use crate::RuntimeBuildError;
use crate::worker_venue::{WorkerLiveExecutionVenue, guard};
use monte_config::{AsterVenueConfig, VenueConfig};
use monte_strategy::OrderSizeRules;
use monte_venues::aster::{
    AsterLiveConfig, CHAIN_ID, PRIVATE_WS_URL, REST_URL, connect_aster_live_venue,
};
use monte_venues::{
    evm::hex::{address_hex, parse_address},
    strategy_key,
};

pub(crate) fn user(venue: &AsterVenueConfig) -> Result<String, String> {
    let user = strategy_key::from_env_named(venue.user_env.as_deref().unwrap_or("ASTER_USER"))?;
    parse_address(&user)
        .map(|address| address_hex(&address))
        .map_err(|_| "invalid Aster user address".into())
}

pub(crate) fn signer(venue: &AsterVenueConfig) -> Result<String, String> {
    let signer =
        strategy_key::from_env_named(venue.signer_env.as_deref().unwrap_or("ASTER_SIGNER"))?;
    parse_address(&signer)
        .map(|address| address_hex(&address))
        .map_err(|_| "invalid Aster signer address".into())
}

pub(crate) fn build(
    config: &VenueConfig,
    venue: &AsterVenueConfig,
) -> Result<(WorkerLiveExecutionVenue, OrderSizeRules), RuntimeBuildError> {
    let user = user(venue).map_err(RuntimeBuildError::Venue)?;
    let signer = signer(venue).map_err(RuntimeBuildError::Venue)?;
    let private_key =
        strategy_key::from_env_named(config.private_key_env()).map_err(RuntimeBuildError::Venue)?;
    if let Some(lane) = monte_venues::aster::nonce_lane().map_err(RuntimeBuildError::Venue)? {
        let symbol = venue
            .symbol
            .as_deref()
            .ok_or(RuntimeBuildError::MissingField("venue.symbol"))?;
        crate::wallet_lock::claim_shared_aster_account(&format!("aster-user-{user}"))?;
        crate::wallet_lock::claim_shared_aster_account(&format!("aster-signer-{signer}"))?;
        crate::wallet_lock::claim_account(&format!(
            "aster-{user}-{}",
            symbol.to_ascii_uppercase()
        ))?;
        crate::wallet_lock::claim_account(&format!("aster-{signer}-nonce-{lane}"))?;
    } else {
        crate::wallet_lock::claim_account(&format!("aster-user-{user}"))?;
        crate::wallet_lock::claim_account(&format!("aster-signer-{signer}"))?;
    }
    let (worker, definition) = connect_aster_live_venue(AsterLiveConfig {
        instrument: venue
            .instrument
            .clone()
            .ok_or(RuntimeBuildError::MissingField("venue.instrument"))?,
        symbol: venue
            .symbol
            .clone()
            .ok_or(RuntimeBuildError::MissingField("venue.symbol"))?,
        tick_size: venue
            .tick_size
            .ok_or(RuntimeBuildError::MissingField("venue.tick_size"))?,
        rest_url: REST_URL.into(),
        stream_url: PRIVATE_WS_URL.into(),
        chain_id: CHAIN_ID,
        user,
        signer,
        private_key,
    })
    .map_err(|error| RuntimeBuildError::Venue(error.to_string()))?;
    let rules =
        crate::order_rules::binance_order_rules(&definition).map_err(RuntimeBuildError::Venue)?;
    Ok((
        guard(
            worker,
            venue.max_order_quantity,
            venue.max_order_quote_notional,
        ),
        rules,
    ))
}

// Preview before the manager creates a child. A suppressed inward quote is
// recomputed on the next signal; it never sits in a queue at a stale price.
pub(crate) fn admit(
    intent: monte_actors::OrderIntent,
    engine: &monte_strategy::StrategyEngine,
) -> Option<monte_actors::OrderIntent> {
    use monte_actors::{OrderIntent, preferred_resting_order};
    use monte_core::Side;
    use monte_venues::aster::budget::{Traffic, preview};
    let manager = &engine.order_manager;
    if let OrderIntent::Cancel {
        actor_id,
        instrument,
        ..
    }
    | OrderIntent::CancelOrder {
        actor_id,
        instrument,
        ..
    }
    | OrderIntent::CancelAllForActor {
        actor_id,
        instrument,
    }
    | OrderIntent::AmendLimit {
        actor_id,
        instrument,
        ..
    } = &intent
        && instrument.as_str().starts_with("ASTER.")
        && let Some(slot) = engine
            .strategy
            .actors()
            .iter()
            .find(|a| a.actor.id() == actor_id && &a.instrument == instrument)
    {
        let marks = [slot.bid_valuation.as_ref(), slot.ask_valuation.as_ref()].map(|id| {
            let snap = engine
                .market_data
                .signal_snapshot(id.unwrap_or(&slot.valuation))?;
            match snap.value {
                monte_signals::SignalValue::Number(v)
                    if snap.is_valid && v.is_finite() && v > 0. =>
                {
                    Some(v)
                }
                _ => None,
            }
        });
        monte_venues::aster::budget::remember(instrument, actor_id, marks);
    }
    let traffic = match &intent {
        OrderIntent::SubmitLimit { instrument, .. }
            if instrument.as_str().starts_with("ASTER.") =>
        {
            Traffic::Submit
        }
        OrderIntent::AmendLimit {
            instrument,
            actor_id,
            side,
            price,
            quantity,
        } if instrument.as_str().starts_with("ASTER.") => {
            let orders = manager.resting_orders_for(actor_id, instrument);
            let old = preferred_resting_order(&orders, *side)?;
            if *quantity < old.quantity
                || match side {
                    Side::Buy => *price < old.price,
                    Side::Sell => *price > old.price,
                }
            {
                Traffic::Outward
            } else {
                Traffic::Inward
            }
        }
        _ => return Some(intent),
    };
    let allowed = preview(traffic).unwrap_or_else(|error| {
        eprintln!("Aster budget unavailable, withholding quote: {error}");
        false
    });
    if allowed {
        Some(intent)
    } else if traffic == Traffic::Outward
        && let OrderIntent::AmendLimit {
            actor_id,
            instrument,
            side,
            ..
        } = intent
    {
        eprintln!("aster_budget outward_to_cancel instrument={instrument} side={side:?}");
        Some(OrderIntent::Cancel {
            actor_id,
            instrument,
            side,
        })
    } else {
        None
    }
}
