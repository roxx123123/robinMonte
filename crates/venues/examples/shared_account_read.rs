#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let check = monte_venues::aster::check_perp_account(
        &std::env::var("ASTER_USER")?,
        &std::env::var("ASTER_SIGNER")?,
        &std::env::var("ASTER_SIGNER_PRIVATE_KEY")?,
        &std::env::var("MONTE_CHECK_SYMBOL")?,
    ).await?;
    println!("One-way perpetual account verified. Open orders: {}. Flat: {}",
        check.working_orders, check.position == 0.0);
    println!("position={}", check.position);
    if check.working_orders != 0 { return Err("open orders present".into()); }
    Ok(())
}
