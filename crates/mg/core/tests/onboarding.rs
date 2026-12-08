use tempfile::TempDir;

use super::*;
use crate::seat_process::BitcoindConfig;
use fedi_decentralized_manifold_environment::ManifoldEnvironment;

fn process(temp: &TempDir) -> SeatProcessConfig {
    SeatProcessConfig {
        data_root: temp.path().to_owned(),
        fedimintd: temp.path().join("fedimintd"),
        bitcoin_network: bitcoin::Network::Regtest,
        iroh_dns: "https://dns.iroh.link/pkarr".parse().unwrap(),
        bitcoin_backend: crate::seat_process::BitcoinBackend::Bitcoind {
            primary: BitcoindConfig {
                url: "http://127.0.0.1:18443".to_owned(),
                username: "user".to_owned(),
                password: "pass".to_owned(),
            },
            esplora_fallback: None,
        },
    }
}

/// A restore no test here reaches: these exercise the choice, not the
/// documents. `recover` is covered where the documents are.
struct NoArchive;

struct NoHolderAuthorizations;

#[async_trait::async_trait]
impl HolderAuthorizationFetcher for NoHolderAuthorizations {
    async fn retained(
        &self,
        _identity: &RootMnemonic,
    ) -> anyhow::Result<Vec<fedi_decentralized_domain::HolderAuthorizationEnvelope>> {
        Ok(Vec::new())
    }

    async fn fetch(
        &self,
        _identity: &RootMnemonic,
    ) -> anyhow::Result<(Option<FetchedHolderAuthorization>, u64)> {
        Ok((None, u64::MAX))
    }
}

#[async_trait::async_trait]
impl crate::backup::BackupArchive for NoArchive {
    async fn recover(
        &self,
        _identity: &crate::identity::RootMnemonic,
    ) -> Result<crate::backup::RecoveredFleet, crate::backup::RecoverError> {
        Err(anyhow::anyhow!("no backup archive in this test").into())
    }
}

/// A feature policy that sets `badgeless_mg` as given, or one that cannot be
/// read.
struct PublishedFeatures(Result<Option<bool>, ()>);

#[async_trait::async_trait]
impl FeaturePolicyReader for PublishedFeatures {
    async fn read(&self) -> anyhow::Result<Option<AdmittedFeaturePolicy>> {
        let flag = self.0.map_err(|()| anyhow::anyhow!("no relay answered"))?;
        let field = flag.map_or_else(String::new, |flag| format!(r#","badgeless_mg":{flag}"#));
        let raw = format!(
            r#"{{"version":1,"fman_version":"0.1.0","federations":[],"telemetry_registration_url":"https://push.fedi.example/v1/telemetry/registrations"{field}}}"#
        );
        Ok(Some(
            fedi_decentralized_domain::AdmittedSetupPaymentFederations::parse(raw.as_bytes())?
                .features()
                .clone(),
        ))
    }
}

async fn onboarding(
    temp: &TempDir,
) -> (
    crate::admin::OperatorPhase,
    Arc<Onboarding>,
    Db,
    std::path::PathBuf,
) {
    onboarding_in(
        temp,
        ManifoldEnvironment::Development,
        PublishedFeatures(Ok(None)),
    )
    .await
}

async fn onboarding_in(
    temp: &TempDir,
    environment: ManifoldEnvironment,
    features: PublishedFeatures,
) -> (
    crate::admin::OperatorPhase,
    Arc<Onboarding>,
    Db,
    std::path::PathBuf,
) {
    let db = Db::open(temp.path()).await.unwrap();
    let onboarding = Onboarding::new(
        db.clone(),
        process(temp),
        Arc::new(NoArchive),
        Arc::new(NoHolderAuthorizations),
        true,
        environment,
        Arc::new(features),
    );
    (
        crate::admin::OperatorPhase::onboarding(onboarding.clone()),
        onboarding,
        db,
        crate::admin::socket_path(temp.path()),
    )
}

/// The whole point of the phase: an operator chooses, and only then does this
/// host have a mnemonic. A daemon that has not been onboarded has no identity
/// at all — nothing mints one on its behalf.
#[tokio::test]
async fn onboarding_as_new_is_what_creates_the_identity() {
    let temp = TempDir::new().unwrap();
    let (phase, onboarding, db, socket) = onboarding(&temp).await;
    assert!(db.load_identity().await.unwrap().is_none());

    let _server = crate::admin::serve(&phase, &socket).unwrap();
    let socket = crate::admin::socket_path(temp.path());
    let reply = ask(&socket, &AdminRequest::OnboardAsNew { if_needed: false }).await;
    assert_eq!(reply.unwrap()["onboarded"], "new");

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), onboarding.completed())
            .await
            .is_err(),
        "identity creation is only the first onboarding stage"
    );
    assert!(db.load_identity().await.unwrap().is_some());
    assert_eq!(
        db.wallet_origin().await.unwrap(),
        crate::db::WalletOrigin::Fresh
    );
}

/// Onboarding happens once, and the identity row is the enforcement: a second
/// attempt has nothing to do with a flag anything could set.
#[tokio::test]
async fn a_second_onboarding_cannot_replace_the_first() {
    let temp = TempDir::new().unwrap();
    let (phase, _onboarding, db, socket) = onboarding(&temp).await;
    let first = crate::identity::RootMnemonic::generate().unwrap();
    db.install_identity(&first).await.unwrap();

    let server = crate::admin::serve(&phase, &socket).unwrap();
    let socket = crate::admin::socket_path(temp.path());
    let refused = ask(&socket, &AdminRequest::OnboardAsNew { if_needed: false })
        .await
        .unwrap_err();
    assert!(
        refused.message.contains("already been set up"),
        "{refused:?}"
    );
    assert_eq!(
        db.load_identity().await.unwrap().unwrap().phrase(),
        first.phrase()
    );
    server.abort();
}

/// Everything else needs a fleet, and there is no fleet yet. The refusal is
/// asserted by its discriminant: the browser setup wizard opens on exactly
/// this refusal, and a consumer that read the sentence instead would break the
/// day the sentence was reworded.
#[tokio::test]
async fn an_un_onboarded_daemon_answers_only_the_onboarding_verbs() {
    let temp = TempDir::new().unwrap();
    let (phase, _onboarding, _db, socket) = onboarding(&temp).await;
    let server = crate::admin::serve(&phase, &socket).unwrap();
    let socket = crate::admin::socket_path(temp.path());

    for request in [AdminRequest::ListSeats, AdminRequest::ShowMnemonic] {
        let refused = ask(&socket, &request).await.unwrap_err();
        assert_eq!(
            refused.kind,
            crate::admin::AdminErrorKind::NotOnboarded,
            "{refused:?}"
        );
    }
    server.abort();
}

/// An operator without a badge settles the Holder-authorization stage by
/// skipping it. Nothing else does: the offer cannot be configured past an
/// unsettled stage, and a skip at the identity stage has no identity to run.
/// Once the offer is configured the fleet may open with no authorization
/// retained, which is what keeps it unadvertised.
#[tokio::test]
async fn skipping_holder_authorization_completes_setup_without_a_badge() {
    let temp = TempDir::new().unwrap();
    let (phase, onboarding, db, socket) = onboarding(&temp).await;
    let server = crate::admin::serve(&phase, &socket).unwrap();
    let offer = AdminRequest::ConfigureInitialOffer {
        max_seats: None,
        price_msats: None,
        monthly_data_budget:
            fedi_decentralized_service_manifold_guardian::MonthlyDataBudget::Unlimited,
    };

    let refused = ask(&socket, &AdminRequest::SkipHolderAuthorization)
        .await
        .unwrap_err();
    assert_eq!(refused.kind, crate::admin::AdminErrorKind::NotOnboarded);
    assert_eq!(
        db.onboarding_stage().await.unwrap(),
        OnboardingStage::Identity
    );

    ask(&socket, &AdminRequest::OnboardAsNew { if_needed: false })
        .await
        .unwrap();
    let refused = ask(&socket, &offer).await.unwrap_err();
    assert_eq!(refused.kind, crate::admin::AdminErrorKind::NotOnboarded);

    let skipped = ask(&socket, &AdminRequest::SkipHolderAuthorization)
        .await
        .unwrap();
    assert_eq!(skipped["stage"], "initial_offer");
    assert_eq!(skipped["badgeless_mg"], true);
    assert_eq!(skipped["nostr"]["state"], "checking");
    assert_eq!(
        db.onboarding_stage().await.unwrap(),
        OnboardingStage::InitialOffer
    );
    // A retried skip finds the stage settled rather than failing.
    assert_eq!(
        ask(&socket, &AdminRequest::SkipHolderAuthorization)
            .await
            .unwrap()["stage"],
        "initial_offer"
    );

    assert_eq!(
        ask(&socket, &offer).await.unwrap()["onboarding"],
        "complete"
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), onboarding.completed())
        .await
        .expect("a skipped authorization does not hold the fleet back")
        .unwrap();
    assert_eq!(
        db.holder_authorization_event_json(u64::MAX).await.unwrap(),
        None
    );
    server.abort();
}

/// The skip follows the published `badgeless_mg` flag, and without one (or
/// without a readable policy) the environment's default: on in development
/// and staging, off in production. Where it is off the skip is refused, the
/// stage does not move, and the status says so, so the dashboard does not
/// offer it.
#[tokio::test]
async fn the_skip_follows_the_published_flag_over_the_environment_default() {
    for environment in [
        ManifoldEnvironment::Development,
        ManifoldEnvironment::Staging,
        ManifoldEnvironment::Production,
    ] {
        for published in [Ok(None), Ok(Some(true)), Ok(Some(false)), Err(())] {
            let offered = match published {
                Ok(Some(flag)) => flag,
                Ok(None) | Err(()) => environment != ManifoldEnvironment::Production,
            };
            let case = format!("{environment} with {published:?}");
            let temp = TempDir::new().unwrap();
            let (_phase, onboarding, db, _socket) =
                onboarding_in(&temp, environment, PublishedFeatures(published)).await;
            onboarding
                .answer(AdminRequest::OnboardAsNew { if_needed: false })
                .await
                .unwrap();
            let status = onboarding.answer(AdminRequest::Onboarding).await.unwrap();
            assert_eq!(status["badgeless_mg"], offered, "{case}");
            assert_eq!(status["holder_authorization_skippable"], offered, "{case}");

            let skipped = onboarding
                .answer(AdminRequest::SkipHolderAuthorization)
                .await;
            if offered {
                assert_eq!(skipped.unwrap()["stage"], "initial_offer", "{case}");
            } else {
                assert!(skipped.unwrap_err().is::<BadgelessUnavailable>(), "{case}");
                assert_eq!(
                    db.onboarding_stage().await.unwrap(),
                    OnboardingStage::HolderAuthorization,
                    "{case}"
                );
            }
        }
    }
}

/// A restore reaches the same Holder-authorization stage as a new MG, and an
/// operator recovering a host that never had a badge skips it the same way.
#[tokio::test]
async fn a_restored_host_can_skip_holder_authorization() {
    let temp = TempDir::new().unwrap();
    let (_phase, onboarding, db, _socket) = onboarding(&temp).await;
    let recovered = crate::backup::RecoveredFleet {
        seats: Vec::new(),
        archives: std::collections::HashMap::new(),
    };
    crate::restore::install(
        &db,
        &process(&temp),
        &crate::identity::RootMnemonic::generate().unwrap(),
        &recovered,
    )
    .await
    .unwrap();

    let skipped = onboarding
        .answer(AdminRequest::SkipHolderAuthorization)
        .await
        .unwrap();
    assert_eq!(skipped["stage"], "initial_offer");
}

/// A host that ran code-based seats must restore even where the flag is off:
/// a restored seat redeemed from a guardian code makes the skip available,
/// and the status says so. A restore with only sold seats does not.
#[tokio::test]
async fn a_restored_code_seat_allows_the_skip_where_the_flag_is_off() {
    use fedi_decentralized_service_manifold_guardian::SeatGrantNonce;

    for granted in [true, false] {
        let temp = TempDir::new().unwrap();
        let (_phase, onboarding, db, _socket) = onboarding_in(
            &temp,
            ManifoldEnvironment::Production,
            PublishedFeatures(Ok(None)),
        )
        .await;
        let facts = crate::facts::SeatFacts {
            seat_id: fedi_decentralized_service_manifold_guardian::SeatId::from(
                fedi_decentralized_service_manifold_guardian::QuoteId([1; 32]),
            ),
            seat_no: crate::facts::SeatNo(0),
            fa_id: fedi_decentralized_service_manifold_guardian::FaId(
                secp256k1::Keypair::from_seckey_slice(secp256k1::SECP256K1, &[7; 32])
                    .unwrap()
                    .x_only_public_key()
                    .0,
            ),
            plan: fedi_decentralized_service_manifold_guardian::Plan::InfiniteBestEffort {
                price_msats: 0,
            },
            federation_size: fedi_decentralized_service_manifold_guardian::FederationSize(4),
            created_at_ms: 1_700_000_000_000,
            seat_grant: granted.then(|| crate::facts::SeatGrantRedemption {
                grant_nonce: SeatGrantNonce::from_bytes([0x3c; 32]),
                label: None,
            }),
        };
        let recovered = crate::backup::RecoveredFleet {
            seats: vec![crate::backup::SeatBackupDocument::new(
                &facts, None, None, None,
            )],
            archives: std::collections::HashMap::new(),
        };
        crate::restore::install(
            &db,
            &process(&temp),
            &crate::identity::RootMnemonic::generate().unwrap(),
            &recovered,
        )
        .await
        .unwrap();

        let status = onboarding.answer(AdminRequest::Onboarding).await.unwrap();
        assert_eq!(status["badgeless_mg"], false);
        assert_eq!(status["holder_authorization_skippable"], granted);
        let skipped = onboarding
            .answer(AdminRequest::SkipHolderAuthorization)
            .await;
        if granted {
            assert_eq!(skipped.unwrap()["stage"], "initial_offer");
            // Past the badge step the decision is spent.
            let status = onboarding.answer(AdminRequest::Onboarding).await.unwrap();
            assert!(status.get("holder_authorization_skippable").is_none());
        } else {
            assert!(skipped.unwrap_err().is::<BadgelessUnavailable>());
        }
    }
}

/// A badge that arrives after setup is enrolled like a renewal: the retained
/// authorization is replaced and setup stays complete, rather than the
/// enrollment failing on a stage it no longer moves.
#[tokio::test]
async fn an_authorization_enrolled_after_a_skip_leaves_setup_complete() {
    let temp = TempDir::new().unwrap();
    let (_phase, onboarding, db, _socket) = onboarding(&temp).await;
    db.install_identity(&crate::identity::RootMnemonic::generate().unwrap())
        .await
        .unwrap();
    onboarding
        .answer(AdminRequest::SkipHolderAuthorization)
        .await
        .unwrap();
    db.configure_initial_offer(
        None,
        None,
        fedi_decentralized_service_manifold_guardian::MonthlyDataBudget::Unlimited,
    )
    .await
    .unwrap();

    db.replace_holder_authorization_event(7, "{}", 7)
        .await
        .unwrap();
    assert_eq!(
        db.holder_authorization_event_json(7)
            .await
            .unwrap()
            .as_deref(),
        Some("{}")
    );
    assert_eq!(
        db.onboarding_stage().await.unwrap(),
        OnboardingStage::Complete
    );
}

/// The one precondition only an operator can answer is refused where the
/// operator can see it.
#[tokio::test]
async fn restoring_needs_an_acknowledgement() {
    let temp = TempDir::new().unwrap();
    let (phase, _onboarding, db, socket) = onboarding(&temp).await;
    let phrase = crate::identity::RootMnemonic::generate().unwrap();
    let server = crate::admin::serve(&phase, &socket).unwrap();
    let socket = crate::admin::socket_path(temp.path());

    let unacknowledged = ask(
        &socket,
        &AdminRequest::OnboardFromBackup {
            mnemonic: phrase.phrase().to_owned(),
            acknowledge_original_host_is_gone: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        unacknowledged.kind,
        crate::admin::AdminErrorKind::RestoreNotAcknowledged
    );
    assert!(
        unacknowledged.message.contains("permanently offline"),
        "{unacknowledged:?}"
    );

    assert!(db.load_identity().await.unwrap().is_none());
    server.abort();
}

/// A phrase that is not a phrase never becomes an identity, and never reaches
/// the error the operator reads.
#[tokio::test]
async fn a_phrase_that_is_not_a_phrase_is_refused_without_being_echoed() {
    let temp = TempDir::new().unwrap();
    let (phase, _onboarding, db, socket) = onboarding(&temp).await;
    let server = crate::admin::serve(&phase, &socket).unwrap();
    let socket = crate::admin::socket_path(temp.path());

    let refused = ask(
        &socket,
        &AdminRequest::OnboardFromBackup {
            mnemonic: "hunter2 hunter2 hunter2".to_owned(),
            acknowledge_original_host_is_gone: true,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(refused.kind, crate::admin::AdminErrorKind::InvalidMnemonic);
    assert!(
        !refused.message.contains("hunter2"),
        "the phrase must not be echoed"
    );
    assert!(db.load_identity().await.unwrap().is_none());
    server.abort();
}

/// The documents a restore installs are the ones this module hands to
/// [`crate::restore`]; this pins that the phrase it returns is the phrase
/// those documents belong to, which is what the fleet is opened against.
#[tokio::test]
async fn a_restore_returns_the_identity_its_documents_belong_to() {
    let temp = TempDir::new().unwrap();
    let identity = crate::identity::RootMnemonic::generate().unwrap();
    let db = Db::open(temp.path()).await.unwrap();

    // Installing straight from a recovered fleet, as the socket path does
    // once the relay has answered.
    let recovered = crate::backup::RecoveredFleet {
        seats: Vec::new(),
        archives: std::collections::HashMap::new(),
    };
    crate::restore::install(&db, &process(&temp), &identity, &recovered)
        .await
        .unwrap();
    assert_eq!(
        db.load_identity().await.unwrap().unwrap().phrase(),
        identity.phrase()
    );
    assert_eq!(
        db.wallet_origin().await.unwrap(),
        crate::db::WalletOrigin::Restored
    );
    // And a second onboarding of any kind is now impossible.
    assert!(matches!(
        crate::restore::install(&db, &process(&temp), &identity, &recovered).await,
        Err(crate::restore::RestoreError::AlreadyOnboarded)
    ));
}

/// The completion watch mirrors only this process; a daemon that onboarded in
/// an earlier life learns it from the database, or startup would wait forever
/// on a wizard that never runs again.
#[tokio::test]
async fn completion_is_observed_across_a_restart() {
    let temp = TempDir::new().unwrap();
    {
        let (phase, _onboarding, db, _socket) = onboarding(&temp).await;
        db.install_identity(&crate::identity::RootMnemonic::generate().unwrap())
            .await
            .unwrap();
        db.replace_holder_authorization_event(1, "{}", 1)
            .await
            .unwrap();
        db.configure_initial_offer(
            None,
            Some(1),
            fedi_decentralized_service_manifold_guardian::MonthlyDataBudget::Unlimited,
        )
        .await
        .unwrap();
        drop(phase);
    }

    // A fresh phase over the same database: the restarted daemon.
    let (_phase, restarted, _db, _socket) = onboarding(&temp).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), restarted.completed())
        .await
        .expect("a completed onboarding resolves immediately after restart")
        .unwrap();
}

async fn ask(
    socket: &std::path::Path,
    request: &AdminRequest,
) -> Result<serde_json::Value, crate::admin::AdminError> {
    for _ in 0..200 {
        match crate::admin::request(socket, request).await {
            Ok(response) => return response,
            // The server binds a moment after the task is spawned.
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
        }
    }
    panic!("the onboarding socket never answered");
}
