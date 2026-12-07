use std::time::Duration;

use fedi_decentralized_service_manifold_guardian::{
    DkgCompletionCallback, DkgCompletionCallbackInput, FederationSize, InviteCode,
    MonthlyDataBudget, Plan, WindowedFigure,
};
use tempfile::TempDir;

use super::*;

/// Deterministic x-only pubkey seeded from a test name.
fn test_key(name: &str) -> secp256k1::XOnlyPublicKey {
    let mut seed = [0_u8; 32];
    seed[..name.len()].copy_from_slice(name.as_bytes());
    secp256k1::Keypair::from_seckey_slice(secp256k1::SECP256K1, &seed)
        .unwrap()
        .x_only_public_key()
        .0
}

fn new_seat(quote: u8) -> NewSeat {
    let fa_id = FaId(test_key(&format!("fi{quote}")));
    NewSeat {
        seat_id: SeatId::from(QuoteId([quote; 32])),
        fa_id,
        plan: Plan::InfiniteBestEffort { price_msats: 0 },
        federation_size: FederationSize(7),
        payment: Some(NewPayment {
            evidence: crate::wallet::EcashClaimEvidence::test(quote),
        }),
        seat_grant: None,
    }
}

fn completion_callback(name: &str) -> DkgCompletionCallback {
    DkgCompletionCallback::new(DkgCompletionCallbackInput {
        callback_url: format!("https://push.example/hooks/{name}/secret"),
        idempotency_key: name.to_owned(),
    })
    .unwrap()
}

#[tokio::test]
async fn dkg_inputs_and_callback_commit_together_and_formed_seat_fences_replacement() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(39)).await;
    let raw: Vec<_> = (0..7)
        .map(|n| {
            fedi_decentralized_service_manifold_guardian::GuardianCode(format!("guardian-{n}"))
        })
        .collect();
    let codes = crate::facts::DkgCodeSet::validate(&raw, FederationSize(7), &raw[0]).unwrap();
    let callback = completion_callback("first");
    db.record_dkg_inputs(&seat.seat_id, &codes, Some(&callback))
        .await
        .unwrap();
    assert_eq!(
        db.dkg_inputs(&seat.seat_id).await.unwrap(),
        Some(codes.iter().cloned().collect())
    );
    assert_eq!(
        db.completion_callback(&seat.seat_id)
            .await
            .unwrap()
            .unwrap()
            .callback,
        Some(callback.clone())
    );

    let mut altered = raw;
    altered[2].0.push_str("-new");
    let replacement =
        crate::facts::DkgCodeSet::validate(&altered, FederationSize(7), &altered[0]).unwrap();
    db.record_dkg_inputs(&seat.seat_id, &replacement, None)
        .await
        .unwrap();
    assert_eq!(
        db.completion_callback(&seat.seat_id)
            .await
            .unwrap()
            .unwrap()
            .callback,
        Some(callback),
        "restart keeps original callback"
    );
    let invite = InviteCode("formed-invite".to_owned());
    db.record_formed(&seat.seat_id, &invite).await.unwrap();
    assert!(db.dkg_inputs(&seat.seat_id).await.unwrap().is_none());
    assert!(
        db.record_dkg_inputs(&seat.seat_id, &codes, None)
            .await
            .is_err()
    );
    assert_eq!(
        db.formed_federation_invite(&seat.seat_id).await.unwrap(),
        Some(invite)
    );

    let terminal = crate::test_support::insert_test_seat(&db, new_seat(38)).await;
    db.record_dkg_inputs(&terminal.seat_id, &codes, None)
        .await
        .unwrap();
    db.decommission_seat(&terminal.seat_id).await.unwrap();
    assert!(db.dkg_inputs(&terminal.seat_id).await.unwrap().is_none());
    assert!(
        db.record_dkg_inputs(&terminal.seat_id, &codes, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn completion_callback_is_installed_once_for_the_whole_formation() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(40)).await;
    let first = completion_callback("first");
    db.install_completion_callback(&seat.seat_id, Some(&first))
        .await
        .unwrap();
    db.install_completion_callback(&seat.seat_id, Some(&completion_callback("later-attempt")))
        .await
        .unwrap();

    assert_eq!(
        db.completion_callback(&seat.seat_id)
            .await
            .unwrap()
            .unwrap()
            .callback,
        Some(first)
    );

    let without_callback = crate::test_support::insert_test_seat(&db, new_seat(42)).await;
    db.install_completion_callback(&without_callback.seat_id, None)
        .await
        .unwrap();
    db.install_completion_callback(
        &without_callback.seat_id,
        Some(&completion_callback("too-late")),
    )
    .await
    .unwrap();
    let retained = db
        .completion_callback(&without_callback.seat_id)
        .await
        .unwrap()
        .unwrap();
    assert!(retained.callback.is_none());
    assert_eq!(retained.status, CompletionCallbackStatus::NotConfigured);
}

#[tokio::test]
async fn completion_callback_attempt_start_requires_formation_and_live_seat() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(41)).await;
    db.install_completion_callback(&seat.seat_id, Some(&completion_callback("callback")))
        .await
        .unwrap();
    assert!(
        !db.record_completion_callback_attempt_started(&seat.seat_id, now_ms() + 1_000)
            .await
            .unwrap(),
        "an unformed seat cannot start delivery"
    );

    db.record_formed(&seat.seat_id, &InviteCode("invite".to_owned()))
        .await
        .unwrap();
    assert!(
        db.record_completion_callback_attempt_started(&seat.seat_id, now_ms() + 1_000)
            .await
            .unwrap()
    );

    db.decommission_seat(&seat.seat_id).await.unwrap();
    assert!(
        !db.record_completion_callback_attempt_started(&seat.seat_id, now_ms() + 1_000)
            .await
            .unwrap(),
        "a decommissioned seat cannot start delivery"
    );
}

#[tokio::test]
async fn completion_callback_attempt_counter_saturates_at_its_public_maximum() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(48)).await;
    db.install_completion_callback(&seat.seat_id, Some(&completion_callback("callback")))
        .await
        .unwrap();
    db.record_formed(&seat.seat_id, &InviteCode("invite".to_owned()))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE completion_callbacks SET completion_callback_attempts = 4294967295 \
         WHERE quote_id = ?",
    )
    .bind(seat.seat_id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .unwrap();

    assert!(
        db.record_completion_callback_attempt_started(&seat.seat_id, now_ms() + 1_000)
            .await
            .unwrap()
    );
    assert_eq!(
        db.completion_callback(&seat.seat_id)
            .await
            .unwrap()
            .unwrap()
            .status
            .attempts(),
        u32::MAX
    );
}

#[tokio::test]
async fn startup_validation_rejects_a_malformed_retained_bearer() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(46)).await;
    db.install_completion_callback(&seat.seat_id, Some(&completion_callback("callback")))
        .await
        .unwrap();
    sqlx::query("UPDATE completion_callbacks SET completion_callback = '{' WHERE quote_id = ?")
        .bind(seat.seat_id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();

    assert!(matches!(
        db.validate_completion_callbacks().await,
        Err(DbError::CorruptRow {
            table: "completion_callbacks",
            ..
        })
    ));
}

#[tokio::test]
async fn operator_status_projection_never_deserializes_the_callback_bearer() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(47)).await;
    db.install_completion_callback(&seat.seat_id, Some(&completion_callback("callback")))
        .await
        .unwrap();
    sqlx::query("UPDATE completion_callbacks SET completion_callback = '{' WHERE quote_id = ?")
        .bind(seat.seat_id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();

    assert!(matches!(
        db.completion_callback_status(&seat.seat_id)
            .await
            .unwrap()
            .unwrap(),
        CompletionCallbackStatus::Pending { attempts: 0, .. }
    ));
    assert!(matches!(
        db.completion_callback(&seat.seat_id).await,
        Err(DbError::CorruptRow {
            table: "completion_callbacks",
            ..
        })
    ));
}

#[tokio::test]
async fn seat_creation_facts_and_startup_load_roundtrip() {
    let (_dir, db) = open_db().await;
    let created = crate::test_support::insert_test_seat(&db, new_seat(1)).await;

    assert_eq!(created.seat_no, SeatNo(0));
    let stored_plan: String = sqlx::query_scalar("SELECT plan FROM seats WHERE quote_id = ?")
        .bind(created.seat_id.as_bytes().as_slice())
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(
        stored_plan,
        serde_json_canonicalizer::to_string(&created.plan).unwrap()
    );
    assert_eq!(
        db.list_seats().await.unwrap(),
        vec![SeatRecord {
            facts: created.clone(),
            decommissioned_at_ms: None,
        }]
    );
    let payment = db.payment(&created.seat_id).await.unwrap().unwrap();
    assert_eq!(payment.evidence, crate::wallet::EcashClaimEvidence::test(1));
    assert_eq!(payment.outcome, None);
}

#[tokio::test]
async fn free_seat_has_no_payment_ledger_row() {
    let (_dir, db) = open_db().await;
    let mut seat = new_seat(9);
    seat.payment = None;
    let created = crate::test_support::insert_test_seat(&db, seat).await;
    assert!(db.payment(&created.seat_id).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_transaction_serializes_the_last_slot() {
    let (_dir, db) = open_db().await;
    set_max_seats(&db, 1).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();
    let base = crate::facts::PortBase::new(30_000).unwrap();

    let (first, second) = tokio::join!(
        db.admit_seat(new_seat(21), epoch, base),
        db.admit_seat(new_seat(22), epoch, base),
    );
    let outcomes = [first.unwrap(), second.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, SeatAdmissionResult::Inserted(_)))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, SeatAdmissionResult::OfferChanged))
            .count(),
        1
    );
}

#[tokio::test]
async fn durable_acceptance_precedes_a_later_epoch_mismatch() {
    let (_dir, db) = open_db().await;
    set_max_seats(&db, 1).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();
    let base = crate::facts::PortBase::new(30_000).unwrap();

    assert!(matches!(
        db.admit_seat(new_seat(23), epoch, base).await.unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
    assert!(matches!(
        db.admit_seat(new_seat(23), epoch, base).await.unwrap(),
        SeatAdmissionResult::Existing(_)
    ));
}

/// Admission answers a replay before it checks a grant's install, so a quote
/// that already created its seat still returns it however the grant is
/// judged now; a new seat from a grant of another install is refused.
#[tokio::test]
async fn a_grant_replay_returns_its_seat_and_another_install_is_refused() {
    use fedi_decentralized_service_manifold_guardian::{SeatGrantInstallation, SeatGrantNonce};

    let (_dir, db) = open_db().await;
    set_max_seats(&db, 3).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();
    let base = crate::facts::PortBase::new(30_000).unwrap();
    let own = db.seat_grant_installation().await.unwrap();
    let other = SeatGrantInstallation::from_bytes([0xee; 32]);
    assert_ne!(own, other);
    let granted = |quote, installation, nonce| NewSeat {
        payment: None,
        seat_grant: Some(NewSeatGrant {
            installation,
            redemption: crate::facts::SeatGrantRedemption {
                grant_nonce: SeatGrantNonce::from_bytes([nonce; 32]),
                label: None,
            },
        }),
        ..new_seat(quote)
    };

    assert!(matches!(
        db.admit_seat(granted(31, own, 1), epoch, base)
            .await
            .unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
    assert!(matches!(
        db.admit_seat(granted(31, other, 1), epoch, base)
            .await
            .unwrap(),
        SeatAdmissionResult::Existing(_)
    ));
    assert!(matches!(
        db.admit_seat(granted(32, other, 2), epoch, base)
            .await
            .unwrap(),
        SeatAdmissionResult::SeatGrantUnusable
    ));
    assert!(
        !db.is_seat_grant_refused(&SeatGrantNonce::from_bytes([2; 32]))
            .await
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_snapshots_resolve_to_one_acceptance_without_a_refusal() {
    let (_dir, db) = open_db().await;
    set_max_seats(&db, 1).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();
    let base = crate::facts::PortBase::new(30_000).unwrap();
    let seat_id = new_seat(23).seat_id;

    // Force both duplicate requests through the formerly unsafe window: each
    // observes an absent seat and the same current epoch before either enters
    // the writer boundary.
    for _ in 0..2 {
        let (existing, observed_epoch) = db.admission_snapshot(&seat_id).await.unwrap();
        assert!(existing.is_none());
        assert_eq!(observed_epoch, epoch);
    }

    let (first, second) = tokio::join!(
        db.admit_seat_at_writer_boundary(new_seat(23), epoch, base),
        db.admit_seat_at_writer_boundary(new_seat(23), epoch, base),
    );
    let outcomes = [first.unwrap(), second.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, SeatAdmissionResult::Inserted(_)))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, SeatAdmissionResult::Existing(_)))
            .count(),
        1
    );
    assert!(
        outcomes
            .iter()
            .all(|outcome| !matches!(outcome, SeatAdmissionResult::OfferChanged)),
        "a duplicate of a durable acceptance must never receive a refund-bearing refusal"
    );
}

#[tokio::test]
async fn capacity_cannot_shrink_below_active_seats_and_changes_rotate_the_offer() {
    let (_dir, db) = open_db().await;
    set_max_seats(&db, 2).await.unwrap();
    let first_epoch = db.offer_epoch().await.unwrap();
    assert!(matches!(
        db.admit_seat(
            new_seat(24),
            first_epoch,
            crate::facts::PortBase::new(30_000).unwrap()
        )
        .await
        .unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));

    let error = set_max_seats(&db, 0).await.unwrap_err();
    assert!(matches!(
        error,
        crate::db::DbError::SeatLimitBelowActive {
            requested: 0,
            active: 1
        }
    ));
    assert_eq!(db.max_seats().await.unwrap(), Some(2));
    assert_eq!(db.offer_epoch().await.unwrap(), first_epoch);

    set_max_seats(&db, 1).await.unwrap();
    let second_epoch = db.offer_epoch().await.unwrap();
    assert_ne!(second_epoch, first_epoch);
    set_max_seats(&db, 1).await.unwrap();
    assert_eq!(db.offer_epoch().await.unwrap(), second_epoch);
}

#[tokio::test]
async fn terminal_read_snapshot_outcomes_do_not_wait_for_the_sqlite_writer() {
    let (_dir, db) = open_db().await;
    set_max_seats(&db, 2).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();
    let base = crate::facts::PortBase::new(30_000).unwrap();
    assert!(matches!(
        db.admit_seat(new_seat(23), epoch, base).await.unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
    db.set_offered_price(Some(crate::wallet::Msats(1)))
        .await
        .unwrap();

    // Hold the single writer. WAL read snapshots still complete, proving that
    // immutable replay and an already-stale absent quote do not request it.
    let writer = db.begin_write().await.unwrap();
    let existing = tokio::time::timeout(
        Duration::from_secs(2),
        db.admit_seat(new_seat(23), epoch, base),
    )
    .await
    .expect("existing admission should not wait for the writer")
    .unwrap();
    assert!(matches!(existing, SeatAdmissionResult::Existing(_)));

    let stale = tokio::time::timeout(
        Duration::from_secs(2),
        db.admit_seat(new_seat(24), epoch, base),
    )
    .await
    .expect("stale admission should not wait for the writer")
    .unwrap();
    assert!(matches!(stale, SeatAdmissionResult::OfferChanged));
    writer.rollback().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_and_offer_change_share_the_sqlite_writer_order() {
    let (_dir, db) = open_db().await;
    set_max_seats(&db, 2).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();
    let base = crate::facts::PortBase::new(30_000).unwrap();

    let (admission, price) = tokio::join!(
        db.admit_seat(new_seat(25), epoch, base),
        db.set_offered_price(Some(crate::wallet::Msats(1))),
    );
    price.unwrap();
    match admission.unwrap() {
        SeatAdmissionResult::Inserted(_) => {
            assert_eq!(db.list_seats().await.unwrap().len(), 1)
        }
        SeatAdmissionResult::OfferChanged => assert!(db.list_seats().await.unwrap().is_empty()),
        SeatAdmissionResult::Existing(_) | SeatAdmissionResult::SeatGrantUnusable => {
            panic!("the quote was not previously accepted and redeems no grant")
        }
    }
}

#[tokio::test]
async fn seat_identity_cannot_be_updated_deleted_or_replaced() {
    let (_dir, db) = open_db().await;
    let created = crate::test_support::insert_test_seat(&db, new_seat(1)).await;

    for statement in [
        "UPDATE seats SET fi_id = 'attacker' WHERE quote_id = ?",
        "UPDATE seats SET seat_no = 9 WHERE quote_id = ?",
        "DELETE FROM seats WHERE quote_id = ?",
    ] {
        assert!(
            sqlx::query(statement)
                .bind(created.seat_id.as_bytes().as_slice())
                .execute(db.pool())
                .await
                .is_err()
        );
    }

    let replace = sqlx::query(
        "INSERT OR REPLACE INTO seats (quote_id, seat_no, fi_id, plan, federation_size, created_at_ms) \
         SELECT quote_id, seat_no, 'attacker', plan, federation_size, created_at_ms \
         FROM seats WHERE quote_id = ?",
    )
    .bind(created.seat_id.as_bytes().as_slice())
    .execute(db.pool())
    .await;
    assert!(replace.is_err());
    assert_eq!(reload(&db, &created.seat_id).await.facts, created);
}

#[tokio::test]
async fn payment_recovery_material_survives_terminal_outcome() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(7)).await;
    db.record_claim_outcome(&seat.seat_id, crate::wallet::ClaimOutcome::Success)
        .await
        .unwrap();
    let payment = db.payment(&seat.seat_id).await.unwrap().unwrap();
    assert_eq!(payment.evidence, crate::wallet::EcashClaimEvidence::test(7));
    assert_eq!(payment.outcome, Some(crate::wallet::ClaimOutcome::Success));
    assert!(
        sqlx::query("DELETE FROM ecash_claims WHERE quote_id = ?")
            .bind(seat.seat_id.as_bytes().as_slice())
            .execute(db.pool())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn already_spent_claim_outcome_roundtrips() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(8)).await;
    db.record_claim_outcome(&seat.seat_id, crate::wallet::ClaimOutcome::AlreadySpent)
        .await
        .unwrap();

    let payment = db.payment(&seat.seat_id).await.unwrap().unwrap();
    assert_eq!(
        payment.outcome,
        Some(crate::wallet::ClaimOutcome::AlreadySpent)
    );
}

#[tokio::test]
async fn mint_generations_roundtrip_through_cbor_claim_evidence() {
    use fedi_decentralized_service_manifold_guardian::{
        InviteCode, LockedBlindedSignature, LockedIssuanceRequest, LockedIssuanceRequestV2,
    };

    let (_dir, db) = open_db().await;
    let v1 = crate::wallet::EcashClaimEvidence::MintV1 {
        federation_invite: InviteCode("invite-v1".to_owned()),
        module_id: 7,
        quote_nonce: [3; 32],
        issuance: vec![LockedIssuanceRequest {
            amount_msats: u64::MAX,
            blind_nonce: vec![1, 2],
        }],
        signatures: vec![LockedBlindedSignature(vec![3, 4])],
    };
    let v2 = crate::wallet::EcashClaimEvidence::MintV2 {
        federation_invite: InviteCode("invite-v2".to_owned()),
        module_id: 8,
        issuance: vec![LockedIssuanceRequestV2 {
            amount_msats: 42,
            blind_nonce: vec![5, 6],
            tweak: [7; 16],
        }],
        signatures: vec![LockedBlindedSignature(vec![8, 9])],
    };
    for (quote, evidence) in [(3, v1), (4, v2)] {
        let mut seat = new_seat(quote);
        seat.payment = Some(NewPayment {
            evidence: evidence.clone(),
        });
        let seat = crate::test_support::insert_test_seat(&db, seat).await;
        assert_eq!(
            db.payment(&seat.seat_id).await.unwrap().unwrap().evidence,
            evidence
        );
    }
}

#[tokio::test]
async fn schema_separates_payout_settings_from_offer_state_and_has_no_refund_ledger() {
    let (_dir, db) = open_db().await;
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(db.pool())
            .await
            .unwrap();

    assert!(!tables.iter().any(|table| table == "refund_ledger"));
    assert!(tables.iter().any(|table| table == "offer_state"));
    assert!(tables.iter().any(|table| table == "payout_settings"));
    assert!(!tables.iter().any(|table| table == "ecash_claim_notes"));

    let claim_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('ecash_claims')")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(claim_columns.iter().any(|column| column == "evidence"));
    assert!(
        !claim_columns
            .iter()
            .any(|column| column == "mint_generation")
    );

    crate::test_support::insert_test_seat(&db, new_seat(1)).await;
    let evidence_type: String =
        sqlx::query_scalar("SELECT typeof(evidence) FROM ecash_claims LIMIT 1")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(evidence_type, "blob");

    let offer_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('offer_state')")
            .fetch_all(db.pool())
            .await
            .unwrap();
    assert!(!offer_columns.iter().any(|column| column == "destination"));
    assert!(
        !offer_columns
            .iter()
            .any(|column| column == "payout_destination")
    );
}

#[tokio::test]
async fn decommission_write_is_set_once_without_releasing_creation_facts() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(1)).await;

    let at_ms = db.decommission_seat(&seat.seat_id).await.unwrap();
    assert!(db.decommission_seat(&seat.seat_id).await.is_err());

    let loaded = reload(&db, &seat.seat_id).await;
    assert_eq!(loaded.facts, seat);
    assert_eq!(loaded.decommissioned_at_ms, Some(at_ms));
}

#[tokio::test]
async fn active_wallet_samples_survive_restart_without_filling_gaps_or_mixing_seats() {
    let (dir, db) = open_db().await;
    let a = crate::test_support::insert_test_seat(&db, new_seat(1))
        .await
        .seat_id;
    let b = crate::test_support::insert_test_seat(&db, new_seat(2))
        .await
        .seat_id;
    let observed = WindowedFigure {
        value: 0,
        complete: true,
    };
    let partial = WindowedFigure {
        value: 17,
        complete: false,
    };
    for (seat, invite) in [(&a, "a"), (&b, "b")] {
        db.record_formed(seat, &InviteCode(invite.into()))
            .await
            .unwrap();
    }
    db.record_active_wallet_sample(&a, 100, observed)
        .await
        .unwrap();
    db.record_active_wallet_sample(&a, 130, partial)
        .await
        .unwrap();
    assert!(
        db.record_active_wallet_sample(&a, 100, partial)
            .await
            .is_err()
    );
    drop(db);
    let db = Db::open(dir.path()).await.unwrap();
    assert_eq!(
        db.active_wallet_sample(&a, 100).await.unwrap(),
        Some(observed)
    );
    assert_eq!(
        db.active_wallet_sample(&a, 130).await.unwrap(),
        Some(partial)
    );
    assert_eq!(db.active_wallet_sample(&a, 101).await.unwrap(), None);
    assert_eq!(db.active_wallet_sample(&b, 100).await.unwrap(), None);
}

#[tokio::test]
async fn formed_seat_is_set_once_and_immutable() {
    let (_dir, db) = open_db().await;
    let seat = crate::test_support::insert_test_seat(&db, new_seat(1)).await;
    let invite = InviteCode("invite-one".to_owned());

    let formed_at = db.record_formed(&seat.seat_id, &invite).await.unwrap();
    assert_eq!(
        db.record_formed(&seat.seat_id, &invite).await.unwrap(),
        formed_at
    );
    assert!(
        db.record_formed(&seat.seat_id, &InviteCode("invite-two".to_owned()))
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE formed_seats SET federation_invite = 'other' WHERE quote_id = ?")
            .bind(seat.seat_id.as_bytes().as_slice())
            .execute(db.pool())
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM formed_seats WHERE quote_id = ?")
            .bind(seat.seat_id.as_bytes().as_slice())
            .execute(db.pool())
            .await
            .is_err()
    );
    assert_eq!(
        db.formed_federation_invite(&seat.seat_id).await.unwrap(),
        Some(invite)
    );
}

async fn set_max_seats(db: &Db, max_seats: u32) -> Result<bool, DbError> {
    let update = crate::db::SeatsConfigUpdate {
        max_seats: Some(Some(max_seats)),
        ..Default::default()
    };
    db.update_seats_config(update, crate::facts::PortBase::new(30_000).unwrap())
        .await
}

/// Also lifts the unlock limit, which a fresh store starts at 3 seats, so
/// the given limits are the ones that bind.
async fn set_limits(db: &Db, memory: Option<u32>, policy: Option<u32>) -> Result<bool, DbError> {
    let update = crate::db::SeatsConfigUpdate {
        memory_max_seats: memory,
        policy_max_seats: policy,
        unlock_max_seats: Some(u32::MAX),
        ..Default::default()
    };
    db.update_seats_config(update, crate::facts::PortBase::new(30_000).unwrap())
        .await
}

async fn open_db() -> (TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();
    (dir, db)
}

async fn reload(db: &Db, seat_id: &SeatId) -> SeatRecord {
    db.list_seats()
        .await
        .unwrap()
        .into_iter()
        .find(|seat| &seat.facts.seat_id == seat_id)
        .unwrap()
}

#[tokio::test]
async fn memory_limit_that_leaves_a_slot_keeps_open_quotes_valid() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    set_max_seats(&db, 3).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();

    assert!(set_limits(&db, Some(1), None).await.unwrap());
    assert_eq!(db.offer_epoch().await.unwrap(), epoch);
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (
            snapshot.limits.max_seats,
            snapshot.limits.memory_max_seats,
            snapshot.slots
        ),
        (Some(3), 1, 1)
    );
    // Rewriting the same limit is idempotent.
    assert!(!set_limits(&db, Some(1), None).await.unwrap());

    // The open quote takes the one remaining slot, which retires its epoch.
    assert!(matches!(
        db.admit_seat(new_seat(31), epoch, base).await.unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
    assert_ne!(db.offer_epoch().await.unwrap(), epoch);
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 0);
}

#[tokio::test]
async fn memory_limit_that_takes_the_last_slot_refuses_open_quotes() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    set_max_seats(&db, 3).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();

    assert!(set_limits(&db, Some(0), None).await.unwrap());
    let closed_epoch = db.offer_epoch().await.unwrap();
    assert_ne!(closed_epoch, epoch);
    assert!(matches!(
        db.admit_seat(new_seat(32), epoch, base).await.unwrap(),
        SeatAdmissionResult::OfferChanged
    ));

    // Raising the limit again reopens sales without reviving the old epoch,
    // so the refused quote stays refused.
    assert!(set_limits(&db, Some(2), None).await.unwrap());
    assert_eq!(db.offer_epoch().await.unwrap(), closed_epoch);
    assert!(matches!(
        db.admit_seat(new_seat(32), epoch, base).await.unwrap(),
        SeatAdmissionResult::OfferChanged
    ));
    assert!(matches!(
        db.admit_seat(new_seat(33), closed_epoch, base)
            .await
            .unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
}

#[tokio::test]
async fn memory_limit_may_fall_below_active_seats() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    set_max_seats(&db, 2).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();
    assert!(matches!(
        db.admit_seat(new_seat(34), epoch, base).await.unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
    let epoch = db.offer_epoch().await.unwrap();

    // Unlike the operator limit, memory may say the running seat is already
    // too many; that only leaves no free slot.
    assert!(set_limits(&db, Some(0), None).await.unwrap());
    assert_ne!(db.offer_epoch().await.unwrap(), epoch);
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!((snapshot.slots, snapshot.limits.memory_max_seats), (0, 0));
    assert_eq!(db.active_seat_count().await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_limit_and_admission_share_the_sqlite_writer_order() {
    let base = crate::facts::PortBase::new(30_000).unwrap();
    for round in 0..20u8 {
        let (_dir, db) = open_db().await;
        set_max_seats(&db, 2).await.unwrap();
        let epoch = db.offer_epoch().await.unwrap();

        let (admitted, limited) = tokio::join!(
            db.admit_seat(new_seat(40 + round), epoch, base),
            set_limits(&db, Some(0), None),
        );
        limited.unwrap();
        // Either order is fine; neither may leave a current epoch without a
        // slot, which admission would hit as its capacity assertion.
        match admitted.unwrap() {
            SeatAdmissionResult::Inserted(_) | SeatAdmissionResult::OfferChanged => {}
            SeatAdmissionResult::Existing(_) | SeatAdmissionResult::SeatGrantUnusable => {
                panic!("no earlier acceptance exists and no grant is redeemed")
            }
        }
        assert_ne!(db.offer_epoch().await.unwrap(), epoch);
        assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 0);
    }
}

#[tokio::test]
async fn admission_uses_the_lowest_of_operator_memory_and_policy_limits() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    set_max_seats(&db, 5).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();

    set_limits(&db, None, Some(3)).await.unwrap();
    set_limits(&db, Some(4), None).await.unwrap();
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 3);
    set_limits(&db, Some(2), None).await.unwrap();
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 2);
    // Raising one limit does not lift another: policy now binds at 3, but
    // memory still holds it to 2.
    set_limits(&db, None, Some(12)).await.unwrap();
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 2);
    // None of those writes emptied the offer, so open quotes stayed valid.
    assert_eq!(db.offer_epoch().await.unwrap(), epoch);

    // The policy limit takes the last slot: that write alone rotates.
    set_limits(&db, None, Some(0)).await.unwrap();
    assert_ne!(db.offer_epoch().await.unwrap(), epoch);
    assert!(matches!(
        db.admit_seat(new_seat(60), epoch, base).await.unwrap(),
        SeatAdmissionResult::OfferChanged
    ));
    // The operator's own value is untouched by either runtime limit.
    assert_eq!(db.max_seats().await.unwrap(), Some(5));
}

fn gb(gb: u32) -> Option<std::num::NonZeroU32> {
    std::num::NonZeroU32::new(gb)
}

fn budget(gb: u32) -> Option<MonthlyDataBudget> {
    Some(MonthlyDataBudget::Gb(
        std::num::NonZeroU32::new(gb).unwrap(),
    ))
}

async fn set_data(
    db: &Db,
    budget: Option<MonthlyDataBudget>,
    per_seat: Option<std::num::NonZeroU32>,
) -> Result<bool, DbError> {
    let update = crate::db::SeatsConfigUpdate {
        monthly_data_budget: budget,
        policy_seat_monthly_data_gb: per_seat,
        ..Default::default()
    };
    db.update_seats_config(update, crate::facts::PortBase::new(30_000).unwrap())
        .await
}

#[tokio::test]
async fn data_budget_limits_seats_to_whole_seats_it_covers() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    set_max_seats(&db, 20).await.unwrap();
    set_limits(&db, Some(20), Some(20)).await.unwrap();

    // An operator who has not answered sets no limit.
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (
            snapshot.limits.monthly_data_budget,
            snapshot.limits.policy_seat_monthly_data_gb,
            snapshot.slots
        ),
        (MonthlyDataBudget::NotSet, gb(65).unwrap(), 20)
    );

    // Before any publication the default 65 GB a seat applies: 180 / 65 is
    // 2.77, so two whole seats.
    set_data(&db, budget(180), None).await.unwrap();
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (snapshot.limits.data_max_seats(), snapshot.slots),
        (Some(2), 2)
    );

    // A published 60 GB replaces it: 180 / 60 is exactly 3.
    set_data(&db, None, gb(60)).await.unwrap();
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (snapshot.limits.data_max_seats(), snapshot.slots),
        (Some(3), 3)
    );

    // An operator saying the internet has no cap lifts the limit, while the
    // figure stays.
    set_data(&db, Some(MonthlyDataBudget::Unlimited), None)
        .await
        .unwrap();
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (
            snapshot.limits.monthly_data_budget,
            snapshot.limits.data_max_seats(),
            snapshot.limits.policy_seat_monthly_data_gb,
            snapshot.slots
        ),
        (MonthlyDataBudget::Unlimited, None, gb(60).unwrap(), 20)
    );
}

#[tokio::test]
async fn data_limit_below_active_seats_only_stops_new_sales() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    set_max_seats(&db, 20).await.unwrap();
    set_limits(&db, Some(20), Some(20)).await.unwrap();
    for n in 0..3 {
        let epoch = db.offer_epoch().await.unwrap();
        assert!(matches!(
            db.admit_seat(new_seat(70 + n), epoch, base).await.unwrap(),
            SeatAdmissionResult::Inserted(_)
        ));
    }

    // 100 GB covers one 60 GB seat; three run, and all three keep running.
    set_data(&db, budget(100), gb(60)).await.unwrap();
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (snapshot.limits.data_max_seats(), snapshot.slots),
        (Some(1), 0)
    );
    assert_eq!(db.active_seat_count().await.unwrap(), 3);
}

#[tokio::test]
async fn operator_data_changes_rotate_only_when_the_seats_they_cover_change() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    set_max_seats(&db, 20).await.unwrap();
    set_limits(&db, Some(20), Some(20)).await.unwrap();
    let epoch = db.offer_epoch().await.unwrap();

    // Answering "no cap" stores the answer but sells the same offer: no
    // limit before or after.
    assert!(
        set_data(&db, Some(MonthlyDataBudget::Unlimited), None)
            .await
            .unwrap()
    );
    assert_eq!(db.offer_epoch().await.unwrap(), epoch);

    // 130 GB at the default 65 GB a seat covers 2 seats: a new limit.
    assert!(set_data(&db, budget(130), None).await.unwrap());
    let two_seats = db.offer_epoch().await.unwrap();
    assert_ne!(two_seats, epoch);
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 2);

    // 140 GB still covers 2 seats (2.15), so open quotes stay valid, even
    // though the stored answer changed.
    assert!(set_data(&db, budget(140), None).await.unwrap());
    assert_eq!(db.offer_epoch().await.unwrap(), two_seats);
    assert!(set_data(&db, budget(130), None).await.unwrap());
    assert_eq!(db.offer_epoch().await.unwrap(), two_seats);

    // 195 GB covers 3 seats: the operator changed what is on offer, so it
    // rotates even with free slots before and after.
    assert!(set_data(&db, budget(195), None).await.unwrap());
    let three_seats = db.offer_epoch().await.unwrap();
    assert_ne!(three_seats, two_seats);
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 3);
    assert!(!set_data(&db, budget(195), None).await.unwrap());
    assert_eq!(db.offer_epoch().await.unwrap(), three_seats);

    // A published figure is a runtime limit: one that leaves a slot keeps
    // open quotes valid (195 / 97 is 2 seats) ...
    assert!(set_data(&db, None, gb(97)).await.unwrap());
    assert_eq!(db.offer_epoch().await.unwrap(), three_seats);
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 2);

    // ... and one that takes the last slot refuses them.
    assert!(set_data(&db, None, gb(196)).await.unwrap());
    assert_ne!(db.offer_epoch().await.unwrap(), three_seats);
    assert!(matches!(
        db.admit_seat(new_seat(80), three_seats, base)
            .await
            .unwrap(),
        SeatAdmissionResult::OfferChanged
    ));
}

#[tokio::test]
async fn admission_also_stops_at_the_disk_limit_and_only_while_it_is_set() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    let disk = |limit| crate::db::SeatsConfigUpdate {
        disk_max_seats: Some(limit),
        ..Default::default()
    };
    set_max_seats(&db, 5).await.unwrap();
    set_limits(&db, None, None).await.unwrap();
    // A fresh store has no disk limit, so memory's first value of 4 binds.
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!((snapshot.limits.disk_max_seats, snapshot.slots), (None, 4));

    // A disk limit below every other one binds, and one that takes the last
    // slot retires the epoch quoted under the old limits.
    let epoch = db.offer_epoch().await.unwrap();
    assert!(db.update_seats_config(disk(Some(3)), base).await.unwrap());
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (snapshot.limits.disk_max_seats, snapshot.slots),
        (Some(3), 3)
    );
    assert_eq!(db.offer_epoch().await.unwrap(), epoch);
    assert!(db.update_seats_config(disk(Some(0)), base).await.unwrap());
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 0);
    assert_ne!(db.offer_epoch().await.unwrap(), epoch);

    // Without a measurement there is no disk limit; memory binds again.
    assert!(db.update_seats_config(disk(None), base).await.unwrap());
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!((snapshot.limits.disk_max_seats, snapshot.slots), (None, 4));
}

/// The unlock limit binds like the other runtime limits: only while it is
/// the lowest, rotating the epoch only when it takes the last slot, and
/// below the active seats it stops new sales without touching a seat.
#[tokio::test]
async fn admission_also_stops_at_the_unlock_limit() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    let unlock = |limit| crate::db::SeatsConfigUpdate {
        unlock_max_seats: Some(limit),
        ..Default::default()
    };
    set_max_seats(&db, 20).await.unwrap();
    // A fresh store has unlocked 3 seats, below memory's first value of 4.
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!((snapshot.limits.unlock_max_seats, snapshot.slots), (3, 3));

    // A lower runtime limit still wins over it.
    assert!(db.update_seats_config(disk_limit(2), base).await.unwrap());
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 2);
    assert!(
        db.update_seats_config(
            crate::db::SeatsConfigUpdate {
                disk_max_seats: Some(None),
                ..Default::default()
            },
            base
        )
        .await
        .unwrap()
    );

    // A week's unlock above the others lets memory bind again, and keeps
    // open quotes valid.
    let epoch = db.offer_epoch().await.unwrap();
    assert!(db.update_seats_config(unlock(6), base).await.unwrap());
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 4);
    assert_eq!(db.offer_epoch().await.unwrap(), epoch);

    for n in 0..2 {
        let epoch = db.offer_epoch().await.unwrap();
        assert!(matches!(
            db.admit_seat(new_seat(90 + n), epoch, base).await.unwrap(),
            SeatAdmissionResult::Inserted(_)
        ));
    }
    // A publication that lowers the start to the 2 running seats takes the
    // last slot and retires the epoch ...
    let epoch = db.offer_epoch().await.unwrap();
    assert!(db.update_seats_config(unlock(2), base).await.unwrap());
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 0);
    assert_ne!(db.offer_epoch().await.unwrap(), epoch);
    assert!(matches!(
        db.admit_seat(new_seat(95), epoch, base).await.unwrap(),
        SeatAdmissionResult::OfferChanged
    ));
    // ... and one below them stops sales but runs both.
    assert!(db.update_seats_config(unlock(0), base).await.unwrap());
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 0);
    assert_eq!(db.active_seat_count().await.unwrap(), 2);
}

fn disk_limit(limit: u32) -> crate::db::SeatsConfigUpdate {
    crate::db::SeatsConfigUpdate {
        disk_max_seats: Some(Some(limit)),
        ..Default::default()
    }
}

#[tokio::test]
async fn admission_also_stops_at_the_cpu_limit_and_only_while_it_is_set() {
    let (_dir, db) = open_db().await;
    let base = crate::facts::PortBase::new(30_000).unwrap();
    let cpu = |limit| crate::db::SeatsConfigUpdate {
        cpu_max_seats: Some(limit),
        ..Default::default()
    };
    set_max_seats(&db, 5).await.unwrap();
    set_limits(&db, None, None).await.unwrap();
    // A fresh store has no CPU limit and no measurement.
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (snapshot.limits.cpu_max_seats, snapshot.cpu_capacity),
        (None, None)
    );
    // Memory's first value of 4 binds below the operator's 5.
    assert_eq!(snapshot.slots, 4);

    assert!(db.update_seats_config(cpu(Some(2)), base).await.unwrap());
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!(
        (snapshot.limits.cpu_max_seats, snapshot.slots),
        (Some(2), 2)
    );
    assert!(!db.update_seats_config(cpu(Some(2)), base).await.unwrap());

    // Admission counts the CPU limit too: the second seat takes the last
    // slot under it, which retires the epoch it was quoted under.
    let epoch = db.offer_epoch().await.unwrap();
    assert!(matches!(
        db.admit_seat(new_seat(70), epoch, base).await.unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
    let epoch = db.offer_epoch().await.unwrap();
    assert!(matches!(
        db.admit_seat(new_seat(71), epoch, base).await.unwrap(),
        SeatAdmissionResult::Inserted(_)
    ));
    assert_ne!(db.offer_epoch().await.unwrap(), epoch);
    assert_eq!(db.offer_snapshot(base).await.unwrap().slots, 0);

    // A publication without a CPU budget removes the limit; memory binds again.
    assert!(db.update_seats_config(cpu(None), base).await.unwrap());
    let snapshot = db.offer_snapshot(base).await.unwrap();
    assert_eq!((snapshot.limits.cpu_max_seats, snapshot.slots), (None, 2));
}

#[tokio::test]
async fn readiness_changes_rotate_and_repeats_do_not() {
    let (_dir, db) = open_db().await;
    set_max_seats(&db, 2).await.unwrap();
    let ready = |ready| crate::db::SeatsConfigUpdate {
        ready_for_new_seats: Some(ready),
        ..Default::default()
    };
    let base = crate::facts::PortBase::new(30_000).unwrap();
    let initial = db.offer_snapshot(base).await.unwrap().ready_for_new_seats;
    let epoch = db.offer_epoch().await.unwrap();
    assert!(!db.update_seats_config(ready(initial), base).await.unwrap());
    assert_eq!(db.offer_epoch().await.unwrap(), epoch);
    assert!(db.update_seats_config(ready(!initial), base).await.unwrap());
    assert_ne!(db.offer_epoch().await.unwrap(), epoch);
    assert_eq!(
        db.offer_snapshot(base).await.unwrap().ready_for_new_seats,
        !initial
    );
}
