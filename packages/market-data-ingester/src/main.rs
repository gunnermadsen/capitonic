use anyhow::Result;
use market_data_ingester::{bootstrap::Application, telemetry};

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    telemetry::initialize()?;
    Application::from_environment().await?.run().await
}
