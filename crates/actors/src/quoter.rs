mod guard;
mod levels;
mod quote_breakdown;
mod reprice;

use monte_core::strategy_telemetry::{
    QuoteBreakdown, QuoterControlsSnapshot, QuoterGlobalSkew, QuoterNotionalSkew,
    QuoterNotionalTuning, QuoterSettings, QuoterTuning,
};
use monte_core::{ActorId, Side};

use self::levels::side_orders;
use crate::helpers::{
    SkewedEdges, edge_bps, grid_index_to_price, notional_skewed_edges, order_quantity,
    round_down_to_tick, round_up_to_tick, side_allowed, skewed_edge_components, snap_to_grid_index,
    tradable,
};
use crate::{
    Actor, ActorContext, ActorOrderEvent, ActorOrderEventKind, ActorOrderStatus, ActorParams,
    IterationLimits, OrderIntent, RestingOrder, Widen, order_event_intents, preferred_resting_order,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuoterPriceChangeMode {
    CancelThenSubmit,
    #[default]
    CancelAndSubmit,
    SubmitThenCancel,
    Amend,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Quoter {
    params: ActorParams,
    prop_maintain: f64,
    prop_improve: f64,
    price_change_mode: QuoterPriceChangeMode,
    post_only: bool,
    num_levels: usize,
    level_spacing: Option<f64>,
    controls: Option<QuoteLimits>,
    notional_tuning: Option<QuoterNotionalTuning>,
    holds: guard::Holds,
    inward: guard::Pending,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct QuoteLimits {
    fair_mid_offset_bps: f64,
    order_notional_limit: f64,
    max_position_notional: f64,
}

impl Quoter {
    pub fn new(params: ActorParams, prop_maintain: f64) -> Self {
        Self::with_price_change_mode_and_post_only(
            params,
            prop_maintain,
            QuoterPriceChangeMode::CancelAndSubmit,
            false,
        )
    }

    pub fn with_price_change_mode(
        params: ActorParams,
        prop_maintain: f64,
        price_change_mode: QuoterPriceChangeMode,
    ) -> Self {
        Self::with_price_change_mode_and_post_only(params, prop_maintain, price_change_mode, false)
    }

    pub fn with_price_change_mode_and_post_only(
        params: ActorParams,
        prop_maintain: f64,
        price_change_mode: QuoterPriceChangeMode,
        post_only: bool,
    ) -> Self {
        Self::with_price_change_mode_prop_improve_and_post_only(
            params,
            prop_maintain,
            0.0,
            price_change_mode,
            post_only,
        )
    }

    pub fn with_price_change_mode_prop_improve_and_post_only(
        params: ActorParams,
        prop_maintain: f64,
        prop_improve: f64,
        price_change_mode: QuoterPriceChangeMode,
        post_only: bool,
    ) -> Self {
        Self {
            params,
            prop_maintain,
            prop_improve,
            price_change_mode,
            post_only,
            num_levels: 1,
            level_spacing: None,
            controls: None,
            notional_tuning: None,
            holds: Default::default(),
            inward: Default::default(),
        }
    }

    /// Quote `num_levels` orders per side, on prices that are multiples of
    /// `level_spacing` (the tick size when `None`). More than one level needs
    /// a `level_spacing` and a price change mode other than `Amend`; the
    /// strategy build checks both.
    pub fn with_levels(mut self, num_levels: usize, level_spacing: Option<f64>) -> Self {
        self.num_levels = num_levels.max(1);
        self.level_spacing = level_spacing;
        self
    }

    fn side_allowed(&self, ctx: &ActorContext, side: Side) -> bool {
        if ctx.mode == crate::StrategyMode::Normal
            && let Some(room) = self.global_notional_room(ctx, side)
        {
            return room > 0.0;
        }
        side_allowed(
            side,
            &self.params,
            ctx.mode,
            ctx.instrument_position,
            ctx.global_position,
            0.0,
        )
    }

    fn global_notional_room(&self, ctx: &ActorContext, side: Side) -> Option<f64> {
        if ctx.mode != crate::StrategyMode::Normal {
            return None;
        }
        let global = self.notional_tuning.as_ref()?.global.as_ref()?;
        let mark = ctx.fair_value_number()?;
        let position = ctx.global_position.unwrap_or(0.0);
        let position_on_side = if side == Side::Buy { position } else { -position };
        Some(global.max_position_notional / mark - position_on_side)
    }

    fn price_grid(&self, ctx: &ActorContext) -> f64 {
        self.level_spacing.unwrap_or(ctx.tick_size)
    }
}

impl Actor for Quoter {
    fn quote_due(&self, now: monte_core::Timestamp) -> bool {
        self.inward.due(now)
    }

    fn record_amend(&self, ctx: &ActorContext, side: Side, price: f64,
                    child: &monte_core::InternalOrderId, timestamp: monte_core::Timestamp) {
        self.track_hold(ctx, side, price, child, timestamp);
    }

    fn id(&self) -> &ActorId {
        &self.params.id
    }

    fn quote_breakdown(&self, ctx: &ActorContext, side: Side, price: f64) -> Option<QuoteBreakdown> {
        self.explain_quote(ctx, side, price)
    }

    fn quoter_controls(&self) -> Option<QuoterControlsSnapshot> {
        (self.num_levels == 1).then(|| QuoterControlsSnapshot {
            half_spread_bps: self.params.baseline_edge_bps,
            fair_mid_offset_bps: self
                .controls
                .map_or(0.0, |limits| limits.fair_mid_offset_bps),
            order_notional_limit: self.controls.map(|limits| limits.order_notional_limit),
            max_position_notional: self.controls.map(|limits| limits.max_position_notional),
            supports_notional_settings: true,
            notional_tuning: self.notional_tuning,
            tuning: self
                .params
                .limits
                .widen
                .filter(|_| self.notional_tuning.is_none())
                .map(|widen| QuoterTuning {
                    quantity: self.params.quantity,
                    prop_maintain: self.prop_maintain,
                    prop_improve: self.prop_improve,
                    prop_skew_entry: self.params.prop_skew_entry,
                    prop_skew_exit: self.params.prop_skew_exit,
                    iterations_widen: widen.iterations_widen,
                    iterations_max: (self.controls.is_none()
                        && self.params.limits.iterations_max.is_finite())
                    .then_some(self.params.limits.iterations_max),
                    prop_skew_entry_widen: widen.prop_skew_entry_widen,
                    global: self.params.global_skew.and_then(|global| {
                        global.limits.widen.map(|widen| QuoterGlobalSkew {
                            prop_skew_global_entry: global.prop_skew_global_entry,
                            prop_skew_global_exit: global.prop_skew_global_exit,
                            global_iterations_widen: widen.iterations_widen,
                            global_iterations_max: global.limits.iterations_max,
                            prop_skew_global_entry_widen: widen.prop_skew_entry_widen,
                        })
                    }),
                }),
        })
    }

    fn set_quoter_controls(
        &mut self,
        half_spread_bps: f64,
        fair_mid_offset_bps: f64,
        order_notional_limit: f64,
        max_position_notional: f64,
    ) -> bool {
        if self.num_levels != 1 {
            return false;
        }
        self.params.baseline_edge_bps = half_spread_bps;
        // The applied position cap replaces the local iteration-based entry limit.
        // QuoteLimits checks actual remaining room in base units before submission.
        self.params.limits.iterations_max = f64::INFINITY;
        self.params.limits.iterations_max_with_inflights = f64::INFINITY;
        self.controls = Some(QuoteLimits {
            fair_mid_offset_bps,
            order_notional_limit,
            max_position_notional,
        });
        true
    }

    fn set_quoter_tuning(&mut self, tuning: QuoterTuning) -> Result<(), String> {
        if self.num_levels != 1
            || self.params.limits.widen.is_none()
            || self.notional_tuning.is_some()
        {
            return Err("quote tuning requires a single-level Quoter with position skew".into());
        }
        if !tuning.quantity.is_finite() || tuning.quantity <= 0.0 {
            return Err("quantity must be finite and positive".into());
        }
        for (name, value) in [
            ("prop_maintain", tuning.prop_maintain),
            ("prop_improve", tuning.prop_improve),
            ("prop_skew_entry", tuning.prop_skew_entry),
            ("prop_skew_exit", tuning.prop_skew_exit),
            ("prop_skew_entry_widen", tuning.prop_skew_entry_widen),
        ] {
            validate_quote_proportion(name, value)?;
        }
        let max_iterations = tuning
            .iterations_max
            .unwrap_or(self.params.limits.iterations_max);
        if tuning.iterations_max.is_some()
            && (self.controls.is_some() || !max_iterations.is_finite() || max_iterations <= 0.0)
        {
            return Err(
                "iterations_max must be finite and positive and requires iteration-based limits"
                    .into(),
            );
        }
        if !tuning.iterations_widen.is_finite()
            || tuning.iterations_widen <= 0.0
            || tuning.iterations_widen > max_iterations
        {
            return Err(
                "iterations_widen must be finite, positive, and within the iteration limit".into(),
            );
        }
        if let Some(global) = tuning.global {
            let Some(params) = self
                .params
                .global_skew
                .as_mut()
                .filter(|params| params.limits.widen.is_some())
            else {
                return Err("global skew requires a configured global position projector".into());
            };
            for (name, value) in [
                ("prop_skew_global_entry", global.prop_skew_global_entry),
                ("prop_skew_global_exit", global.prop_skew_global_exit),
                (
                    "prop_skew_global_entry_widen",
                    global.prop_skew_global_entry_widen,
                ),
            ] {
                validate_quote_proportion(name, value)?;
            }
            if !global.global_iterations_widen.is_finite()
                || global.global_iterations_widen <= 0.0
                || !global.global_iterations_max.is_finite()
                || global.global_iterations_widen > global.global_iterations_max
            {
                return Err(
                    "global iterations must be finite, positive, and ordered widen <= max".into(),
                );
            }
            params.limits = IterationLimits::quoter(
                global.global_iterations_widen,
                global.global_iterations_max,
                global.prop_skew_global_entry_widen,
            );
            params.prop_skew_global_entry = global.prop_skew_global_entry;
            params.prop_skew_global_exit = global.prop_skew_global_exit;
        }
        self.params.quantity = tuning.quantity;
        self.params.prop_skew_entry = tuning.prop_skew_entry;
        self.params.prop_skew_exit = tuning.prop_skew_exit;
        if let Some(limit) = tuning.iterations_max {
            self.params.limits.iterations_max = limit;
            self.params.limits.iterations_max_with_inflights = limit;
        }
        self.params.limits.widen = Some(Widen {
            iterations_widen: tuning.iterations_widen,
            prop_skew_entry_widen: tuning.prop_skew_entry_widen,
        });
        self.prop_maintain = tuning.prop_maintain;
        self.prop_improve = tuning.prop_improve;
        Ok(())
    }

    fn set_quoter_settings(&mut self, settings: QuoterSettings) -> Result<(), String> {
        let tuning = settings.tuning;
        if tuning.is_some() != self.params.limits.widen.is_some() {
            return Err("quote settings must include configured position skew".into());
        }
        if let Some(tuning) = tuning {
            validate_quote_proportion("reprice_outward_bps", tuning.reprice_outward_bps)?;
            validate_quote_proportion("reprice_inward_bps", tuning.reprice_inward_bps)?;
            self.validate_guard(tuning.aster_guard)?;
            validate_notional_skew(tuning.local)?;
            if tuning.global.is_some() != self.params.global_skew.is_some() {
                return Err("quote settings must include configured global position skew".into());
            }
            if let Some(global) = tuning.global {
                validate_notional_skew(global.skew)?;
                if !global.max_position_notional.is_finite()
                    || global.max_position_notional < global.skew.full_skew_notional
                {
                    return Err(
                        "global position cap must be finite and at least the full skew threshold"
                            .into(),
                    );
                }
            }
        }
        if !self.set_quoter_controls(
            settings.half_spread_bps,
            settings.fair_mid_offset_bps,
            settings.order_notional_limit,
            settings.max_position_notional,
        ) {
            return Err("actor did not accept quote settings".into());
        }
        if self.notional_tuning.and_then(|t| t.aster_guard) != tuning.and_then(|t| t.aster_guard) {
            self.holds.get_mut().clear();
        }
        self.inward.clear();
        self.notional_tuning = tuning;
        Ok(())
    }

    fn on_signal_update(&self, ctx: &ActorContext) -> Vec<OrderIntent> {
        if ctx.mode != crate::StrategyMode::Normal {
            self.inward.clear();
        }
        if ctx.mode.allows_only_cancels() {
            return self.cancel_all();
        }

        let Some(edges) = self.quote_edges(ctx) else {
            self.inward.clear();
            return self.cancel_all();
        };

        let mut intents = Vec::new();
        let edges = edges.edges;
        self.quote_side(ctx, Side::Buy, edges.buy_edge_bps, &mut intents);
        self.quote_side(ctx, Side::Sell, edges.sell_edge_bps, &mut intents);
        self.inward.finish_evaluation();
        intents
    }

    fn on_signal_valid_update(&self, ctx: &ActorContext) -> Vec<OrderIntent> {
        if ctx.fair_value.is_valid {
            Vec::new()
        } else {
            self.inward.clear();
            self.cancel_all()
        }
    }

    /// In `SubmitThenCancel`, an acknowledged order cancels the others on
    /// its side. Of several acknowledged together on one side, only the
    /// newest does: each would otherwise cancel the rest, newest included.
    fn on_order_events(&self, ctx: &ActorContext, events: &[&ActorOrderEvent]) -> Vec<OrderIntent> {
        let superseded_ack = |index: usize, event: &ActorOrderEvent| {
            self.num_levels == 1
                && self.effective_price_change_mode() == QuoterPriceChangeMode::SubmitThenCancel
                && event.event == ActorOrderEventKind::Accepted
                && events[index + 1..].iter().any(|later| {
                    later.event == ActorOrderEventKind::Accepted && later.side == event.side
                })
        };
        order_event_intents(
            self,
            ctx,
            events
                .iter()
                .enumerate()
                .filter(|(index, event)| !superseded_ack(*index, event))
                .map(|(_, event)| *event),
        )
    }

    fn on_order_event(&self, ctx: &ActorContext, event: &ActorOrderEvent) -> Vec<OrderIntent> {
        if self.num_levels > 1 {
            return self.on_levels_order_event(ctx, event);
        }
        match event.event {
            // A side no longer allowed, such as at max position, goes through
            // `on_signal_update`, which cancels the acknowledged order too.
            ActorOrderEventKind::Accepted
                if self.effective_price_change_mode()
                    == QuoterPriceChangeMode::SubmitThenCancel
                    && self.side_allowed(ctx, event.side) =>
            {
                let intents = self.cancel_other_orders_after_ack(ctx, event);
                if intents.is_empty() {
                    self.on_signal_update(ctx)
                } else {
                    intents
                }
            }
            ActorOrderEventKind::Accepted => self.on_signal_update(ctx),
            ActorOrderEventKind::CancelAccepted | ActorOrderEventKind::Expired
                if self.pipelines_cancels() =>
            {
                self.on_signal_update(ctx)
            }
            ActorOrderEventKind::CancelAccepted
                if self.aster_amend() || matches!(
                    self.effective_price_change_mode(),
                    QuoterPriceChangeMode::CancelThenSubmit
                        | QuoterPriceChangeMode::SubmitThenCancel
                ) =>
            {
                self.on_signal_update(ctx)
            }
            _ => Vec::new(),
        }
    }
}

impl Quoter {
    fn quote_edges(&self, ctx: &ActorContext) -> Option<SkewedEdges> {
        let mark = ctx.fair_value_number()?;
        if let Some(tuning) = &self.notional_tuning {
            (mark.is_finite() && mark > 0.0).then(|| {
                notional_skewed_edges(
                    self.params.baseline_edge_bps,
                    tuning,
                    mark,
                    ctx.instrument_position,
                    ctx.global_position,
                )
            })
        } else {
            Some(skewed_edge_components(
                &self.params,
                ctx.instrument_position,
                ctx.global_position,
            ))
        }
    }

    fn shifted_fair_value(&self, fair_value: f64) -> f64 {
        self.controls.map_or(fair_value, |limits| {
            fair_value * (1.0 + limits.fair_mid_offset_bps / 10_000.0)
        })
    }

    fn raw_quote_price(side: Side, fair_value: f64, edge_bps: f64) -> f64 {
        match side {
            Side::Buy => fair_value * (1.0 - edge_bps / 10_000.0),
            Side::Sell => fair_value * (1.0 + edge_bps / 10_000.0),
        }
    }

    fn rounded_quote_price(side: Side, raw_price: f64, grid: f64) -> f64 {
        match side {
            Side::Buy => round_down_to_tick(raw_price, grid),
            Side::Sell => round_up_to_tick(raw_price, grid),
        }
    }

    fn exit_price_bound(
        &self,
        ctx: &ActorContext,
        side: Side,
        grid: f64,
        price: f64,
    ) -> Option<f64> {
        if self.post_only && self.notional_tuning.is_some() && price.is_finite() {
            post_only_exit_price_bound(ctx, side, grid)
                .filter(|&bound| improves_quote(side, bound, price))
        } else {
            None
        }
    }

    /// Quotes one side around its fair value: the side's own valuation
    /// where the Quoter has one, else the Actor's. A side whose valuation is
    /// invalid, or that may not trade, is canceled.
    fn quote_side(
        &self,
        ctx: &ActorContext,
        side: Side,
        submit_edge_bps: f64,
        intents: &mut Vec<OrderIntent>,
    ) {
        // Only a continuously eligible target may inherit the prior timer.
        self.inward.start_evaluation(side);
        let fair_value = match ctx.side_fair_value_number(side) {
            Some(fair_value) if self.side_allowed(ctx, side) => fair_value,
            _ => {
                self.cancel_side(ctx, side, intents);
                return;
            }
        };
        let fair_value = self.shifted_fair_value(fair_value);
        let raw_price = Self::raw_quote_price(side, fair_value, submit_edge_bps);
        if self.num_levels > 1 {
            self.sync_levels(ctx, side, raw_price, submit_edge_bps, intents);
            return;
        }
        let grid = self.price_grid(ctx);
        let price = Self::rounded_quote_price(side, raw_price, grid);
        let (price, submit_edge_bps) =
            if let Some(bound) = self.exit_price_bound(ctx, side, grid, price) {
                // Use the clipped edge for repricing so a quote at the bound can rest.
                (bound, edge_bps(side, bound, fair_value))
            } else {
                (price, submit_edge_bps)
            };
        if !price.is_finite() || !(price > 0.0) {
            self.cancel_side(ctx, side, intents);
            return;
        }
        let base_price = price;
        let price = self.guarded_price(ctx, side, base_price);
        let quote_quantity = self.controls.map_or(self.params.quantity, |limits| {
            // Moving a bid out must not increase size and consume the
            // pipeline's non-increasing quantity allowance.
            limits.order_notional_limit / price.max(base_price)
        });
        let quantity = order_quantity(
            side,
            quote_quantity,
            ctx.mode,
            ctx.instrument_position,
            &ctx.order_rules,
        );
        let quantity = self.controls.map_or(quantity, |limits| {
            limits.order_quantity(
                ctx,
                side,
                price,
                quantity,
                self.global_notional_room(ctx, side),
                self.pipelines_cancels(),
                self.aster_amend(),
            )
        });
        let quantity = tradable(quantity, price, &ctx.order_rules);
        self.sync_limit_side(
            ctx,
            side,
            price,
            quantity,
            submit_edge_bps,
            fair_value,
            intents,
        );
    }

    fn cancel_all(&self) -> Vec<OrderIntent> {
        vec![OrderIntent::CancelAllForActor {
            actor_id: self.params.id.clone(),
            instrument: self.params.instrument.clone(),
        }]
    }

    fn sync_limit_side(
        &self,
        ctx: &ActorContext,
        side: Side,
        desired_price: f64,
        desired_quantity: f64,
        submit_edge_bps: f64,
        fair_value: f64,
        intents: &mut Vec<OrderIntent>,
    ) {
        if desired_quantity <= 0.0 {
            self.cancel_side(ctx, side, intents);
            return;
        }

        if self.pipelines_cancels() {
            self.cancel_orders(
                ctx,
                side_orders(ctx, side)
                    .filter(|order| order.status == ActorOrderStatus::PendingCancel),
                intents,
            );
        }

        if self.effective_price_change_mode() == QuoterPriceChangeMode::SubmitThenCancel {
            if let Some(desired_order) =
                desired_resting_order(ctx, side, desired_price, desired_quantity)
            {
                if replacement_is_live(desired_order.status) {
                    self.cancel_stale_orders(ctx, side, desired_price, desired_quantity, intents);
                }
                return;
            }
            if has_pending_submit(ctx, side) {
                return;
            }
        }

        let resting = preferred_resting_order(&ctx.resting_orders, side);
        let Some(resting) = resting else {
            self.submit_limit_side(ctx, side, desired_price, desired_quantity, intents);
            return;
        };
        if self.pipelines_cancels() && resting.status == ActorOrderStatus::PendingCancel {
            self.submit_limit_side(ctx, side, desired_price, desired_quantity, intents);
            return;
        }
        if resting.status == ActorOrderStatus::PendingSubmit && !ctx.can_cancel_pending_submit {
            return;
        }

        if self.aster_amend() && resting.status != ActorOrderStatus::Resting {
            // Only a replacement with a live parent may be pipelined. Once
            // both slots are busy, the next ack recomputes from the latest FV.
            let can_pipeline = resting.status == ActorOrderStatus::PendingSubmit
                && side_orders(ctx, side).count() == 2
                && side_orders(ctx, side).any(|parent| {
                    parent.status == ActorOrderStatus::PendingCancel
                        && resting.parent_internal_order_id.as_ref() == Some(&parent.internal_order_id)
                        && monte_core::venue_capabilities::aster_outward_chain(
                            side, (parent.price, parent.quantity), (resting.price, resting.quantity),
                            (desired_price, desired_quantity),
                        )
                });
            if !can_pipeline {
                // Never queue a stale target. Recompute when the child is
                // acknowledged. A pending order through FV cannot wait.
                if resting.status == ActorOrderStatus::PendingSubmit
                    && resting.parent_internal_order_id.is_some()
                    && edge_bps(side, resting.price, fair_value) <= 0.0
                {
                    self.cancel_side(ctx, side, intents);
                }
                return;
            }
        }
        let resting_edge_bps = edge_bps(side, resting.price, fair_value);
        let (cancel_outward_edge_bps, cancel_inward_edge_bps) =
            self.maintain_band_bps(submit_edge_bps);
        if resting_edge_bps < cancel_outward_edge_bps
            || (resting_edge_bps > cancel_inward_edge_bps
                && improves_quote(side, resting.price, desired_price))
            || resting.quantity > desired_quantity
        {
            if improves_quote(side, resting.price, desired_price)
                && !ctx.submits_muted_on(side)
                && (self.wait_for_inward(ctx, resting, desired_price,
                        resting_edge_bps > cancel_inward_edge_bps)
                    || self.hold_inward(ctx, resting))
            {
                // QuoteLimits already returned zero for an unsafe live order.
                // A smaller target at the new price alone needs no cancellation.
                return;
            }
            self.reprice_side(ctx, side, desired_price, desired_quantity, intents);
        }
    }

    /// `(cancel_outward_edge_bps, cancel_inward_edge_bps)` around
    /// `submit_edge_bps`. For positive edges, the band scales with
    /// `submit_edge_bps`; for zero, near-zero float residue, or negative edges
    /// (aggressive exit skew), the band width scales with `baseline_edge_bps`
    /// so it never inverts or collapses to zero.
    pub(super) fn maintain_band_bps(&self, submit_edge_bps: f64) -> (f64, f64) {
        if let Some(tuning) = &self.notional_tuning {
            return (
                submit_edge_bps - tuning.reprice_outward_bps,
                submit_edge_bps + tuning.reprice_inward_bps,
            );
        }
        const ZERO_EDGE_EPSILON: f64 = 1e-9;
        if submit_edge_bps > ZERO_EDGE_EPSILON {
            (
                submit_edge_bps * (1.0 - self.prop_maintain),
                submit_edge_bps * (1.0 + self.prop_improve),
            )
        } else {
            let scale = self.params.baseline_edge_bps.abs();
            (
                submit_edge_bps - scale * self.prop_maintain,
                submit_edge_bps + scale * self.prop_improve,
            )
        }
    }

    /// Cancels every cancelable order on `side`. A side can hold more than
    /// one order even with a single level, such as a replacement and the
    /// order it replaces.
    fn cancel_side(&self, ctx: &ActorContext, side: Side, intents: &mut Vec<OrderIntent>) {
        self.cancel_orders(ctx, side_orders(ctx, side), intents);
    }

    fn cancel_orders<'a>(
        &self,
        ctx: &ActorContext,
        orders: impl Iterator<Item = &'a RestingOrder>,
        intents: &mut Vec<OrderIntent>,
    ) {
        for order in orders {
            if cancelable_resting_status(order.status, ctx.can_cancel_pending_submit)
                || (self.pipelines_cancels() && order.status == ActorOrderStatus::PendingCancel)
            {
                intents.push(OrderIntent::CancelOrder {
                    actor_id: self.params.id.clone(),
                    instrument: self.params.instrument.clone(),
                    internal_order_id: order.internal_order_id.clone(),
                });
            }
        }
    }

    fn cancel_stale_orders(
        &self,
        ctx: &ActorContext,
        side: Side,
        desired_price: f64,
        desired_quantity: f64,
        intents: &mut Vec<OrderIntent>,
    ) {
        for order in ctx.resting_orders.iter().filter(|order| {
            order.side == side
                && !same_quote(order, desired_price, desired_quantity)
                && cancelable_resting_status(order.status, ctx.can_cancel_pending_submit)
        }) {
            intents.push(OrderIntent::CancelOrder {
                actor_id: self.params.id.clone(),
                instrument: self.params.instrument.clone(),
                internal_order_id: order.internal_order_id.clone(),
            });
        }
    }

    fn cancel_other_orders_after_ack(
        &self,
        ctx: &ActorContext,
        event: &ActorOrderEvent,
    ) -> Vec<OrderIntent> {
        ctx.resting_orders
            .iter()
            .filter(|order| {
                order.side == event.side
                    && order.internal_order_id != event.internal_order_id
                    && cancelable_resting_status(order.status, ctx.can_cancel_pending_submit)
            })
            .map(|order| OrderIntent::CancelOrder {
                actor_id: self.params.id.clone(),
                instrument: self.params.instrument.clone(),
                internal_order_id: order.internal_order_id.clone(),
            })
            .collect()
    }

    fn submit_limit_side(
        &self,
        ctx: &ActorContext,
        side: Side,
        price: f64,
        mut quantity: f64,
        intents: &mut Vec<OrderIntent>,
    ) {
        if self.post_only && post_only_price_crosses_book(ctx, side, price) {
            return;
        }
        if self.pipelines_cancels() {
            if ctx.submits_muted_on(side) {
                return;
            }
            quantity = tradable(
                self.available_quantity(ctx, side, quantity, intents),
                price,
                &ctx.order_rules,
            );
            if quantity <= 0.0 {
                return;
            }
        }
        intents.push(OrderIntent::SubmitLimit {
            actor_id: self.params.id.clone(),
            instrument: self.params.instrument.clone(),
            side,
            price,
            quantity,
            post_only: self.post_only,
        });
    }

    fn available_quantity(
        &self,
        ctx: &ActorContext,
        side: Side,
        quantity: f64,
        intents: &[OrderIntent],
    ) -> f64 {
        let sign = if side == Side::Buy { 1.0 } else { -1.0 };
        let position = ctx.instrument_position * sign;
        let mut cap = self.params.quantity * self.params.limits.iterations_max;
        if let Some(limits) = self.controls {
            let Some(mark) = ctx
                .fair_value_number()
                .filter(|mark| mark.is_finite() && *mark > 0.0)
            else {
                return 0.0;
            };
            cap = cap.min(limits.max_position_notional / mark);
        }
        let mut room = cap - position;
        if let Some(global_room) = self.global_notional_room(ctx, side) {
            room = room.min(global_room);
        } else if self.notional_tuning.is_none()
            && let Some(global) = &self.params.global_skew
        {
            room = room.min(
                self.params.quantity * global.limits.iterations_max
                    - ctx.global_position.unwrap_or(0.0) * sign,
            );
        }
        if ctx.mode == crate::StrategyMode::ReducePosition {
            room = room.min(ctx.order_rules.on_grid(-position));
        }
        let working: f64 = side_orders(ctx, side)
            .filter(|order| {
                active_replacement_status(order.status)
                    || order.status == ActorOrderStatus::PendingCancel
            })
            .map(|order| order.quantity)
            .sum();
        let queued: f64 = intents
            .iter()
            .filter_map(|intent| match intent {
                OrderIntent::SubmitLimit {
                    side: order_side,
                    quantity,
                    ..
                } if *order_side == side => Some(*quantity),
                _ => None,
            })
            .sum();
        round_quantity_down(ctx, quantity.min((room - working - queued).max(0.0)))
    }
}

fn post_only_exit_price_bound(ctx: &ActorContext, side: Side, grid: f64) -> Option<f64> {
    if !grid.is_finite() || grid <= 0.0 {
        return None;
    }
    let ticks = match side {
        Side::Buy if ctx.instrument_position < 0.0 => {
            snap_to_grid_index(ctx.book.best_ask()?.price, grid, f64::ceil) - 1.0
        }
        Side::Sell if ctx.instrument_position > 0.0 => {
            snap_to_grid_index(ctx.book.best_bid()?.price, grid, f64::floor) + 1.0
        }
        _ => return None,
    };
    Some(grid_index_to_price(ticks, grid))
}

fn post_only_price_crosses_book(ctx: &ActorContext, side: Side, price: f64) -> bool {
    match side {
        Side::Buy => ctx
            .book
            .best_ask()
            .map(|level| price >= level.price)
            .unwrap_or(false),
        Side::Sell => ctx
            .book
            .best_bid()
            .map(|level| price <= level.price)
            .unwrap_or(false),
    }
}

impl QuoteLimits {
    fn order_quantity(
        self,
        ctx: &ActorContext,
        side: Side,
        price: f64,
        quantity: f64,
        global_room: Option<f64>,
        overlap: bool,
        pipelined_amend: bool,
    ) -> f64 {
        let position_on_side = match side {
            Side::Buy => ctx.instrument_position,
            Side::Sell => -ctx.instrument_position,
        };
        let Some(mark) = ctx
            .fair_value_number()
            .filter(|mark| mark.is_finite() && *mark > 0.0)
        else {
            return 0.0;
        };
        let room = (self.max_position_notional / mark - position_on_side)
            .min(global_room.unwrap_or(f64::INFINITY))
            .max(0.0);
        let mut working = 0.0;
        for order in side_orders(ctx, side).filter(|order| {
            matches!(
                order.status,
                ActorOrderStatus::PendingSubmit
                    | ActorOrderStatus::Resting
                    | ActorOrderStatus::PendingCancel
            )
        }) {
            // Both sizes must fit, but only one can rest during an amend.
            if order.status == ActorOrderStatus::PendingCancel
                && side_orders(ctx, side).any(|child| {
                    (child.status == ActorOrderStatus::PendingSubmit
                        || (pipelined_amend && child.status == ActorOrderStatus::PendingCancel))
                        && child.parent_internal_order_id.as_ref() == Some(&order.internal_order_id)
                })
            {
                if order.quantity > room || order.quantity * order.price > self.order_notional_limit {
                    return 0.0;
                }
                continue;
            }
            if (!overlap && working > 0.0)
                || working + order.quantity > room
                || order.quantity * order.price > self.order_notional_limit
            {
                return 0.0;
            }
            working += order.quantity;
        }
        if !room.is_finite() {
            return 0.0;
        }
        let quantity = quantity.min(room).min(self.order_notional_limit / price);
        let rounded = ctx.order_rules.on_grid(quantity);
        if rounded <= quantity && rounded * price <= self.order_notional_limit {
            return rounded;
        }
        // on_grid can snap up within a floating-point tolerance. Step down
        // when that would exceed a limit.
        ctx.order_rules.size_units.map_or(0.0, |units| {
            (((rounded * units).round() - 1.0) / units).max(0.0)
        })
    }
}

fn round_quantity_down(ctx: &ActorContext, quantity: f64) -> f64 {
    let rounded = ctx.order_rules.on_grid(quantity);
    if rounded <= quantity {
        rounded
    } else {
        ctx.order_rules.size_units.map_or(0.0, |units| {
            (((rounded * units).round() - 1.0) / units).max(0.0)
        })
    }
}

fn validate_quote_proportion(name: &str, value: f64) -> Result<(), String> {
    if !value.is_finite() || value < 0.0 {
        return Err(format!("{name} must be finite and nonnegative"));
    }
    Ok(())
}

fn validate_notional_skew(skew: QuoterNotionalSkew) -> Result<(), String> {
    if !skew.full_skew_notional.is_finite() || skew.full_skew_notional <= 0.0 {
        return Err("full skew notional must be finite and positive".into());
    }
    validate_quote_proportion("entry_skew_bps", skew.entry_skew_bps)?;
    validate_quote_proportion("exit_skew_bps", skew.exit_skew_bps)?;
    validate_quote_proportion("extra_entry_widen_bps", skew.extra_entry_widen_bps)
}

fn desired_resting_order<'c>(
    ctx: &'c ActorContext<'_>,
    side: Side,
    desired_price: f64,
    desired_quantity: f64,
) -> Option<&'c RestingOrder> {
    ctx.resting_orders.iter().find(|order| {
        order.side == side
            && same_quote(order, desired_price, desired_quantity)
            && active_replacement_status(order.status)
    })
}

fn same_quote(order: &RestingOrder, desired_price: f64, desired_quantity: f64) -> bool {
    nearly_equal(order.price, desired_price) && nearly_equal(order.quantity, desired_quantity)
}

fn nearly_equal(left: f64, right: f64) -> bool {
    (left - right).abs() <= 1e-9
}

fn has_pending_submit(ctx: &ActorContext, side: Side) -> bool {
    ctx.resting_orders
        .iter()
        .any(|order| order.side == side && order.status == ActorOrderStatus::PendingSubmit)
}

fn active_replacement_status(status: ActorOrderStatus) -> bool {
    matches!(
        status,
        ActorOrderStatus::PendingSubmit | ActorOrderStatus::Resting
    )
}

fn replacement_is_live(status: ActorOrderStatus) -> bool {
    status == ActorOrderStatus::Resting
}

fn cancelable_resting_status(status: ActorOrderStatus, can_cancel_pending_submit: bool) -> bool {
    match status {
        ActorOrderStatus::PendingSubmit => can_cancel_pending_submit,
        ActorOrderStatus::Resting => true,
        ActorOrderStatus::PendingCancel
        | ActorOrderStatus::Filled
        | ActorOrderStatus::Canceled
        | ActorOrderStatus::Rejected
        | ActorOrderStatus::Expired => false,
    }
}

fn improves_quote(side: Side, resting_price: f64, desired_price: f64) -> bool {
    match side {
        Side::Buy => desired_price > resting_price,
        Side::Sell => desired_price < resting_price,
    }
}
