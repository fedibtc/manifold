//! Formation from guardian codes (SPEC-seat-grant): preview, the saved set,
//! re-quoting on `OfferChanged`, and errors grouped by what the FA can do.

use super::*;
use crate::{GuardianSource, NewCodeReason, SeatGrantError, SeatGrantFailure};

pub(super) fn grant_nonce(index: usize, serial: u8) -> SeatGrantNonce {
    SeatGrantNonce::from_bytes(
        [u8::try_from(index).expect("small test index"), serial]
            .repeat(16)
            .try_into()
            .unwrap(),
    )
}

/// A guardian code MG `index` issued, as its operator would share it.
pub(super) fn seat_grant_code_in(
    environment: ManifoldEnvironment,
    index: usize,
    serial: u8,
) -> String {
    let grant = SeatGrant {
        grant_nonce: grant_nonce(index, serial),
        installation: SeatGrantInstallation::from_bytes([7; 32]),
        issued_at: Timestamp(1_700_000_000 + u64::from(serial)),
        label: Some(SeatGrantLabel::new(format!("code {index}.{serial}")).unwrap()),
    };
    let signed = SignedResponse::create(&grant, &manager_key(index)).unwrap();
    SeatGrantCode::new(environment, locator(index), signed)
        .unwrap()
        .to_uri()
}

pub(super) fn seat_grant_code(index: usize) -> String {
    seat_grant_code_in(ManifoldEnvironment::Production, index, 0)
}

pub(super) fn seat_grant_codes(count: usize) -> Vec<String> {
    (0..count).map(seat_grant_code).collect()
}

pub(super) fn mark_unusable(mg_state: &MgState, index: usize) {
    mg_state
        .unusable_seat_grants
        .lock()
        .expect("test lock")
        .insert(grant_nonce(index, 0));
}

async fn priced_mgs_client(
    mg_state: Arc<MgState>,
    config: MgConfig,
) -> (fedimint_core::db::Database, Arc<PaymentState>, TestClient) {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let client = open_client(database.clone(), payments, mg_state, config).await;
    (database, payment_state, client)
}

pub(super) fn codes_error(error: &FaError) -> &[SeatGrantFailure] {
    match error {
        FaError::SeatGrants { failures } => failures,
        other => panic!("expected guardian code failures, got {other:?}"),
    }
}

/// Codes give their seats free even on MGs that sell seats publicly: no
/// wallet call, no payment federation in any quote, and each previewed quote
/// is presented as is rather than quoted a second time.
#[tokio::test]
async fn a_federation_forms_from_seat_grants_without_payment_or_requoting() {
    let mg_state = Arc::new(MgState::default());
    let (_, payment_state, client) = priced_mgs_client(mg_state.clone(), MgConfig::paid()).await;
    let size = usize::from(MIN_FEDERATION_SIZE);

    client
        .create_from_seat_grants(
            None,
            fedimintd_version_range(),
            &seat_grant_codes(size),
            long_request_options(),
        )
        .await
        .unwrap();

    let status = client.status();
    let formed = formed(&status);
    assert_formed_test_invite(&formed.federation_invite);
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    let quotes = mg_state.quote_records.lock().expect("test lock").clone();
    assert_eq!(quotes.len(), size, "one quote per code: the preview's");
    for (index, quote) in quotes.iter().enumerate() {
        assert_eq!(quote.payment_federation_id, None);
        assert_eq!(quote.federation_size, FederationSize(MIN_FEDERATION_SIZE));
        assert!(
            quote.seat_grant.is_some(),
            "quote {index} presents its grant"
        );
    }
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), size);
    // Seats keep the order of the codes and the identity each MG signed its
    // trust material with.
    let payload = client
        .inner
        .store
        .formed_federation_payload(TestIdentity::fa_id())
        .await
        .unwrap();
    assert_eq!(
        payload
            .seats
            .iter()
            .map(|seat| seat.mg_identity)
            .collect::<Vec<_>>(),
        (0..size).map(test_mg_id).collect::<Vec<_>>()
    );
}

/// The federation stays code-based after it forms and through its backup,
/// so a consumer can tell it apart without keeping its own copy.
#[tokio::test]
async fn a_code_based_federation_says_so_while_forming_once_formed_and_after_restore() {
    let mg_state = Arc::new(MgState::default());
    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .insert(2);
    let (_, _, client) = priced_mgs_client(mg_state.clone(), MgConfig::paid()).await;
    let codes = seat_grant_codes(usize::from(MIN_FEDERATION_SIZE));
    client
        .create_from_seat_grants(None, fedimintd_version_range(), &codes, options())
        .await
        .unwrap_err();
    assert_eq!(
        formation(&client.status()).guardian_source,
        GuardianSource::SeatGrants
    );

    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .clear();
    client
        .resume_with_options(long_request_options())
        .await
        .unwrap();
    assert_eq!(
        formed(&client.status()).guardian_source,
        GuardianSource::SeatGrants
    );

    let backup = client.inner.store.backup_payload().await.unwrap().payload;
    assert_eq!(
        serde_json::to_value(&backup).unwrap()["guardian_source"],
        "seat_grants"
    );
    let keys = crate::backup::FaBackupKeys::derive(&client.inner.ports.identity.scoped_root());
    let opened = keys.open(&keys.seal(&backup).unwrap()).unwrap();
    let (payments, _) = TestPayments::new();
    let restored = open_client(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;
    let status = restored
        .inner
        .store
        .restore_backup_payload(TestIdentity::fa_id(), opened)
        .await
        .unwrap();
    assert_eq!(formed(&status).guardian_source, GuardianSource::SeatGrants);
}

/// Each code gets its own verdict, grouped by what the FA can do, and the
/// preview writes nothing.
#[tokio::test]
async fn preview_reports_each_code_by_what_the_fa_can_do() {
    let mg_state = Arc::new(MgState::default());
    mark_unusable(&mg_state, 3);
    mg_state
        .offline_indices
        .lock()
        .expect("test lock")
        .insert(4);
    mg_state
        .fedimintd_version_overrides
        .lock()
        .expect("test lock")
        .insert(5, "0.99.0+fedi".parse().unwrap());
    let (_, _, client) = priced_mgs_client(mg_state.clone(), MgConfig::paid()).await;
    let codes = vec![
        seat_grant_code(0),
        // A second code from the same MG.
        seat_grant_code_in(ManifoldEnvironment::Production, 0, 1),
        "manifold:seat-grant?v=1&env=production".to_owned(),
        seat_grant_code(3),
        seat_grant_code(4),
        seat_grant_code(5),
        seat_grant_code_in(ManifoldEnvironment::Staging, 6, 0),
        seat_grant_code(1),
    ];

    let previews = client
        .preview_seat_grants(
            &codes,
            &FedimintdVersionRange::new("0.1.0".parse().unwrap(), "1.0.0".parse().unwrap())
                .unwrap(),
            MgDiscoveryOptions::default(),
        )
        .await
        .unwrap();

    let ok = previews[0].as_ref().expect("the first code previews");
    assert_eq!(ok.mg_id, test_mg_id(0));
    assert_eq!(ok.mg_name(), MgName::from_mg_id(test_mg_id(0)));
    assert_eq!(ok.label.as_deref(), Some("code 0.0"));
    assert_eq!(ok.issued_at, Timestamp(1_700_000_000));
    assert_eq!(
        previews[1..7]
            .iter()
            .map(|preview| *preview.as_ref().unwrap_err())
            .collect::<Vec<_>>(),
        vec![
            SeatGrantError::AlreadyAdded { index: 0 },
            SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::Invalid
            },
            SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::Unusable
            },
            SeatGrantError::Unreachable,
            // The only code on another release line than the rest.
            SeatGrantError::GuardianIncompatible,
            SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::WrongEnvironment
            },
        ]
    );
    assert_eq!(previews[7].as_ref().unwrap().mg_id, test_mg_id(1));
    // Fewer codes than a federation needs still quote, for the smallest size.
    assert!(
        mg_state
            .quote_records
            .lock()
            .expect("test lock")
            .iter()
            .all(|quote| quote.federation_size == FederationSize(8))
    );
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);

    let few = client
        .preview_seat_grants(
            &seat_grant_codes(2),
            &fedimintd_version_range(),
            MgDiscoveryOptions::default(),
        )
        .await
        .unwrap();
    assert!(few.iter().all(Result::is_ok));
    assert_eq!(
        mg_state
            .quote_records
            .lock()
            .expect("test lock")
            .last()
            .unwrap()
            .federation_size,
        FederationSize(4)
    );
}

#[tokio::test]
async fn a_guardian_without_free_seats_is_reported_as_such() {
    let mg_state = Arc::new(MgState::default());
    let (_, _, client) = priced_mgs_client(
        mg_state,
        MgConfig {
            capacity_exhausted_quote: true,
            ..MgConfig::paid()
        },
    )
    .await;
    let previews = client
        .preview_seat_grants(
            &seat_grant_codes(1),
            &fedimintd_version_range(),
            MgDiscoveryOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(previews[0], Err(SeatGrantError::NoFreeSeats));
}

/// An MG release that predates grants quotes a plain free seat instead: its
/// terms drop the grant. Such a seat would lack the code-based federation's
/// modules, so the code is refused rather than taken as free.
#[tokio::test]
async fn a_quote_without_the_grant_is_refused() {
    let mg_state = Arc::new(MgState::default());
    mg_state
        .seat_grant_dropping_mgs
        .lock()
        .expect("test lock")
        .insert(1);
    let (_, _, client) = priced_mgs_client(mg_state, MgConfig::given_away()).await;
    let previews = client
        .preview_seat_grants(
            &seat_grant_codes(4),
            &fedimintd_version_range(),
            MgDiscoveryOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(previews[1], Err(SeatGrantError::GuardianIncompatible));
    assert!(previews[0].is_ok() && previews[2].is_ok() && previews[3].is_ok());
}

/// One failing code stops the start before anything is saved or any seat is
/// created, and every failing code is named.
#[tokio::test]
async fn a_failing_code_saves_nothing() {
    let mg_state = Arc::new(MgState::default());
    mark_unusable(&mg_state, 2);
    mg_state
        .offline_indices
        .lock()
        .expect("test lock")
        .insert(5);
    let (database, _, client) = priced_mgs_client(mg_state.clone(), MgConfig::paid()).await;

    let error = client
        .create_from_seat_grants(
            None,
            fedimintd_version_range(),
            &seat_grant_codes(usize::from(MIN_FEDERATION_SIZE)),
            options(),
        )
        .await
        .unwrap_err();

    assert_eq!(
        codes_error(&error),
        [
            SeatGrantFailure {
                index: 2,
                error: SeatGrantError::NewCodeRequired {
                    reason: NewCodeReason::Unusable
                },
            },
            SeatGrantFailure {
                index: 5,
                error: SeatGrantError::Unreachable,
            },
        ]
    );
    assert_eq!(error.code(), FaErrorCode::SeatGrants);
    assert_eq!(error.disposition(), FailureDisposition::Terminal);
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    let store = crate::db::FaStore::new(database);
    assert!(matches!(
        store.load_recovery(TestIdentity::fa_id()).await.unwrap(),
        FaRecovery::Idle
    ));
}

#[tokio::test]
async fn code_count_must_fit_a_code_based_federation() {
    let mg_state = Arc::new(MgState::default());
    let (_, _, client) = priced_mgs_client(mg_state.clone(), MgConfig::paid()).await;
    for count in [3, 21] {
        let error = client
            .create_from_seat_grants(
                None,
                fedimintd_version_range(),
                &(0..count)
                    .map(|index| seat_grant_code(index % 8))
                    .collect::<Vec<_>>(),
                options(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, FaError::InvalidIntent(_)),
            "{count}: {error:?}"
        );
    }
    assert_eq!(mg_state.connect_calls.load(Ordering::SeqCst), 0);
    // The size floor of the verified path is unchanged.
    assert!(
        FormationIntent::new(
            None,
            FederationSize(4),
            PlanPreference::InfiniteBestEffort,
            fedimintd_version_range(),
        )
        .is_err()
    );
    assert!(
        FormationIntent::for_seat_grants(None, FederationSize(4), fedimintd_version_range())
            .is_ok()
    );
}

/// An MG whose offer changed between quote and presentation refuses the
/// seat; the FA quotes again with the same grant and the formation completes.
#[tokio::test]
async fn offer_changed_quotes_the_same_grant_again() {
    let mg_state = Arc::new(MgState::default());
    let (_, _, client) = priced_mgs_client(
        mg_state.clone(),
        MgConfig {
            create_behavior: CreateBehavior::RefuseFirstQuote,
            ..MgConfig::paid()
        },
    )
    .await;
    let size = usize::from(MIN_FEDERATION_SIZE);

    client
        .create_from_seat_grants(
            None,
            fedimintd_version_range(),
            &seat_grant_codes(size),
            long_request_options(),
        )
        .await
        .unwrap();

    formed(&client.status());
    let refused = mg_state
        .refused_quote
        .lock()
        .expect("test lock")
        .expect("one presentation was refused");
    let quotes = mg_state.quote_records.lock().expect("test lock").clone();
    assert_eq!(
        quotes.len(),
        size + 1,
        "only the refused code is quoted again"
    );
    let refused_grant = quotes
        .iter()
        .find(|quote| quote.quote_id == refused)
        .unwrap()
        .seat_grant;
    assert_eq!(
        quotes
            .iter()
            .filter(|quote| quote.seat_grant == refused_grant)
            .count(),
        2,
        "the second quote presents the same grant"
    );
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), size + 1);
}

/// Once saved, a failing code names its seat and the formation stays: the
/// other codes already gave their seats, which abandon would forfeit.
#[tokio::test]
async fn after_saving_a_failing_code_keeps_the_formation() {
    let mg_state = Arc::new(MgState::default());
    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .insert(3);
    let (database, _, client) = priced_mgs_client(mg_state.clone(), MgConfig::paid()).await;

    let error = client
        .create_from_seat_grants(
            None,
            fedimintd_version_range(),
            &seat_grant_codes(usize::from(MIN_FEDERATION_SIZE)),
            options(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        codes_error(&error),
        [SeatGrantFailure {
            index: 3,
            error: SeatGrantError::Unreachable,
        }]
    );
    assert_eq!(error.disposition(), FailureDisposition::Retryable);
    let status = client.status();
    let snapshot = formation(&status);
    assert_eq!(
        snapshot
            .seats
            .iter()
            .filter(|seat| seat.seat_id.is_some())
            .count(),
        usize::from(MIN_FEDERATION_SIZE) - 1
    );

    // The operator revoked the code before the seat was created.
    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .clear();
    mark_unusable(&mg_state, 3);
    let error = client.resume_with_options(options()).await.unwrap_err();
    assert_eq!(
        codes_error(&error),
        [SeatGrantFailure {
            index: 3,
            error: SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::Unusable
            },
        }]
    );
    assert_eq!(error.disposition(), FailureDisposition::Terminal);
    assert!(matches!(client.status(), FaStatus::Formation(_)));

    // The saved rows are tagged as guardian-code seats and reload.
    let (_, seat) = client.inner.store.raw_formation_rows_for_test().await;
    assert!(
        !seat["admission"]["seat_grant"]["grant"].is_null(),
        "{seat}"
    );
    assert!(seat["admission"].get("peer_badge").is_none(), "{seat}");
    let store = crate::db::FaStore::new(database);
    assert!(matches!(
        store.load_recovery(TestIdentity::fa_id()).await.unwrap(),
        FaRecovery::Formation(_)
    ));

    client.abandon_formation(options()).await.unwrap();
    assert_eq!(client.status(), FaStatus::Idle);
}

/// No formation mixes guardian-code seats with selected ones.
#[tokio::test]
async fn a_formation_mixing_code_and_selected_seats_does_not_load() {
    let mg_state = Arc::new(MgState::default());
    let (_, _, client) = priced_mgs_client(mg_state, MgConfig::paid()).await;
    let grant = SignedResponse::create(
        &SeatGrant {
            grant_nonce: grant_nonce(1, 0),
            installation: SeatGrantInstallation::from_bytes([7; 32]),
            issued_at: Timestamp(1),
            label: None,
        },
        &manager_key(1),
    )
    .unwrap();
    let store = &client.inner.store;
    store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("mixed".to_owned()),
            resolved_intent_with_size(FederationSize(2)),
            vec![
                selected_initial_seat(0, test_now_secs() + 120),
                crate::db::InitialSeat::new(
                    1,
                    locator(1),
                    crate::db::MgAdmission::fresh_seat_grant(test_mg_id(1), grant),
                ),
            ],
            None,
            None,
        )
        .await
        .unwrap();
    let Err(FaError::Storage(message)) = store.load_recovery(TestIdentity::fa_id()).await else {
        panic!("a mixed formation must not load");
    };
    assert!(message.contains("mixes"), "{message}");
}

/// A code's MG names its identity only through its trust material; its
/// attestation after DKG must name the same one, or the seat-binding
/// directory would not match the saved seats.
#[tokio::test]
async fn an_attestation_must_name_the_identity_the_code_previewed() {
    let mg_state = Arc::new(MgState::default());
    mg_state
        .trust_material_identity_overrides
        .lock()
        .expect("test lock")
        .insert(2, 30);
    let (_, _, client) = priced_mgs_client(mg_state, MgConfig::paid()).await;

    let error = client
        .create_from_seat_grants(
            None,
            fedimintd_version_range(),
            &seat_grant_codes(usize::from(MIN_FEDERATION_SIZE)),
            long_request_options(),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(
            &error,
            FaError::Mg(MgFailure {
                operation: MgOperation::GetPeerAttestation,
                cause: MgCause::InvalidResponse,
                ..
            })
        ),
        "{error:?}"
    );
    assert!(matches!(client.status(), FaStatus::Formation(_)));
}
