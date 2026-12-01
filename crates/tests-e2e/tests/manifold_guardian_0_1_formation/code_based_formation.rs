//! A code-based federation: every seat comes from a SeatGrant its MG's
//! operator issued, and the federation commits Fedi's `fedi-social` module
//! beside the Manifold set (SPEC-seat-grant *Modules*). fa-client cannot form
//! from grants yet, so the test drives the FA's protocol calls itself.

use fedi_decentralized_manifold_environment::ManifoldEnvironment;
use fedi_decentralized_service_manifold_guardian::{
    CreateSeatOutcome, CreateSeatRequest, FEDIMINTD_VERSION_0_1, FederationName, FederationSize,
    GetDkgCodeRequest, GetQuoteRequest, GetStatusRequest, Plan, SeatGrantCode, ServiceStatus,
    StartDkgRequest,
};

use super::*;

/// The smallest code-based federation.
const CODE_BASED_GUARDIANS: usize = 4;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "forms a whole federation; run locally with the MG_E2E environment"]
async fn code_based_federation_commits_fedi_social_under_defe() {
    tokio::time::timeout(FORMATION_TIMEOUT, run_code_based_formation())
        .await
        .expect("code-based formation E2E timed out")
        .expect("code-based formation E2E failed");
}

async fn run_code_based_formation() -> anyhow::Result<()> {
    let manifold_guardian_bin = locate_binary(MANIFOLD_GUARDIAN_BIN_ENV, "fleet-manager")?;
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
    let temp = mg_e2e_temp_dir()?;
    eprintln!("code-based formation E2E data dir: {}", temp.display());
    let port_base = reserve_mg_port_grid(CODE_BASED_GUARDIANS)?;
    let overrides = local_iroh_overrides_for_grid(port_base, 1, CODE_BASED_GUARDIANS);
    let (daemons, locators) = start_daemons(
        &manifold_guardian_bin,
        &temp,
        bitcoind,
        1,
        port_base,
        Some(&overrides),
        CODE_BASED_GUARDIANS,
        Some(NostrEnv {
            relay_urls: &relay.url,
            holder_relay_url: &relay.url,
            setup_payment_publisher: &publisher,
        }),
        None,
    )
    .await;

    let fa_key = secp256k1::Keypair::new(secp256k1::SECP256K1, &mut secp256k1::rand::thread_rng());
    let fa_id = FaId(fa_key.x_only_public_key().0);
    let ts = || -> anyhow::Result<Timestamp> {
        Ok(Timestamp(
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        ))
    };
    let endpoint = Endpoint::bind(presets::N0DisableRelay)
        .await
        .context("bind FA endpoint")?;
    let mut seats = Vec::with_capacity(CODE_BASED_GUARDIANS);
    for (index, locator) in locators.iter().enumerate() {
        // The operator issues a code and shares it with the FA.
        let issued = manifold_guardian_admin(
            &manifold_guardian_bin,
            &temp.join(format!("mg-{index}")),
            &[
                "guardian-codes",
                "create",
                "--label",
                &format!("guardian {index}"),
            ],
        )
        .await?;
        let uri = issued["status"]["uri"]
            .as_str()
            .context("a new guardian code carries its URI")?;
        let code = SeatGrantCode::parse(uri, ManifoldEnvironment::Development)
            .map_err(|err| anyhow::anyhow!("parse guardian code {index}: {err:?}"))?;
        // Dial the address the MG printed; the code names its endpoint id.
        let locator: Locator = serde_json::from_str(locator)?;
        anyhow::ensure!(locator.endpoint_addr.id == code.locator().endpoint_addr.id);
        let client = ManifoldGuardianServiceClient::new(
            endpoint
                .connect(locator.endpoint_addr, MANIFOLD_GUARDIAN_ALPN)
                .await
                .with_context(|| format!("connect to MG {index}"))?,
        );
        let quote = client
            .transport()
            .get_quote(GetQuoteRequest {
                fa_id,
                fedimintd_version: FEDIMINTD_VERSION_0_1.parse()?,
                federation_size: FederationSize(u16::try_from(CODE_BASED_GUARDIANS)?),
                plan: Plan::InfiniteBestEffort { price_msats: 0 },
                payment_federation_id: None,
                refund_issuance: None,
                seat_grant: Some(code.signed_grant().clone()),
            })
            .await?
            .map_err(|err| anyhow::anyhow!("MG {index} quotes its code: {err:?}"))?;
        let created = client
            .transport()
            .create_seat(SignedRequest::create(
                &CreateSeatRequest {
                    ts: ts()?,
                    fa_id,
                    quote,
                    payment_signatures: Vec::new(),
                },
                &fa_key,
            )?)
            .await?
            .map_err(|err| anyhow::anyhow!("MG {index} creates the seat: {err:?}"))?
            .verify(&code.locator().service_pubkey)?
            .into_inner();
        let CreateSeatOutcome::Accepted { seat_id, .. } = created.outcome else {
            anyhow::bail!("MG {index} refused its own code: {:?}", created.outcome);
        };
        seats.push((client, seat_id));
    }

    // Guardian 0 leads: its code names the federation and its modules.
    let mut guardian_codes = Vec::with_capacity(CODE_BASED_GUARDIANS);
    for (index, (client, seat_id)) in seats.iter().enumerate() {
        let request = GetDkgCodeRequest {
            ts: ts()?,
            fa_id,
            seat_id: seat_id.clone(),
            federation_name: (index == 0).then(|| FederationName("Code based".to_owned())),
        };
        guardian_codes.push(
            client
                .transport()
                .get_dkg_code(SignedRequest::create(&request, &fa_key)?)
                .await?
                .map_err(|err| anyhow::anyhow!("MG {index} hands out its DKG code: {err:?}"))?
                .guardian_code,
        );
    }
    for (index, (client, seat_id)) in seats.iter().enumerate() {
        let request = StartDkgRequest {
            ts: ts()?,
            fa_id,
            seat_id: seat_id.clone(),
            guardian_codes: guardian_codes.clone(),
            completion_callback: None,
        };
        client
            .transport()
            .start_dkg(SignedRequest::create(&request, &fa_key)?)
            .await?
            .map_err(|err| anyhow::anyhow!("MG {index} starts DKG: {err:?}"))?;
    }
    for (index, (client, seat_id)) in seats.iter().enumerate() {
        loop {
            let request = GetStatusRequest {
                ts: ts()?,
                fa_id,
                seat_id: seat_id.clone(),
            };
            let status = client
                .transport()
                .get_status(SignedRequest::create(&request, &fa_key)?)
                .await?
                .map_err(|err| anyhow::anyhow!("MG {index} reports its seat: {err:?}"))?
                .status;
            match status {
                ServiceStatus::Running => break,
                ServiceStatus::New | ServiceStatus::DkgInProcess => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                other => anyhow::bail!("MG {index} seat ended DKG as {other:?}"),
            }
        }
    }
    eprintln!("code-based federation formed");

    assert_formation_module_set(
        &temp,
        CODE_BASED_GUARDIANS,
        &[
            "fedi-social",
            "lnv2",
            "meta",
            "mintv2",
            stability_pool_common::KIND.as_str(),
            "walletv2",
        ],
    )?;

    shutdown_daemons(daemons).await?;
    defe.release(relay_lease.handle_id).await?;
    defe.release(bitcoind_lease.handle_id).await?;
    std::fs::remove_dir_all(&temp)?;
    Ok(())
}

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
