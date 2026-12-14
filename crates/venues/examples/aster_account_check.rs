#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let check = monte_venues::aster::check_perp_account(
        &std::env::var("ASTER_USER")?,
        &std::env::var("ASTER_SIGNER")?,
        &std::env::var("ASTER_SIGNER_PRIVATE_KEY")?,
        "LTCUSDT",
    ).await?;
    println!("One-way perpetual account verified. Open orders: {}. Flat: {}",
        check.working_orders, check.position == 0.0);
    Ok(())
}
