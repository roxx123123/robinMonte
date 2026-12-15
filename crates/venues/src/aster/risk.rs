//! Decision-time values from the strategy thread. Never price an order here.
//! The worker uses the snapshot only to order already requested cancels.
use super::*;
use monte_core::{ActorId, InstrumentId, Side};
use std::collections::BTreeMap;
use std::sync::Mutex;
type Marks = BTreeMap<(InstrumentId, ActorId), (u64, [Option<f64>; 2])>;
static MARKS: Mutex<Marks> = Mutex::new(BTreeMap::new());

pub fn remember(instrument: &InstrumentId, actor: &ActorId, marks: [Option<f64>; 2]) {
    MARKS.lock().unwrap().insert(
        (instrument.clone(), actor.clone()),
        (now_timestamp_ns(), marks),
    );
}

pub(crate) fn urgent(o: &crate::aster::orders::Order) -> bool {
    if o.position_guard_cancel || o.recovering || o.emergency_cancel || !o.reduce_only {
        return true;
    }
    let order = &o.request;
    let marks = MARKS.lock().unwrap();
    let Some((ts, fv)) = marks.get(&(order.instrument.clone(), order.actor_id.clone())) else {
        return false;
    };
    if now_timestamp_ns().saturating_sub(*ts) > 1_000_000_000 {
        return true;
    }
    let side = order.side;
    let Some(value) = fv[usize::from(side == Side::Sell)] else {
        return true;
    };
    match side {
        Side::Buy => order.price.max(o.latest().price) >= value,
        Side::Sell => order.price.min(o.latest().price) <= value,
    }
}
