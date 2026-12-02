//! LAB ONLY, not for production: writes trusted-dealer configurations for
//! local federations so `scripts/mg-network-lab` can run real bundled
//! `fedimintd` seats and measure their network traffic.
//!
//! Entered through argv[0] `mg-net-lab`. The lab applies this file to a
//! release checkout at build time; it is never part of a shipped MG.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::Parser;
use fedimint_core::PeerId;
use fedimint_core::core::ModuleKind;
use fedimint_core::setup_code::{PeerEndpoints, PeerSetupCode};
use fedimint_server::config::io::write_server_config;
use fedimint_server::config::{ConfigGenParams, ServerConfig};

pub(crate) const ARGV0: &str = "mg-net-lab";

/// The module set MG's formation leader commits.
const MODULE_KINDS: [&str; 5] = [
    "mintv2",
    "walletv2",
    "lnv2",
    "meta",
    "multi_sig_stability_pool",
];

pub(crate) fn is_net_lab() -> bool {
    std::env::args_os()
        .next()
        .is_some_and(|argv0| Path::new(&argv0).file_name() == Some(std::ffi::OsStr::new(ARGV0)))
}

#[derive(Parser)]
enum Command {
    /// Write trusted-dealer configurations and a manifest.
    Gen(GenArgs),
    /// Bind one idle iroh endpoint the way a seat does and print this
    /// network namespace's byte counters every interval.
    IdleEndpoint(IdleArgs),
}

#[derive(clap::Args)]
struct IdleArgs {
    /// `v035`: the seat's legacy API endpoint (Fedimint relays).
    /// `v1`: the seat's iroh 1.x API endpoint (n0 relays, n0 and pkarr
    /// discovery); the P2P endpoint differs only in its address filter.
    #[arg(long)]
    stack: String,
    #[arg(long, default_value = "https://dns.iroh.link/pkarr")]
    iroh_dns: fedimint_core::util::SafeUrl,
    #[arg(long, default_value_t = 60)]
    interval_secs: u64,
    #[arg(long)]
    minutes: u64,
}

#[derive(clap::Args)]
struct GenArgs {
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    federations: u16,
    #[arg(long)]
    peers: u16,
    /// The code version the bundled fedimintd reports, such as `0.13.1+fedi`.
    #[arg(long)]
    code_version: String,
}

fn random_key() -> anyhow::Result<[u8; 32]> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub(crate) async fn run(
    registry: &fedimint_server_core::ServerModuleInitRegistry,
) -> anyhow::Result<()> {
    match Command::parse() {
        Command::Gen(args) => generate(registry, args),
        Command::IdleEndpoint(args) => idle_endpoint(args).await,
    }
}

/// Bytes received and sent on every non-loopback interface.
fn netns_bytes() -> anyhow::Result<(u64, u64)> {
    let dev = std::fs::read_to_string("/proc/self/net/dev")?;
    let mut total = (0, 0);
    for line in dev.lines().skip(2) {
        let (name, counters) = line.split_once(':').context("net/dev line")?;
        if name.trim() == "lo" {
            continue;
        }
        let counters: Vec<u64> = counters
            .split_ascii_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()?;
        total.0 += counters[0];
        total.1 += counters[8];
    }
    Ok(total)
}

async fn idle_endpoint(args: IdleArgs) -> anyhow::Result<()> {
    let bind: std::net::SocketAddr = "0.0.0.0:0".parse()?;
    let key = random_key()?;
    // Hold whichever endpoint the stack names until the end.
    let _endpoint: Box<dyn std::any::Any> = match args.stack.as_str() {
        "v035" => {
            let endpoint = match fedimint_core::net::iroh::build_iroh_endpoint(
                iroh_base_035::SecretKey::from_bytes(&key),
                bind,
                Some(args.iroh_dns.clone()),
                vec![],
                b"lab-idle",
            )
            .await
            {
                Ok(endpoint) => endpoint,
                Err(error) => anyhow::bail!("binding the 0.35 endpoint: {error}"),
            };
            Box::new(endpoint)
        }
        "v1" => {
            use iroh::address_lookup::{DnsAddressLookup, PkarrPublisher, PkarrResolver};
            let dns = args.iroh_dns.clone().to_unsafe();
            // fedimint-server's `build_iroh_v1_endpoint` with its defaults.
            let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .address_lookup(PkarrPublisher::builder(dns.clone()))
                .address_lookup(PkarrResolver::builder(dns))
                .address_lookup(PkarrPublisher::n0_dns())
                .address_lookup(DnsAddressLookup::n0_dns())
                .address_lookup(PkarrResolver::n0_dns())
                .relay_mode(iroh::RelayMode::Default)
                .secret_key(iroh::SecretKey::from_bytes(&key))
                .alpns(vec![b"lab-idle".to_vec()])
                .clear_ip_transports()
                .bind_addr(bind)?
                .bind()
                .await?;
            Box::new(endpoint)
        }
        "none" => Box::new(()),
        other => anyhow::bail!("unknown stack {other}"),
    };
    let start = std::time::Instant::now();
    let (rx0, tx0) = netns_bytes()?;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(args.interval_secs)).await;
        let (rx, tx) = netns_bytes()?;
        let elapsed = start.elapsed().as_secs_f64();
        println!(
            "{}",
            serde_json::json!({
                "stack": args.stack, "elapsed_s": elapsed,
                "rx_bytes": rx - rx0, "tx_bytes": tx - tx0,
            })
        );
        if elapsed >= (args.minutes * 60) as f64 {
            return Ok(());
        }
    }
}

fn generate(
    registry: &fedimint_server_core::ServerModuleInitRegistry,
    args: GenArgs,
) -> anyhow::Result<()> {
    let enabled: BTreeSet<ModuleKind> = MODULE_KINDS
        .iter()
        .map(|kind| ModuleKind::clone_from_str(kind))
        .collect();
    for kind in &enabled {
        anyhow::ensure!(registry.get(kind).is_some(), "module {kind} is not bundled");
    }
    let setup_code_version = LAB_SETUP_CODE_VERSION;
    std::fs::create_dir_all(&args.out)?;
    let mut seats = Vec::new();
    for federation in 0..args.federations {
        let keys = (0..args.peers)
            .map(|_| {
                Ok((
                    iroh_base_035::SecretKey::from_bytes(&random_key()?),
                    iroh_base_035::SecretKey::from_bytes(&random_key()?),
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let codes: BTreeMap<PeerId, PeerSetupCode> = keys
            .iter()
            .enumerate()
            .map(|(peer, (api_sk, p2p_sk))| {
                (
                    PeerId::from(peer as u16),
                    PeerSetupCode {
                        name: format!("guardian-{peer}"),
                        endpoints: PeerEndpoints::Iroh {
                            api_pk: api_sk.public(),
                            p2p_pk: p2p_sk.public(),
                        },
                        federation_name: Some(format!("lab-{federation}")),
                        disable_base_fees: None,
                        enabled_modules: Some(enabled.clone()),
                        federation_size: Some(u32::from(args.peers)),
                        network: bitcoin::Network::Regtest,
                        fedimint_version: setup_code_version.clone(),
                    },
                )
            })
            .collect();
        let params: BTreeMap<PeerId, ConfigGenParams> = keys
            .iter()
            .enumerate()
            .map(|(peer, (api_sk, p2p_sk))| {
                (
                    PeerId::from(peer as u16),
                    ConfigGenParams {
                        identity: PeerId::from(peer as u16),
                        tls_key: None,
                        iroh_api_sk: Some(api_sk.clone()),
                        iroh_p2p_sk: Some(p2p_sk.clone()),
                        peers: codes.clone(),
                        meta: BTreeMap::from([(
                            "federation_name".to_owned(),
                            format!("lab-{federation}"),
                        )]),
                        disable_base_fees: false,
                        enabled_modules: enabled.clone(),
                        network: bitcoin::Network::Regtest,
                    },
                )
            })
            .collect();
        let configs = ServerConfig::trusted_dealer_gen(&params, registry, &args.code_version);
        for (peer, config) in configs {
            let data_dir = args
                .out
                .join(format!("fed{federation}-peer{}", peer.to_usize()));
            std::fs::create_dir_all(&data_dir)?;
            write_server_config(&config, &data_dir, registry, None)
                .with_context(|| format!("writing {}", data_dir.display()))?;
            let (_, p2p_sk) = &keys[peer.to_usize()];
            seats.push(serde_json::json!({
                "federation": federation,
                "peer": peer.to_usize(),
                "data_dir": data_dir,
                "p2p_pk": p2p_sk.public().to_string(),
            }));
        }
    }
    std::fs::write(
        args.out.join("manifest.json"),
        serde_json::to_vec_pretty(&serde_json::json!({ "seats": seats }))?,
    )?;
    Ok(())
}
