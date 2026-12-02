//! The seats host: one process that runs every seat's guardian
//! (ARCH-manifold-guardian-seat-processes *Seats host*).
//!
//! The daemon spawns the MG binary under [`mg_core::seats_host::ARGV0`] with
//! a control socket as stdin. Over it the host receives its settings, then
//! [`ToHost`] frames: seats to start and stop, and the bytes of each seat's
//! driven-DKG control stream. It answers with [`FromHost`] frames.
//!
//! Each seat runs `fedimint_server::run_driven` in its own task group, with
//! its own database, endpoints and metrics port, exactly as a separate
//! `fedimintd` would. A seat that ends is reported once its task group has
//! joined, so its database and ports are free when the daemon restarts it.
//! A seat whose tasks do not join is wedged: the host exits, ending every
//! seat, and the daemon starts a new host.
//!
//! What a separate `fedimintd` does once per process, the host does once:
//! logging, the TLS crypto provider, and start-time feature switches.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use fedimint_core::db::Database;
use fedimint_core::module::ApiAuth;
use fedimint_core::module::registry::ModuleRegistry;
use fedimint_core::task::TaskGroup;
use fedimint_core::util::SafeUrl;
use fedimint_rocksdb::RocksDb;
use fedimint_server::config::ConfigGenSettings;
use fedimint_server::config::driven::{Features, read_frame, write_frame};
use fedimint_server::config::io::DB_FILE;
use fedimint_server::core::ServerModuleInitRegistry;
use fedimint_server::net::api::ApiSecrets;
use fedimint_server::{ConnectionLimits, ConsensusStop, IrohNextApiSettings, ShutdownRequest};
use fedimint_server_core::ServerModuleInitRegistryExt as _;
use fedimint_server_core::bitcoin_rpc::DynServerBitcoinRpc;
use mg_core::seat_store::SharedStore;
use mg_core::seats_host::{
    FromHost, HostBitcoin, HostLaunch, SeatDatabase, SeatLaunch, SeatOutcome, ToHost,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

/// How long a seat's tasks may take to finish once it stops, as a separate
/// `fedimintd` allows its own before exiting.
const SEAT_JOIN_TIMEOUT: Duration = Duration::from_secs(10);

/// The defaults a separate `fedimintd` runs a seat with: MG sets none of
/// these.
const DB_CHECKPOINT_RETENTION: u64 = 1;
/// A shared-store seat keeps no checkpoints: a RocksDB checkpoint copies the
/// whole shared store, every seat's partition, each session.
const SHARED_DB_CHECKPOINT_RETENTION: u64 = 0;
const SESSION_TIMEOUT: Duration = Duration::from_secs(3600);
const IROH_API_MAX_CONNECTIONS: usize = 1000;
const IROH_API_MAX_REQUESTS_PER_CONNECTION: usize = 50;

/// Largest piece of a seat's control stream carried in one frame.
const CONTROL_CHUNK: usize = 16 * 1024;

/// Run the seats host until the daemon closes its control socket. Call with
/// logging set up and the crypto provider installed.
pub async fn run(modules: ServerModuleInitRegistry, code_version_hash: &str) -> anyhow::Result<()> {
    // Before any seat builds an iroh endpoint, whose timeouts it sets.
    Features::apply_from_env()?;
    let control = fedimint_server::inherited_control_socket()?;
    let (mut read, mut write) = control.into_split();
    let launch: HostLaunch = read_frame(&mut read)
        .await
        .context("reading the seats host settings")?;
    let shared = match &launch.shared_database {
        Some(path) => Some(SharedStore::new(Database::new(
            RocksDb::build(path)
                .open()
                .await
                .context("opening the shared seat store")?,
            ModuleRegistry::default(),
        ))),
        None => None,
    };
    let host = Host {
        shared,
        bitcoin_rpc: bitcoin_rpc(&launch).await?,
        settings_template: settings(&launch, &modules)?,
        modules,
        code_version_str: format!("{}+fedi", fedimint_core::version::cargo_pkg()),
        code_version_hash: code_version_hash.to_owned(),
    };
    info!(safe_to_share = true, "seats host started");

    let (to_daemon, mut outgoing) = mpsc::unbounded_channel::<FromHost>();
    let writer = tokio::spawn(async move {
        while let Some(frame) = outgoing.recv().await {
            if let Err(error) = write_frame(&mut write, &frame).await {
                warn!(%error, "seats host could not write to the daemon");
                return;
            }
        }
    });

    let mut seats: HashMap<u32, HostedSeat> = HashMap::new();
    loop {
        let frame = match read_frame::<_, ToHost>(&mut read).await {
            Ok(frame) => frame,
            Err(error) => {
                info!(%error, "daemon closed the seats host control channel");
                break;
            }
        };
        // A seat that ended since the last frame no longer has a route.
        seats.retain(|_, seat| !seat.control.is_closed());
        match frame {
            ToHost::Start(launch) => {
                let seat_no = launch.seat_no;
                let seat = host.start(launch, to_daemon.clone());
                seats.insert(seat_no, seat);
            }
            ToHost::Stop { seat_no } => {
                if let Some(seat) = seats.remove(&seat_no) {
                    let _ = seat.stop.send(());
                } else {
                    let _ = to_daemon.send(FromHost::Exited {
                        seat_no,
                        outcome: SeatOutcome::Stopped,
                    });
                }
            }
            ToHost::Control { seat_no, bytes } => {
                if let Some(seat) = seats.get(&seat_no) {
                    let _ = seat.control.send(bytes);
                }
            }
        }
    }
    writer.abort();
    Ok(())
}

/// What every seat in the host shares.
struct Host {
    /// The shared seat store, when the daemon runs seats from it.
    shared: Option<SharedStore>,
    modules: ServerModuleInitRegistry,
    bitcoin_rpc: DynServerBitcoinRpc,
    settings_template: ConfigGenSettings,
    code_version_str: String,
    code_version_hash: String,
}

/// The host's handle on one running seat.
struct HostedSeat {
    /// Bytes from the daemon for the seat's control stream.
    control: mpsc::UnboundedSender<Vec<u8>>,
    stop: oneshot::Sender<()>,
}

impl Host {
    fn start(&self, launch: SeatLaunch, to_daemon: mpsc::UnboundedSender<FromHost>) -> HostedSeat {
        let seat_no = launch.seat_no;
        let (seat_end, host_end) = tokio::io::duplex(CONTROL_CHUNK * 4);
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        tokio::spawn(bridge(seat_no, host_end, control_rx, to_daemon.clone()));

        let task_group = TaskGroup::new();
        let (done_tx, done_rx) = oneshot::channel();
        let guardian = self.guardian(launch, seat_end, task_group.clone());
        task_group.spawn_cancellable("guardian", async move {
            let _ = done_tx.send(guardian.await);
        });
        tokio::spawn(async move {
            let outcome = tokio::select! {
                result = done_rx => match result {
                    Ok(Ok(ConsensusStop::ScheduledShutdown(ShutdownRequest::AfterCurrentSession))) => {
                        SeatOutcome::SessionBoundary
                    }
                    Ok(Ok(stop)) => {
                        warn!(seat_no, ?stop, "seat stopped");
                        SeatOutcome::Failed
                    }
                    Ok(Err(error)) => {
                        warn!(seat_no, error = format_args!("{error:#}"), "seat failed");
                        SeatOutcome::Failed
                    }
                    // A task of the seat ended its task group.
                    Err(_) => SeatOutcome::Failed,
                },
                _ = stop_rx => SeatOutcome::Stopped,
            };
            task_group.shutdown();
            if let Err(error) = task_group.join_all(Some(SEAT_JOIN_TIMEOUT)).await {
                // Tasks that still run may hold the seat's database and
                // ports, so the seat cannot restart here: end the host.
                warn!(seat_no, %error, "a stopped seat's tasks did not finish; ending the seats host");
                std::process::exit(1);
            }
            let _ = to_daemon.send(FromHost::Exited { seat_no, outcome });
        });
        HostedSeat {
            control: control_tx,
            stop: stop_tx,
        }
    }

    fn guardian(
        &self,
        launch: SeatLaunch,
        control: tokio::io::DuplexStream,
        task_group: TaskGroup,
    ) -> impl Future<Output = anyhow::Result<ConsensusStop>> + Send + 'static {
        let settings = ConfigGenSettings {
            p2p_bind: launch.bind_p2p,
            api_bind: launch.bind_api,
            ui_bind: launch.bind_ui,
            ..self.settings_template.clone()
        };
        let modules = self.modules.clone();
        let shared = self.shared.clone();
        let bitcoin_rpc = self.bitcoin_rpc.clone();
        let code_version_str = self.code_version_str.clone();
        let code_version_hash = self.code_version_hash.clone();
        async move {
            // Each seat serves its own metrics port. The registry is the
            // process's, shared by every seat.
            fedimint_metrics::spawn_api_server(launch.bind_metrics, task_group.clone())
                .await
                .context("starting the seat's metrics server")?;
            let auth = ApiAuth::new(launch.api_auth.clone());
            let database = launch.database;
            let checkpoint_retention = match database {
                SeatDatabase::PerSeat => DB_CHECKPOINT_RETENTION,
                SeatDatabase::Shared(_) => SHARED_DB_CHECKPOINT_RETENTION,
            };
            fedimint_server::run_driven(
                control,
                launch.data_dir,
                Some(auth.clone()),
                Some(auth),
                ApiSecrets::default(),
                settings,
                Box::new(move |data_dir| Box::pin(open_database(database, shared, data_dir))),
                code_version_str,
                modules,
                task_group,
                bitcoin_rpc,
                Box::new(fedimint_server_ui::dashboard::router),
                checkpoint_retention,
                ConnectionLimits::new(
                    IROH_API_MAX_CONNECTIONS,
                    IROH_API_MAX_REQUESTS_PER_CONNECTION,
                ),
                code_version_hash,
                SESSION_TIMEOUT,
                None,
                vec![],
                Some(IrohNextApiSettings::new(None)),
            )
            .await
        }
    }
}

/// Open a seat's database where its launch says it lives.
async fn open_database(
    database: SeatDatabase,
    shared: Option<SharedStore>,
    data_dir: PathBuf,
) -> anyhow::Result<Database> {
    match database {
        SeatDatabase::PerSeat => {
            let rocks_db = RocksDb::build(data_dir.join(DB_FILE)).open().await?;
            Ok(Database::new(rocks_db, ModuleRegistry::default()))
        }
        SeatDatabase::Shared(storage) => {
            let shared =
                shared.context("a shared-store seat in a host without the shared store")?;
            Ok(storage.open_shared(&shared).await?)
        }
    }
}

/// Carry one seat's control stream between its duplex end and the daemon.
async fn bridge(
    seat_no: u32,
    stream: tokio::io::DuplexStream,
    mut from_daemon: mpsc::UnboundedReceiver<Vec<u8>>,
    to_daemon: mpsc::UnboundedSender<FromHost>,
) {
    let (mut read, mut write) = tokio::io::split(stream);
    let outbound = async {
        let mut buffer = vec![0_u8; CONTROL_CHUNK];
        loop {
            match read.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => {
                    let frame = FromHost::Control {
                        seat_no,
                        bytes: buffer[..read].to_vec(),
                    };
                    if to_daemon.send(frame).is_err() {
                        return;
                    }
                }
            }
        }
    };
    let inbound = async {
        while let Some(bytes) = from_daemon.recv().await {
            if write.write_all(&bytes).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        () = outbound => {}
        () = inbound => {}
    }
}

async fn bitcoin_rpc(launch: &HostLaunch) -> anyhow::Result<DynServerBitcoinRpc> {
    match &launch.bitcoin {
        HostBitcoin::Esplora { url } => {
            fedimintd::server_bitcoin_rpc(None, Some(&SafeUrl::parse(url)?)).await
        }
        HostBitcoin::Bitcoind {
            url,
            username,
            password,
            esplora_fallback,
        } => {
            let esplora = esplora_fallback
                .as_deref()
                .map(SafeUrl::parse)
                .transpose()?;
            fedimintd::server_bitcoin_rpc(
                Some(fedimintd::BitcoindAuth {
                    url: SafeUrl::parse(url)?,
                    username: username.clone(),
                    password: password.clone(),
                }),
                esplora.as_ref(),
            )
            .await
        }
    }
}

/// The settings every seat shares; each seat sets its own binds.
fn settings(
    launch: &HostLaunch,
    modules: &ServerModuleInitRegistry,
) -> anyhow::Result<ConfigGenSettings> {
    let unbound = std::net::SocketAddr::from(([127, 0, 0, 1], 0));
    Ok(ConfigGenSettings {
        p2p_bind: unbound,
        api_bind: unbound,
        ui_bind: unbound,
        p2p_url: None,
        api_url: None,
        enable_iroh: true,
        iroh_dns: Some(SafeUrl::parse(&launch.iroh_dns)?),
        iroh_relays: vec![],
        network: launch.bitcoin_network,
        available_modules: modules.kinds(),
        default_modules: modules.default_modules(),
    })
}
