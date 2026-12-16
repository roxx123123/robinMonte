//! Keep cancellations running through private stream gaps and failed position reads.
//! This gate never changes the strategy mode, including a manual stop.
use super::*;

#[derive(Default)]
pub(super) struct PositionGuard {
    retry_at: Option<Instant>,
    mismatch: bool,
}

impl PositionGuard {
    pub(super) fn stream_lost(&mut self) {
        self.retry_at.get_or_insert_with(Instant::now);
    }

    pub(super) fn paused(&self) -> bool {
        self.retry_at.is_some()
    }

    pub(super) fn ready(&self, drained: bool) -> bool {
        self.retry_at
            .is_none_or(|until| drained && Instant::now() >= until)
    }

    pub(super) fn observe(
        &mut self,
        result: Result<f64, RestError>,
        current: bool,
        position: f64,
        tolerance: f64,
    ) -> Result<(), String> {
        let actual = match result {
            Err(error) => {
                let delay = match error.throttle() {
                    Some(delay) => delay,
                    None if matches!(error, RestError::Uncertain(_)) => Duration::from_secs(1),
                    None => return Err(format!("Aster position reconciliation: {error}")),
                };
                self.retry_at = Some(
                    Instant::now()
                        .checked_add(delay)
                        .ok_or("invalid Aster position retry delay")?,
                );
                eprintln!(
                    "Aster position check unavailable: {error}; withholding quotes until reconciled"
                );
                return Ok(());
            }
            Ok(value) => value,
        };
        if !current {
            return Ok(());
        }
        let different = (actual - position).abs() > tolerance;
        if self.mismatch && different {
            return Err("Aster venue position does not reconcile to strategy fills".into());
        }
        self.mismatch = different;
        if !different && self.retry_at.take().is_some() {
            eprintln!("Aster position reconciled and open orders cleared; quote gate released");
        }
        Ok(())
    }
}

pub(super) async fn terminal_state(
    rest: &Rest, symbol: &str, client: &str, id: u64, known: f64,
) -> Result<OrderStatusReply, RestError> {
    let mut state: OrderStatusReply = rest.get_checked(ORDER_PATH, &[
        ("symbol", symbol), ("origClientOrderId", client),
    ]).await?;
    if state.order.order_id == id && id != 0 && state.order.client_order_id == client
        && state.order.symbol == symbol
        && matches!(state.status.as_str(), "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH")
        && state.executed_qty.parse::<f64>().is_ok_and(|q| q > known + 1e-9)
    {
        state.trades = rest.get_checked("/fapi/v3/userTrades", &[
            ("symbol", symbol), ("orderId", &id.to_string()),
        ]).await?;
    }
    Ok(state)
}

pub(super) async fn check_position(
    rest: &Rest,
    symbol: &str,
    since: u64,
    recovering: bool,
) -> Result<f64, RestError> {
    let position = periodic_position(rest, symbol, since).await?;
    if recovering {
        let orders: Vec<OrderReply> = rest.get_checked(OPEN_PATH, &[("symbol", symbol)]).await?;
        if !orders.is_empty() {
            return Err(RestError::Local(
                "Aster reported unexpected open orders during recovery".into(),
            ));
        }
    }
    Ok(position)
}

pub(super) async fn open_stream(rest: &Rest, base: &str) -> Result<Socket, RestError> {
    let key: ListenKey = stream_action(rest, Method::POST).await?;
    if key.listen_key.is_empty()
        || !key
            .listen_key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return Err(RestError::Local("invalid Aster listen key".into()));
    }
    let url = format!("{}/ws/{}", base.trim_end_matches('/'), key.listen_key);
    // The raw websocket error can contain the private listen key.
    connect(&url)
        .await
        .map_err(|_| RestError::Uncertain("Aster private stream connection failed".into()))
}

// Polled alongside order requests, so connection attempts never delay cancels.
pub(super) async fn reconnect(rest: Arc<Rest>, base: String) -> Socket {
    let mut delay = Duration::from_secs(1);
    loop {
        tokio::time::sleep(delay).await;
        match open_stream(&rest, &base).await {
            Ok(mut socket) => {
                // Request a fresh frame without waiting for the periodic ping.
                if matches!(tokio::time::timeout(Duration::from_secs(1),
                    socket.send(Message::Ping(Vec::new().into()))).await, Ok(Ok(()))) {
                    return socket;
                }
                delay = (delay * 2).min(Duration::from_secs(30));
            }
            Err(error) => {
                delay = (delay * 2)
                    .min(Duration::from_secs(30))
                    .max(error.throttle().unwrap_or_default());
                eprintln!("Aster private stream reconnect failed: {error}; retrying in {delay:?}");
            }
        }
    }
}

impl Session {
    pub(super) fn disconnect(&mut self, reason: &str) {
        if self.socket.take().is_some() {
            eprintln!(
                "Aster private stream interrupted: {reason}; pausing quotes and canceling orders"
            );
        }
    }

    pub(super) fn pause_quotes(
        &mut self,
        queued: &mut VecDeque<WorkerCommand>,
    ) -> Result<(), String> {
        // Never replay a quote priced before or during the outage.
        queued.retain(|command| {
            if matches!(
                command,
                WorkerCommand::Submit(_) | WorkerCommand::Replace(_)
            ) {
                for id in command.internal_order_ids() {
                    self.closed.add(String::new(), id.clone());
                }
                // Position guard rejections are known local outcomes, not
                // unobserved network attempts. Preserve per-order FIFO.
                match self.rest.signer.next_nonce() {
                    Ok(nonce) => self.record_timing(
                        command.internal_order_ids()[0], nonce, Some(Default::default()),
                    ),
                    Err(_) => self.output.answered_locally(command),
                }
                self.output.emit_all(command.rejected(
                    now_timestamp_ns(),
                    RejectReason::LocalDeferred("Aster position verification pending".into()),
                ));
                return false;
            }
            true
        });
        let mut buffered = Vec::new();
        for order in self.orders.values_mut() {
            // A POST can still be waiting for its first REST or private acknowledgement.
            if order.venue_id == 0
                || order.cancel_requested
                || order.recovering
                || order.emergency_cancel
            {
                continue;
            }
            order.position_guard_cancel = true;
            buffered.extend(Self::prepare_emergency_cancel(order));
        }
        for frame in buffered {
            self.on_stream(&frame)?;
        }
        Ok(())
    }

    pub(super) fn prepare_emergency_cancel(order: &mut Order) -> Vec<String> {
        // Overlapping PUTs can leave the effective child ambiguous. With one
        // PUT keep consuming its confirmation so fills follow the right child.
        order.recovering = order.next_amend.is_some() || !order.deferred.is_empty();
        order.emergency_cancel = !order.recovering;
        order.cancel_requested = true;
        order.waiting_for = Some(Instant::now());
        order.deferred_deadline = None;
        std::mem::take(&mut order.deferred)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_or_mismatched_reads_do_not_reopen_quotes() {
        let mut guard = PositionGuard::default();
        guard
            .observe(Err(RestError::Uncertain("timeout".into())), true, 1., 0.01)
            .unwrap();
        assert!(guard.paused());
        assert!(!guard.ready(true));
        guard.retry_at = Some(Instant::now());
        assert!(!guard.ready(false));
        assert!(guard.ready(true));
        guard.observe(Ok(1.), false, 1., 0.01).unwrap();
        assert!(guard.paused());
        guard.observe(Ok(0.), true, 1., 0.01).unwrap();
        assert!(guard.paused());
        assert!(guard.observe(Ok(0.), true, 1., 0.01).is_err());
        assert!(
            guard
                .observe(
                    Err(RestError::Local("invalid position".into())),
                    true,
                    1.,
                    0.01
                )
                .is_err()
        );
    }
}
