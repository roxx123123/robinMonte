//! Configuration for the Binance market-data recorder.

use super::{RecorderVenue, depth_snapshot};
use crate::recorded_instruments::load_recorded;
use crate::recorder_common::{
    AvroCodecChoice, env_var_any, initial_lookback_env, market_data_root_env,
    parse_segment_duration_env, run_seconds_env,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use monte_venues::{aster, binance};
use std::{env, path::PathBuf};
use tokio::time::Duration;

const BINANCE_DATA_DIR_NAME: &str = "binance";
const DEFAULT_SPOT_WS_URL: &str = "wss://stream.binance.com:9443";
const DEFAULT_USDM_WS_URL: &str = "wss://fstream.binance.com/public";
const DEFAULT_DEPTH_LEVELS: u16 = 20;
const DEFAULT_DEPTH_INTERVAL: &str = "100ms";

/// How the recorder follows a market's book.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BookStream {
    /// The diff-depth stream (`<symbol>@depth@100ms`) seeded by a REST
    /// snapshot: the whole book. See `diff_book`.
    Diff,
    /// The partial-depth stream (`<symbol>@depth20@100ms`): the top levels,
    /// each message a whole book.
    Partial,
}

impl BookStream {
    pub(super) fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "diff" => Ok(Self::Diff),
            "partial" => Ok(Self::Partial),
            other => bail!("unsupported Binance book stream {other}; expected diff or partial"),
        }
    }
}

#[derive(Clone)]
pub(super) struct Config {
    pub(super) venue: RecorderVenue,
    pub(super) spot_ws_url: String,
    pub(super) usdm_ws_url: String,
    pub(super) data_dir: PathBuf,
    pub(super) run_seconds: Option<Duration>,
    pub(super) segment_duration: Option<Duration>,
    pub(super) initial_lookback: Duration,
    pub(super) avro_codec: AvroCodecChoice,
    pub(super) book_stream: BookStream,
    pub(super) record_bbo: bool,
    pub(super) depth_levels: u16,
    pub(super) depth_interval: String,
    pub(super) spot_rest_url: String,
    pub(super) usdm_rest_url: String,
    pub(super) snapshot_limit: u16,
    /// The one category this process records (`BINANCE_CATEGORY`), or every
    /// category when unset. Production runs one process per category, so a
    /// connection lost in one cannot hide behind the other keeping the process
    /// alive.
    pub(super) category: Option<BinanceCategory>,
    pub(super) markets: Vec<MarketConfig>,
}

impl Config {
    pub(super) async fn for_venue(venue: RecorderVenue) -> Result<Self> {
        match venue {
            RecorderVenue::Binance => Self::from_env().await,
            RecorderVenue::Aster => Self::aster_from_env().await,
        }
    }

    /// The recorder's settings, with the definition of every market its
    /// recorded instruments file lists, looked up on `exchangeInfo`. The
    /// config watcher re-runs this whenever that file changes.
    pub(super) async fn from_env() -> Result<Self> {
        crate::avro_files::require_segment_spool()?;
        let category = env_var_any(&["BINANCE_CATEGORY"])
            .map(|value| BinanceCategory::parse(&value))
            .transpose()?;
        let recorded = recorded_markets(category)?;
        let ws_url = env_var_any(&["BINANCE_WS_URL", "WS_URL"]);
        let spot_ws_url = env_var_any(&["BINANCE_SPOT_WS_URL"])
            .or_else(|| ws_url.clone())
            .unwrap_or_else(|| DEFAULT_SPOT_WS_URL.to_string());
        let usdm_ws_url = env_var_any(&["BINANCE_USDM_WS_URL", "BINANCE_PERP_WS_URL"])
            .or(ws_url)
            .unwrap_or_else(|| DEFAULT_USDM_WS_URL.to_string());
        let market_data_root = market_data_root_env();
        let data_dir = market_data_root.join(BINANCE_DATA_DIR_NAME);
        let run_seconds = run_seconds_env()?;
        let segment_duration = parse_segment_duration_env()?;
        let avro_codec = AvroCodecChoice::from_env()?;
        let initial_lookback = initial_lookback_env()?;
        let depth_levels = env::var("BINANCE_DEPTH_LEVELS")
            .ok()
            .map(|value| value.parse::<u16>().context("invalid BINANCE_DEPTH_LEVELS"))
            .transpose()?
            .unwrap_or(DEFAULT_DEPTH_LEVELS);
        let depth_interval = env_var_any(&["BINANCE_DEPTH_INTERVAL"])
            .unwrap_or_else(|| DEFAULT_DEPTH_INTERVAL.to_string());
        let book_stream = env_var_any(&["BINANCE_BOOK_STREAM"])
            .map(|value| BookStream::parse(&value))
            .transpose()?
            .unwrap_or(BookStream::Diff);
        let spot_rest_url = env_var_any(&["BINANCE_SPOT_REST_URL"])
            .unwrap_or_else(|| depth_snapshot::DEFAULT_SPOT_REST_URL.to_string());
        let usdm_rest_url = env_var_any(&["BINANCE_USDM_REST_URL"])
            .unwrap_or_else(|| depth_snapshot::DEFAULT_USDM_REST_URL.to_string());
        let snapshot_limit = env::var("BINANCE_DEPTH_SNAPSHOT_LIMIT")
            .ok()
            .map(|value| {
                value
                    .parse::<u16>()
                    .context("invalid BINANCE_DEPTH_SNAPSHOT_LIMIT")
            })
            .transpose()?
            .unwrap_or(depth_snapshot::DEFAULT_SNAPSHOT_LIMIT);
        let http = depth_snapshot::http_client()?;
        let markets = binance::fetch_definitions(&http, &spot_rest_url, &usdm_rest_url, &recorded)
            .await
            .map_err(|error| anyhow!(error))
            .context("failed to resolve the recorded Binance markets")?
            .into_iter()
            .map(MarketConfig::new)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            venue: RecorderVenue::Binance,
            spot_ws_url,
            usdm_ws_url,
            data_dir,
            run_seconds,
            segment_duration,
            initial_lookback,
            avro_codec,
            book_stream,
            record_bbo: record_bbo_from_env()?,
            depth_levels,
            depth_interval,
            spot_rest_url,
            usdm_rest_url,
            snapshot_limit,
            category,
            markets,
        })
    }

    async fn aster_from_env() -> Result<Self> {
        crate::avro_files::require_segment_spool()?;
        let venue = RecorderVenue::Aster;
        let category = BinanceCategory::Usdm;
        let recorded = recorded_markets(Some(category))?;
        let usdm_rest_url =
            env_var_any(&["ASTER_REST_URL"]).unwrap_or_else(|| aster::REST_URL.to_string());
        let http = depth_snapshot::http_client()?;
        let markets = aster::fetch_perp_definitions(&http, &usdm_rest_url, &recorded)
            .await
            .map_err(|error| anyhow!(error))?
            .into_iter()
            .map(MarketConfig::new)
            .collect::<Result<_>>()?;
        Ok(Self {
            venue,
            spot_ws_url: String::new(),
            usdm_ws_url: env_var_any(&["ASTER_WS_URL"])
                .unwrap_or_else(|| "wss://fstream.asterdex.com".to_owned()),
            data_dir: market_data_root_env().join("aster"),
            run_seconds: run_seconds_env()?,
            segment_duration: parse_segment_duration_env()?,
            initial_lookback: initial_lookback_env()?,
            avro_codec: AvroCodecChoice::from_env()?,
            book_stream: BookStream::Diff,
            record_bbo: record_bbo_from_env()?,
            depth_levels: DEFAULT_DEPTH_LEVELS,
            depth_interval: DEFAULT_DEPTH_INTERVAL.to_owned(),
            spot_rest_url: String::new(),
            usdm_rest_url,
            snapshot_limit: depth_snapshot::DEFAULT_SNAPSHOT_LIMIT,
            category: Some(category),
            markets,
        })
    }

    pub(super) fn ws_url_for<'a>(
        &self,
        category: BinanceCategory,
        symbols: impl IntoIterator<Item = &'a String>,
    ) -> Result<String> {
        let streams = symbols
            .into_iter()
            .flat_map(|symbol| {
                market_streams(
                    self.venue,
                    self.book_stream,
                    self.record_bbo && category == BinanceCategory::Usdm,
                    self.depth_levels,
                    &self.depth_interval,
                    symbol,
                )
            })
            .collect::<Vec<_>>();
        if streams.is_empty() {
            bail!("cannot build Binance websocket URL without streams");
        }
        Ok(format!(
            "{}/stream?streams={}",
            self.base_ws_url(category).trim_end_matches('/'),
            streams.join("/")
        ))
    }

    pub(super) fn base_ws_url(&self, category: BinanceCategory) -> &str {
        match category {
            BinanceCategory::Spot => &self.spot_ws_url,
            BinanceCategory::Usdm => &self.usdm_ws_url,
        }
    }

    pub(super) fn rest_url(&self, category: BinanceCategory) -> &str {
        match category {
            BinanceCategory::Spot => &self.spot_rest_url,
            BinanceCategory::Usdm => &self.usdm_rest_url,
        }
    }
}

/// The streams one market subscribes to.
pub(super) fn market_streams(
    venue: RecorderVenue,
    book_stream: BookStream,
    record_bbo: bool,
    depth_levels: u16,
    depth_interval: &str,
    symbol: &str,
) -> Vec<String> {
    let symbol = symbol.to_ascii_lowercase();
    let book = match book_stream {
        BookStream::Diff => format!("{symbol}@depth@{depth_interval}"),
        BookStream::Partial => format!("{symbol}@depth{depth_levels}@{depth_interval}"),
    };
    let trade = match venue {
        RecorderVenue::Binance => "trade",
        RecorderVenue::Aster => "aggTrade",
    };
    let mut streams = vec![book, format!("{symbol}@{trade}")];
    if record_bbo {
        streams.push(format!("{symbol}@bookTicker"));
    }
    streams
}

fn record_bbo_from_env() -> Result<bool> {
    env_var_any(&["MARKET_DATA_RECORD_NATIVE_BBO"])
        .map(|value| value.parse::<bool>())
        .transpose()
        .context("MARKET_DATA_RECORD_NATIVE_BBO must be true or false")
        .map(|value| value.unwrap_or(false))
}

/// The entries of the recorded instruments file: category and symbol, each
/// market once, all of `category` when this process records only one.
fn recorded_markets(category: Option<BinanceCategory>) -> Result<Vec<binance::MarketId>> {
    let mut markets: Vec<binance::MarketId> = Vec::new();
    for market in load_recorded::<binance::MarketId>()? {
        ensure!(
            !markets.contains(&market),
            "Binance {} {} is listed twice",
            market.category.as_str(),
            market.symbol
        );
        let kind = BinanceCategory::of(market.category);
        if let Some(category) = category {
            ensure!(
                kind == category,
                "BINANCE_CATEGORY={} records no {} market {}; list it in the {} unit's \
                 recorded instruments",
                category.as_str(),
                market.category.as_str(),
                market.symbol,
                market.category.as_str()
            );
        }
        markets.push(market);
    }
    Ok(markets)
}

#[derive(Clone)]
pub(super) struct MarketConfig {
    pub(super) category: BinanceCategory,
    pub(super) symbol: String,
    /// The part of the instrument ID after the dot: `BTCUSDTP`.
    pub(super) instrument_symbol: String,
    /// The market's definition, as each segment's `market_definition` header
    /// holds it.
    pub(super) definition_json: String,
}

impl MarketConfig {
    fn new(definition: binance::MarketDefinition) -> Result<Self> {
        Ok(Self {
            category: BinanceCategory::of(definition.category),
            symbol: definition.symbol.clone(),
            instrument_symbol: definition.instrument_symbol().to_owned(),
            definition_json: serde_json::to_string(&definition)
                .context("failed to encode a Binance market definition")?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum BinanceCategory {
    Spot,
    Usdm,
}

impl BinanceCategory {
    pub(super) fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "spot" => Ok(Self::Spot),
            "usdm" | "usd-m" | "linear" | "perp" | "perps" | "perpetual" | "perpetuals" => {
                Ok(Self::Usdm)
            }
            other => bail!("unsupported Binance category {other}"),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Spot => "spot",
            Self::Usdm => "usdm",
        }
    }

    fn of(category: binance::Category) -> Self {
        match category {
            binance::Category::Spot => Self::Spot,
            binance::Category::Perp => Self::Usdm,
        }
    }
}
