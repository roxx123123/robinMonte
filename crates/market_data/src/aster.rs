//! Local verification of Aster V3 perpetual market data.

use crate::binance::book_sync::{
    BookSync, DepthDiff, DepthSequencing, DiffOutcome, SnapshotRejection,
};
use crate::level_events::{Level, LevelChange, levels_from_string_pairs};
use crate::local_book::LocalBook;
use crate::recorder_common::{normalize_symbol, parse_decimal_f64};
use crate::recorder_websocket::connect_websocket;
use anyhow::{Context, Result, bail, ensure};
use futures_util::{FutureExt, SinkExt, StreamExt, future::BoxFuture};
use monte_core::Side;
use serde::Deserialize;
use tokio::time::{Duration, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

const VENUE: &str = "Aster";
const DEPTH_URL: &str = "https://fapi.asterdex.com/fapi/v3/depth";
const STREAM_URL: &str = "wss://fstream.asterdex.com/stream";

pub async fn run_from_env() -> Result<()> {
    crate::binance::run_recorder(crate::binance::RecorderVenue::Aster).await
}

#[derive(Debug)]
pub struct FuturesMarketDataCheck {
    pub symbol: String,
    pub snapshot_update_id: i64,
    pub last_update_id: i64,
    pub depth_updates: usize,
    pub aggregate_trades: usize,
    pub sequence_gaps: usize,
    pub best_bid: f64,
    pub best_ask: f64,
    pub book_event_time_ms: i64,
    pub book_transaction_time_ms: i64,
    pub last_trade: AggregateTrade,
}

#[derive(Debug, Deserialize)]
pub struct AggregateTrade {
    #[serde(rename = "a")]
    pub id: i64,
    #[serde(rename = "s")]
    pub symbol: String,
    #[serde(rename = "p")]
    pub price: String,
    #[serde(rename = "q")]
    pub quantity: String,
    #[serde(rename = "f")]
    pub first_trade_id: i64,
    #[serde(rename = "l")]
    pub last_trade_id: i64,
    #[serde(rename = "m")]
    pub buyer_is_maker: bool,
    #[serde(rename = "E")]
    pub event_time_ms: i64,
    #[serde(rename = "T")]
    pub trade_time_ms: i64,
}

#[derive(Deserialize)]
struct CombinedEvent {
    data: Event,
}

#[derive(Deserialize)]
#[serde(tag = "e")]
enum Event {
    #[serde(rename = "depthUpdate")]
    Depth(DepthUpdate),
    #[serde(rename = "aggTrade")]
    Trade(AggregateTrade),
}

#[derive(Deserialize)]
struct DepthUpdate {
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "U")]
    first_id: i64,
    #[serde(rename = "u")]
    last_id: i64,
    #[serde(rename = "pu")]
    previous_id: i64,
    #[serde(rename = "E")]
    event_time_ms: i64,
    #[serde(rename = "T")]
    transaction_time_ms: i64,
    #[serde(rename = "b")]
    bids: Vec<[String; 2]>,
    #[serde(rename = "a")]
    asks: Vec<[String; 2]>,
}

#[derive(Deserialize)]
struct DepthSnapshot {
    #[serde(rename = "lastUpdateId")]
    last_id: i64,
    bids: Vec<[String; 2]>,
    asks: Vec<[String; 2]>,
}

struct DepthCheck {
    sync: BookSync<DepthUpdate>,
    book: LocalBook,
    snapshot_id: i64,
    updates: usize,
    gaps: usize,
    last_times_ms: (i64, i64),
}

impl DepthCheck {
    fn new() -> Self {
        Self {
            sync: BookSync::new(DepthSequencing::Usdm),
            book: LocalBook::default(),
            snapshot_id: 0,
            updates: 0,
            gaps: 0,
            last_times_ms: (0, 0),
        }
    }

    fn on_diff(&mut self, update: DepthUpdate) -> Result<bool> {
        ensure!(
            update.first_id <= update.last_id,
            "invalid Aster depth update range"
        );
        let diff = DepthDiff {
            first_update_id: update.first_id,
            final_update_id: update.last_id,
            previous_final_update_id: Some(update.previous_id),
            value: update,
        };
        match self.sync.handle_diff(diff) {
            DiffOutcome::Apply(update) => self.apply(update)?,
            DiffOutcome::Skip => {}
            DiffOutcome::Buffered { request_snapshot } => return Ok(request_snapshot),
            DiffOutcome::Gap { request_snapshot } => {
                self.gaps += 1;
                self.updates = 0;
                self.book.clear();
                return Ok(request_snapshot);
            }
        }
        Ok(false)
    }

    fn on_snapshot(&mut self, snapshot: DepthSnapshot) -> Result<bool> {
        let bids = parse_levels(snapshot.bids, "snapshot bids")?;
        let asks = parse_levels(snapshot.asks, "snapshot asks")?;
        match self.sync.accept_snapshot(snapshot.last_id) {
            Ok(updates) => {
                self.book.reset(&bids, &asks);
                self.snapshot_id = snapshot.last_id;
                self.check_top()?;
                for update in updates {
                    self.apply(update)?;
                }
                Ok(false)
            }
            Err(SnapshotRejection::DoesNotBridge { .. }) => Ok(true),
            Err(error) => bail!("unexpected Aster snapshot: {error:?}"),
        }
    }

    fn apply(&mut self, update: DepthUpdate) -> Result<()> {
        let bids = parse_levels(update.bids, "updated bids")?;
        let asks = parse_levels(update.asks, "updated asks")?;
        let changes: Vec<_> = bids
            .into_iter()
            .map(|level| (Side::Buy, level))
            .chain(asks.into_iter().map(|level| (Side::Sell, level)))
            .map(|(side, Level { price, size })| LevelChange { side, price, size })
            .collect();
        self.book.apply(&changes);
        self.check_top()?;
        self.updates += 1;
        self.last_times_ms = (update.event_time_ms, update.transaction_time_ms);
        Ok(())
    }

    fn check_top(&self) -> Result<(f64, f64)> {
        let (bids, asks) = self.book.image();
        let bid = bids.first().context("Aster book has no bids")?.price;
        let ask = asks.first().context("Aster book has no asks")?.price;
        ensure!(
            bid < ask,
            "crossed or locked Aster book: bid {bid}, ask {ask}"
        );
        Ok((bid, ask))
    }
}

fn parse_levels(raw: Vec<[String; 2]>, field: &str) -> Result<Vec<Level>> {
    let levels = levels_from_string_pairs(VENUE, raw, field)?;
    ensure!(
        levels
            .iter()
            .all(|level| level.price > 0.0 && level.size >= 0.0),
        "invalid Aster {field}"
    );
    Ok(levels)
}

async fn fetch_snapshot(
    http: &reqwest::Client,
    url: &str,
    symbol: &str,
    delay: Duration,
) -> Result<DepthSnapshot> {
    sleep(delay).await;
    http.get(url)
        .query(&[("symbol", symbol), ("limit", "1000")])
        .send()
        .await
        .context("requesting Aster V3 depth snapshot")?
        .error_for_status()?
        .json()
        .await
        .context("decoding Aster V3 depth snapshot")
}

/// Validate a snapshot and at least five continuous depth updates and two
/// aggregate trades for one Aster perpetual instrument.
pub async fn check_futures_market_data(symbol: &str) -> Result<FuturesMarketDataCheck> {
    let symbol = normalize_symbol(symbol);
    ensure!(
        !symbol.is_empty()
            && symbol
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
        "invalid Aster futures symbol"
    );
    timeout(
        Duration::from_secs(30),
        check_stream(&symbol, DEPTH_URL, STREAM_URL),
    )
    .await
    .with_context(|| format!("timed out validating Aster futures market data for {symbol}"))?
}

async fn check_stream(
    symbol: &str,
    depth_url: &str,
    stream_url: &str,
) -> Result<FuturesMarketDataCheck> {
    let stream_symbol = symbol.to_ascii_lowercase();
    let url = format!("{stream_url}?streams={stream_symbol}@depth/{stream_symbol}@aggTrade");
    let (mut socket, _) = timeout(Duration::from_secs(10), connect_websocket(url.as_str()))
        .await
        .context("timed out connecting to the Aster futures WebSocket")?
        .context("connecting to the Aster futures WebSocket")?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()?;
    let mut snapshot: Option<BoxFuture<'_, Result<DepthSnapshot>>> = None;
    let mut depth = DepthCheck::new();
    let mut num_trades = 0;
    let mut last_trade = None;

    loop {
        tokio::select! {
            response = async { snapshot.as_mut().expect("snapshot is pending").await }, if snapshot.is_some() => {
                let retry = depth.on_snapshot(response?)?;
                snapshot = retry.then(|| fetch_snapshot(&http, depth_url, symbol, Duration::from_millis(500)).boxed());
            }
            frame = socket.next() => match frame.context("Aster futures WebSocket ended")?? {
                Message::Text(text) => match serde_json::from_str::<CombinedEvent>(&text)
                    .context("decoding Aster futures WebSocket event")?.data {
                    Event::Depth(update) => {
                        ensure!(update.symbol == symbol, "unexpected Aster depth symbol {}", update.symbol);
                        if depth.on_diff(update)? {
                            snapshot = Some(fetch_snapshot(&http, depth_url, symbol, Duration::ZERO).boxed());
                        }
                    }
                    Event::Trade(trade) => {
                        ensure!(trade.symbol == symbol, "unexpected Aster trade symbol {}", trade.symbol);
                        let price = parse_decimal_f64(VENUE, &trade.price, "trade price")?;
                        let quantity = parse_decimal_f64(VENUE, &trade.quantity, "trade quantity")?;
                        ensure!(price > 0.0 && quantity > 0.0 && trade.first_trade_id <= trade.last_trade_id,
                            "invalid Aster aggregate trade {}", trade.id);
                        num_trades += 1;
                        last_trade = Some(trade);
                    }
                },
                Message::Ping(_) => socket.flush().await?,
                Message::Close(frame) => bail!("Aster futures WebSocket closed: {frame:?}"),
                _ => {}
            }
        }
        if depth.updates >= 5 && num_trades >= 2 {
            let (best_bid, best_ask) = depth.check_top()?;
            let report = FuturesMarketDataCheck {
                symbol: symbol.to_owned(),
                snapshot_update_id: depth.snapshot_id,
                last_update_id: depth
                    .sync
                    .last_update_id()
                    .context("Aster book became unsynced")?,
                depth_updates: depth.updates,
                aggregate_trades: num_trades,
                sequence_gaps: depth.gaps,
                best_bid,
                best_ask,
                book_event_time_ms: depth.last_times_ms.0,
                book_transaction_time_ms: depth.last_times_ms.1,
                last_trade: last_trade.context("no Aster trade received")?,
            };
            socket.close(None).await?;
            return Ok(report);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth_event(json: &str) -> DepthUpdate {
        let combined = serde_json::from_str::<CombinedEvent>(json).unwrap();
        let Event::Depth(event) = combined.data else {
            panic!("expected a depth event");
        };
        event
    }

    #[test]
    fn aster_snapshot_bridges_updates_and_gaps_require_a_new_snapshot() {
        let mut depth = DepthCheck::new();
        let first = depth_event(
            r#"{"stream":"btcusdt@depth","data":{"e":"depthUpdate","s":"BTCUSDT","E":200,"T":199,"U":99,"u":102,"pu":98,"b":[["100","0"],["101","2"]],"a":[]}}"#,
        );
        assert!(depth.on_diff(first).unwrap());
        let snapshot = serde_json::from_str(
            r#"{"lastUpdateId":100,"bids":[["100","1"]],"asks":[["103","1"]]}"#,
        )
        .unwrap();
        assert!(!depth.on_snapshot(snapshot).unwrap());
        assert_eq!(depth.check_top().unwrap(), (101.0, 103.0));
        assert_eq!(depth.sync.last_update_id(), Some(102));
        assert_eq!(depth.last_times_ms, (200, 199));

        let gap = depth_event(
            r#"{"stream":"btcusdt@depth","data":{"e":"depthUpdate","s":"BTCUSDT","E":300,"T":299,"U":105,"u":106,"pu":104,"b":[["102","2"]],"a":[]}}"#,
        );
        assert!(depth.on_diff(gap).unwrap());
        assert!(depth.check_top().is_err());
        assert_eq!(depth.updates, 0);
        assert_eq!(depth.gaps, 1);
        let fresh = serde_json::from_str(
            r#"{"lastUpdateId":105,"bids":[["101","1"]],"asks":[["104","1"]]}"#,
        )
        .unwrap();
        assert!(!depth.on_snapshot(fresh).unwrap());
        assert_eq!(depth.check_top().unwrap(), (102.0, 104.0));
        assert_eq!(depth.sync.last_update_id(), Some(106));
    }

    #[test]
    fn aggregate_trade_keeps_quantity_trade_ids_side_and_both_timestamps() {
        let event = serde_json::from_str::<CombinedEvent>(r#"{"stream":"btcusdt@aggTrade","data":{"e":"aggTrade","s":"BTCUSDT","a":9,"p":"102.00","q":"0.001","f":28,"l":30,"m":true,"E":202,"T":200}}"#).unwrap();
        let Event::Trade(trade) = event.data else {
            panic!("expected an aggregate trade");
        };
        assert_eq!(
            (trade.id, trade.first_trade_id, trade.last_trade_id),
            (9, 28, 30)
        );
        assert_eq!((&*trade.price, &*trade.quantity), ("102.00", "0.001"));
        assert!(trade.buyer_is_maker);
        assert_eq!((trade.event_time_ms, trade.trade_time_ms), (202, 200));
    }

    #[tokio::test]
    async fn local_rest_and_websocket_verify_a_single_market() {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio_tungstenite::accept_async;

        let rest = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rest_url = format!("http://{}/depth", rest.local_addr().unwrap());
        let stream_url = format!("ws://{}/stream", stream.local_addr().unwrap());
        let rest_task = tokio::spawn(async move {
            let (connection, _) = rest.accept().await.unwrap();
            let mut connection = BufReader::new(connection);
            let mut request = String::new();
            connection.read_line(&mut request).await.unwrap();
            assert!(request.starts_with("GET /depth?symbol=BTCUSDT&limit=1000 "));
            let body = r#"{"lastUpdateId":100,"bids":[["100","1"]],"asks":[["103","1"]]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            connection
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        });
        let ws_task = tokio::spawn(async move {
            let (connection, _) = stream.accept().await.unwrap();
            let mut ws = accept_async(connection).await.unwrap();
            for id in 101..=105 {
                let update = json!({"stream":"btcusdt@depth","data":{
                    "e":"depthUpdate","s":"BTCUSDT","E":200,"T":199,
                    "U":id-1,"u":id,"pu":id-1,"b":[["101","2"]],"a":[]
                }});
                ws.send(Message::Text(update.to_string().into()))
                    .await
                    .unwrap();
            }
            for id in 1..=2 {
                let trade = json!({"stream":"btcusdt@aggTrade","data":{
                    "e":"aggTrade","s":"BTCUSDT","E":202,"T":201,
                    "a":id,"f":id,"l":id,"p":"101","q":"0.001","m":false
                }});
                ws.send(Message::Text(trade.to_string().into()))
                    .await
                    .unwrap();
            }
            assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
        });
        let report = timeout(
            Duration::from_secs(5),
            check_stream("BTCUSDT", &rest_url, &stream_url),
        )
        .await
        .unwrap()
        .unwrap();
        let (rest_result, ws_result) = tokio::join!(rest_task, ws_task);
        rest_result.unwrap();
        ws_result.unwrap();
        assert_eq!(
            (report.snapshot_update_id, report.last_update_id),
            (100, 105)
        );
        assert_eq!((report.depth_updates, report.aggregate_trades), (5, 2));
        assert_eq!((report.best_bid, report.best_ask), (101.0, 103.0));
        assert_eq!(report.last_trade.id, 2);
    }
}
