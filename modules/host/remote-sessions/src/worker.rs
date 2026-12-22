//! Install the same session menu from a signed SDK package.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    vibeshine_sdk::client::worker::router(vibeshine_remote_sessions::RemoteSessions)?.publish()?;
    Ok(())
}
