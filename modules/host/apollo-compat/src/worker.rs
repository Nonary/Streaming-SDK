//! Independently packaged client protocol provider.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    vibeshine_sdk::client::worker::router(vibeshine_apollo::Apollo)?.publish()?;
    Ok(())
}
