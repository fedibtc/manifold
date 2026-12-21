use super::*;

#[tokio::test]
async fn pre_origin_identities_migrate_to_restored() {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::raw_sql(
        "CREATE TABLE identity (\
             id INTEGER PRIMARY KEY NOT NULL CHECK (id = 1), \
             mnemonic TEXT NOT NULL, \
             created_at_ms INTEGER NOT NULL\
         ); \
         INSERT INTO identity (id, mnemonic, created_at_ms) VALUES (1, 'old', 0);",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::raw_sql(include_str!("../migrations/0002_wallet_origin.sql"))
        .execute(&pool)
        .await
        .unwrap();

    let origin: String = sqlx::query_scalar("SELECT wallet_origin FROM identity WHERE id = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(origin, "restored");
}

#[tokio::test]
async fn telemetry_generation_exhaustion_preserves_the_last_durable_value() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();
    sqlx::query("UPDATE telemetry_capability SET generation = ? WHERE id = 1")
        .bind(i64::MAX)
        .execute(db.pool())
        .await
        .unwrap();

    assert!(matches!(
        db.rotate_telemetry_capability_generation().await,
        Err(DbError::TelemetryGenerationExhausted)
    ));
    assert_eq!(
        db.telemetry_capability_generation().await.unwrap(),
        i64::MAX as u64,
        "a refused rotation must not corrupt or wrap durable state"
    );
}

#[tokio::test]
async fn a_data_root_is_bound_to_its_first_manifold_environment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let db = Db::open(&path).await.unwrap();

    db.bind_manifold_environment(ManifoldEnvironment::Development)
        .await
        .unwrap();
    db.bind_manifold_environment(ManifoldEnvironment::Development)
        .await
        .unwrap();
    sqlx::query("UPDATE manifold_environment SET environment = 'production' WHERE id = 1")
        .execute(db.pool())
        .await
        .expect_err("the durable environment binding is immutable");
    sqlx::query("DELETE FROM manifold_environment WHERE id = 1")
        .execute(db.pool())
        .await
        .expect_err("the durable environment binding cannot be removed");
    let mut connection = db.pool().acquire().await.unwrap();
    sqlx::query("PRAGMA recursive_triggers = OFF")
        .execute(&mut *connection)
        .await
        .unwrap();
    sqlx::query(
        "INSERT OR REPLACE INTO manifold_environment (id, environment) \
         VALUES (1, 'production')",
    )
    .execute(&mut *connection)
    .await
    .expect_err("replacement cannot bypass binding immutability");
    drop(connection);
    assert!(matches!(
        db.bind_manifold_environment(ManifoldEnvironment::Production)
            .await,
        Err(DbError::ManifoldEnvironmentMismatch {
            bound,
            selected: ManifoldEnvironment::Production,
        }) if bound == "development"
    ));

    drop(db);
    let reopened = Db::open(&path).await.unwrap();
    assert!(matches!(
        reopened
            .bind_manifold_environment(ManifoldEnvironment::Staging)
            .await,
        Err(DbError::ManifoldEnvironmentMismatch {
            bound,
            selected: ManifoldEnvironment::Staging,
        }) if bound == "development"
    ));
}

#[tokio::test]
async fn a_second_database_open_on_the_same_data_root_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let _first = Db::open(&path).await.unwrap();
    let error = Db::open(&path).await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("another Manifold Fedimint Guardian instance already runs"),
        "unexpected second-open error: {error:#}"
    );
}

#[tokio::test]
async fn holder_authorization_keeps_only_the_newest_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let db = Db::open(&path).await.unwrap();

    // A different credential or holder replaces the retained one when newer.
    db.replace_holder_authorization_event(10, "first", 100)
        .await
        .unwrap();
    db.replace_holder_authorization_event(20, "second", 100)
        .await
        .unwrap();
    // Equal or older statements cannot roll it back.
    db.replace_holder_authorization_event(20, "equal", 100)
        .await
        .unwrap();
    db.replace_holder_authorization_event(15, "older", 100)
        .await
        .unwrap();

    drop(db);
    let reopened = Db::open(&path).await.unwrap();
    assert_eq!(
        reopened.holder_authorization_event_json(100).await.unwrap(),
        Some("second".to_owned())
    );
}

#[tokio::test]
async fn holder_authorization_future_rows_fail_closed_and_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let db = Db::open(&path).await.unwrap();

    let err = db
        .replace_holder_authorization_event(101, "future", 100)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        DbError::HolderAuthorizationIssuedAtTooFarFuture
    ));
    assert_eq!(db.holder_authorization_event_json(100).await.unwrap(), None);

    sqlx::query(
        "INSERT INTO holder_authorization (id, authorization_issued_at, event_json) \
         VALUES (1, ?, ?)",
    )
    .bind(u64::MAX.to_be_bytes().to_vec())
    .bind("pinned-future")
    .execute(db.pool())
    .await
    .unwrap();
    drop(db);

    let reopened = Db::open(&path).await.unwrap();
    // A future-dated row must not block a legitimate replacement.
    reopened
        .replace_holder_authorization_event(50, "legitimate", 100)
        .await
        .unwrap();
    assert_eq!(
        reopened.holder_authorization_event_json(100).await.unwrap(),
        Some("legitimate".to_owned())
    );
}

#[tokio::test]
async fn per_credential_holder_authorizations_migrate_to_the_newest() {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::raw_sql(
        "CREATE TABLE holder_authorization_events (\
             credential_digest BLOB PRIMARY KEY NOT NULL, \
             authorization_issued_at BLOB NOT NULL, \
             event_json TEXT NOT NULL\
         );",
    )
    .execute(&pool)
    .await
    .unwrap();
    // The newest in-bound row (within the one-hour future skew) is neither the
    // first row nor the lowest or highest digest; a row two hours ahead is not.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for (digest, issued_at, event) in [
        (2u8, 0x0100u64, "middle"),
        (1, now + 1800, "newest"),
        (0, 0x00ff, "older"),
        (3, now + 7200, "future"),
    ] {
        sqlx::query("INSERT INTO holder_authorization_events VALUES (?, ?, ?)")
            .bind(vec![digest; 32])
            .bind(issued_at.to_be_bytes().to_vec())
            .bind(event)
            .execute(&pool)
            .await
            .unwrap();
    }

    sqlx::raw_sql(include_str!(
        "../migrations/0005_single_holder_authorization.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();

    let retained: Vec<String> = sqlx::query_scalar("SELECT event_json FROM holder_authorization")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(retained, vec!["newest"]);
    let legacy: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM holder_authorization_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(legacy, 4, "unadopted authorizations remain recoverable");
}

#[tokio::test]
async fn operator_settings_round_trip_with_friendly_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();

    // A fresh MG sells nothing until its operator says what it sells.
    assert_eq!(stored_price_msats(&db).await, None);
    assert_eq!(db.payout_destination().await.unwrap(), None);

    db.set_payout_destination(Some("operator@example.com"))
        .await
        .unwrap();
    assert_eq!(
        db.payout_destination().await.unwrap().as_deref(),
        Some("operator@example.com")
    );
    db.set_payout_destination(None).await.unwrap();
    assert_eq!(db.payout_destination().await.unwrap(), None);

    let price = Msats(10_000_000);
    let initial_epoch = db.offer_epoch().await.unwrap();
    let plans_epoch = db.set_offered_price(Some(price)).await.unwrap();
    assert_ne!(plans_epoch, initial_epoch);
    assert_eq!(
        db.set_offered_price(Some(price)).await.unwrap(),
        plans_epoch
    );
    assert_eq!(stored_price_msats(&db).await, Some(price.0 as i64));
}

#[tokio::test]
async fn setup_payment_policy_replacement_bumps_the_epoch_only_on_removal() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();
    let snapshot = |db: &Db| {
        let db = db.clone();
        async move {
            db.offer_snapshot(crate::facts::PortBase::new(30_000).unwrap())
                .await
                .unwrap()
                .offer
        }
    };

    // A fresh MG retains no publication and accepts no payment federation.
    assert_eq!(db.setup_payment_event_json().await.unwrap(), None);
    assert!(snapshot(&db).await.settings.payment_federations.is_empty());
    let initial_epoch = db.offer_epoch().await.unwrap();

    // Additions retain the event without invalidating outstanding quotes.
    db.replace_setup_payment_policy(r#"{"event":1}"#, &[FederationId("fed1".to_owned())])
        .await
        .unwrap();
    assert_eq!(
        db.setup_payment_event_json().await.unwrap().as_deref(),
        Some(r#"{"event":1}"#)
    );
    db.replace_setup_payment_policy(
        r#"{"event":2}"#,
        &[
            FederationId("fed1".to_owned()),
            FederationId("fed2".to_owned()),
        ],
    )
    .await
    .unwrap();
    let offer = snapshot(&db).await;
    assert_eq!(
        offer.settings.payment_federations,
        vec![
            FederationId("fed1".to_owned()),
            FederationId("fed2".to_owned()),
        ]
    );
    assert_eq!(offer.epoch, initial_epoch);

    // A removal draws a fresh epoch in the same commit, refusing (and
    // refunding) every quote minted while the member was accepted.
    db.replace_setup_payment_policy(r#"{"event":3}"#, &[FederationId("fed2".to_owned())])
        .await
        .unwrap();
    let removal_epoch = db.offer_epoch().await.unwrap();
    assert_ne!(removal_epoch, initial_epoch);
    assert_eq!(
        snapshot(&db).await.settings.payment_federations,
        vec![FederationId("fed2".to_owned())]
    );

    // Re-admitting the identical membership is idempotent for the epoch.
    db.replace_setup_payment_policy(r#"{"event":3}"#, &[FederationId("fed2".to_owned())])
        .await
        .unwrap();
    assert_eq!(db.offer_epoch().await.unwrap(), removal_epoch);

    // An empty set stops all new paid setup and is itself a removal.
    db.replace_setup_payment_policy(r#"{"event":4}"#, &[])
        .await
        .unwrap();
    assert_ne!(db.offer_epoch().await.unwrap(), removal_epoch);
    assert!(snapshot(&db).await.settings.payment_federations.is_empty());
}

/// The identity is written once, by onboarding, and never by an open: a
/// daemon that finds no identity has not been onboarded, and a second install
/// fails on the primary key rather than re-keying a fleet.
#[tokio::test]
async fn an_identity_is_installed_once_and_never_created_by_opening() {
    let temp = tempfile::TempDir::new().unwrap();
    let db = Db::open(temp.path()).await.unwrap();
    assert!(db.load_identity().await.unwrap().is_none());

    let identity = RootMnemonic::generate().unwrap();
    db.install_identity(&identity).await.unwrap();
    assert_eq!(
        db.load_identity().await.unwrap().unwrap().phrase(),
        identity.phrase()
    );
    assert!(
        db.install_identity(&RootMnemonic::generate().unwrap())
            .await
            .is_err()
    );
    assert_eq!(
        db.load_identity().await.unwrap().unwrap().phrase(),
        identity.phrase()
    );
}

#[tokio::test]
async fn onboarding_progress_is_durable_and_ordered() {
    let temp = tempfile::TempDir::new().unwrap();
    let path = temp.path().to_owned();
    let db = Db::open(&path).await.unwrap();
    assert_eq!(
        db.onboarding_stage().await.unwrap(),
        crate::db::OnboardingStage::Identity
    );

    db.install_identity(&RootMnemonic::generate().unwrap())
        .await
        .unwrap();
    db.replace_holder_authorization_event(1, "event", 100)
        .await
        .unwrap();
    assert_eq!(
        db.onboarding_stage().await.unwrap(),
        crate::db::OnboardingStage::InitialOffer
    );
    db.configure_initial_offer(
        Some(Msats(12)),
        Some(3),
        fedi_decentralized_service_manifold_guardian::MonthlyDataBudget::Unlimited,
    )
    .await
    .unwrap();
    drop(db);

    let reopened = Db::open(&path).await.unwrap();
    assert_eq!(
        reopened.onboarding_stage().await.unwrap(),
        crate::db::OnboardingStage::Complete
    );
    assert_eq!(reopened.max_seats().await.unwrap(), Some(3));
    // Stored as the payable price (128 msat grid).
    assert_eq!(stored_price_msats(&reopened).await, Some(128));
}

/// The database stores the offer as a price; the wire states it as plans.
/// `QuoteSettings::plans` is the one place that correspondence lives, so an
/// offer can only ever be the one plan this daemon serves.
#[test]
fn the_stored_price_is_advertised_as_the_one_plan_this_daemon_serves() {
    let settings = |price| QuoteSettings {
        price,
        payment_federations: vec![],
    };
    assert_eq!(settings(None).plans(), vec![]);
    for price_msats in [0, 10_000_000] {
        assert_eq!(
            settings(Some(Msats(price_msats))).plans(),
            vec![Plan::InfiniteBestEffort { price_msats }],
        );
    }
}

/// A mint-v2 payer funds a quote only in notes of 128 msat and up, so an
/// operator's round sat price such as 2,100 sat could never be paid from a
/// mint-v2 federation. Every setter stores the next price it can fund.
#[tokio::test]
async fn price_setters_store_the_next_payable_price() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();
    for (price, stored) in [
        (2_100_000, 2_100_096),
        (2_000_000, 2_000_000),
        (1, 128),
        (0, 0),
    ] {
        db.set_offered_price(Some(Msats(price))).await.unwrap();
        assert_eq!(stored_price_msats(&db).await, Some(stored), "{price}");
    }
    assert!(matches!(
        db.set_offered_price(Some(Msats(u64::MAX))).await,
        Err(DbError::PriceOutOfRange { .. })
    ));
}

/// Prices stored before setters rounded are rounded once by migration 0011;
/// on-grid and absent prices, and their quotes' epoch, are kept.
#[tokio::test]
async fn migration_rounds_a_stored_unpayable_price_up_to_the_payable_grid() {
    for (stored, migrated) in [
        (Some(2_100_000), Some(2_100_096)),
        (Some(1), Some(128)),
        (Some(127), Some(128)),
        (Some(129), Some(256)),
        (Some(2_000_000), Some(2_000_000)),
        (Some(128), Some(128)),
        (Some(0), Some(0)),
        (None, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).await.unwrap();
        sqlx::query("UPDATE offer_state SET price_msats = ? WHERE id = 1")
            .bind(stored)
            .execute(&db.pool)
            .await
            .unwrap();
        let epoch: Vec<u8> = sqlx::query_scalar("SELECT offer_epoch FROM offer_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!("../migrations/0011_payable_price.sql"))
            .execute(&db.pool)
            .await
            .unwrap();

        assert_eq!(stored_price_msats(&db).await, migrated, "{stored:?}");
        let after: Vec<u8> = sqlx::query_scalar("SELECT offer_epoch FROM offer_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(after != epoch, stored != migrated, "{stored:?} epoch");
    }
}

/// The stored offer read straight out of the row, so the round-trip test does
/// not depend on a reader that production has no use for.
async fn stored_price_msats(db: &Db) -> Option<i64> {
    sqlx::query_scalar::<_, Option<i64>>("SELECT price_msats FROM offer_state WHERE id = 1")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

/// The data columns arrive empty, so the upgrade moves no limit and keeps
/// open quotes valid.
#[tokio::test]
async fn data_budget_migration_is_additive() {
    let dir = tempfile::tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("mg.sqlite"))
        .create_if_missing(true);
    let pool = SqlitePool::connect_with(options).await.unwrap();
    for migration in [
        include_str!("../migrations/0001_initial.sql"),
        include_str!("../migrations/0002_wallet_origin.sql"),
        include_str!("../migrations/0003_payout_destination_cap.sql"),
        include_str!("../migrations/0004_dkg_inputs.sql"),
        include_str!("../migrations/0005_single_holder_authorization.sql"),
        include_str!("../migrations/0006_seat_readiness.sql"),
        include_str!("../migrations/0007_support_chat.sql"),
        include_str!("../migrations/0008_runtime_seat_limits.sql"),
        include_str!("../migrations/0009_uptime.sql"),
        include_str!("../migrations/0010_guardian_transfers.sql"),
        include_str!("../migrations/0011_payable_price.sql"),
        include_str!("../migrations/0012_guardian_link.sql"),
        include_str!("../migrations/0013_host_pressure.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    sqlx::query(
        "UPDATE offer_state SET max_seats = 3, price_msats = 1280, memory_max_seats = 7 \
         WHERE id = 1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let read = "SELECT offer_epoch, price_msats, max_seats, memory_max_seats, policy_max_seats \
                FROM offer_state WHERE id = 1";
    let before: (Vec<u8>, Option<i64>, Option<i64>, i64, i64) =
        sqlx::query_as(read).fetch_one(&pool).await.unwrap();

    sqlx::raw_sql(include_str!("../migrations/0014_monthly_data_budget.sql"))
        .execute(&pool)
        .await
        .unwrap();

    let after: (Vec<u8>, Option<i64>, Option<i64>, i64, i64) =
        sqlx::query_as(read).fetch_one(&pool).await.unwrap();
    assert_eq!(after, before);
    // An MG from before the question has not answered it.
    let data: (String, i64) = sqlx::query_as(
        "SELECT monthly_data_budget, policy_seat_monthly_data_gb FROM offer_state WHERE id = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // ... and the data per seat starts at the publication's default.
    assert_eq!(data, ("not_set".to_owned(), 65));
    // The column holds exactly the tokens `MonthlyDataBudget` parses.
    for (token, stored) in [
        ("unlimited", true),
        ("1", true),
        ("4294967295", true),
        ("0", false),
        ("0179", false),
        ("4294967296", false),
        ("-1", false),
        ("1.5", false),
        ("none", false),
        ("", false),
    ] {
        let result = sqlx::query("UPDATE offer_state SET monthly_data_budget = ? WHERE id = 1")
            .bind(token)
            .execute(&pool)
            .await;
        assert_eq!(result.is_ok(), stored, "{token:?}");
        assert_eq!(
            token
                .parse::<fedi_decentralized_service_manifold_guardian::MonthlyDataBudget>()
                .is_ok(),
            stored,
            "{token:?}"
        );
    }
}

#[tokio::test]
async fn recommended_seat_limits_migrate_to_automatic() {
    for (stored, expected, kept) in [
        (0, Some(0), None),
        (1, None, Some(1)),
        (8, None, Some(8)),
        (9, Some(9), None),
        (11, Some(11), None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mg.sqlite");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        for migration in [
            include_str!("../migrations/0001_initial.sql"),
            include_str!("../migrations/0006_seat_readiness.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        sqlx::query(
            "UPDATE offer_state SET max_seats = ?, price_msats = 7, updated_at_ms = 9, \
             ready_for_new_seats = 1 WHERE id = 1",
        )
        .bind(stored)
        .execute(&pool)
        .await
        .unwrap();
        let epoch: Vec<u8> = sqlx::query_scalar("SELECT offer_epoch FROM offer_state")
            .fetch_one(&pool)
            .await
            .unwrap();

        sqlx::raw_sql(include_str!("../migrations/0008_runtime_seat_limits.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let limits: (Option<i64>, Option<i64>, i64, i64) = sqlx::query_as(
            "SELECT max_seats, pre_automatic_max_seats, memory_max_seats, policy_max_seats \
             FROM offer_state WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(limits, (expected, kept, 4, 12), "stored max_seats {stored}");
        let kept_columns: (Option<i64>, Option<i64>, bool) = sqlx::query_as(
            "SELECT price_msats, updated_at_ms, ready_for_new_seats FROM offer_state WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept_columns, (Some(7), Some(9), true));
        let migrated: Vec<u8> = sqlx::query_scalar("SELECT offer_epoch FROM offer_state")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_ne!(
            migrated, epoch,
            "quotes from before the upgrade are refused"
        );
    }
}

/// Migration 0020 rebuilds `payout_jobs`: every existing job survives as a
/// Lightning job with its destination, link, and cap, and the rebuilt table
/// keeps refusing identity changes, operation replacement, and deletion.
#[tokio::test]
async fn ecash_payout_migration_keeps_existing_lightning_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("mg.sqlite"))
        .create_if_missing(true);
    let pool = SqlitePool::connect_with(options).await.unwrap();
    for migration in [
        include_str!("../migrations/0001_initial.sql"),
        include_str!("../migrations/0002_wallet_origin.sql"),
        include_str!("../migrations/0003_payout_destination_cap.sql"),
        include_str!("../migrations/0004_dkg_inputs.sql"),
        include_str!("../migrations/0005_single_holder_authorization.sql"),
        include_str!("../migrations/0006_seat_readiness.sql"),
        include_str!("../migrations/0007_support_chat.sql"),
        include_str!("../migrations/0008_runtime_seat_limits.sql"),
        include_str!("../migrations/0009_uptime.sql"),
        include_str!("../migrations/0010_guardian_transfers.sql"),
        include_str!("../migrations/0011_payable_price.sql"),
        include_str!("../migrations/0012_guardian_link.sql"),
        include_str!("../migrations/0013_host_pressure.sql"),
        include_str!("../migrations/0014_monthly_data_budget.sql"),
        include_str!("../migrations/0015_cpu_capacity.sql"),
        include_str!("../migrations/0016_disk_seat_limit.sql"),
        include_str!("../migrations/0017_feature_cache.sql"),
        include_str!("../migrations/0018_active_wallet_samples.sql"),
        include_str!("../migrations/0019_ordering_latency.sql"),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    let operation = "ab".repeat(32);
    sqlx::query(
        "INSERT INTO payout_jobs (request_id, scope_kind, federation_id, destination, created_at_ms) \
         VALUES ('pending', 'payment_federation', 'fed', 'first@example.com', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payout_jobs (request_id, scope_kind, federation_id, seat_id, invite_code, \
         destination, operation_id, amount_msat, created_at_ms, committed_at_ms, \
         cap_maximum_msat, cap_remaining_msat) \
         VALUES ('linked', 'guardian_fee', 'fed', 'seat', 'invite', 'second@example.com', ?, 42, \
         2, 3, 42, 58)",
    )
    .bind(&operation)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::raw_sql(include_str!("../migrations/0020_ecash_payouts.sql"))
        .execute(&pool)
        .await
        .unwrap();

    type Job = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    );
    let jobs: Vec<Job> = sqlx::query_as(
        "SELECT request_id, method, destination, operation_id, amount_msat, \
         cap_maximum_msat, cap_remaining_msat, confirmed_at_ms \
         FROM payout_jobs ORDER BY request_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        jobs,
        vec![
            (
                "linked".into(),
                "lightning".into(),
                Some("second@example.com".into()),
                Some(operation.clone()),
                Some(42),
                Some(42),
                Some(58),
                None,
            ),
            (
                "pending".into(),
                "lightning".into(),
                Some("first@example.com".into()),
                None,
                None,
                None,
                None,
                None,
            ),
        ]
    );
    for refused in [
        "UPDATE payout_jobs SET destination = 'other@example.com' WHERE request_id = 'pending'",
        "UPDATE payout_jobs SET method = 'ecash', destination = NULL WHERE request_id = 'pending'",
        "UPDATE payout_jobs SET operation_id = NULL, amount_msat = NULL, committed_at_ms = NULL \
         WHERE request_id = 'linked'",
        "UPDATE payout_jobs SET confirmed_at_ms = 4 WHERE request_id = 'linked'",
        "DELETE FROM payout_jobs WHERE request_id = 'pending'",
    ] {
        assert!(
            sqlx::query(refused).execute(&pool).await.is_err(),
            "{refused}"
        );
    }
}

/// Revoking is decided at the writer: an unknown or used grant is refused,
/// and repeating a revocation succeeds.
#[tokio::test]
async fn seat_grant_revocation_outcomes() {
    use fedi_decentralized_service_manifold_guardian::{
        FaId, FederationSize, Plan, QuoteId, SeatGrantNonce,
    };

    let temp = tempfile::TempDir::new().unwrap();
    let db = Db::open(temp.path()).await.unwrap();
    let nonce = |byte| SeatGrantNonce::from_bytes([byte; 32]);
    for byte in [1, 2, 3] {
        db.insert_seat_grant(&nonce(byte), b"{}", &[0; 64])
            .await
            .unwrap();
    }
    let seat_id = SeatId::from(QuoteId([9; 32]));
    crate::test_support::insert_test_seat(
        &db,
        NewSeat {
            seat_id: seat_id.clone(),
            fa_id: FaId(
                secp256k1::Keypair::from_seckey_slice(secp256k1::SECP256K1, &[7; 32])
                    .unwrap()
                    .x_only_public_key()
                    .0,
            ),
            plan: Plan::InfiniteBestEffort { price_msats: 0 },
            federation_size: FederationSize(4),
            payment: None,
            seat_grant: Some(NewSeatGrant {
                installation: db.seat_grant_installation().await.unwrap(),
                redemption: crate::facts::SeatGrantRedemption {
                    grant_nonce: nonce(3),
                    label: None,
                },
            }),
        },
    )
    .await;

    assert_eq!(
        db.revoke_seat_grant(&nonce(8)).await.unwrap(),
        SeatGrantRevocation::Unknown
    );
    assert_eq!(
        db.revoke_seat_grant(&nonce(3)).await.unwrap(),
        SeatGrantRevocation::AlreadyUsed
    );
    assert_eq!(
        db.revoke_seat_grant(&nonce(1)).await.unwrap(),
        SeatGrantRevocation::Revoked
    );
    assert_eq!(
        db.revoke_seat_grant(&nonce(1)).await.unwrap(),
        SeatGrantRevocation::Revoked
    );
    assert!(db.is_seat_grant_refused(&nonce(1)).await.unwrap());
    assert!(!db.is_seat_grant_refused(&nonce(2)).await.unwrap());
    assert!(db.is_seat_grant_refused(&nonce(3)).await.unwrap());
}

const MIGRATIONS_BEFORE_SEAT_UNLOCK: [&str; 23] = [
    include_str!("../migrations/0001_initial.sql"),
    include_str!("../migrations/0002_wallet_origin.sql"),
    include_str!("../migrations/0003_payout_destination_cap.sql"),
    include_str!("../migrations/0004_dkg_inputs.sql"),
    include_str!("../migrations/0005_single_holder_authorization.sql"),
    include_str!("../migrations/0006_seat_readiness.sql"),
    include_str!("../migrations/0007_support_chat.sql"),
    include_str!("../migrations/0008_runtime_seat_limits.sql"),
    include_str!("../migrations/0009_uptime.sql"),
    include_str!("../migrations/0010_guardian_transfers.sql"),
    include_str!("../migrations/0011_payable_price.sql"),
    include_str!("../migrations/0012_guardian_link.sql"),
    include_str!("../migrations/0013_host_pressure.sql"),
    include_str!("../migrations/0014_monthly_data_budget.sql"),
    include_str!("../migrations/0015_cpu_capacity.sql"),
    include_str!("../migrations/0016_disk_seat_limit.sql"),
    include_str!("../migrations/0017_feature_cache.sql"),
    include_str!("../migrations/0018_active_wallet_samples.sql"),
    include_str!("../migrations/0019_ordering_latency.sql"),
    include_str!("../migrations/0020_ecash_payouts.sql"),
    include_str!("../migrations/0021_payout_operation_ids.sql"),
    include_str!("../migrations/0022_seat_grants.sql"),
    include_str!("../migrations/0023_guardian_link_device.sql"),
];

/// The upgrade starts the unlock clock now with the active seats, and
/// unlocks 3 on top of them, so an MG keeps every seat it runs, can still
/// sell, and keeps open quotes valid.
#[tokio::test]
async fn seat_unlock_migration_starts_the_clock_with_the_active_seats() {
    // Active seats, plus one decommissioned and one transferred out, which
    // do not count.
    for (active, unlocked) in [(0, 3), (2, 5), (5, 8)] {
        let dir = tempfile::tempdir().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.path().join("mg.sqlite"))
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        for migration in MIGRATIONS_BEFORE_SEAT_UNLOCK {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        for seat in 0..active + 2 {
            sqlx::query(
                "INSERT INTO seats (quote_id, seat_no, fi_id, plan, federation_size, created_at_ms) \
                 VALUES (?, ?, 'fa', '{}', 7, 0)",
            )
            .bind(vec![seat; 32])
            .bind(i64::from(seat))
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO decommissioned_seats (quote_id, decommissioned_at_ms) VALUES (?, 0)",
        )
        .bind(vec![active; 32])
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO seat_transfer_out (quote_id, phase) VALUES (?, 'removed')")
            .bind(vec![active + 1; 32])
            .execute(&pool)
            .await
            .unwrap();
        let epoch: Vec<u8> = sqlx::query_scalar("SELECT offer_epoch FROM offer_state")
            .fetch_one(&pool)
            .await
            .unwrap();
        let before_ms = now_ms() / 1000 * 1000;

        sqlx::raw_sql(include_str!("../migrations/0024_seat_unlock.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let (started_at_ms, base, limit, after): (i64, i64, i64, Vec<u8>) = sqlx::query_as(
            "SELECT seat_unlock_started_at_ms, seat_unlock_base_seats, unlock_max_seats, \
             offer_epoch FROM offer_state WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((base, limit), (i64::from(active), unlocked), "{active}");
        assert!((before_ms..=now_ms()).contains(&started_at_ms), "{active}");
        assert_eq!(after, epoch, "{active} epoch");
    }
}

/// Migration 0027 rebuilds `guardian_link` to allow pulling links: every
/// stored pushed, inactive, terminal, and pre-device-key row is kept as it
/// was and still reads, and the table refuses a pulling row that holds a
/// hook or no device key.
#[tokio::test]
async fn guardian_link_pull_migration_keeps_every_stored_link() {
    let device = fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[4; 32])
        .public()
        .to_string();
    let callback = r#"{"callback_url":"https://push.example.com/hooks/h/s","idempotency_key":"k"}"#;
    // (delivery, delivery_reason, callback, device_endpoint_id)
    type StoredLink<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>);
    let rows: [StoredLink<'_>; 4] = [
        ("active", None, Some(callback), Some(device.as_str())),
        ("inactive", None, Some(callback), Some(device.as_str())),
        ("terminal", Some("hook_expired_or_revoked"), None, None),
        // Linked before links held a device key.
        ("active", None, Some(callback), None),
    ];
    for (delivery, reason, callback, device) in rows {
        let dir = tempfile::tempdir().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.path().join("mg.sqlite"))
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        for migration in MIGRATIONS_BEFORE_SEAT_UNLOCK.into_iter().chain([
            include_str!("../migrations/0024_seat_unlock.sql"),
            include_str!("../migrations/0025_rollout_seed.sql"),
            include_str!("../migrations/0026_uptime_history.sql"),
        ]) {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        sqlx::query(
            "INSERT INTO guardian_link (id, device_label, callback, linked_at_ms, \
             notification_seq, notified_reasons, last_notified_at_ms, delivery, \
             delivery_reason, device_endpoint_id) \
             VALUES (1, 'Pixel', ?, 1700000000000, 3, '[\"support_message\"]', 1700000360000, ?, ?, ?)",
        )
        .bind(callback)
        .bind(delivery)
        .bind(reason)
        .bind(device)
        .execute(&pool)
        .await
        .unwrap();
        let read = "SELECT device_label, callback, linked_at_ms, notification_seq, \
                    notified_reasons, last_notified_at_ms, delivery, delivery_reason, \
                    device_endpoint_id FROM guardian_link";
        type Row = (
            String,
            Option<String>,
            i64,
            i64,
            String,
            Option<i64>,
            String,
            Option<String>,
            Option<String>,
        );
        let before: Row = sqlx::query_as(read).fetch_one(&pool).await.unwrap();

        sqlx::raw_sql(include_str!("../migrations/0027_guardian_link_pull.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let after: Row = sqlx::query_as(read).fetch_one(&pool).await.unwrap();
        assert_eq!(after, before, "{delivery} {device:?}");
        let added: (Option<String>, Option<i64>) =
            sqlx::query_as("SELECT attention_onset, last_checked_at_ms FROM guardian_link")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(added, (None, None));
        // A pulling row holds no hook and always a device key.
        let pull = |callback: Option<&str>, device: Option<&str>| {
            sqlx::query(
                "UPDATE guardian_link SET delivery = 'pull', delivery_reason = NULL, \
                 callback = ?, device_endpoint_id = ? WHERE id = 1",
            )
            .bind(callback.map(str::to_owned))
            .bind(device.map(str::to_owned))
        };
        let key = fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[4; 32])
            .public()
            .to_string();
        assert!(
            pull(Some(callback_json()), Some(&key))
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(pull(None, None).execute(&pool).await.is_err());
        pull(None, Some(&key)).execute(&pool).await.unwrap();
        assert!(
            sqlx::query("UPDATE guardian_link SET attention_onset = 'abc' WHERE id = 1")
                .execute(&pool)
                .await
                .is_err()
        );
    }
}

fn callback_json() -> &'static str {
    r#"{"callback_url":"https://push.example.com/hooks/h/s","idempotency_key":"k"}"#
}

/// Each delivery state reads back from the migrated schema as itself, and a
/// row in no known state is refused rather than guessed at.
#[tokio::test]
async fn guardian_link_rows_decode_in_every_delivery_state() {
    use crate::db::GuardianLinkDelivery;
    use crate::facts::CompletionCallbackReason;

    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();
    let key = fedi_iroh_rpc::iroh::SecretKey::from_bytes(&[4; 32]).public();
    let write = |delivery: &'static str,
                 reason: Option<&'static str>,
                 callback: Option<&'static str>,
                 device: Option<String>,
                 onset: Option<String>| {
        let pool = db.pool.clone();
        async move {
            sqlx::query("DELETE FROM guardian_link")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO guardian_link (id, device_label, callback, linked_at_ms, delivery, \
                 delivery_reason, device_endpoint_id, attention_onset, last_checked_at_ms) \
                 VALUES (1, 'Pixel', ?, 5, ?, ?, ?, ?, 7000)",
            )
            .bind(callback)
            .bind(delivery)
            .bind(reason)
            .bind(device)
            .bind(onset)
            .execute(&pool)
            .await
        }
    };
    let onset = "0f".repeat(16);
    for (delivery, reason, callback, device, expected) in [
        (
            "active",
            None,
            Some(callback_json()),
            Some(key.to_string()),
            GuardianLinkDelivery::Active,
        ),
        (
            "inactive",
            None,
            Some(callback_json()),
            None,
            GuardianLinkDelivery::Inactive,
        ),
        (
            "terminal",
            Some("hook_expired_or_revoked"),
            None,
            None,
            GuardianLinkDelivery::Terminal(CompletionCallbackReason::HookExpiredOrRevoked),
        ),
        (
            "pull",
            None,
            None,
            Some(key.to_string()),
            GuardianLinkDelivery::Pull,
        ),
    ] {
        write(
            delivery,
            reason,
            callback,
            device.clone(),
            Some(onset.clone()),
        )
        .await
        .unwrap();
        let link = db.guardian_link().await.unwrap().unwrap();
        assert_eq!(link.delivery, expected);
        assert_eq!(link.device_endpoint_id.map(|id| id.to_string()), device);
        assert_eq!(
            link.attention_onset.map(|id| id.to_string()),
            Some(onset.clone())
        );
        assert_eq!(link.last_checked_at_ms, Some(7000));
    }
    // States the schema allows but the code never writes are corrupt.
    write(
        "terminal",
        Some("hook_expired_or_revoked"),
        None,
        Some(key.to_string()),
        None,
    )
    .await
    .unwrap();
    assert!(db.guardian_link().await.is_err());
    write(
        "pull",
        Some("hook_expired_or_revoked"),
        None,
        Some(key.to_string()),
        None,
    )
    .await
    .unwrap();
    assert!(db.guardian_link().await.is_err());
    write("active", None, None, Some(key.to_string()), None)
        .await
        .unwrap();
    assert!(db.guardian_link().await.is_err());
    write(
        "pull",
        None,
        None,
        Some(key.to_string()),
        Some("zz".repeat(16)),
    )
    .await
    .unwrap();
    assert!(db.guardian_link().await.is_err());
}

/// The upgrade that starts measuring keeps the scores an older release
/// recorded and starts measuring at this release's first recorded slot.
/// Whether the MG was old enough then comes from when its identity was
/// created, at that slot rather than the last old one: here the MG was 7 days
/// old at the upgrade but not at its last slot before it.
#[tokio::test]
async fn uptime_history_migration_keeps_the_scores_and_measures_from_the_upgrade() {
    use crate::seat_readiness::{
        MeasuredUptime, UPTIME_SLOT_SECS, Uptime, UptimeHistory, UptimeOrigin, UptimeScores,
    };

    let dir = tempfile::tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("mg.sqlite"))
        .create_if_missing(true);
    let pool = SqlitePool::connect_with(options).await.unwrap();
    for migration in MIGRATIONS_BEFORE_SEAT_UNLOCK.into_iter().chain([
        include_str!("../migrations/0024_seat_unlock.sql"),
        include_str!("../migrations/0025_rollout_seed.sql"),
    ]) {
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO uptime (id, day, week, month, slot) VALUES (1, 0.9, 0.8, 0.7, 3000)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../migrations/0026_uptime_history.sql"))
        .execute(&pool)
        .await
        .unwrap();
    let row: (f64, f64, f64, i64, String, Option<i64>, i64, f64) = sqlx::query_as(
        "SELECT day, week, month, slot, history, measured_since_slot, measured_up_slots, \
         measured_week FROM uptime WHERE id = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            0.9,
            0.8,
            0.7,
            3000,
            "upgrade_pending".to_owned(),
            None,
            0,
            0.0
        )
    );

    let week_secs = 7 * 24 * 3600;
    let scores = UptimeScores {
        day: 0.9,
        week: 0.8,
        month: 0.7,
    };
    // The same row in a current database, whose identity was created at
    // `created_secs`, recorded again 6 slots later.
    let upgraded = async |created_secs: u64| {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).await.unwrap();
        sqlx::query(
            "INSERT INTO identity (id, mnemonic, wallet_origin, created_at_ms) \
             VALUES (1, 'm', 'fresh', ?)",
        )
        .bind(i64::try_from(created_secs * 1000).unwrap())
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO uptime (id, day, week, month, slot) VALUES (1, 0.9, 0.8, 0.7, 3000)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(
            db.uptime().await.unwrap(),
            Some(Uptime {
                scores,
                slot: 3000,
                history: UptimeHistory::UpgradePending {
                    identity_created_secs: created_secs
                },
            })
        );
        let next = db.record_uptime_slot(3006, true, 7).await.unwrap().unwrap();
        assert_eq!(db.uptime().await.unwrap(), Some(next));
        (dir, db, next)
    };
    let upgrade_secs = 3006 * UPTIME_SLOT_SECS;
    let (_dir, _db, old) = upgraded(upgrade_secs - week_secs).await;
    let UptimeHistory::Measuring(measured) = old.history else {
        panic!("{old:?}");
    };
    assert_eq!(
        (measured.origin, measured.since, measured.proven_days),
        (
            UptimeOrigin::Upgrade {
                age_secs: week_secs
            },
            3005,
            0
        )
    );
    assert!(old.scores.week < 0.8, "the stop counts as down: {old:?}");

    let (_dir, db, young) = upgraded(upgrade_secs - week_secs + 1).await;
    let UptimeHistory::Measuring(measured) = young.history else {
        panic!("{young:?}");
    };
    assert_eq!(
        (measured.origin, measured.since, measured.up_slots),
        (
            UptimeOrigin::Upgrade {
                age_secs: week_secs - 1
            },
            3005,
            1
        )
    );
    assert!(measured.recent.day > 0.0, "{measured:?}");
    let later = db
        .record_uptime_slot(3007, false, 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(db.uptime().await.unwrap(), Some(later));
    assert!(matches!(
        later.history,
        UptimeHistory::Measuring(MeasuredUptime {
            up_slots: 1,
            since: 3005,
            ..
        })
    ));

    // A fresh history begins at its first up slot.
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();
    assert_eq!(db.record_uptime_slot(7000, false, 7).await.unwrap(), None);
    let first = db.record_uptime_slot(7001, true, 7).await.unwrap().unwrap();
    assert_eq!(first.slot, 7001);
    assert!(matches!(
        first.history,
        UptimeHistory::Measuring(MeasuredUptime {
            origin: UptimeOrigin::FirstUpSlot,
            since: 7000,
            up_slots: 1,
            ..
        })
    ));
    assert_eq!(db.uptime().await.unwrap(), Some(first));
}
