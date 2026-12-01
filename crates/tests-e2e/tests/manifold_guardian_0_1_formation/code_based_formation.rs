//! Code-based federations commit Fedi's `fedi-social` module
//! (SPEC-seat-grant *Modules*), so no MG on a release without it may hold one
//! of their seats.

use super::*;

/// SPEC-seat-grant *Modules*: no MG on a release from before SeatGrants can
/// hold a seat of a code-based federation, so none can be asked to form one
/// with a module it lacks. Its operator cannot issue a code, and an MG that
/// issued one cannot be started on the earlier release.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an explicit previous release binary and isolated defe resources"]
async fn previous_release_mgs_cannot_take_a_code_based_seat_under_defe() {
    let previous = env::var_os("MG_UPGRADE_FROM_BIN")
        .map(PathBuf::from)
        .expect("MG_UPGRADE_FROM_BIN must name the previous production fleet-manager");
    tokio::time::timeout(FORMATION_TIMEOUT, run_previous_release_codes(&previous))
        .await
        .expect("previous-release code E2E timed out")
        .expect("previous-release code E2E failed");
}

async fn run_previous_release_codes(previous_bin: &Path) -> anyhow::Result<()> {
    let current_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
    let mut defe = AsyncDefeClient::connect_from_env().await?;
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
        holder_relay_url: &relay.url,
        setup_payment_publisher: &publisher,
    };
    let temp = mg_e2e_temp_dir()?;
    eprintln!("previous-release code E2E data dir: {}", temp.display());
    // The harness runs its test issuer from beside each MG binary.
    let previous_release = temp.join("previous-release");
    std::fs::create_dir_all(&previous_release)?;
    std::fs::copy(previous_bin, previous_release.join("fleet-manager"))?;
    std::fs::copy(
        current_bin.with_file_name("manifold-test-issuer"),
        previous_release.join("manifold-test-issuer"),
    )?;
    let previous_bin = previous_release.join("fleet-manager");
    let previous_bin = previous_bin.as_path();
    let port_base = reserve_mg_port_grid(2)?;
    let overrides = local_iroh_overrides_for_grid(port_base, 1, 2);
    let (mut daemons, _) = start_daemons_from(
        &[previous_bin, current_bin.as_path()],
        &temp,
        bitcoind,
        1,
        port_base,
        Some(&overrides),
        Some(nostr),
        None,
    )
    .await;
    let previous_dir = temp.join("mg-0");
    let current_dir = temp.join("mg-1");

    // The previous release has no guardian codes to issue.
    let refused =
        manifold_guardian_admin(previous_bin, &previous_dir, &["guardian-codes", "create"]).await;
    anyhow::ensure!(
        refused.is_err(),
        "the previous release issued a guardian code: {refused:?}"
    );

    // An MG that issued a code does not start on the previous release, so
    // the code is never redeemed there.
    let issued =
        manifold_guardian_admin(&current_bin, &current_dir, &["guardian-codes", "create"]).await?;
    anyhow::ensure!(issued["status"]["state"] == "unused", "{issued}");
    let current = daemons.pop().context("the current-release MG is running")?;
    shutdown_daemons(vec![current]).await?;
    let mut downgraded = spawn_manifold_guardian(
        previous_bin,
        &current_dir,
        &bitcoind.rpc_url,
        &bitcoind.rpc_username,
        &bitcoind.rpc_password,
        port_base + MG_PORT_STRIDE,
        Some(&overrides),
        Some(nostr),
        None,
    )?;
    let started = read_locator(&mut downgraded, 1).await;
    let exit = tokio::time::timeout(Duration::from_secs(30), downgraded.wait()).await;
    anyhow::ensure!(
        started.is_err()
            && exit
                .as_ref()
                .is_ok_and(|status| status.as_ref().is_ok_and(|status| !status.success())),
        "the previous release started on a database that issued a guardian code: \
         locator {started:?}, exit {exit:?}"
    );
    eprintln!(
        "the previous release refuses to start: {:?}",
        started.unwrap_err()
    );

    shutdown_daemons(daemons).await?;
    defe.release(relay_lease.handle_id).await?;
    defe.release(bitcoind_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}
