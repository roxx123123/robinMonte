//! Market definitions for Aster V3 USDT perpetuals.

use crate::binance::{self, Category, ExchangeInfo, MarketDefinition, MarketId};
use crate::market_rest::get_json;

pub const VENUE: &str = "ASTER";
pub const REST_URL: &str = "https://fapi.asterdex.com";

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
