use super::StrategyTelemetryHandle;
use monte_core::Timestamp;
use monte_execution::{OrderEvent, OrderManager};
use serde::Serialize;
use std::time::Duration;

const FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// Venue acks, rejections, fills, and runtime errors for the viewer's
/// per-strategy log. Entries are batched per runtime step and published on the
/// strategy's log subject; the batch sequence lets a reader see dropped batches.
pub(crate) struct StrategyLog {
    publisher: Option<StrategyTelemetryHandle>,
    strategy_id: String,
    session_id: String,
    sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StrategyLogKind {
    Ack,
    CancelAck,
    Expired,
    /// The new order of an amend rested in place of the order it replaces.
    AmendAck,
    Fill,
    Reject,
    CancelReject,
    AmendReject,
    Error,
    /// The runtime repaired something that should not have happened, such as
    /// a feed removing stale orders a trade crossed, and carried on.
    Warn,
    /// A runtime event worth an operator's eye that is not a failure, such as
    /// a stale feed becoming fresh again.
    Info,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct StrategyLogEntry {
    pub(crate) timestamp_ns: Timestamp,
    pub(crate) kind: StrategyLogKind,
    pub(crate) internal_order_id: Option<String>,
    pub(crate) instrument: Option<String>,
    pub(crate) side: Option<&'static str>,
    pub(crate) price: Option<f64>,
    pub(crate) quantity: Option<f64>,
    /// A fill was the last execution for that order, as reported by the venue.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) left_book: bool,
    pub(crate) message: Option<String>,
    pub(crate) transaction_hash: Option<String>,
    /// A reject's reason as `RejectReason::code`, for readers that filter on
    /// it: the viewer leaves a cancel or amend refused because the order had
    /// filled out of its error count. Absent from every other entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reject_reason: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct StrategyLogBatch {
    pub(crate) schema_version: u64,
    pub(crate) message_type: &'static str,
    pub(crate) strategy_id: String,
    pub(crate) session_id: String,
    pub(crate) sequence: u64,
    pub(crate) entries: Vec<StrategyLogEntry>,
}

impl StrategyLog {
    /// Logs nowhere until `attach` is called.
    pub(crate) fn disabled() -> Self {
        Self {
            publisher: None,
            strategy_id: String::new(),
            session_id: String::new(),
            sequence: 0,
        }
    }

    pub(crate) fn attach(&mut self, comms: &super::StrategyComms) {
        self.publisher = Some(comms.telemetry.clone());
        self.strategy_id.clone_from(&comms.context.strategy_id);
        self.session_id.clone_from(&comms.context.session_id);
    }

    pub(crate) fn publish(&mut self, entries: Vec<StrategyLogEntry>) {
        if entries.is_empty() {
            return;
        }
        let Some(publisher) = &self.publisher else {
            return;
        };
        self.sequence = self.sequence.saturating_add(1);
        publisher.publish_log(StrategyLogBatch {
            schema_version: 1,
            message_type: "strategy_log",
            strategy_id: self.strategy_id.clone(),
            session_id: self.session_id.clone(),
            sequence: self.sequence,
            entries,
        });
    }

    pub(crate) fn flush(&self) {
        if let Some(publisher) = &self.publisher {
            publisher.flush(FLUSH_TIMEOUT);
        }
    }

    pub(crate) fn error(&mut self, timestamp_ns: Timestamp, message: impl Into<String>) {
        self.message(timestamp_ns, StrategyLogKind::Error, message);
    }

    pub(crate) fn warn(&mut self, timestamp_ns: Timestamp, message: impl Into<String>) {
        self.message(timestamp_ns, StrategyLogKind::Warn, message);
    }

    pub(crate) fn info(&mut self, timestamp_ns: Timestamp, message: impl Into<String>) {
        self.message(timestamp_ns, StrategyLogKind::Info, message);
    }

    fn message(
        &mut self,
        timestamp_ns: Timestamp,
        kind: StrategyLogKind,
        message: impl Into<String>,
    ) {
        self.publish(vec![StrategyLogEntry {
            timestamp_ns,
            kind,
            internal_order_id: None,
            instrument: None,
            side: None,
            price: None,
            quantity: None,
            left_book: false,
            message: Some(message.into()),
            transaction_hash: None,
            reject_reason: None,
        }]);
    }
}

/// Venue outcomes, described with the order they belong to. Run after the
/// event is applied so a submit reject still finds its order. Orders are
/// logged when the venue answers rather than when the strategy acts, so a line
/// can carry the transaction that carried it. An amend is one line, the new
/// order's ack or reject naming the order it replaces; the parent's cancel ack
/// that comes with it is not logged.
pub(crate) fn order_event_entry(
    event: &OrderEvent,
    orders: &OrderManager,
) -> Option<StrategyLogEntry> {
    let order = orders.live_order(event.internal_order_id());
    let parent = order.and_then(|order| order.parent_internal_order_id.as_ref());
    let (kind, message, transaction_hash, reject_reason) = match event {
        OrderEvent::Accepted {
            transaction_hash, ..
        } => match parent {
            Some(parent) => (
                StrategyLogKind::AmendAck,
                Some(format!("replaces {parent}")),
                transaction_hash,
                None,
            ),
            None => (StrategyLogKind::Ack, None, transaction_hash, None),
        },
        OrderEvent::CancelAccepted {
            transaction_hash, ..
        } => {
            // The cancel half of an amend, whose outcome is the amend's line.
            // The order manager clears `replaced_by` when an amend fails, so a
            // standalone cancel of the order it left resting still logs.
            if order.is_some_and(|order| order.replaced_by.is_some()) {
                return None;
            }
            (StrategyLogKind::CancelAck, None, transaction_hash, None)
        }
        OrderEvent::Expired {
            transaction_hash, ..
        } => (StrategyLogKind::Expired, None, transaction_hash, None),
        OrderEvent::Rejected {
            reason,
            transaction_hash,
            ..
        } => (
            if parent.is_some() {
                StrategyLogKind::AmendReject
            } else {
                StrategyLogKind::Reject
            },
            Some(reason.to_string()),
            transaction_hash,
            Some(reason.code()),
        ),
        OrderEvent::CancelRejected {
            reason,
            transaction_hash,
            ..
        } => (
            StrategyLogKind::CancelReject,
            Some(reason.to_string()),
            transaction_hash,
            Some(reason.code()),
        ),
        OrderEvent::Filled {
            timestamp,
            internal_order_id,
            side,
            price,
            quantity,
            left_book,
            transaction_hash,
            ..
        } => {
            return Some(StrategyLogEntry {
                timestamp_ns: *timestamp,
                kind: StrategyLogKind::Fill,
                internal_order_id: Some(internal_order_id.to_string()),
                instrument: order.map(|order| order.instrument.to_string()),
                side: Some(side.as_str()),
                price: Some(*price),
                quantity: Some(*quantity),
                left_book: *left_book,
                message: None,
                transaction_hash: transaction_hash.clone(),
                reject_reason: None,
            });
        }
    };
    // A rejected cancel leaves the remaining quantity. A cancel or expiration
    // takes off the unfilled quantity. Other entries describe the submitted order.
    let quantity = order.map(|order| match kind {
        StrategyLogKind::CancelReject => order.remaining_quantity,
        StrategyLogKind::CancelAck | StrategyLogKind::Expired => {
            order.quantity - order.filled_quantity
        }
        _ => order.quantity,
    });
    Some(StrategyLogEntry {
        timestamp_ns: event.timestamp(),
        kind,
        internal_order_id: Some(event.internal_order_id().to_string()),
        instrument: order.map(|order| order.instrument.to_string()),
        side: order.map(|order| order.side.as_str()),
        price: order.map(|order| order.price),
        quantity,
        left_book: false,
        message,
        transaction_hash: transaction_hash.clone(),
        reject_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use monte_actors::OrderIntent;
    use monte_core::{ActorId, InstrumentId, InternalOrderId, Side};
    use monte_execution::{FillLiquidity, RejectReason};

    /// The viewer keys a line's level and text on `kind`, so the wire names
    /// are a contract: a stale feed is an error, its recovery is info, and a
    /// feed removing stale orders is a warning.
    #[test]
    fn kinds_serialize_as_the_viewer_expects() {
        for (kind, wire) in [
            (StrategyLogKind::Ack, "ack"),
            (StrategyLogKind::CancelAck, "cancel_ack"),
            (StrategyLogKind::Expired, "expired"),
            (StrategyLogKind::AmendAck, "amend_ack"),
            (StrategyLogKind::Fill, "fill"),
            (StrategyLogKind::Reject, "reject"),
            (StrategyLogKind::CancelReject, "cancel_reject"),
            (StrategyLogKind::AmendReject, "amend_reject"),
            (StrategyLogKind::Error, "error"),
            (StrategyLogKind::Warn, "warn"),
            (StrategyLogKind::Info, "info"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), serde_json::json!(wire));
        }
    }

    const BID: &str = "Strategy:test|Quoter:q1|buy|1";

    fn manager_with_pending_bid() -> OrderManager {
        let mut manager = OrderManager::new("Strategy:test");
        manager
            .apply_intents(
                [OrderIntent::SubmitLimit {
                    actor_id: ActorId::from("Quoter:q1"),
                    instrument: InstrumentId::from("KURU1.MONUSDC"),
                    side: Side::Buy,
                    price: 0.0341,
                    quantity: 120.0,
                    post_only: true,
                }],
                100,
            )
            .unwrap();
        manager
    }

    #[test]
    fn rejected_submit_is_described_by_its_order() {
        let mut manager = manager_with_pending_bid();
        let rejected = OrderEvent::Rejected {
            timestamp: 200,
            internal_order_id: InternalOrderId::from(BID),
            reason: RejectReason::Reverted("transaction reverted: PostOnlyError()".to_owned()),
            transaction_hash: Some("0xabc".to_owned()),
        };
        manager.apply_order_event(rejected.clone()).unwrap();

        assert_eq!(
            order_event_entry(&rejected, &manager),
            Some(StrategyLogEntry {
                timestamp_ns: 200,
                kind: StrategyLogKind::Reject,
                internal_order_id: Some(BID.to_owned()),
                instrument: Some("KURU1.MONUSDC".to_owned()),
                side: Some("buy"),
                price: Some(0.0341),
                quantity: Some(120.0),
                left_book: false,
                message: Some("transaction reverted: PostOnlyError()".to_owned()),
                transaction_hash: Some("0xabc".to_owned()),
                reject_reason: Some("reverted"),
            })
        );
    }

    /// The viewer's `strategy_log` parser reads exactly these fields.
    #[test]
    fn batch_wire_format() {
        let batch = StrategyLogBatch {
            schema_version: 1,
            message_type: "strategy_log",
            strategy_id: "Strategy:test".to_owned(),
            session_id: "s1".to_owned(),
            sequence: 7,
            entries: vec![StrategyLogEntry {
                timestamp_ns: 200,
                kind: StrategyLogKind::CancelReject,
                internal_order_id: Some(BID.to_owned()),
                instrument: Some("KURU1.MONUSDC".to_owned()),
                side: Some("sell"),
                price: Some(0.0345),
                quantity: Some(12.5),
                left_book: false,
                message: Some("order already filled".to_owned()),
                transaction_hash: None,
                reject_reason: Some("order_already_filled"),
            }],
        };
        assert_eq!(
            serde_json::to_value(&batch).unwrap(),
            serde_json::json!({
                "schema_version": 1,
                "message_type": "strategy_log",
                "strategy_id": "Strategy:test",
                "session_id": "s1",
                "sequence": 7,
                "entries": [{
                    "timestamp_ns": 200,
                    "kind": "cancel_reject",
                    "internal_order_id": BID,
                    "instrument": "KURU1.MONUSDC",
                    "side": "sell",
                    "price": 0.0345,
                    "quantity": 12.5,
                    "message": "order already filled",
                    "transaction_hash": null,
                    "reject_reason": "order_already_filled"
                }]
            })
        );
    }

    const NEW_BID: &str = "Strategy:test|Quoter:q1|buy|2";

    fn manager_with_resting_bid() -> OrderManager {
        let mut manager = manager_with_pending_bid();
        apply(&mut manager, accepted(BID, 150, "0xsubmit"));
        manager
    }

    fn amend_bid(manager: &mut OrderManager) {
        manager
            .apply_intents(
                [OrderIntent::AmendLimit {
                    actor_id: ActorId::from("Quoter:q1"),
                    instrument: InstrumentId::from("KURU1.MONUSDC"),
                    side: Side::Buy,
                    price: 0.0342,
                    quantity: 100.0,
                }],
                300,
            )
            .unwrap();
    }

    fn cancel_bid(manager: &mut OrderManager) {
        manager
            .apply_intents(
                [OrderIntent::Cancel {
                    actor_id: ActorId::from("Quoter:q1"),
                    instrument: InstrumentId::from("KURU1.MONUSDC"),
                    side: Side::Buy,
                }],
                300,
            )
            .unwrap();
    }

    fn accepted(id: &str, timestamp: Timestamp, tx: &str) -> OrderEvent {
        OrderEvent::Accepted {
            timestamp,
            internal_order_id: InternalOrderId::from(id),
            venue_order_id: "7".into(),
            transaction_hash: Some(tx.to_owned()),
        }
    }

    fn cancel_accepted(id: &str, tx: &str) -> OrderEvent {
        OrderEvent::CancelAccepted {
            timestamp: 400,
            internal_order_id: InternalOrderId::from(id),
            transaction_hash: Some(tx.to_owned()),
        }
    }

    /// Applies one event and returns its log line.
    fn apply(manager: &mut OrderManager, event: OrderEvent) -> Option<StrategyLogEntry> {
        apply_batch(manager, [event]).pop()
    }

    /// One venue poll: the runtime applies every event it answered with and
    /// only then builds the batch's lines, from the order manager as it stands
    /// after all of them. A line that reads order state has to survive that.
    fn apply_batch(
        manager: &mut OrderManager,
        events: impl IntoIterator<Item = OrderEvent>,
    ) -> Vec<StrategyLogEntry> {
        let events: Vec<OrderEvent> = events.into_iter().collect();
        for event in &events {
            manager.apply_order_event(event.clone()).unwrap();
        }
        events
            .iter()
            .filter_map(|event| order_event_entry(event, manager))
            .collect()
    }

    #[test]
    fn submit_is_logged_when_acked_with_its_transaction() {
        let mut manager = manager_with_pending_bid();

        assert_eq!(
            apply(&mut manager, accepted(BID, 200, "0xsubmit")),
            Some(StrategyLogEntry {
                timestamp_ns: 200,
                kind: StrategyLogKind::Ack,
                internal_order_id: Some(BID.to_owned()),
                instrument: Some("KURU1.MONUSDC".to_owned()),
                side: Some("buy"),
                price: Some(0.0341),
                quantity: Some(120.0),
                left_book: false,
                message: None,
                transaction_hash: Some("0xsubmit".to_owned()),
                reject_reason: None,
            })
        );
    }

    #[test]
    fn fill_and_cancel_ack_carry_their_transactions() {
        let mut manager = manager_with_resting_bid();
        let fill = OrderEvent::Filled {
            timestamp: 250,
            internal_order_id: InternalOrderId::from(BID),
            fill_id: "kuru2:8".to_owned(),
            liquidity: FillLiquidity::Passive,
            side: Side::Buy,
            price: 0.0341,
            quantity: 20.0,
            fee_quote: 0.0,
            transaction_hash: Some("0xtrade".to_owned()),
            left_book: false,
        };
        let entry = apply(&mut manager, fill).unwrap();
        assert_eq!(entry.kind, StrategyLogKind::Fill);
        assert_eq!(entry.quantity, Some(20.0));
        assert_eq!(entry.transaction_hash.as_deref(), Some("0xtrade"));

        // What left the book is what had not filled.
        cancel_bid(&mut manager);

        let entry = apply(&mut manager, cancel_accepted(BID, "0xcancel")).unwrap();
        assert_eq!(entry.kind, StrategyLogKind::CancelAck);
        assert_eq!(entry.quantity, Some(100.0));
        assert_eq!(entry.price, Some(0.0341));
        assert_eq!(entry.transaction_hash.as_deref(), Some("0xcancel"));
    }

    #[test]
    fn expiration_and_terminal_fill_publish_order_status() {
        let mut manager = manager_with_resting_bid();
        let fill = |left_book| OrderEvent::Filled {
            timestamp: 250,
            internal_order_id: InternalOrderId::from(BID),
            fill_id: "kuru2:8".to_owned(),
            liquidity: FillLiquidity::Passive,
            side: Side::Buy,
            price: 0.0341,
            quantity: 20.0,
            fee_quote: 0.0,
            transaction_hash: None,
            left_book,
        };
        let entry = apply(&mut manager, fill(false)).unwrap();
        assert!(!entry.left_book);

        let expired = apply(
            &mut manager,
            OrderEvent::Expired {
                timestamp: 300,
                internal_order_id: InternalOrderId::from(BID),
                transaction_hash: Some("0xexpire".to_owned()),
            },
        )
        .unwrap();
        assert_eq!(expired.kind, StrategyLogKind::Expired);
        assert_eq!(expired.internal_order_id.as_deref(), Some(BID));
        assert_eq!(expired.quantity, Some(100.0));
        assert_eq!(expired.transaction_hash.as_deref(), Some("0xexpire"));

        let entry = apply(&mut manager_with_resting_bid(), fill(true)).unwrap();
        assert_eq!(serde_json::to_value(entry).unwrap()["left_book"], true);
    }

    fn rejected(id: &str, reason: &str, tx: &str) -> OrderEvent {
        OrderEvent::Rejected {
            timestamp: 400,
            internal_order_id: InternalOrderId::from(id),
            reason: RejectReason::Reverted(reason.to_owned()),
            transaction_hash: Some(tx.to_owned()),
        }
    }

    const POST_ONLY_REASON: &str = "transaction reverted: PostOnlyError()";

    /// The venue answers an amend with the parent's cancel ack and the new
    /// order's ack, in one transaction and so in one poll; the log shows it
    /// once, as the amend.
    #[test]
    fn amend_is_logged_once_as_the_new_orders_ack() {
        let mut manager = manager_with_resting_bid();
        amend_bid(&mut manager);

        assert_eq!(
            apply_batch(
                &mut manager,
                [
                    cancel_accepted(BID, "0xamend"),
                    accepted(NEW_BID, 400, "0xamend"),
                ],
            ),
            [StrategyLogEntry {
                timestamp_ns: 400,
                kind: StrategyLogKind::AmendAck,
                internal_order_id: Some(NEW_BID.to_owned()),
                instrument: Some("KURU1.MONUSDC".to_owned()),
                side: Some("buy"),
                price: Some(0.0342),
                quantity: Some(100.0),
                left_book: false,
                message: Some(format!("replaces {BID}")),
                transaction_hash: Some("0xamend".to_owned()),
                reject_reason: None,
            }]
        );
    }

    /// An amend whose new order the venue would not place still cancelled the
    /// parent, so the reject is the amend's one line.
    #[test]
    fn amend_rejected_after_its_cancel_landed_is_logged_once() {
        let mut manager = manager_with_resting_bid();
        amend_bid(&mut manager);

        let entries = apply_batch(
            &mut manager,
            [
                cancel_accepted(BID, "0xamend"),
                rejected(NEW_BID, POST_ONLY_REASON, "0xamend"),
            ],
        );

        assert_eq!(kinds(&entries), [StrategyLogKind::AmendReject]);
        assert_eq!(entries[0].price, Some(0.0342));
        assert_eq!(entries[0].reject_reason, Some("reverted"));
    }

    /// A rolled-back amend leaves the parent resting, so a later plain cancel
    /// of it is logged like any other.
    #[test]
    fn rejected_amend_is_named_and_does_not_hide_a_later_cancel() {
        let mut manager = manager_with_resting_bid();
        amend_bid(&mut manager);
        let rollback = OrderEvent::CancelRejected {
            timestamp: 400,
            internal_order_id: InternalOrderId::from(BID),
            reason: RejectReason::BatchRolledBack,
            transaction_hash: Some("0xamend".to_owned()),
        };

        let entries = apply_batch(
            &mut manager,
            [rollback, rejected(NEW_BID, POST_ONLY_REASON, "0xamend")],
        );

        assert_eq!(
            kinds(&entries),
            [StrategyLogKind::CancelReject, StrategyLogKind::AmendReject]
        );
        assert_eq!(entries[0].reject_reason, Some("batch_rolled_back"));
        assert_eq!(entries[1].price, Some(0.0342));

        cancel_bid(&mut manager);
        assert_eq!(
            apply(&mut manager, cancel_accepted(BID, "0xcancel")).map(|entry| entry.kind),
            Some(StrategyLogKind::CancelAck)
        );
    }

    fn kinds(entries: &[StrategyLogEntry]) -> Vec<StrategyLogKind> {
        entries.iter().map(|entry| entry.kind).collect()
    }
}
