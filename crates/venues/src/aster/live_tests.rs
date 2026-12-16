use super::*;
use crate::evm::{hex::hex_data, signer::EvmLocalSigner};
use monte_core::ActorId;
use monte_execution::{CancelOrderRequest, ExecutionVenue, SubmitOrderRequest};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::accept_async;

fn submit(id: &str) -> SubmitOrderRequest {
    SubmitOrderRequest {
        timestamp: 1,
        internal_order_id: InternalOrderId::from(id),
        actor_id: ActorId::from("Quoter:test"),
        instrument: InstrumentId::from("ASTER.TESTUSDTP"),
        side: Side::Buy,
        order_type: OrderType::Limit,
        time_in_force: TimeInForce::Gtc,
        price: 99.0,
        quantity: 1.0,
        post_only: true,
        reference_price: None,
    }
}

async fn request(listener: &TcpListener) -> (TcpStream, String, String) {
    let mut stream = listener.accept().await.unwrap().0;
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        header.push(stream.read_u8().await.unwrap());
    }
    let header = String::from_utf8(header).unwrap();
    let length = header
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, value)| value.trim().parse().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    (
        stream,
        header.lines().next().unwrap().into(),
        String::from_utf8(body).unwrap(),
    )
}

async fn reply(mut stream: TcpStream, status: &str, value: Value) {
    let body = value.to_string();
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

fn form_value<'a>(form: &'a str, key: &str) -> &'a str {
    form.split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
        .unwrap()
}

#[test]
fn only_a_definitive_last_reject_releases_pending_cancel() {
    let mut order = Order::new(submit("old"), 7);
    order.begin_cancel();
    order.begin_cancel();
    assert!(!order.finish_cancel(false));
    assert!(order.cancel_requested);
    assert!(order.finish_cancel(false));
    assert!(!order.cancel_requested);

    order.begin_cancel();
    order.begin_cancel();
    assert!(!order.finish_cancel(true));
    assert!(!order.finish_cancel(false));
    assert!(order.cancel_requested);
}

async fn test_session(parent_quantity: f64) -> (
    TcpListener,
    TcpListener,
    WorkerVenue,
    tokio::sync::oneshot::Sender<()>,
) {
    let mut parent = submit("old");
    parent.quantity = parent_quantity;
    session_with_parent(parent, -2., true, "0.01", "100").await
}

async fn session_with_parent(
    parent: SubmitOrderRequest,
    position: f64,
    reduce_only: bool,
    tick: &str,
    minimum: &str,
) -> (
    TcpListener,
    TcpListener,
    WorkerVenue,
    tokio::sync::oneshot::Sender<()>,
) {
    session_with_gate(parent,position,reduce_only,tick,minimum,None).await
}

async fn session_with_gate(
    parent: SubmitOrderRequest,
    position: f64,
    reduce_only: bool,
    tick: &str,
    minimum: &str,
    gate: Option<super::super::budget::Gate>,
) -> (
    TcpListener,
    TcpListener,
    WorkerVenue,
    tokio::sync::oneshot::Sender<()>,
) {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rest_url = format!("http://{}", http.local_addr().unwrap());
    let stream_url = format!("ws://{}", socket.local_addr().unwrap());
    let key = hex_data([1; 32]);
    let agent = hex_data(
        EvmLocalSigner::from_private_key_hex(&key)
            .unwrap()
            .address(),
    );
    let mut rest = Rest::new(
        &rest_url,
        Signer::new(&hex_data([2; 20]), &agent, &key, 1666).unwrap(),
    )
    .unwrap();
    rest.gate=gate;
    let units = OrderUnits::from_definition(&MarketDefinition {
        schema_version: 2,
        instrument: "ASTER.TESTUSDTP".into(),
        category: Category::Perp,
        symbol: "TESTUSDT".into(),
        base: "TEST".into(),
        quote: "USDT".into(),
        tick_size: tick.into(),
        step_size: "1".into(),
        min_qty: None,
        min_notional: Some(minimum.into()),
    })
    .unwrap();
    let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
    let (start, wait) = tokio::sync::oneshot::channel();
    let venue = WorkerVenue::spawn(VENUE, "aster-test", commands, move |output| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut session = Session {
                rest: Arc::new(rest),
                symbol: "TESTUSDT".into(),
                instrument: InstrumentId::from("ASTER.TESTUSDTP"),
                units,
                socket: Some(connect(&stream_url).await.unwrap()),
                stream_url,
                position,
                position_revision: 0,
                orders: BTreeMap::from([("old-client".into(), {
                    let mut order = Order::new(parent, 7);
                    order.reduce_only = reduce_only;
                    order
                })]),
                closed: ClosedOrders::default(),
                commands: receiver,
                output,
                timings: BTreeMap::new(),
                rate_limited_until: None,
            };
            wait.await.unwrap();
            // Anchor the first periodic GET five seconds after startup.
            // Order-only assertions must not race a wall-clock boundary.
            session.trade(0).await.unwrap();
        });
    })
    .unwrap();

    (http, socket, venue, start)
}

#[tokio::test]
async fn cancel_priority_and_private_fill_do_not_wait_for_rest_replies() {
    let (http, socket, mut venue, start) = test_session(1.0).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut ws = accept_async(socket.accept().await.unwrap().0)
            .await
            .unwrap();
        let cancel = CancelOrderRequest {
            timestamp: 2,
            internal_order_id: InternalOrderId::from("old"),
            venue_order_id: None,
            actor_id: ActorId::from("Quoter:test"),
            instrument: InstrumentId::from("ASTER.TESTUSDTP"),
            side: Side::Buy,
        };
        let mut opposite = submit("next");
        opposite.side = Side::Sell;
        opposite.quantity = 2.;
        venue.submit(opposite).unwrap();
        venue.cancel(cancel.clone()).unwrap();
        venue.cancel(cancel).unwrap();
        start.send(()).unwrap();

        let (first, first_line, first_form) = request(&http).await;
        let (next, next_line, next_form) = request(&http).await;
        assert!(first_line.starts_with("DELETE "));
        assert!(next_line.starts_with("POST "));
        assert_eq!(form_value(&next_form, "side"), "SELL");
        assert_eq!(form_value(&first_form, "origClientOrderId"), "old-client");
        ws.send(Message::Text(
            json!({"e": "ORDER_TRADE_UPDATE", "o": {
                "s": "TESTUSDT", "c": "old-client", "S": "BUY", "i": 7,
                "X": "FILLED", "x": "TRADE", "z": "1", "T": 1234,
                "t": 8, "l": "1", "L": "99", "n": "0", "m": true
            }})
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        loop {
            let events = venue.poll();
            if !events.is_empty() {
                assert!(matches!(events.as_slice(), [OrderEvent::Filled {
                    internal_order_id, quantity: 1.0, left_book: true, ..
                }] if internal_order_id.as_str() == "old"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        reply(
            next,
            "200 OK",
            json!({"symbol": "TESTUSDT",
            "clientOrderId": form_value(&next_form, "newClientOrderId"), "orderId": 9}),
        )
        .await;
        reply(first, "400 Bad Request", json!({"code": -2011})).await;
        let mut timings = Vec::new();
        let mut events = Vec::new();
        while timings.len() < 3 || events.is_empty() {
            timings.extend(venue.poll_action_lifecycle_timestamps());
            events.extend(venue.poll());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(matches!(events.as_slice(), [OrderEvent::Accepted {
            internal_order_id, ..
        }] if internal_order_id.as_str() == "next"));
        let cancels: Vec<_> = timings
            .iter()
            .filter(|timing| timing.internal_order_id.as_str() == "old")
            .collect();
        assert_eq!(cancels.len(), 2);
        assert_eq!(cancels[0].timing.request_sent, Some(true));
        assert_eq!(cancels[0].timing.request_id, Some(form_value(&first_form, "nonce").parse().unwrap()));
        assert_eq!(cancels[1].timing.request_sent, Some(false));
        assert_ne!(cancels[0].timing.request_id, cancels[1].timing.request_id);

        let mut entry = submit("entry");
        entry.side = Side::Sell;
        venue.submit(entry).unwrap();
        loop {
            let events = venue.poll();
            if !events.is_empty() {
                assert!(matches!(events.as_slice(), [OrderEvent::Rejected {
                    internal_order_id, reason: RejectReason::BelowMinimumValue(_), ..
                }] if internal_order_id.as_str() == "entry"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        let local = venue.poll_action_lifecycle_timestamps();
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].timing.request_sent, Some(false));
        assert!(local[0].timing.request_id.is_some());
        assert!(local[0].timing.send_start_ts.is_none());
        tokio::task::spawn_blocking(move || drop(venue))
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn pending_submit_only_holds_its_own_cancel() {
    let cancel = |id: &str| {
        WorkerCommand::Cancel(CancelOrderRequest {
            timestamp: 2,
            internal_order_id: InternalOrderId::from(id),
            venue_order_id: None,
            actor_id: ActorId::from("Quoter:test"),
            instrument: InstrumentId::from("ASTER.TESTUSDTP"),
            side: Side::Buy,
        })
    };
    let mut orders = BTreeMap::from([
        ("pending".to_string(), Order::new(submit("pending"), 0)),
        ("resting".to_string(), Order::new(submit("resting"), 7)),
    ]);
    let mut queue = VecDeque::from([cancel("pending"), cancel("resting")]);
    assert_eq!(command_index(&queue, 1, &orders), Some(1));
    queue.remove(1);
    assert_eq!(command_index(&queue, 1, &orders), None);
    queue.push_back(WorkerCommand::Submit(submit("other")));
    assert_eq!(command_index(&queue, 1, &orders), Some(1));
    assert_eq!(
        command_index(&queue, MAX_REST_IN_FLIGHT - CANCEL_RESERVE, &orders),
        None
    );
    orders.get_mut("pending").unwrap().venue_id = 8;
    assert_eq!(
        command_index(&queue, MAX_REST_IN_FLIGHT - 1, &orders),
        Some(0)
    );
    assert_eq!(command_index(&queue, MAX_REST_IN_FLIGHT, &orders), None);
}

fn amend() -> monte_execution::ReplaceOrderRequest {
    let mut next = submit("child");
    next.price = 98.0;
    monte_execution::ReplaceOrderRequest {
        cancel: CancelOrderRequest {
            timestamp: 2,
            internal_order_id: InternalOrderId::from("old"),
            venue_order_id: None,
            actor_id: next.actor_id.clone(),
            instrument: next.instrument.clone(),
            side: next.side,
        },
        submit: next,
    }
}

#[tokio::test]
async fn amend_is_confirmed_by_the_stream_and_a_fill_goes_to_the_right_order() {
    for case in [
        "stream_first",
        "rest_first",
        "filled_first",
        "refused",
        "increase",
        "decrease",
        "reduce_only_change",
    ] {
        tokio::time::timeout(Duration::from_secs(4), async {
            let (http, socket, mut venue, start) = test_session(if case == "decrease" { 2.0 } else { 1.0 }).await;
            let mut ws = accept_async(socket.accept().await.unwrap().0).await.unwrap();
            let mut change = amend();
            change.submit.quantity = match case {
                "increase" => 2.0,
                "reduce_only_change" => 3.0,
                _ => 1.0,
            };
            let size = if case == "increase" { "2" } else { "1" };
            venue.replace(change).unwrap();
            start.send(()).unwrap();
            let (stream, line, body) = request(&http).await;
            if case == "reduce_only_change" {
                assert!(line.starts_with("DELETE "));
                assert_eq!(form_value(&body, "origClientOrderId"), "old-client");
            } else {
                assert!(line.starts_with("PUT /fapi/v3/order "));
                assert_eq!(form_value(&body, "orderId"), "7");
                assert_eq!(form_value(&body, "quantity"), size);
                assert_eq!(form_value(&body, "price").parse::<f64>().unwrap(), 98.0);
            }
            let ack = json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"});
            let event = |x, status, qty, price| Message::Text(json!({
                "e":"ORDER_TRADE_UPDATE","o":{
                    "s":"TESTUSDT","c":"old-client","i":7,"S":"BUY","x":x,"X":status,
                    "p":price,"q":size,"f":"GTX","z":qty,"T":1234,"t":3,"L":price,"l":qty,"m":true
                }
            }).to_string().into());
            let mut stream = Some(stream);
            if case == "refused" {
                reply(stream.take().unwrap(), "400 Bad Request", json!({"code":-5022})).await;
            } else if case == "reduce_only_change" {
                ws.send(event("CANCELED", "CANCELED", "0", "99")).await.unwrap();
            } else if case == "filled_first" {
                ws.send(event("TRADE", "FILLED", "1", "99")).await.unwrap();
            } else {
                if case == "rest_first" {
                    reply(stream.take().unwrap(), "200 OK", ack.clone()).await;
                    while venue.poll_action_lifecycle_timestamps().is_empty() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    assert!(venue.poll().is_empty());
                }
                ws.send(event("AMENDMENT", "NEW", "0", "98")).await.unwrap();
                ws.send(event("TRADE", "FILLED", size, "98")).await.unwrap();
            }
            let mut events = Vec::new();
            while events.len() < if matches!(case, "refused" | "reduce_only_change" | "filled_first") { 2 } else { 3 } {
                events.extend(venue.poll());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            match case {
                "refused" => assert!(matches!(&events[..], [OrderEvent::CancelRejected { .. }, OrderEvent::Rejected { .. }])),
                "reduce_only_change" => assert!(matches!(&events[..], [OrderEvent::CancelAccepted { .. }, OrderEvent::Rejected { .. }])),
                "filled_first" => assert!(matches!(&events[..], [OrderEvent::Filled {internal_order_id, ..}, OrderEvent::Rejected {..}] if internal_order_id.as_str()=="old")),
                _ => assert!(matches!(&events[..], [OrderEvent::CancelAccepted {..}, OrderEvent::Accepted {..}, OrderEvent::Filled {internal_order_id, ..}] if internal_order_id.as_str()=="child")),
            }
            if let Some(stream) = stream {
                reply(stream, "200 OK", ack).await;
                while venue.poll_action_lifecycle_timestamps().is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                assert!(venue.poll().is_empty());
            }
            tokio::task::spawn_blocking(move || drop(venue)).await.unwrap();
        }).await.unwrap();
    }
}

#[tokio::test]
async fn parallel_amends_preserve_stream_order_and_settle_rejections() {
    for case in ["late_refusal", "reversed", "rest_late", "first_refused", "second_refused", "both_refused", "filled"] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (http, socket, mut venue, start) = test_session(1.0).await;
            let mut ws = accept_async(socket.accept().await.unwrap().0).await.unwrap();
            let head = amend();
            let mut tail = amend();
            tail.cancel.internal_order_id = head.submit.internal_order_id.clone();
            tail.submit.internal_order_id = InternalOrderId::from("last");
            tail.submit.price = 97.0;
            tail.submit.quantity = 1.0;
            venue.replace(head).unwrap();
            venue.replace(tail).unwrap();
            start.send(()).unwrap();
            let mut reqs = Vec::new();
            for _ in 0..2 {
                let (stream, line, body) = request(&http).await;
                assert!(line.starts_with("PUT "));
                assert_eq!(form_value(&body,"orderId"),"7");
                reqs.push((form_value(&body,"price").parse::<u64>().unwrap(),stream));
            }
            reqs.sort_by_key(|r| r.0);
            let [(97, last), (98, first)]: [_; 2] = reqs.try_into().ok().unwrap() else {panic!()};
            let respond = |stream, refusal| async move {
                if refusal {
                    reply(stream,"400 Bad Request",json!({"code":-5022})).await;
                } else {
                    reply(stream,"200 OK",json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"})).await;
                }
            };
            let event = |price,size,fill:bool| Message::Text(json!({
                "e":"ORDER_TRADE_UPDATE","o":{
                    "s":"TESTUSDT","c":"old-client","i":7,"S":"BUY",
                    "x":if fill {"TRADE"} else {"AMENDMENT"},
                    "X":if fill {"FILLED"} else {"NEW"},
                    "p":price,"q":size,"f":"GTX","z":if fill {size} else {"0"},
                    "T":1234,"t":3,"L":price,"l":size,"m":true
                }
            }).to_string().into());
            let mut pair = Some((last,first));
            if !matches!(case,"rest_late"|"filled"|"late_refusal") {
                let (last,first) = pair.take().unwrap();
                respond(last,matches!(case,"second_refused"|"both_refused")).await;
                respond(first,matches!(case,"first_refused"|"both_refused")).await;
                let mut replies = 0;
                while replies < 2 {
                    replies += venue.poll_action_lifecycle_timestamps().len();
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            if case=="filled" {
                ws.send(event("99","1",true)).await.unwrap();
            } else if case!="both_refused" {
                if !matches!(case,"first_refused"|"late_refusal") {
                    ws.send(event("98","1",false)).await.unwrap();
                }
                if case!="second_refused" {
                    ws.send(event("97","1",false)).await.unwrap();
                    ws.send(event("97","1",true)).await.unwrap();
                } else {
                    ws.send(event("98","1",true)).await.unwrap();
                }
            }
            if case=="late_refusal" {
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert!(venue.poll().is_empty());
                let (last,first)=pair.take().unwrap();
                respond(last,false).await;
                respond(first,true).await;
            }
            let count = match case {"filled"=>3, "both_refused"|"first_refused"|"late_refusal"=>4,_=>5};
            let mut events = vec![];
            while events.len()<count {
                events.extend(venue.poll());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            if case=="both_refused" {
                assert_eq!(events.iter().filter(|e| matches!(e,OrderEvent::Rejected {..})).count(),2);
            } else {
                let expected = match case {"filled"=>"old","second_refused"=>"child",_=>"last"};
                assert!(events.iter().any(|e| matches!(e, OrderEvent::Filled{internal_order_id,..} if internal_order_id.as_str()==expected)), "{case} {events:?}");
            }
            if let Some((last,first)) = pair {
                respond(last,false).await;
                respond(first,false).await;
                tokio::time::sleep(Duration::from_millis(15)).await;
                assert!(venue.poll().is_empty());
            }
            tokio::task::spawn_blocking(move || drop(venue)).await.unwrap();
        }).await.unwrap_or_else(|_| panic!("{case}"));
    }
}

// BEGIN DIRECTION TEST
async fn direction_session(
    parent_quantity: f64,
    done: tokio::sync::oneshot::Sender<()>,
) -> (
    TcpListener,
    TcpListener,
    WorkerVenue,
    tokio::sync::oneshot::Sender<()>,
) {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rest_url = format!("http://{}", http.local_addr().unwrap());
    let stream_url = format!("ws://{}", socket.local_addr().unwrap());
    let key = hex_data([1; 32]);
    let agent = hex_data(
        EvmLocalSigner::from_private_key_hex(&key)
            .unwrap()
            .address(),
    );
    let rest = Rest::new(
        &rest_url,
        Signer::new(&hex_data([2; 20]), &agent, &key, 1666).unwrap(),
    )
    .unwrap();
    let units = OrderUnits::from_definition(&MarketDefinition {
        schema_version: 2,
        instrument: "ASTER.TESTUSDTP".into(),
        category: Category::Perp,
        symbol: "TESTUSDT".into(),
        base: "TEST".into(),
        quote: "USDT".into(),
        tick_size: "0.01".into(),
        step_size: "1".into(),
        min_qty: None,
        min_notional: Some("100".into()),
    })
    .unwrap();
    let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
    let (start, wait) = tokio::sync::oneshot::channel();
    let venue = WorkerVenue::spawn(VENUE, "aster-test", commands, move |output| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut session = Session {
                rest: Arc::new(rest),
                symbol: "TESTUSDT".into(),
                instrument: InstrumentId::from("ASTER.TESTUSDTP"),
                units,
                socket: Some(connect(&stream_url).await.unwrap()),
                stream_url,
                position: -2.0,
                position_revision: 0,
                orders: BTreeMap::from([("old-client".into(), {
                    let mut order = Order::new(submit("old"), 7);
                    order.request.quantity = parent_quantity;
                    order.reduce_only = true;
                    order
                })]),
                closed: ClosedOrders::default(),
                commands: receiver,
                output,
                timings: BTreeMap::new(),
                rate_limited_until: None,
            };
            wait.await.unwrap();
            run_cases(&mut session);
            done.send(()).unwrap();
        });
    })
    .unwrap();

    (http, socket, venue, start)
}
#[tokio::test]
async fn direction_permutations() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (_http, socket, venue, start) = direction_session(1., tx).await;
    let _ws = accept_async(socket.accept().await.unwrap().0)
        .await
        .unwrap();
    start.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .unwrap()
        .unwrap();
    tokio::task::spawn_blocking(move || drop(venue))
        .await
        .unwrap();
}

// Each case has two PUT successes and two matching private AMENDMENTs.
// 0,1 = REST replies for head,tail. 2,3 = WS updates for head,tail.
fn run_cases(s: &mut Session) {
    // Never infer a missing trade from an amend confirmation.
    s.orders.get_mut("old-client").unwrap().amend = Some(amend());
    let unreported = json!({"e":"ORDER_TRADE_UPDATE","o":{
        "s":"TESTUSDT","c":"old-client","i":7,"S":"BUY","x":"AMENDMENT",
        "X":"PARTIALLY_FILLED","z":"0.5","p":"98","q":"1","f":"GTX","T":1234
    }});
    assert_eq!(s.on_stream(&unreported.to_string()).unwrap_err(),
        "Aster amendment has unexplained execution");
    assert!(s.orders["old-client"].amend.is_some());
    assert_eq!(s.position, -2.);

    for (status, filled, ok) in [
        ("NEW", "0", true),
        ("CANCELED", "0.5", false),
        ("CANCELED", "0", true),
    ] {
        pair(s, Side::Buy, true, [0, 1, 3, 2]).unwrap();
        let status_result = s.on_rest_result(RestResult::Reconcile(
            "old-client".into(),
            Ok(OrderStatusReply {
                order: OrderReply {
                    symbol: "TESTUSDT".into(),
                    client_order_id: "old-client".into(),
                    order_id: 7,
                    update_time: None,
                },
                status: status.into(),
                executed_qty: filled.into(),
                trades: vec![],
            }),
        ));
        assert_eq!(status_result.is_ok(), ok);
        assert_eq!(s.orders.contains_key("old-client"), !ok || status == "NEW");
        if status == "NEW" {
            assert!(s.orders["old-client"].retry_cancel);
            assert!(s.recovery_cancel().unwrap().is_some());
            assert!(s.recovery_cancel().unwrap().is_none());
        }
    }
    for side in [Side::Buy, Side::Sell] {
        for outward in [true, false] {
            let mut counts = [0; 2];
            for a in 0..4 {
                for b in 0..4 {
                    for c in 0..4 {
                        for d in 0..4 {
                            if a == b || a == c || a == d || b == c || b == d || c == d {
                                continue;
                            }
                            let perm = [a, b, c, d];
                            let reversed = perm.iter().find(|&&v| v >= 2) == Some(&3);
                            pair(s, side, outward, perm).unwrap();
                            let o = &s.orders["old-client"];
                            assert_eq!(o.recovering, reversed);
                            assert_eq!(o.puts, 0);
                            assert!(o.deferred.is_empty());
                            if reversed {
                                assert!(
                                    o.cancel_requested
                                        && o.amend.is_some()
                                        && o.next_amend.is_some()
                                );
                                assert!(s.recovery_cancel().unwrap().is_some());
                                assert!(s.recovery_cancel().unwrap().is_none());
                                s.on_rest_result(RestResult::RecoveryCancel(
                                    "old-client".into(),
                                    Ok(OrderReply {
                                        symbol: "TESTUSDT".into(),
                                        client_order_id: "old-client".into(),
                                        order_id: 7,
                                        update_time: None,
                                    }),
                                    None,
                                ))
                                .unwrap();
                                assert!(s.orders.contains_key("old-client"));
                                let frame = json!({"e":"ORDER_TRADE_UPDATE","o":{"s":"TESTUSDT","c":"old-client","i":7,
                        "S":if side==Side::Buy{"BUY"}else{"SELL"},"x":"CANCELED","X":"CANCELED","z":"0","T":1235}});
                                s.on_stream(&frame.to_string()).unwrap();
                                assert!(!s.orders.contains_key("old-client"));
                                for id in ["old", "child", "last"] {
                                    assert!(s.closed.has_internal(&id.into()));
                                }
                            }
                            counts[usize::from(reversed)] += 1;
                        }
                    }
                }
            }
            println!("matrix {side:?} outward={outward} [ordered,cancel_confirmed]={counts:?}");
            assert_eq!(counts, [12, 12]);
        }
    }
}
fn pair(s: &mut Session, side: Side, outward: bool, perm: [usize; 4]) -> Result<(), String> {
    s.closed = ClosedOrders::default();
    let mut old = submit("old");
    old.side = side;
    let mut order = Order::new(old, 7);
    let sign = if (side == Side::Sell) == outward {
        1.
    } else {
        -1.
    };
    let mut first = amend();
    first.submit.side = side;
    first.cancel.side = side;
    first.submit.price = 99. + sign;
    let mut last = first.clone();
    last.cancel.internal_order_id = first.submit.internal_order_id.clone();
    last.submit.internal_order_id = InternalOrderId::from("last");
    last.submit.price = 99. + 2. * sign;
    order.amend = Some(first.clone());
    order.next_amend = Some(last.clone());
    order.puts = 2;
    s.orders.insert("old-client".into(), order);
    for i in perm {
        let change = if i % 2 == 0 {
            first.clone()
        } else {
            last.clone()
        };
        if i < 2 {
            s.on_rest_result(RestResult::Order {
                command: WorkerCommand::Replace(change),
                client: "old-client".into(),
                nonce: i as u64 + 1,
                timing: Default::default(),
                put: true,
                result: Ok(OrderReply {
                    symbol: "TESTUSDT".into(),
                    client_order_id: "old-client".into(),
                    order_id: 7,
                    update_time: Some(1234),
                }),
            })?;
        } else {
            let frame = json!({"e":"ORDER_TRADE_UPDATE","o":{"s":"TESTUSDT","c":"old-client","i":7,
            "S":if side==Side::Buy{"BUY"}else{"SELL"},"x":"AMENDMENT","X":"NEW",
            "p":change.submit.price.to_string(),"q":"1","f":"GTX","z":"0","T":1234,"t":3,"L":"0","l":"0","m":true}});
            s.on_stream(&frame.to_string())?;
        }
    }
    let o = &s.orders["old-client"];
    if o.recovering {
        return Ok(());
    }
    assert_eq!(o.request.price, last.submit.price);
    assert!(o.amend.is_none() && o.next_amend.is_none() && o.puts == 0 && o.deferred.is_empty());
    Ok(())
}

#[tokio::test]
async fn reverse_recovery_on_loopback() {
    for case in ["delayed_rest", "terminal", "partial_fill"] {
        tokio::time::timeout(Duration::from_secs(4), async {
            let (http, socket, mut venue, start) = test_session(1.).await;
            let mut ws = accept_async(socket.accept().await.unwrap().0)
                .await
                .unwrap();
            let head = amend();
            let mut tail = head.clone();
            tail.cancel.internal_order_id = head.submit.internal_order_id.clone();
            tail.submit.internal_order_id = InternalOrderId::from("last");
            tail.submit.price = 97.;
            venue.replace(head).unwrap();
            venue.replace(tail).unwrap();
            start.send(()).unwrap();
            let mut puts = vec![];
            for _ in 0..2 {
                let (stream, line, _) = request(&http).await;
                assert!(line.starts_with("PUT "));
                puts.push(stream);
            }
            let ack = json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"});
            if case != "delayed_rest" {
                for stream in puts.drain(..) {
                    reply(stream, "200 OK", ack.clone()).await;
                }
            }
            let frame = |x, status, p, z| {
                Message::Text(
                    json!({"e":"ORDER_TRADE_UPDATE","o":{
                        "s":"TESTUSDT","c":"old-client","i":7,"S":"BUY","x":x,"X":status,
                        "p":p,"q":"1","f":"GTX","z":z,"T":1234,"t":82,"l":"0.25","L":p,"m":true
                    }})
                    .to_string()
                    .into(),
                )
            };
            ws.send(frame("AMENDMENT", "NEW", "97", "0")).await.unwrap();
            ws.send(frame("AMENDMENT", "NEW", "98", "0")).await.unwrap();
            let (delete, line, body) = request(&http).await;
            assert!(
                line.starts_with("DELETE ") && form_value(&body, "orderId") == "7",
                "{line}"
            );
            for stream in puts {
                reply(stream, "200 OK", ack.clone()).await;
            }
            reply(delete, "200 OK", ack.clone()).await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            assert!(venue.poll().is_empty());
            let mut cumulative = "0";
            if case == "partial_fill" {
                cumulative = "0.25";
                for _ in 0..2 {
                    ws.send(frame("TRADE", "PARTIALLY_FILLED", "98", cumulative))
                        .await
                        .unwrap();
                }
            }
            ws.send(frame("CANCELED", "CANCELED", "98", cumulative))
                .await
                .unwrap();
            let mut events = vec![];
            while events.len() < if case == "partial_fill" { 4 } else { 3 } {
                events.extend(venue.poll());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, OrderEvent::CancelAccepted { .. }))
                    .count(),
                1
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, OrderEvent::Rejected { .. }))
                    .count(),
                2
            );
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, OrderEvent::Accepted { .. }))
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e,OrderEvent::Filled{quantity,..} if *quantity==0.25))
                    .count(),
                usize::from(case == "partial_fill")
            );
            tokio::task::spawn_blocking(move || drop(venue))
                .await
                .unwrap();
        })
        .await
        .unwrap_or_else(|_| panic!("{case}"));
    }
}

#[tokio::test]
async fn emergency_cancel_uses_stable_id_before_inward_put_reply() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (http, socket, mut venue, start) = test_session(1.).await;
        let mut ws = accept_async(socket.accept().await.unwrap().0).await.unwrap();
        let mut head = amend();
        head.submit.price = 100.;
        let mut stop = head.cancel.clone();
        stop.internal_order_id = head.submit.internal_order_id.clone();
        venue.replace(head).unwrap();
        start.send(()).unwrap();
        let (put, line, _) = request(&http).await;
        assert!(line.starts_with("PUT "));
        let cancel_decision = now_timestamp_ns();
        venue.cancel(stop).unwrap();
        let (delete, line, body) = request(&http).await;
        assert!(line.starts_with("DELETE "));
        assert_eq!(form_value(&body, "orderId"), "7");
        let ack = json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"});
        reply(delete, "200 OK", ack.clone()).await;
        tokio::time::sleep(Duration::from_millis(12)).await;
        let mut times = venue.poll_action_lifecycle_timestamps();
        reply(put, "200 OK", ack).await;
        while times.len() < 2 {
            times.extend(venue.poll_action_lifecycle_timestamps());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(times.len(), 2);
        assert!(times.iter().all(|r| r.internal_order_id.as_str() == "child"));
        let put_time = times[0].timing;
        let delete_time = times[1].timing;
        assert_ne!(put_time.request_id, delete_time.request_id);
        assert_eq!(put_time.request_sent, Some(true));
        assert_eq!(delete_time.request_sent, Some(true));
        assert!(put_time.send_start_ts.is_some_and(|t| t <= cancel_decision));
        assert!(delete_time.send_start_ts.is_some_and(|t| t >= cancel_decision));
        assert!(delete_time.send_done_ts.unwrap() <= put_time.send_done_ts.unwrap());
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(venue.poll().is_empty());
        for (x,status) in [("AMENDMENT","NEW"),("CANCELED","CANCELED")] {
            let msg = json!({"e":"ORDER_TRADE_UPDATE","o":{
                "s":"TESTUSDT","c":"old-client","i":7,"S":"BUY","x":x,"X":status,
                "p":"100","q":"1","f":"GTX","z":"0","T":1234}});
            ws.send(Message::Text(msg.to_string().into())).await.unwrap();
        }
        let mut events = vec![];
        while events.len() < 3 {
            events.extend(venue.poll());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(matches!(events.as_slice(), [
            OrderEvent::CancelAccepted { internal_order_id: old, .. },
            OrderEvent::Accepted { internal_order_id: new, .. },
            OrderEvent::CancelAccepted { internal_order_id: canceled, .. }
        ] if old.as_str() == "old" && new.as_str() == "child" && canceled == new));
        tokio::task::spawn_blocking(move || drop(venue)).await.unwrap();
    }).await.unwrap();
}

#[test]
fn venue_only_overlaps_strict_outward_steps_without_size_increase() {
    let mut order = Order::new(submit("old"), 7);
    let mut tail = submit("last");
    order.amend = Some(amend());
    order.puts = 1;
    for (p, q, expected) in [(97.,1.,true),(98.,1.,false),(99.,1.,false),(97.,2.,false)] {
        tail.price=p;
        tail.quantity=q;
        assert_eq!(order.permits_overlap(&tail), expected);
    }
    tail.quantity=1.;
    order.puts=2;
    assert!(!order.permits_overlap(&tail));
    order.puts=1;
    order.begin_cancel();
    assert!(!order.permits_overlap(&tail));
}

#[tokio::test]
async fn emergency_cancel_attributes_fills_to_the_last_confirmed_limit() {
    for side in [Side::Buy, Side::Sell] {
        for case in ["before_ack", "full", "partial_cancel"] {
            tokio::time::timeout(Duration::from_secs(5), check_emergency_fill(side, case))
                .await
                .unwrap();
        }
    }
}

async fn check_emergency_fill(side: Side, case: &str) {
    use monte_actors::OrderIntent;
    use monte_execution::{OrderManager, OrderRequest};
    let (old, new, direction) = if side == Side::Buy {
        (0.10294, 0.10296, "BUY")
    } else {
        (0.10296, 0.10294, "SELL")
    };
    let mut manager = OrderManager::new("Strategy:test");
    let actor_id = submit("old").actor_id;
    let instrument = submit("old").instrument;
    let intent = OrderIntent::SubmitLimit {
        actor_id: actor_id.clone(),
        instrument: instrument.clone(),
        side,
        price: old,
        quantity: 58.,
        post_only: true,
    };
    let OrderRequest::Submit(parent) = manager.apply_intents([intent], 1).unwrap().remove(0) else {
        panic!()
    };
    let parent_id = parent.internal_order_id.clone();
    manager
        .apply_order_event(OrderEvent::Accepted {
            timestamp: 2,
            internal_order_id: parent_id.clone(),
            venue_order_id: monte_core::VenueOrderId::from("7"),
            transaction_hash: None,
        })
        .unwrap();
    let intent = OrderIntent::AmendLimit {
        actor_id: actor_id.clone(),
        instrument: instrument.clone(),
        side,
        price: new,
        quantity: 58.,
    };
    let OrderRequest::Replace(change) = manager.apply_intents([intent], 3).unwrap().remove(0)
    else {
        panic!()
    };
    let child = change.submit.internal_order_id.clone();
    let intent = OrderIntent::CancelOrder {
        actor_id,
        instrument,
        internal_order_id: child.clone(),
    };
    let OrderRequest::Cancel(cancel) = manager.apply_intents([intent], 4).unwrap().remove(0) else {
        panic!()
    };
    let (http, socket, mut venue, start) =
        session_with_parent(parent, 0., false, "0.00001", "1").await;
    let mut ws = accept_async(socket.accept().await.unwrap().0)
        .await
        .unwrap();
    venue.replace(change).unwrap();
    start.send(()).unwrap();
    let (put, line, _) = request(&http).await;
    assert!(line.starts_with("PUT "));
    venue.cancel(cancel).unwrap();
    let (delete, line, _) = request(&http).await;
    assert!(line.starts_with("DELETE "));
    let ack = json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"});
    let mut put = Some(put);
    if case == "full" {
        reply(put.take().unwrap(), "200 OK", ack.clone()).await;
    }
    let mut frames = vec![];
    let (price, expected) = if case == "before_ack" {
        (old, parent_id)
    } else {
        frames.push(("AMENDMENT", "NEW", "0"));
        (new, child)
    };
    if case == "partial_cancel" {
        frames.push(("TRADE", "PARTIALLY_FILLED", "20"));
        frames.push(("CANCELED", "CANCELED", "20"));
    } else {
        frames.push(("TRADE", "FILLED", "58"));
    }
    for (execution, status, cumulative) in frames {
        let msg = json!({"e":"ORDER_TRADE_UPDATE","o":{
                        "s":"TESTUSDT","c":"old-client","i":7,"S":direction,"x":execution,"X":status,
                        "p":price.to_string(),"q":"58","f":"GTX","z":cumulative,"T":1234,
                        "t":7,"l":cumulative,"L":price.to_string(),"m":true}});
        ws.send(Message::Text(msg.to_string().into()))
            .await
            .unwrap();
    }
    let mut fills = 0;
    while manager.has_open_orders() {
        for event in venue.poll() {
            if let OrderEvent::Filled {
                internal_order_id,
                quantity,
                ..
            } = &event
            {
                assert_eq!(internal_order_id, &expected);
                assert_eq!(*quantity, if case == "partial_cancel" { 20. } else { 58. });
                fills += 1;
            }
            manager.apply_order_event(event).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(fills, 1);
    if let Some(put) = put {
        reply(put, "200 OK", ack.clone()).await;
    }
    if case == "partial_cancel" {
        reply(delete, "200 OK", ack).await;
    } else {
        reply(delete, "400 Bad Request", json!({"code":-2011})).await;
    }
    tokio::task::spawn_blocking(move || drop(venue))
        .await
        .unwrap();
}

#[tokio::test]
async fn partial_fill_before_amend_keeps_only_the_unfilled_size() {
    for side in [Side::Buy, Side::Sell] {
        for status in ["PARTIALLY_FILLED", "NEW"] {
            tokio::time::timeout(Duration::from_secs(4), partial_before_ack(side, status))
                .await
                .unwrap();
        }
    }
}

async fn partial_before_ack(side: Side, status: &str) {
    use monte_actors::OrderIntent;
    use monte_execution::{OrderManager, OrderRequest};
    let mut manager = OrderManager::new("Strategy:test");
    let actor_id = submit("old").actor_id;
    let instrument = submit("old").instrument;
    let new = if side == Side::Buy { 101.0 } else { 99.0 };
    let intent = OrderIntent::SubmitLimit {
        actor_id: actor_id.clone(),
        instrument: instrument.clone(),
        side,
        price: 100.,
        quantity: 58.,
        post_only: true,
    };
    let OrderRequest::Submit(parent) = manager.apply_intents([intent], 1).unwrap().remove(0) else {
        panic!()
    };
    let old = parent.internal_order_id.clone();
    manager
        .apply_order_event(OrderEvent::Accepted {
            timestamp: 2,
            internal_order_id: old.clone(),
            venue_order_id: monte_core::VenueOrderId::from("7"),
            transaction_hash: None,
        })
        .unwrap();
    let intent = OrderIntent::AmendLimit {
        actor_id,
        instrument,
        side,
        price: new,
        quantity: 59.,
    };
    let OrderRequest::Replace(change) = manager.apply_intents([intent], 3).unwrap().remove(0)
    else {
        panic!()
    };
    let child = change.submit.internal_order_id.clone();
    let (http, socket, mut venue, start) = session_with_parent(parent, 0., false, "1", "1").await;
    let mut ws = accept_async(socket.accept().await.unwrap().0)
        .await
        .unwrap();
    venue.replace(change).unwrap();
    start.send(()).unwrap();
    let (put, line, _) = request(&http).await;
    assert!(line.starts_with("PUT "));
    let frame = |x, state, price: f64, qty, cumulative, last, id| {
        Message::Text(
            json!({
                "e":"ORDER_TRADE_UPDATE","o":{
                    "s":"TESTUSDT","c":"old-client","i":7,"S":side_name(side),"x":x,"X":state,
                    "p":price.to_string(),"q":qty,"f":"GTX","z":cumulative,"T":1234,
                    "t":id,"l":last,"L":price.to_string(),"m":true}
            })
            .to_string()
            .into(),
        )
    };
    let partial = frame("TRADE", "PARTIALLY_FILLED", 100., "58", "20", "20", 7);
    ws.send(partial.clone()).await.unwrap();
    ws.send(partial).await.unwrap();
    ws.send(frame("AMENDMENT", status, new, "59", "20", "0", 0))
        .await
        .unwrap();
    let mut fills = vec![];
    let mut n = 0;
    for expected in [3, 4] {
        while n < expected {
            for event in venue.poll() {
                if let OrderEvent::Filled {
                    internal_order_id,
                    quantity,
                    ..
                } = &event
                {
                    fills.push((internal_order_id.clone(), *quantity));
                }
                manager.apply_order_event(event).unwrap();
                n += 1;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if expected == 3 {
            assert_eq!(manager.orders()[&child].remaining_quantity, 39.);
            ws.send(frame("TRADE", "FILLED", new, "59", "59", "39", 8))
                .await
                .unwrap();
        }
    }
    assert_eq!(fills, vec![(old, 20.), (child, 39.)]);
    assert!(!manager.has_open_orders());
    reply(
        put,
        "200 OK",
        json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"}),
    )
    .await;
    tokio::task::spawn_blocking(move || drop(venue))
        .await
        .unwrap();
}

#[tokio::test]
async fn non_json_position_throttle_cancels_then_reconciles_before_new_quotes() {
    let dir=std::env::temp_dir().join(format!("aster-flow-{}-{}",std::process::id(),now_timestamp_ns()));
    std::fs::create_dir(&dir).unwrap();
    let gate=super::super::budget::Gate(dir.join("gate"));
    let (http, socket, mut venue, start) = session_with_gate(submit("old"),-2.,true,"0.01","100",Some(gate)).await;
    tokio::time::timeout(Duration::from_secs(24), async {
        let mut ws = accept_async(socket.accept().await.unwrap().0).await.unwrap();
        start.send(()).unwrap();
        let event = |status: &str| Message::Text(json!({"e":"ORDER_TRADE_UPDATE","o":{
            "s":"TESTUSDT","c":"old-client","S":"BUY","i":7,
            "X":status,"x":status,"z":"0","T":1234
        }}).to_string().into());
        ws.send(event("NEW")).await.unwrap();
        let (mut query, line, _) = request(&http).await;
        assert!(line.starts_with("GET /fapi/v3/positionRisk?"));
        let started=Instant::now();
        query.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        let (cancel, line, form) = request(&http).await;
        assert!(line.starts_with("DELETE "));
        assert_eq!(form_value(&form, "orderId"), "7");
        assert!(started.elapsed()>=Duration::from_secs(1));
        let retry=Instant::now();
        // A throttled cleanup DELETE is retried on the same exchange order.
        reply(cancel, "429 Too Many Requests", json!({"code": -1003})).await;
        let (cancel, line, form) = request(&http).await;
        assert!(line.starts_with("DELETE "));
        assert_eq!(form_value(&form, "orderId"), "7");
        assert!(retry.elapsed()>=Duration::from_secs(2));
        let ack = json!({"symbol":"TESTUSDT","clientOrderId":"old-client","orderId":7});
        reply(cancel, "200 OK", ack).await;
        ws.send(event("CANCELED")).await.unwrap();
        venue.submit(submit("blocked")).unwrap();
        let (query, line, _) = request(&http).await;
        assert!(line.starts_with("GET /fapi/v3/positionRisk?"));
        let events = venue.poll();
        assert!(events.iter().any(|e| matches!(e, OrderEvent::Expired { .. })));
        assert!(events.iter().any(|e| matches!(e, OrderEvent::Rejected { reason: RejectReason::LocalDeferred(_), .. })));
        reply(query, "200 OK", json!([{"symbol":"TESTUSDT","positionSide":"BOTH","positionAmt":"-2"}])).await;
        let (open,line,_)=loop {
            let (stream,line,form)=request(&http).await;
            if !line.starts_with("GET /fapi/v3/positionRisk?"){break (stream,line,form)}
            reply(stream,"200 OK",json!([{"symbol":"TESTUSDT","positionSide":"BOTH","positionAmt":"-2"}])).await;
        };
        assert!(line.starts_with("GET /fapi/v3/openOrders?"));
        reply(open, "200 OK", json!([])).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        venue.submit(submit("fresh")).unwrap();
        let (post, line, form) = request(&http).await;
        assert!(line.starts_with("POST "));
        reply(post, "200 OK", json!({"symbol":"TESTUSDT","clientOrderId":form_value(&form,"newClientOrderId"),"orderId":8})).await;
        while venue.poll().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(venue);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }).await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn reset_reconnects_and_reconciles_without_replaying_quotes() {
    recover_private_stream(true).await;
}

#[tokio::test]
async fn missing_order_update_reconnects_and_reconciles() {
    recover_private_stream(false).await;
}

async fn recover_private_stream(reset: bool) {
    let (http, socket, mut venue, start) = test_session(1.).await;
    tokio::time::timeout(Duration::from_secs(32), async {
        let mut old = Some(accept_async(socket.accept().await.unwrap().0).await.unwrap());
        start.send(()).unwrap();
        if reset {
            drop(old.take());
        }
        let position = json!([{"symbol":"TESTUSDT","positionSide":"BOTH","positionAmt":"-2"}]);
        let ack = json!({"symbol":"TESTUSDT","clientOrderId":"old-client","orderId":7});
        let mut connected = false;
        let mut connected_at = None;
        let mut canceled = false;
        let mut verified = false;
        let mut matched = false;
        let mut attempts = 0;
        let mut reader = None;
        loop {
            let (stream, line, form) = request(&http).await;
            if line.starts_with("DELETE /fapi/v3/order?") || line.starts_with("DELETE /fapi/v3/order ") {
                assert_eq!(form_value(&form,"orderId"), "7");
                assert!(!canceled);
                canceled = true;
                reply(stream, "200 OK", ack.clone()).await;
                venue.submit(submit("stale")).unwrap();
            } else if line.starts_with("POST /fapi/v3/listenKey") {
                assert!(canceled);
                attempts += 1;
                if reset && attempts == 1 {
                    reply(stream, "503 Service Unavailable", json!({})).await;
                    continue;
                }
                reply(stream, "200 OK", json!({"listenKey":"fresh-key"})).await;
                let mut ws = accept_async(socket.accept().await.unwrap().0).await.unwrap();
                reader = Some(tokio::spawn(async move {
                    while let Some(Ok(message)) = ws.next().await {
                        if let Message::Ping(data) = message {
                            ws.send(Message::Pong(data)).await.unwrap();
                        }
                    }
                }));
                connected = true;
                connected_at = Some(Instant::now());
            } else if line.starts_with("GET /fapi/v3/order?") {
                assert!(canceled);
                let mut state = ack.clone();
                state["status"] = json!("CANCELED");
                state["executedQty"] = json!("0");
                reply(stream, "200 OK", state).await;
                verified = true;
            } else if line.starts_with("GET /fapi/v3/positionRisk?") {
                if canceled {
                    assert!(connected && verified);
                    matched = true;
                }
                reply(stream, "200 OK", position.clone()).await;
            } else if line.starts_with("GET /fapi/v3/openOrders?") {
                assert!(matched);
                assert!(connected_at.unwrap().elapsed() < Duration::from_secs(2));
                let events = venue.poll();
                assert!(events.iter().any(|e| matches!(e, OrderEvent::Expired { .. })));
                assert!(events.iter().any(|e| matches!(e, OrderEvent::Rejected { reason: RejectReason::LocalDeferred(_), .. })));
                reply(stream, "200 OK", json!([])).await;
                break;
            } else {
                panic!("unexpected request before reconciling");
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        venue.submit(submit("fresh")).unwrap();
        let (post, line, form) = request(&http).await;
        assert!(line.starts_with("POST /fapi/v3/order"));
        reply(post, "200 OK", json!({"symbol":"TESTUSDT","clientOrderId":form_value(&form,"newClientOrderId"),"orderId":8})).await;
        loop {
            if venue.poll().iter().any(|e| matches!(e, OrderEvent::Accepted {internal_order_id,..} if internal_order_id.as_str()=="fresh")) {break;}
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(venue);
        reader.unwrap().abort();
    }).await.unwrap();
}

#[test]
fn queued_successor_waits_for_its_parent_even_after_stream_acks() {
    // Two private acknowledgements arrived while both PUT replies are outstanding.
    let mut order = Order::new(submit("old"), 7);
    order.puts = 2;
    let mut orders = BTreeMap::from([("client".to_owned(), order)]);
    let head = amend();
    let mut tail = amend();
    tail.cancel.internal_order_id = head.submit.internal_order_id.clone();
    tail.submit.internal_order_id = "tail".into();
    tail.submit.price = 97.;
    let mut queue = VecDeque::from([
        WorkerCommand::Replace(head.clone()),
        WorkerCommand::Replace(tail.clone()),
    ]);
    assert_eq!(command_index(&queue, 2, &orders), None);
    queue.push_back(WorkerCommand::Submit(submit("other")));
    assert_eq!(command_index(&queue, 2, &orders), Some(2));
    queue.pop_back();
    orders.get_mut("client").unwrap().puts = 1;
    assert_eq!(command_index(&queue, 1, &orders), Some(0));
    queue.pop_front();
    let order = orders.get_mut("client").unwrap();
    order.amend = Some(head);
    order.puts = 2;
    assert_eq!(command_index(&queue, 2, &orders), None);
    orders.get_mut("client").unwrap().puts = 1;
    assert_eq!(command_index(&queue, 1, &orders), Some(0));
}

#[tokio::test]
async fn early_private_acks_keep_four_amends_ordered_on_loopback() {
    tokio::time::timeout(Duration::from_secs(5), exercise_early_acks())
        .await
        .unwrap();
}

async fn exercise_early_acks() {
    let (http, socket, mut venue, start) = test_session(1.).await;
    let mut ws = accept_async(socket.accept().await.unwrap().0)
        .await
        .unwrap();
    let change = |parent: &str, child: &str, price| {
        let mut c = amend();
        c.cancel.internal_order_id = InternalOrderId::from(parent);
        c.submit.internal_order_id = InternalOrderId::from(child);
        c.submit.price = price;
        c
    };
    let frame = |price: &str| {
        Message::Text(
            json!({"e":"ORDER_TRADE_UPDATE","o":{
        "s":"TESTUSDT","c":"old-client","i":7,"S":"BUY","x":"AMENDMENT","X":"NEW",
        "p":price,"q":"1","f":"GTX","z":"0","T":1234}})
            .to_string()
            .into(),
        )
    };
    let ack = json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"});
    venue.replace(change("old", "a", 98.)).unwrap();
    venue.replace(change("a", "b", 97.)).unwrap();
    start.send(()).unwrap();
    let (first, _, _) = request(&http).await;
    let (second, _, _) = request(&http).await;
    for price in ["98", "97"] {
        ws.send(frame(price)).await.unwrap();
    }
    let mut events = vec![];
    while events.len() < 4 {
        events.extend(venue.poll());
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    venue.replace(change("b", "c", 96.)).unwrap();
    venue.replace(change("c", "d", 95.)).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(25), http.accept())
            .await
            .is_err()
    );
    reply(second, "200 OK", ack.clone()).await;
    let (third, line, body) = request(&http).await;
    assert!(line.starts_with("PUT "));
    assert_eq!(form_value(&body, "price"), "96");
    reply(first, "200 OK", ack.clone()).await;
    let (fourth, line, body) = request(&http).await;
    assert!(line.starts_with("PUT "));
    assert_eq!(form_value(&body, "price"), "95");
    for price in ["96", "95"] {
        ws.send(frame(price)).await.unwrap();
    }
    reply(fourth, "200 OK", ack.clone()).await;
    reply(third, "200 OK", ack).await;
    let mut ids = std::collections::BTreeSet::new();
    while events.len() < 8 || ids.len() < 4 {
        events.extend(venue.poll());
        for t in venue.poll_action_lifecycle_timestamps() {
            assert_eq!(t.timing.request_sent, Some(true));
            assert!(ids.insert(t.timing.request_id.unwrap()));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(events.len(), 8);
    assert!(
        matches!(events.last(),Some(OrderEvent::Accepted{internal_order_id,..}) if internal_order_id.as_str()=="d")
    );
    tokio::task::spawn_blocking(move || drop(venue))
        .await
        .unwrap();
}

#[tokio::test]
async fn rejected_cancel_has_real_send_times_and_its_own_id() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (http, socket, mut venue, start) = test_session(1.).await;
        let mut ws = accept_async(socket.accept().await.unwrap().0)
            .await
            .unwrap();
        venue.cancel(amend().cancel).unwrap();
        start.send(()).unwrap();
        let (stream, line, body) = request(&http).await;
        assert!(line.starts_with("DELETE "));
        let id = form_value(&body, "nonce").parse::<u64>().unwrap();
        reply(stream, "429 Too Many Requests", json!({"code":-1003})).await;
        let mut events = vec![];
        let mut times = vec![];
        while times.is_empty() {
            events.extend(venue.poll());
            times.extend(venue.poll_action_lifecycle_timestamps());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(events.is_empty());
        venue.cancel(amend().cancel).unwrap();
        let (retry,line,body)=request(&http).await;
        assert!(line.starts_with("DELETE "));
        assert_eq!(form_value(&body,"orderId"),"7");
        assert_ne!(form_value(&body,"nonce"),id.to_string());
        ws.send(Message::Text(json!({"e":"ORDER_TRADE_UPDATE","o":{
            "s":"TESTUSDT","c":"old-client","S":"BUY","i":7,
            "X":"CANCELED","x":"CANCELED","z":"0","T":1234
        }}).to_string().into())).await.unwrap();
        while events.is_empty() {
            events.extend(venue.poll());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(matches!(events.as_slice(),[OrderEvent::CancelAccepted { .. }]));
        reply(retry,"429 Too Many Requests",json!({})).await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1100);
        while let Ok((stream,line,_)) = tokio::time::timeout_at(deadline,request(&http)).await {
            assert!(line.starts_with("GET /fapi/v3/positionRisk?"));
            reply(stream,"200 OK",json!([{"symbol":"TESTUSDT","positionSide":"BOTH","positionAmt":"-2"}])).await;
        }
        assert_eq!(times.len(), 1);
        let timing = times[0].timing;
        assert_eq!(timing.request_id, Some(id));
        assert_eq!(timing.request_sent, Some(true));
        assert!(timing.send_done_ts.unwrap() >= timing.send_start_ts.unwrap());
        tokio::task::spawn_blocking(move || drop(venue))
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

#[test]
fn risk_priority_preserves_dependencies_and_ages_waiters() {
    let mut normal=Order::new(submit("old"),7);
    normal.reduce_only=true;
    normal.request.actor_id=ActorId::from("Quoter:priority");
    let mut crossed=Order::new(submit("crossed"),8);
    crossed.request.actor_id=normal.request.actor_id.clone();
    crossed.request.price=101.;
    crossed.reduce_only=true;
    super::super::budget::remember(&normal.request.instrument,&normal.request.actor_id,[Some(100.),Some(102.)]);
    assert!(!urgent(&normal) && urgent(&crossed));
    let orders=BTreeMap::from([("one".to_owned(),normal),("two".to_owned(),crossed)]);
    let mut c=amend().cancel;
    c.timestamp=now_timestamp_ns();
    let mut other=c.clone();
    other.internal_order_id="crossed".into();
    let mut queue=VecDeque::from([WorkerCommand::Submit(submit("new")),WorkerCommand::Replace(amend())]);
    assert_eq!(command_index(&queue,0,&orders),Some(1));
    queue.push_back(WorkerCommand::Cancel(c.clone()));
    assert_eq!(command_index(&queue,0,&orders),Some(2));
    queue.push_back(WorkerCommand::Cancel(other));
    assert_eq!(command_index(&queue,0,&orders),Some(3));
    c.timestamp-=600_000_000;
    queue[2]=WorkerCommand::Cancel(c);
    assert_eq!(command_index(&queue,0,&orders),Some(2));
}

#[tokio::test]
async fn real_gate_blocks_after_empty_429_and_persists_418() {
    let dir=std::env::temp_dir().join(format!("gate-http-{}-{}",std::process::id(),now_timestamp_ns()));
    std::fs::create_dir(&dir).unwrap();
    let http=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let key=hex_data([1;32]);
    let agent=hex_data(EvmLocalSigner::from_private_key_hex(&key).unwrap().address());
    let mut rest=Rest::new(&format!("http://{}",http.local_addr().unwrap()),
        Signer::new(&hex_data([2;20]),&agent,&key,1666).unwrap()).unwrap();
    rest.gate=Some(super::super::budget::Gate(dir.join("gate")));
    let send=||async {
        let mut t=ActionLifecycleTimestamps::default();
        let result=rest.request::<Value>(Method::DELETE,ORDER_PATH,&[],rest.signer.next_nonce().unwrap(),&mut t).await;
        (result,t.send_start_ts.is_some())
    };
    let server=async {
        let (mut s,_,_)=request(&http).await;
        s.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nX-MBX-USED-WEIGHT-1M: 2345\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
    };
    let ((first,sent),())=tokio::join!(send(),server);
    assert!(sent && first.unwrap_err().throttle()==Some(Duration::from_secs(2)));
    assert!(matches!(send().await,(Err(RestError::Cooldown(d)),false) if d>Duration::from_secs(1)));
    tokio::time::sleep(Duration::from_millis(2050)).await;
    let ((result,sent),())=tokio::join!(send(),async {
        let (s,_,_)=request(&http).await;
        reply(s,"418 Banned",json!({})).await;
    });
    assert!(sent && result.is_err());
    assert!(matches!(send().await,(Err(RestError::Cooldown(d)),false) if d==Duration::from_secs(60)));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn unresolved_cancel_blocks_same_side_even_after_delete_ack() {
    tokio::time::timeout(Duration::from_secs(3), async {
        let (http, socket, mut venue, start) = test_session(1.).await;
        let _ws = accept_async(socket.accept().await.unwrap().0).await.unwrap();
        venue.cancel(amend().cancel).unwrap();
        start.send(()).unwrap();
        let (stream,line,_) = request(&http).await;
        assert!(line.starts_with("DELETE "));
        reply(stream,"200 OK",json!({"symbol":"TESTUSDT","orderId":7,"clientOrderId":"old-client"})).await;
        while venue.poll_action_lifecycle_timestamps().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        venue.cancel(amend().cancel).unwrap();
        venue.submit(submit("blocked")).unwrap();
        let mut times=vec![];
        let mut events=vec![];
        while times.len()<2 || events.is_empty() {
            times.extend(venue.poll_action_lifecycle_timestamps());
            events.extend(venue.poll());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(times.iter().all(|t| t.timing.request_sent==Some(false)));
        assert!(matches!(events.as_slice(),[OrderEvent::Rejected{reason: RejectReason::LocalDeferred(_),..}]));
        assert!(tokio::time::timeout(Duration::from_millis(30),http.accept()).await.is_err());
        tokio::task::spawn_blocking(move || drop(venue)).await.unwrap();
    }).await.unwrap();
}

#[test]
fn local_gate_is_distinct_from_remote_throttling() {
    assert!(matches!(
        reject_reason(RestError::Cooldown(Duration::from_millis(200))),
        RejectReason::LocalDeferred(_)
    ));
    for (status, code) in [(429, None), (418, None), (400, Some(-1003)), (400, Some(-1015))] {
        let error = RestError::Rejected {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            code,
            message: None,
            retry_after: None,
        };
        assert!(matches!(reject_reason(error), RejectReason::RateLimited(_)));
    }
}
