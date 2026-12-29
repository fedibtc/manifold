//! Release qualification of a candidate Manifold Guardian against the
//! previous release, on local regtest with local Iroh. Run by
//! `scripts/test-mg-release.py`, which passes both releases' published
//! executables; the staging formation rounds run there.
//!
//! Three federations of `MG_RELEASE_GUARDIANS` (default 10) run one after
//! another:
//!
//! * upgrade: formed on the previous release, then every MG is stopped and
//!   started on the candidate with the same data; then one MG restarts.
//! * partial-upgrade: formed on the previous release, half the MGs upgraded.
//! * mixed: half previous-release and half candidate MGs form it.
//!
//! After each change a quorum of guardians, including every guardian on the
//! candidate, must finish a new session (previous-release guardians that
//! lag are reported, not failed), and each
//! federation must take payments: an on-chain deposit, e-cash sent to and
//! redeemed by a second client, and an on-chain withdrawal by the second client. Lightning is not
//! covered. The FA then changes the guardian fee, and every MG must report
//! the new rate. Each check prints one `release-qa-row` JSON line.

use super::shared_seat_store::session_counts;
use super::*;

const RELEASE_GUARDIANS_ENV: &str = "MG_RELEASE_GUARDIANS";
const RELEASE_QA_TIMEOUT: Duration = Duration::from_secs(2400);
const RELEASE_SESSION_TIMEOUT: Duration = Duration::from_secs(300);
const RELEASE_PAY_TIMEOUT: Duration = Duration::from_secs(300);
const DEPOSIT_BTC: &str = "0.01";
const SEND_MSAT: u64 = 500_000_000;
const WITHDRAW_AMOUNT: &str = "100000sat";
const WITHDRAW_SAT: u64 = 100_000;
/// Differs from the rate a federation is formed with.
const CHANGED_FEE_PPM: u32 = 2_000;

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "release qualification: requires explicit old/new release binaries and isolated defe resources"]
async fn release_upgrade_mixed_restart_and_payments_under_defe() {
    let previous = env::var_os("MG_UPGRADE_FROM_BIN")
        .map(PathBuf::from)
        .expect("MG_UPGRADE_FROM_BIN must name the previous release's fleet-manager");
    let guardians: usize = env::var(RELEASE_GUARDIANS_ENV).ok().map_or(10, |value| {
        value.parse().expect("MG_RELEASE_GUARDIANS is a number")
    });
    assert!(guardians >= 4, "a federation needs at least four guardians");
    let scenarios: [(&str, &[&str], Plan); 3] = [
        ("upgrade", &["upgrade", "restart"], Plan::Upgrade(guardians)),
        (
            "partial-upgrade",
            &["partial-upgrade"],
            Plan::Upgrade(guardians / 2),
        ),
        ("mixed", &["mixed"], Plan::Mixed),
    ];
    // One federation at a time: each one's Iroh endpoints open many UDP
    // sockets, and several 10-guardian federations at once can exhaust the
    // file descriptors of a sandbox's network proxy.
    let mut failed = false;
    for (name, rows, plan) in scenarios {
        let previous = previous.clone();
        let task = tokio::spawn(async move {
            tokio::time::timeout(
                RELEASE_QA_TIMEOUT,
                run_scenario(name, &previous, guardians, plan),
            )
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("timed out")))
        });
        let reported = match task.await {
            Ok(Ok(reported)) => reported,
            Ok(Err(err)) => {
                eprintln!("{name} failed: {err:#}");
                vec![(
                    name.to_owned(),
                    serde_json::json!({ "error": format!("{err:#}") }),
                )]
            }
            Err(err) => vec![(
                name.to_owned(),
                serde_json::json!({ "error": format!("panicked: {err}") }),
            )],
        };
        for row in rows {
            let detail = reported
                .iter()
                .find(|(reported, _)| reported == row)
                .map(|(_, detail)| detail.clone())
                .or_else(|| {
                    reported
                        .iter()
                        .find(|(_, detail)| detail.get("error").is_some())
                        .map(|(_, d)| d.clone())
                })
                .unwrap_or_else(|| serde_json::json!({ "error": "not run" }));
            failed |= detail.get("error").is_some();
            println!(
                "release-qa-row {}",
                serde_json::json!({ "scenario": row, "guardians": guardians, "detail": detail })
            );
        }
    }
    assert!(!failed, "release qualification failed");
}

#[derive(Clone, Copy)]
enum Plan {
    /// Form on the previous release, then move this many MGs to the
    /// candidate. Moving all of them also restarts one MG afterwards.
    Upgrade(usize),
    /// Form with half the MGs on each release.
    Mixed,
}

type Rows = Vec<(String, serde_json::Value)>;

#[allow(clippy::too_many_lines)]
async fn run_scenario(
    name: &str,
    previous_bin: &Path,
    n: usize,
    plan: Plan,
) -> anyhow::Result<Rows> {
    let started_at = std::time::Instant::now();
    let progress = |step: &str| eprintln!("{name} [{:?}]: {step}", started_at.elapsed());
    let candidate_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
    let fa_cli_bin = locate_binary(FA_CLI_BIN_ENV, "fa-cli")?;
    let fedimint_cli_bin = locate_binary(FEDIMINT_CLI_BIN_ENV, "fedimint-cli")?;
    let bitcoin_cli_bin = locate_binary(BITCOIN_CLI_BIN_ENV, "bitcoin-cli")?;
    let mut defe = AsyncDefeClient::connect_from_env()
        .await
        .context("connect to defe")?;
    let bitcoind_lease = defe.request_bitcoind(SharingMode::Exclusive).await?;
    let ResourceDescriptor::Bitcoind(bitcoind) = &bitcoind_lease.descriptor else {
        anyhow::bail!("expected bitcoind descriptor");
    };
    let relay_lease = defe.request_nostr_relay(SharingMode::Exclusive).await?;
    let ResourceDescriptor::NostrRelay(relay) = &relay_lease.descriptor else {
        anyhow::bail!("expected Nostr relay descriptor");
    };
    let publisher =
        NostrKeys::parse("0000000000000000000000000000000000000000000000000000000000000001")?
            .public_key()
            .to_string();
    let nostr = NostrEnv {
        relay_urls: &relay.url,
        holder_relay_url: Some(&relay.url),
        setup_payment_publisher: &publisher,
    };
    let temp = mg_e2e_temp_dir()?;
    progress(&format!("data dir {}", temp.display()));
    // The harness runs its test issuer from beside each MG binary.
    let previous_release = temp.join("previous-release");
    std::fs::create_dir_all(&previous_release)?;
    std::fs::copy(previous_bin, previous_release.join("fleet-manager"))?;
    std::fs::copy(
        candidate_bin.with_file_name("manifold-test-issuer"),
        previous_release.join("manifold-test-issuer"),
    )?;
    let previous_bin = previous_release.join("fleet-manager");
    let first_bins: Vec<&Path> = (0..n)
        .map(|index| match plan {
            Plan::Mixed if index >= n / 2 => candidate_bin.as_path(),
            _ => previous_bin.as_path(),
        })
        .collect();

    let port_base = reserve_mg_port_grid(n)?;
    let overrides = local_iroh_overrides_for_grid(port_base, 1, n);
    let (daemons, mut locators) = start_daemons_from(
        &first_bins,
        &temp,
        bitcoind,
        1,
        port_base,
        Some(&overrides),
        Some(nostr),
        None,
    )
    .await;
    let mut daemons: Vec<Option<Guardian>> = daemons.into_iter().map(Some).collect();
    offer_free_seats(&candidate_bin, &temp, n).await?;
    let formed_at = std::time::Instant::now();
    let invite = form_federation_of_size(
        &fa_cli_bin,
        &temp.join("fa-state"),
        &relay.url,
        &mg_endpoint_addrs(&locators),
        &overrides,
        n,
    )
    .await?;
    let form_s = formed_at.elapsed().as_secs();
    progress("federation formed");
    let observer = FedimintCli {
        bin: &fedimint_cli_bin,
        data_dir: temp.join("observer"),
        iroh_overrides: &overrides,
        esplora_url: None,
    };
    join_with_retry(&observer, &invite).await?;
    let mg_of_peer = mg_of_each_peer(&observer, &overrides, port_base, n).await?;
    // Peers on the candidate must each keep finishing sessions; previous
    // release peers only count towards the quorum.
    let candidate_mgs = std::sync::Mutex::new(match plan {
        Plan::Mixed => (n / 2..n).collect::<BTreeSet<usize>>(),
        Plan::Upgrade(_) => BTreeSet::new(),
    });
    let candidate_peers = || {
        let mgs = candidate_mgs.lock().expect("lock");
        (0..n)
            .filter(|peer| mgs.contains(&mg_of_peer[*peer]))
            .collect::<Vec<_>>()
    };
    let (session_s, behind) = sessions_advance(&observer, n, &candidate_peers()).await?;
    progress(&format!(
        "a quorum finished a session; peers behind: {behind:?}"
    ));

    let respawn = |index: usize, bin: PathBuf| {
        let temp = temp.clone();
        let overrides = overrides.clone();
        async move {
            let mut daemon = spawn_manifold_guardian(
                &bin,
                &temp.join(format!("mg-{index}")),
                &bitcoind.rpc_url,
                &bitcoind.rpc_username,
                &bitcoind.rpc_password,
                port_base + u16::try_from(index)? * MG_PORT_STRIDE,
                Some(&overrides),
                Some(nostr),
                None,
            )?;
            // A restarted MG listens on new addresses.
            let locator = read_locator(&mut daemon, index).await?;
            anyhow::Ok((daemon, locator))
        }
    };

    let mut rows = Rows::new();
    let mut detail = serde_json::json!({ "form_s": form_s, "session_s": session_s });
    let note_behind = |detail: &mut serde_json::Value, behind: Vec<usize>| {
        if !behind.is_empty() {
            let previous: Vec<usize> = behind.into_iter().map(|peer| mg_of_peer[peer]).collect();
            detail["previous_release_mgs_behind"] = serde_json::json!(previous);
        }
    };
    note_behind(&mut detail, behind);
    if let Plan::Upgrade(count) = plan {
        // Stop every MG that moves before starting any on the candidate, as
        // an operator fleet update would.
        shutdown_daemons(
            daemons[..count]
                .iter_mut()
                .map(|d| d.take().expect("running"))
                .collect(),
        )
        .await?;
        for (index, daemon) in daemons.iter_mut().enumerate().take(count) {
            let (respawned, locator) = respawn(index, candidate_bin.clone()).await?;
            *daemon = Some(respawned);
            locators[index] = locator;
        }
        candidate_mgs.lock().expect("lock").extend(0..count);
        progress(&format!("{count} of {n} MGs upgraded"));
        detail["upgraded"] = format!("{count}/{n}").into();
        let (after_upgrade_s, behind) = sessions_advance(&observer, n, &candidate_peers()).await?;
        detail["after_upgrade_s"] = after_upgrade_s.into();
        note_behind(&mut detail, behind);
        progress("every upgraded guardian finished a session after the upgrade");
    }
    let bitcoin_cli = BitcoinCli::new(&bitcoin_cli_bin, bitcoind)?;
    let pay = pay_check(&bitcoin_cli, &fedimint_cli_bin, &overrides, &temp, &invite).await?;
    progress(&format!("payments: {pay}"));
    for (key, value) in pay.as_object().expect("object") {
        detail[key] = value.clone();
    }
    configure_guardian_fees(
        &fa_cli_bin,
        &temp.join("fa-state"),
        &mg_endpoint_addrs(&locators),
        &overrides,
        CHANGED_FEE_PPM,
    )
    .await?;
    assert_guardian_fee_policy(&candidate_bin, &temp, n, CHANGED_FEE_PPM).await?;
    progress("every MG reports the changed guardian fee");
    detail["changed_fee_ppm"] = CHANGED_FEE_PPM.into();
    rows.push((name.to_owned(), detail));

    if matches!(plan, Plan::Upgrade(count) if count == n) {
        let index = n - 1;
        shutdown_daemons(vec![daemons[index].take().expect("running")]).await?;
        let (respawned, _) = respawn(index, candidate_bin.clone()).await?;
        daemons[index] = Some(respawned);
        let (after_restart_s, _) = sessions_advance(&observer, n, &candidate_peers()).await?;
        progress("every guardian finished a session after one MG restarted");
        rows.push((
            "restart".to_owned(),
            serde_json::json!({ "after_restart_s": after_restart_s }),
        ));
    }

    shutdown_daemons(daemons.into_iter().flatten().collect()).await?;
    defe.release(relay_lease.handle_id).await?;
    defe.release(bitcoind_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp).context("remove release-qualification tempdir")?;
    Ok(rows)
}

async fn join_with_retry(client: &FedimintCli<'_>, invite: &str) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match client
                .run(&["join-federation", invite], Duration::from_secs(30))
                .await
            {
                Ok(_) => return,
                Err(error) => eprintln!("fedimint-cli join failed: {error:#}"),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .context("client did not join the federation")
}

/// The MG index of each peer id, read from the federation's API endpoints
/// and the local Iroh routes, which follow the MGs' port grid.
async fn mg_of_each_peer(
    observer: &FedimintCli<'_>,
    overrides: &str,
    port_base: u16,
    n: usize,
) -> anyhow::Result<Vec<usize>> {
    let config = observer
        .run_json(&["dev", "config"], Duration::from_secs(60))
        .await?;
    (0..n)
        .map(|peer| {
            let url = config["global"]["api_endpoints"][peer.to_string()]["url"]
                .as_str()
                .with_context(|| format!("peer {peer} has an API endpoint"))?;
            let node = url.trim_start_matches("iroh://").trim_end_matches('/');
            let port: u16 = overrides
                .split(',')
                .find_map(|entry| entry.strip_prefix(&format!("{node}=127.0.0.1:")))
                .with_context(|| format!("peer {peer} endpoint {node} has a local route"))?
                .parse()?;
            Ok(usize::from((port - port_base) / MG_PORT_STRIDE))
        })
        .collect()
}

/// Wait until a quorum of guardians, including every peer in `required`,
/// reports a session count above the highest a responding quorum reports
/// first. Returns the seconds it took and the peers that had not advanced.
/// The whole wait, baseline included, is bounded by
/// `RELEASE_SESSION_TIMEOUT`.
async fn sessions_advance(
    observer: &FedimintCli<'_>,
    n: usize,
    required: &[usize],
) -> anyhow::Result<(u64, Vec<usize>)> {
    let started = std::time::Instant::now();
    let quorum = n - (n - 1) / 3;
    let mut last = Vec::new();
    let waited = tokio::time::timeout(RELEASE_SESSION_TIMEOUT, async {
        // A baseline only counts once a quorum answers, so guardians that
        // are still starting cannot make old state look like progress.
        let base = loop {
            let counts = session_counts(observer, n).await;
            if counts.iter().flatten().count() >= quorum {
                break counts.into_iter().flatten().max().unwrap_or_default();
            }
            last = counts;
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        loop {
            let counts = session_counts(observer, n).await;
            let behind: Vec<usize> = (0..n)
                .filter(|peer| !counts[*peer].is_some_and(|count| count > base))
                .collect();
            if n - behind.len() >= quorum && required.iter().all(|peer| !behind.contains(peer)) {
                return behind;
            }
            last = counts;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await;
    match waited {
        Ok(behind) => Ok((started.elapsed().as_secs(), behind)),
        Err(_) => anyhow::bail!(
            "sessions did not advance on a quorum including peers {required:?} \
             within {RELEASE_SESSION_TIMEOUT:?}: {last:?}"
        ),
    }
}

/// Deposit on-chain into one client, send e-cash to a second client that
/// redeems it, and withdraw part of that on-chain.
async fn pay_check(
    bitcoin_cli: &BitcoinCli<'_>,
    fedimint_cli_bin: &Path,
    overrides: &str,
    temp: &Path,
    invite: &str,
) -> anyhow::Result<serde_json::Value> {
    let client = |name: &str| FedimintCli {
        bin: fedimint_cli_bin,
        data_dir: temp.join(name),
        iroh_overrides: overrides,
        esplora_url: None,
    };
    let (payer, payee) = (client("payer"), client("payee"));
    join_with_retry(&payer, invite).await?;
    join_with_retry(&payee, invite).await?;
    let miner_address = bitcoin_cli.funded_miner_address().await?;
    let started = std::time::Instant::now();
    // WalletV2 ignores blocks predating the federation; wait for its first
    // consensus height before creating an output it must discover.
    tokio::time::timeout(RELEASE_PAY_TIMEOUT, async {
        loop {
            let count = payer
                .run_json(
                    &["module", "walletv2", "info", "block-count"],
                    FEDIMINT_CLI_WALLETV2_TIMEOUT,
                )
                .await;
            if count.is_ok_and(|count| count.as_u64().is_some_and(|count| count >= 1)) {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .context("walletv2 reaches a consensus block height")?;
    let position = payer
        .run_json(&["dev", "next-event-log-id"], FEDIMINT_CLI_WALLETV2_TIMEOUT)
        .await?
        .as_u64()
        .context("next-event-log-id returns a number")?
        .to_string();
    let address = payer
        .run_json(
            &["module", "walletv2", "receive"],
            FEDIMINT_CLI_WALLETV2_TIMEOUT,
        )
        .await?
        .as_str()
        .context("walletv2 receive returns an address")?
        .to_owned();
    bitcoin_cli
        .run(
            Some(MINER_WALLET),
            &["sendtoaddress", &address, DEPOSIT_BTC],
        )
        .await?;
    bitcoin_cli
        .run(
            None,
            &["generatetoaddress", WALLETV2_PEGIN_BLOCKS, &miner_address],
        )
        .await?;
    payer
        .run(
            &["module", "walletv2", "await-receive", &position],
            RELEASE_PAY_TIMEOUT,
        )
        .await?;
    let deposited = payer.run_json(&["info"], Duration::from_secs(30)).await?["total_amount_msat"]
        .as_u64()
        .context("info reports total_amount_msat")?;
    anyhow::ensure!(
        deposited >= SEND_MSAT,
        "the deposit credited only {deposited} msat"
    );
    let deposit_s = started.elapsed().as_secs();

    let started = std::time::Instant::now();
    let ecash = payer
        .run_json(
            &["module", "mintv2", "send", &SEND_MSAT.to_string()],
            Duration::from_secs(60),
        )
        .await?;
    let ecash = ecash.as_str().context("mintv2 send returns e-cash")?;
    let received = payee
        .run_json(
            &["module", "mintv2", "receive", ecash],
            Duration::from_secs(120),
        )
        .await?;
    anyhow::ensure!(
        received == "Success",
        "the payee must redeem the e-cash: {received}"
    );
    // The reissued notes are issued after the receive succeeds.
    tokio::time::timeout(RELEASE_PAY_TIMEOUT, async {
        loop {
            let _ = payee
                .run(&["dev", "wait-complete"], Duration::from_secs(60))
                .await;
            let info = payee.run_json(&["info"], Duration::from_secs(30)).await?;
            if info["total_amount_msat"]
                .as_u64()
                .is_some_and(|msat| msat >= SEND_MSAT * 9 / 10)
            {
                return anyhow::Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .context("the payee's reissued notes never arrived")??;
    let ecash_s = started.elapsed().as_secs();

    let started = std::time::Instant::now();
    let destination = bitcoin_cli
        .run(Some(MINER_WALLET), &["getnewaddress"])
        .await?
        .trim()
        .to_owned();
    // Keep mining while the federation builds and broadcasts the withdrawal.
    let send_fee = payee
        .run_json(
            &["module", "walletv2", "send-fee"],
            FEDIMINT_CLI_WALLETV2_TIMEOUT,
        )
        .await?;
    eprintln!("withdrawing {WITHDRAW_AMOUNT}, federation send fee {send_fee}");
    let send_args = [
        "module",
        "walletv2",
        "send",
        destination.as_str(),
        WITHDRAW_AMOUNT,
    ];
    let send = payee.run_json(&send_args, RELEASE_PAY_TIMEOUT);
    tokio::pin!(send);
    let sent = loop {
        tokio::select! {
            sent = &mut send => break sent.with_context(|| format!("withdraw {WITHDRAW_AMOUNT} with send fee {send_fee}"))?,
            () = tokio::time::sleep(Duration::from_secs(5)) => {
                bitcoin_cli.run(None, &["generatetoaddress", "1", &miner_address]).await?;
            }
        }
    };
    let withdrawn_sat = tokio::time::timeout(RELEASE_PAY_TIMEOUT, async {
        loop {
            let received = bitcoin_cli
                .run(
                    Some(MINER_WALLET),
                    &["getreceivedbyaddress", &destination, "0"],
                )
                .await?;
            let received = fedimint_core::bitcoin::Amount::from_str_in(
                received.trim(),
                fedimint_core::bitcoin::Denomination::Bitcoin,
            )?;
            if received.to_sat() > 0 {
                // The federation's fee comes on top, so the full amount lands.
                anyhow::ensure!(
                    received.to_sat() == WITHDRAW_SAT,
                    "the withdrawal paid {} sat, not {WITHDRAW_SAT}",
                    received.to_sat()
                );
                return anyhow::Ok(received.to_sat());
            }
            bitcoin_cli
                .run(None, &["generatetoaddress", "1", &miner_address])
                .await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await
    .with_context(|| format!("the withdrawal never reached bitcoind: {sent}"))??;
    Ok(serde_json::json!({
        "deposit_s": deposit_s,
        "ecash_s": ecash_s,
        "withdraw_s": started.elapsed().as_secs(),
        "withdrawn_sat": withdrawn_sat,
        "send_fee": send_fee,
    }))
}
