//! Seats move into the shared seat store and back with the real guardian
//! databases of a formed federation.

use super::*;

/// Formation, two live switches, one restart.
const SHARED_STORE_TIMEOUT: Duration = Duration::from_secs(600);
/// Long enough for every MG to poll the policy and switch: the local E2E
/// poll interval is 15 seconds.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(90);

/// Seven MGs form with a process per seat. Once the policy names
/// `single_process_shared_db`, each switches without restarting: it moves its
/// formed seat's database into its shared store, runs it in a seats host,
/// and its guardian keeps up with consensus. Restarted, each keeps the seat
/// there. Once the policy names `per_process`, each switches back: it moves
/// the seat to its own RocksDB, runs it as a separate `fedimintd` again, and
/// deletes the shared store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manifold_guardian_0_1_moves_seats_into_the_shared_store_and_back_under_defe() {
    if env::var_os(OPT_IN_ENV).is_none() || !cfg!(target_os = "linux") {
        eprintln!("skipping shared seat store E2E; set {OPT_IN_ENV}=1 to run");
        return;
    }
    tokio::time::timeout(SHARED_STORE_TIMEOUT, run_shared_store_round_trip())
        .await
        .expect("shared seat store E2E timed out")
        .expect("shared seat store E2E failed");
}

async fn run_shared_store_round_trip() -> anyhow::Result<()> {
    let manifold_guardian_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
    let fa_cli_bin = locate_binary(FA_CLI_BIN_ENV, "fa-cli")?;
    let fedimint_cli_bin = locate_binary(FEDIMINT_CLI_BIN_ENV, "fedimint-cli")?;
    let mut defe = AsyncDefeClient::connect_from_env()
        .await
        .context("connect to defe from env")?;
    let bitcoind_lease = defe
        .request_bitcoind(SharingMode::Exclusive)
        .await
        .context("allocate real regtest bitcoind through defe")?;
    let ResourceDescriptor::Bitcoind(bitcoind) = &bitcoind_lease.descriptor else {
        anyhow::bail!("expected bitcoind descriptor from defe");
    };
    // Exclusive: fa-cli selects every MG advertised on this relay.
    let nostr_relay_lease = defe
        .request_nostr_relay(SharingMode::Exclusive)
        .await
        .context("allocate local Nostr relay through defe")?;
    let ResourceDescriptor::NostrRelay(nostr_relay) = &nostr_relay_lease.descriptor else {
        anyhow::bail!("expected Nostr relay descriptor from defe");
    };
    let setup_payment_keys =
        NostrKeys::parse("0000000000000000000000000000000000000000000000000000000000000001")?;
    let setup_payment_publisher = setup_payment_keys.public_key().to_string();
    publish_seat_runtime(&nostr_relay.url, &setup_payment_keys, "per_process").await?;

    let temp = mg_e2e_temp_dir()?;
    eprintln!("shared seat store E2E data dir: {}", temp.display());
    let port_base = reserve_mg_port_grid(GUARDIAN_COUNT)?;
    let iroh_overrides = local_iroh_overrides_for_grid(port_base, 1, GUARDIAN_COUNT);
    let nostr = NostrEnv {
        relay_urls: &nostr_relay.url,
        holder_relay_url: Some(&nostr_relay.url),
        setup_payment_publisher: &setup_payment_publisher,
    };
    let (daemons, locators) = start_daemons(
        &manifold_guardian_bin,
        &temp,
        bitcoind,
        1,
        port_base,
        Some(&iroh_overrides),
        GUARDIAN_COUNT,
        Some(nostr),
        None,
    )
    .await;
    offer_free_seats(&manifold_guardian_bin, &temp, GUARDIAN_COUNT).await?;
    let invite_code = run_fa_cli(
        &fa_cli_bin,
        &nostr_relay.url,
        &mg_endpoint_addrs(&locators),
        FaCliInvocation {
            extra_args: &[],
            resume_args: None,
            wallet_secret: None,
            output: FaCliOutput::Human,
            seat_price_msats: 0,
        },
        Some(&iroh_overrides),
        GUARDIAN_COUNT,
        FA_CLI_TIMEOUT,
    )
    .await?;
    let fedimint_cli = FedimintCli {
        bin: &fedimint_cli_bin,
        data_dir: temp.join("fedimint-cli-client"),
        iroh_overrides: &iroh_overrides,
        esplora_url: None,
    };
    fedimint_cli
        .run(
            &["join-federation", invite_code.trim()],
            FEDIMINT_CLI_JOIN_TIMEOUT,
        )
        .await?;
    wait_for_seat_bindings_consensus(&fedimint_cli, GUARDIAN_COUNT).await?;
    for index in 0..GUARDIAN_COUNT {
        assert_seat_store(&temp.join(format!("mg-{index}")), SeatStoreLayout::PerSeat)?;
    }

    // Into the shared store, live.
    publish_seat_runtime(
        &nostr_relay.url,
        &setup_payment_keys,
        "single_process_shared_db",
    )
    .await?;
    for daemon in &daemons {
        let pid = daemon.id().context("Manifold Guardian is running")?;
        wait_for_direct_child(pid, "mg-seats-host", SWITCH_TIMEOUT).await?;
        wait_for_no_direct_child(pid, "fedimintd", SWITCH_TIMEOUT).await?;
    }
    wait_for_every_guardian_in_session(&fedimint_cli, GUARDIAN_COUNT).await?;
    for index in 0..GUARDIAN_COUNT {
        assert_seat_store(&temp.join(format!("mg-{index}")), SeatStoreLayout::Shared)?;
    }

    // Restarted, each MG starts its seat from the shared store.
    shutdown_daemons(daemons).await?;
    let daemons = restart_daemons(
        &manifold_guardian_bin,
        &temp,
        bitcoind,
        port_base,
        &iroh_overrides,
        nostr,
        GUARDIAN_COUNT,
    )
    .await?;
    for daemon in &daemons {
        let pid = daemon.id().context("Manifold Guardian is running")?;
        wait_for_direct_child(pid, "mg-seats-host", Duration::from_secs(60)).await?;
        anyhow::ensure!(
            find_direct_child_named(pid, "fedimintd").is_err(),
            "MG {pid} runs a separate fedimintd under single_process_shared_db"
        );
    }
    wait_for_every_guardian_in_session(&fedimint_cli, GUARDIAN_COUNT).await?;
    for index in 0..GUARDIAN_COUNT {
        assert_seat_store(&temp.join(format!("mg-{index}")), SeatStoreLayout::Shared)?;
    }

    // And back out of it, live.
    publish_seat_runtime(&nostr_relay.url, &setup_payment_keys, "per_process").await?;
    for daemon in &daemons {
        let pid = daemon.id().context("Manifold Guardian is running")?;
        wait_for_direct_child(pid, "fedimintd", SWITCH_TIMEOUT).await?;
        wait_for_no_direct_child(pid, "mg-seats-host", SWITCH_TIMEOUT).await?;
    }
    wait_for_every_guardian_in_session(&fedimint_cli, GUARDIAN_COUNT).await?;
    for index in 0..GUARDIAN_COUNT {
        assert_seat_store(&temp.join(format!("mg-{index}")), SeatStoreLayout::PerSeat)?;
    }

    shutdown_daemons(daemons).await?;
    defe.release(bitcoind_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}

/// MGs in the fault-injection E2E, the smallest federation an MG takes
/// part in; its guardians tolerate the one that cannot start.
const STUCK_MGS: usize = GUARDIAN_COUNT;
/// Two federations, so the MG with the stuck seat has a healthy sibling.
const STUCK_SEATS_PER_MG: u32 = 2;
/// Two formations, then for each of the two runtimes two live switches
/// and two restarts.
const STUCK_TIMEOUT: Duration = Duration::from_secs(1500);

/// A seat whose move back out of the shared store fails, under both
/// runtimes that move seats back. Seven MGs host two federations, and on
/// the first MG one seat's data directory is read-only:
/// - On a live switch, the move fails after its marker and the seat is
///   put back: it serves from the shared store in a seats host, while its
///   sibling on the same MG and every other MG's seats run from their own
///   databases.
/// - With its marker left mid-move and its directory read-only too, it
///   cannot even be put back: it does not start, and its federation runs
///   on the other six guardians while the sibling's runs on all seven.
///
/// Once the directories are writable again, the next start moves it back
/// and deletes `seats/shared`, the operator's downgrade check.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manifold_guardian_0_1_starts_a_seat_whose_move_back_fails_under_defe() {
    if env::var_os(OPT_IN_ENV).is_none() || !cfg!(target_os = "linux") {
        eprintln!("skipping stuck seat store E2E; set {OPT_IN_ENV}=1 to run");
        return;
    }
    tokio::time::timeout(STUCK_TIMEOUT, run_stuck_seat())
        .await
        .expect("stuck seat store E2E timed out")
        .expect("stuck seat store E2E failed");
}

async fn run_stuck_seat() -> anyhow::Result<()> {
    let manifold_guardian_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
    let fa_cli_bin = locate_binary(FA_CLI_BIN_ENV, "fa-cli")?;
    let fedimint_cli_bin = locate_binary(FEDIMINT_CLI_BIN_ENV, "fedimint-cli")?;
    let mut defe = AsyncDefeClient::connect_from_env()
        .await
        .context("connect to defe from env")?;
    let bitcoind_lease = defe
        .request_bitcoind(SharingMode::Exclusive)
        .await
        .context("allocate real regtest bitcoind through defe")?;
    let ResourceDescriptor::Bitcoind(bitcoind) = &bitcoind_lease.descriptor else {
        anyhow::bail!("expected bitcoind descriptor from defe");
    };
    let nostr_relay_lease = defe
        .request_nostr_relay(SharingMode::Exclusive)
        .await
        .context("allocate local Nostr relay through defe")?;
    let ResourceDescriptor::NostrRelay(nostr_relay) = &nostr_relay_lease.descriptor else {
        anyhow::bail!("expected Nostr relay descriptor from defe");
    };
    let setup_payment_keys =
        NostrKeys::parse("0000000000000000000000000000000000000000000000000000000000000001")?;
    let setup_payment_publisher = setup_payment_keys.public_key().to_string();
    publish_seat_runtime(
        &nostr_relay.url,
        &setup_payment_keys,
        "single_process_shared_db",
    )
    .await?;

    let temp = mg_e2e_temp_dir()?;
    eprintln!("stuck seat store E2E data dir: {}", temp.display());
    let port_base = reserve_mg_port_grid(STUCK_MGS)?;
    let iroh_overrides =
        local_iroh_overrides_for_grid(port_base, u16::try_from(STUCK_SEATS_PER_MG)?, STUCK_MGS);
    let nostr = NostrEnv {
        relay_urls: &nostr_relay.url,
        holder_relay_url: Some(&nostr_relay.url),
        setup_payment_publisher: &setup_payment_publisher,
    };
    let (daemons, locators) = start_daemons(
        &manifold_guardian_bin,
        &temp,
        bitcoind,
        STUCK_SEATS_PER_MG,
        port_base,
        Some(&iroh_overrides),
        STUCK_MGS,
        Some(nostr),
        None,
    )
    .await;
    offer_free_seats(&manifold_guardian_bin, &temp, STUCK_MGS).await?;
    let mut clients = Vec::new();
    for federation in 0..STUCK_SEATS_PER_MG {
        let invite_code = run_fa_cli(
            &fa_cli_bin,
            &nostr_relay.url,
            &mg_endpoint_addrs(&locators),
            FaCliInvocation {
                extra_args: &[],
                resume_args: None,
                wallet_secret: None,
                output: FaCliOutput::Human,
                seat_price_msats: 0,
            },
            Some(&iroh_overrides),
            STUCK_MGS,
            FA_CLI_TIMEOUT,
        )
        .await
        .with_context(|| format!("form federation {federation}"))?;
        let client = FedimintCli {
            bin: &fedimint_cli_bin,
            data_dir: temp.join(format!("fedimint-cli-client-{federation}")),
            iroh_overrides: &iroh_overrides,
            esplora_url: None,
        };
        client
            .run(
                &["join-federation", invite_code.trim()],
                FEDIMINT_CLI_JOIN_TIMEOUT,
            )
            .await?;
        wait_for_seat_bindings_consensus(&client, STUCK_MGS).await?;
        clients.push(client);
    }
    let mgs = StuckMgs {
        manifold_guardian_bin: &manifold_guardian_bin,
        temp: &temp,
        bitcoind,
        port_base,
        iroh_overrides: &iroh_overrides,
        nostr,
    };

    // Every seat into the shared store.
    let mut daemons = mgs.restart(daemons).await?;
    wait_for_federations(&clients, false).await?;
    for index in 0..STUCK_MGS {
        assert_seat_store(&temp.join(format!("mg-{index}")), SeatStoreLayout::Shared)?;
    }
    let first = temp.join("mg-0");
    let [stuck, sibling] = formed_seats(&first)?
        .try_into()
        .map_err(|seats| anyhow::anyhow!("expected two formed seats on mg-0: {seats:?}"))?;

    for runtime in ["per_process", "single_process"] {
        // The move back fails after its marker; the seat is put back.
        set_mode(&stuck.join("data"), 0o555)?;
        publish_seat_runtime(&nostr_relay.url, &setup_payment_keys, runtime).await?;
        wait_for_switch(|| assert_seat_layout(&sibling, SeatStoreLayout::PerSeat)).await?;
        let pid = daemons[0].id().context("mg-0 is running")?;
        wait_for_direct_child(pid, "mg-seats-host", SWITCH_TIMEOUT).await?;
        wait_for_no_direct_child(pid, "fedimintd", SWITCH_TIMEOUT).await?;
        wait_for_federations(&clients, false).await?;
        assert_seat_layout(&stuck, SeatStoreLayout::Shared)?;
        anyhow::ensure!(
            first.join("seats/shared/database").is_dir(),
            "{runtime}: the stuck seat's shared store is gone"
        );
        for (index, daemon) in daemons.iter().enumerate().skip(1) {
            let data_root = temp.join(format!("mg-{index}"));
            wait_for_switch(|| assert_seat_store(&data_root, SeatStoreLayout::PerSeat)).await?;
            let pid = daemon.id().context("MG is running")?;
            if runtime == "per_process" {
                wait_for_direct_child(pid, "fedimintd", SWITCH_TIMEOUT).await?;
                wait_for_no_direct_child(pid, "mg-seats-host", SWITCH_TIMEOUT).await?;
            } else {
                wait_for_direct_child(pid, "mg-seats-host", SWITCH_TIMEOUT).await?;
            }
        }

        // A move that cannot be put back either: as if a start crashed
        // mid-move, and the seat directory then could not be written.
        shutdown_daemons(daemons).await?;
        std::fs::write(stuck.join("store"), "copying-to-per-seat\n")?;
        set_mode(&stuck, 0o555)?;
        // What the operator sees: the MG's log from this start on.
        std::fs::write(first.join(INFO_LOG_FILE_ENABLE), "")?;
        let log = first.with_extension("log");
        let log_start = std::fs::metadata(&log).map_or(0, |metadata| metadata.len());
        daemons = mgs.restart(Vec::new()).await?;
        wait_for_federations(&clients, true).await?;
        anyhow::ensure!(
            std::fs::read_to_string(stuck.join("store"))? == "copying-to-per-seat\n",
            "{runtime}: the stuck seat's marker changed"
        );
        anyhow::ensure!(
            first.join("seats/shared/database").is_dir(),
            "{runtime}: the stuck seat's shared store is gone"
        );
        assert_seat_layout(&sibling, SeatStoreLayout::PerSeat)?;
        let stuck_no = stuck
            .file_name()
            .and_then(|name| name.to_str())
            .context("seat directory name")?;
        wait_for_log(
            &log,
            log_start,
            &format!(
                "seat {stuck_no} store: seat store inconsistent: seat launched before its store was settled"
            ),
        )
        .await?;

        // Writable again: the next start moves the seat back.
        set_mode(&stuck, 0o755)?;
        set_mode(&stuck.join("data"), 0o755)?;
        daemons = mgs.restart(daemons).await?;
        wait_for_federations(&clients, false).await?;
        for index in 0..STUCK_MGS {
            assert_seat_store(&temp.join(format!("mg-{index}")), SeatStoreLayout::PerSeat)?;
        }

        // Back into the shared store for the next runtime, live.
        publish_seat_runtime(
            &nostr_relay.url,
            &setup_payment_keys,
            "single_process_shared_db",
        )
        .await?;
        for index in 0..STUCK_MGS {
            let data_root = temp.join(format!("mg-{index}"));
            wait_for_switch(|| assert_seat_store(&data_root, SeatStoreLayout::Shared)).await?;
        }
        wait_for_federations(&clients, false).await?;
    }

    shutdown_daemons(daemons).await?;
    defe.release(bitcoind_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}

/// The MGs of the fault-injection E2E, to restart.
struct StuckMgs<'a> {
    manifold_guardian_bin: &'a Path,
    temp: &'a Path,
    bitcoind: &'a defe_api::BitcoindInfo,
    port_base: u16,
    iroh_overrides: &'a str,
    nostr: NostrEnv<'a>,
}

impl StuckMgs<'_> {
    /// Stop `daemons`, if any still run, and start every MG again.
    async fn restart(&self, daemons: Vec<Guardian>) -> anyhow::Result<Vec<Guardian>> {
        if !daemons.is_empty() {
            shutdown_daemons(daemons).await?;
        }
        restart_daemons(
            self.manifold_guardian_bin,
            self.temp,
            self.bitcoind,
            self.port_base,
            self.iroh_overrides,
            self.nostr,
            STUCK_MGS,
        )
        .await
    }
}

/// Wait until the guardians of every federation are in the same session,
/// or, with `one_down`, until one federation has exactly one guardian that
/// does not answer and the rest of it, and all of every other federation,
/// are.
async fn wait_for_federations(clients: &[FedimintCli<'_>], one_down: bool) -> anyhow::Result<()> {
    let mut last = String::from("no session counts read");
    tokio::time::timeout(Duration::from_secs(300), async {
        loop {
            let mut down = Vec::with_capacity(clients.len());
            let mut synced = true;
            let mut seen = Vec::with_capacity(clients.len());
            for client in clients {
                let counts = session_counts(client, STUCK_MGS).await;
                let answering: Vec<u64> = counts.iter().copied().flatten().collect();
                let max = answering.iter().copied().max().unwrap_or_default();
                let min = answering.iter().copied().min().unwrap_or_default();
                synced &= min > 0 && min + 1 >= max;
                down.push(counts.iter().filter(|count| count.is_none()).count());
                seen.push(counts);
            }
            down.sort_unstable();
            let expected: Vec<usize> = (0..clients.len())
                .map(|index| usize::from(one_down && index + 1 == clients.len()))
                .collect();
            if synced && down == expected {
                return;
            }
            last = format!("session counts {seen:?}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("federations did not settle (one_down: {one_down}): {last}"))
}

/// Each guardian's session count, or None if it does not answer.
pub(super) async fn session_counts(
    client: &FedimintCli<'_>,
    guardian_count: usize,
) -> Vec<Option<u64>> {
    let mut counts = Vec::with_capacity(guardian_count);
    for peer in 0..guardian_count {
        let peer = peer.to_string();
        counts.push(
            client
                .run_json(
                    &["dev", "api", "--peer-id", &peer, "session_count"],
                    FEDIMINT_CLI_META_TIMEOUT,
                )
                .await
                .ok()
                .map(|value| {
                    value
                        .as_u64()
                        .or_else(|| value.get("value").and_then(serde_json::Value::as_u64))
                        .unwrap_or_default()
                }),
        );
    }
    counts
}

/// Wait until `log`, from byte `start` on, holds `needle`.
async fn wait_for_log(log: &Path, start: u64, needle: &str) -> anyhow::Result<()> {
    let start = usize::try_from(start)?;
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if std::fs::read(log).is_ok_and(|bytes| {
                bytes
                    .get(start..)
                    .is_some_and(|new| String::from_utf8_lossy(new).contains(needle))
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("{} never logged {needle:?}", log.display()))
}

/// Wait until `check` passes, as it does once an MG has switched.
async fn wait_for_switch(check: impl Fn() -> anyhow::Result<()>) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + SWITCH_TIMEOUT;
    loop {
        match check() {
            Ok(()) => return Ok(()),
            Err(err) if tokio::time::Instant::now() >= deadline => {
                return Err(err.context("the MG did not switch"));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {mode:o} {}", path.display()))
}

async fn restart_daemons(
    manifold_guardian_bin: &Path,
    temp: &Path,
    bitcoind: &defe_api::BitcoindInfo,
    port_base: u16,
    iroh_overrides: &str,
    nostr: NostrEnv<'_>,
    count: usize,
) -> anyhow::Result<Vec<Guardian>> {
    let mut daemons = Vec::with_capacity(count);
    for index in 0..count {
        let mut daemon = spawn_manifold_guardian(
            manifold_guardian_bin,
            &temp.join(format!("mg-{index}")),
            &bitcoind.rpc_url,
            &bitcoind.rpc_username,
            &bitcoind.rpc_password,
            port_base + u16::try_from(index)? * MG_PORT_STRIDE,
            Some(iroh_overrides),
            Some(nostr),
            None,
        )?;
        read_locator(&mut daemon, index).await?;
        daemons.push(daemon);
    }
    Ok(daemons)
}

async fn wait_for_direct_child(parent: u32, name: &str, timeout: Duration) -> anyhow::Result<u32> {
    tokio::time::timeout(timeout, async {
        loop {
            if let Ok(child) = find_direct_child_named(parent, name) {
                return child;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("MG {parent} started no {name}"))
}

async fn wait_for_no_direct_child(
    parent: u32,
    name: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    tokio::time::timeout(timeout, async {
        while find_direct_child_named(parent, name).is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("MG {parent} still runs a {name}"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SeatStoreLayout {
    PerSeat,
    Shared,
}

/// Every formed seat of the MG keeps its database where `layout` says, and
/// nowhere else.
fn assert_seat_store(data_root: &Path, layout: SeatStoreLayout) -> anyhow::Result<()> {
    let formed = formed_seats(data_root)?;
    anyhow::ensure!(
        !formed.is_empty(),
        "no formed seat under {}",
        data_root.display()
    );
    for seat in &formed {
        assert_seat_layout(seat, layout)?;
    }
    let shared = data_root.join("seats/shared");
    match layout {
        // The check the downgrade procedure gives operators.
        SeatStoreLayout::PerSeat => {
            anyhow::ensure!(!shared.exists(), "{} still exists", shared.display());
        }
        SeatStoreLayout::Shared => {
            anyhow::ensure!(
                shared.join("database").is_dir(),
                "{} is missing",
                shared.display()
            );
        }
    }
    Ok(())
}

/// The MG's formed seat directories, in seat-number order.
fn formed_seats(data_root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let seats = data_root.join("seats");
    let mut formed = Vec::new();
    for entry in std::fs::read_dir(&seats).with_context(|| format!("read {}", seats.display()))? {
        let path = entry?.path();
        let number = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<u32>().ok());
        if let Some(number) = number
            && path.join("data/consensus.json").exists()
        {
            formed.push((number, path));
        }
    }
    formed.sort();
    Ok(formed.into_iter().map(|(_, path)| path).collect())
}

/// The seat's database is where `layout` says, and its marker agrees.
fn assert_seat_layout(seat: &Path, layout: SeatStoreLayout) -> anyhow::Result<()> {
    let database = std::fs::symlink_metadata(seat.join("data/database"))
        .with_context(|| format!("{} has no data/database", seat.display()))?;
    let marker = std::fs::read_to_string(seat.join("store")).ok();
    match layout {
        SeatStoreLayout::PerSeat => {
            anyhow::ensure!(
                database.is_dir(),
                "{}: per-seat store is not a RocksDB",
                seat.display()
            );
            anyhow::ensure!(
                marker.is_none() || marker.as_deref() == Some("per-seat\n"),
                "{}: marker {marker:?}",
                seat.display()
            );
        }
        SeatStoreLayout::Shared => {
            anyhow::ensure!(
                database.is_file(),
                "{}: per-seat store is not fenced",
                seat.display()
            );
            anyhow::ensure!(
                marker.as_deref() == Some("shared\n"),
                "{}: marker {marker:?}",
                seat.display()
            );
        }
    }
    Ok(())
}
