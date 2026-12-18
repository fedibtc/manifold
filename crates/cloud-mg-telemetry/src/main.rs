use clap::Parser as _;
use fedi_decentralized_cloud_mg_telemetry::{Args, init_logging, serve};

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
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    init_logging();
    serve(Args::parse()).await
}
