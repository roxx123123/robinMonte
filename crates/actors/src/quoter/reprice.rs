use super::{Quoter, QuoterPriceChangeMode, post_only_price_crosses_book, side_orders};
use crate::{ActorContext, ActorOrderStatus, OrderIntent};
use monte_core::Side;
use monte_core::venue_capabilities::venue_capabilities_for_instrument;

impl Quoter {
    pub(super) fn aster_amend(&self) -> bool {
        self.price_change_mode == QuoterPriceChangeMode::Amend
            && self.params.instrument.as_str().starts_with("ASTER.")
    }

    pub(super) fn effective_price_change_mode(&self) -> QuoterPriceChangeMode {
        if self.aster_amend() {
            return QuoterPriceChangeMode::Amend;
        }
        if self.pipelines_cancels()
            && (self.controls.is_some()
                || self.price_change_mode == QuoterPriceChangeMode::CancelThenSubmit)
        {
            QuoterPriceChangeMode::CancelAndSubmit
        } else if self.controls.is_some() {
            QuoterPriceChangeMode::CancelThenSubmit
        } else {
            self.price_change_mode
        }
    }

    pub(super) fn pipelines_cancels(&self) -> bool {
        !self.aster_amend()
            && venue_capabilities_for_instrument(&self.params.instrument).repeats_pending_cancel
    }

    pub(super) fn reprice_side(
        &self,
        ctx: &ActorContext,
        side: Side,
        desired_price: f64,
        desired_quantity: f64,
        intents: &mut Vec<OrderIntent>,
    ) {
        // A new order cannot go out, and the old one is at a price the
        // strategy has moved away from, so it goes.
        if ctx.submits_muted_on(side) {
            self.cancel_side(ctx, side, intents);
            return;
        }
        match self.effective_price_change_mode() {
            QuoterPriceChangeMode::CancelThenSubmit => {
                intents.push(OrderIntent::Cancel {
                    actor_id: self.params.id.clone(),
                    instrument: self.params.instrument.clone(),
                    side,
                });
            }
            QuoterPriceChangeMode::CancelAndSubmit => {
                if self.pipelines_cancels() {
                    self.cancel_orders(
                        ctx,
                        side_orders(ctx, side)
                            .filter(|order| order.status != ActorOrderStatus::PendingCancel),
                        intents,
                    );
                } else {
                    intents.push(OrderIntent::Cancel {
                        actor_id: self.params.id.clone(),
                        instrument: self.params.instrument.clone(),
                        side,
                    });
                }
                self.submit_limit_side(ctx, side, desired_price, desired_quantity, intents);
            }
            QuoterPriceChangeMode::SubmitThenCancel => {
                if self.post_only && post_only_price_crosses_book(ctx, side, desired_price) {
                    intents.push(OrderIntent::Cancel {
                        actor_id: self.params.id.clone(),
                        instrument: self.params.instrument.clone(),
                        side,
                    });
                } else {
                    self.submit_limit_side(ctx, side, desired_price, desired_quantity, intents);
                }
            }
            QuoterPriceChangeMode::Amend => {
                // Include the confirmed parent: a reversal while its amend
                // is in flight would still name the venue's current price.
                let same_tick = self.aster_amend()
                    && side_orders(ctx, side)
                        .any(|order| (order.price - desired_price).abs() < ctx.tick_size * 0.5);
                // A size cut at the current tick still takes the cancel path.
                if (self.post_only && post_only_price_crosses_book(ctx, side, desired_price))
                    || (same_tick && side_orders(ctx, side).any(|o| o.quantity > desired_quantity))
                {
                    intents.push(OrderIntent::Cancel {
                        actor_id: self.params.id.clone(),
                        instrument: self.params.instrument.clone(),
                        side,
                    });
                } else if !same_tick {
                    intents.push(OrderIntent::AmendLimit {
                        actor_id: self.params.id.clone(),
                        instrument: self.params.instrument.clone(),
                        side,
                        price: desired_price,
                        quantity: desired_quantity,
                    });
                }
            }
        }
    }
}
