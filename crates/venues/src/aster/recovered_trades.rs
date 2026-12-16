//! Reconstruct missing private events only from an exact terminal order ledger.
use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::aster) struct Trade {
    symbol: String,
    order_id: u64,
    id: u64,
    time: u64,
    side: String,
    position_side: String,
    price: String,
    qty: String,
    maker: bool,
    commission: String,
    commission_asset: String,
}

impl Order {
    pub(in crate::aster) fn cumulative(&self) -> f64 {
        self.filled
    }

    pub(in crate::aster) fn missing_trades(
        &self,
        symbol: &str,
        client: &str,
        mut rows: Vec<Trade>,
        total: f64,
        filled: bool,
    ) -> Result<Vec<StreamOrder>, String> {
        if !self.cancel_requested
            || self.recovering
            || self.next_amend.is_some()
            || !self.deferred.is_empty()
            || total > self.request.quantity + 1e-9
            || filled != ((total - self.request.quantity).abs() <= 1e-9)
        {
            return Err("Aster ambiguous terminal trade recovery".into());
        }
        rows.sort_by_key(|t| (t.time, t.id));
        let mut ids = HashSet::new();
        let mut known = 0.;
        let mut cumulative = self.filled;
        let mut events = Vec::new();
        // Validate the entire batch before emitting any event. A GTX maker
        // trade must match the acknowledged price, even during an amend.
        for t in rows {
            let qty = number(&t.qty)?;
            if t.symbol != symbol
                || t.order_id != self.venue_id
                || t.id == 0
                || t.time == 0
                || !ids.insert(t.id)
                || t.side != side_name(self.request.side)
                || t.position_side != "BOTH"
                || !t.maker
                || qty <= 0.
                || (number(&t.price)? - self.request.price).abs() > 1e-9
                || t.commission_asset != "USDT"
                || number(&t.commission)? != 0.
            {
                return Err("Aster unverifiable trade detail during recovery".into());
            }
            if self.fills.contains(&t.id) {
                known += qty;
                continue;
            }
            cumulative += qty;
            events.push(StreamOrder {
                symbol: t.symbol,
                client_id: client.into(),
                side: t.side,
                order_id: t.order_id,
                status: "PARTIALLY_FILLED".into(),
                execution: "TRADE".into(),
                cumulative: cumulative.to_string(),
                time_ms: t.time,
                trade_id: t.id,
                last_size: t.qty,
                last_price: t.price,
                fee: t.commission,
                fee_asset: Some(t.commission_asset),
                maker: t.maker,
            });
        }
        if !self.fills.is_subset(&ids)
            || (known - self.filled).abs() > 1e-9
            || (cumulative - total).abs() > 1e-9
            || events.is_empty()
        {
            return Err("Aster terminal trade ledger incomplete".into());
        }
        if filled {
            events.last_mut().unwrap().status = "FILLED".into();
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::WorkerVenue;
    use monte_core::{ActorId, InstrumentId, OrderType, TimeInForce};
    use serde_json::json;
    use std::sync::mpsc;

    #[test]
    fn ledger_checks_every_row_before_replaying_only_missing_fills() {
        let (commands, _) = mpsc::sync_channel(1);
        let (ready, finished) = mpsc::sync_channel(1);
        let venue = WorkerVenue::spawn("Aster", "aster-ledger", commands, move |output| {
            let mut order = Order::new(
                SubmitOrderRequest {
                    timestamp: 1,
                    internal_order_id: InternalOrderId::from("test"),
                    actor_id: ActorId::from("Quoter:test"),
                    instrument: InstrumentId::from("ASTER.TESTUSDTP"),
                    side: Side::Sell,
                    order_type: OrderType::Limit,
                    time_in_force: TimeInForce::Gtc,
                    price: 1.,
                    quantity: 2.,
                    post_only: true,
                    reference_price: None,
                },
                123,
            );
            order.cancel_requested = true;
            let row = |id| {
                serde_json::from_value::<Trade>(json!({
                    "orderId":123,"symbol":"TESTUSDT","id":id,"time":1234,"side":"SELL",
                    "positionSide":"BOTH","qty":"1","price":"1","maker":true,
                    "commission":"0","commissionAsset":"USDT"
                }))
                .unwrap()
            };
            let verify = |o: &Order, rows| o.missing_trades("TESTUSDT", "test", rows, 2., true);
            let mut wrong = row(2);
            wrong.order_id += 1;
            assert!(verify(&order, vec![row(1), wrong]).is_err());
            assert!(verify(&order, vec![row(1), row(1)]).is_err());
            assert!(verify(&order, vec![row(1)]).is_err());
            let mut position = 0.;
            let partial = order
                .missing_trades("TESTUSDT", "test", vec![row(1)], 1., false)
                .unwrap()
                .pop()
                .unwrap();
            assert!(!order.update(partial, &output, &mut position).unwrap());
            let mut remaining = verify(&order, vec![row(2), row(1)]).unwrap();
            assert_eq!(remaining.len(), 1);
            assert!(
                order
                    .update(remaining.pop().unwrap(), &output, &mut position)
                    .unwrap()
            );
            assert_eq!(position, -2.);
            assert!(verify(&order, vec![row(1), row(2)]).is_err());
            ready.send(()).unwrap();
        })
        .unwrap();
        finished
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        drop(venue);
    }
}
