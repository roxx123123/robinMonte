//! `Midpoint` signal.
//!
//! Parameters:
//! - `instrument`: feed instrument to observe.
//! - `exclude_own_orders`: skip levels left empty after removing our orders.
//!
//! Behavior:
//! - Subscribes to book updates for `instrument`.
//! - On each subscribed book update, reads the feed best bid and best ask.
//! - Emits `(best_bid_price + best_ask_price) / 2` when both prices are positive
//!   and the bid is not greater than the ask.
//! - Becomes invalid when either side of the book is missing or crossed.

use monte_config::SignalConfig;
use monte_core::{InstrumentId, SignalId};
use monte_feed::{FeedBookUpdate, FeedMultiLevelBookUpdate};

use crate::{
    BuildError, MutableSignalState, Signal, SignalContext, SignalUpdate, SignalValue, required_id,
    required_string_param,
};

#[derive(Clone, Debug)]
struct MidpointSignal {
    id: SignalId,
    book_update_subscriptions: Vec<InstrumentId>,
    value: SignalValue,
    is_valid: bool,
    dependencies: Vec<SignalId>,
}

impl Signal for MidpointSignal {
    fn id(&self) -> &SignalId {
        &self.id
    }

    fn dependencies(&self) -> &[SignalId] {
        &self.dependencies
    }

    fn book_update_subscriptions(&self) -> &[InstrumentId] {
        &self.book_update_subscriptions
    }

    fn on_book_update(&mut self, _ctx: &SignalContext, event: &FeedBookUpdate) -> SignalUpdate {
        self.update_from_book(event.feed)
    }

    fn on_multi_level_book_update(
        &mut self,
        _ctx: &SignalContext,
        event: &FeedMultiLevelBookUpdate,
    ) -> SignalUpdate {
        self.update_from_book(event.feed)
    }

    fn value(&self) -> SignalValue {
        self.value.clone()
    }

    fn is_valid(&self) -> bool {
        self.is_valid
    }
}

impl MidpointSignal {
    fn update_from_book(&mut self, feed: &monte_feed::Feed) -> SignalUpdate {
        let next = match (feed.best_bid(), feed.best_ask()) {
            (Some(bid), Some(ask))
                if bid.price > 0.0 && ask.price > 0.0 && bid.price <= ask.price =>
            {
                Some((bid.price + ask.price) / 2.0)
            }
            _ => None,
        };
        self.set_number_and_validity(next)
    }
}

impl MutableSignalState for MidpointSignal {
    fn value_mut(&mut self) -> &mut SignalValue {
        &mut self.value
    }

    fn valid_mut(&mut self) -> &mut bool {
        &mut self.is_valid
    }
}

pub(crate) fn build_midpoint_signal(config: &SignalConfig) -> Result<Box<dyn Signal>, BuildError> {
    if crate::optional_bool_param(config, "exclude_own_orders", false)? {
        return super::microprice::build_excluding_midpoint(config);
    }
    Ok(Box::new(MidpointSignal {
        id: required_id(config)?,
        book_update_subscriptions: vec![required_string_param(config, "instrument")?.into()],
        value: SignalValue::default(),
        is_valid: false,
        dependencies: Vec::new(),
    }))
}
