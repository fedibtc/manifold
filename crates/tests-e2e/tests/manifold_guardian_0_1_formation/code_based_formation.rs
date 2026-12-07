//! Code-based federations (REQ-bring-your-own-guardians): their operators
//! may have no badge, their seats share an MG with seats it sells publicly,
//! and they commit Fedi's `fedi-social` module (SPEC-seat-grant *Modules*),
//! so no MG on a release without it may hold one of their seats.

use fedi_decentralized_manifold_environment::ManifoldEnvironment;
use fedi_decentralized_nostr::mg::MG_ADVERTISEMENT_V2_EVENT_KIND;
use fedi_decentralized_service_manifold_guardian::{
    CreateSeatOutcome, CreateSeatRequest, FEDIMINTD_VERSION_0_1, FederationSize, GetQuoteRequest,
    GetQuoteResponse, Plan, RefusalReason, SeatGrantCode, SignedResponse,
};

use super::*;

/// The path of a telemetry collector's registration endpoint.
const TELEMETRY_REGISTRATION_PATH: &str = "/v1/telemetry/registrations";

/// Fedi's two telemetry collectors on loopback HTTPS: the real registration
/// router of the unbadged collector, and in place of the badged one an origin
/// that only counts the connections it receives.
pub(super) struct LocalTelemetryCollectors {
    badged_url: String,
    unbadged_url: String,
    unbadged_data_dir: PathBuf,
    badged_connections: Arc<AtomicUsize>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl LocalTelemetryCollectors {
    /// Start both, and write the certificate they serve to
    /// [`TELEMETRY_CA_FILE`] in `temp`, for the MGs started after.
    pub(super) async fn start(temp: &Path) -> anyhow::Result<Self> {
        let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()])?;
        std::fs::write(temp.join(TELEMETRY_CA_FILE), certified.cert.pem())?;
        let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(certified.key_pair.serialize_der().into()),
        )?;
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));

        let unbadged = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let unbadged_origin = format!("https://127.0.0.1:{}", unbadged.local_addr()?.port());
        let unbadged_data_dir = temp.join("unbadged-collector");
        std::fs::create_dir_all(&unbadged_data_dir)?;
        std::fs::set_permissions(&unbadged_data_dir, std::fs::Permissions::from_mode(0o700))?;
        let router = fedi_decentralized_cloud_mg_telemetry::unbadged_registration_router_for_test(
            &unbadged_data_dir,
            &unbadged_origin,
        )
        .await
        .map_err(|error| anyhow::anyhow!("build the unbadged registration router: {error}"))?;
        let serve_unbadged = tokio::spawn(async move {
            while let Ok((stream, _)) = unbadged.accept().await {
                let acceptor = acceptor.clone();
                let router = router.clone();
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(
                            hyper_util::rt::TokioIo::new(stream),
                            hyper_util::service::TowerToHyperService::new(router),
                        )
                        .await;
                });
            }
        });

        let badged = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let badged_origin = format!("https://127.0.0.1:{}", badged.local_addr()?.port());
        let badged_connections = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&badged_connections);
        let count_badged = tokio::spawn(async move {
            while badged.accept().await.is_ok() {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });

        Ok(Self {
            badged_url: format!("{badged_origin}{TELEMETRY_REGISTRATION_PATH}"),
            unbadged_url: format!("{unbadged_origin}{TELEMETRY_REGISTRATION_PATH}"),
            unbadged_data_dir,
            badged_connections,
            tasks: vec![serve_unbadged, count_badged],
        })
    }

    pub(super) fn badged_url(&self) -> &str {
        &self.badged_url
    }

    pub(super) fn unbadged_url(&self) -> &str {
        &self.unbadged_url
    }

    pub(super) fn badged_connections(&self) -> usize {
        self.badged_connections.load(Ordering::SeqCst)
    }

    /// Wait until the unbadged collector stores a telemetry target for
    /// exactly the MGs whose service keys are `mg_pubkeys`.
    pub(super) async fn wait_for_unbadged_targets(
        &self,
        mg_pubkeys: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(self.unbadged_data_dir.join("state.sqlite"))
            .read_only(true);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let pool = sqlx::SqlitePool::connect_with(options.clone()).await?;
            let targets = sqlx::query_scalar::<_, String>("SELECT fman_pubkey FROM targets")
                .fetch_all(&pool)
                .await?
                .into_iter()
                .collect::<BTreeSet<_>>();
            pool.close().await;
            if &targets == mg_pubkeys {
                return Ok(());
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "the unbadged collector stores targets {targets:?}, expected {mg_pubkeys:?}"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

impl Drop for LocalTelemetryCollectors {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// No MG advertisement of either format is on the relay.
pub(super) async fn assert_no_mg_advertisements(relay_url: &str) -> anyhow::Result<()> {
    let observer =
        NostrRelayClient::connect(relay_url, NostrKeys::generate(), Duration::from_secs(5))
            .await
            .context("connect advertisement observer")?;
    let ads = observer
        .fetch_events_capped(
            nostr_sdk::Filter::new().kinds([
                Kind::Custom(MG_ADVERTISEMENT_EVENT_KIND),
                Kind::Custom(MG_ADVERTISEMENT_V2_EVENT_KIND),
            ]),
            Duration::from_secs(5),
            8,
        )
        .await
        .context("fetch advertisements")?;
    anyhow::ensure!(
        ads.is_empty(),
        "an MG without a badge advertised: {} events",
        ads.len()
    );
    Ok(())
}

/// A badged MG sells seats publicly and holds code seats too
/// (REQ-bring-your-own-guardians *Operators without a badge*): after the
/// Fedi-verified federation formed on all seven MGs, the first four also each
/// give the same FA a guardian code. The grant redemption, which needs no
/// readiness and no payment, leaves the sold seats running. One offer epoch
/// binds both kinds of quote, and one capacity counts both kinds of seat.
#[expect(clippy::too_many_arguments)]
pub(super) async fn form_code_federation_beside_sold_seats(
    manifold_guardian_bin: &Path,
    fa_cli_bin: &Path,
    fedimint_cli_bin: &Path,
    temp: &Path,
    locators: &[String],
    relay_url: &str,
    iroh_overrides: &str,
    sold: &FedimintCli<'_>,
) -> anyhow::Result<()> {
    let shared = (0..CODE_GUARDIAN_COUNT).collect::<Vec<_>>();
    let mut sold_seats = Vec::with_capacity(shared.len());
    for &index in &shared {
        sold_seats.push(only_seat_id(manifold_guardian_bin, temp, index).await?);
    }
    let codes = issue_guardian_codes(manifold_guardian_bin, temp, &shared).await?;

    // MG 0 quotes a seat of each kind under one offer epoch. Its operator
    // then re-prices the public offer, which refuses both quotes alike and
    // leaves the code unused.
    let endpoint = Endpoint::bind(presets::N0DisableRelay)
        .await
        .context("bind quoting FA endpoint")?;
    let (mg0, mg0_key) = connect_mg(&endpoint, &locators[0]).await?;
    let fa_key = secp256k1::Keypair::new(
        &secp256k1::Secp256k1::new(),
        &mut secp256k1::rand::thread_rng(),
    );
    let code0 = SeatGrantCode::parse(&codes[0], ManifoldEnvironment::Development)?;
    let sold_quote = get_quote(&mg0, &fa_key, GUARDIAN_COUNT, None).await??;
    let grant_quote = get_quote(&mg0, &fa_key, CODE_GUARDIAN_COUNT, Some(&code0)).await??;
    let sold_terms = sold_quote.verify(&mg0_key)?.into_inner().terms;
    let grant_terms = grant_quote.verify(&mg0_key)?.into_inner().terms;
    anyhow::ensure!(
        sold_terms.offer_epoch == grant_terms.offer_epoch && grant_terms.price_msats == 0,
        "a public and a grant quote share the offer epoch, and the grant is free: \
         {sold_terms:?} vs {grant_terms:?}"
    );
    let mg0_dir = temp.join("mg-0");
    let seat_price = SEAT_PRICE_MSAT.to_string();
    manifold_guardian_admin(
        manifold_guardian_bin,
        &mg0_dir,
        &["plans", "set", "--price-msats", &seat_price],
    )
    .await?;
    for (kind, quote) in [("public", sold_quote), ("grant", grant_quote)] {
        let outcome = create_seat(&mg0, &mg0_key, &fa_key, quote).await?;
        anyhow::ensure!(
            matches!(
                outcome,
                CreateSeatOutcome::Refused {
                    reason: RefusalReason::OfferChanged,
                    ..
                }
            ),
            "a re-priced offer refuses the {kind} quote of the earlier epoch: {outcome:?}"
        );
    }
    let grants =
        manifold_guardian_admin(manifold_guardian_bin, &mg0_dir, &["guardian-codes", "list"])
            .await?;
    anyhow::ensure!(
        grants["grants"][0]["status"]["state"] == "unused",
        "a refused quote leaves its code unused: {grants}"
    );

    // MG 0 now sells at a price, yet its code still gives a free seat.
    let invite = form_from_guardian_codes(
        fa_cli_bin,
        &temp.join("fa-codes"),
        &codes,
        locators,
        relay_url,
        iroh_overrides,
    )
    .await?;
    assert_guardian_codes_used(manifold_guardian_bin, temp, &shared).await?;
    assert_code_based_module_set(temp, &shared, 1)?;
    let codes_cli = FedimintCli {
        bin: fedimint_cli_bin,
        data_dir: temp.join("fedimint-cli-codes"),
        iroh_overrides,
        esplora_url: None,
    };
    codes_cli
        .run(&["join-federation", &invite], FEDIMINT_CLI_JOIN_TIMEOUT)
        .await
        .context("fedimint-cli joins the code-based federation")?;
    wait_for_seat_bindings_consensus(&codes_cli, CODE_GUARDIAN_COUNT).await?;

    // The sold seats are still there and their federation still answers.
    for (&index, sold_seat) in shared.iter().zip(&sold_seats) {
        let seats = manifold_guardian_admin(
            manifold_guardian_bin,
            &temp.join(format!("mg-{index}")),
            &["seats", "list"],
        )
        .await?;
        anyhow::ensure!(
            seats["seats"].as_array().is_some_and(|seats| {
                seats.len() == 2 && seats.iter().any(|seat| seat["seat_id"] == *sold_seat)
            }),
            "MG {index} holds its sold seat {sold_seat} and its code seat: {seats}"
        );
    }
    wait_for_seat_bindings_consensus(sold, GUARDIAN_COUNT).await?;

    // Two seats fill MG 0, so a further code is refused for capacity, while
    // MG 4, which holds only a sold seat, still quotes one.
    for (index, expected) in [
        (0, Some(ManifoldGuardianError::CapacityExhausted)),
        (CODE_GUARDIAN_COUNT, None),
    ] {
        let code = &issue_guardian_codes(manifold_guardian_bin, temp, &[index]).await?[0];
        let code = SeatGrantCode::parse(code, ManifoldEnvironment::Development)?;
        let (client, _) = connect_mg(&endpoint, &locators[index]).await?;
        let quoted = get_quote(&client, &fa_key, CODE_GUARDIAN_COUNT, Some(&code)).await?;
        anyhow::ensure!(
            quoted.as_ref().err() == expected.as_ref(),
            "MG {index} answers a further code's quote with {expected:?}, got {:?}",
            quoted.err()
        );
    }
    endpoint.close().await;
    Ok(())
}

/// The id of the one seat the MG at `index` holds.
async fn only_seat_id(
    manifold_guardian_bin: &Path,
    temp: &Path,
    index: usize,
) -> anyhow::Result<String> {
    let seats = manifold_guardian_admin(
        manifold_guardian_bin,
        &temp.join(format!("mg-{index}")),
        &["seats", "list"],
    )
    .await?;
    match seats["seats"].as_array().map(Vec::as_slice) {
        Some([seat]) => seat["seat_id"]
            .as_str()
            .map(ToOwned::to_owned)
            .with_context(|| format!("MG {index} lists its seat id: {seats}")),
        _ => anyhow::bail!("MG {index} holds exactly one seat: {seats}"),
    }
}

/// An RPC client for the MG behind `locator`, and its signing key.
async fn connect_mg(
    endpoint: &Endpoint,
    locator: &str,
) -> anyhow::Result<(ManifoldGuardianServiceClient, secp256k1::XOnlyPublicKey)> {
    let locator: Locator = serde_json::from_str(locator)?;
    let connection = endpoint
        .connect(locator.endpoint_addr, MANIFOLD_GUARDIAN_ALPN)
        .await
        .context("connect to the MG")?;
    Ok((
        ManifoldGuardianServiceClient::new(connection),
        locator.service_pubkey,
    ))
}

/// Ask for a free seat in a federation of `size`, from `code` if given.
async fn get_quote(
    client: &ManifoldGuardianServiceClient,
    fa_key: &secp256k1::Keypair,
    size: usize,
    code: Option<&SeatGrantCode>,
) -> anyhow::Result<Result<SignedResponse<GetQuoteResponse>, ManifoldGuardianError>> {
    client
        .transport()
        .get_quote(GetQuoteRequest {
            fa_id: FaId(fa_key.x_only_public_key().0),
            fedimintd_version: FEDIMINTD_VERSION_0_1.parse()?,
            federation_size: FederationSize(u16::try_from(size)?),
            plan: Plan::InfiniteBestEffort { price_msats: 0 },
            payment_federation_id: None,
            refund_issuance: None,
            seat_grant: code.map(|code| code.signed_grant().clone()),
        })
        .await
        .context("get_quote transport")
}

/// Present a free quote to `CreateSeat`; returns the MG's signed outcome.
async fn create_seat(
    client: &ManifoldGuardianServiceClient,
    mg_key: &secp256k1::XOnlyPublicKey,
    fa_key: &secp256k1::Keypair,
    quote: SignedResponse<GetQuoteResponse>,
) -> anyhow::Result<CreateSeatOutcome> {
    let request = CreateSeatRequest {
        ts: Timestamp(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()),
        fa_id: FaId(fa_key.x_only_public_key().0),
        quote,
        payment_signatures: Vec::new(),
    };
    let response = client
        .transport()
        .create_seat(SignedRequest::create(&request, fa_key)?)
        .await
        .context("create_seat transport")??;
    Ok(response.verify(mg_key)?.into_inner().outcome)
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
        holder_relay_url: Some(&relay.url),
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
