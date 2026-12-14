use super::{OrderManager, OrderUndo, cancel_request};
use crate::order::CancelRequestTimes;
use crate::{LiveOrder, OrderManagerError, OrderRequest, OrderStatus};
use monte_core::venue_capabilities::venue_capabilities_for_instrument;
use monte_core::{InternalOrderId, Timestamp};

const CANCEL_RETRY_INTERVAL_NS: Timestamp = 100_000_000;

impl OrderManager {
    pub(super) fn cancel_by_id(
        &mut self,
        internal_order_id: &InternalOrderId,
        timestamp: Timestamp,
        undo_log: &mut Vec<OrderUndo>,
    ) -> Result<OrderRequest, OrderManagerError> {
        let order = self
            .orders
            .get(internal_order_id)
            .ok_or_else(|| OrderManagerError::UnknownOrder(internal_order_id.clone()))?;
        let can_cancel = self.can_request_cancel(order, timestamp);
        let tracks_retries =
            venue_capabilities_for_instrument(&order.instrument).repeats_pending_cancel;

        let order = self
            .orders
            .get_mut(internal_order_id)
            .ok_or_else(|| OrderManagerError::UnknownOrder(internal_order_id.clone()))?;

        if !can_cancel {
            return Err(OrderManagerError::InvalidTransition {
                internal_order_id: internal_order_id.clone(),
                status: order.status,
                event: "cancel",
            });
        }

        undo_log.push(OrderUndo::RestoreOrder {
            internal_order_id: order.internal_order_id.clone(),
            status: order.status,
            updated_timestamp: order.updated_timestamp,
            cancel_request_times: order.cancel_request_times,
            replaced_by: order.replaced_by.clone(),
        });
        if matches!(
            order.status,
            OrderStatus::PendingSubmit | OrderStatus::Resting
        ) {
            order.status = if order.status == OrderStatus::PendingSubmit {
                OrderStatus::PendingSubmitAndCancel
            } else {
                OrderStatus::PendingCancel
            };
            order.cancel_request_times = tracks_retries.then_some(CancelRequestTimes {
                first: timestamp,
                last: timestamp,
            });
        } else if let Some(times) = &mut order.cancel_request_times {
            times.last = timestamp;
        }
        order.updated_timestamp = timestamp;

        Ok(OrderRequest::Cancel(cancel_request(order, timestamp)))
    }

    pub(super) fn can_request_cancel(&self, order: &LiveOrder, timestamp: Timestamp) -> bool {
        self.is_cancelable(order)
            || (matches!(
                order.status,
                OrderStatus::PendingCancel | OrderStatus::PendingSubmitAndCancel
            ) && order.replaced_by.is_none()
                && order.cancel_request_times.is_some_and(|times| {
                    timestamp.saturating_sub(times.last) >= CANCEL_RETRY_INTERVAL_NS
                }))
    }
}
