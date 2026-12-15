use super::{Quoter, grid_index_to_price, preferred_resting_order};
use crate::{ActorContext, ActorOrderStatus, RestingOrder, StrategyMode};
use monte_core::{InternalOrderId, Side, Timestamp, strategy_telemetry::AsterGuard};
use std::cell::RefCell;

pub(super) type Holds = RefCell<Vec<(InternalOrderId, Timestamp)>>;

impl Quoter {
    pub(super) fn validate_guard(&self, guard: Option<AsterGuard>) -> Result<(), String> {
        if let Some(g) = guard {
            if !self.aster_amend() || self.num_levels != 1 || self.level_spacing.is_some() {
                return Err(
                    "aster_guard requires single-level ASTER amend on the venue tick".into(),
                );
            }
            if !(1..=2).contains(&g.min_inward_ticks)
                || g.inward_stable_ms > 1000
                || g.single_tick_wait_ms > 2000
                || (g.single_tick_wait_ms != 0
                    && (g.min_inward_ticks != 2 || g.single_tick_wait_ms < g.inward_stable_ms))
            {
                return Err("min_inward_ticks must be 1 or 2, stability 0–1000 ms, one-tick fallback 0 or stability–2000 ms with minimum 2".into());
            }
            if !(g.adverse_imbalance > 0. && g.adverse_imbalance < 1.)
                || g.extra_ticks > 1
                || g.inward_hold_ms > 200
            {
                return Err(
                    "aster_guard requires imbalance in (0,1), at most one tick and at most 200 ms"
                        .into(),
                );
            }
        }
        Ok(())
    }

    fn adverse_outward(&self, ctx: &ActorContext, side: Side, price: f64, g: AsterGuard) -> bool {
        if ctx.mode != StrategyMode::Normal {
            return false;
        }
        let Some(old) = preferred_resting_order(&ctx.resting_orders, side) else {
            return false;
        };
        let delta = match side {
            Side::Buy => old.price - price,
            Side::Sell => price - old.price,
        };
        if delta < ctx.tick_size * 0.5 {
            return false;
        }
        let (Some(b), Some(a)) = (ctx.book.best_bid(), ctx.book.best_ask()) else {
            return false;
        };
        if !(b.price > 0. && a.price > b.price && a.price.is_finite()) {
            return false;
        }
        let (mut bid, mut ask) = (b.quantity, a.quantity);
        if ctx.feeds_show_own_orders {
            for o in ctx.resting_orders.iter() {
                // Only the confirmed root of an outstanding replacement is visible.
                if o.status != ActorOrderStatus::Resting
                    && !(o.status == ActorOrderStatus::PendingCancel
                        && !ctx.resting_orders.iter().any(|p| {
                            Some(&p.internal_order_id) == o.parent_internal_order_id.as_ref()
                        }))
                {
                    continue;
                }
                match o.side {
                    Side::Buy if (o.price - b.price).abs() < ctx.tick_size * 0.5 => {
                        bid -= o.quantity
                    }
                    Side::Sell if (o.price - a.price).abs() < ctx.tick_size * 0.5 => {
                        ask -= o.quantity
                    }
                    _ => {}
                }
            }
        }
        if !(bid > 1e-8 && ask > 1e-8 && (bid + ask).is_finite()) {
            return false;
        }
        let adverse = match side {
            Side::Buy => ask - bid,
            Side::Sell => bid - ask,
        };
        adverse / (bid + ask) >= g.adverse_imbalance
    }

    pub(super) fn guarded_price(&self, ctx: &ActorContext, side: Side, base: f64) -> f64 {
        let Some(g) = self.notional_tuning.and_then(|t| t.aster_guard) else {
            return base;
        };
        if g.extra_ticks == 0 || !self.adverse_outward(ctx, side, base, g) {
            return base;
        }
        let shift = if side == Side::Buy { -1. } else { 1. };
        let price = grid_index_to_price((base / ctx.tick_size).round() + shift, ctx.tick_size);
        if price > 0. && price.is_finite() {
            price
        } else {
            base
        }
    }

    pub(super) fn track_hold(
        &self,
        ctx: &ActorContext,
        side: Side,
        price: f64,
        id: &InternalOrderId,
        ts: Timestamp,
    ) {
        let Some(g) = self.notional_tuning.and_then(|t| t.aster_guard) else {
            return;
        };
        if g.inward_hold_ms == 0 || !self.adverse_outward(ctx, side, price, g) {
            return;
        }
        let mut holds = self.holds.borrow_mut();
        holds.retain(|(k, end)| {
            *end > ts && ctx.resting_orders.iter().any(|o| &o.internal_order_id == k)
        });
        holds.push((
            id.clone(),
            ts.saturating_add(u64::from(g.inward_hold_ms) * 1_000_000),
        ));
    }

    pub(super) fn hold_inward(&self, ctx: &ActorContext, old: &RestingOrder) -> bool {
        ctx.mode == StrategyMode::Normal
            && self
                .holds
                .borrow()
                .iter()
                .any(|(id, end)| *id == old.internal_order_id && ctx.decision_ts < *end)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Target {
    id: InternalOrderId,
    price: f64,
    since: Timestamp,
    deadline: Option<Timestamp>,
    eligible: bool,
}
#[derive(Default, Clone, Debug, PartialEq)]
pub(super) struct Pending(RefCell<[Option<Target>; 2]>);
impl Pending {
    pub(super) fn clear(&self) {
        *self.0.borrow_mut() = Default::default();
    }
    pub(super) fn due(&self, now: Timestamp) -> bool {
        self.0
            .borrow()
            .iter()
            .flatten()
            .any(|t| t.deadline.is_some_and(|d| now >= d))
    }
    pub(super) fn start_evaluation(&self, side: Side) {
        if let Some(t) = &mut self.0.borrow_mut()[usize::from(side == Side::Sell)] {
            t.eligible = false;
        }
    }
    pub(super) fn finish_evaluation(&self) {
        for slot in self.0.borrow_mut().iter_mut() {
            if slot.as_ref().is_some_and(|t| !t.eligible) {
                *slot = None;
            }
        }
    }
}
impl Quoter {
    pub(super) fn wait_for_inward(
        &self,
        ctx: &ActorContext,
        old: &RestingOrder,
        price: f64,
        in_band_trigger: bool,
    ) -> bool {
        let Some(g) = self.notional_tuning.and_then(|t| t.aster_guard) else {
            return false;
        };
        if ctx.mode != StrategyMode::Normal || (g.min_inward_ticks == 1 && g.inward_stable_ms == 0)
        {
            return false;
        }
        // QuoteLimits already canceled orders exceeding actual exposure limits.
        // A target notional rounding change must not bypass the price threshold.
        if !in_band_trigger {
            return true;
        }
        let ticks = ((price - old.price).abs() / ctx.tick_size).round();
        let wait = if ticks < f64::from(g.min_inward_ticks) {
            if g.single_tick_wait_ms == 0 {
                return true;
            }
            g.single_tick_wait_ms
        } else {
            g.inward_stable_ms
        };
        let now = ctx.decision_ts;
        let mut slots = self.inward.0.borrow_mut();
        let slot = &mut slots[usize::from(old.side == Side::Sell)];
        if !slot
            .as_ref()
            .is_some_and(|t| t.id == old.internal_order_id && t.price == price && t.since <= now)
        {
            *slot = Some(Target {
                id: old.internal_order_id.clone(),
                price,
                since: now,
                deadline: None,
                eligible: true,
            });
        }
        let t = slot.as_mut().unwrap();
        t.eligible = true;
        let until = t.since.saturating_add(u64::from(wait) * 1_000_000);
        let hold = self
            .holds
            .borrow()
            .iter()
            .find(|(id, _)| *id == old.internal_order_id)
            .map_or(0, |(_, d)| *d);
        let deadline = until.max(hold);
        t.deadline = (deadline > now).then_some(deadline);
        deadline > now
    }
}
