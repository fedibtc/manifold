//! The daemon's side of the seats host: one process that runs every seat's
//! guardian (ARCH-manifold-guardian-seat-processes *Seats host*).
//!
//! With `single_process_seats` on, a seat's [`SeatProcess`] is a seat inside
//! one shared host process instead of its own `fedimintd` child. The seat
//! loop cannot tell the difference: it still gets a driven-DKG control
//! socket, an exit to wait for, and a consuming stop. This module owns the
//! host process and the wire between the two:
//!
//! - The daemon spawns the bundled binary under [`ARGV0`] with a control
//!   socket as stdin, under the same containment as a seat child: a
//!   scrubbed environment, kill-on-drop and the parent-death signal.
//! - Frames in both directions are [`ToHost`] and [`FromHost`]. Each seat's
//!   driven-DKG byte stream travels inside them as [`ToHost::Control`] and
//!   [`FromHost::Control`], so a seat gets an ordinary socket on each side.
//! - A seat that stops is reported with [`FromHost::Exited`]. A host that
//!   dies, or that does not stop a seat within [`STOP_TIMEOUT`], ends every
//!   seat in it; each seat loop then restarts its seat, and the first restart
//!   starts a new host.
//!
//! [`SeatProcess`]: crate::seat_process::SeatProcess

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use fedi_decentralized_service_manifold_guardian::SeatId;
use fedimint_server::config::driven::{read_frame, write_frame};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Child;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::bundled_fedimintd::SESSION_BOUNDARY_EXIT_CODE;
use crate::fedimintd_features::Features;
use crate::seat_process::{BitcoinBackend, ObservedSeatExit, SeatProcessConfig, SeatProcessError};
use crate::seat_store::{SeatStorage, SeatStore};

/// argv[0] under which the MG binary is the seats host.
pub const ARGV0: &str = "mg-seats-host";

/// How long a seat may take to stop inside the host before the daemon treats
/// the host as wedged and restarts it with every seat in it.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// Largest piece of a seat's control stream carried in one frame.
const CONTROL_CHUNK: usize = 16 * 1024;

/// The host-wide settings, the first frame the daemon sends.
// No `Debug`: carries the bitcoind password.
#[derive(Clone, Serialize, Deserialize)]
pub struct HostLaunch {
    pub bitcoin_network: bitcoin::Network,
    pub bitcoin: HostBitcoin,
    /// Pkarr HTTP relay used alongside Iroh's default n0 DNS discovery.
    pub iroh_dns: String,
    /// The shared seat store, which the host opens once, under
    /// `single_process_shared_db`.
    pub shared_database: Option<PathBuf>,
}

impl HostLaunch {
    /// The host-wide settings of the daemon's seat configuration; with the
    /// shared store if `open_shared`.
    pub fn new(config: &SeatProcessConfig, open_shared: bool) -> Self {
        Self {
            shared_database: open_shared.then(|| crate::seat_store::shared_database_path(config)),
            bitcoin_network: config.bitcoin_network,
            bitcoin: match &config.bitcoin_backend {
                BitcoinBackend::Esplora(url) => HostBitcoin::Esplora {
                    url: url.to_string(),
                },
                BitcoinBackend::Bitcoind {
                    primary,
                    esplora_fallback,
                } => HostBitcoin::Bitcoind {
                    url: primary.url.clone(),
                    username: primary.username.clone(),
                    password: primary.password.clone(),
                    esplora_fallback: esplora_fallback.as_ref().map(ToString::to_string),
                },
            },
            iroh_dns: config.iroh_dns.clone().to_unsafe().to_string(),
        }
    }
}

/// The chain-data backend every seat in the host uses.
// No `Debug`: carries the bitcoind password.
#[derive(Clone, Serialize, Deserialize)]
pub enum HostBitcoin {
    Esplora {
        url: String,
    },
    Bitcoind {
        url: String,
        username: String,
        password: String,
        esplora_fallback: Option<String>,
    },
}

/// One run of a seat in the host: from its [`ToHost::Start`] to its
/// [`FromHost::Exited`]. The daemon numbers runs once per daemon, so a frame
/// about an earlier run of a seat never reaches a later one.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct SeatRun(u64);

/// One seat for the host to run.
// No `Debug`: carries the seat's API password.
#[derive(Clone, Serialize, Deserialize)]
pub struct SeatLaunch {
    pub seat_no: u32,
    /// Names the seat in the host's logs.
    pub seat_id: SeatId,
    /// The seat's fedimintd data directory.
    pub data_dir: PathBuf,
    pub bind_p2p: SocketAddr,
    pub bind_api: SocketAddr,
    pub bind_ui: SocketAddr,
    pub bind_metrics: SocketAddr,
    pub api_auth: String,
    pub database: SeatDatabase,
}

/// Where a seat in the host keeps its database.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SeatDatabase {
    /// The seat's own RocksDB in its data directory, as a separate
    /// `fedimintd` keeps it.
    PerSeat,
    /// The seat's partition of the shared store
    /// ([`HostLaunch::shared_database`]).
    Shared(SeatStorage),
}

#[derive(Serialize, Deserialize)]
pub enum ToHost {
    /// Run a seat. Its control stream follows in [`ToHost::Control`].
    Start {
        run: SeatRun,
        /// The switches the run starts with, as a separate `fedimintd`
        /// reads them from its environment; the host applies those fixed
        /// at start before the seat builds its endpoints.
        features: Features,
        launch: SeatLaunch,
    },
    /// Stop a run; the host answers with [`FromHost::Exited`] once it has
    /// ended, unless it already did.
    Stop { run: SeatRun },
    /// Bytes of a run's driven-DKG control stream, daemon to seat.
    Control {
        run: SeatRun,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
}

#[derive(Serialize, Deserialize)]
pub enum FromHost {
    /// Bytes of a run's driven-DKG control stream, seat to daemon.
    Control {
        run: SeatRun,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// The run ended and every task of its guardian finished, so its
    /// database and ports are free. Sent once per run.
    Exited { run: SeatRun, outcome: SeatOutcome },
}

/// How a seat in the host ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SeatOutcome {
    /// Consensus stopped at a session boundary on request (guardian transfer).
    SessionBoundary,
    /// The daemon asked the seat to stop.
    Stopped,
    /// The seat failed.
    Failed,
}

/// The seats host as the daemon sees it. Starts the host process on first
/// use and again after it ends.
pub struct SeatsHost {
    config: SeatProcessConfig,
    launch: HostLaunch,
    /// The store a seat that has a choice runs from
    /// ([`SeatStorage::store_for_launch`]).
    new_seats: SeatStore,
    /// The switches a new host starts with; a running host's seats follow
    /// changes over their control streams.
    features: tokio::sync::watch::Receiver<Features>,
    running: Mutex<Option<RunningHost>>,
    generations: std::sync::atomic::AtomicU64,
    runs: std::sync::atomic::AtomicU64,
    this: std::sync::Weak<SeatsHost>,
}

struct RunningHost {
    /// Tells this host apart from the ones before and after it.
    generation: u64,
    child: Child,
    to_host: mpsc::UnboundedSender<ToHost>,
    seats: Arc<StdMutex<HashMap<SeatRun, SeatRoute>>>,
    reader: JoinHandle<()>,
    tasks: Vec<JoinHandle<()>>,
}

impl RunningHost {
    /// Whether the host process runs and its control channel still carries
    /// frames both ways. A host that lost its channel cannot run or stop a
    /// seat, and its seats were already reported ended.
    fn is_usable(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
            && !self.to_host.is_closed()
            && !self.reader.is_finished()
    }
}

struct SeatRoute {
    control: mpsc::UnboundedSender<Vec<u8>>,
    exit: oneshot::Sender<SeatOutcome>,
}

impl Drop for RunningHost {
    fn drop(&mut self) {
        self.reader.abort();
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl SeatsHost {
    pub fn new(
        config: SeatProcessConfig,
        launch: HostLaunch,
        new_seats: SeatStore,
        features: tokio::sync::watch::Receiver<Features>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            config,
            launch,
            new_seats,
            features,
            running: Mutex::new(None),
            generations: std::sync::atomic::AtomicU64::new(0),
            runs: std::sync::atomic::AtomicU64::new(0),
            this: this.clone(),
        })
    }

    /// The store this host runs seats from, where a seat has a choice
    /// ([`SeatStorage::store_for_launch`]).
    pub(crate) fn seat_store(&self) -> SeatStore {
        self.new_seats
    }

    /// Run `seat` in the host, starting the host if it is not running.
    /// Returns the daemon's end of the seat's control socket.
    pub(crate) async fn start(
        self: &Arc<Self>,
        seat: SeatLaunch,
    ) -> Result<(HostedSeat, tokio::net::UnixStream), SeatProcessError> {
        let seat_no = seat.seat_no;
        let mut running = self.running.lock().await;
        if let Some(host) = running.as_mut()
            && !host.is_usable()
        {
            // Reaped before a new host starts: no seat may run in two hosts.
            if let Err(error) = host.child.kill().await {
                tracing::warn!(%error, "could not end the previous seats host");
                return Err(spawn_error(error));
            }
            *running = None;
        }
        if running.is_none() {
            *running = Some(self.spawn().await?);
        }
        let host = running.as_mut().expect("host started above");
        let run = SeatRun(self.runs.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        // Read under the lock, so the host receives the switches in the
        // order they changed: the host sets those fixed at start
        // process-wide, and a later start must not undo a newer value.
        let features = self.features.borrow().clone();

        let (daemon_end, bridge_end) =
            std::os::unix::net::UnixStream::pair().map_err(spawn_error)?;
        daemon_end.set_nonblocking(true).map_err(spawn_error)?;
        bridge_end.set_nonblocking(true).map_err(spawn_error)?;
        let daemon_end = tokio::net::UnixStream::from_std(daemon_end).map_err(spawn_error)?;
        let bridge_end = tokio::net::UnixStream::from_std(bridge_end).map_err(spawn_error)?;

        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (exit_tx, exit_rx) = oneshot::channel();
        host.seats.lock().expect("seat routes lock").insert(
            run,
            SeatRoute {
                control: control_tx,
                exit: exit_tx,
            },
        );
        host.tasks.push(tokio::spawn(bridge(
            run,
            bridge_end,
            control_rx,
            host.to_host.clone(),
        )));
        let start = ToHost::Start {
            run,
            features,
            launch: seat,
        };
        if host.to_host.send(start).is_err() {
            host.seats.lock().expect("seat routes lock").remove(&run);
        }
        Ok((
            HostedSeat {
                seat_no,
                run,
                host: self.clone(),
                exit: Some(exit_rx),
            },
            daemon_end,
        ))
    }

    async fn spawn(&self) -> Result<RunningHost, SeatProcessError> {
        let features = self.features.borrow().clone();
        let (child, pumps, control) =
            crate::seat_process::spawn_seats_host(&self.config, &features).await?;
        let (read, mut write) = control.into_split();
        let (to_host, mut outgoing) = mpsc::unbounded_channel::<ToHost>();
        let launch = self.launch.clone();
        let writer = tokio::spawn(async move {
            if let Err(error) = write_frame(&mut write, &launch).await {
                tracing::warn!(%error, "could not send the seats host its settings");
                return;
            }
            while let Some(frame) = outgoing.recv().await {
                if let Err(error) = write_frame(&mut write, &frame).await {
                    tracing::warn!(%error, "seats host control channel failed");
                    return;
                }
            }
        });
        let seats = Arc::new(StdMutex::new(HashMap::<SeatRun, SeatRoute>::new()));
        let generation = self
            .generations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let reader = tokio::spawn(read_host(
            read,
            seats.clone(),
            self.this.clone(),
            generation,
        ));
        let mut tasks = vec![writer];
        tasks.extend(pumps);
        Ok(RunningHost {
            generation,
            child,
            to_host,
            seats,
            reader,
            tasks,
        })
    }

    /// Ask the host to stop a seat and wait for it to report the exit. A host
    /// that does not answer in time is wedged: kill it, ending every seat.
    async fn stop_seat(&self, seat_no: u32, run: SeatRun, exit: oneshot::Receiver<SeatOutcome>) {
        {
            let running = self.running.lock().await;
            let Some(host) = running.as_ref() else {
                return;
            };
            if host.to_host.send(ToHost::Stop { run }).is_err() {
                return;
            }
        }
        if tokio::time::timeout(STOP_TIMEOUT, exit).await.is_err() {
            tracing::warn!(
                safe_to_share = true,
                seat_no,
                "seats host did not stop a seat in time; restarting the host"
            );
            self.kill().await;
        }
    }

    /// End the host process once its seats are stopped, so that a seat
    /// runtime switch can open the shared store it held. A seat started
    /// later starts a new host.
    pub(crate) async fn stop(&self) {
        self.kill().await;
    }

    /// End the host process and every seat in it, and reap it.
    async fn kill(&self) {
        let mut running = self.running.lock().await;
        if let Some(mut host) = running.take() {
            if let Err(error) = host.child.kill().await {
                tracing::warn!(%error, "could not kill the seats host");
            }
            host.seats.lock().expect("seat routes lock").clear();
        }
    }

    /// [`Self::kill`], if `generation` is still the running host.
    async fn kill_generation(&self, generation: u64) {
        let mut running = self.running.lock().await;
        if running
            .as_ref()
            .is_some_and(|host| host.generation == generation)
            && let Some(mut host) = running.take()
            && let Err(error) = host.child.kill().await
        {
            tracing::warn!(%error, "could not kill the seats host");
        }
    }
}

/// Carry one seat's control stream between its daemon-side socket and the
/// host channel.
async fn bridge(
    run: SeatRun,
    socket: tokio::net::UnixStream,
    mut from_host: mpsc::UnboundedReceiver<Vec<u8>>,
    to_host: mpsc::UnboundedSender<ToHost>,
) {
    let (mut read, mut write) = socket.into_split();
    let outbound = async {
        let mut buffer = vec![0_u8; CONTROL_CHUNK];
        loop {
            match read.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => {
                    let frame = ToHost::Control {
                        run,
                        bytes: buffer[..read].to_vec(),
                    };
                    if to_host.send(frame).is_err() {
                        return;
                    }
                }
            }
        }
    };
    let inbound = async {
        while let Some(bytes) = from_host.recv().await {
            if write.write_all(&bytes).await.is_err() {
                return;
            }
        }
    };
    // Either direction ending ends the seat's control stream: the seat loop
    // then sees end of stream, as it would from a child that exited.
    tokio::select! {
        () = outbound => {}
        () = inbound => {}
    }
}

async fn read_host(
    mut read: tokio::net::unix::OwnedReadHalf,
    seats: Arc<StdMutex<HashMap<SeatRun, SeatRoute>>>,
    host: std::sync::Weak<SeatsHost>,
    generation: u64,
) {
    loop {
        let frame = match read_frame::<_, FromHost>(&mut read).await {
            Ok(frame) => frame,
            Err(error) => {
                tracing::info!(%error, "seats host control channel ended");
                break;
            }
        };
        match frame {
            FromHost::Control { run, bytes } => {
                if let Some(route) = seats.lock().expect("seat routes lock").get(&run) {
                    let _ = route.control.send(bytes);
                }
            }
            FromHost::Exited { run, outcome } => {
                if let Some(route) = seats.lock().expect("seat routes lock").remove(&run) {
                    let _ = route.exit.send(outcome);
                }
            }
        }
    }
    // Without its channel the host can no longer be told to stop a seat.
    // End and reap it before reporting its seats ended, so a seat the loop
    // restarts never runs beside its old instance.
    if let Some(host) = host.upgrade() {
        host.kill_generation(generation).await;
    }
    seats.lock().expect("seat routes lock").clear();
}

/// One seat running in the host.
pub(crate) struct HostedSeat {
    seat_no: u32,
    run: SeatRun,
    host: Arc<SeatsHost>,
    /// `None` once the exit was observed.
    exit: Option<oneshot::Receiver<SeatOutcome>>,
}

impl HostedSeat {
    /// The exit, if the seat has ended.
    pub(crate) fn try_exit(&mut self) -> Option<SeatExit> {
        let exit = self.exit.as_mut()?;
        let observed = match exit.try_recv() {
            Ok(outcome) => SeatExit::Ended(outcome),
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => SeatExit::HostEnded,
        };
        self.exit = None;
        Some(observed)
    }

    /// Wait until the seat ends. Cancel-safe.
    pub(crate) async fn wait(&mut self) -> SeatExit {
        let Some(exit) = self.exit.as_mut() else {
            return SeatExit::HostEnded;
        };
        let observed = match exit.await {
            Ok(outcome) => SeatExit::Ended(outcome),
            Err(_) => SeatExit::HostEnded,
        };
        self.exit = None;
        observed
    }

    /// Stop the seat and return once the host released it.
    pub(crate) async fn stop(&mut self) {
        if let Some(exit) = self.exit.take() {
            self.host.stop_seat(self.seat_no, self.run, exit).await;
        }
    }
}

/// How a hosted seat's run ended, as the seat loop sees it.
pub(crate) enum SeatExit {
    Ended(SeatOutcome),
    /// The host process ended, or the seat's route was dropped with it.
    HostEnded,
}

impl SeatExit {
    /// The exit the seat loop judges, in the terms of a child process: a
    /// session-boundary stop carries fedimintd's session-boundary exit code.
    pub(crate) fn observed(self, seat_id: SeatId) -> ObservedSeatExit {
        let status_code = match self {
            Self::Ended(SeatOutcome::SessionBoundary) => Some(SESSION_BOUNDARY_EXIT_CODE),
            Self::Ended(SeatOutcome::Stopped) => Some(0),
            Self::Ended(SeatOutcome::Failed) => Some(1),
            Self::HostEnded => None,
        };
        ObservedSeatExit {
            seat_id,
            status_code,
            signal: None,
        }
    }
}

fn spawn_error(source: std::io::Error) -> SeatProcessError {
    SeatProcessError::Spawn {
        path: PathBuf::from(ARGV0),
        source,
    }
}

#[cfg(test)]
mod tests;
