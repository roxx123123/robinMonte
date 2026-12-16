use super::budget::{Traffic,urgent};
use super::orders::{ClosedOrders, Order, StreamOrder, side_name};
use super::rest::{Rest, RestError, Signer, check_account, periodic_position};
use super::{VENUE, fetch_perp_definitions};
use crate::binance::units::OrderUnits;
use crate::binance::{Category, MarketDefinition, MarketId};
use crate::live_session::{Socket, connect, drain_commands_after_fatal, read_frame, spawn_session_with};
use crate::resting_at_startup::{RestingAtStartup, RestingOrders, cancel_resting_at_startup};
use crate::worker::{COMMAND_CAPACITY, WorkerCommand, WorkerOutput, WorkerVenue, now_timestamp_ns};
use futures_util::{SinkExt, StreamExt, future::BoxFuture, poll, stream::FuturesUnordered};
use monte_core::{ActionLifecycleTimestamps, InstrumentId, InternalOrderId, OrderType, Side, TimeInForce};
use monte_execution::{ExecutionError, OrderEvent, RejectReason};
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

#[path = "live_recovery.rs"]
mod recovery;

const ORDER_PATH: &str = "/fapi/v3/order";
const OPEN_PATH: &str = "/fapi/v3/openOrders";
const STREAM_PATH: &str = "/fapi/v3/listenKey";
const ORDER_PREFIX: &str = "monte-aster-";
const MAX_REST_IN_FLIGHT: usize = 16;
const CANCEL_RESERVE: usize = 4;
const ORDER_UPDATE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct AsterLiveConfig {
    pub instrument: InstrumentId,
    pub symbol: String,
    pub tick_size: f64,
    pub rest_url: String,
    pub stream_url: String,
    pub chain_id: u64,
    pub user: String,
    pub signer: String,
    pub private_key: String,
}

pub fn connect_aster_live_venue(
    config: AsterLiveConfig,
) -> Result<(WorkerVenue, MarketDefinition), ExecutionError> {
    let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
    spawn_session_with(
        VENUE,
        "aster-oe",
        commands,
        Duration::from_secs(35),
        move |runtime, output| {
            let rest = Rest::new(
                &config.rest_url,
                Signer::new(
                    &config.user,
                    &config.signer,
                    &config.private_key,
                    config.chain_id,
                )?,
            )?;
            let definition = runtime
                .block_on(fetch_perp_definitions(
                    &rest.http,
                    &config.rest_url,
                    &[MarketId {
                        category: Category::Perp,
                        symbol: config.symbol.clone(),
                    }],
                ))?
                .pop()
                .ok_or("Aster instrument definition missing")?;
            if definition.instrument != config.instrument.as_str() {
                return Err("Aster definition does not match the configured instrument".into());
            }
            let units = OrderUnits::from_definition(&definition)?;
            units.check_tick_size(config.tick_size)?;
            cancel_resting_at_startup(
                &mut Startup {
                    runtime,
                    rest: &rest,
                    symbol: &config.symbol,
                },
                VENUE,
            )
            .map_err(|error| error.to_string())?;
            let (position, socket) = runtime.block_on(async {
                let account = check_account(&rest, &config.symbol).await?;
                if account.working_orders != 0 {
                    return Err("Aster reported a working order at startup".to_owned());
                }
                let socket = recovery::open_stream(&rest, &config.stream_url)
                    .await.map_err(|error| error.to_string())?;
                Ok((account.position, socket))
            })?;
            let session = Session {
                rest: Arc::new(rest),
                symbol: config.symbol,
                instrument: config.instrument,
                units,
                socket: Some(socket),
                stream_url: config.stream_url,
                position,
                position_revision: 0,
                orders: BTreeMap::new(),
                closed: ClosedOrders::default(),
                commands: receiver,
                output,
                timings: BTreeMap::new(),
                rate_limited_until: None,
            };
            Ok((definition, session.run()))
        },
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListenKey {
    listen_key: String,
}

async fn stream_action<T: serde::de::DeserializeOwned>(
    rest: &Rest,
    method: Method,
) -> Result<T, RestError> {
    rest.request(
        method,
        STREAM_PATH,
        &[],
        rest.signer.next_nonce().map_err(RestError::Local)?,
        &mut ActionLifecycleTimestamps::default(),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderReply {
    symbol: String,
    client_order_id: String,
    order_id: u64,
    #[serde(default)]
    update_time: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderStatusReply {
    #[serde(flatten)]
    order: OrderReply,
    status: String,
    executed_qty: String,
    #[serde(skip)]
    trades: Vec<super::orders::Trade>,
}

struct Startup<'a> {
    runtime: &'a Runtime,
    rest: &'a Rest,
    symbol: &'a str,
}

impl RestingAtStartup for Startup<'_> {
    type Order = OrderReply;

    fn resting_orders(&mut self) -> Result<RestingOrders<Self::Order>, ExecutionError> {
        // Shared-account workers own a single symbol; sibling orders stay with their worker.
        let symbol_filter = [("symbol", self.symbol)];
        let filter: &[(&str, &str)] = if super::nonce_lane().map_err(ExecutionError::new)?.is_some() {
            &symbol_filter
        } else {
            &[]
        };
        let orders: Vec<OrderReply> = self
            .runtime
            .block_on(self.rest.get(OPEN_PATH, filter))
            .map_err(ExecutionError::new)?;
        let (own, other): (Vec<_>, Vec<_>) = orders.into_iter().partition(|order| {
            order.symbol == self.symbol && order.client_order_id.starts_with(ORDER_PREFIX)
        });
        Ok(RestingOrders::with_other_market(
            own,
            (!other.is_empty()).then(|| {
                ExecutionError::new("Aster account already has orders outside this strategy")
            }),
        ))
    }

    fn cancel(&mut self, orders: &[Self::Order]) -> Result<(), ExecutionError> {
        self.runtime
            .block_on(cancel_owned(self.rest, self.symbol, orders))
            .map_err(ExecutionError::new)
    }
}

async fn cancel_owned(rest: &Rest, symbol: &str, orders: &[OrderReply]) -> Result<(), String> {
    for order in orders {
        let result: Result<OrderReply, _> = rest
            .request(
                Method::DELETE,
                ORDER_PATH,
                &[
                    ("symbol", symbol),
                    ("origClientOrderId", &order.client_order_id),
                ],
                rest.signer.next_nonce()?,
                &mut ActionLifecycleTimestamps::default(),
            )
            .await;
        if let Err(error) = result
            && !matches!(
                error,
                RestError::Rejected {
                    code: Some(-2011 | -2013),
                    ..
                }
            )
        {
            return Err(format!("Aster cleanup cancel: {error}"));
        }
    }
    Ok(())
}

type RestTasks = FuturesUnordered<BoxFuture<'static, RestResult>>;

enum RestResult {
    Order {
        command: WorkerCommand,
        client: String,
        nonce: u64,
        timing: ActionLifecycleTimestamps,
        put: bool,
        result: Result<OrderReply, RestError>,
    },
    Position(u64, Result<f64, RestError>),
    Keepalive(Result<Value, RestError>),
    Reconcile(String, Result<OrderStatusReply, RestError>),
    RecoveryCancel(String, Result<OrderReply, RestError>, Option<(InternalOrderId, u64, ActionLifecycleTimestamps)>),
}

struct Session {
    rest: Arc<Rest>,
    symbol: String,
    instrument: InstrumentId,
    units: OrderUnits,
    socket: Option<Socket>,
    stream_url: String,
    position: f64,
    position_revision: u64,
    orders: BTreeMap<String, Order>,
    closed: ClosedOrders,
    commands: mpsc::Receiver<WorkerCommand>,
    output: WorkerOutput,
    timings: BTreeMap<InternalOrderId, VecDeque<(u64, Option<ActionLifecycleTimestamps>)>>,
    rate_limited_until: Option<Instant>,
}

impl Session {
    async fn run(mut self) {
        let result = self.trade(now_timestamp_ns()).await;
        if let Err(error) = result.as_ref() {
            self.output.stop(ExecutionError::new(error.clone()));
        }
        if let Err(error) = self.sweep(result.is_err()).await {
            eprintln!("Aster could not verify order cleanup: {error}");
        }
        if result.is_err() {
            drain_commands_after_fatal(&mut self.commands, &self.output).await;
        }
    }

    async fn sweep(&self, uncertain_send: bool) -> Result<(), String> {
        let mut consecutive_empty = 0;
        let mut last_error = "Aster still reports strategy orders after cleanup".to_owned();
        for _ in 0..5 {
            match self.open_strategy_orders().await {
                Ok(orders) if orders.is_empty() => {
                    consecutive_empty += 1;
                    if !uncertain_send || consecutive_empty == 3 {
                        return Ok(());
                    }
                }
                Ok(orders) => {
                    consecutive_empty = 0;
                    if let Err(error) = cancel_owned(&self.rest, &self.symbol, &orders).await {
                        last_error = error;
                    }
                }
                Err(error) => {
                    consecutive_empty = 0;
                    last_error = error;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(last_error)
    }

    async fn open_strategy_orders(&self) -> Result<Vec<OrderReply>, String> {
        let mut orders: Vec<OrderReply> = self
            .rest
            .get(OPEN_PATH, &[("symbol", &self.symbol)])
            .await?;
        orders.retain(|order| {
            order.symbol == self.symbol && order.client_order_id.starts_with(ORDER_PREFIX)
        });
        Ok(orders)
    }

    async fn trade(&mut self, start_ns: u64) -> Result<(), String> {
        let mut queued = VecDeque::new();
        let result = self.trade_loop(&mut queued, start_ns).await;
        for (id, requests) in std::mem::take(&mut self.timings) {
            for (nonce, timing) in requests {
                self.output.time(id.clone(), timing.unwrap_or(ActionLifecycleTimestamps {
                    request_id: Some(nonce),
                    ..Default::default()
                }));
            }
        }
        for command in queued {
            self.output.answered_locally(&command);
        }
        result
    }

    async fn trade_loop(&mut self, queued: &mut VecDeque<WorkerCommand>, start_ns: u64) -> Result<(), String> {
        let period = Duration::from_secs(5);
        let delay = period - Duration::from_nanos(start_ns % period.as_nanos() as u64);
        let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + delay, period);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut keepalive = tokio::time::interval(Duration::from_secs(20 * 60));
        let mut position_since = now_timestamp_ns();
        keepalive.tick().await;
        let mut last_frame = Instant::now();
        let mut guard = recovery::PositionGuard::default();
        let mut position_check = false;
        let mut stream_confirmed = true;
        let mut check_after_frame = false;
        let mut check_after_drain = false;
        let mut reconnect: Option<BoxFuture<'static, Socket>> = None;
        let mut requests = RestTasks::new();
        // Startup already verified the account. Do not clear fresh quotes
        // merely because the file retains a historical throttle timestamp.
        let mut seen_epoch=now_timestamp_ns();
        let mut watch=tokio::time::interval(Duration::from_millis(100));
        watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if self.commands.is_closed() {
                return if self.timings.is_empty() {
                    Ok(())
                } else {
                    Err("Aster worker shut down with REST requests in flight".into())
                };
            }
            if self.socket.is_none() && reconnect.is_none() {
                // Invalidate any position response requested before the gap.
                self.position_revision += 1;
                guard.stream_lost();
                reconnect = Some(Box::pin(recovery::reconnect(
                    self.rest.clone(), self.stream_url.clone(),
                )));
            }
            if guard.paused() {
                let revision = self.position_revision;
                self.pause_quotes(queued)?;
                if self.position_revision != revision { position_since = now_timestamp_ns(); }
            }
            let mut blocked_until = self
                .rate_limited_until
                .filter(|until| *until > Instant::now());
            // Use the reserved cancellation slots. No new child is admitted while
            // the exchange order is quarantined. A DELETE reply alone is not final.
            if blocked_until.is_none() {
                while requests.len() < MAX_REST_IN_FLIGHT {
                    let Some(mut cancel) = self.recovery_cancel()? else { break };
                    // Commit immediately. A terminal stream event must not
                    // overtake the first poll of a queued recovery DELETE.
                    match poll!(&mut cancel) {
                        Poll::Pending => requests.push(cancel),
                        Poll::Ready(result) => {
                            self.on_rest_result(result)?;
                            blocked_until=self.rate_limited_until.filter(|t|*t>Instant::now());
                            if blocked_until.is_some() {break}
                        }
                    }
                }
            }
            let recovery_deadline = self.orders.values().filter_map(|o| o.deferred_deadline).min();
            let can_dispatch =
                (blocked_until.is_none() || guard.paused())
                    && command_index(queued, requests.len(), &self.orders).is_some();
            let drained = self.orders.is_empty() && requests.is_empty();
            let kick = guard.paused() && stream_confirmed && self.socket.is_some()
                && blocked_until.is_none() && (check_after_frame ||
                    (check_after_drain && drained && guard.ready(true)));
            tokio::select! {
                _ = async {
                    if let Some(deadline) = recovery_deadline {
                        tokio::time::sleep_until(deadline.into()).await;
                    }
                }, if recovery_deadline.is_some() => {
                    let revision = self.position_revision;
                    if let Some((client, _)) = self.orders.iter().find(|(_,o)|
                        o.deferred_deadline.is_some_and(|deadline| deadline <= Instant::now())) {
                        self.resolve_deferred(&client.clone())?;
                    }
                    if self.position_revision != revision { position_since = now_timestamp_ns(); }
                }
                socket = async { reconnect.as_mut().unwrap().await }, if reconnect.is_some() => {
                    reconnect = None;
                    self.socket = Some(socket);
                    stream_confirmed = false;
                    check_after_frame = true;
                    check_after_drain = true;
                    last_frame = Instant::now();
                    position_since = now_timestamp_ns();
                    keepalive.reset();
                    eprintln!("Aster private stream reconnected; waiting for order and position verification");
                }
                frame = async { self.socket.as_mut().unwrap().next().await }, if self.socket.is_some() => {
                    let text = match read_frame(self.socket.as_mut().unwrap(), frame, VENUE).await {
                        Ok(text) => text,
                        Err(error) => {
                            self.disconnect(&error);
                            continue;
                        }
                    };
                    last_frame = Instant::now();
                    stream_confirmed = true;
                    if let Some(text) = text {
                        let revision = self.position_revision;
                        self.on_stream(&text)?;
                        if revision != self.position_revision {
                            position_since = now_timestamp_ns();
                        }
                    }
                }
                Some(result) = requests.next(), if !requests.is_empty() => {
                    match result {
                        RestResult::Keepalive(result) => {
                            if let Err(error) = result {
                                self.disconnect(&format!("listen key renewal failed: {error}"));
                            }
                        }
                        RestResult::Position(revision, actual) => {
                            position_check = false;
                            guard.observe(actual, self.position_revision == revision,
                                self.position, self.units.step_size() * 0.25)?;
                        }
                        result => {
                            let revision = self.position_revision;
                            let checking = matches!(&result, RestResult::Reconcile(..));
                            self.on_rest_result(result)?;
                            if self.position_revision != revision {
                                if checking { guard.stream_lost(); }
                                position_since = now_timestamp_ns();
                            }
                        }
                    }
                }
                command = self.commands.recv(), if queued.len() < COMMAND_CAPACITY => {
                    if let Some(command) = command {
                        queued.push_back(command);
                    }
                }
                _ = std::future::ready(()), if can_dispatch => {
                    // A cancel already in the strategy queue goes before a new
                    // submit, even if the submit was queued first.
                    while !guard.paused() && queued.len() < COMMAND_CAPACITY {
                        let Ok(command) = self.commands.try_recv() else { break };
                        queued.push_back(command);
                    }
                    let index = command_index(queued, requests.len(), &self.orders).expect("a command is dispatchable");
                    let command = queued.remove(index).expect("a queued command");
                    if let Some(mut request) = self.start_command(command, queued)? {
                        // Start each request in dispatch order before queuing the
                        // future that will receive its reply.
                        match poll!(&mut request) {
                            Poll::Ready(result) => self.on_rest_result(result)?,
                            Poll::Pending => requests.push(request),
                        }
                    }
                }
                _ = async {
                    if let Some(until) = blocked_until {
                        tokio::time::sleep_until(until.into()).await;
                    }
                }, if blocked_until.is_some() => {}
                _ = watch.tick(), if self.rest.gate.is_some() => {
                    let epoch=self.rest.gate.as_ref().unwrap().epoch()
                        .map_err(|e|format!("Aster shared recovery: {e}"))?;
                    if epoch>seen_epoch {
                        seen_epoch=epoch;
                        self.position_revision+=1;
                        position_since=now_timestamp_ns();
                        guard.stream_lost();
                    }
                }
                // Two one-shot checks on reconnect. Keep the shared periodic
                // clock aligned, and never accelerate quota or mismatch retries.
                _ = async {
                    if !kick { heartbeat.tick().await; }
                } => {
                    if stream_confirmed && blocked_until.is_none() {
                        check_after_frame = false;
                    }
                    if let Some(socket) = &mut self.socket {
                        if last_frame.elapsed() > Duration::from_secs(20) {
                            self.disconnect("private stream silent");
                            continue;
                        }
                        if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                            self.disconnect("private stream ping failed");
                            continue;
                        }
                        if !guard.paused() && self.orders.values().any(|order| {
                            !order.cancel_requested && order.waiting_for.is_some_and(|start| start.elapsed() > ORDER_UPDATE_TIMEOUT)
                        }) {
                            self.disconnect("missing private order update");
                            continue;
                        }
                    }
                    if blocked_until.is_none() {
                        for (client, order) in &mut self.orders {
                            if !(guard.paused() && order.cancel_needs_update)
                                && !order.waiting_for.is_some_and(|start| start.elapsed() > ORDER_UPDATE_TIMEOUT) {
                                continue;
                            }
                            if !order.cancel_requested || order.retry_cancel || order.cancels_in_flight > 0 {
                                continue;
                            }
                            if order.checking_cancel || requests.len() >= MAX_REST_IN_FLIGHT - CANCEL_RESERVE {
                                continue;
                            }
                            order.checking_cancel = true;
                            let (rest, symbol, client) = (self.rest.clone(), self.symbol.clone(), client.clone());
                            let known = order.cumulative();
                            let id = order.venue_id;
                            requests.push(Box::pin(async move {
                                let result = recovery::terminal_state(&rest, &symbol, &client, id, known).await;
                                RestResult::Reconcile(client, result)
                            }));
                        }
                        if self.socket.is_some() && stream_confirmed && !position_check && requests.len() < MAX_REST_IN_FLIGHT - CANCEL_RESERVE
                            && guard.ready(self.orders.is_empty() && requests.is_empty()) {
                            check_after_drain = false;
                            position_check = true;
                            let recovering = guard.paused();
                            let (rest, symbol, revision) = (self.rest.clone(), self.symbol.clone(), self.position_revision);
                            requests.push(Box::pin(async move {
                                RestResult::Position(revision, recovery::check_position(&rest, &symbol, position_since, recovering).await)
                            }));
                        }
                    }
                }
                _ = keepalive.tick(), if self.socket.is_some() => {
                    let rest = self.rest.clone();
                    requests.push(Box::pin(async move {
                        RestResult::Keepalive(stream_action(&rest, Method::PUT).await)
                    }));
                }
            }
        }
    }

    fn recovery_cancel(&mut self) -> Result<Option<BoxFuture<'static, RestResult>>, String> {
        let Some((client, _)) = self.orders.iter().filter(|(_, o)|
            (o.recovering || o.emergency_cancel || o.retry_cancel) && o.cancels_in_flight == 0 && !o.cancel_needs_update && !o.checking_cancel)
            .min_by_key(|(_,o)|(!urgent(o) && !o.waiting_for.is_some_and(|w|w.elapsed()>=Duration::from_millis(500)),o.waiting_for))
        else { return Ok(None) };
        let client = client.clone();
        let nonce = self.rest.signer.next_nonce()?;
        self.cancel_by_id(client, nonce, None)
    }

    // Internal reconciliation has no strategy action. A user-visible cancel must
    // retain its own timing even if a terminal stream update wins the race.
    fn cancel_by_id(&mut self, client: String, nonce: u64, target: Option<InternalOrderId>)
        -> Result<Option<BoxFuture<'static, RestResult>>, String>
    {
        let Some(order) = self.orders.get_mut(&client) else {
            if let Some(id) = target {
                self.record_timing(&id, nonce, Some(Default::default()));
            }
            return Ok(None);
        };
        let id = order.venue_id.to_string();
        let priority=if urgent(order) || order.waiting_for.is_some_and(|w|w.elapsed()>=Duration::from_millis(500)){Traffic::Urgent}else{Traffic::Cancel};
        let symbol = self.symbol.clone();
        let rest = self.rest.clone();
        order.begin_cancel();
        if let Some(key) = &target {
            self.record_timing(key, nonce, None);
        }
        Ok(Some(Box::pin(async move {
            let mut timing = ActionLifecycleTimestamps::default();
            let result = rest.scheduled(Method::DELETE, ORDER_PATH,
                &[("symbol", symbol.as_str()), ("orderId", id.as_str())],
                nonce, &mut timing,(None,Some(priority))).await;
            // Guard and reconciliation retries have no strategy action to
            // consume. Keep them separately observable without stealing a slot.
            if target.is_none() {
                eprintln!(
                    "Aster internal DELETE order_id={id} request_id={nonce} send_start_ts={:?} send_done_ts={:?} success={}",
                    timing.send_start_ts, timing.send_done_ts, result.is_ok()
                );
            }
            RestResult::RecoveryCancel(client, result, target.map(|key| (key, nonce, timing)))
        })))
    }

    fn resolve_deferred(&mut self, client: &str) -> Result<(), String> {
        let order = self.orders.get_mut(client).expect("tracked deferred order");
        if order.deferred.is_empty() { return Ok(()) }
        if order.refused.is_none() {
            if order.next_amend.is_none() {
                return Err("Aster rejected a child already reported on its private stream".into());
            }
            if order.puts != 0 && order.deferred_deadline.is_some_and(|d| d > Instant::now()) {
                return Ok(());
            }
            // Either PUT may have won. Do not sort the private events, infer
            // a final price from REST arrival order or synthesize acceptances.
            order.recovering = true;
            order.cancel_requested = true;
            order.waiting_for = Some(Instant::now());
            eprintln!("Aster reversed amendment updates on order {}, canceling for reconciliation", order.venue_id);
        }
        order.deferred_deadline = None;
        for frame in std::mem::take(&mut order.deferred) {
            self.on_stream(&frame)?;
        }
        Ok(())
    }

    fn on_stream(&mut self, text: &str) -> Result<(), String> {
        let value: Value =
            serde_json::from_str(text).map_err(|_| "invalid Aster private stream message")?;
        match value["e"].as_str() {
            Some("ORDER_TRADE_UPDATE") => {
                let order: StreamOrder = serde_json::from_value(value["o"].clone())
                    .map_err(|_| "invalid Aster private order event")?;
                if self.closed.has_client(&order.client_id) {
                    return Ok(());
                }
                if order.symbol != self.symbol {
                    if super::nonce_lane()?.is_some() {
                        return Ok(());
                    }
                    return Err("Aster account traded in another market".into());
                }
                let client = order.client_id.clone();
                let tracked = self
                    .orders
                    .get_mut(&client)
                    .ok_or("Aster reported an order the strategy did not place")?;
                if !tracked.deferred.is_empty() {
                    if tracked.deferred.len() >= 64 {
                        return Err("Aster unresolved amend stream backlog".into());
                    }
                    tracked.deferred.push(text.to_owned());
                    return Ok(());
                }
                if value["o"]["x"] == "AMENDMENT" {
                    let matches = |change: &monte_execution::ReplaceOrderRequest| {
                        let field = |key: &str, expected: f64| {
                            value["o"][key].as_str().and_then(|v| v.parse::<f64>().ok())
                                .is_some_and(|v| (v - expected).abs() <= expected.abs() * 1e-12)
                        };
                        field("p", change.submit.price) && field("q", change.submit.quantity)
                    };
                    let head = tracked.amend.as_ref().is_some_and(matches);
                    let tail = tracked.next_amend.as_ref().is_some_and(matches);
                    if value["o"]["f"] != "GTX" || (!head && !tail) {
                        return Err("Aster amendment did not match the requested GTX order".into());
                    }
                    if tracked.recovering {
                        tracked.update(order, &self.output, &mut self.position)?;
                        return Ok(());
                    }
                    if tracked.refused.is_none() && !head && tail {
                        // A refusal of the first PUT can still be in flight.
                        tracked.deferred.push(text.to_owned());
                        tracked.deferred_deadline = Some(Instant::now() + Duration::from_millis(100));
                        return self.resolve_deferred(&client);
                    }
                    if tracked.refused.is_some() && !tail {
                        return Err("Aster reported a refused amendment".into());
                    }
                    self.closed.add(String::new(), tracked.request.internal_order_id.clone());
                    if tracked.refused.is_some() {
                        self.closed.add(String::new(), tracked.amend.as_ref().unwrap().submit.internal_order_id.clone());
                    }
                }
                let previous_position = self.position;
                let finished = tracked.update(order, &self.output, &mut self.position)?;
                if self.position != previous_position {
                    self.position_revision += 1;
                }
                if finished {
                    self.close_order(client);
                }
            }
            Some("listenKeyExpired") => self.disconnect("listen key expired"),
            Some("MARGIN_CALL") => return Err("Aster reported a margin call".into()),
            Some("ACCOUNT_CONFIG_UPDATE") if value["ai"]["d"] == true => {
                return Err("Aster switched to hedge position mode".into());
            }
            _ => (),
        }
        Ok(())
    }

    fn start_command(
        &mut self,
        command: WorkerCommand,
        queued: &mut VecDeque<WorkerCommand>,
    ) -> Result<Option<BoxFuture<'static, RestResult>>, String> {
        let nonce = match self.rest.signer.next_nonce() {
            Ok(nonce) => nonce,
            Err(error) => {
                self.output.answered_locally(&command);
                return Err(error);
            }
        };
        let outward=is_outward(&command,&self.orders);
        let (method, client, params) = match &command {
            WorkerCommand::Submit(request)
                if request.instrument == self.instrument
                    && request.order_type == OrderType::Limit
                    && request.time_in_force == TimeInForce::Gtc
                    && request.post_only =>
            {
                if self.orders.values().any(|o| o.cancel_requested && o.request.side == request.side) {
                    self.closed.add(String::new(), request.internal_order_id.clone());
                    self.reject_local(&command, nonce, RejectReason::LocalDeferred(
                        "Aster cancellation pending reconciliation".into()));
                    return Ok(None);
                }
                let reducing = (request.side == Side::Buy && self.position < 0.0
                    || request.side == Side::Sell && self.position > 0.0)
                    && request.quantity <= self.position.abs() + 1e-9;
                let (price, quantity) =
                    match self.format_order(request.price, request.quantity, reducing) {
                        Ok(order) => order,
                        Err(reason) => {
                            self.reject_local(&command, nonce, reason);
                            return Ok(None);
                        }
                    };
                let client = format!("{ORDER_PREFIX}{nonce:x}");
                let params = vec![
                    ("symbol", self.symbol.clone()),
                    ("side", side_name(request.side).into()),
                    ("type", "LIMIT".into()),
                    ("timeInForce", "GTX".into()),
                    ("newOrderRespType", "ACK".into()),
                    ("quantity", quantity),
                    ("price", price),
                    ("newClientOrderId", client.clone()),
                    ("reduceOnly", if reducing { "true" } else { "false" }.into()),
                ];
                let mut order = Order::new(request.clone(), 0);
                order.reduce_only = reducing;
                self.orders.insert(client.clone(), order);
                (Method::POST, client, params)
            }
            WorkerCommand::Replace(change) => {
                let next = &change.submit;
                let parent = &change.cancel.internal_order_id;
                let Some((client, order)) = self.orders.iter().find(|(_, o)| &o.latest().internal_order_id == parent) else {
                    self.record_timing(&next.internal_order_id, nonce, Some(Default::default()));
                    if !self.closed.has_internal(parent) {
                        return Err("unknown Aster amend parent".into());
                    }
                    // A queued descendant may refer to this never-sent child.
                    self.closed.add(String::new(), next.internal_order_id.clone());
                    self.output.emit(change.replacement().parent_gone(now_timestamp_ns(), None));
                    return Ok(None);
                };
                if next.instrument != self.instrument || change.cancel.instrument != self.instrument
                    || next.actor_id != order.request.actor_id || next.side != order.request.side
                    || next.order_type != OrderType::Limit || next.time_in_force != TimeInForce::Gtc
                    || !next.post_only || order.venue_id == 0 || order.cancel_requested || order.next_amend.is_some()
                {
                    self.output.answered_locally(&command);
                    return Err("invalid Aster amend transition".into());
                }
                let reducing = (next.side == Side::Buy && self.position < 0.0
                    || next.side == Side::Sell && self.position > 0.0)
                    && next.quantity <= self.position.abs() + 1e-9;
                let client = client.clone();
                let formatted = self.format_order(next.price, next.quantity, reducing);
                let order = self.orders.get_mut(&client).unwrap();
                if order.permits_overlap(next) && order.can_amend(next, reducing) && let Ok((price, quantity)) = formatted {
                    if order.amend.is_some() {
                        order.next_amend = Some(change.clone());
                    } else {
                        order.amend = Some(change.clone());
                    }
                    order.puts += 1;
                    order.waiting_for.get_or_insert_with(Instant::now);
                    let params = vec![
                        ("symbol", self.symbol.clone()),
                        ("orderId", order.venue_id.to_string()),
                        ("side", side_name(next.side).into()),
                        ("quantity", quantity),
                        ("price", price),
                    ];
                    (Method::PUT, client, params)
                } else {
                    if order.amend.is_some() {
                        // The pending child must be confirmed before a fallback DELETE.
                        self.record_timing(&next.internal_order_id, nonce, Some(Default::default()));
                        self.closed.add(String::new(), next.internal_order_id.clone());
                        self.output.emit_all(change.replacement().rejected(
                            now_timestamp_ns(), RejectReason::BatchRolledBack, None,
                        ));
                        return Ok(None);
                    }
                    order.amend = Some(change.clone());
                    // Retire the parent first. The next quote uses current risk limits.
                    order.begin_cancel();
                    let params = vec![
                        ("symbol", self.symbol.clone()),
                        ("origClientOrderId", client.clone()),
                    ];
                    (Method::DELETE, client, params)
                }
            }
            WorkerCommand::Cancel(cancel) if cancel.instrument == self.instrument => {
                if let Some(index) = queued.iter().position(|command| {
                    matches!(command, WorkerCommand::Submit(submit) if submit.internal_order_id == cancel.internal_order_id)
                }) {
                    // Two local completions, in the original action order.
                    let cancel_id = self.rest.signer.next_nonce()?;
                    queued.remove(index).expect("submit was queued");
                    self.record_timing(&cancel.internal_order_id, nonce, Some(Default::default()));
                    self.record_timing(&cancel.internal_order_id, cancel_id, Some(Default::default()));
                    self.closed.add(format!("{ORDER_PREFIX}{nonce:x}"), cancel.internal_order_id.clone());
                    self.output.emit(OrderEvent::CancelAccepted {
                        timestamp: now_timestamp_ns(),
                        internal_order_id: cancel.internal_order_id.clone(),
                        transaction_hash: None,
                    });
                    return Ok(None);
                }
                // The stable venue order can have several internal versions.
                // Keep one pending intent, even after a DELETE acknowledgement.
                if let Some(o) = self.orders.values().find(|o| o.cancel_requested &&
                    (o.request.internal_order_id == cancel.internal_order_id ||
                    o.latest().internal_order_id == cancel.internal_order_id)) {
                    eprintln!("aster_cancel merged request_id={nonce} order_id={}", o.venue_id);
                    self.record_timing(&cancel.internal_order_id, nonce, Some(Default::default()));
                    return Ok(None);
                }
                // A PUT never changes the exchange order ID. Cancel that ID
                // immediately even if a private amendment is still pending.
                if let Some((client, order)) = self.orders.iter_mut().find(|(_,o)|
                    o.venue_id != 0 && o.amend.is_some() && !o.cancel_requested
                        && o.latest().internal_order_id == cancel.internal_order_id)
                {
                    let client = client.clone();
                    let buffered = Self::prepare_emergency_cancel(order);
                    for frame in buffered { self.on_stream(&frame)?; }
                    return self.cancel_by_id(client, nonce, Some(cancel.internal_order_id.clone()));
                }
                let order = self
                    .orders
                    .iter_mut()
                    .find(|(_, order)| order.request.internal_order_id == cancel.internal_order_id);
                let Some((client, order)) = order else {
                    if self.closed.has_internal(&cancel.internal_order_id) {
                        self.record_timing(
                            &cancel.internal_order_id,
                            nonce,
                            Some(ActionLifecycleTimestamps::default()),
                        );
                    } else {
                        self.reject_local(
                            &command,
                            nonce,
                            RejectReason::InvalidOrder("unknown Aster order".into()),
                        );
                    }
                    return Ok(None);
                };
                order.begin_cancel();
                let client = client.clone();
                let params = vec![
                    ("symbol", self.symbol.clone()),
                    ("origClientOrderId", client.clone()),
                ];
                (Method::DELETE, client, params)
            }
            _ => {
                self.reject_local(
                    &command,
                    nonce,
                    RejectReason::InvalidOrder(
                        "Aster only supports post-only limit orders and individual cancels".into(),
                    ),
                );
                return Ok(None);
            }
        };
        let priority=match method {
            Method::DELETE if urgent(&self.orders[&client])=>Traffic::Urgent,
            Method::DELETE=>Traffic::Cancel,
            Method::PUT if outward=>Traffic::Outward,
            Method::PUT=>Traffic::Inward,
            _=>Traffic::Submit,
        };
        self.record_timing(command.internal_order_ids()[0], nonce, None);
        let rest = self.rest.clone();
        Ok(Some(Box::pin(async move {
            let params: Vec<_> = params
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            let mut timing = ActionLifecycleTimestamps::default();
            let decision=match &command {
                WorkerCommand::Submit(r)=>Some(r.timestamp),
                WorkerCommand::Replace(r)=>Some(r.submit.timestamp),
                WorkerCommand::Cancel(r)=>Some(r.timestamp),
                _=>None,
            };
            let put = method == Method::PUT;
            let result = rest
                .scheduled(method, ORDER_PATH, &params, nonce, &mut timing, (decision,Some(priority)))
                .await;
            RestResult::Order {
                command,
                client,
                nonce,
                timing,
                put,
                result,
            }
        })))
    }

    fn defer_rest(&mut self, delay: Duration) -> Result<(), String> {
        let until = Instant::now().checked_add(delay).ok_or("invalid Aster rate limit delay")?;
        self.rate_limited_until = self.rate_limited_until.max(Some(until));
        Ok(())
    }

    fn on_rest_result(&mut self, result: RestResult) -> Result<(), String> {
        let (command, client, nonce, timing, put, result) = match result {
            RestResult::Order {
                command,
                client,
                nonce,
                timing,
                put,
                result,
            } => (command, client, nonce, timing, put, result),
            RestResult::RecoveryCancel(client, result, action) => {
                if let Some((id, nonce, timing)) = action {
                    self.record_timing(&id, nonce, Some(timing));
                }
                let Some(order) = self.orders.get_mut(&client) else { return Ok(()) };
                if let Err(error) = &result && let Some(delay) = error.throttle() {
                    order.defer_cancel();
                    return self.defer_rest(delay);
                }
                match result {
                    Ok(reply) if reply.symbol == self.symbol && reply.client_order_id == client
                        && reply.order_id == order.venue_id => {}
                    Ok(_) => return Err("Aster recovery cancel acknowledgement mismatch".into()),
                    Err(RestError::Uncertain(_) | RestError::Rejected { code: Some(-2011 | -2013), .. }) => {}
                    Err(e) => return Err(format!("Aster recovery cancel failed: {e}")),
                }
                order.finish_cancel(true);
                return Ok(());
            }
            RestResult::Reconcile(client, result) => {
                if let Some(order) = self.orders.get_mut(&client) {
                    if let Err(RestError::Uncertain(error)) = &result {
                        order.checking_cancel = false;
                        eprintln!("Aster order reconciliation unavailable: {error}; retrying");
                        return Ok(());
                    }
                    if let Err(error) = &result && let Some(delay) = error.throttle() {
                        order.checking_cancel = false;
                        return self.defer_rest(delay);
                    }
                    let state = result.map_err(|error| error.to_string())?;
                    if state.order.symbol != self.symbol || state.order.client_order_id != client {
                        return Err(
                            "Aster returned the wrong order during cancel reconciliation".into(),
                        );
                    }
                    order.acknowledge(
                        state.order.order_id,
                        state.order.update_time,
                        &self.output,
                    )?;
                    let total = super::orders::number(&state.executed_qty)?;
                    if total > order.cumulative() + 1e-9 && !state.trades.is_empty() {
                        let filled = state.status == "FILLED";
                        let events = order.missing_trades(&self.symbol, &client, state.trades, total, filled)?;
                        eprintln!("Aster replaying {} verified missing trades before position check", events.len());
                        for event in events {
                            order.update(event, &self.output, &mut self.position)?;
                            self.position_revision += 1;
                        }
                        if filled {
                            self.close_order(client);
                            return Ok(());
                        }
                    }
                    if order.still_open(&state.status, &state.executed_qty)? {
                        return Ok(());
                    }
                    order.reconcile_cancel(
                        &state.status,
                        &state.executed_qty,
                        state.order.update_time,
                        &self.output,
                    )?;
                    self.close_order(client);
                }
                return Ok(());
            }
            RestResult::Position(..) | RestResult::Keepalive(..) => unreachable!("handled by the event loop"),
        };

        self.record_timing(command.internal_order_ids()[0], nonce, Some(timing));
        if let Err(error) = &result && let Some(delay) = error.throttle() {
            // Local quote budget contention must not stall a safety DELETE.
            if !matches!(error, RestError::Cooldown(_)) || (!put && !matches!(command,WorkerCommand::Submit(_))) {
                self.defer_rest(delay)?;
            }
        }
        let Some(order) = self.orders.get_mut(&client) else {
            // A private terminal update can beat either REST reply.
            return Ok(());
        };
        if let WorkerCommand::Replace(change) = &command {
            // An earlier stream acknowledgement may already have advanced this
            // same venue ID through another amend. Never undo that transition.
            let second = order.next_amend.as_ref() == Some(change);
            if put {
                order.puts = order.puts.checked_sub(1).ok_or("unexpected Aster PUT reply")?;
            }
            // A late PUT outcome cannot undo the cancellation or retire the parent.
            if order.recovering || order.emergency_cancel { return Ok(()) }
            if !second && order.amend.as_ref() != Some(change) {
                return self.resolve_deferred(&client);
            }
            if !order.cancel_requested {
                match result {
                    Ok(reply) if reply.symbol == self.symbol && reply.client_order_id == client
                        && reply.order_id == order.venue_id => {}
                    Ok(_) => return Err("Aster amend acknowledgement mismatch".into()),
                    // Keep the parent and child pending until the ordered update
                    // arrives. The existing private-update deadline bounds this wait.
                    Err(RestError::Uncertain(_)) => {}
                    Err(error) => {
                        order.refuse(second, reject_reason(error), &self.output, &mut self.closed);
                    }
                }
                return self.resolve_deferred(&client);
            }
        }
        let is_cancel = matches!(command, WorkerCommand::Cancel(_) | WorkerCommand::Replace(_));
        match result {
            Ok(reply) => {
                if reply.symbol != self.symbol || reply.client_order_id != client {
                    return Err("Aster order acknowledgement did not match the request".into());
                }
                order.acknowledge(reply.order_id, reply.update_time, &self.output)?;
                if is_cancel {
                    order.finish_cancel(true);
                }
            }
            Err(error) if is_cancel && error.throttle().is_some() => {
                order.defer_cancel();
            }
            Err(error) if is_cancel => {
                let needs_update = matches!(
                    error,
                    RestError::Uncertain(_)
                        | RestError::Rejected {
                            code: Some(-2011 | -2013),
                            ..
                        }
                );
                if order.finish_cancel(needs_update) {
                    if let Some(change) = order.amend.take() {
                        self.closed.add(String::new(), change.submit.internal_order_id);
                    }
                    self.output
                        .emit_all(command.rejected(now_timestamp_ns(), reject_reason(error)));
                }
            }
            Err(_) if order.venue_id != 0 => {
                // The private stream already identified the accepted order.
            }
            Err(error @ RestError::Uncertain(_)) => return Err(error.to_string()),
            Err(error) => {
                self.output
                    .emit_all(command.rejected(now_timestamp_ns(), reject_reason(error)));
                self.close_order(client);
            }
        }
        Ok(())
    }

    fn close_order(&mut self, client: String) {
        let order = self.orders.remove(&client).expect("order was tracked");
        for change in [order.next_amend, order.amend].into_iter().flatten() {
            self.output.emit(change.replacement().parent_gone(now_timestamp_ns(), None));
            self.closed.add(client.clone(), change.submit.internal_order_id);
        }
        self.closed.add(client, order.request.internal_order_id);
    }

    fn format_order(
        &self,
        price: f64,
        size: f64,
        reduce_only: bool,
    ) -> Result<(String, String), RejectReason> {
        let formatted_price = self.units.format_price(price)?;
        let (steps, formatted_size) = self.units.format_quantity(size)?;
        if !reduce_only {
            self.units
                .check_notional(price, self.units.qty_to_f64(steps))?;
        }
        Ok((formatted_price, formatted_size))
    }

    fn reject_local(&mut self, command: &WorkerCommand, nonce: u64, reason: RejectReason) {
        for id in command.internal_order_ids() {
            self.record_timing(id, nonce, Some(ActionLifecycleTimestamps::default()));
        }
        self.output.emit_all(command.rejected(now_timestamp_ns(), reason));
    }

    // The strategy matches action records to timings in send order. REST
    // responses to retries of one order may come back in a different order.
    fn record_timing(
        &mut self,
        id: &InternalOrderId,
        nonce: u64,
        timing: Option<ActionLifecycleTimestamps>,
    ) {
        let timing = timing.map(|mut t| {
            t.request_id = Some(nonce);
            t.request_sent = Some(t.send_start_ts.is_some());
            t
        });
        let times = self.timings.entry(id.clone()).or_default();
        if let Some((_, entry)) = times.iter_mut().find(|(key, _)| *key == nonce) {
            *entry = timing;
        } else {
            times.push_back((nonce, timing));
        }
        while let Some((_, Some(timing))) = times.front().copied() {
            times.pop_front();
            self.output.time(id.clone(), timing);
        }
        if times.is_empty() {
            self.timings.remove(id);
        }
    }
}

fn is_outward(command:&WorkerCommand,orders:&BTreeMap<String,Order>)->bool {
    let WorkerCommand::Replace(change)=command else{return false};
    let next=&change.submit;
    orders.values().map(Order::latest).any(|old|old.internal_order_id==change.cancel.internal_order_id &&
        (next.quantity<old.quantity || match next.side {
            Side::Buy=>next.price<old.price,
            Side::Sell=>next.price>old.price,
        }))
}

fn command_index(
    commands: &VecDeque<WorkerCommand>,
    in_flight: usize,
    orders: &BTreeMap<String, Order>,
) -> Option<usize> {
    if in_flight >= MAX_REST_IN_FLIGHT {
        return None;
    }
    let mut best=usize::MAX;
    let mut next = None;
    for (index, command) in commands.iter().enumerate() {
        match command {
            WorkerCommand::Cancel(cancel) => {
                // Concurrent connections can deliver DELETE before POST. Only
                // wait for this order's REST or stream acknowledgement. A
                // submit still in the queue can be withdrawn locally.
                let pending = orders.values().any(|order| {
                    (order.venue_id == 0 && order.request.internal_order_id == cancel.internal_order_id)
                        || ((order.cancel_requested || order.latest().internal_order_id != cancel.internal_order_id)
                            && [order.amend.as_ref(), order.next_amend.as_ref()].into_iter().flatten()
                                .any(|change| change.submit.internal_order_id == cancel.internal_order_id))
                }) || commands.iter().any(|queued| matches!(queued, WorkerCommand::Replace(change)
                    if change.submit.internal_order_id == cancel.internal_order_id));
                if !pending {
                    if orders.values().any(|o|o.latest().internal_order_id==cancel.internal_order_id && urgent(o))
                        || now_timestamp_ns().saturating_sub(cancel.timestamp)>=500_000_000 {
                        return Some(index);
                    }
                    if best>1 {best=1; next=Some(index);}
                }
            }
            WorkerCommand::CancelAll(_) => return Some(index),
            // A blocked PUT may still be queued after the private stream has
            // advanced the prior version. Do not dispatch its child first.
            WorkerCommand::Replace(change) if commands.iter().take(index).any(|earlier| {
                matches!(earlier, WorkerCommand::Replace(parent)
                    if parent.submit.internal_order_id == change.cancel.internal_order_id)
            }) => {}
            WorkerCommand::Replace(change) if orders.values().any(|order| {
                order.latest().internal_order_id == change.cancel.internal_order_id
                    && (!order.deferred.is_empty() || order.puts >= 2 || order.cancel_requested || order.next_amend.is_some()
                        || (order.amend.is_some() && order.amend_count >= 9_999))
            }) => {}
            _ if in_flight < MAX_REST_IN_FLIGHT - CANCEL_RESERVE => {
                let rank=if is_outward(command,orders){3}else{4};
                if rank<best {best=rank;next=Some(index);}
            }
            _ => {}
        }
    }
    next
}

fn reject_reason(error: RestError) -> RejectReason {
    let message = error.to_string();
    // A failed final admission check has no HTTP response. Reserve
    // RateLimited for genuine exchange refusals, including -1003/-1015.
    if matches!(error, RestError::Cooldown(_)) {
        return RejectReason::LocalDeferred(message);
    }
    if error.throttle().is_some() { return RejectReason::RateLimited(message); }
    match error {
        RestError::Local(_) => RejectReason::InvalidOrder(message),
        RestError::Rejected {
            code: Some(-5022), ..
        } => RejectReason::PostOnlyWouldCross(message),
        RestError::Rejected {
            code: Some(-1013 | -1111),
            ..
        } => RejectReason::InvalidOrder(message),
        RestError::Rejected {
            code: Some(-4164), ..
        } => RejectReason::BelowMinimumValue(message),
        RestError::Rejected {
            code: Some(-2011 | -2013),
            ..
        } => RejectReason::OrderNotLive(message),
        _ => RejectReason::VenueError(message),
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
