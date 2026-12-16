use crate::worker::{Stamp, VenueEvent, WorkerOutput, now_timestamp_ns};
use monte_core::{InternalOrderId, Side, VenueOrderId};
use monte_execution::{FillLiquidity, OrderEvent, SubmitOrderRequest};
use serde::Deserialize;
#[path = "recovered_trades.rs"]
mod recovered_trades;
pub(super) use recovered_trades::Trade;
use std::collections::{HashSet, VecDeque};
use std::time::Instant;

#[derive(Deserialize)]
pub(super) struct StreamOrder {
    #[serde(rename = "s")]
    pub(super) symbol: String,
    #[serde(rename = "c")]
    pub(super) client_id: String,
    #[serde(rename = "S")]
    side: String,
    #[serde(rename = "i")]
    order_id: u64,
    #[serde(rename = "X")]
    status: String,
    #[serde(rename = "x")]
    execution: String,
    #[serde(rename = "z")]
    cumulative: String,
    #[serde(rename = "T")]
    time_ms: u64,
    #[serde(rename = "t", default)]
    trade_id: u64,
    #[serde(rename = "l", default)]
    last_size: String,
    #[serde(rename = "L", default)]
    last_price: String,
    #[serde(rename = "n", default)]
    fee: String,
    #[serde(rename = "N", default)]
    fee_asset: Option<String>,
    #[serde(rename = "m", default)]
    maker: bool,
}

pub(super) struct Order {
    pub(super) request: SubmitOrderRequest,
    pub(super) venue_id: u64,
    pub(super) waiting_for: Option<Instant>,
    pub(super) cancel_requested: bool,
    pub(super) cancels_in_flight: usize,
    pub(super) cancel_needs_update: bool,
    pub(super) retry_cancel: bool,
    pub(super) checking_cancel: bool,
    pub(super) reduce_only: bool,
    pub(super) amend: Option<monte_execution::ReplaceOrderRequest>,
    pub(super) next_amend: Option<monte_execution::ReplaceOrderRequest>,
    pub(super) refused: Option<monte_execution::RejectReason>,
    pub(super) puts: usize,
    pub(super) deferred: Vec<String>,
    // A single pending PUT can still be confirmed while DELETE is in flight.
    pub(super) emergency_cancel: bool,
    // Worker-initiated cancels have no matching strategy cancel request.
    pub(super) position_guard_cancel: bool,
    // Ambiguous exchange order. Keep the original ID reserved until terminal proof.
    pub(super) recovering: bool,
    pub(super) deferred_deadline: Option<Instant>,
    pub(super) amend_count: u32,
    private_update_seen: bool,
    fills: HashSet<u64>,
    filled: f64,
}

impl Order {
    pub(super) fn new(request: SubmitOrderRequest, venue_id: u64) -> Self {
        Self {
            request,
            venue_id,
            waiting_for: Some(Instant::now()),
            cancel_requested: false,
            cancels_in_flight: 0,
            cancel_needs_update: false,
            checking_cancel: false,
            retry_cancel: false,
            reduce_only: false,
            amend: None,
            next_amend: None,
            refused: None,
            puts: 0,
            deferred: Vec::new(),
            emergency_cancel: false,
            position_guard_cancel: false,
            recovering: false,
            deferred_deadline: None,
            amend_count: 0,
            private_update_seen: false,
            fills: HashSet::new(),
            filled: 0.0,
        }
    }

    pub(super) fn accepted(&self, time_ms: Option<u64>) -> VenueEvent {
        let at = Stamp::from_ms(time_ms, now_timestamp_ns());
        at.event(OrderEvent::Accepted {
            timestamp: at.timestamp(),
            internal_order_id: self.request.internal_order_id.clone(),
            venue_order_id: VenueOrderId::from(self.venue_id.to_string()),
            transaction_hash: None,
        })
    }

    pub(super) fn acknowledge(
        &mut self,
        venue_id: u64,
        time_ms: Option<u64>,
        output: &WorkerOutput,
    ) -> Result<(), String> {
        if venue_id == 0 || (self.venue_id != 0 && self.venue_id != venue_id) {
            return Err("Aster order acknowledgement did not match the request".into());
        }
        if self.venue_id == 0 {
            self.venue_id = venue_id;
            output.emit(self.accepted(time_ms));
        }
        Ok(())
    }

    pub(super) fn can_amend(&self, next: &SubmitOrderRequest, reducing: bool) -> bool {
        self.filled == 0.0 && self.amend_count + u32::from(self.amend.is_some()) < 10_000
            && self.reduce_only == reducing
            && self.latest().price != next.price
    }

    pub(super) fn permits_overlap(&self, next: &SubmitOrderRequest) -> bool {
        self.next_amend.is_none() && self.refused.is_none() && !self.cancel_requested
            && self.deferred.is_empty() && self.puts < 2
            && self.amend.as_ref().is_none_or(|head| {
                monte_core::venue_capabilities::aster_outward_chain(
                    self.request.side,
                    (self.request.price, self.request.quantity),
                    (head.submit.price, head.submit.quantity),
                    (next.price, next.quantity),
                )
            })
    }

    pub(super) fn latest(&self) -> &SubmitOrderRequest {
        self.next_amend.as_ref().or(self.amend.as_ref())
            .map_or(&self.request, |change| &change.submit)
    }

    // The second request targets the same exchange ID even when the first
    // fails. Keep the original parent pending until the outcome is known.
    pub(super) fn refuse(&mut self, second: bool, reason: monte_execution::RejectReason,
        output: &WorkerOutput, closed: &mut ClosedOrders) {
        self.amend_count = 10_000;
        if second {
            let tail = self.next_amend.take().unwrap();
            closed.add(String::new(), tail.submit.internal_order_id.clone());
            output.emit_all(tail.replacement().rejected(now_timestamp_ns(), reason, None));
        } else {
            self.refused = Some(reason);
        }
        if self.next_amend.is_none() && let Some(reason) = self.refused.take() {
            let head = self.amend.take().unwrap();
            closed.add(String::new(), head.submit.internal_order_id.clone());
            self.waiting_for = None;
            output.emit_all(head.replacement().rejected(now_timestamp_ns(), reason, None));
        }
    }

    pub(super) fn begin_cancel(&mut self) {
        if !self.cancel_requested {
            self.cancel_requested = true;
            self.waiting_for = Some(Instant::now());
        }
        self.retry_cancel = false;
        self.cancels_in_flight += 1;
    }

    // A throttle is not a definitive cancellation outcome. Keep the original
    // intent pending until the stable venue ID has a terminal update.
    pub(super) fn defer_cancel(&mut self) {
        self.cancels_in_flight -= 1;
        self.cancel_requested = true;
        self.retry_cancel = true;
        self.waiting_for = Some(Instant::now());
    }

    /// Whether an unambiguous failure can release PendingCancel. A successful
    /// or uncertain attempt may still end the order on the private stream.
    pub(super) fn finish_cancel(&mut self, needs_update: bool) -> bool {
        self.cancels_in_flight -= 1;
        self.cancel_needs_update |= needs_update;
        if self.cancels_in_flight > 0 || self.cancel_needs_update {
            return false;
        }
        self.cancel_requested = false;
        if self.private_update_seen {
            self.waiting_for = None;
        }
        true
    }

    /// Apply a single private-stream update after the REST acknowledgment.
    /// Refuse an unexplained cumulative fill before acknowledging a cancel.
    pub(super) fn update(
        &mut self,
        event: StreamOrder,
        output: &WorkerOutput,
        position: &mut f64,
    ) -> Result<bool, String> {
        if event.side != side_name(self.request.side) {
            return Err("Aster private stream order does not match its acknowledgment".into());
        }
        if event.execution == "CALCULATED" {
            return Err("Aster reported an automatic liquidation".into());
        }
        let cumulative = number(&event.cumulative)?;
        self.acknowledge(event.order_id, Some(event.time_ms), output)?;
        if event.execution == "AMENDMENT" {
            // A trade can arrive between dispatch and confirmation. Aster
            // retains cumulative fills on the stable order ID across prices.
            if (cumulative - self.filled).abs() > 1e-9 || cumulative < 0.0
                || !(event.status == "NEW"
                    || (event.status == "PARTIALLY_FILLED" && self.filled > 0.0))
            {
                return Err("Aster amendment has unexplained execution".into());
            }
            if self.recovering {
                // Neither pending child can be advertised as resting.
                return Ok(false);
            }
            if self.cancel_requested && !self.emergency_cancel {
                return Err("Aster amendment raced a cancel".into());
            }
            let target = if self.refused.is_some() { &self.next_amend } else { &self.amend };
            if target.as_ref().is_none_or(|c| c.submit.quantity <= self.filled) {
                return Err("Aster amendment has no confirmed remaining size".into());
            }
            let change = self.amend.take().ok_or("unexpected Aster amendment")?;
            let at = Stamp::from_ms(Some(event.time_ms), now_timestamp_ns());
            if let Some(reason) = self.refused.take() {
                // Only the last target rested. Retire the original parent
                // and reject the skipped child without inventing a fill.
                let tail = self.next_amend.take().ok_or("missing Aster successor")?;
                let events = change.replacement().canceled_without_child(at.timestamp(), reason, None);
                output.emit_all(events.into_iter().rev().map(|event| at.event(event)));
                let [_, accepted] = tail.replacement().accepted(
                    at.timestamp(), VenueOrderId::from(self.venue_id.to_string()), None,
                );
                self.request = tail.submit;
                if !self.cancel_requested {
                    self.waiting_for = None;
                }
                self.private_update_seen = true;
                output.emit(at.event(accepted));
                return Ok(false);
            }
            self.amend = self.next_amend.take();
            let events = change.replacement().accepted(
                at.timestamp(), VenueOrderId::from(self.venue_id.to_string()), None,
            );
            self.request = change.submit;
            self.amend_count += 1;
            output.emit_all(events.map(|event| at.event(event)));
        }
        self.private_update_seen = true;
        let at = Stamp::from_ms(Some(event.time_ms), now_timestamp_ns());
        let timestamp = at.timestamp();
        let internal_order_id = self.request.internal_order_id.clone();
        let received_trade = event.execution == "TRADE" && !self.fills.contains(&event.trade_id);
        if received_trade {
            let quantity = number(&event.last_size)?;
            let price = number(&event.last_price)?;
            let fee_quote = if event.fee.is_empty() {
                0.0
            } else {
                number(&event.fee)?
            };
            if quantity <= 0.0
                || price <= 0.0
                || event.trade_id == 0
                || (fee_quote != 0.0 && event.fee_asset.as_deref() != Some("USDT"))
                || (self.filled + quantity - cumulative).abs() > 1e-9
                || cumulative > self.request.quantity + 1e-9
            {
                return Err("Aster private fill quantity, price or fee does not reconcile".into());
            }
            self.fills.insert(event.trade_id);
            self.filled = cumulative;
            let signed_quantity = if self.request.side == Side::Buy {
                quantity
            } else {
                -quantity
            };
            *position += signed_quantity;
            output.emit(at.event(OrderEvent::Filled {
                timestamp,
                internal_order_id: internal_order_id.clone(),
                fill_id: event.trade_id.to_string(),
                liquidity: if event.maker {
                    FillLiquidity::Passive
                } else {
                    FillLiquidity::Aggressive
                },
                side: self.request.side,
                price,
                quantity,
                fee_quote,
                transaction_hash: None,
                left_book: event.status == "FILLED",
            }));
        }
        if cumulative > self.filled + 1e-9 {
            return Err("Aster private stream missed a fill".into());
        }
        match event.status.as_str() {
            "NEW" | "PARTIALLY_FILLED" => {
                if !self.cancel_requested && self.amend.is_none() {
                    self.waiting_for = None;
                }
                Ok(false)
            }
            "FILLED" if received_trade => Ok(true),
            "CANCELED" if self.cancel_requested && !self.position_guard_cancel => {
                output.emit(at.event(OrderEvent::CancelAccepted {
                    timestamp,
                    internal_order_id,
                    transaction_hash: None,
                }));
                Ok(true)
            }
            "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" => {
                output.emit(at.event(OrderEvent::Expired {
                    timestamp,
                    internal_order_id,
                    transaction_hash: None,
                }));
                Ok(true)
            }
            _ => Err(format!("unexpected Aster order status {}", event.status)),
        }
    }

    pub(super) fn still_open(&mut self, status: &str, cumulative: &str) -> Result<bool, String> {
        if !matches!(status, "NEW" | "PARTIALLY_FILLED") {
            return Ok(false);
        }
        if (number(cumulative)? - self.filled).abs() > 1e-9 {
            return Err("Aster open order has unreported fills".into());
        }
        self.cancel_needs_update = false;
        self.checking_cancel = false;
        self.retry_cancel = true;
        self.waiting_for = Some(Instant::now());
        Ok(true)
    }

    pub(super) fn reconcile_cancel(
        &self,
        status: &str,
        cumulative: &str,
        time_ms: Option<u64>,
        output: &WorkerOutput,
    ) -> Result<(), String> {
        if (number(cumulative)? - self.filled).abs() > 1e-9 {
            return Err("Aster cancel reconciliation found an unreported fill".into());
        }
        let at = Stamp::from_ms(time_ms, now_timestamp_ns());
        let internal_order_id = self.request.internal_order_id.clone();
        let timestamp = at.timestamp();
        let event = match status {
            "CANCELED" if !self.position_guard_cancel => OrderEvent::CancelAccepted {
                timestamp,
                internal_order_id,
                transaction_hash: None,
            },
            "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" => OrderEvent::Expired {
                timestamp,
                internal_order_id,
                transaction_hash: None,
            },
            _ => return Err("Aster cancel reconciliation could not verify an ended order".into()),
        };
        output.emit(at.event(event));
        Ok(())
    }
}

/// A bounded set of terminal order IDs for duplicate private updates.
#[derive(Default)]
pub(super) struct ClosedOrders(VecDeque<(String, InternalOrderId)>);

impl ClosedOrders {
    pub(super) fn add(&mut self, client: String, internal: InternalOrderId) {
        if self.0.len() == 128 {
            self.0.pop_front();
        }
        self.0.push_back((client, internal));
    }

    pub(super) fn has_client(&self, id: &str) -> bool {
        self.0.iter().any(|(client, _)| client == id)
    }

    pub(super) fn has_internal(&self, id: &InternalOrderId) -> bool {
        self.0.iter().any(|(_, internal)| internal == id)
    }
}

pub(super) fn side_name(side: Side) -> &'static str {
    match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    }
}

pub(super) fn number(value: &str) -> Result<f64, String> {
    let parsed: f64 = value
        .parse()
        .map_err(|_| "Aster returned an invalid decimal")?;
    if !parsed.is_finite() {
        return Err("Aster returned a non-finite decimal".into());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::WorkerVenue;
    use monte_core::{ActorId, InstrumentId, OrderType, TimeInForce};
    use monte_execution::ExecutionVenue;
    use serde_json::json;
    use std::sync::mpsc;

    #[test]
    fn partial_fill_blocks_price_and_size_amend() {
        let request = SubmitOrderRequest {
            timestamp: 1,
            internal_order_id: InternalOrderId::from("original"),
            actor_id: ActorId::from("Quoter:test"),
            instrument: InstrumentId::from("ASTER.TESTUSDTP"),
            side: Side::Buy,
            order_type: OrderType::Limit,
            time_in_force: TimeInForce::Gtc,
            price: 100.0,
            quantity: 2.0,
            post_only: true,
            reference_price: None,
        };
        let mut order = Order::new(request.clone(), 7);
        let mut next = request;
        next.price = 99.0;
        next.quantity = 1.0;
        assert!(order.can_amend(&next, false));
        order.filled = 0.5;
        assert!(!order.can_amend(&next, false));
    }

    #[test]
    fn a_fill_applies_before_its_cancel_and_an_unseen_fill_keeps_the_order_pending() {
        let (commands, _) = mpsc::sync_channel(1);
        let (ready, finished) = mpsc::sync_channel(1);
        let mut venue = WorkerVenue::spawn("Aster", "aster-test", commands, move |output| {
            let mut order = Order::new(
                SubmitOrderRequest {
                    timestamp: 1,
                    internal_order_id: InternalOrderId::from("test"),
                    actor_id: ActorId::from("Quoter:test"),
                    instrument: InstrumentId::from("ASTER.TESTUSDTP"),
                    side: Side::Buy,
                    order_type: OrderType::Limit,
                    time_in_force: TimeInForce::Gtc,
                    price: 1.0,
                    quantity: 2.0,
                    post_only: true,
                    reference_price: None,
                },
                123,
            );
            let mut position = 0.0;
            let update = |status, execution| {
                serde_json::from_value(json!({
                    "s":"TESTUSDT", "c":"test", "S":"BUY", "i":123,
                    "X":status, "x":execution, "z":"0.5", "T":1234,
                    "t":500, "l":"0.5", "L":"1", "n":"0.001", "N":"USDT", "m":true,
                }))
                .unwrap()
            };
            order.cancel_requested = true;
            assert!(
                order
                    .update(update("CANCELED", "CANCELED"), &output, &mut position)
                    .is_err()
            );
            assert_eq!(position, 0.0);
            assert!(
                !order
                    .update(update("PARTIALLY_FILLED", "TRADE"), &output, &mut position)
                    .unwrap()
            );
            assert!(
                !order
                    .update(update("PARTIALLY_FILLED", "TRADE"), &output, &mut position)
                    .unwrap()
            );
            assert!(
                order
                    .update(update("CANCELED", "CANCELED"), &output, &mut position)
                    .unwrap()
            );
            assert_eq!(position, 0.5);
            ready.send(()).unwrap();
        })
        .unwrap();
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let events = venue.poll_with_timing();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0].event,
            OrderEvent::Filled {
                quantity: 0.5,
                fee_quote: 0.001,
                ..
            }
        ));
        assert_eq!(events[0].timing.venue_ts, Some(1_234_000_000));
        assert!(matches!(events[1].event, OrderEvent::CancelAccepted { .. }));
    }
}
