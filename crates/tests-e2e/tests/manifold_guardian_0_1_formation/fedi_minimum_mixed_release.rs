//! Fedi publishes its minimum fee while some guardians still run the previous
//! release, which cannot record it. A rate that needs the minimum recorded is
//! refused, with nothing changed, until a threshold of guardians has upgraded.
//! Every other rate change keeps working throughout.

use super::guardian_transfer::TransferCli;
use super::*;

const TIMEOUT: Duration = Duration::from_secs(600);
const FEDI_MIN_PPM: u32 = 100;
/// High enough that Fedi's share of the 4:1:1 split is above its minimum.
const ORDINARY_PPM: u32 = 2_000;

/// Four guardians, at the lowest rate there is.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires explicit old/new release binaries and isolated defe resources"]
async fn four_guardians_adopt_the_lowest_rate_once_a_threshold_upgraded_under_defe() {
    run(4, FEDI_MIN_PPM).await;
}

/// With 13 guardians a rate above the ordinary floor needs the minimum too.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires explicit old/new release binaries and isolated defe resources"]
async fn thirteen_guardians_adopt_a_rate_above_the_floor_once_a_threshold_upgraded_under_defe() {
    run(13, 1_600).await;
}

async fn run(guardians: usize, low_ppm: u32) {
    let previous = env::var_os("MG_UPGRADE_FROM_BIN")
        .map(PathBuf::from)
        .expect("MG_UPGRADE_FROM_BIN must name the previous production fleet-manager");
    tokio::time::timeout(TIMEOUT, run_mixed_release(&previous, guardians, low_ppm))
        .await
        .expect("mixed-release minimum fee E2E timed out")
        .expect("mixed-release minimum fee E2E failed");
}

#[allow(clippy::too_many_lines)]
async fn run_mixed_release(previous_bin: &Path, n: usize, low_ppm: u32) -> anyhow::Result<()> {
    let started_at = std::time::Instant::now();
    let progress = |step: &str| eprintln!("{n} guardians [{:?}]: {step}", started_at.elapsed());
    let current_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
    let fa_cli_bin = locate_binary(FA_CLI_BIN_ENV, "fa-cli")?;
    let fedimint_cli_bin = locate_binary(FEDIMINT_CLI_BIN_ENV, "fedimint-cli")?;
    let mut defe = AsyncDefeClient::connect_from_env().await?;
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
        holder_relay_url: None,
        setup_payment_publisher: &publisher,
    };
    let policy = EventBuilder::new(
        Kind::Custom(SETUP_PAYMENT_FEDERATIONS_EVENT_KIND),
        serde_json::json!({
            "version": 1,
            "fman_version": "0.1.0",
            "federations": [],
            "telemetry_registration_url": TELEMETRY_REGISTRATION_URL,
            "min_fedi_fee_ppm": FEDI_MIN_PPM,
        })
        .to_string(),
    )
    .tag(Tag::identifier(SETUP_PAYMENT_FEDERATIONS_D_TAG))
    .sign_with_keys(&setup_payment_keys)?;
    NostrRelayClient::connect(&relay.url, setup_payment_keys, Duration::from_secs(10))
        .await
        .map_err(|err| anyhow::anyhow!("connect setup-payment publisher to relay: {err}"))?
        .publish_signed_event(&policy)
        .await
        .map_err(|err| anyhow::anyhow!("publish the minimum fee: {err}"))?;

    let temp = mg_e2e_temp_dir()?;
    let policy_file = temp.join("setup-payment-policy.json");
    std::fs::write(&policy_file, serde_json::to_vec(&policy)?)?;
    progress(&format!("data dir {}", temp.display()));
    // One upgrade short of the threshold.
    let threshold = n - (n - 1) / 3;
    let last_to_upgrade = threshold - 1;
    let bins = (0..n)
        .map(|index| {
            if index < last_to_upgrade {
                current_bin.as_path()
            } else {
                previous_bin
            }
        })
        .collect::<Vec<_>>();
    let port_base = reserve_mg_port_grid(n)?;
    let overrides = local_iroh_overrides_for_grid(port_base, 1, n);
    let (mut daemons, mut locators) = start_daemons_from(
        &bins,
        &temp,
        bitcoind,
        1,
        port_base,
        Some(&overrides),
        Some(nostr),
        None,
    )
    .await;
    let codes = issue_guardian_codes(&current_bin, &temp, &(0..n).collect::<Vec<_>>()).await?;
    let state_dir = temp.join("fa-codes");
    let invite = form_from_guardian_codes(
        &fa_cli_bin,
        &state_dir,
        &codes,
        &locators,
        &relay.url,
        &overrides,
    )
    .await?;
    let observer = FedimintCli {
        bin: &fedimint_cli_bin,
        data_dir: temp.join("observer"),
        iroh_overrides: &overrides,
        esplora_url: None,
    };
    observer
        .run(&["join-federation", &invite], FEDIMINT_CLI_JOIN_TIMEOUT)
        .await?;
    progress("federation formed");

    // fa-cli's exit and output; the caller judges both.
    let maintain = |locators: &[String], args: &[&str]| {
        let mut command = TransferCli {
            bin: &fa_cli_bin,
            state_dir: &state_dir,
            mg_endpoints: &mg_endpoint_addrs(locators),
            iroh_overrides: &overrides,
            relay_url: &relay.url,
            setup_payment_event_file: &policy_file,
            setup_payment_publisher: &publisher,
        }
        .command(&["maintenance", "--poll-interval-secs", "1"]);
        command
            .args(["--run-timeout-secs", "60", "--request-timeout-secs", "10"])
            .args(args)
            .kill_on_drop(true);
        async move {
            let output = command.output().await?;
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            anyhow::Ok((output.status.success(), stderr))
        }
    };
    let set_rate = |locators: &[String], send_ppm: u32| {
        maintain(
            locators,
            &[
                "configure-guardian-fees",
                "--send-ppm",
                &send_ppm.to_string(),
            ],
        )
    };

    let formed = metadata(&observer).await?;
    let (adopted, stderr) = set_rate(&locators, low_ppm).await?;
    anyhow::ensure!(
        !adopted && stderr.contains("not enough guardians support this setting yet"),
        "{low_ppm} ppm must wait for more upgrades: adopted {adopted}, {stderr}"
    );
    anyhow::ensure!(
        metadata(&observer).await? == formed,
        "a refused rate changed the metadata"
    );
    progress("the rate is refused below the threshold");

    // The refusal left no vote behind that would block this one.
    let (adopted, stderr) = set_rate(&locators, ORDINARY_PPM).await?;
    anyhow::ensure!(adopted, "{stderr}");
    assert_guardian_fee_policy(&current_bin, &temp, n, ORDINARY_PPM).await?;
    let mut expected = formed;
    expected["fedi:guardian_fee_send_ppm"] = ORDINARY_PPM.to_string().into();
    anyhow::ensure!(
        metadata(&observer).await? == expected,
        "only the rate changes"
    );
    progress("old and new guardians adopt an ordinary rate");

    shutdown_daemons(vec![daemons.remove(last_to_upgrade)]).await?;
    let mut upgraded = spawn_manifold_guardian(
        &current_bin,
        &temp.join(format!("mg-{last_to_upgrade}")),
        &bitcoind.rpc_url,
        &bitcoind.rpc_username,
        &bitcoind.rpc_password,
        port_base + u16::try_from(last_to_upgrade)? * MG_PORT_STRIDE,
        Some(&overrides),
        Some(nostr),
        None,
    )?;
    locators[last_to_upgrade] = read_locator(&mut upgraded, last_to_upgrade).await?;
    daemons.push(upgraded);

    let (adopted, stderr) = set_rate(&locators, low_ppm).await?;
    anyhow::ensure!(adopted, "{stderr}");
    assert_guardian_fee_policy(&current_bin, &temp, n, low_ppm).await?;
    expected["fedi:guardian_fee_send_ppm"] = low_ppm.to_string().into();
    let adopted = metadata(&observer).await?;
    let minimum: serde_json::Value = serde_json::from_str(
        adopted["fedi:fedi_min_fee"]
            .as_str()
            .context("the minimum is recorded")?,
    )?;
    anyhow::ensure!(minimum["min_ppm"] == FEDI_MIN_PPM, "{minimum}");
    expected["fedi:fedi_min_fee"] = adopted["fedi:fedi_min_fee"].clone();
    anyhow::ensure!(adopted == expected, "only the rate and the minimum change");
    progress("a threshold of new guardians adopts the rate and records the minimum");

    // Guardians on the previous release carry the minimum they do not know.
    let (adopted, stderr) =
        maintain(&locators, &["set-name", "--value", "mixed-release-e2e"]).await?;
    anyhow::ensure!(adopted, "{stderr}");
    expected["federation_name"] = "mixed-release-e2e".into();
    let (adopted, stderr) = set_rate(&locators, ORDINARY_PPM).await?;
    anyhow::ensure!(adopted, "{stderr}");
    assert_guardian_fee_policy(&current_bin, &temp, n, ORDINARY_PPM).await?;
    expected["fedi:guardian_fee_send_ppm"] = ORDINARY_PPM.to_string().into();
    anyhow::ensure!(
        metadata(&observer).await? == expected,
        "later changes keep the recorded minimum"
    );
    progress("later changes keep the recorded minimum");

    shutdown_daemons(daemons).await?;
    defe.release(relay_lease.handle_id).await?;
    defe.release(bitcoind_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}

async fn metadata(observer: &FedimintCli<'_>) -> anyhow::Result<serde_json::Value> {
    let consensus = observer
        .run_json(&["module", "meta", "get"], FEDIMINT_CLI_META_TIMEOUT)
        .await?;
    Ok(consensus["value"].clone())
}
