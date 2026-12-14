use monte_core::InternalOrderId;
use monte_core::clock::instant_now;
use monte_execution::{OrderEvent, RejectReason};
use monte_strategy::StrategyEngineOrderEventCycle;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// How long an order may wait in `PendingFill` before its fill is treated as
/// missed. A picked-off order's fill arrives once market data catches up;
/// KURU2's feed has lagged receipts by 16 s.
const FILL_UNCONFIRMED_SHUTDOWN: Duration = Duration::from_secs(60);
const FAILED_CANCEL_SHUTDOWN_ORDERS: usize = 3;
const FAILED_CANCEL_STOP_ORDERS: usize = 6;

/// Escalate unresolved cancel failures: graceful shutdown at 3 different
/// orders, an immediate stop at 6. Batch rollbacks do not count, and neither
/// do rejects because the order already filled: it was picked off, waits in
/// `PendingFill`, and its fill is on the way. If it is still waiting 60 s
/// after that reject, the fill was missed and the position is wrong: graceful
/// shutdown. A venue's rate limit does not count either: the strategy's
/// rate-limit backoff delays the venue's cancels and stops the strategy if
/// the venue keeps refusing them.
#[derive(Default)]
pub(in crate::bot) struct CancelRejectPolicy {
    pub(in crate::bot) failed_orders: BTreeSet<InternalOrderId>,
    /// When each order was refused as already filled, until it leaves
    /// `PendingFill`.
    filled_unconfirmed_since: BTreeMap<InternalOrderId, Instant>,
    shutdown_reason: Option<String>,
}

impl CancelRejectPolicy {
    pub(in crate::bot) fn record_cycles(
        &mut self,
        cycles: &[StrategyEngineOrderEventCycle],
        is_open: impl Fn(&InternalOrderId) -> bool,
    ) {
        for cycle in cycles {
            if let Some(event) = cycle.applied_order_event.as_ref() {
                self.record_applied_order_event(event);
            }
        }
        // The manager has applied the whole batch. A cancel ack, expiry or
        // full fill can resolve a failure before the loop checks the policy.
        self.failed_orders.retain(is_open);
    }

    pub(in crate::bot) fn record_applied_order_event(&mut self, event: &OrderEvent) {
        match event {
            OrderEvent::CancelRejected {
                reason: RejectReason::BatchRolledBack | RejectReason::RateLimited(_),
                ..
            } => {}
            OrderEvent::CancelRejected {
                internal_order_id,
                reason: RejectReason::OrderAlreadyFilled,
                ..
            } => {
                self.failed_orders.remove(internal_order_id);
                self.filled_unconfirmed_since
                    .entry(internal_order_id.clone())
                    .or_insert_with(instant_now);
            }
            OrderEvent::CancelRejected {
                internal_order_id, ..
            } => {
                self.failed_orders.insert(internal_order_id.clone());
            }
            _ => {}
        }
    }

    /// Request a graceful shutdown if an order refused as already filled has
    /// waited `FILL_UNCONFIRMED_SHUTDOWN` without its fill. `pending_fill`
    /// says whether an order is still waiting; one that is not, filled or
    /// otherwise, is forgotten. Run on every loop pass, since a missed fill
    /// sends nothing that would wake the policy.
    pub(in crate::bot) fn check_filled_unconfirmed(
        &mut self,
        now: Instant,
        pending_fill: impl Fn(&InternalOrderId) -> bool,
    ) {
        self.filled_unconfirmed_since
            .retain(|internal_order_id, _| pending_fill(internal_order_id));
        if self.shutdown_reason.is_some() {
            return;
        }
        let Some(internal_order_id) = self
            .filled_unconfirmed_since
            .iter()
            .find(|(_, since)| now.saturating_duration_since(**since) >= FILL_UNCONFIRMED_SHUTDOWN)
            .map(|(internal_order_id, _)| internal_order_id.clone())
        else {
            return;
        };
        eprintln!(
            "live cancel of {internal_order_id} refused as already filled 60s ago and its fill has not arrived; requesting graceful shutdown"
        );
        self.shutdown_reason = Some(format!(
            "fill_unconfirmed internal_order_id={internal_order_id} seconds=60"
        ));
    }

    pub(in crate::bot) fn take_shutdown_reason(&mut self) -> Option<String> {
        self.shutdown_reason.take().or_else(|| {
            let orders = self.failed_orders.len();
            (orders >= FAILED_CANCEL_SHUTDOWN_ORDERS)
                .then(|| format!("cancel_rejected_threshold orders={orders}"))
        })
    }

    pub(in crate::bot) fn stop_reason(&self) -> Option<String> {
        let orders = self.failed_orders.len();
        (orders >= FAILED_CANCEL_STOP_ORDERS)
            .then(|| format!("cancel_rejected_limit orders={orders}"))
    }
}
