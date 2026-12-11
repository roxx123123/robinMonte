//! Run from the workspace with `cargo run -p monte-market-data --example aster_futures -- BTCUSDT`.

use anyhow::{Result, ensure};
use monte_market_data::aster::check_futures_market_data;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let symbol = args.next().unwrap_or_else(|| "BTCUSDT".to_owned());
    ensure!(args.next().is_none(), "usage: aster_futures [SYMBOL]");
    println!("{:#?}", check_futures_market_data(&symbol).await?);
    Ok(())
}
