use super::continuation::ReplayContinuation;
use super::level_archive::{LevelArchive, load_level_packets};
use crate::level_events::{ArchivedTradeSide, BOOK_TRADE_TYPE};
use monte_core::{InstrumentId, Timestamp};
use monte_engine::MarketDataPacket;
#[cfg(test)]
use monte_engine::MarketDataUpdate;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(feature = "profiling")]
use super::HistoricalReplayProfile;
use super::recorded_markets::find_market_stream_dir;

const ARCHIVE: LevelArchive = LevelArchive {
    trade_side: ArchivedTradeSide::Aggressor,
    // Binance's USD-M `X`, archived as `tradeType`.
    book_trade_type: Some(BOOK_TRADE_TYPE),
    // Every partial-depth message is a whole book, and the diff-depth
    // recorder archives its book every minute.
    seeds_from_snapshot: true,
};

/// Replay a Binance archive file through this venue's own archive config,
/// for the recorder's round-trip test.
#[cfg(test)]
pub(crate) fn replay_archive_file(
    path: &Path,
    instrument: &InstrumentId,
) -> Result<Vec<MarketDataUpdate>> {
    super::level_archive::replay_archive_file(&ARCHIVE, path, instrument)
}

/// Load packets from a Binance archive under `market_data_root` as replay
/// does, for the recorder's replay-seeding test. `continuing` stands for a
/// later window of a continuous replay.
#[cfg(test)]
pub(crate) fn load_test_packets(
    market_data_root: &Path,
    instrument: &InstrumentId,
    start_ns: Timestamp,
    end_ns: Timestamp,
    continuing: bool,
) -> Result<Vec<MarketDataPacket>> {
    let mut continuation = ReplayContinuation::default();
    continuation.initialized = continuing;
    BinanceHistoricalSource { native_bbo: false }.load_packets(
        market_data_root,
        instrument,
        start_ns,
        end_ns,
        false,
        Some(&mut continuation),
        #[cfg(feature = "profiling")]
        None,
    )
}

pub(crate) struct BinanceHistoricalSource {
    pub(crate) native_bbo: bool,
}

impl BinanceHistoricalSource {
    pub(crate) fn load_packets(
        &self,
        market_data_root: &Path,
        instrument: &InstrumentId,
        start_ns: Timestamp,
        end_ns: Timestamp,
        require_end_coverage: bool,
        continuation: Option<&mut ReplayContinuation>,
        #[cfg(feature = "profiling")] profile: Option<&mut HistoricalReplayProfile>,
    ) -> Result<Vec<MarketDataPacket>> {
        load_level_packets(
            &ARCHIVE,
            &market_dir(market_data_root, instrument, self.native_bbo)?,
            instrument,
            start_ns,
            end_ns,
            require_end_coverage,
            continuation,
            #[cfg(feature = "profiling")]
            profile,
        )
    }
}

/// The market directory `instrument` is recorded in, named by its newest
/// segment header or, for segments recorded before the header existed, its
/// sidecar.
fn market_dir(
    market_data_root: &Path,
    instrument: &InstrumentId,
    native_bbo: bool,
) -> Result<PathBuf> {
    let stream = if native_bbo { "bbo" } else { "events" };
    if instrument.as_str().starts_with("ASTER.") {
        return find_market_stream_dir(
            market_data_root,
            "aster",
            &["usdm"],
            "Aster",
            instrument.as_str(),
            stream,
        );
    }
    find_market_stream_dir(
        market_data_root,
        "binance",
        &["spot", "usdm"],
        "Binance",
        instrument.as_str(),
        stream,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::recorded_markets::write_legacy_market;
    use serde_json::json;

    #[test]
    fn a_sidecar_names_a_market_recorded_before_headers() {
        let root = std::env::temp_dir().join(format!("binance_sidecar_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write_legacy_market(
            &root.join("binance/usdm/events/MONUSDT"),
            "binance",
            "BINANCE.MONUSDTP",
            json!({"category": "perp", "symbol": "MONUSDT"}),
            json!({}),
        );
        assert_eq!(
            market_dir(&root, &InstrumentId::from("BINANCE.MONUSDTP"), false).unwrap(),
            root.join("binance/usdm/events/MONUSDT")
        );
        for other in ["BINANCE.MONUSDT", "BINANCE_PERP.MONUSDT"] {
            assert!(
                market_dir(&root, &InstrumentId::from(other), false).is_err(),
                "{other} should not resolve"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
