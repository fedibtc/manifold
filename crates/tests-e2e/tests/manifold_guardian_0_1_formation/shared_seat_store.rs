//! Seats move into the shared seat store and back with the real guardian
//! databases of a formed federation.

use super::*;

/// Formation, two restarts, and a policy poll in between.
const SHARED_STORE_TIMEOUT: Duration = Duration::from_secs(600);
/// Long enough for every MG to poll the policy at least twice at its local
/// E2E interval of 15 seconds.
const POLICY_PROPAGATION: Duration = Duration::from_secs(45);

/// Seven MGs form with a process per seat. Restarted under
/// `single_process_shared_db`, each moves its formed seat's database into its
/// shared store, runs it in a seats host, and its guardian keeps up with
/// consensus. Restarted under `per_process`, each moves the seat back to its
/// own RocksDB, runs it as a separate `fedimintd` again, and deletes the
/// shared store.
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
    // A fresh MG has no retained policy when its fleet opens, so it forms
    // with a process per seat whatever this says.
    publish_seat_runtime(
        &nostr_relay.url,
        &setup_payment_keys,
        "single_process_shared_db",
    )
    .await?;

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

    // Into the shared store.
    shutdown_daemons(daemons).await?;
    let daemons = restart_daemons(
        &manifold_guardian_bin,
        &temp,
        bitcoind,
        port_base,
        &iroh_overrides,
        nostr,
    )
    .await?;
    for daemon in &daemons {
        let pid = daemon.id().context("Manifold Guardian is running")?;
        wait_for_direct_child(pid, "mg-seats-host").await?;
        anyhow::ensure!(
            find_direct_child_named(pid, "fedimintd").is_err(),
            "MG {pid} runs a separate fedimintd under single_process_shared_db"
        );
    }
    wait_for_every_guardian_in_session(&fedimint_cli, GUARDIAN_COUNT).await?;
    for index in 0..GUARDIAN_COUNT {
        assert_seat_store(&temp.join(format!("mg-{index}")), SeatStoreLayout::Shared)?;
    }

    // And back out of it.
    publish_seat_runtime(&nostr_relay.url, &setup_payment_keys, "per_process").await?;
    tokio::time::sleep(POLICY_PROPAGATION).await;
    shutdown_daemons(daemons).await?;
    let daemons = restart_daemons(
        &manifold_guardian_bin,
        &temp,
        bitcoind,
        port_base,
        &iroh_overrides,
        nostr,
    )
    .await?;
    for daemon in &daemons {
        let pid = daemon.id().context("Manifold Guardian is running")?;
        wait_for_direct_child(pid, "fedimintd").await?;
        anyhow::ensure!(
            find_direct_child_named(pid, "mg-seats-host").is_err(),
            "MG {pid} runs a seats host under per_process"
        );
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

/// Publish the feature policy naming `seat_runtime`, replacing the last one.
async fn publish_seat_runtime(
    relay_url: &str,
    keys: &NostrKeys,
    seat_runtime: &str,
) -> anyhow::Result<()> {
    NostrRelayClient::connect(relay_url, keys.clone(), Duration::from_secs(10))
        .await
        .map_err(|err| anyhow::anyhow!("connect setup-payment publisher to relay: {err}"))?
        .publish_event(
            EventBuilder::new(
                Kind::Custom(SETUP_PAYMENT_FEDERATIONS_EVENT_KIND),
                serde_json::json!({
                    "version": 1,
                    "fman_version": "0.1.0",
                    "federations": [],
                    "telemetry_registration_url": TELEMETRY_REGISTRATION_URL,
                    "seat_runtime": seat_runtime,
                })
                .to_string(),
            )
            .tag(Tag::identifier(SETUP_PAYMENT_FEDERATIONS_D_TAG)),
        )
        .await
        .map_err(|err| anyhow::anyhow!("publish setup-payment feature policy: {err}"))?;
    Ok(())
}

async fn restart_daemons(
    manifold_guardian_bin: &Path,
    temp: &Path,
    bitcoind: &defe_api::BitcoindInfo,
    port_base: u16,
    iroh_overrides: &str,
    nostr: NostrEnv<'_>,
) -> anyhow::Result<Vec<Child>> {
    let mut daemons = Vec::with_capacity(GUARDIAN_COUNT);
    for index in 0..GUARDIAN_COUNT {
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

async fn wait_for_direct_child(parent: u32, name: &str) -> anyhow::Result<u32> {
    tokio::time::timeout(Duration::from_secs(60), async {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SeatStoreLayout {
    PerSeat,
    Shared,
}

/// The MG's one formed seat keeps its database where `layout` says, and
/// nowhere else.
fn assert_seat_store(data_root: &Path, layout: SeatStoreLayout) -> anyhow::Result<()> {
    let seats = data_root.join("seats");
    let mut formed = Vec::new();
    for entry in std::fs::read_dir(&seats).with_context(|| format!("read {}", seats.display()))? {
        let path = entry?.path();
        let numbered = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.parse::<u32>().is_ok());
        if numbered && path.join("data/consensus.json").exists() {
            formed.push(path);
        }
    }
    let [seat] = formed.as_slice() else {
        anyhow::bail!(
            "expected one formed seat under {}, found {formed:?}",
            seats.display()
        );
    };
    let database = std::fs::symlink_metadata(seat.join("data/database"))
        .with_context(|| format!("{} has no data/database", seat.display()))?;
    let marker = std::fs::read_to_string(seat.join("store")).ok();
    let shared = seats.join("shared/database");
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
            anyhow::ensure!(!shared.exists(), "{} still exists", shared.display());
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
            anyhow::ensure!(shared.is_dir(), "{} is missing", shared.display());
        }
    }
    Ok(())
}
