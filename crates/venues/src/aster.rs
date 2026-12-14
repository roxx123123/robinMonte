//! Market definitions for Aster V3 USDT perpetuals.

mod rest;
mod orders;
pub mod budget;
mod live;

pub use live::{AsterLiveConfig, connect_aster_live_venue};
pub use rest::{AsterAccountCheck, check_perp_account};

use crate::binance::{self, Category, ExchangeInfo, MarketDefinition, MarketId};
use crate::market_rest::get_json;

/// Opt in to per-symbol account sharing on a single host. Each process owns a
/// distinct low byte of the signer's microsecond nonces.
pub fn nonce_lane() -> Result<Option<u8>, String> {
    match std::env::var("ASTER_NONCE_LANE") {
        Ok(value) => value.parse::<u8>().map(Some).map_err(|_| "invalid ASTER_NONCE_LANE".into()),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err("invalid ASTER_NONCE_LANE".into()),
    }
}

pub const VENUE: &str = "ASTER";
pub const REST_URL: &str = "https://fapi.asterdex.com";
pub const PRIVATE_WS_URL: &str = "wss://fstream.asterdex.com";
pub const CHAIN_ID: u64 = 1666;

pub(crate) use rest::read_balances;

pub async fn fetch_perp_definitions(
    http: &reqwest::Client,
    rest_url: &str,
    markets: &[MarketId],
) -> Result<Vec<MarketDefinition>, String> {
    let url = format!("{}/fapi/v3/exchangeInfo", rest_url.trim_end_matches('/'));
    let listing = get_json(http, "Aster", &url).await?;
    resolve_perp(markets, listing)
}

fn resolve_perp(
    markets: &[MarketId],
    mut listing: ExchangeInfo,
) -> Result<Vec<MarketDefinition>, String> {
    if markets
        .iter()
        .any(|market| market.category != Category::Perp)
    {
        return Err("the Aster recorder requires perpetual market IDs".to_owned());
    }
    listing.symbols.retain(|market| {
        market.quote_asset == "USDT" && market.status.as_deref() == Some("TRADING")
    });
    let mut definitions = binance::resolve(markets, &ExchangeInfo { symbols: vec![] }, &listing)
        .map_err(|error| error.replace("Binance", "Aster"))?;
    for definition in &mut definitions {
        definition.instrument = format!("{VENUE}.{}", definition.instrument_symbol());
    }
    Ok(definitions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aster_marks_usdt_perps_with_their_own_instrument_prefix() {
        let listing = serde_json::from_str(r#"{"symbols":[{"symbol":"LTCUSDT","status":"TRADING","baseAsset":"LTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.01"},{"filterType":"LOT_SIZE","stepSize":"0.001"}]}]}"#).unwrap();
        let request = [MarketId {
            category: Category::Perp,
            symbol: "LTCUSDT".to_owned(),
        }];
        let definitions = resolve_perp(&request, listing).unwrap();
        assert_eq!(definitions[0].instrument, "ASTER.LTCUSDTP");
        assert_eq!(definitions[0].step_size, "0.001");
    }
}
