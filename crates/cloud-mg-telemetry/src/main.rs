use clap::Parser as _;
use fedi_decentralized_cloud_mg_telemetry::{Args, init_logging, serve};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Prefers the post-quantum hybrid key exchange.
    let _ = fedimint_core::rustls::crypto_provider().install_default();
    init_logging();
    serve(Args::parse()).await
}
