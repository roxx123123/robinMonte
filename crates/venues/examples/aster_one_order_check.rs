use monte_core::{ActorId, InstrumentId, InternalOrderId, OrderType, Side, TimeInForce};
use monte_execution::{CancelOrderRequest, ExecutionLimits, ExecutionVenue, GuardedExecutionVenue, OrderEvent, SubmitOrderRequest};
use monte_venues::aster::{AsterLiveConfig, CHAIN_ID, PRIVATE_WS_URL, REST_URL, check_perp_account, connect_aster_live_venue};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let user = std::env::var("ASTER_USER")?;
    let signer = std::env::var("ASTER_SIGNER")?;
    let private_key = std::env::var("ASTER_SIGNER_PRIVATE_KEY")?;
    let symbol = "LTCUSDT";
    let instrument = InstrumentId::from("ASTER.LTCUSDTP");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let read = || runtime.block_on(check_perp_account(&user, &signer, &private_key, symbol));
    let initial = read()?;
    if initial.working_orders != 0 || initial.position != 0.0 { return Err("approved test requires a flat LTC position with no orders".into()); }
    let market = reqwest::blocking::Client::builder().timeout(Duration::from_secs(4)).build()?;
    let (worker, definition) = connect_aster_live_venue(AsterLiveConfig {
        instrument: instrument.clone(), symbol: symbol.to_owned(), tick_size: 0.01,
        rest_url: REST_URL.into(), stream_url: PRIVATE_WS_URL.into(), chain_id: CHAIN_ID,
        user: user.clone(), signer: signer.clone(), private_key: private_key.clone(),
    })?;
    let book: serde_json::Value = market.get(format!("{REST_URL}/fapi/v3/ticker/bookTicker"))
        .query(&[("symbol", symbol)]).send()?.error_for_status()?.json()?;
    let bid: f64 = book["bidPrice"].as_str().ok_or("Aster bid missing")?.parse()?;
    let ask: f64 = book["askPrice"].as_str().ok_or("Aster ask missing")?.parse()?;
    if !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || bid >= ask { return Err("invalid Aster best bid/ask".into()); }
    let tick: f64 = definition.tick_size.parse()?;
    let step: f64 = definition.step_size.parse()?;
    let min: f64 = definition.min_notional.as_deref().ok_or("Aster minimum notional missing")?.parse()?;
    let min_qty: f64 = definition.min_qty.as_deref().ok_or("Aster minimum quantity missing")?.parse()?;
    let price = ((bid * 0.92 / tick).floor() * tick * 100.0).round() / 100.0;
    let size = ((min_qty.max((min + 0.01) / price) / step).ceil() * step * 100_000_000.0).round() / 100_000_000.0;
    if !price.is_finite() || !size.is_finite() || price >= bid || size * price < min || size * ask > 6.0 {
        return Err("cannot form the approved 6 USDT post-only test order at current prices".into());
    }
    let caps = ExecutionLimits { max_base_quantity: Some(size), max_quote_notional: Some(6.0) };
    let mut venue = GuardedExecutionVenue::new(worker, "Aster", caps);
    let actor_id = ActorId::from("Quoter:preflight");
    let internal_order_id = InternalOrderId::from("aster-preflight-buy");
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    println!("Approved order: buy {size} LTC at {price}; {:.4} USDT at quote price.", price * size);
    venue.submit(SubmitOrderRequest {
        timestamp: now(), actor_id: actor_id.clone(), instrument: instrument.clone(),
        internal_order_id: internal_order_id.clone(), side: Side::Buy, order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc, price, quantity: size, post_only: true, reference_price: Some(ask),
    })?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut accepted, mut canceled, mut observed_fill) = (false, false, false);
    let mut rejection = None;
    while Instant::now() < deadline && !canceled && rejection.is_none() {
        for event in venue.poll() {
            match event {
                OrderEvent::Accepted { venue_order_id, .. } => {
                    accepted = true;
                    if let Err(error) = venue.cancel(CancelOrderRequest {
                        timestamp: now(), actor_id: actor_id.clone(), instrument: instrument.clone(),
                        internal_order_id: internal_order_id.clone(), side: Side::Buy, venue_order_id: Some(venue_order_id),
                    }) { rejection = Some(format!("cancel enqueue failed: {error}")); }
                }
                OrderEvent::Filled { quantity, price, left_book, .. } => {
                    observed_fill = true;
                    println!("FILL {quantity} LTC at {price}");
                    if left_book { rejection = Some("order fully filled before cancellation".into()); }
                }
                OrderEvent::CancelAccepted { .. } => canceled = true,
                OrderEvent::Rejected { reason, .. } | OrderEvent::CancelRejected { reason, .. } => rejection = Some(reason.to_string()),
                _ => (),
            }
        }
        if let Err(error) = venue.check_health() { rejection = Some(error.to_string()); }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(venue);
    let final_state = read()?;
    println!("Accepted: {accepted}. Private cancel acknowledgment: {canceled}. Open orders: {}. Position: {} LTC.",
        final_state.working_orders, final_state.position);
    if observed_fill || final_state.position != initial.position { return Err("test stopped after an unexpected fill; position retained".into()); }
    if let Some(reason) = rejection { return Err(reason.into()); }
    if !accepted || !canceled || final_state.working_orders != 0 { return Err("submit, cancel and cleanup were not all verified".into()); }
    Ok(())
}
