//! Replacing a guardian of a code-based federation with the guardian a code
//! from another operator gives (REQ-bring-your-own-guardians,
//! SPEC-guardian-transfer).

use super::replacement_receipts::report_guardian_zero_down;
use super::seat_grants::{
    codes_error, grant_nonce, mark_unusable, seat_grant_code, seat_grant_code_in, seat_grant_codes,
};
use super::seat_purchase::{DESTINATION, destination_approval, formed_paid_client};
use super::*;
use crate::{GuardianSource, NewCodeReason, ReplacementReceipt, SeatGrantError, SeatGrantFailure};

/// The guardian the replacement check flags: `report_guardian_zero_down`.
const MOVED: usize = 0;

/// A federation formed from codes of MGs `0..MIN_FEDERATION_SIZE`. The MGs
/// sell seats publicly, so a free destination proves the code made it free.
async fn formed_code_client(
    mg_state: Arc<MgState>,
    config: MgConfig,
) -> (fedimint_core::db::Database, Arc<PaymentState>, TestClient) {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let client = open_client(database.clone(), payments, mg_state, config).await;
    client
        .create_from_seat_grants(
            None,
            fedimintd_version_range(),
            &seat_grant_codes(usize::from(MIN_FEDERATION_SIZE)),
            long_request_options(),
        )
        .await
        .unwrap();
    assert_eq!(
        formed(&client.status()).guardian_source,
        GuardianSource::SeatGrants
    );
    (database, payment_state, client)
}

/// A receipt for `MOVED`, which every other guardian reports down. The
/// destination seat a start buys is new until a guardian arrives.
async fn moved_receipt(client: &TestClient, mg_state: &MgState) -> ReplacementReceipt {
    report_guardian_zero_down(client).await;
    mg_state
        .seat_statuses
        .lock()
        .expect("test lock")
        .insert(DESTINATION, ServiceStatus::New);
    client
        .check_replacement_candidates()
        .await
        .unwrap()
        .receipt(MOVED as u16)
        .expect("the guardian reported down is a candidate")
        .clone()
}

/// Quotes that presented the destination's code.
fn destination_code_quotes(mg_state: &MgState) -> Vec<QuoteRecord> {
    mg_state
        .quote_records
        .lock()
        .expect("test lock")
        .iter()
        .filter(|quote| quote.seat_grant == Some(grant_nonce(DESTINATION, 0)))
        .cloned()
        .collect()
}

fn destination_creates(mg_state: &MgState) -> usize {
    mg_state
        .create_records
        .lock()
        .expect("test lock")
        .iter()
        .filter(|record| {
            record
                .signed_quote
                .verify(&manager_key(DESTINATION).x_only_public_key().0)
                .is_ok()
        })
        .count()
}

fn single_code_failure(error: ReplacementStartError) -> SeatGrantError {
    let ReplacementStartError::Transfer(error) = error else {
        panic!("expected a transfer error, got {error:?}");
    };
    match codes_error(&error) {
        [SeatGrantFailure { index: 0, error }] => *error,
        failures => panic!("expected one failure for the one code, got {failures:?}"),
    }
}

/// The whole move: the code previews, the start buys the seat free with the
/// code's grant, the guardian moves, and the federation stays code-based
/// with the source as a past host that no later code can bring back.
#[tokio::test]
async fn a_guardian_of_a_code_based_federation_moves_onto_the_seat_of_a_code() {
    let mg_state = Arc::new(MgState::default());
    let (_database, payment_state, client) =
        formed_code_client(mg_state.clone(), MgConfig::paid()).await;
    let source = formed(&client.status()).seats[MOVED].clone();
    let code = seat_grant_code(DESTINATION);

    let preview = client
        .preview_replacement_seat_grant(&code, MgDiscoveryOptions::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preview.mg_id, test_mg_id(DESTINATION));
    assert_eq!(
        preview.label.as_deref(),
        Some(&*format!("code {DESTINATION}.0"))
    );
    // The preview quotes, and writes nothing on either side.
    assert_eq!(destination_code_quotes(&mg_state).len(), 1);
    assert_eq!(destination_creates(&mg_state), 0);
    assert_eq!(client.guardian_transfer().await, None);

    let receipt = moved_receipt(&client, &mg_state).await;
    mg_state.version_calls.lock().expect("test lock").clear();
    let started = client
        .request_guardian_replacement_from_seat_grant(&receipt, &code, None)
        .await
        .unwrap();

    assert_eq!(started.phase, GuardianTransferPhase::AwaitingSource);
    assert_eq!(started.seat_index, MOVED as u16);
    assert_eq!(started.source_seat_id, source.seat_id);
    assert_eq!(started.destination_mg_id, test_mg_id(DESTINATION));
    // Free: no wallet call, and every quote of the destination presents the
    // code, for a seat of this federation's size.
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    let quotes = destination_code_quotes(&mg_state);
    assert_eq!(quotes.len(), 2, "the start previews the code again");
    assert!(quotes.iter().all(|quote| {
        quote.payment_federation_id.is_none()
            && quote.federation_size == FederationSize(MIN_FEDERATION_SIZE)
    }));
    assert_eq!(destination_creates(&mg_state), 1);
    // The start asked the destination for its version before buying.
    assert!(
        mg_state
            .version_calls
            .lock()
            .expect("test lock")
            .contains(&DESTINATION)
    );
    let pulls = mg_state.pull_requests.lock().expect("test lock").clone();
    let [(DESTINATION, pull)] = pulls.as_slice() else {
        panic!("one pull, by the destination: {pulls:?}");
    };
    let grant = pull
        .grant
        .clone()
        .verify(Timestamp(test_now_secs()))
        .unwrap()
        .into_inner();
    assert_eq!(grant.source_seat_id, source.seat_id);
    assert_eq!(grant.source, locator(MOVED));
    assert_eq!(Some(grant.destination_seat_id), started.destination_seat_id);

    mg_state
        .seat_statuses
        .lock()
        .expect("test lock")
        .insert(DESTINATION, ServiceStatus::Running);
    mg_state
        .attested_peer_overrides
        .lock()
        .expect("test lock")
        .insert(DESTINATION, MOVED);
    let finished = client
        .resume_guardian_transfer(seat_purchase::transfer_options())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.phase, GuardianTransferPhase::Completed);

    let formed_after = formed(&client.status()).clone();
    assert_eq!(
        formed_after.seats[MOVED].mg_identity,
        test_mg_id(DESTINATION)
    );
    assert_eq!(formed_after.guardian_source, GuardianSource::SeatGrants);
    let backup = client.inner.store.backup_payload().await.unwrap().payload;
    assert_eq!(backup.guardian_source, GuardianSource::SeatGrants);
    // A code seat has no badge holder to remember.
    assert_eq!(
        client.inner.store.formed_custody().await,
        (BTreeSet::new(), BTreeSet::from([test_mg_id(MOVED)]))
    );
    // The source MG once held the moved guardian's key share, so a new code
    // from it cannot bring it back.
    assert_eq!(
        client
            .preview_replacement_seat_grant(
                &seat_grant_code_in(ManifoldEnvironment::Production, MOVED, 1),
                MgDiscoveryOptions::default(),
            )
            .await
            .unwrap(),
        Err(SeatGrantError::AlreadyInFederation)
    );
}

/// Each code gets its verdict grouped by what the FA can do, as in
/// formation.
#[tokio::test]
async fn a_replacement_code_is_reported_by_what_the_fa_can_do() {
    let mg_state = Arc::new(MgState::default());
    let (_database, _payment_state, client) =
        formed_code_client(mg_state.clone(), MgConfig::paid()).await;
    let offline = DESTINATION + 1;
    let other_line = DESTINATION + 2;
    mark_unusable(&mg_state, DESTINATION);
    mg_state
        .offline_indices
        .lock()
        .expect("test lock")
        .insert(offline);
    mg_state
        .fedimintd_version_overrides
        .lock()
        .expect("test lock")
        .insert(other_line, "0.99.0+fedi".parse().unwrap());

    let mut verdicts = Vec::new();
    for code in [
        // A second code from a guardian of the federation.
        seat_grant_code_in(ManifoldEnvironment::Production, 3, 1),
        seat_grant_code(DESTINATION),
        seat_grant_code_in(ManifoldEnvironment::Staging, DESTINATION, 1),
        "manifold:seat-grant?v=1&env=production".to_owned(),
        seat_grant_code(offline),
        seat_grant_code(other_line),
    ] {
        verdicts.push(
            client
                .preview_replacement_seat_grant(&code, MgDiscoveryOptions::default())
                .await
                .unwrap()
                .unwrap_err(),
        );
    }

    assert_eq!(
        verdicts,
        vec![
            SeatGrantError::AlreadyInFederation,
            SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::Unusable
            },
            SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::WrongEnvironment
            },
            SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::Invalid
            },
            SeatGrantError::Unreachable,
            SeatGrantError::GuardianIncompatible,
        ]
    );
}

/// A seat from a code is pulled without a badge proof, which sources take
/// only from MG API version 3. Every release that issues codes is at it, so
/// the check is defensive: an MG that answers below it anyway is refused
/// before it is quoted or bought.
#[tokio::test]
async fn the_destination_of_a_code_must_pull_without_a_badge() {
    let mg_state = Arc::new(MgState::default());
    let (_database, _payment_state, client) =
        formed_code_client(mg_state.clone(), MgConfig::paid()).await;
    mg_state
        .versions
        .lock()
        .expect("test lock")
        .insert(DESTINATION, TestMgVersion::WithoutStats);
    let code = seat_grant_code(DESTINATION);

    assert_eq!(
        client
            .preview_replacement_seat_grant(&code, MgDiscoveryOptions::default())
            .await
            .unwrap(),
        Err(SeatGrantError::GuardianIncompatible)
    );
    let receipt = moved_receipt(&client, &mg_state).await;
    let error = client
        .request_guardian_replacement_from_seat_grant(&receipt, &code, None)
        .await
        .unwrap_err();

    assert_eq!(
        single_code_failure(error),
        SeatGrantError::GuardianIncompatible
    );
    assert!(destination_code_quotes(&mg_state).is_empty());
    assert_eq!(destination_creates(&mg_state), 0);
    assert_eq!(client.guardian_transfer().await, None);
}

/// A code-based federation is never maintained through verified selection,
/// and a verified one never takes a code
/// (REQ-bring-your-own-guardians: no mixing).
#[tokio::test]
async fn a_replacement_comes_from_where_the_guardians_came_from() {
    let mg_state = Arc::new(MgState::default());
    let (_database, _payment_state, client) =
        formed_code_client(mg_state.clone(), MgConfig::paid()).await;
    let receipt = moved_receipt(&client, &mg_state).await;
    assert!(matches!(
        client
            .preview_transfer_destination(MgDiscoveryOptions::default())
            .await,
        Err(FaError::InvalidIntent(_))
    ));
    let mut approval = destination_approval(PAYMENT_AMOUNT_MSATS);
    approval.federation_id = FederationId(
        formation::invite_federation_id(&formed(&client.status()).federation_invite)
            .unwrap()
            .to_string(),
    );
    assert!(matches!(
        client
            .request_guardian_replacement(&receipt, approval, Some(payment_federation_id()), None,)
            .await,
        Err(ReplacementStartError::Transfer(FaError::InvalidIntent(_)))
    ));
    assert_eq!(destination_creates(&mg_state), 0);
    assert_eq!(client.guardian_transfer().await, None);

    let (_database, _payments, _payment_state, verified_state, verified) =
        formed_paid_client().await;
    let code = seat_grant_code(DESTINATION);
    assert!(matches!(
        verified
            .preview_replacement_seat_grant(&code, MgDiscoveryOptions::default())
            .await,
        Err(FaError::InvalidIntent(_))
    ));
    let receipt = moved_receipt(&verified, &verified_state).await;
    assert!(matches!(
        verified
            .request_guardian_replacement_from_seat_grant(&receipt, &code, None)
            .await,
        Err(ReplacementStartError::Transfer(FaError::InvalidIntent(_)))
    ));
    assert!(destination_code_quotes(&verified_state).is_empty());
    assert_eq!(verified.guardian_transfer().await, None);
}

/// An MG whose offer changed refuses the seat; the FA quotes the same code
/// again within the start, as formation does, and the move goes on.
#[tokio::test]
async fn offer_changed_quotes_the_same_code_again() {
    let mg_state = Arc::new(MgState::default());
    let (database, _payment_state, client) =
        formed_code_client(mg_state.clone(), MgConfig::paid()).await;
    drop(client);
    tokio::task::yield_now().await;
    *mg_state.refused_quote.lock().expect("test lock") = None;
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        mg_state.clone(),
        MgConfig {
            create_behavior: CreateBehavior::RefuseFirstQuote,
            ..MgConfig::paid()
        },
    )
    .await;
    client.resume().await.unwrap();
    let receipt = moved_receipt(&client, &mg_state).await;

    let started = client
        .request_guardian_replacement_from_seat_grant(&receipt, &seat_grant_code(DESTINATION), None)
        .await
        .unwrap();

    assert_eq!(started.phase, GuardianTransferPhase::AwaitingSource);
    let refused = mg_state
        .refused_quote
        .lock()
        .expect("test lock")
        .expect("the first presentation was refused");
    let quotes = destination_code_quotes(&mg_state);
    assert!(quotes.iter().any(|quote| quote.quote_id == refused));
    assert_eq!(quotes.len(), 2, "the start's preview, and one more quote");
    assert_eq!(destination_creates(&mg_state), 2);
}

/// A code used or revoked after the start saved its quote closes the
/// transfer without a seat on resume: nothing was paid, and only a new code
/// can go on. The code's purchase survives in storage until then.
#[tokio::test]
async fn a_code_that_stops_working_closes_its_transfer() {
    let mg_state = Arc::new(MgState::default());
    let (_database, _payment_state, client) =
        formed_code_client(mg_state.clone(), MgConfig::paid()).await;
    let receipt = moved_receipt(&client, &mg_state).await;
    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .insert(DESTINATION);
    client
        .request_guardian_replacement_from_seat_grant(&receipt, &seat_grant_code(DESTINATION), None)
        .await
        .unwrap_err();
    let open = client
        .guardian_transfer()
        .await
        .expect("a failed creation keeps the transfer open");
    assert_eq!(open.phase, GuardianTransferPhase::BuyingSeat);

    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .clear();
    mark_unusable(&mg_state, DESTINATION);
    let error = client
        .resume_guardian_transfer(seat_purchase::transfer_options())
        .await
        .unwrap_err();

    assert_eq!(
        codes_error(&error),
        [SeatGrantFailure {
            index: 0,
            error: SeatGrantError::NewCodeRequired {
                reason: NewCodeReason::Unusable
            },
        }]
    );
    assert_eq!(client.guardian_transfer().await, None);
    // The test MG records the creation whose answer it then fails, and
    // refuses the resumed one before it records anything.
    assert_eq!(destination_creates(&mg_state), 1);
}

/// A purchase from a verified selection keeps the stored shape it had before
/// guardian codes; a code's purchase adds `seat_grant` instead of `holder`,
/// and a row with both or neither does not load.
#[tokio::test]
async fn a_selected_purchase_keeps_its_stored_shape() {
    let (_database, _payments, _payment_state, mg_state, client) = formed_paid_client().await;
    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .insert(DESTINATION);
    seat_purchase::start_transfer_with(
        &client,
        &mg_state,
        destination_approval(PAYMENT_AMOUNT_MSATS),
    )
    .await
    .unwrap_err();
    let transfer = client.inner.store.load_guardian_transfer().await.unwrap();
    let crate::transfer::TransferStage::Buying(purchase) = transfer.stage else {
        panic!("the transfer still buys its seat");
    };
    let row = serde_json::to_value(&purchase).unwrap();
    let keys = row
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    assert_eq!(
        keys,
        BTreeSet::from([
            "fman_id",
            "holder",
            "locator",
            "max_msats",
            "outputs_started",
            "payment_federation_id",
            "signed_quote",
            "terms",
        ])
    );
    assert_eq!(row["holder"], serde_json::json!(test_mg_id(DESTINATION)));

    let code = SeatGrantCode::parse(
        &seat_grant_code(DESTINATION),
        ManifoldEnvironment::Production,
    )
    .unwrap();
    let mut both = row.clone();
    both["seat_grant"] = serde_json::to_value(code.signed_grant()).unwrap();
    assert!(
        serde_json::from_value::<crate::seat_purchase::StoredSeatPurchase>(both.clone()).is_err()
    );
    let mut grant_only = both;
    grant_only.as_object_mut().unwrap().remove("holder");
    let decoded =
        serde_json::from_value::<crate::seat_purchase::StoredSeatPurchase>(grant_only.clone())
            .unwrap();
    assert!(decoded.admission.seat_grant().is_some());
    assert_eq!(serde_json::to_value(&decoded).unwrap(), grant_only);
    let mut neither = grant_only;
    neither.as_object_mut().unwrap().remove("seat_grant");
    assert!(serde_json::from_value::<crate::seat_purchase::StoredSeatPurchase>(neither).is_err());
}
