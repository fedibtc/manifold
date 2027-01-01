//! A guardian of a code-based federation moves to an MG without a badge,
//! from the code that MG's operator issued, driven by `fa-cli` as a consumer
//! would drive it (REQ-bring-your-own-guardians, SPEC-guardian-transfer).

use super::guardian_transfer::{
    ENDPOINT_PORT_OFFSET, SOURCE_OFFLINE_LIMIT_SECS, TransferCli, guardian_config,
    route_moved_guardian, wait_seat,
};
use super::*;

const REPLACEMENT_TEST_TIMEOUT: Duration = Duration::from_secs(600);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fa_replaces_a_guardian_of_a_code_based_federation_from_a_code_under_defe() {
    if env::var_os(OPT_IN_ENV).is_none() {
        eprintln!("skipping code-based replacement E2E; set {OPT_IN_ENV}=1 to run");
        return;
    }
    tokio::time::timeout(REPLACEMENT_TEST_TIMEOUT, run_code_based_replacement())
        .await
        .expect("code-based replacement E2E timed out")
        .expect("code-based replacement E2E failed");
}

#[allow(clippy::too_many_lines)]
async fn run_code_based_replacement() -> anyhow::Result<()> {
    let started_at = std::time::Instant::now();
    let progress = |step: &str| {
        eprintln!(
            "code-based replacement [{:?}]: {step}",
            started_at.elapsed()
        )
    };
    let manifold_guardian_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
    let bin = manifold_guardian_bin.as_path();
    let fa_cli_bin = locate_binary(FA_CLI_BIN_ENV, "fa-cli")?;
    let fedimint_cli_bin = locate_binary(FEDIMINT_CLI_BIN_ENV, "fedimint-cli")?;
    let mut defe = AsyncDefeClient::connect_from_env()
        .await
        .context("connect to defe from env")?;
    let bitcoind_lease = defe.request_bitcoind(SharingMode::Exclusive).await?;
    let ResourceDescriptor::Bitcoind(bitcoind) = &bitcoind_lease.descriptor else {
        anyhow::bail!("expected bitcoind descriptor");
    };
    let relay_lease = defe.request_nostr_relay(SharingMode::Exclusive).await?;
    let ResourceDescriptor::NostrRelay(relay) = &relay_lease.descriptor else {
        anyhow::bail!("expected Nostr relay descriptor");
    };
    let setup_payment_keys =
        NostrKeys::parse("0000000000000000000000000000000000000000000000000000000000000001")?;
    let publisher = setup_payment_keys.public_key().to_string();
    let nostr = NostrEnv {
        relay_urls: &relay.url,
        holder_relay_url: Some(&relay.url),
        setup_payment_publisher: &publisher,
    };
    let temp = mg_e2e_temp_dir()?;
    eprintln!("code-based replacement E2E data dir: {}", temp.display());
    // One more MG than the federation has guardians: the destination.
    let port_base = reserve_mg_port_grid(CODE_GUARDIAN_COUNT + 1)?;
    let overrides = local_iroh_overrides_for_grid(port_base, 1, CODE_GUARDIAN_COUNT + 1);
    let (daemons, mut locators) = start_daemons(
        bin,
        &temp,
        bitcoind,
        1,
        port_base,
        Some(&overrides),
        CODE_GUARDIAN_COUNT,
        nostr,
        None,
    )
    .await;
    let mut daemons = daemons.into_iter().map(Some).collect::<Vec<_>>();

    // The FA forms from one code per operator. Seats follow the codes'
    // order, so seat 0 is MG 0's.
    let mut codes = Vec::with_capacity(CODE_GUARDIAN_COUNT);
    for index in 0..CODE_GUARDIAN_COUNT {
        codes.push(issue_guardian_code(bin, &temp.join(format!("mg-{index}"))).await?);
    }
    let state_dir = temp.join("fa-state");
    let mut init = Command::new(&fa_cli_bin);
    init.arg("--state-dir").arg(&state_dir).arg("init");
    run_expect_success(init, "fa-cli init", Duration::from_secs(10)).await?;
    let fa_fee_account_file = write_fa_fee_account_fixture(&state_dir)?;
    let mut create = Command::new(&fa_cli_bin);
    create
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--json")
        .arg("create-from-codes")
        .arg("--fa-spv2-account-file")
        .arg(fa_fee_account_file)
        .arg("--poll-timeout-secs")
        .arg("120");
    for code in &codes {
        create.arg("--guardian-code").arg(code);
    }
    create
        .env("MG_E2E_LOCAL_IROH", "1")
        .env(MG_ENDPOINT_ADDRS_ENV, mg_endpoint_addrs(&locators))
        .env(
            fedi_decentralized_manifold_environment::DEV_NOSTR_RELAYS_ENV,
            &relay.url,
        )
        .env("FM_IROH_CONNECT_OVERRIDES_PLAIN", &overrides);
    let output = run_expect_success(create, "fa-cli create-from-codes", FA_CLI_TIMEOUT).await?;
    let output: serde_json::Value = serde_json::from_str(output.trim())?;
    let invite = formed_invite(&output)
        .map(ToOwned::to_owned)
        .with_context(|| format!("the FA forms from four guardian codes: {output}"))?;
    progress("federation formed from codes");

    let source_index = 0;
    let source_dir = temp.join(format!("mg-{source_index}"));
    let source_seat_id = output["formed"]["seats"][source_index]["seat_id"]
        .as_str()
        .with_context(|| format!("the formed FA lists seat 0: {output}"))?
        .to_owned();
    let source_base = port_base + u16::try_from(source_index)? * MG_PORT_STRIDE;
    let source_material = guardian_config(&source_dir)?;
    let destination_index = CODE_GUARDIAN_COUNT;
    let destination_dir = temp.join(format!("mg-{destination_index}"));
    let destination_base = port_base + u16::try_from(destination_index)? * MG_PORT_STRIDE;
    let moved_overrides = route_moved_guardian(&overrides, source_base, destination_base);

    // The replacement check reads the absence limit from the setup-payment
    // policy. A short limit lets the stopped source qualify within the test.
    let setup_payment_event_file = temp.join("setup-payment-event.json");
    std::fs::write(
        &setup_payment_event_file,
        serde_json::to_vec(
            &EventBuilder::new(
                Kind::Custom(SETUP_PAYMENT_FEDERATIONS_EVENT_KIND),
                serde_json::json!({
                    "version": 1,
                    "fman_version": "0.1.0",
                    "federations": [],
                    "telemetry_registration_url": TELEMETRY_REGISTRATION_URL,
                    "max_guardian_offline_secs": SOURCE_OFFLINE_LIMIT_SECS,
                })
                .to_string(),
            )
            .tag(Tag::identifier(SETUP_PAYMENT_FEDERATIONS_D_TAG))
            .sign_with_keys(&setup_payment_keys)?,
        )?,
    )?;

    // The source MG is offline when the FA starts the move, and comes back
    // on a pinned endpoint that the destination already routes to.
    let source_endpoint = format!("127.0.0.1:{}", source_base + ENDPOINT_PORT_OFFSET);
    let destination_endpoint = format!("127.0.0.1:{}", destination_base + ENDPOINT_PORT_OFFSET);
    let source_id = serde_json::from_str::<Locator>(&locators[source_index])?
        .endpoint_addr
        .id;
    let others = locators
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != source_index)
        .map(|(_, locator)| locator.clone())
        .collect::<Vec<_>>();
    let destination_routes = format!(
        "{},{source_id}={source_endpoint}",
        mg_endpoint_addrs(&others)
    );
    shutdown_daemons(vec![daemons[source_index].take().context("source runs")?]).await?;

    // A new MG without a badge joins, and its operator issues a code.
    let mut destination = spawn_routed_manifold_guardian(
        bin,
        &destination_dir,
        &bitcoind.rpc_url,
        &bitcoind.rpc_username,
        &bitcoind.rpc_password,
        destination_base,
        Some(&moved_overrides),
        nostr,
        None,
        Some(&destination_routes),
        Some(&destination_endpoint),
    )?;
    retry_manifold_guardian_admin(bin, &destination_dir, &["onboard", "new"]).await?;
    manifold_guardian_admin(
        bin,
        &destination_dir,
        &["onboard", "skip-holder-authorization"],
    )
    .await?;
    manifold_guardian_admin(
        bin,
        &destination_dir,
        &[
            "onboard",
            "offer",
            "--max-seats",
            "1",
            "--price-msats",
            "0",
            "--monthly-data",
            "unlimited",
        ],
    )
    .await?;
    locators.push(read_locator(&mut destination, destination_index).await?);
    let destination_code = issue_guardian_code(bin, &destination_dir).await?;
    let mg_endpoints = mg_endpoint_addrs(&locators);
    let fa = TransferCli {
        bin: &fa_cli_bin,
        state_dir: &state_dir,
        relay_url: &relay.url,
        mg_endpoints: &mg_endpoints,
        iroh_overrides: &moved_overrides,
        setup_payment_event_file: &setup_payment_event_file,
        setup_payment_publisher: &publisher,
    };

    // Until the source was offline for longer than the policy allows, the
    // check does not offer it and the replacement is refused.
    let started = tokio::time::timeout(Duration::from_secs(180), async {
        loop {
            match fa
                .run_with_stopped_mg(
                    &source_id.to_string(),
                    &[
                        "replace-from-code",
                        "--seat-index",
                        "0",
                        "--guardian-code",
                        &destination_code,
                    ],
                )
                .await
            {
                Ok(started) => return started,
                Err(error) => eprintln!("guardian not replaceable yet: {error:#}"),
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .context("the stopped source never qualified for replacement")?;
    progress(&format!("replacement started from a code: {started}"));
    anyhow::ensure!(
        started["phase"] == "awaiting_source" && started["sourceSeatId"] == source_seat_id.as_str(),
        "the replacement moves seat 0: {started}"
    );
    let source_mg = started["sourceFmanPubkey"]
        .as_str()
        .context("the transfer names its source MG")?
        .to_owned();
    let destination_mg = started["destinationFmanPubkey"]
        .as_str()
        .context("the transfer names its destination MG")?
        .to_owned();
    let destination_seat_id = started["destinationSeatId"]
        .as_str()
        .context("a started replacement has its seat")?
        .to_owned();
    let destination_codes =
        manifold_guardian_admin(bin, &destination_dir, &["guardian-codes", "list"]).await?;
    anyhow::ensure!(
        destination_codes["grants"][0]["status"]["state"] == "used",
        "the destination records its code as used by the replacement: {destination_codes}"
    );

    // The source comes back and hands the guardian to the badgeless
    // destination: its seat came from a code, so it checks no badge.
    let mut source = spawn_routed_manifold_guardian(
        bin,
        &source_dir,
        &bitcoind.rpc_url,
        &bitcoind.rpc_username,
        &bitcoind.rpc_password,
        source_base,
        Some(&moved_overrides),
        nostr,
        None,
        None,
        Some(&source_endpoint),
    )?;
    locators[source_index] = read_locator(&mut source, source_index).await?;
    daemons[source_index] = Some(source);
    wait_seat(bin, &destination_dir, &destination_seat_id, "running", true).await?;
    anyhow::ensure!(
        guardian_config(&destination_dir)? == source_material,
        "the destination runs the source's guardian config"
    );
    progress("the badgeless destination runs the guardian");

    let mg_endpoints = mg_endpoint_addrs(&locators);
    let fa = TransferCli {
        mg_endpoints: &mg_endpoints,
        ..fa
    };
    let finished = tokio::time::timeout(Duration::from_secs(300), async {
        loop {
            let ran = match fa.run(&["run"]).await {
                Ok(ran) => ran,
                Err(error) => {
                    eprintln!("guardian transfer run failed: {error:#}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            eprintln!("guardian transfer ran: {ran}");
            if ran["phase"] == "completed" {
                return Ok::<_, anyhow::Error>(ran);
            }
            anyhow::ensure!(!ran.is_null(), "the transfer closed before it completed");
        }
    })
    .await
    .context("the replacement did not complete")??;
    anyhow::ensure!(
        finished["destinationSeatId"] == destination_seat_id.as_str(),
        "the replacement completes on the code's seat: {finished}"
    );
    wait_seat(bin, &source_dir, &source_seat_id, "Removed", false).await?;
    let status = fa_status(&fa_cli_bin, &state_dir).await?;
    anyhow::ensure!(
        status["formed"]["guardian_source"] == "seat_grants"
            && status["formed"]["seats"][source_index]["seat_id"] == destination_seat_id.as_str(),
        "the federation stays code-based with the code's seat in place of the source: {status}"
    );
    progress("replacement completed");

    // The guardians that stay restart with the route to the moved guardian,
    // and consensus names the destination for it.
    let kept = (0..CODE_GUARDIAN_COUNT)
        .filter(|index| *index != source_index)
        .collect::<Vec<_>>();
    shutdown_daemons(
        kept.iter()
            .map(|index| daemons[*index].take().context("guardian MG runs"))
            .collect::<anyhow::Result<Vec<_>>>()?,
    )
    .await?;
    for index in &kept {
        let mut daemon = spawn_manifold_guardian(
            bin,
            &temp.join(format!("mg-{index}")),
            &bitcoind.rpc_url,
            &bitcoind.rpc_username,
            &bitcoind.rpc_password,
            port_base + u16::try_from(*index)? * MG_PORT_STRIDE,
            Some(&moved_overrides),
            nostr,
            None,
        )?;
        locators[*index] = read_locator(&mut daemon, *index).await?;
        daemons[*index] = Some(daemon);
    }
    let fedimint_cli = FedimintCli {
        bin: &fedimint_cli_bin,
        data_dir: temp.join("fedimint-cli-client"),
        iroh_overrides: &moved_overrides,
        esplora_url: None,
    };
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let _ = std::fs::remove_dir_all(&fedimint_cli.data_dir);
            match fedimint_cli
                .run(&["join-federation", &invite], FEDIMINT_CLI_JOIN_TIMEOUT)
                .await
            {
                Ok(_) => return,
                Err(error) => eprintln!("fedimint-cli join failed: {error:#}"),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .context("fedimint-cli did not join after the guardians restarted")?;
    wait_for_seat_bindings_consensus(&fedimint_cli, CODE_GUARDIAN_COUNT).await?;
    let meta = fedimint_cli
        .run_json(&["module", "meta", "get"], FEDIMINT_CLI_META_TIMEOUT)
        .await?;
    let bindings = MgSeatBindings::parse_canonical(
        meta["value"][MG_SEAT_BINDINGS_META_FIELD_KEY]
            .as_str()
            .context("consensus carries the seat bindings")?,
    )
    .map_err(|error| anyhow::anyhow!("seat bindings are canonical: {error:?}"))?;
    let hosts = bindings
        .seat_bindings()
        .iter()
        .map(|binding| {
            binding
                .verify()
                .map(|statement| statement.mg_pubkey.0)
                .map_err(|error| anyhow::anyhow!("seat binding verifies: {error:?}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    anyhow::ensure!(
        hosts.contains(&destination_mg) && !hosts.contains(&source_mg),
        "consensus names the destination for the moved guardian: {hosts:?}"
    );
    progress("consensus names the destination");

    let mut remaining = daemons.into_iter().flatten().collect::<Vec<_>>();
    remaining.push(destination);
    shutdown_daemons(remaining).await?;
    defe.release(relay_lease.handle_id).await?;
    defe.release(bitcoind_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp).context("remove code-based replacement E2E tempdir")?;
    Ok(())
}

/// A new guardian code from the MG at `root`, as its operator shares it.
async fn issue_guardian_code(bin: &Path, root: &Path) -> anyhow::Result<String> {
    let issued = manifold_guardian_admin(bin, root, &["guardian-codes", "create"]).await?;
    issued["status"]["uri"]
        .as_str()
        .map(ToOwned::to_owned)
        .with_context(|| format!("a new guardian code carries its URI: {issued}"))
}
