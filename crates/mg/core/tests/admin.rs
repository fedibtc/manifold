use axum::body::{Body, to_bytes};
use axum::http::{Request, header};
use bitcoin::secp256k1::{PublicKey, SECP256K1, SecretKey};
use fedi_decentralized_service_manifold_guardian::{FaId, Plan, QuoteId};
use fedimint_core::Amount;
use stability_pool_client::common::{Account, AccountType};
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::*;
use crate::directory::{DirectoryPresence, OnboardingStatus};
use crate::facts::{CompletionCallbackReason, PortBase};
use crate::fleet::FleetConfig;
use crate::guardian_fee::{Collected, CollectionFailure, CollectionFailurePhase};
use crate::seat_process::SeatProcessSpawner;
use crate::seat_process::fake::{block_forever, write_fake_fedimintd};
use crate::seat_process::{BitcoindConfig, RespawnPolicy, SeatProcessConfig};

pub(crate) struct RefreshAuthorizations(pub tokio::sync::watch::Sender<DirectoryPresence>);

#[async_trait::async_trait]
impl crate::directory::HolderAuthorizationRefresher for RefreshAuthorizations {
    async fn refresh(&self) -> anyhow::Result<()> {
        self.0.send_modify(|presence| {
            presence.onboarding = OnboardingStatus::AuthorizationObserved {
                authorizations: 1,
                holders: vec![presence.service_nostr_pubkey],
                checked_at: Some(123),
            };
        });
        Ok(())
    }
}

/// Answers each support verb with the request it was handed, so a test
/// sees exactly what the dispatcher forwarded.
pub(crate) struct EchoSupport;

#[async_trait::async_trait]
impl super::SupportChat for EchoSupport {
    async fn answer(&self, request: AdminRequest) -> anyhow::Result<serde_json::Value> {
        Ok(serde_json::to_value(request)?)
    }
}

#[test]
fn malformed_seat_id_is_an_unparsable_request() {
    let error = serde_json::from_value::<AdminRequest>(serde_json::json!({
        "SeatStatus": { "seat_id": "not-a-seat-id" }
    }))
    .err()
    .expect("malformed seat id must not deserialize");

    assert_eq!(
        AdminError::unparsable(&error).kind,
        AdminErrorKind::UnparsableRequest
    );
}

/// A sweep request from before ecash payouts carries no `method`, and stays a
/// Lightning sweep; an unknown method is refused rather than guessed.
#[test]
fn a_sweep_without_a_method_is_lightning() {
    let method = |request: serde_json::Value| match serde_json::from_value(request) {
        Ok(AdminRequest::SweepGuardianFees { method, .. }) => Ok(method),
        Ok(_) => panic!("expected a guardian-fee sweep"),
        Err(error) => Err(error),
    };
    let seat_id = "07".repeat(32);
    assert_eq!(
        method(serde_json::json!({
            "SweepGuardianFees": { "seat_id": seat_id, "request_id": "r" }
        }))
        .unwrap(),
        crate::wallet::PayoutRail::Lightning
    );
    assert_eq!(
        method(serde_json::json!({
            "SweepGuardianFees": { "seat_id": seat_id, "request_id": "r", "method": "ecash" }
        }))
        .unwrap(),
        crate::wallet::PayoutRail::Ecash
    );
    assert!(
        method(serde_json::json!({
            "SweepGuardianFees": { "seat_id": seat_id, "request_id": "r", "method": "cash" }
        }))
        .is_err()
    );
}

#[test]
fn guardian_fee_collection_json_preserves_complete_shape_and_structures_incomplete_progress() {
    assert_eq!(
        collect_guardian_fees_json(Collected::Complete {
            claimed: fedimint_core::Amount::from_msats(100),
            awaiting_cycle: fedimint_core::Amount::from_msats(50),
        }),
        serde_json::json!({
            "claimed_msat": 100,
            "awaiting_cycle_msat": 50,
        })
    );

    assert_eq!(
        collect_guardian_fees_json(Collected::Incomplete {
            confirmed_claimed: fedimint_core::Amount::from_msats(100),
            observed_awaiting_cycle: None,
            failure: CollectionFailure {
                phase: CollectionFailurePhase::Unlock,
                operation_submitted: true,
            },
        }),
        serde_json::json!({
            "claimed_msat": 100,
            "awaiting_cycle_msat": null,
            "incomplete": {
                "phase": "unlock",
                "operation_submitted": true,
                "error": "guardian-fee unlock was submitted but did not complete; refresh status before retrying",
            },
        })
    );
}

#[test]
fn guardian_fees_json_keeps_policy_read_failures_inside_the_policy_projection() {
    let account_id = Account::single(
        PublicKey::from_secret_key(
            SECP256K1,
            &SecretKey::from_slice(&[0x11; 32]).expect("fixed scalar is valid"),
        ),
        AccountType::BtcDepositor,
    )
    .id();
    let value = guardian_fees_json(
        &SeatId::from(QuoteId([7; 32])),
        &FederationFeeStatus {
            federation_id: fedimint_core::config::FederationId::dummy(),
            account_id,
            staged: Amount::ZERO,
            locked: Amount::ZERO,
            idle: Amount::ZERO,
            history_count: 0,
        },
        None,
        "remittance-account".to_owned(),
        crate::payout_wire::WalletDrainStatusWire::unavailable(),
        0,
        Err(anyhow::anyhow!("malformed live guardian-fee metadata")),
        vec![],
    );

    assert_eq!(value["federation_name"], serde_json::Value::Null);
    assert_eq!(
        value["policy"],
        serde_json::json!({
            "policy_error": "malformed live guardian-fee metadata",
        })
    );
}

#[test]
fn federation_name_prefers_the_consensus_value_over_the_dkg_config() {
    use crate::guardian_fee::federation_name_from_meta;
    let config = std::collections::BTreeMap::from([(
        "federation_name".to_owned(),
        "Named at DKG".to_owned(),
    )]);
    let renamed = std::collections::BTreeMap::from([(
        "federation_name".to_owned(),
        serde_json::json!("  Renamed by vote "),
    )]);

    assert_eq!(
        federation_name_from_meta(&renamed, &config),
        Some(FederationName("Renamed by vote".to_owned()))
    );
    assert_eq!(
        federation_name_from_meta(&std::collections::BTreeMap::new(), &config),
        Some(FederationName("Named at DKG".to_owned()))
    );
    // A consensus value that is present but unusable is not replaced by the
    // stale DKG name: the federation has said something, just not a name.
    for unusable in [serde_json::json!("   "), serde_json::json!(42)] {
        let fields = std::collections::BTreeMap::from([("federation_name".to_owned(), unusable)]);
        assert_eq!(federation_name_from_meta(&fields, &config), None);
    }
    assert_eq!(
        federation_name_from_meta(
            &std::collections::BTreeMap::new(),
            &std::collections::BTreeMap::new()
        ),
        None
    );
}

#[test]
fn callback_admin_projection_is_closed_and_sanitized() {
    let cases = [
        (
            CompletionCallbackStatus::NotConfigured,
            serde_json::json!({"state": "not_configured"}),
        ),
        (
            CompletionCallbackStatus::Pending {
                attempts: 2,
                next_attempt_at_ms: 123,
                last_reason: Some(CompletionCallbackReason::Network),
            },
            serde_json::json!({
                "state": "pending", "attempts": 2,
                "next_attempt_at_ms": 123, "last_reason": "network",
            }),
        ),
        (
            CompletionCallbackStatus::OperatorBlocked {
                attempts: 2,
                reason: CompletionCallbackReason::GatewayOriginMissing,
            },
            serde_json::json!({
                "state": "operator_blocked", "attempts": 2,
                "reason": "gateway_origin_missing",
            }),
        ),
        (
            CompletionCallbackStatus::Delivered {
                attempts: 3,
                at_ms: 456,
            },
            serde_json::json!({"state": "delivered", "attempts": 3, "at_ms": 456}),
        ),
        (
            CompletionCallbackStatus::Terminal {
                attempts: 4,
                at_ms: 789,
                reason: CompletionCallbackReason::Decommissioned,
            },
            serde_json::json!({
                "state": "terminal", "attempts": 4, "at_ms": 789,
                "reason": "decommissioned",
            }),
        ),
    ];
    for (status, expected) in cases {
        let value = summary_json(crate::seat::SeatSummary {
            seat_id: SeatId::from(QuoteId([7; 32])),
            fa_id: FaId(
                "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
                    .parse()
                    .unwrap(),
            ),
            plan: Plan::InfiniteBestEffort { price_msats: 1 },
            created_at_ms: 1,
            payment_claim: PaymentClaimStatus::NotPaid,
            decommissioned: false,
            completion_callback: status,
            backup: None,
            seat_grant: None,
        });
        assert_eq!(value["completion_callback"], expected);
        let encoded = value.to_string();
        for forbidden in [
            "callback_url",
            "hook_secret",
            "idempotency_key",
            "commitment",
        ] {
            assert!(!encoded.contains(forbidden));
        }
    }
}

#[tokio::test]
async fn admin_socket_round_trips_operator_verbs() {
    let temp = TempDir::new().unwrap();
    let fedimintd_path = write_fake_fedimintd(temp.path(), &block_forever()).await;
    // A fleet opens against an identity onboarding already chose; nothing
    // mints one on open.
    let db = crate::db::Db::open(temp.path()).await.unwrap();
    crate::onboarding::onboard_as_new(&db).await.unwrap();
    db.complete_onboarding_for_test(Some(1)).await.unwrap();

    let fleet = Arc::new(
        Fleet::open(
            db,
            FleetConfig {
                fedimintd_features_policy: tokio::sync::watch::channel(None).1,
                transfer_source: Arc::new(crate::transfer_source::UnavailableTransferSource),
                replacement_guardian_verifier: Arc::new(
                    crate::replacement_guardian::UnverifiedReplacementGuardian,
                ),
                guardian_config_validator: Arc::new(crate::transfer_native::RejectGuardianConfig),
                process_spawner: SeatProcessSpawner::Fake(Arc::new(
                    crate::seat_process::fake::FakeSeatProcessSpawner::default(),
                )),
                manifold_environment:
                    fedi_decentralized_manifold_environment::ManifoldEnvironment::Development,
                first_port_base: PortBase::new(30_000).unwrap(),
                setup_payments_configured: true,
                guardian_verification_fee_account: None,
                respawn: RespawnPolicy::default(),
                // Tests hold the relay down and watch the retry land; a
                // production cadence would only make them slow.
                backup_scan_interval: std::time::Duration::from_millis(10),
                push_gateway_origin: None,
                push_callback_retry_interval: std::time::Duration::from_millis(10),
                completion_callback_invoker: Arc::new(crate::push_callback::TestCallbackInvoker),
                process: SeatProcessConfig {
                    data_root: temp.path().to_owned(),
                    fedimintd: fedimintd_path,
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
                },
            },
            Arc::new(crate::wallet::NoWallet),
        )
        .await
        .unwrap(),
    );
    let path = socket_path(temp.path());
    // No directory runtime behind the socket: the socket reads whatever was
    // last published, so a channel that will never be written again is the
    // whole of what it depends on.
    let (presence_tx, presence) = tokio::sync::watch::channel(DirectoryPresence {
        service_nostr_pubkey: fleet.identity().derive_service_nostr_keys().public_key(),
        onboarding: OnboardingStatus::Checking,
        latest_mg_version: None,
        going_seat_price: None,
    });
    let phase = OperatorPhase::fleet(
        fleet.clone(),
        presence,
        Arc::new(RefreshAuthorizations(presence_tx.clone())),
        Arc::new(EchoSupport),
    );
    let server = serve(&phase, &path).unwrap();

    let ask = |request: AdminRequest| {
        let path = path.clone();
        async move { super::request(&path, &request).await.unwrap() }
    };

    // Support verbs pass to the chat owner unchanged.
    for request in [
        AdminRequest::SupportChat,
        AdminRequest::SendSupportMessage {
            body: "  Seat 2 is down\n".into(),
        },
        AdminRequest::MarkSupportRead {
            ids: vec!["c".repeat(64)],
        },
    ] {
        let forwarded = serde_json::to_value(&request).unwrap();
        assert_eq!(ask(request).await.unwrap(), forwarded);
    }

    // Replace and read back the offer.
    let plans = ask(AdminRequest::SetPrice {
        price_msats: Some(10_000),
    })
    .await
    .unwrap();
    // 10,000 msat is not fundable from mint-v2 (128 msat grid), so the
    // price is stored, and echoed, as the next payable price.
    assert_eq!(
        plans["plans"],
        serde_json::json!([{"InfiniteBestEffort": {"price_msats": 10_112}}]),
    );
    assert_eq!(
        ask(AdminRequest::ShowPlans).await.unwrap(),
        plans,
        "SetPrice answers the same view ShowPlans serves"
    );

    // Selling nothing is stated by setting no price, and is what a fresh
    // MG starts at.
    assert_eq!(
        ask(AdminRequest::SetPrice { price_msats: None })
            .await
            .unwrap()["plans"],
        serde_json::json!([]),
    );

    // Payment federations and seats start empty; unknowns answer typed
    // failures.
    let federations = ask(AdminRequest::ListPaymentFederations).await.unwrap();
    assert_eq!(federations["federations"].as_array().unwrap().len(), 0);
    assert_eq!(
        ask(AdminRequest::ListSeats).await.unwrap()["seats"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let unknown = ask(AdminRequest::SeatStatus {
        seat_id: SeatId::new("0000000000000000000000000000000000000000000000000000000000000000")
            .unwrap(),
    })
    .await
    .unwrap_err();
    assert!(unknown.message.contains("unknown seat"), "{unknown:?}");

    // Guardian codes: issue, list, revoke. A label over 32 characters is
    // refused before anything is issued.
    let too_long = ask(AdminRequest::CreateSeatGrant {
        label: Some("x".repeat(33)),
    })
    .await
    .unwrap_err();
    assert_eq!(too_long.kind, AdminErrorKind::Other, "{too_long:?}");
    let issued = ask(AdminRequest::CreateSeatGrant {
        label: Some("Book club".into()),
    })
    .await
    .unwrap();
    assert_eq!(issued["label"], "Book club");
    assert_eq!(issued["status"]["state"], "unused");
    let uri = issued["status"]["uri"].as_str().unwrap().to_owned();
    let code = fedi_decentralized_service_manifold_guardian::SeatGrantCode::parse(
        &uri,
        fedi_decentralized_manifold_environment::ManifoldEnvironment::Development,
    )
    .unwrap();
    assert_eq!(
        code.locator().service_pubkey,
        fleet.identity().derive_service_pubkey()
    );
    assert_eq!(
        issued["grant_nonce"],
        serde_json::to_value(code.grant().grant_nonce).unwrap()
    );
    let unlabeled = ask(AdminRequest::CreateSeatGrant { label: None })
        .await
        .unwrap();
    assert_eq!(unlabeled["label"], serde_json::Value::Null);
    let listed = ask(AdminRequest::ListSeatGrants).await.unwrap();
    assert_eq!(
        listed["grants"]
            .as_array()
            .unwrap()
            .iter()
            .map(|grant| grant["grant_nonce"].clone())
            .collect::<Vec<_>>(),
        vec![
            issued["grant_nonce"].clone(),
            unlabeled["grant_nonce"].clone()
        ],
        "oldest first, even within one second"
    );
    assert_eq!(
        listed["grants"][0], issued,
        "the listed code is the one issued"
    );
    let grant_nonce = code.grant().grant_nonce;
    let revoked = ask(AdminRequest::RevokeSeatGrant { grant_nonce })
        .await
        .unwrap();
    assert_eq!(revoked["status"], serde_json::json!({ "state": "revoked" }));
    assert_eq!(
        ask(AdminRequest::RevokeSeatGrant { grant_nonce })
            .await
            .unwrap(),
        revoked
    );
    let unknown_grant = ask(AdminRequest::RevokeSeatGrant {
        grant_nonce: fedi_decentralized_service_manifold_guardian::SeatGrantNonce::from_bytes(
            [7; 32],
        ),
    })
    .await
    .unwrap_err();
    assert_eq!(
        unknown_grant.kind,
        AdminErrorKind::Other,
        "{unknown_grant:?}"
    );

    assert_eq!(
        ask(AdminRequest::PayoutDestination).await.unwrap()["destination"],
        serde_json::Value::Null
    );
    let payout = ask(AdminRequest::SetPayoutDestination {
        destination: Some("operator@example.com".to_owned()),
    })
    .await
    .unwrap();
    assert_eq!(payout["destination"], "operator@example.com");
    let sweep = ask(AdminRequest::SweepPaymentFees {
        federation_id: FederationId("nothere".to_owned()),
        request_id: "admin-test-payment".parse().unwrap(),
        method: crate::wallet::PayoutRail::Lightning,
    })
    .await
    .unwrap_err();
    assert!(sweep.message.contains("no wallet"), "{sweep:?}");

    // The mnemonic is served to the connected operator (its only
    // retrieval path — generation does not log it).
    let mnemonic = ask(AdminRequest::ShowMnemonic).await.unwrap();
    assert_eq!(
        mnemonic["mnemonic"].as_str().unwrap(),
        fleet.identity().phrase()
    );

    // No directory runtime is behind the socket, so onboarding still waits
    // for an authorization while exposing both identities — the service key
    // this fleet signs with, and the Nostr key a Holder authorizes.
    let onboarding = ask(AdminRequest::Onboarding).await.unwrap();
    assert_eq!(
        onboarding["fman_name"].as_str().unwrap(),
        fedi_decentralized_service_manifold_guardian::MgName::from_mg_id(
            fleet.identity().derive_service_nostr_keys().public_key(),
        )
        .as_str(),
    );
    assert_eq!(
        onboarding["service_pubkey"].as_str().unwrap(),
        fleet.identity().derive_service_pubkey().to_string()
    );
    assert_eq!(onboarding["nostr"]["state"], "checking");
    assert_eq!(
        onboarding["service_nostr_pubkey"].as_str().unwrap(),
        fleet
            .identity()
            .derive_service_nostr_keys()
            .public_key()
            .to_string()
    );
    assert_eq!(
        onboarding["fman_version"]["current"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        onboarding["fman_version"]["latest"],
        serde_json::Value::Null
    );
    assert_eq!(onboarding["fman_version"]["update_required"], false);

    presence_tx.send_modify(|presence| {
        presence.latest_mg_version = Some("0.2.0".parse().unwrap());
    });
    let onboarding = ask(AdminRequest::Onboarding).await.unwrap();
    assert_eq!(onboarding["fman_version"]["latest"], "0.2.0");
    assert_eq!(onboarding["fman_version"]["update_required"], true);

    // The going seat price is whatever the runtime last read, while that
    // read is recent enough to stand.
    assert_eq!(
        ask(AdminRequest::ShowGoingSeatPrice).await.unwrap(),
        serde_json::json!({ "going_seat_price": null })
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    presence_tx.send_modify(|presence| {
        presence.going_seat_price =
            crate::directory::GoingSeatPrice::from_prices(vec![3_000, 1_000, 2_000, 9_000], now);
    });
    assert_eq!(
        ask(AdminRequest::ShowGoingSeatPrice).await.unwrap(),
        serde_json::json!({
            "going_seat_price": { "price_msats": 2_000, "guardians": 4, "checked_at": now }
        })
    );
    presence_tx.send_modify(|presence| {
        presence.going_seat_price =
            crate::directory::GoingSeatPrice::from_prices(vec![1, 2, 3], now - 3 * 60 * 60);
    });
    assert_eq!(
        ask(AdminRequest::ShowGoingSeatPrice).await.unwrap(),
        serde_json::json!({ "going_seat_price": null })
    );

    let refreshed = ask(AdminRequest::RefreshHolderAuthorizations)
        .await
        .unwrap();
    assert_eq!(refreshed["nostr"]["state"], "authorization_observed");
    assert_eq!(refreshed["nostr"]["checked_at"], 123);
    assert_eq!(ask(AdminRequest::Onboarding).await.unwrap(), refreshed);

    // Once authorized, the MG answers null at once, though the read loop
    // clears its last price only on its next hourly pass.
    presence_tx.send_modify(|presence| {
        presence.going_seat_price =
            crate::directory::GoingSeatPrice::from_prices(vec![1, 2, 3], now);
    });
    assert_eq!(
        ask(AdminRequest::ShowGoingSeatPrice).await.unwrap(),
        serde_json::json!({ "going_seat_price": null })
    );

    assert_eq!(
        ask(AdminRequest::ReenrollTelemetry).await.unwrap(),
        serde_json::json!({ "telemetry_reenrollment": "scheduled" })
    );

    // Onboarding is behind this fleet, and happens once: the verbs that
    // choose an identity are refused by a daemon that already has one. The
    // refusal is asserted by its discriminant, not by its prose — that is the
    // whole point of carrying one.
    let already = ask(AdminRequest::OnboardAsNew { if_needed: false })
        .await
        .unwrap_err();
    assert_eq!(already.kind, super::AdminErrorKind::AlreadyOnboarded);
    // Skipping Holder authorization is an onboarding answer too; a fleet
    // without a badge enrolls one by refreshing, not by reopening setup.
    let already = ask(AdminRequest::SkipHolderAuthorization)
        .await
        .unwrap_err();
    assert_eq!(already.kind, super::AdminErrorKind::AlreadyOnboarded);
    // ...unless the caller asked for an onboarded host rather than for
    // onboarding, which is what an orchestrator restarting a daemon wants and
    // what keeps the refusal message out of another program's control flow.
    assert_eq!(
        ask(AdminRequest::OnboardAsNew { if_needed: true })
            .await
            .unwrap()["onboarded"],
        "already"
    );
    let already = ask(AdminRequest::OnboardFromBackup {
        mnemonic: fleet.identity().phrase().to_owned(),
        acknowledge_original_host_is_gone: true,
    })
    .await
    .unwrap_err();
    assert_eq!(already.kind, super::AdminErrorKind::AlreadyOnboarded);

    // The HTTP adapter invokes the same dispatcher and marks even ordinary
    // admin responses as non-cacheable because other verbs return secrets.
    let over_socket = ask(AdminRequest::ShowPlans).await.unwrap();
    let response = crate::admin_http::router(
        &crate::admin::OperatorPhase::fleet(
            fleet,
            presence_tx.subscribe(),
            Arc::new(RefreshAuthorizations(presence_tx.clone())),
            Arc::new(EchoSupport),
        ),
        crate::admin_http::AdminHttpAuth::TrustedProxy,
    )
    .oneshot(
        Request::post("/api/admin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&AdminRequest::ShowPlans).unwrap(),
            ))
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let over_http: Result<Value, super::AdminError> = serde_json::from_slice(&body).unwrap();
    assert_eq!(over_http.unwrap(), over_socket);

    server.abort();
}
