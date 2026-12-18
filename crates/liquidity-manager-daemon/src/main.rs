//! `liquidity-manager-daemon` entry point: tracing, CLI parsing, and the choice
//! between normal and restore-only boot.

use fedi_decentralized_liquidity_manager_daemon::{
    CliCommand, DaemonMode, parse_cli, run_daemon, run_restore_daemon,
};
use fedi_decentralized_peer_badge_verifier::PeerBadgeVerifier;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

#[cfg(not(any(target_env = "msvc", target_os = "ios", target_os = "android")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Built-in jemalloc options, the same as the MG daemon's. A background
/// thread returns freed pages within about a second. Heap profiling is
/// compiled in but not sampling. `MALLOC_CONF` overrides these per option.
///
/// jemalloc reads this symbol by name. On Linux the
/// `unprefixed_malloc_on_supported_platforms` feature of `tikv-jemalloc-sys`
/// leaves it without the `_rjem_` prefix.
#[cfg(target_os = "linux")]
#[used]
#[unsafe(export_name = "malloc_conf")]
static MALLOC_CONF: Option<&std::ffi::c_char> = Some(unsafe {
    &*c"background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:0,prof:true,prof_active:false"
        .as_ptr()
});

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    init_tracing();

    match parse_cli() {
        CliCommand::RunDaemon(args) => {
            match args.mode {
                DaemonMode::Restore => return run_restore_daemon(args).await,
                DaemonMode::Normal => {}
            }
            let peer_badge_verifier =
                PeerBadgeVerifier::try_from_profile(&args.manifold_environment.profile()?)?;
            run_daemon(args, peer_badge_verifier).await?
        }
    }

    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(filter)
        .init();
}
