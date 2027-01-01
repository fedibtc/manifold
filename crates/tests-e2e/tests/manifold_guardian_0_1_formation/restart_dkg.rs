use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fa_client_restarts_interrupted_message_exchange_under_defe() {
    if env::var_os(OPT_IN_ENV).is_none() || !cfg!(target_os = "linux") {
        return;
    }
    tokio::time::timeout(FORMATION_TIMEOUT, run_restart())
        .await
        .expect("explicit DKG restart E2E timed out")
        .expect("explicit DKG restart E2E failed");
}

async fn run_restart() -> anyhow::Result<()> {
    let manifold_guardian_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
    let fa_cli_bin = locate_binary(FA_CLI_BIN_ENV, "fa-cli")?;
    let mut defe = AsyncDefeClient::connect_from_env().await?;
    let bitcoin_lease = defe.request_bitcoind(SharingMode::Exclusive).await?;
    let ResourceDescriptor::Bitcoind(bitcoin) = &bitcoin_lease.descriptor else {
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
    let temp = mg_e2e_temp_dir()?;
    let mg_dir = |index| temp.join(format!("mg-{index}"));
    for index in 0..GUARDIAN_COUNT {
        std::fs::create_dir_all(mg_dir(index))?;
        std::fs::write(mg_dir(index).join(INFO_LOG_FILE_ENABLE), b"")?;
    }
    let port_base = reserve_mg_port_grid(GUARDIAN_COUNT)?;
    let overrides = local_iroh_overrides_for_grid(port_base, 1, GUARDIAN_COUNT);
    let (daemons, locators) = start_daemons(
        &manifold_guardian_bin,
        &temp,
        bitcoin,
        1,
        port_base,
        Some(&overrides),
        GUARDIAN_COUNT,
        NostrEnv {
            relay_urls: &relay.url,
            holder_relay_url: Some(&relay.url),
            setup_payment_publisher: &publisher,
        },
        None,
    )
    .await;
    offer_free_seats(&manifold_guardian_bin, &temp, GUARDIAN_COUNT).await?;

    let state_dir = temp.join("fi-state");
    let mut init = Command::new(&fa_cli_bin);
    init.arg("--state-dir").arg(&state_dir).arg("init");
    run_expect_success(init, "fa-cli init", Duration::from_secs(10)).await?;
    let account_file = write_fa_fee_account_fixture(&state_dir)?;
    let mg_endpoints = mg_endpoint_addrs(&locators);
    wait_for_mg_selection(&fa_cli_bin, &relay.url, &mg_endpoints, GUARDIAN_COUNT, 0).await?;
    let command = |verb: &str| {
        let mut command = Command::new(&fa_cli_bin);
        command
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--json")
            .arg(verb)
            .arg("--fa-spv2-account-file")
            .arg(&account_file)
            .env("MG_E2E_LOCAL_IROH", "1")
            .env(MG_ENDPOINT_ADDRS_ENV, &mg_endpoints)
            .env("FM_IROH_CONNECT_OVERRIDES_PLAIN", &overrides)
            .env(
                fedi_decentralized_manifold_environment::DEV_NOSTR_RELAYS_ENV,
                &relay.url,
            );
        command
    };

    // Only DKG peer 0 pauses. It actively reconnects after replacement, so
    // this test need not wait for other peers' dead-connection timeouts.
    let pause = |index| temp.join(format!("mg-{index}/seats/0/data.pause-dkg"));
    for index in 0..GUARDIAN_COUNT {
        std::fs::create_dir_all(pause(index).parent().unwrap())?;
        std::fs::write(pause(index), b"")?;
    }
    let mut create = command("create");
    create
        .arg("--federation-size")
        .arg(GUARDIAN_COUNT.to_string())
        .args(["--poll-interval-secs", "1", "--poll-timeout-secs", "15"]);
    let mut fi = create
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;

    let victim = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(index) =
                (0..GUARDIAN_COUNT).find(|&index| pause(index).with_extension("received").exists())
            {
                return index;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("guardian did not receive a G1 message")?;
    let parent = daemons[victim].id().context("victim's MG exited")?;
    let child = find_direct_child_named(parent, "fedimintd")?;
    ExactProcess::open_direct_child(parent, child, "fedimintd")?.signal(libc::SIGKILL)?;
    for index in 0..GUARDIAN_COUNT {
        std::fs::remove_file(pause(index))?;
    }
    anyhow::ensure!(
        !temp.join(format!("mg-{victim}/seats/0/data")).exists(),
        "victim must not have completed DKG"
    );
    wait_for_replacement_child(parent, child).await?;
    anyhow::ensure!(
        !fi.wait().await?.success(),
        "interrupted formation unexpectedly completed"
    );

    let mut resume = command("resume");
    resume.args(["--run-timeout-secs", "10"]);
    let failed =
        tokio::time::timeout(Duration::from_secs(20), resume.kill_on_drop(true).output()).await??;
    let error = String::from_utf8_lossy(&failed.stderr);
    anyhow::ensure!(
        !failed.status.success() && error.contains("formation timed out"),
        "ordinary resume must time out on the broken ceremony: {error}"
    );
    anyhow::ensure!(
        journal_message_count(
            &temp.join(format!("mg-{victim}/safe-events/fman")),
            "driven DKG start was observed"
        )? >= 2,
        "resume must start the replacement child"
    );
    // Read from the logs: the MG kills a child as soon as it reports the
    // failure, which can lose the last events of the child's own journal.
    let mut protocol_failed = false;
    for index in 0..GUARDIAN_COUNT {
        protocol_failed |= std::fs::read_to_string(mg_dir(index).with_extension("log"))?
            .contains("G1 distributed key generation failed");
    }
    anyhow::ensure!(
        protocol_failed,
        "require a protocol failure, not just a timeout"
    );

    run_expect_success(
        command("restart-dkg"),
        "fa-cli restart-dkg",
        Duration::from_secs(60),
    )
    .await?;
    let formed =
        run_expect_success(command("resume"), "fa-cli resume", Duration::from_secs(90)).await?;
    let formed: serde_json::Value = serde_json::from_str(formed.trim())?;
    anyhow::ensure!(
        formed_invite(&formed).is_some(),
        "restarted formation must finish with an agreed invite: {formed}"
    );
    for index in 0..GUARDIAN_COUNT {
        let starts = journal_message_count(
            &temp.join(format!("mg-{index}/safe-events/fman")),
            "driven DKG start was observed",
        )?;
        let minimum = if index == victim { 3 } else { 2 };
        anyhow::ensure!(
            starts >= minimum,
            "guardian {index}: {starts} starts, expected {minimum}"
        );
    }
    shutdown_daemons(daemons).await?;
    defe.release(relay_lease.handle_id).await?;
    defe.release(bitcoin_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}
