//! PROTOTYPE, not for production: a measurement harness for hosting several
//! fedimintd seats in one process instead of one process per seat.
//!
//! Entered through argv[0] `mg-seat-bench` (like the bundled `fedimintd`), so
//! the baseline (one bundled-fedimintd process per seat) and the prototype
//! (all seats in one process) run the same binary, allocator, and module
//! registry.
//!
//! - `gen` writes trusted-dealer configurations for `federations` local
//!   federations of `peers` guardians each, plus a manifest with each seat's
//!   ports and the loopback iroh routes between them.
//! - `multi` runs the named seats of a manifest in this one process, each with
//!   its own task group, data directory, keys, endpoints, and Bitcoin client.
//!   With `--shared-db` every seat uses one RocksDB, partitioned by a per-seat
//!   key prefix.
//!
//! Hacks, all deliberate for the prototype (see the PR description):
//! - configurations come from the trusted dealer, not the driven DKG;
//! - the per-process setup of `fedimintd::run` (tracing, crypto provider,
//!   features, kill handler, metrics server) runs once for the process;
//! - every seat shares the one global Prometheus registry;
//! - a failed seat only logs; nothing respawns it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use clap::Parser;
use fedimint_core::PeerId;
use fedimint_core::core::ModuleKind;
use fedimint_core::db::Database;
use fedimint_core::module::ApiAuth;
use fedimint_core::module::registry::ModuleRegistry;
use fedimint_core::setup_code::{PeerEndpoints, PeerSetupCode};
use fedimint_core::task::TaskGroup;
use fedimint_core::util::SafeUrl;
use fedimint_core::version::DkgVersion;
use fedimint_rocksdb::RocksDb;
use fedimint_server::config::io::{DB_FILE, write_server_config};
use fedimint_server::config::{ConfigGenParams, ConfigGenSettings, ServerConfig};
use fedimint_server::net::api::ApiSecrets;
use fedimint_server::{ConnectionLimits, IrohNextApiSettings};
use fedimint_server_bitcoin_rpc::bitcoind::BitcoindClient;
use fedimint_server_bitcoin_rpc::tracked::ServerBitcoinRpcTracked;
use fedimint_server_core::ServerModuleInitRegistryExt as _;
use fedimint_server_core::bitcoin_rpc::IServerBitcoinRpc as _;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

pub(crate) const ARGV0: &str = "mg-seat-bench";

/// Ports per seat; the iroh 1.0 API listener defaults to the api port + 10.
const PORT_STRIDE: u16 = 20;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// The module set MG's formation leader commits.
const MODULE_KINDS: [&str; 5] = [
    "mintv2",
    "walletv2",
    "lnv2",
    "meta",
    "multi_sig_stability_pool",
];

pub(crate) fn is_seat_bench() -> bool {
    std::env::args_os()
        .next()
        .is_some_and(|argv0| Path::new(&argv0).file_name() == Some(std::ffi::OsStr::new(ARGV0)))
}

#[derive(Parser)]
enum BenchArgs {
    /// Write trusted-dealer configurations and a manifest.
    Gen {
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        federations: u16,
        #[arg(long)]
        peers: u16,
        #[arg(long)]
        base_port: u16,
    },
    /// Run several seats of a manifest in this process.
    Multi {
        #[arg(long)]
        manifest: PathBuf,
        /// Seat indices to run, comma separated.
        #[arg(long, value_delimiter = ',')]
        seats: Vec<usize>,
        /// One RocksDB at this path for every seat, partitioned by prefix.
        #[arg(long)]
        shared_db: Option<PathBuf>,
        #[arg(long)]
        bitcoind_url: SafeUrl,
        #[arg(long)]
        bitcoind_username: String,
        #[arg(long)]
        bitcoind_password: String,
        #[arg(long, env = "FM_PASSWORD_API")]
        password: String,
        #[arg(long, env = "FM_IROH_DNS")]
        iroh_dns: Option<SafeUrl>,
        /// One metrics server for the whole process.
        #[arg(long)]
        bind_metrics: Option<SocketAddr>,
    },
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    /// `FM_IROH_CONNECT_OVERRIDES_PLAIN` value routing every p2p endpoint to
    /// its loopback port.
    iroh_overrides: String,
    seats: Vec<SeatEntry>,
}

#[derive(Serialize, Deserialize, Clone)]
struct SeatEntry {
    index: usize,
    federation: u16,
    peer: u16,
    data_dir: PathBuf,
    p2p: u16,
    api: u16,
    ui: u16,
    metrics: u16,
}

pub(crate) async fn run(
    registry: fedimint_server_core::ServerModuleInitRegistry,
) -> anyhow::Result<()> {
    match BenchArgs::parse() {
        BenchArgs::Gen {
            out,
            federations,
            peers,
            base_port,
        } => generate(&registry, &out, federations, peers, base_port),
        BenchArgs::Multi {
            manifest,
            seats,
            shared_db,
            bitcoind_url,
            bitcoind_username,
            bitcoind_password,
            password,
            iroh_dns,
            bind_metrics,
        } => {
            let manifest: Manifest = serde_json::from_slice(&std::fs::read(&manifest)?)?;
            let seats = seats
                .iter()
                .map(|index| {
                    manifest
                        .seats
                        .get(*index)
                        .cloned()
                        .with_context(|| format!("no seat {index} in the manifest"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            run_multi(
                registry,
                seats,
                shared_db,
                BitcoindArgs {
                    url: bitcoind_url,
                    username: bitcoind_username,
                    password: bitcoind_password,
                },
                password,
                iroh_dns,
                bind_metrics,
            )
            .await
        }
    }
}

/// The version string `fedimintd::run` derives for the bundled build: the
/// fedimintd package version plus the `fedi` vendor suffix. Hard-coded for the
/// prototype; `fedimintd` does not export its package version.
fn code_version_str() -> String {
    "0.13.1+fedi".to_owned()
}

fn random_iroh_key() -> anyhow::Result<iroh_base_035::SecretKey> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(iroh_base_035::SecretKey::from_bytes(&bytes))
}

fn generate(
    registry: &fedimint_server_core::ServerModuleInitRegistry,
    out: &Path,
    federations: u16,
    peers: u16,
    base_port: u16,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(out)?;
    let code_version = code_version_str();
    let fedimint_version = DkgVersion::parse(&code_version)?;
    let enabled: BTreeSet<ModuleKind> = MODULE_KINDS
        .iter()
        .map(|kind| ModuleKind::clone_from_str(kind))
        .collect();
    for kind in &enabled {
        anyhow::ensure!(
            registry.get(kind).is_some(),
            "module {kind} is not in the bundled registry"
        );
    }
    let mut seats = Vec::new();
    let mut overrides = Vec::new();
    for federation in 0..federations {
        let keys = (0..peers)
            .map(|_| Ok((random_iroh_key()?, random_iroh_key()?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let setup_codes: BTreeMap<PeerId, PeerSetupCode> = keys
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
                        federation_name: Some(format!("bench-{federation}")),
                        disable_base_fees: None,
                        enabled_modules: Some(enabled.clone()),
                        federation_size: Some(u32::from(peers)),
                        network: bitcoin::Network::Regtest,
                        fedimint_version: fedimint_version.clone(),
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
                        peers: setup_codes.clone(),
                        meta: BTreeMap::from([(
                            "federation_name".to_owned(),
                            format!("bench-{federation}"),
                        )]),
                        disable_base_fees: false,
                        enabled_modules: enabled.clone(),
                        network: bitcoin::Network::Regtest,
                    },
                )
            })
            .collect();
        let configs = ServerConfig::trusted_dealer_gen(&params, registry, &code_version);
        for (peer, config) in configs {
            let index = seats.len();
            let port = base_port + PORT_STRIDE * u16::try_from(index)?;
            let data_dir = out.join(format!("seat-{index}")).join("data");
            std::fs::create_dir_all(&data_dir)?;
            write_server_config(&config, &data_dir, registry, None)?;
            let (_, p2p_sk) = &keys[peer.to_usize()];
            overrides.push(format!("{}=127.0.0.1:{port}", p2p_sk.public()));
            seats.push(SeatEntry {
                index,
                federation,
                peer: u16::from(peer),
                data_dir,
                p2p: port,
                api: port + 1,
                ui: port + 2,
                metrics: port + 3,
            });
        }
    }
    let manifest = Manifest {
        iroh_overrides: overrides.join(","),
        seats,
    };
    std::fs::write(
        out.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(())
}

struct BitcoindArgs {
    url: SafeUrl,
    username: String,
    password: String,
}

/// Key prefix of a seat's partition in the shared database. The server's own
/// keys start with small prefix bytes; 0xF0 keeps seats clear of them only
/// for readability: every seat key is under its partition anyway.
fn seat_db_prefix(index: usize) -> Vec<u8> {
    let mut prefix = vec![0xF0];
    prefix.extend_from_slice(&(index as u32).to_be_bytes());
    prefix
}

async fn run_multi(
    registry: fedimint_server_core::ServerModuleInitRegistry,
    seats: Vec<SeatEntry>,
    shared_db: Option<PathBuf>,
    bitcoind: BitcoindArgs,
    password: String,
    iroh_dns: Option<SafeUrl>,
    bind_metrics: Option<SocketAddr>,
) -> anyhow::Result<()> {
    // Once per process: everything `fedimintd::run` does before its server,
    // including the bundled fedimintd's one safe-event journal.
    let mut tracing_setup = fedimint_logging::TracingSetup::default();
    if let Some(directory) = std::env::var_os(mg_core::seat_process::SAFE_EVENT_DIR_ENV) {
        tracing_setup.with_boxed_extra_layer(safe_tracing::layer(PathBuf::from(directory))?);
    }
    tracing_setup.init().context("tracing")?;
    fedimint_core::rustls::install_crypto_provider().await;
    fedimint_server::config::driven::Features::apply_from_env()?;
    let root = TaskGroup::new();
    root.install_kill_handler();
    if let Some(bind) = bind_metrics {
        fedimint_metrics::spawn_api_server(bind, root.clone()).await?;
    }
    let shared = match shared_db {
        Some(path) => Some(Database::new(
            RocksDb::build(path).open().await?,
            ModuleRegistry::default(),
        )),
        None => None,
    };
    let code_version = code_version_str();
    // fedimintd's default is 1; 0 turns the per-session checkpoint off, to
    // separate its cost (on a shared DB every seat checkpoints the whole DB).
    let db_checkpoint_retention: u64 = std::env::var("MG_BENCH_DB_CHECKPOINT_RETENTION")
        .map_or(Ok(1), |value| value.parse())
        .context("MG_BENCH_DB_CHECKPOINT_RETENTION")?;
    info!(
        seats = seats.len(),
        shared_db = shared.is_some(),
        "Starting multi-seat host"
    );

    for seat in seats {
        let db = match &shared {
            Some(db) => db.with_prefix(seat_db_prefix(seat.index)),
            None => Database::new(
                RocksDb::build(seat.data_dir.join(DB_FILE)).open().await?,
                ModuleRegistry::default(),
            ),
        };
        let bitcoin_rpc = ServerBitcoinRpcTracked::new(
            BitcoindClient::new(
                bitcoind.username.clone(),
                bitcoind.password.clone(),
                &bitcoind.url,
            )?
            .into_dyn(),
            "server",
        )
        .into_dyn();
        let api_bind: SocketAddr = format!("127.0.0.1:{}", seat.api).parse()?;
        let settings = ConfigGenSettings {
            p2p_bind: format!("127.0.0.1:{}", seat.p2p).parse()?,
            api_bind,
            ui_bind: format!("127.0.0.1:{}", seat.ui).parse()?,
            p2p_url: None,
            api_url: None,
            enable_iroh: true,
            iroh_dns: iroh_dns.clone(),
            iroh_relays: vec![],
            network: bitcoin::Network::Regtest,
            available_modules: registry.kinds(),
            default_modules: registry.default_modules(),
        };
        let task_group = root.make_subgroup();
        let registry = registry.clone();
        let code_version = code_version.clone();
        let auth = ApiAuth::new(password.clone());
        let index = seat.index;
        let seat_group = task_group.clone();
        task_group.spawn_cancellable(format!("seat-{index}"), async move {
            let result = fedimint_server::run_with_iroh_p2p_relays_and_next_api(
                seat.data_dir,
                Some(auth.clone()),
                Some(auth),
                ApiSecrets::default(),
                settings,
                db,
                code_version,
                fedimint_core::fedimint_build_code_version_env!().to_owned(),
                registry,
                seat_group,
                bitcoin_rpc,
                Box::new(fedimint_server_ui::setup::router),
                Box::new(fedimint_server_ui::dashboard::router),
                db_checkpoint_retention,
                Duration::from_secs(3600),
                None,
                ConnectionLimits::new(1000, 50),
                vec![],
                Some(IrohNextApiSettings::new(None)),
            )
            .await;
            match result {
                Ok(stop) => info!(seat = index, ?stop, "Seat stopped"),
                Err(err) => error!(seat = index, error = format_args!("{err:#}"), "Seat failed"),
            }
        });
    }

    root.make_handle().make_shutdown_rx().await;
    root.join_all(Some(SHUTDOWN_TIMEOUT)).await?;
    Ok(())
}
