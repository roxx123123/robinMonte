//! Venue outcomes of a replace, as events on the parent and the new order.
//!
//! A replace (an amend) cancels the parent order and submits a new one. The
//! order manager tracks the two orders separately, so a venue that sends the
//! replace as one native request reports its outcome as one event for each.

use crate::{OrderEvent, RejectReason};
use monte_core::{InternalOrderId, Timestamp, VenueOrderId};

/// The two orders of one replace: the parent it cancels and the child it rests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replacement {
    pub parent: InternalOrderId,
    pub child: InternalOrderId,
}

impl Replacement {
    /// The parent left the book and the child rests in its place.
    pub fn accepted(
        &self,
        timestamp: Timestamp,
        venue_order_id: VenueOrderId,
        transaction_hash: Option<String>,
    ) -> [OrderEvent; 2] {
        [
            OrderEvent::CancelAccepted {
                timestamp,
                internal_order_id: self.parent.clone(),
                transaction_hash: transaction_hash.clone(),
            },
            OrderEvent::Accepted {
                timestamp,
                internal_order_id: self.child.clone(),
                venue_order_id,
                transaction_hash,
            },
        ]
    }

    /// Nothing changed: the parent still rests and the child never did. The
    /// parent's cancel was rolled back with the batch rather than failing on
    /// its own, so it does not count toward cancel-reject escalation.
    pub fn rejected(
        &self,
        timestamp: Timestamp,
        reason: RejectReason,
        transaction_hash: Option<String>,
    ) -> [OrderEvent; 2] {
        [
            OrderEvent::CancelRejected {
                timestamp,
                internal_order_id: self.parent.clone(),
                reason: RejectReason::BatchRolledBack,
                transaction_hash: transaction_hash.clone(),
            },
            OrderEvent::Rejected {
                timestamp,
                internal_order_id: self.child.clone(),
                reason,
                transaction_hash,
            },
        ]
    }

    /// The parent was canceled but the child did not rest, for example
    /// because its price would have crossed.
    pub fn canceled_without_child(
        &self,
        timestamp: Timestamp,
        reason: RejectReason,
        transaction_hash: Option<String>,
    ) -> [OrderEvent; 2] {
        [
            OrderEvent::CancelAccepted {
                timestamp,
                internal_order_id: self.parent.clone(),
                transaction_hash: transaction_hash.clone(),
            },
            OrderEvent::Rejected {
                timestamp,
                internal_order_id: self.child.clone(),
                reason,
                transaction_hash,
            },
        ]
    }

    /// The parent had already left the book (a fill or expiry the strategy
    /// learns about separately), so there was nothing to replace.
    pub fn parent_gone(
        &self,
        timestamp: Timestamp,
        transaction_hash: Option<String>,
    ) -> OrderEvent {
        OrderEvent::Rejected {
            timestamp,
            internal_order_id: self.child.clone(),
            reason: RejectReason::ReplacedOrderGone,
            transaction_hash,
        }
    }
}
