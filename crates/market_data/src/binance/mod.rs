use crate::background_avro_writer::BackgroundAvroWriter;
use crate::config_refresh::{recv_refresh, spawn_config_watcher};
use crate::level_events::{
    ArchivedTradeSide, Level, LevelPayload, TradeExtra, is_book_trade_type,
    levels_from_string_pairs,
};
use crate::live_publish::{
    BestEffortNatsPublisher, LiveBatcher, LiveEnvelopeHeader, LiveEnvelopeMeta,
    new_publisher_session_id,
};
use crate::recorded_instruments::RECORDED_INSTRUMENTS_ENV;
use crate::recorder_common::{
    ShutdownSignal, WsStr, normalize_symbol, now_timestamp_ns, optional_long_value, optional_value,
    parse_decimal_f64, periodic_images_enabled, timestamp_ms_to_ns,
};
use crate::recorder_websocket::{ReadyFrames, connect_websocket};
use crate::rotating_writer::{RotatingAvroWriter, RotatingWriterSpec};
use anyhow::{Context, Result, anyhow, bail};
#[cfg(test)]
use apache_avro::Codec;
use apache_avro::{Schema, types::Value};
use dotenvy::dotenv;
use futures_util::{Sink, SinkExt, StreamExt, future::try_join_all};
use monte_core::Side;
use monte_venues::{aster, binance};
use serde::{Deserialize, de};
#[cfg(test)]
use serde_json::Value as JsonValue;
use serde_json::{json, value::RawValue};
use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::{Duration, Instant, sleep_until};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

/// The venue as error messages name it.
const VENUE: &str = "Binance";
/// Every field the spot and USD-M book streams send, archived or dropped.
const DEPTH_FIELDS: &[&str] = &[
    "e",
    "E",
    "T",
    "s",
    "ps",
    "U",
    "u",
    "pu",
    "b",
    "a",
    "bids",
    "asks",
    "lastUpdateId",
    "st",
];
/// Every field the spot and USD-M trade streams send, archived or dropped.
const TRADE_FIELDS: &[&str] = &["e", "E", "T", "s", "t", "p", "q", "m", "M", "X", "st"];
const ASTER_TRADE_FIELDS: &[&str] = &["e", "E", "T", "s", "a", "p", "q", "m", "f", "l"];
/// Client WebSocket ping cadence. Binance answers client pings with a pong,
/// so a silent connection fails within [`SILENCE_LIMIT`] instead of hanging
/// indefinitely on a black-holed TCP socket.
const HEARTBEAT_PERIOD: Duration = Duration::from_secs(20);
/// Exit if no WebSocket frame arrives within 3x [`HEARTBEAT_PERIOD`] so the
/// supervisor restarts a half-open connection.
const SILENCE_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });

pub(crate) mod book_sync;
mod config;
mod depth_snapshot;
mod bbo_depth;
mod diff_book;

use config::{BinanceCategory, BookStream, Config, MarketConfig, market_streams};
use diff_book::{DiffBook, SnapshotFetcher, SnapshotResult};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecorderVenue {
    Binance,
    Aster,
}

impl RecorderVenue {
    fn instrument_prefix(self) -> &'static str {
        match self {
            Self::Binance => binance::VENUE,
            Self::Aster => aster::VENUE,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Binance => "Binance",
            Self::Aster => "Aster",
        }
    }

    fn archive_name(self) -> &'static str {
        match self {
            Self::Binance => "binance",
            Self::Aster => "aster",
        }
    }
}

pub async fn run_from_env() -> Result<()> {
    run_recorder(RecorderVenue::Binance).await
}

pub(crate) async fn run_recorder(venue: RecorderVenue) -> Result<()> {
    dotenv().ok();

    let config = Config::for_venue(venue).await?;
    // One writer per venue tree, or per category of it; a backfill uses its
    // own staging root. Claimed here rather than in `Config::from_env`, which
    // the config watcher re-runs: a second claim opens a second descriptor and
    // conflicts with our own lock.
    match config.category {
        Some(category) => crate::archive_lock::claim_category(&config.data_dir, category.as_str())?,
        None => crate::archive_lock::claim(&config.data_dir)?,
    }
    let schema = Box::leak(Box::new(
        Schema::parse_str(include_str!("../../schemas/binance_market_event.avsc"))
            .context("failed to parse Binance Avro schema")?,
    ));
    let apps = CategoryApp::from_config(config, schema)?;
    try_join_all(apps.into_iter().map(CategoryApp::run)).await?;
    Ok(())
}

struct CategoryApp {
    venue: RecorderVenue,
    category: BinanceCategory,
    ws_url: String,
    base_ws_url: String,
    run_seconds: Option<Duration>,
    schema: &'static Schema,
    book_stream: BookStream,
    depth_levels: u16,
    depth_interval: String,
    markets: HashMap<String, MarketRuntime>,
    bbo_markets: HashMap<String, MarketRuntime>,
    /// The book each diff-depth market follows, by symbol; empty on the
    /// partial stream.
    diff_books: HashMap<String, DiffBook>,
    /// Fetches REST snapshots for diff-depth books.
    fetcher: SnapshotFetcher,
    /// Where fetched snapshots arrive; taken by the run loop.
    snapshot_results: Option<UnboundedReceiver<SnapshotResult>>,
    min_event_timestamp_ns: i64,
    subscription_request_id: u64,
    publisher: BestEffortNatsPublisher,
    publisher_session_id: String,
    /// Stream field names already reported by [`CategoryApp::warn_unknown_fields`].
    reported_unknown_fields: HashSet<String>,
}

impl CategoryApp {
    fn from_config(config: Config, schema: &'static Schema) -> Result<Vec<Self>> {
        let venue = config.venue;
        let lookback_ns = config.initial_lookback.as_nanos().min(i64::MAX as u128) as i64;
        let recording_start_ns = now_timestamp_ns()?;
        let min_event_timestamp_ns = recording_start_ns.saturating_sub(lookback_ns);
        let publisher = BestEffortNatsPublisher::from_env(&format!(
            "{}-market-data-writer",
            venue.archive_name()
        ));
        let publisher_session_id = new_publisher_session_id(venue.archive_name());
        let mut apps = Vec::new();
        let http = depth_snapshot::http_client()?;
        for category in [BinanceCategory::Spot, BinanceCategory::Usdm] {
            let mut markets = HashMap::new();
            let mut bbo_markets = HashMap::new();
            for market in config
                .markets
                .iter()
                .filter(|market| market.category == category)
            {
                let runtime = |stream| {
                    MarketRuntime::new(
                        &config,
                        schema,
                        market,
                        stream,
                        publisher.clone(),
                        &publisher_session_id,
                        recording_start_ns,
                    )
                };
                markets.insert(market.symbol.clone(), runtime("events")?);
                if config.record_bbo && category == BinanceCategory::Usdm {
                    bbo_markets.insert(market.symbol.clone(), runtime("bbo")?);
                }
            }
            if markets.is_empty() {
                continue;
            }
            let diff_books = markets
                .keys()
                .filter_map(|symbol| {
                    DiffBook::for_stream(config.book_stream, category)
                        .map(|book| (symbol.clone(), book))
                })
                .collect();
            let ws_url = config.ws_url_for(category, markets.keys())?;
            let (snapshot_sender, snapshot_results) = unbounded_channel();
            apps.push(Self {
                venue,
                category,
                ws_url,
                base_ws_url: config.base_ws_url(category).to_string(),
                run_seconds: config.run_seconds,
                schema,
                book_stream: config.book_stream,
                depth_levels: config.depth_levels,
                depth_interval: config.depth_interval.clone(),
                markets,
                bbo_markets,
                diff_books,
                fetcher: SnapshotFetcher::new(
                    venue,
                    http.clone(),
                    config.rest_url(category).to_string(),
                    category,
                    config.snapshot_limit,
                    snapshot_sender,
                ),
                snapshot_results: Some(snapshot_results),
                min_event_timestamp_ns,
                subscription_request_id: 0,
                reported_unknown_fields: HashSet::new(),
                publisher: publisher.clone(),
                publisher_session_id: publisher_session_id.clone(),
            });
        }
        if apps.is_empty() {
            bail!("the recorded instruments list no {} market", venue.label());
        }
        Ok(apps)
    }

    async fn run(mut self) -> Result<()> {
        let result = self.run_loop().await;
        let flush_result = self.flush_live();
        let close_result = self.close_writers();
        result.and(flush_result).and(close_result)
    }

    async fn run_loop(&mut self) -> Result<()> {
        let mut shutdown = ShutdownSignal::new()?;
        let (mut ws, receive_clock) = connect_websocket(&self.ws_url)
            .await
            .with_context(|| format!("failed to connect {}", self.ws_url))?;

        let stop_at = self.run_seconds.map(|duration| Instant::now() + duration);
        let mut last_message = Instant::now();
        let mut heartbeat =
            tokio::time::interval_at(Instant::now() + HEARTBEAT_PERIOD, HEARTBEAT_PERIOD);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rotate_tick = tokio::time::interval(Duration::from_secs(1));
        rotate_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut book_tick = tokio::time::interval(diff_book::TICK);
        book_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut snapshot_results = self
            .snapshot_results
            .take()
            .context("Binance snapshot results already taken")?;
        // Editing the recorded instruments file adds its new markets.
        let venue = self.venue;
        let mut config_refresh = spawn_config_watcher(&[RECORDED_INSTRUMENTS_ENV], move || {
            Config::for_venue(venue)
        })?;
        loop {
            tokio::select! {
                _ = rotate_tick.tick() => {
                    if last_message.elapsed() > SILENCE_LIMIT {
                        bail!(
                            "{} {} websocket silent for {:?}",
                            venue.label(),
                            self.category.as_str(),
                            last_message.elapsed()
                        );
                    }
                    self.close_expired_writers(now_timestamp_ns()?)?;
                }
                _ = book_tick.tick() => {
                    self.retry_due_snapshots(Instant::now());
                    if periodic_images_enabled() {
                        self.write_due_images(now_timestamp_ns()?)?;
                    }
                }
                Some(result) = snapshot_results.recv() => {
                    self.handle_depth_snapshot(result)?;
                }
                refresh = recv_refresh(&mut config_refresh) => {
                    if let Some(new_config) = refresh {
                        self.refresh_config(&mut ws, new_config).await?;
                    } else {
                        config_refresh = None;
                    }
                }
                _ = shutdown.recv() => break,
                _ = async {
                    if let Some(stop_at) = stop_at {
                        sleep_until(stop_at).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break,
                _ = heartbeat.tick() => {
                    ws.send(Message::Ping(Vec::new().into()))
                        .await
                        .with_context(|| format!("failed to send Binance {} ping", self.category.as_str()))?;
                }
                message = ws.next() => {
                    // Take every frame that is ready before publishing, so the
                    // frames of one socket read go out as one envelope per market.
                    let mut ready = ReadyFrames::new();
                    let mut frame = (message, receive_clock.last_read_ns());
                    loop {
                        let (message, received_timestamp_ns) = frame;
                        let Some(message) = message else {
                            bail!("{} websocket closed for {}", venue.label(), self.category.as_str());
                        };
                        last_message = Instant::now();
                        match message.context("Binance websocket error")? {
                            Message::Text(text) => self.handle_text(&text, received_timestamp_ns)?,
                            Message::Binary(bytes) => {
                                let text = std::str::from_utf8(&bytes)
                                    .context("Binance websocket binary message is not UTF-8")?;
                                self.handle_text(text, received_timestamp_ns)?;
                            }
                            Message::Ping(payload) => {
                                ws.send(Message::Pong(payload)).await.context("failed to send Binance pong")?;
                            }
                            Message::Close(frame) => bail!(
                                "{} {} websocket closed by the venue: {frame:?}",
                                venue.label(),
                                self.category.as_str()
                            ),
                            Message::Pong(_) | Message::Frame(_) => {}
                        }
                        let Some(next) = ready.next(&mut ws, &receive_clock) else {
                            break;
                        };
                        frame = (next.message, next.received_ns);
                    }
                }
            }
            // Publish what the frames, timers and snapshots just handled gathered.
            self.flush_live()?;
        }

        Ok(())
    }

    async fn refresh_config<S>(&mut self, ws: &mut S, new_config: Config) -> Result<()>
    where
        S: Sink<Message, Error = WsError> + Unpin,
    {
        if new_config.base_ws_url(self.category) != self.base_ws_url
            || new_config.book_stream != self.book_stream
            || new_config.depth_levels != self.depth_levels
            || new_config.depth_interval != self.depth_interval
        {
            eprintln!(
                "Binance websocket or depth settings changed; restart required to apply connection settings"
            );
            return Ok(());
        }

        let new_markets = new_config
            .markets
            .iter()
            .filter(|market| {
                market.category == self.category && !self.markets.contains_key(&market.symbol)
            })
            .cloned()
            .collect::<Vec<_>>();
        for market in new_markets {
            self.subscribe_market(ws, &market).await?;
            self.add_market(&new_config, market.clone())?;
            eprintln!(
                "hot-added Binance {} market {}",
                self.category.as_str(),
                market.symbol
            );
        }
        Ok(())
    }

    async fn subscribe_market<S>(&mut self, ws: &mut S, market: &MarketConfig) -> Result<()>
    where
        S: Sink<Message, Error = WsError> + Unpin,
    {
        self.subscription_request_id += 1;
        ws.send(Message::Text(
            json!({
                "method": "SUBSCRIBE",
                "params": self.market_streams(&market.symbol),
                "id": self.subscription_request_id,
            })
            .to_string()
            .into(),
        ))
        .await
        .with_context(|| format!("failed to subscribe Binance {}", market.symbol))?;
        Ok(())
    }

    fn add_market(&mut self, config: &Config, market: MarketConfig) -> Result<()> {
        let recording_start_ns = now_timestamp_ns()?;
        let runtime = |stream| {
            MarketRuntime::new(
                config,
                self.schema,
                &market,
                stream,
                self.publisher.clone(),
                &self.publisher_session_id,
                recording_start_ns,
            )
        };
        self.markets
            .insert(market.symbol.clone(), runtime("events")?);
        if !self.bbo_markets.is_empty() {
            self.bbo_markets
                .insert(market.symbol.clone(), runtime("bbo")?);
        }
        if let Some(book) = DiffBook::for_stream(self.book_stream, self.category) {
            self.diff_books.insert(market.symbol.clone(), book);
        }
        Ok(())
    }

    fn market_streams(&self, symbol: &str) -> Vec<String> {
        market_streams(
            self.venue,
            self.book_stream,
            !self.bbo_markets.is_empty(),
            self.depth_levels,
            &self.depth_interval,
            symbol,
        )
    }

    fn close_expired_writers(&mut self, now_ns: i64) -> Result<()> {
        for market in self
            .markets
            .values_mut()
            .chain(self.bbo_markets.values_mut())
        {
            market.writer.close_expired(now_ns)?;
        }
        Ok(())
    }

    /// Publishes every market's gathered live envelope, then queues the
    /// archive rows held for it.
    fn flush_live(&mut self) -> Result<()> {
        for market in self
            .markets
            .values_mut()
            .chain(self.bbo_markets.values_mut())
        {
            market.live.flush();
            if let Some(merged) = &mut market.bbo_depth {
                merged.live.flush();
            }
        }
        for market in self
            .markets
            .values_mut()
            .chain(self.bbo_markets.values_mut())
        {
            market.writer.release()?;
        }
        Ok(())
    }

    fn close_writers(&mut self) -> Result<()> {
        for market in self
            .markets
            .values_mut()
            .chain(self.bbo_markets.values_mut())
        {
            market.writer.close()?;
        }
        Ok(())
    }

    fn handle_text(&mut self, text: &str, received_timestamp_ns: i64) -> Result<()> {
        let envelope: WsCombinedEnvelope = match serde_json::from_str(text) {
            Ok(envelope) => envelope,
            Err(error) if self.venue == RecorderVenue::Aster => {
                let reply: serde_json::Value = serde_json::from_str(text)?;
                if reply.get("result").is_some_and(serde_json::Value::is_null)
                    && reply.get("id").is_some()
                {
                    return Ok(());
                }
                return Err(error).with_context(|| format!("bad Aster websocket message {text}"));
            }
            Err(error) => {
                return Err(error).with_context(|| format!("bad Binance websocket message {text}"));
            }
        };
        let stream = envelope.stream.to_ascii_lowercase();
        // Fields are checked after the message is published: a scan of a
        // large diff costs about as much as decoding it.
        if stream.contains("@depth") {
            let result = self.handle_depth(stream, envelope.data.get(), received_timestamp_ns);
            self.warn_unknown_fields("depth", envelope.data, DEPTH_FIELDS);
            result
        } else if stream.ends_with("@bookticker") {
            self.handle_bbo(envelope.data.get(), received_timestamp_ns)
        } else if stream.contains("@trade")
            || (self.venue == RecorderVenue::Aster && stream.ends_with("@aggtrade"))
        {
            let result = self.handle_trade(envelope.data.get(), received_timestamp_ns);
            let known = match self.venue {
                RecorderVenue::Binance => TRADE_FIELDS,
                RecorderVenue::Aster => ASTER_TRADE_FIELDS,
            };
            self.warn_unknown_fields("trade", envelope.data, known);
            result
        } else {
            Ok(())
        }
    }

    /// Report a field Binance has started sending that the recorder does not
    /// know, once per stream and name. Every field it does know is archived
    /// (`schemas/binance_market_event.avsc`) or listed as dropped in
    /// `docs/venues/market-data/binance.md`, so a new one is worth a look.
    fn warn_unknown_fields(&mut self, stream: &str, data: &RawValue, known: &[&str]) {
        for name in unknown_fields(data, known) {
            if self
                .reported_unknown_fields
                .insert(format!("{}/{stream}/{name}", self.category.as_str()))
            {
                eprintln!(
                    "{} {} {stream} stream sent unknown field {name}",
                    self.venue.label(),
                    self.category.as_str()
                );
            }
        }
    }

    fn handle_depth(
        &mut self,
        stream: String,
        data: &str,
        received_timestamp_ns: i64,
    ) -> Result<()> {
        let symbol = stream_symbol(&stream)?;
        let data: WsDepth =
            serde_json::from_str(data).context("failed to decode Binance depth message")?;
        if self.book_stream == BookStream::Diff {
            return self.handle_depth_diff(symbol, data, received_timestamp_ns);
        }
        let timestamp_ns = data
            .transaction_time_ms
            .or(data.event_time_ms)
            .map(|value| timestamp_ms_to_ns(VENUE, value))
            .transpose()?
            .unwrap_or(received_timestamp_ns);
        // Unlike trades, partial-depth book snapshots are not dropped as older
        // than the lookback: a quiet market's initial snapshot may carry an
        // older venue timestamp, and dropping it leaves the book unseeded.
        let Some(market) = self.markets.get_mut(&symbol) else {
            return Ok(());
        };
        market.append_event(BinanceEvent {
            timestamp_ns,
            event_timestamp_ns: data
                .event_time_ms
                .map(|value| timestamp_ms_to_ns(VENUE, value))
                .transpose()?,
            received_timestamp_ns,
            category: self.category,
            symbol,
            source_sequence: data
                .last_update_id
                .or(data.final_update_id)
                .or(data.update_id),
            first_update_id: data.update_id,
            previous_final_update_id: data.previous_final_update_id,
            st: data.st,
            payload: BinancePayload::Snapshot {
                bids: levels_from_ws(data.bids, "depth bid")?,
                asks: levels_from_ws(data.asks, "depth ask")?,
            },
        })
    }

    fn handle_bbo(&mut self, data: &str, received_timestamp_ns: i64) -> Result<()> {
        let ticker: WsBookTicker =
            serde_json::from_str(data).context("invalid bookTicker message")?;
        let symbol = normalize_symbol(&ticker.symbol);
        if let Some(market) = self.bbo_markets.get_mut(&symbol) {
            let event = ticker.into_event(symbol, received_timestamp_ns)?;
            if let Some(merged) = self.markets.get_mut(&event.symbol).and_then(|m| m.bbo_depth.as_mut()) {
                merged.ticker(&event);
            }
            market.append_event(event)?;
        }
        Ok(())
    }

    fn handle_trade(&mut self, data: &str, received_timestamp_ns: i64) -> Result<()> {
        let trade: WsTrade =
            serde_json::from_str(data).context("failed to decode Binance trade message")?;
        let symbol = normalize_symbol(&trade.symbol);
        let Some(market) = self.markets.get_mut(&symbol) else {
            return Ok(());
        };
        let timestamp_ns = timestamp_ms_to_ns(VENUE, trade.trade_time_ms)?;
        if timestamp_ns < self.min_event_timestamp_ns {
            return Ok(());
        }
        // Every trade is archived and numbered, including the ones that did
        // not print on the book: the filter lives where replay can apply it
        // too (`LevelPayload::live_updates`), so a recording outlives a
        // change to it.
        market.append_event(BinanceEvent {
            timestamp_ns,
            event_timestamp_ns: trade
                .event_time_ms
                .map(|value| timestamp_ms_to_ns(VENUE, value))
                .transpose()?,
            received_timestamp_ns,
            category: self.category,
            symbol,
            source_sequence: Some(trade.trade_id),
            first_update_id: None,
            previous_final_update_id: None,
            st: trade.st,
            payload: BinancePayload::Trade {
                side: side_from_buyer_is_maker(trade.buyer_is_maker),
                price: parse_decimal_f64(VENUE, &trade.price, "trade price")?,
                size: parse_decimal_f64(VENUE, &trade.quantity, "trade quantity")?,
                trade_id: trade.trade_id.to_string(),
                extra: BinanceTradeExtra {
                    buyer_is_maker: trade.buyer_is_maker,
                    trade_type: trade.trade_type,
                    ignore: trade.ignore,
                    trade_range: trade.first_trade_id.zip(trade.last_trade_id),
                },
            },
        })
    }
}

struct MarketRuntime {
    /// The live envelope the events of the current socket read gather in.
    live: LiveBatcher,
    bbo_depth: Option<bbo_depth::BboDepth>,
    writer: BackgroundAvroWriter,
}

impl MarketRuntime {
    fn new(
        config: &Config,
        schema: &'static Schema,
        market: &MarketConfig,
        stream: &'static str,
        publisher: BestEffortNatsPublisher,
        session: &str,
        recording_start_ns: i64,
    ) -> Result<Self> {
        let mut meta = LiveEnvelopeMeta::new(
            config.venue.instrument_prefix(),
            &market.instrument_symbol,
            0,
            session,
            0,
            0,
        );
        meta.market_type = Some(market.category.as_str().to_string());
        if stream == "bbo" {
            meta.channel = stream.to_string();
        }
        let live = LiveBatcher::new(publisher.clone(), LiveEnvelopeHeader::new(&meta));
        let bbo_depth = (config.venue == RecorderVenue::Aster && stream == "events").then(|| {
            meta.channel = crate::live_consume::ASTER_BBO_DEPTH.to_owned();
            bbo_depth::BboDepth::new(LiveBatcher::new(publisher, LiveEnvelopeHeader::new(&meta)))
        });
        Ok(Self {
            live,
            bbo_depth,
            writer: new_background(config, schema, market, stream, recording_start_ns)?,
        })
    }

    fn append_event(&mut self, event: BinanceEvent) -> Result<()> {
        if let Some(merged) = &mut self.bbo_depth
            && matches!(event.payload, BinancePayload::Trade { .. })
        {
            merged.trade(&event);
        }
        let sequence_number = self.publish(&event);
        self.archive(event, sequence_number)
    }

    /// Publish a synthetic minute book image stamped with the receive time of
    /// the last venue book message applied to it, while archiving it at `event`'s
    /// wall-clock `received_timestamp_ns` so segment rotation and replay ordering
    /// stay monotonic.
    fn append_minute_image(&mut self, event: BinanceEvent, live_received_ns: i64) -> Result<()> {
        let updates = event.payload.live_updates(ArchivedTradeSide::Aggressor);
        let sequence_number = self.live.add(
            live_received_ns,
            live_received_ns,
            event.source_sequence,
            updates,
        );
        self.archive(event, sequence_number)
    }

    /// Add `event` to the live envelope of its socket read, before anything
    /// else is done with it: the live stream should not wait on the local
    /// book or the archive. Returns the envelope's sequence number, which
    /// [`Self::archive`] takes.
    fn publish(&mut self, event: &BinanceEvent) -> i64 {
        let updates = event.payload.live_updates(ArchivedTradeSide::Aggressor);
        self.live.add(
            event.timestamp_ns,
            event.received_timestamp_ns,
            event.source_sequence,
            updates,
        )
    }

    /// Queue `event`'s archive row. The writer thread builds it: a large
    /// diff's row costs more than publishing it, and this thread reads the
    /// next message once it returns.
    fn archive(&mut self, event: BinanceEvent, sequence_number: i64) -> Result<()> {
        // Files segment on receive time, the clock a live strategy ran on.
        let timestamp_ns = event.received_timestamp_ns;
        // Held until the envelope is published (`flush_live`): queueing
        // it wakes the writer thread, which the live stream must not wait on.
        self.writer
            .hold_with(timestamp_ns, move || event.to_avro(sequence_number));
        Ok(())
    }
}

#[derive(Clone)]
struct BinanceEvent {
    timestamp_ns: i64,
    event_timestamp_ns: Option<i64>,
    received_timestamp_ns: i64,
    category: BinanceCategory,
    symbol: String,
    source_sequence: Option<i64>,
    first_update_id: Option<i64>,
    previous_final_update_id: Option<i64>,
    st: Option<i32>,
    payload: BinancePayload,
}

impl BinanceEvent {
    fn to_avro(self, sequence_number: i64) -> Value {
        let event_type = self.payload.event_type();
        let payload = self.payload.to_avro();
        Value::Record(vec![
            ("eventType".to_string(), event_type),
            ("sequenceNumber".to_string(), Value::Long(sequence_number)),
            (
                "sourceSequence".to_string(),
                optional_long_value(self.source_sequence),
            ),
            (
                "eventTimestampNs".to_string(),
                optional_long_value(self.event_timestamp_ns),
            ),
            ("timestampNs".to_string(), Value::Long(self.timestamp_ns)),
            (
                "receivedTimestampNs".to_string(),
                Value::Long(self.received_timestamp_ns),
            ),
            (
                "category".to_string(),
                Value::String(self.category.as_str().to_string()),
            ),
            ("symbol".to_string(), Value::String(self.symbol)),
            (
                "firstUpdateId".to_string(),
                optional_long_value(self.first_update_id),
            ),
            (
                "previousFinalUpdateId".to_string(),
                optional_long_value(self.previous_final_update_id),
            ),
            ("st".to_string(), optional_value(self.st.map(Value::Int))),
            ("payload".to_string(), payload),
        ])
    }
}

type BinancePayload = LevelPayload<BinanceTradeExtra>;

#[derive(Clone)]
struct BinanceTradeExtra {
    buyer_is_maker: bool,
    /// USD-M `X`; `None` on spot, which sends no trade type.
    trade_type: Option<String>,
    /// Spot `M`; `None` on USD-M, which does not send it.
    ignore: Option<bool>,
    trade_range: Option<(i64, i64)>,
}

impl TradeExtra for BinanceTradeExtra {
    fn avro_fields(self) -> Vec<(String, Value)> {
        vec![
            (
                "buyerIsMaker".to_string(),
                Value::Boolean(self.buyer_is_maker),
            ),
            (
                "tradeType".to_string(),
                optional_value(self.trade_type.map(Value::String)),
            ),
            (
                "ignore".to_string(),
                optional_value(self.ignore.map(Value::Boolean)),
            ),
            (
                "firstTradeId".to_string(),
                optional_long_value(self.trade_range.map(|range| range.0)),
            ),
            (
                "lastTradeId".to_string(),
                optional_long_value(self.trade_range.map(|range| range.1)),
            ),
        ]
    }

    fn is_book_trade(&self) -> bool {
        is_book_trade_type(self.trade_type.as_deref())
    }
}

#[derive(Deserialize)]
struct WsCombinedEnvelope<'a> {
    stream: String,
    /// Decoded once the stream says what it holds.
    #[serde(borrow)]
    data: &'a RawValue,
}

#[derive(Deserialize)]
struct WsDepth<'a> {
    #[serde(rename = "E", default)]
    event_time_ms: Option<i64>,
    #[serde(rename = "T", default)]
    transaction_time_ms: Option<i64>,
    #[serde(rename = "lastUpdateId", default)]
    last_update_id: Option<i64>,
    #[serde(rename = "u", default)]
    final_update_id: Option<i64>,
    #[serde(rename = "U", default)]
    update_id: Option<i64>,
    #[serde(rename = "bids", alias = "b", default, borrow)]
    bids: Vec<[WsStr<'a>; 2]>,
    #[serde(rename = "asks", alias = "a", default, borrow)]
    asks: Vec<[WsStr<'a>; 2]>,
    #[serde(rename = "pu", default)]
    previous_final_update_id: Option<i64>,
    #[serde(rename = "st", default)]
    st: Option<i32>,
}

#[derive(Deserialize)]
struct WsTrade {
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "E", default)]
    event_time_ms: Option<i64>,
    #[serde(rename = "t", alias = "a")]
    trade_id: i64,
    #[serde(rename = "f", default)]
    first_trade_id: Option<i64>,
    #[serde(rename = "l", default)]
    last_trade_id: Option<i64>,
    #[serde(rename = "p")]
    price: String,
    #[serde(rename = "q")]
    quantity: String,
    #[serde(rename = "T")]
    trade_time_ms: i64,
    #[serde(rename = "m")]
    buyer_is_maker: bool,
    /// USD-M only: `MARKET` for an order-book trade. `NA` trades carry a zero
    /// price and size; insurance fund and ADL trades are not order-book trades
    /// either. See `docs/venues/market-data/binance.md`.
    #[serde(rename = "X", default)]
    trade_type: Option<String>,
    /// Spot only: Binance documents it as "Ignore".
    #[serde(rename = "M", default)]
    ignore: Option<bool>,
    #[serde(rename = "st", default)]
    st: Option<i32>,
}

#[derive(Deserialize)]
struct WsBookTicker {
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "u")]
    update_id: i64,
    #[serde(rename = "E")]
    event_time_ms: i64,
    #[serde(rename = "T")]
    transaction_time_ms: i64,
    #[serde(rename = "b")]
    bid_price: String,
    #[serde(rename = "B")]
    bid_size: String,
    #[serde(rename = "a")]
    ask_price: String,
    #[serde(rename = "A")]
    ask_size: String,
    st: Option<i32>,
}

impl WsBookTicker {
    fn into_event(self, symbol: String, received_timestamp_ns: i64) -> Result<BinanceEvent> {
        Ok(BinanceEvent {
            timestamp_ns: timestamp_ms_to_ns("bookTicker T", self.transaction_time_ms)?,
            event_timestamp_ns: Some(timestamp_ms_to_ns("bookTicker E", self.event_time_ms)?),
            received_timestamp_ns,
            category: BinanceCategory::Usdm,
            symbol,
            source_sequence: Some(self.update_id),
            first_update_id: None,
            previous_final_update_id: None,
            st: self.st,
            payload: BinancePayload::Snapshot {
                bids: levels_from_ws(vec![[self.bid_price, self.bid_size]], "bookTicker bid")?,
                asks: levels_from_ws(vec![[self.ask_price, self.ask_size]], "bookTicker ask")?,
            },
        })
    }
}

/// One background rotating writer per market and stream.
fn new_background(
    config: &Config,
    schema: &'static Schema,
    market: &MarketConfig,
    stream: &'static str,
    recording_start_ns: i64,
) -> Result<BackgroundAvroWriter> {
    let venue = config.venue;
    RotatingAvroWriter::spawn(
        match venue {
            RecorderVenue::Binance => "binance-avro-writer",
            RecorderVenue::Aster => "aster-avro-writer",
        },
        RotatingWriterSpec {
            schema,
            codec: config.avro_codec.codec(),
            dataset_dir: config.data_dir.join(market.category.as_str()).join(stream),
            market_dir: market.symbol.clone(),
            metadata: vec![
                ("dataset_kind".to_string(), stream.to_string()),
                ("exchange".to_string(), venue.archive_name().to_string()),
                ("category".to_string(), market.category.as_str().to_string()),
                ("symbol".to_string(), market.symbol.clone()),
                (
                    "instrument".to_string(),
                    format!("{}.{}", venue.instrument_prefix(), market.instrument_symbol),
                ),
                (
                    "market_definition".to_string(),
                    market.definition_json.clone(),
                ),
                ("schema_version".to_string(), "v1".to_string()),
            ],
            recording_start_ns,
            segment_duration: config.segment_duration,
            label: venue.label(),
        },
    )
}

/// Levels sent as `[price, size]` strings, owned or borrowed.
fn levels_from_ws<S: Deref<Target = str>>(values: Vec<[S; 2]>, field: &str) -> Result<Vec<Level>> {
    levels_from_string_pairs(VENUE, values, field)
}

fn side_from_buyer_is_maker(buyer_is_maker: bool) -> Side {
    if buyer_is_maker {
        Side::Sell
    } else {
        Side::Buy
    }
}

/// The names in `data` that are not in `known`, read from its keys without
/// building it; none if it is not an object.
fn unknown_fields(data: &RawValue, known: &[&str]) -> Vec<String> {
    struct UnknownKeys<'k>(&'k [&'k str]);

    impl<'de> de::Visitor<'de> for UnknownKeys<'_> {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a JSON value")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut unknown = Vec::new();
            while let Some(name) = map.next_key::<WsStr<'de>>()? {
                map.next_value::<de::IgnoredAny>()?;
                if !self.0.contains(&&*name) && !unknown.iter().any(|seen| *seen == *name) {
                    unknown.push(name.0.into_owned());
                }
            }
            unknown.sort();
            Ok(unknown)
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(Vec::new())
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(data.get());
    de::Deserializer::deserialize_any(&mut deserializer, UnknownKeys(known)).unwrap_or_default()
}

fn stream_symbol(stream: &str) -> Result<String> {
    let symbol = stream
        .split_once('@')
        .map(|(symbol, _)| symbol)
        .ok_or_else(|| anyhow!("Binance stream missing symbol: {stream}"))?;
    Ok(normalize_symbol(symbol))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level_events::LevelChange;
    use std::fs;

    fn sample_events() -> Vec<BinanceEvent> {
        vec![
            BinanceEvent {
                timestamp_ns: 1_000,
                event_timestamp_ns: Some(1_500),
                received_timestamp_ns: 2_000,
                category: BinanceCategory::Usdm,
                symbol: "MONUSDT".to_string(),
                source_sequence: Some(42),
                first_update_id: Some(40),
                previous_final_update_id: Some(39),
                st: Some(1),
                payload: BinancePayload::Snapshot {
                    bids: vec![
                        Level {
                            price: 100.0,
                            size: 2.0,
                        },
                        Level {
                            price: 99.5,
                            size: 0.25,
                        },
                    ],
                    asks: vec![
                        Level {
                            price: 100.0,
                            size: 2.0,
                        },
                        Level {
                            price: 99.5,
                            size: 0.25,
                        },
                    ],
                },
            },
            BinanceEvent {
                timestamp_ns: 1_000,
                event_timestamp_ns: Some(1_500),
                received_timestamp_ns: 2_000,
                category: BinanceCategory::Usdm,
                symbol: "MONUSDT".to_string(),
                source_sequence: Some(42),
                first_update_id: None,
                previous_final_update_id: None,
                st: Some(1),
                payload: BinancePayload::Trade {
                    side: Side::Sell,
                    price: 100.5,
                    size: 1.5,
                    trade_id: "t1".to_string(),
                    extra: BinanceTradeExtra {
                        buyer_is_maker: true,
                        trade_type: Some("MARKET".to_string()),
                        ignore: None,
                        trade_range: None,
                    },
                },
            },
            // A trade Binance did not print a price or size for.
            BinanceEvent {
                timestamp_ns: 1_000,
                event_timestamp_ns: Some(1_500),
                received_timestamp_ns: 2_000,
                category: BinanceCategory::Usdm,
                symbol: "MONUSDT".to_string(),
                source_sequence: Some(43),
                first_update_id: None,
                previous_final_update_id: None,
                st: Some(1),
                payload: BinancePayload::Trade {
                    side: Side::Buy,
                    price: 0.0,
                    size: 0.0,
                    trade_id: "t2".to_string(),
                    extra: BinanceTradeExtra {
                        buyer_is_maker: false,
                        trade_type: Some("NA".to_string()),
                        ignore: None,
                        trade_range: None,
                    },
                },
            },
            // A trade with a price and a size that still did not print on the
            // book, so only its trade type can tell.
            BinanceEvent {
                timestamp_ns: 1_000,
                event_timestamp_ns: Some(1_500),
                received_timestamp_ns: 2_000,
                category: BinanceCategory::Usdm,
                symbol: "MONUSDT".to_string(),
                source_sequence: Some(44),
                first_update_id: None,
                previous_final_update_id: None,
                st: Some(1),
                payload: BinancePayload::Trade {
                    side: Side::Buy,
                    price: 99.0,
                    size: 2.0,
                    trade_id: "t3".to_string(),
                    extra: BinanceTradeExtra {
                        buyer_is_maker: false,
                        trade_type: Some("INSURANCE_FUND".to_string()),
                        ignore: None,
                        trade_range: None,
                    },
                },
            },
            // Spot: no trade type, no `st`, and `M` in place of `X`.
            BinanceEvent {
                timestamp_ns: 1_000,
                event_timestamp_ns: Some(1_500),
                received_timestamp_ns: 2_000,
                category: BinanceCategory::Spot,
                symbol: "MONUSDT".to_string(),
                source_sequence: Some(42),
                first_update_id: None,
                previous_final_update_id: None,
                st: None,
                payload: BinancePayload::Trade {
                    side: Side::Buy,
                    price: 100.5,
                    size: 1.5,
                    trade_id: "t4".to_string(),
                    extra: BinanceTradeExtra {
                        buyer_is_maker: false,
                        trade_type: None,
                        ignore: Some(true),
                        trade_range: None,
                    },
                },
            },
        ]
    }

    fn ws_trade(json: &str) -> WsTrade {
        serde_json::from_str(json).unwrap()
    }

    fn trade_extra(trade: WsTrade) -> BinanceTradeExtra {
        BinanceTradeExtra {
            buyer_is_maker: trade.buyer_is_maker,
            trade_type: trade.trade_type,
            ignore: trade.ignore,
            trade_range: trade.first_trade_id.zip(trade.last_trade_id),
        }
    }

    #[test]
    fn only_market_trades_print_on_the_book() {
        let usdm = |kind: &str| {
            trade_extra(ws_trade(&format!(
                r#"{{"e":"trade","E":1,"T":1,"s":"ETHUSDT","t":7,"p":"0","q":"0","X":"{kind}","m":false,"st":1}}"#
            )))
        };
        assert!(usdm("MARKET").is_book_trade());
        assert!(!usdm("NA").is_book_trade());
        assert!(!usdm("INSURANCE_FUND").is_book_trade());
        assert!(!usdm("ADL").is_book_trade());
        // Spot trades carry no trade type, so they all print.
        let spot = trade_extra(ws_trade(
            r#"{"e":"trade","E":1,"s":"BTCUSDT","t":7,"p":"1","q":"1","T":1,"m":false,"M":true}"#,
        ));
        assert!(spot.is_book_trade());
        assert_eq!(spot.ignore, Some(true));
    }

    /// Read from the raw keys, unknown names come out as the `Value` map
    /// listed them: sorted, once each, and none for a non-object.
    #[test]
    fn unknown_fields_match_the_value_map() {
        for json in [
            r#"{"zz":1,"e":"trade","aa":{"x":[1]},"p":"1"}"#,
            r#"{"zz":1,"zz":2}"#,
            r#"{"\u007a":1}"#,
            r#"[1,2]"#,
            r#""text""#,
            r#"null"#,
            r#"{}"#,
        ] {
            let value: JsonValue = serde_json::from_str(json).unwrap();
            let expected: Vec<String> = value
                .as_object()
                .into_iter()
                .flat_map(|fields| fields.keys())
                .filter(|name| !TRADE_FIELDS.contains(&name.as_str()))
                .cloned()
                .collect();
            let raw: &RawValue = serde_json::from_str(json).unwrap();
            assert_eq!(unknown_fields(raw, TRADE_FIELDS), expected, "{json}");
        }
    }

    #[test]
    fn the_known_field_lists_cover_every_field_the_streams_send() {
        fn message(json: &str) -> &RawValue {
            serde_json::from_str(json).unwrap()
        }
        for json in [
            r#"{"e":"trade","E":1,"T":1,"s":"ETHUSDT","t":7,"p":"1","q":"1","X":"MARKET","m":false,"st":1}"#,
            r#"{"e":"trade","E":1,"s":"BTCUSDT","t":7,"p":"1","q":"1","T":1,"m":false,"M":true}"#,
        ] {
            assert!(
                unknown_fields(message(json), TRADE_FIELDS).is_empty(),
                "{json}"
            );
        }
        for json in [
            r#"{"e":"depthUpdate","E":1,"T":1,"s":"ETHUSDT","ps":"ETHUSDT","U":10,"u":12,"pu":9,"b":[],"a":[],"st":1}"#,
            r#"{"lastUpdateId":10,"bids":[],"asks":[]}"#,
        ] {
            assert!(
                unknown_fields(message(json), DEPTH_FIELDS).is_empty(),
                "{json}"
            );
        }
        assert_eq!(
            unknown_fields(message(r#"{"e":"trade","zz":1}"#), TRADE_FIELDS),
            vec!["zz"]
        );
    }

    #[test]
    fn usdm_streams_archive_the_fields_the_recorder_reads() {
        let trade = ws_trade(
            r#"{"e":"trade","E":2,"T":1,"s":"ETHUSDT","t":7,"p":"1","q":"1","X":"MARKET","m":false,"st":1}"#,
        );
        assert_eq!(trade.event_time_ms, Some(2));
        assert_eq!(trade.st, Some(1));
        let depth: WsDepth = serde_json::from_str(
            r#"{"e":"depthUpdate","E":2,"T":1,"s":"ETHUSDT","U":10,"u":12,"pu":9,"b":[],"a":[],"st":1}"#,
        )
        .unwrap();
        assert_eq!(depth.update_id, Some(10));
        assert_eq!(depth.previous_final_update_id, Some(9));
        assert_eq!(depth.st, Some(1));
    }

    #[test]
    fn an_archived_trade_replays_only_when_it_printed_on_the_book() {
        use monte_core::InstrumentId;

        let schema =
            Schema::parse_str(include_str!("../../schemas/binance_market_event.avsc")).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "binance-archive-{}-{}",
            std::process::id(),
            now_timestamp_ns().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.avro");
        let mut writer = apache_avro::Writer::with_codec(&schema, Vec::new(), Codec::Null);
        for (sequence_number, event) in sample_events().into_iter().enumerate() {
            writer
                .append(event.to_avro(sequence_number as i64))
                .unwrap();
        }
        fs::write(&path, writer.into_inner().unwrap()).unwrap();

        let updates = crate::replay::replay_binance_archive_file(
            &path,
            &InstrumentId::from("BINANCE.MONUSDTP"),
        )
        .unwrap();
        fs::remove_dir_all(&dir).unwrap();

        // The snapshot, the `MARKET` trade and the spot trade; the `NA` and
        // `INSURANCE_FUND` trades print nothing.
        assert_eq!(updates.len(), 3, "{updates:?}");
        assert!(updates[0].as_book_snapshot().is_some());
        let prices = updates[1..]
            .iter()
            .map(|update| update.as_trade_update().unwrap().price)
            .collect::<Vec<_>>();
        assert_eq!(prices, vec![100.5, 100.5]);
        // Replayed on receive time, with the venue's time beside it for a
        // simulator on venue time.
        for update in &updates {
            assert_eq!(update.timestamp(), 2_000);
            assert_eq!(update.header.venue_timestamp_ns, Some(1_000));
        }
    }

    /// A USD-M MONUSDT event received at `received_timestamp_ns`.
    fn event_at(received_timestamp_ns: i64, payload: BinancePayload) -> BinanceEvent {
        BinanceEvent {
            timestamp_ns: received_timestamp_ns,
            event_timestamp_ns: None,
            received_timestamp_ns,
            category: BinanceCategory::Usdm,
            symbol: "MONUSDT".to_string(),
            source_sequence: None,
            first_update_id: None,
            previous_final_update_id: None,
            st: None,
            payload,
        }
    }

    /// Write `events` as the segment `start_ns..end_ns` of MONUSDT under `root`.
    fn write_segment(
        root: &std::path::Path,
        start_ns: i64,
        end_ns: i64,
        events: Vec<BinanceEvent>,
    ) {
        let schema =
            Schema::parse_str(include_str!("../../schemas/binance_market_event.avsc")).unwrap();
        // Written as before definitions: the market directory's sidecar names it.
        crate::replay::recorded_markets::write_legacy_market(
            &root.join("binance/usdm/events/MONUSDT"),
            "binance",
            "BINANCE.MONUSDTP",
            serde_json::json!({"category": "perp", "symbol": "MONUSDT"}),
            serde_json::json!({}),
        );
        let dir = crate::avro_files::dated_partition_dir(
            &root.join("binance/usdm/events/MONUSDT"),
            start_ns,
        )
        .unwrap();
        fs::create_dir_all(&dir).unwrap();
        let mut writer = apache_avro::Writer::with_codec(&schema, Vec::new(), Codec::Null);
        for (sequence_number, event) in events.into_iter().enumerate() {
            writer
                .append(event.to_avro(sequence_number as i64))
                .unwrap();
        }
        fs::write(
            dir.join(format!("{start_ns}_{end_ns}.avro")),
            writer.into_inner().unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn replay_seeds_from_the_newest_snapshot_before_the_start() {
        use monte_core::InstrumentId;
        use monte_engine::MarketDataPacket;

        const SECOND: i64 = 1_000_000_000;
        // 2026-10-26 00:00 UTC, a segment boundary.
        let segment = 1_792_972_800 * SECOND;
        let next = segment + 900 * SECOND;
        let root = std::env::temp_dir().join(format!(
            "binance-seed-{}-{}",
            std::process::id(),
            now_timestamp_ns().unwrap()
        ));
        let book = |bid: f64| BinancePayload::Snapshot {
            bids: vec![Level {
                price: bid,
                size: 1.0,
            }],
            asks: vec![Level {
                price: bid + 1.0,
                size: 1.0,
            }],
        };
        let change = |price: f64| BinancePayload::L2Update {
            changes: vec![LevelChange {
                side: Side::Buy,
                price,
                size: 2.0,
            }],
        };
        write_segment(
            &root,
            segment,
            next,
            vec![
                event_at(segment + 10 * SECOND, book(100.0)),
                event_at(segment + 20 * SECOND, change(100.5)),
                event_at(segment + 890 * SECOND, book(200.0)),
                event_at(segment + 895 * SECOND, change(200.5)),
            ],
        );
        write_segment(
            &root,
            next,
            next + 900 * SECOND,
            vec![
                event_at(next + 5 * SECOND, change(201.0)),
                event_at(next + 20 * SECOND, change(202.0)),
            ],
        );
        // After an hour with no recording.
        let later = next + 4 * 900 * SECOND;
        write_segment(
            &root,
            later,
            later + 900 * SECOND,
            vec![event_at(later + 5 * SECOND, change(300.0))],
        );
        let instrument = InstrumentId::from("BINANCE.MONUSDTP");
        let load = |start_ns: i64, continuing: bool| {
            crate::replay::load_binance_test_packets(
                &root,
                &instrument,
                start_ns as u64,
                (later + 60 * SECOND) as u64,
                continuing,
            )
            .unwrap()
        };
        let times = |packets: Vec<MarketDataPacket>| {
            packets
                .iter()
                .map(|packet| (packet.timestamp() as i64 - segment) / SECOND)
                .collect::<Vec<_>>()
        };

        // Within a segment: from the snapshot at 10 s, not the start at 15 s.
        let packets = load(segment + 15 * SECOND, false);
        assert!(packets[0].updates()[0].as_book_snapshot().is_some());
        assert_eq!(times(packets)[..3], [10, 20, 890]);
        // Across segments: the start's segment holds no snapshot before it.
        let packets = load(next + 10 * SECOND, false);
        assert!(packets[0].updates()[0].as_book_snapshot().is_some());
        assert_eq!(times(packets)[..4], [890, 895, 905, 920]);
        // A later window of a continuous replay already holds the book.
        assert_eq!(times(load(next + 10 * SECOND, true))[..1], [920]);
        // A snapshot from before a gap in the recording does not seed.
        assert_eq!(
            times(load(later + 1, false)),
            vec![(later - segment) / SECOND + 5]
        );
        // Before any snapshot, replay starts where it was asked to.
        assert_eq!(times(load(segment + 5 * SECOND, false))[..2], [10, 20]);
        fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod recorder_tests;

#[cfg(test)]
mod latency_bench;

#[cfg(test)]
mod large_diff_bench;
