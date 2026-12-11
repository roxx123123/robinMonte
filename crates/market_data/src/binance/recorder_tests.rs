//! The Binance recorder end to end, against a fake `exchangeInfo` and
//! websockets.

use super::*;
use crate::test_env::{
    run_until_done, scripted_socket, segment_definition, segment_files, serve_json, silent_socket,
    with_recorder_env,
};
use std::sync::atomic::Ordering;

/// The documented `exchangeInfo` shapes, trimmed: `BTCUSDT` on spot and
/// USD-M, and `DOGEUSDT`, which no sidecar names, on USD-M.
/// Binance refuses this machine, so these are not copied from live responses.
fn exchange_info(target: &str) -> (u16, JsonValue) {
    let symbol = |symbol: &str, base: &str| {
        json!({
            "symbol": symbol, "status": "TRADING", "baseAsset": base, "quoteAsset": "USDT",
            "contractType": "PERPETUAL", "marginAsset": "USDT",
            "filters": [
                {"filterType": "PRICE_FILTER", "tickSize": "0.00001"},
                {"filterType": "LOT_SIZE", "stepSize": "1"}
            ]
        })
    };
    if let Some(query) = target.strip_prefix("/api/v3/exchangeInfo?symbols=") {
        if query.contains("NOPE") {
            return (400, json!({"code": -1121, "msg": "Invalid symbol."}));
        }
        return (200, json!({"symbols": [symbol("BTCUSDT", "BTC")]}));
    }
    if target == "/fapi/v1/exchangeInfo" {
        return (
            200,
            json!({"symbols": [symbol("BTCUSDT", "BTC"), symbol("DOGEUSDT", "DOGE")]}),
        );
    }
    (404, json!({"msg": target}))
}

fn entries(markets: &[(&str, &str)]) -> Vec<JsonValue> {
    markets
        .iter()
        .map(|(category, symbol)| json!({"category": category, "symbol": symbol}))
        .collect()
}

/// Run `body` with the fake `exchangeInfo`, `markets` recorded, the spot and
/// USD-M websockets at `spot_ws` and `usdm_ws`, the partial book stream (no
/// REST depth snapshots), and `category` as `BINANCE_CATEGORY`.
fn with_binance(
    runtime: &tokio::runtime::Runtime,
    name: &str,
    markets: &[(&str, &str)],
    sockets: (&str, &str),
    category: Option<&str>,
    body: impl FnOnce(&std::path::Path),
) {
    with_binance_vars(runtime, name, markets, sockets, category, None, &[], body);
}

/// [`with_binance`], with REST also serving `depth` as every depth snapshot,
/// and then `vars` set over its own.
#[allow(clippy::too_many_arguments)]
pub(super) fn with_binance_vars(
    runtime: &tokio::runtime::Runtime,
    name: &str,
    markets: &[(&str, &str)],
    (spot_ws, usdm_ws): (&str, &str),
    category: Option<&str>,
    depth: Option<JsonValue>,
    vars: &[(&str, Option<&str>)],
    body: impl FnOnce(&std::path::Path),
) {
    let rest_url = runtime.block_on(serve_json(move |target, _| match &depth {
        Some(depth) if target.contains("/depth?") => (200, depth.clone()),
        _ => exchange_info(target),
    }));
    with_recorder_env(
        name,
        &entries(markets),
        &[
            ("BINANCE_SPOT_REST_URL", Some(rest_url.as_str())),
            ("BINANCE_USDM_REST_URL", Some(rest_url.as_str())),
            ("BINANCE_SPOT_WS_URL", Some(spot_ws)),
            ("BINANCE_USDM_WS_URL", Some(usdm_ws)),
            ("BINANCE_PERP_WS_URL", None),
            ("BINANCE_WS_URL", None),
            ("BINANCE_BOOK_STREAM", Some("partial")),
            ("BINANCE_DEPTH_LEVELS", None),
            ("BINANCE_DEPTH_INTERVAL", None),
            ("BINANCE_CATEGORY", category),
        ]
        .into_iter()
        .chain(vars.iter().copied())
        .collect::<Vec<_>>(),
        body,
    );
}

/// Spot's connection closing must end the process, not just spot's loop:
/// otherwise USD-M keeps the process alive, systemd never restarts it, and
/// spot is not recorded until someone notices.
#[test]
fn a_close_frame_on_one_category_ends_the_recorder() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (spot, usdm) =
        runtime.block_on(async { (scripted_socket(0, Vec::new()).await, silent_socket().await) });
    with_binance(
        &runtime,
        "binance_close",
        &[("spot", "BTCUSDT"), ("perp", "BTCUSDT")],
        (&spot.url, &usdm.url),
        None,
        |_| {
            let error = run_until_done(&runtime, run_from_env).expect_err("closed");
            assert!(
                error
                    .to_string()
                    .contains("Binance spot websocket closed by the venue"),
                "{error:#}"
            );
        },
    );
}

#[test]
fn a_category_recorder_connects_and_claims_only_its_category() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (spot, usdm) =
        runtime.block_on(async { (scripted_socket(0, Vec::new()).await, silent_socket().await) });
    with_binance(
        &runtime,
        "binance_category",
        &[("spot", "BTCUSDT")],
        (&spot.url, &usdm.url),
        Some("spot"),
        |root| {
            run_until_done(&runtime, run_from_env).expect_err("closed");
            assert_eq!(spot.connections.load(Ordering::SeqCst), 1);
            assert_eq!(
                usdm.connections.load(Ordering::SeqCst),
                0,
                "perp is another unit's"
            );
            let venue = root.join("market_data").join("binance");
            assert!(venue.join("spot").join(".writer.lock").exists());
            assert!(!venue.join("usdm").exists(), "nothing written for perp");
        },
    );
}

/// The host lists only category and symbol; the recorder names the market by
/// the checked-in rule and writes the definition it looked up into the
/// segment. A market with no sidecar then replays by that name.
#[test]
fn a_newly_listed_market_records_and_replays() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let depth = json!({
        "stream": "dogeusdt@depth20@100ms",
        "data": {
            "e": "depthUpdate", "E": now_ms, "T": now_ms, "s": "DOGEUSDT",
            "U": 10, "u": 11, "pu": 9,
            "b": [["0.2", "5"]], "a": [["0.2001", "6"]]
        }
    });
    let usdm = runtime.block_on(scripted_socket(0, vec![depth]));
    with_binance(
        &runtime,
        "binance_definition",
        &[("perp", "DOGEUSDT")],
        ("ws://unused", &usdm.url),
        Some("perp"),
        |root| {
            let before_ns = now_timestamp_ns().unwrap() - 60_000_000_000;
            run_until_done(&runtime, run_from_env).expect_err("closed");
            let after_ns = now_timestamp_ns().unwrap() + 60_000_000_000;

            let market_data = root.join("market_data");
            let files = segment_files(&market_data.join("binance/usdm/events/DOGEUSDT"));
            assert_eq!(files.len(), 1, "{files:?}");
            let definition: binance::MarketDefinition = segment_definition(&files[0]);
            assert_eq!(definition.instrument, "BINANCE.DOGEUSDTP");
            assert_eq!(definition.category, binance::Category::Perp);
            assert_eq!(definition.tick_size, "0.00001");

            let reader = crate::replay::HistoricalMarketDataReader::new(Some(market_data)).unwrap();
            let packets = reader
                .load_packets(
                    &monte_core::InstrumentId::from("BINANCE.DOGEUSDTP"),
                    before_ns as u64,
                    after_ns as u64,
                )
                .unwrap();
            assert_eq!(packets.len(), 1, "the one book");
        },
    );
}

#[test]
fn native_bbo_and_depth_replay_from_separate_archives() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let depth = json!({
        "stream": "dogeusdt@depth20@100ms",
        "data": {
            "e": "depthUpdate", "E": now_ms, "T": now_ms, "s": "DOGEUSDT",
            "U": 10, "u": 11, "pu": 9,
            "b": [["0.2", "5"], ["0.1999", "10"]], "a": [["0.2001", "6"]]
        }
    });
    let bbo = json!({
        "stream": "dogeusdt@bookTicker",
        "data": {
            "e": "bookTicker", "E": now_ms, "T": now_ms - 1, "s": "DOGEUSDT",
            "u": 12, "b": "0.2", "B": "3", "a": "0.2001", "A": "6"
        }
    });
    let usdm = runtime.block_on(scripted_socket(0, vec![depth, bbo]));
    with_binance_vars(
        &runtime,
        "binance_native_bbo",
        &[("perp", "DOGEUSDT")],
        ("ws://unused", &usdm.url),
        Some("perp"),
        None,
        &[("MARKET_DATA_RECORD_NATIVE_BBO", Some("true"))],
        |root| {
            let start = (now_timestamp_ns().unwrap() - 60_000_000_000) as u64;
            run_until_done(&runtime, run_from_env).expect_err("closed");
            let end = (now_timestamp_ns().unwrap() + 60_000_000_000) as u64;
            let root = root.join("market_data");
            let instrument = monte_core::InstrumentId::from("BINANCE.DOGEUSDTP");
            let reader = crate::replay::HistoricalMarketDataReader::new(Some(root)).unwrap();
            let depth = reader.load_packets(&instrument, start, end).unwrap();
            let bbo = reader
                .with_native_bbo()
                .load_packets(&instrument, start, end)
                .unwrap();
            assert_eq!(depth.len(), 1);
            assert_eq!(bbo.len(), 1);
            let packet = bbo.into_iter().next().unwrap();
            let update = packet.into_updates().into_iter().next().unwrap();
            let book = update.as_book_snapshot().unwrap();
            assert_eq!(book.bids.len(), 1);
            assert_eq!(book.asks.len(), 1);
            assert_eq!(book.bids[0].quantity(), 3.0);
            assert_eq!(
                update.header.venue_timestamp_ns,
                Some(((now_ms - 1) * 1_000_000) as u64)
            );
        },
    );
}

#[test]
fn unlisted_repeated_and_other_category_entries_are_refused() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (markets, category, error) in [
        (&[("spot", "NOPEUSDT")][..], None, "Invalid symbol"),
        (
            &[("perp", "NOPEUSDT")],
            None,
            "Binance lists no perp symbol NOPEUSDT",
        ),
        (
            &[("perp", "BTCUSDT"), ("perp", "BTCUSDT")],
            None,
            "listed twice",
        ),
        (
            &[("spot", "BTCUSDT"), ("perp", "BTCUSDT")],
            Some("spot"),
            "BINANCE_CATEGORY=spot records no perp market BTCUSDT",
        ),
    ] {
        with_binance(
            &runtime,
            "binance_refused",
            markets,
            ("ws://unused", "ws://unused"),
            category,
            |_| {
                let refused = runtime.block_on(Config::from_env()).err().expect("refused");
                assert!(format!("{refused:#}").contains(error), "{refused:#}");
            },
        );
    }
    // An instrument ID is not a Binance market.
    with_binance(
        &runtime,
        "binance_ids",
        &[("spot", "BTCUSDT")],
        ("ws://unused", "ws://unused"),
        None,
        |root| {
            crate::test_env::write_recorded_instruments(root, &["BINANCE.BTCUSDT"]);
            assert!(runtime.block_on(Config::from_env()).is_err());
        },
    );
}

/// Startup claims the archive, then the config watcher reloads through
/// `from_env`, which must not claim it again.
#[test]
fn reloading_config_does_not_reclaim_the_archive() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    with_binance(
        &runtime,
        "binance_reload",
        &[("spot", "BTCUSDT"), ("perp", "BTCUSDT")],
        ("ws://unused", "ws://unused"),
        None,
        |_| {
            let config = runtime.block_on(Config::from_env()).expect("startup");
            let names: Vec<&str> = config
                .markets
                .iter()
                .map(|market| market.instrument_symbol.as_str())
                .collect();
            assert_eq!(names, ["BTCUSDT", "BTCUSDTP"]);
            crate::archive_lock::claim(&config.data_dir).expect("startup claims the archive");
            runtime
                .block_on(Config::from_env())
                .expect("a config reload while this process holds the archive");
        },
    );
}

/// Partial-depth book snapshots older than `min_event_timestamp_ns` must not
/// be dropped, while stale trades older than the lookback are still filtered.
#[test]
fn partial_depth_older_than_lookback_is_not_dropped() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let old_ms = chrono::Utc::now().timestamp_millis() - 3_600_000;
    let stale_depth = json!({
        "stream": "dogeusdt@depth20@100ms",
        "data": {
            "e": "depthUpdate",
            "E": old_ms,
            "T": old_ms,
            "s": "DOGEUSDT",
            "U": 10,
            "u": 11,
            "pu": 9,
            "b": [["0.2", "5"]],
            "a": [["0.2001", "6"]]
        }
    });
    let stale_trade = json!({
        "stream": "dogeusdt@trade",
        "data": {
            "e": "trade",
            "E": old_ms,
            "T": old_ms,
            "s": "DOGEUSDT",
            "t": 1,
            "p": "0.20005",
            "q": "10",
            "m": false,
            "X": "MARKET"
        }
    });
    let usdm = runtime.block_on(scripted_socket(0, vec![stale_depth, stale_trade]));
    with_binance(
        &runtime,
        "binance_lookback",
        &[("perp", "DOGEUSDT")],
        ("ws://unused", &usdm.url),
        Some("perp"),
        |root| {
            run_until_done(&runtime, run_from_env).expect_err("closed");
            let files = segment_files(&root.join("market_data/binance/usdm/events/DOGEUSDT"));
            assert_eq!(files.len(), 1, "{files:?}");
            let reader = apache_avro::Reader::new(std::fs::File::open(&files[0]).unwrap()).unwrap();
            let event_types: Vec<String> = reader
                .map(|row| match row.unwrap() {
                    apache_avro::types::Value::Record(fields) => fields
                        .into_iter()
                        .find(|(name, _)| name == "eventType")
                        .and_then(|(_, value)| match value {
                            apache_avro::types::Value::Enum(_, label) => Some(label),
                            _ => None,
                        })
                        .expect("eventType enum"),
                    other => panic!("expected record, got {other:?}"),
                })
                .collect();
            assert_eq!(
                event_types,
                vec!["Snapshot".to_string()],
                "partial-depth snapshot must be kept even when older than the lookback, while stale trade is dropped"
            );
        },
    );
}

/// A connection that stops sending frames (including pongs to our pings),
/// without closing, ends the recorder within `SILENCE_LIMIT`.
#[test]
fn a_silent_connection_ends_the_recorder() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let usdm = runtime.block_on(silent_socket());
    with_binance(
        &runtime,
        "binance_silent",
        &[("perp", "BTCUSDT")],
        ("ws://unused", &usdm.url),
        Some("perp"),
        |_| {
            let error = run_until_done(&runtime, run_from_env).expect_err("silent");
            assert!(
                error
                    .to_string()
                    .contains("Binance usdm websocket silent for"),
                "{error:#}"
            );
        },
    );
}
