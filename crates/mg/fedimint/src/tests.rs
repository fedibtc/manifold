use super::*;

use fedimint_client::db::{
    ClientInitStateKey, ClientModuleRecoveryState, InitMode, InitModeComplete, InitState,
};
use fedimint_core::config::{ClientConfig, ClientModuleConfig, GlobalClientConfig};
use fedimint_core::db::mem_impl::MemDatabase;
use fedimint_core::db::{Database, IDatabaseTransactionOpsCore, IDatabaseTransactionOpsCoreTyped};
use fedimint_core::encoding::DynRawFallback;
use fedimint_core::module::registry::ModuleRegistry;
use fedimint_core::module::{AmountUnit, CoreConsensusVersion};
use locked_payments::standard_module_root_secret;
use mg_core::wallet::{EcashWallet, JoinError, LockedPaymentPrepareError};
use std::collections::BTreeMap;
use std::sync::Arc;

async fn serve_chunked_body(body: Vec<u8>) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 1024];
        assert_ne!(socket.read(&mut request).await.unwrap(), 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        for chunk in body.chunks(4096) {
            socket
                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(chunk).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
        }
        socket.write_all(b"0\r\n\r\n").await.unwrap();
    });
    format!("http://{address}/")
}

#[tokio::test]
async fn lnurl_body_cap_accepts_exact_chunked_boundary_and_rejects_next_byte() {
    let client = lnurl::Builder::default().timeout(1).build_async().unwrap();
    let exact = vec![b'x'; MAX_LNURL_RESPONSE_BYTES];
    let exact_url = serve_chunked_body(exact.clone()).await;
    assert_eq!(
        bounded_lnurl_get(&client, &exact_url, None).await.unwrap(),
        exact
    );

    let oversized_url = serve_chunked_body(vec![b'x'; MAX_LNURL_RESPONSE_BYTES + 1]).await;
    let error = bounded_lnurl_get(&client, &oversized_url, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exceeds 65536 bytes"));
}

/// Serve an LNURL-pay response whose callback is `callback_url`.
async fn serve_pay_response(callback_url: &str) -> String {
    serve_pay_response_with_bounds(callback_url, 1_000, 100_000).await
}

async fn serve_pay_response_with_bounds(
    callback_url: &str,
    min_sendable: u64,
    max_sendable: u64,
) -> String {
    serve_chunked_body(
        serde_json::json!({
            "callback": callback_url,
            "maxSendable": max_sendable,
            "minSendable": min_sendable,
            "tag": "payRequest",
            "metadata": "[[\"text/plain\",\"payout\"]]",
        })
        .to_string()
        .into_bytes(),
    )
    .await
}

fn lnurl_destination(url: String) -> String {
    LnUrl::from_url(url).encode()
}

#[tokio::test]
async fn lnurl_callback_refusal_reports_the_service_reason() {
    let callback_url = serve_chunked_body(
        br#"{"status":"ERROR","reason":"amount must be a whole number of sats"}"#.to_vec(),
    )
    .await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, u64::MAX).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(
        message.contains("amount must be a whole number of sats"),
        "{message}"
    );
    assert!(!message.contains("missing field"), "{message}");
}

#[tokio::test]
async fn lnurl_first_response_refusal_reports_the_service_reason() {
    let destination = lnurl_destination(
        serve_chunked_body(br#"{"status":"ERROR","reason":"unknown recipient"}"#.to_vec()).await,
    );

    let error = lnurl_pay(&destination, u64::MAX).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("unknown recipient"),
        "{error:#}"
    );
}

#[tokio::test]
async fn lnurl_refusal_reason_is_bounded() {
    let reason = "e".repeat(MAX_LNURL_REASON_CHARS * 2);
    let callback_url = serve_chunked_body(
        serde_json::json!({ "status": "ERROR", "reason": reason })
            .to_string()
            .into_bytes(),
    )
    .await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, u64::MAX).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(
        message.contains(&format!("{}…", "e".repeat(MAX_LNURL_REASON_CHARS))),
        "{message}"
    );
    assert!(
        !message.contains(&"e".repeat(MAX_LNURL_REASON_CHARS + 1)),
        "{message}"
    );
}

/// A reason short enough to repeat whole must not look truncated.
#[tokio::test]
async fn lnurl_reason_within_the_bound_is_not_marked_truncated() {
    let callback_url =
        serve_chunked_body(br#"{"status":"ERROR","reason":"recipient offline"}"#.to_vec()).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, u64::MAX).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("recipient offline"), "{message}");
    assert!(!message.contains('…'), "{message}");
}

/// LUD-06 specifies an uppercase status, but services are not reliably
/// compliant; a lowercase refusal is still a refusal.
#[tokio::test]
async fn lnurl_lowercase_error_status_is_still_a_refusal() {
    let callback_url =
        serve_chunked_body(br#"{"status":"error","reason":"over daily limit"}"#.to_vec()).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, u64::MAX).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("over daily limit"), "{message}");
    assert!(!message.contains("missing field"), "{message}");
}

/// A refusal carrying no `reason` must still read as a refusal rather than as
/// a malformed invoice.
#[tokio::test]
async fn lnurl_error_without_a_reason_is_still_a_refusal() {
    let callback_url = serve_chunked_body(br#"{"status":"ERROR"}"#.to_vec()).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, u64::MAX).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("refused the request"), "{message}");
    assert!(message.contains(UNSTATED_LNURL_REASON), "{message}");
    assert!(!message.contains("missing field"), "{message}");
}

/// A successful pay response must not be mistaken for a refusal.
#[tokio::test]
async fn lnurl_non_error_status_is_not_a_refusal() {
    assert_eq!(lnurl_error_reason(br#"{"status":"OK"}"#), None);
    assert_eq!(lnurl_error_reason(br#"{"pr":"lnbc1"}"#), None);
    assert_eq!(lnurl_error_reason(b"not json at all"), None);
}

/// A callback body that is neither an invoice nor an LNURL error must not
/// surface a bare serde message.
#[tokio::test]
async fn lnurl_unparsable_callback_reports_context() {
    let callback_url = serve_chunked_body(br#"{"unexpected":"shape"}"#.to_vec()).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, u64::MAX).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("LNURL callback returned no usable invoice"),
        "{error:#}"
    );
}

async fn serve_invoice_callback(amount_msat: Option<u64>) -> String {
    use bitcoin::secp256k1::{SECP256K1, SecretKey};
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};

    let mut builder = InvoiceBuilder::new(Currency::Regtest)
        .description(String::new())
        .payment_hash(sha256::Hash::hash(&[1; 32]))
        .current_timestamp()
        .min_final_cltv_expiry_delta(0)
        .payment_secret(PaymentSecret([2; 32]));
    if let Some(amount_msat) = amount_msat {
        builder = builder.amount_milli_satoshis(amount_msat);
    }
    let invoice = builder
        .build_signed(|message| {
            SECP256K1.sign_ecdsa_recoverable(message, &SecretKey::from_slice(&[3; 32]).unwrap())
        })
        .unwrap();
    serve_chunked_body(
        serde_json::json!({ "pr": invoice.to_string() })
            .to_string()
            .into_bytes(),
    )
    .await
}

#[tokio::test]
async fn lnurl_pay_reports_the_maximum_that_bound_a_partial_sweep() {
    let callback_url = serve_invoice_callback(Some(100_000)).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let (_, amount, capped) = lnurl_pay(&destination, 150_000).await.unwrap();

    assert_eq!(amount, 100_000);
    assert_eq!(
        capped,
        Some(DestinationCap {
            maximum_msat: 100_000,
            remaining_msat: 50_000,
        })
    );
}

#[tokio::test]
async fn lnurl_pay_reports_no_cap_when_the_whole_balance_fits() {
    let callback_url = serve_invoice_callback(Some(50_000)).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let (_, amount, capped) = lnurl_pay(&destination, 50_000).await.unwrap();

    assert_eq!(amount, 50_000);
    assert_eq!(capped, None);
}

#[tokio::test]
async fn lnurl_amount_mismatch_names_both_amounts() {
    let callback_url = serve_invoice_callback(Some(8_000)).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, 9_941).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("8000 msat"), "{message}");
    assert!(message.contains("9000 msat"), "{message}");
}

#[tokio::test]
async fn lnurl_amountless_invoice_is_reported_as_such() {
    let callback_url = serve_invoice_callback(None).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let error = lnurl_pay(&destination, 9_941).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(message.contains("no amount"), "{message}");
    assert!(message.contains("9000 msat"), "{message}");
}

#[test]
fn whole_sat_flooring_drops_only_the_sub_sat_remainder() {
    assert_eq!(floor_to_whole_sats(0), 0);
    assert_eq!(floor_to_whole_sats(999), 0);
    assert_eq!(floor_to_whole_sats(1_000), 1_000);
    assert_eq!(floor_to_whole_sats(3_333_123), 3_333_000);
    assert_eq!(floor_to_whole_sats(3_333_999), 3_333_000);
}

#[tokio::test]
async fn lnurl_pay_requests_a_whole_sat_amount() {
    let callback_url = serve_invoice_callback(Some(9_000)).await;
    let destination = lnurl_destination(serve_pay_response(&callback_url).await);

    let (_, amount, capped) = lnurl_pay(&destination, 9_941).await.unwrap();

    assert_eq!(amount, 9_000);
    assert_eq!(capped, None);
}

#[tokio::test]
async fn lnurl_pay_floors_the_amount_the_maximum_capped_it_to() {
    let callback_url = serve_invoice_callback(Some(99_000)).await;
    let destination =
        lnurl_destination(serve_pay_response_with_bounds(&callback_url, 1_000, 99_500).await);

    let (_, amount, capped) = lnurl_pay(&destination, 150_000).await.unwrap();

    assert_eq!(amount, 99_000);
    assert_eq!(
        capped,
        Some(DestinationCap {
            maximum_msat: 99_500,
            remaining_msat: 50_500,
        })
    );
}

#[tokio::test]
async fn lnurl_pay_refuses_a_balance_that_floors_below_the_minimum() {
    let callback_url = serve_invoice_callback(Some(1_000)).await;
    let destination =
        lnurl_destination(serve_pay_response_with_bounds(&callback_url, 1_500, 100_000).await);

    let error = lnurl_pay(&destination, 1_999).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("minimum payment"),
        "{error:#}"
    );
}

#[test]
fn cap_detection_binds_only_above_the_maximum() {
    assert_eq!(cap_to_maximum(999, 1_000), (999, None));
    assert_eq!(cap_to_maximum(1_000, 1_000), (1_000, None));
    assert_eq!(
        cap_to_maximum(1_001, 1_000),
        (
            1_000,
            Some(DestinationCap {
                maximum_msat: 1_000,
                remaining_msat: 1,
            })
        )
    );
    assert_eq!(
        cap_to_maximum(1_000, 0),
        (
            0,
            Some(DestinationCap {
                maximum_msat: 0,
                remaining_msat: 1_000,
            })
        )
    );
}

#[tokio::test]
async fn canceled_wallet_client_open_is_fenced_until_restart() {
    for scope in [payment(1), guardian(1, 1)] {
        let attempted = Arc::new(Mutex::new(HashSet::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let task = {
            let attempted = attempted.clone();
            let started = started.clone();
            let scope = scope.clone();
            tokio::spawn(async move {
                client_open_once(&attempted, scope, async move {
                    started.notify_one();
                    std::future::pending::<anyhow::Result<()>>().await
                })
                .await
            })
        };
        started.notified().await;
        task.abort();
        let _ = task.await;

        let error = client_open_once(&attempted, scope, async { Ok(()) })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("restart before retrying"));
    }
}
#[tokio::test]
async fn wallet_client_open_fence_is_isolated_by_scope() {
    let attempted = Mutex::new(HashSet::new());
    client_open_once(&attempted, guardian(1, 1), async { Ok(()) })
        .await
        .unwrap();
    client_open_once(&attempted, guardian(1, 2), async { Ok(()) })
        .await
        .unwrap();
    client_open_once(&attempted, payment(1), async { Ok(()) })
        .await
        .unwrap();
}

#[test]
fn v1_gateway_diagnostic_separates_absence_from_expiry() {
    assert_eq!(
        v1_gateway_unavailable(std::iter::empty()).to_string(),
        "federation announced no Lightning v1 gateways"
    );
    assert_eq!(
        v1_gateway_unavailable([std::time::Duration::ZERO, std::time::Duration::ZERO,].into_iter())
            .to_string(),
        "federation announced 2 Lightning v1 gateways, but all announcements have expired"
    );
    assert_eq!(
        v1_gateway_unavailable(
            [std::time::Duration::ZERO, std::time::Duration::from_secs(1),].into_iter()
        )
        .to_string(),
        "federation announced 2 Lightning v1 gateways, but none remains usable for 30 seconds"
    );
}

fn v1_announcement(
    seed: u8,
    base_msat: u32,
    proportional_millionths: u32,
    ttl: std::time::Duration,
) -> fedimint_ln_common::LightningGatewayAnnouncement {
    use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
    let key = PublicKey::from_secret_key(
        &Secp256k1::new(),
        &SecretKey::from_slice(&[seed; 32]).unwrap(),
    );
    fedimint_ln_common::LightningGatewayAnnouncement {
        info: fedimint_ln_common::LightningGateway {
            federation_index: 0,
            gateway_redeem_key: key,
            node_pub_key: key,
            lightning_alias: String::new(),
            api: "http://localhost:8175".parse().unwrap(),
            route_hints: vec![],
            fees: lightning_invoice::RoutingFees {
                base_msat,
                proportional_millionths,
            },
            gateway_id: key,
            supports_private_payments: false,
        },
        vetted: false,
        ttl,
        auth: None,
    }
}

#[test]
fn v1_selection_filters_before_vetted_preference_and_key_order() {
    let ttl = std::time::Duration::from_secs(60);
    let mut candidates = [v1_announcement(1, 0, 0, ttl), v1_announcement(2, 0, 0, ttl)];
    candidates.sort_by_key(|announcement| announcement.info.gateway_id);
    let low = candidates[0].info.gateway_id;
    let high = candidates[1].info.gateway_id;
    let balance = Amount::from_msats(1_000_000);
    let selected = |candidates: &[_], vetted: &HashSet<_>| {
        select_v1_gateway_from_announcements(candidates, vetted, balance)
            .unwrap()
            .gateway_id
    };
    let unvetted = HashSet::new();
    assert_eq!(selected(&candidates, &unvetted), low);
    candidates.reverse();
    assert_eq!(selected(&candidates, &unvetted), low);
    assert_eq!(selected(&candidates, &HashSet::from([high])), high);
    candidates.sort_by_key(|announcement| announcement.info.gateway_id);
    for fees in [
        lightning_invoice::RoutingFees {
            base_msat: 100_001,
            proportional_millionths: 0,
        },
        lightning_invoice::RoutingFees {
            base_msat: 0,
            proportional_millionths: 15_001,
        },
    ] {
        candidates[0].info.fees = fees;
        assert_eq!(selected(&candidates, &unvetted), high);
        assert_eq!(selected(&candidates, &HashSet::from([low])), high);
    }
    candidates[1].info.fees.base_msat = 100_001;
    for vetted in [unvetted, HashSet::from([low, high])] {
        let route = select_v1_gateway_from_announcements(&candidates, &vetted, balance);
        let error = route.as_ref().unwrap_err().to_string();
        assert!(error.contains("eligible fee schedule"));
        assert!(!error.contains("expired"));
        let estimate = route
            .map(|_| mg_core::wallet::Msats(0))
            .map_err(|_| wallet_drain::WalletDrainQuery::EconomicallySweepable);
        let status = wallet_drain::WalletDrainStatus::new(
            Ok(mg_core::wallet::Msats(balance.msats)),
            estimate,
            Ok(vec![]),
            0,
        );
        assert_eq!(status.drain_state, wallet_drain::DrainState::Unknown);
        assert_eq!(
            status.query_errors,
            vec![wallet_drain::WalletDrainQuery::EconomicallySweepable]
        );
    }
}

#[test]
fn v1_selection_checks_ttl_and_balance_before_returning_a_route() {
    let mut candidate = v1_announcement(1, 1, 0, MINIMUM_V1_GATEWAY_TTL);
    let vetted = HashSet::from([candidate.info.gateway_id]);
    let select = |candidate| {
        select_v1_gateway_from_announcements(&[candidate], &vetted, Amount::from_msats(100))
    };
    assert!(select(candidate.clone()).is_err());
    candidate.ttl += std::time::Duration::from_nanos(1);
    assert!(select(candidate.clone()).is_ok());
    assert!(
        select_v1_gateway_from_announcements(
            &[candidate.clone()],
            &vetted,
            Amount::from_msats(u64::MAX)
        )
        .is_err()
    );
    candidate.info.fees.base_msat = 0;
    assert!(
        select_v1_gateway_from_announcements(&[candidate], &vetted, Amount::from_msats(u64::MAX))
            .is_ok()
    );
}

#[test]
fn v1_selection_tolerates_missing_or_malformed_vetted_keys() {
    let candidate = v1_announcement(1, 0, 0, std::time::Duration::from_secs(60));
    for values in [vec![], vec!["not-a-key".to_owned()]] {
        let vetted = vetted_v1_gateway_keys(values);
        assert!(vetted.is_empty());
        assert_eq!(
            select_v1_gateway_from_announcements(
                std::slice::from_ref(&candidate),
                &vetted,
                Amount::from_msats(1_000),
            )
            .unwrap()
            .gateway_id,
            candidate.info.gateway_id
        );
    }
    assert_eq!(
        vetted_v1_gateway_keys(vec![
            "not-a-key".to_owned(),
            candidate.info.gateway_id.to_string(),
        ]),
        HashSet::from([candidate.info.gateway_id])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn same_scope_payout_starts_are_serialized() {
    use std::future::Future as _;
    use std::task::Poll;

    let temp = tempfile::tempdir().unwrap();
    let wallet = Arc::new(
        Wallet::open(
            temp.path().to_owned(),
            &WalletSecret([42; 64]),
            WalletOrigin::Fresh,
        )
        .await
        .unwrap(),
    );
    let first = wallet.payout_exclusion(payment(1)).await;
    let (pending_tx, pending_rx) = tokio::sync::oneshot::channel();
    let second = tokio::spawn({
        let wallet = wallet.clone();
        async move {
            let mut acquisition = Box::pin(wallet.payout_exclusion(payment(1)));
            let mut pending_tx = Some(pending_tx);
            std::future::poll_fn(move |context| match acquisition.as_mut().poll(context) {
                Poll::Pending => {
                    if let Some(pending_tx) = pending_tx.take() {
                        pending_tx.send(()).unwrap();
                    }
                    Poll::Pending
                }
                Poll::Ready(guard) => Poll::Ready(guard),
            })
            .await
        }
    });
    pending_rx.await.unwrap();
    assert!(!second.is_finished());
    drop(wallet.payout_exclusion(payment(2)).await);
    drop(first);
    tokio::time::timeout(std::time::Duration::from_secs(10), second)
        .await
        .unwrap()
        .unwrap();
}

fn federation_id(byte: u8) -> FederationId {
    format!("{byte:02x}").repeat(32).parse().unwrap()
}
fn payment(byte: u8) -> ClientScope {
    ClientScope::Payment(federation_id(byte))
}
fn guardian(byte: u8, seat: u8) -> ClientScope {
    ClientScope::Guardian {
        federation_id: federation_id(byte),
        seat_id: format!("{seat:02x}").repeat(32),
    }
}

#[test]
fn raw_mint_v2_preview_config_is_decoded_before_validation() {
    let config = raw_mint_v2_config(1, 1);

    validate_payment_config(&config).unwrap();
}

#[test]
fn mismatched_raw_mint_v2_module_id_is_rejected() {
    let config = raw_mint_v2_config(1, 2);

    assert!(validate_payment_config(&config).is_err());
}

#[tokio::test]
async fn required_mint_recovery_does_not_treat_client_completion_as_mint_completion() {
    let config = raw_mint_v2_config(1, 1);
    let required_mints = required_mint_modules(&config).unwrap();
    let database = Database::new(MemDatabase::new(), ModuleRegistry::default());

    // The upstream client can declare a whole recovery complete after skipping
    // this mint. A missing per-mint record must remain a local hard failure.
    assert!(
        ensure_mint_recoveries_started(&database, &required_mints)
            .await
            .is_err()
    );

    let module_instance_id = *required_mints.first().unwrap();
    let mut dbtx = database.begin_transaction().await;
    dbtx.insert_entry(
        &ClientModuleRecovery { module_instance_id },
        &ClientModuleRecoveryState {
            progress: fedimint_client_module::module::recovery::RecoveryProgress::none(),
        },
    )
    .await;
    dbtx.commit_tx().await;
    ensure_mint_recoveries_started(&database, &required_mints)
        .await
        .unwrap();
    assert!(
        ensure_mint_recoveries_finished(&database, &required_mints)
            .await
            .is_err()
    );

    let mut dbtx = database.begin_transaction().await;
    dbtx.insert_entry(
        &ClientModuleRecovery { module_instance_id },
        &ClientModuleRecoveryState {
            progress: fedimint_client_module::module::recovery::RecoveryProgress::none()
                .to_complete(),
        },
    )
    .await;
    dbtx.commit_tx().await;
    ensure_mint_recoveries_finished(&database, &required_mints)
        .await
        .unwrap();
}

#[tokio::test]
async fn completed_recovery_stays_unready_until_mg_marks_its_outputs_settled() {
    let database = Database::new(MemDatabase::new(), ModuleRegistry::default());
    let mut dbtx = database.begin_transaction().await;
    dbtx.insert_entry(
        &ClientInitStateKey,
        &InitState::Pending(InitMode::Recover { snapshot: None }),
    )
    .await;
    dbtx.commit_tx().await;
    assert!(recovery_needs_ready_marker(&database).await.unwrap());

    let mut dbtx = database.begin_transaction().await;
    dbtx.insert_entry(
        &ClientInitStateKey,
        &InitState::Complete(InitModeComplete::Recover),
    )
    .await;
    dbtx.commit_tx().await;
    // Fedimint changes this to Complete before the MG has observed the
    // required mint records and settled their output state machines.
    assert!(recovery_needs_ready_marker(&database).await.unwrap());
    mark_recovery_ready(&database).await.unwrap();
    assert!(!recovery_needs_ready_marker(&database).await.unwrap());

    let mut dbtx = database.begin_transaction().await;
    dbtx.insert_entry(
        &ClientInitStateKey,
        &InitState::Complete(InitModeComplete::Fresh),
    )
    .await;
    dbtx.commit_tx().await;
    assert!(!recovery_needs_ready_marker(&database).await.unwrap());

    let mut dbtx = database.begin_transaction().await;
    dbtx.insert_entry(&ClientInitStateKey, &InitState::Pending(InitMode::Fresh))
        .await;
    dbtx.commit_tx().await;
    assert!(recovery_needs_ready_marker(&database).await.is_err());
}

fn raw_mint_v2_config(module_id: u16, embedded_module_id: u16) -> ClientConfig {
    let mint = fedimint_mintv2_common::config::MintClientConfig {
        tbs_agg_pks: BTreeMap::new(),
        tbs_pks: BTreeMap::new(),
        fee_consensus: fedimint_mintv2_common::config::FeeConsensus::zero(),
        amount_unit: AmountUnit::BITCOIN,
    };
    ClientConfig {
        global: GlobalClientConfig {
            api_endpoints: BTreeMap::new(),
            broadcast_public_keys: None,
            consensus_version: CoreConsensusVersion::new(2, 1),
            meta: BTreeMap::new(),
        },
        modules: BTreeMap::from([(
            module_id,
            ClientModuleConfig {
                kind: fedimint_mintv2_common::KIND,
                version: fedimint_mintv2_common::MODULE_CONSENSUS_VERSION,
                config: DynRawFallback::Raw {
                    module_instance_id: embedded_module_id,
                    raw: mint.consensus_encode_to_vec(),
                },
            },
        )]),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_clients_share_connections_without_sharing_between_wallets() {
    use fedimint_api_client::api::{FederationApi, IRawFederationApi as _};
    use fedimint_core::module::ApiRequestErased;
    use jsonrpsee_server::{ConnectionId, RpcModule, ServerBuilder};

    let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
    let url =
        fedimint_core::util::SafeUrl::parse(&format!("ws://{}", server.local_addr().unwrap()))
            .unwrap();
    let mut module = RpcModule::new(());
    module
        .register_method("connection_id", |_, _, extensions| {
            extensions.get::<ConnectionId>().unwrap().0 as u64
        })
        .unwrap();
    let server = server.start(module);
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().join("first"),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    let other_wallet = Wallet::open(
        temp.path().join("second"),
        &WalletSecret([43; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    let peer = fedimint_core::PeerId::from(0);
    let api = |wallet: &Wallet| {
        FederationApi::new(
            wallet.connectors.clone(),
            BTreeMap::from([(peer, url.clone())]),
            None,
            None,
        )
    };
    let first = api(&wallet);
    let second = api(&wallet);
    let other = api(&other_wallet);
    let params = ApiRequestErased::default();
    let (first_id, second_id, other_id) = tokio::join!(
        first.request_raw(peer, "connection_id", &params),
        second.request_raw(peer, "connection_id", &params),
        other.request_raw(peer, "connection_id", &params),
    );
    let first_id = first_id.unwrap();
    assert_eq!(first_id, second_id.unwrap());
    assert_ne!(first_id, other_id.unwrap());
    drop(first);
    assert_eq!(
        first_id,
        second
            .request_raw(peer, "connection_id", &params)
            .await
            .unwrap()
    );
    server.stop().unwrap();
    server.stopped().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn private_invite_is_rejected_before_fedimint_client_use() {
    let invite = InviteCode::new(
        fedimint_core::util::SafeUrl::parse("https://example.com").unwrap(),
        fedimint_core::PeerId::from(0),
        FederationId::dummy(),
        Some("must-not-be-logged".to_owned()),
    );
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();

    assert!(matches!(
        wallet.join(&invite).await,
        Err(WalletError::PrivateInviteUnsupported)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_timeout_does_not_fence_same_process_retry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let invite = InviteCode::new(
        fedimint_core::util::SafeUrl::parse(&format!("http://{}", listener.local_addr().unwrap()))
            .unwrap(),
        fedimint_core::PeerId::from(0),
        FederationId::dummy(),
        None,
    );
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    let scope = ClientScope::Payment(invite.federation_id());

    for _ in 0..2 {
        assert!(matches!(
            wallet
                .join_inner(
                    &invite,
                    scope.clone(),
                    std::time::Duration::from_millis(10),
                    None,
                    OpenWait::Wait,
                )
                .await,
            Err(WalletError::JoinTimedOut { .. })
        ));
        assert!(!wallet.open_attempted.lock().await.contains(&scope));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn payment_join_is_retryable_until_its_open_is_fenced() {
    // Nothing listens on the invite's address, so the config download fails
    // before the wallet opens anything.
    let address = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let invite = InviteCode::new(
        fedimint_core::util::SafeUrl::parse(&format!("http://{address}")).unwrap(),
        fedimint_core::PeerId::from(0),
        FederationId::dummy(),
        None,
    );
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();

    let first = EcashWallet::join(&wallet, &invite.to_string()).await;
    assert!(matches!(first, Err(JoinError::Retryable(_))), "{first:?}");

    // Once an open of the scope has started in this process, the same failure
    // must be reported as needing a restart.
    wallet
        .open_attempted
        .lock()
        .await
        .insert(ClientScope::Payment(invite.federation_id()));
    let fenced = EcashWallet::join(&wallet, &invite.to_string()).await;
    assert!(
        matches!(fenced, Err(JoinError::RestartRequired(_))),
        "{fenced:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reservation_reuses_a_scope_mapping_missing_from_memory() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    // A join cancelled after its reservation committed never recorded the
    // prefix in memory; the retried join reserves again.
    assert_eq!(
        reserve_prefix(&wallet.database, &payment(1)).await.unwrap(),
        1
    );
    assert_eq!(
        reserve_prefix(&wallet.database, &payment(2)).await.unwrap(),
        2
    );
    assert_eq!(
        reserve_prefix(&wallet.database, &payment(1)).await.unwrap(),
        1
    );
    assert_eq!(
        reserve_prefix(&wallet.database, &payment(3)).await.unwrap(),
        3
    );
    drop(wallet);

    let reopened = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .expect("one scope is never mapped twice");
    assert_eq!(reopened.prefixes.read().await.get(&payment(1)), Some(&1));
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_root_excludes_concurrent_openers() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert!(
        Wallet::open(
            temp.path().to_owned(),
            &WalletSecret([42; 64]),
            WalletOrigin::Fresh
        )
        .await
        .is_err()
    );
    drop(wallet);
    Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn wallet_root_lock_open_does_not_truncate_existing_contents() {
    let temp = tempfile::tempdir().unwrap();
    let lock_path = temp.path().join(WALLET_LOCK_FILE);
    std::fs::write(&lock_path, b"operator sentinel").unwrap();
    let _wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(lock_path).unwrap(), b"operator sentinel");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn wallet_root_lock_does_not_follow_or_truncate_a_symlink() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("lock-target");
    std::fs::write(&target, b"must remain intact").unwrap();
    symlink(&target, temp.path().join(WALLET_LOCK_FILE)).unwrap();
    assert!(
        Wallet::open(
            temp.path().to_owned(),
            &WalletSecret([42; 64]),
            WalletOrigin::Fresh
        )
        .await
        .is_err()
    );
    assert_eq!(std::fs::read(target).unwrap(), b"must remain intact");
}

#[tokio::test(flavor = "multi_thread")]
async fn same_federation_join_is_excluded_while_unrelated_join_progresses() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Arc::new(
        Wallet::open(
            temp.path().to_owned(),
            &WalletSecret([42; 64]),
            WalletOrigin::Fresh,
        )
        .await
        .unwrap(),
    );
    let first = wallet.join_exclusion(payment(1)).await;
    let same = tokio::spawn({
        let wallet = wallet.clone();
        async move { wallet.join_exclusion(payment(1)).await }
    });
    tokio::task::yield_now().await;
    assert!(!same.is_finished());
    drop(wallet.join_exclusion(payment(2)).await);
    drop(first);
    tokio::time::timeout(std::time::Duration::from_secs(10), same)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reads_refuse_while_another_task_opens_the_client() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    let federation_id = federation_id(1);
    let invite = InviteCode::new(
        fedimint_core::util::SafeUrl::parse("https://example.com").unwrap(),
        fedimint_core::PeerId::from(0),
        federation_id,
        None,
    );
    let seat_id =
        fedi_decentralized_service_manifold_guardian::SeatId::new("01".repeat(32)).unwrap();
    let key = GuardianFeeAccountKey::from_secret_bytes(&[7; 32]);
    let _payment_opening = wallet
        .join_exclusion(ClientScope::Payment(federation_id))
        .await;
    let _guardian_opening = wallet
        .join_exclusion(ClientScope::Guardian {
            federation_id,
            seat_id: seat_id.to_string(),
        })
        .await;
    let quickly = std::time::Duration::from_millis(100);

    let payment =
        tokio::time::timeout(quickly, wallet.client_with(federation_id, OpenWait::Refuse))
            .await
            .expect("a status read does not wait for the open");
    assert!(matches!(
        payment,
        Err(WalletError::ClientOpening { federation_id: id, recovering: false })
            if id == federation_id
    ));
    let guardian = tokio::time::timeout(
        quickly,
        wallet.guardian_fee_client(&invite, &seat_id, &key, OpenWait::Refuse),
    )
    .await
    .expect("a guardian-fee status read does not wait for the open");
    assert!(matches!(
        guardian.unwrap_err().downcast_ref::<WalletError>(),
        Some(WalletError::ClientOpening { .. })
    ));

    // Acting on the client still waits for the open to finish.
    assert!(
        tokio::time::timeout(quickly, wallet.client_with(federation_id, OpenWait::Wait))
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_status_read_says_when_the_open_is_an_unfinished_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    let recovering = federation_id(1);
    let fresh = federation_id(2);
    for (federation_id, prefix, state) in [
        (
            recovering,
            1u64,
            InitState::Pending(InitMode::Recover { snapshot: None }),
        ),
        (fresh, 2u64, InitState::Complete(InitModeComplete::Fresh)),
    ] {
        let scope = ClientScope::Payment(federation_id);
        wallet.prefixes.write().await.insert(scope, prefix);
        let database = wallet
            .database
            .with_prefix(prefix.consensus_encode_to_vec());
        let mut dbtx = database.begin_transaction().await;
        dbtx.insert_entry(&ClientInitStateKey, &state).await;
        dbtx.commit_tx().await;
    }
    let _opening = [
        wallet
            .join_exclusion(ClientScope::Payment(recovering))
            .await,
        wallet.join_exclusion(ClientScope::Payment(fresh)).await,
    ];

    assert!(matches!(
        wallet.client_with(recovering, OpenWait::Refuse).await,
        Err(WalletError::ClientOpening {
            recovering: true,
            ..
        })
    ));
    assert!(matches!(
        wallet.client_with(fresh, OpenWait::Refuse).await,
        Err(WalletError::ClientOpening {
            recovering: false,
            ..
        })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reads_open_the_client_when_no_open_is_running() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    let federation_id = federation_id(1);

    // Nothing holds the exclusion, so the read goes on to look the
    // federation up rather than reporting an open in progress.
    assert!(matches!(
        wallet.client_with(federation_id, OpenWait::Refuse).await,
        Err(WalletError::UnknownFederation(id)) if id == federation_id
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn paid_quote_does_not_wait_for_payment_client_join() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    let federation_id = federation_id(1);
    let _joining = wallet
        .join_exclusion(ClientScope::Payment(federation_id))
        .await;

    let result = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        wallet.quote_locked(
            &fedi_decentralized_service_manifold_guardian::FederationId(federation_id.to_string()),
            mg_core::wallet::Msats(1_000),
            &[0; 32],
        ),
    )
    .await
    .expect("quote refuses instead of waiting on join exclusion");

    assert!(matches!(
        result,
        Err(LockedPaymentPrepareError::Unavailable)
    ));
}

#[test]
fn standard_double_derive_module_root_is_stable() {
    let global = DerivableSecret::new_root(&[42; 64], WALLET_SECRET_SALT);
    let derived = standard_module_root_secret(&global, federation_id(1), 4).to_random_bytes();
    assert_eq!(
        derived,
        [
            60, 212, 153, 17, 42, 106, 9, 134, 79, 190, 250, 74, 13, 242, 70, 188, 61, 132, 193,
            130, 31, 77, 39, 104, 17, 184, 92, 15, 95, 201, 132, 144,
        ]
    );
    // The guardian client's root is a separate identity label, not a variation
    // on the payment root; pinned so the two can never converge on one module
    // secret and collide their mint indices.
    let guardian = DerivableSecret::new_root(&[43; 64], WALLET_SECRET_SALT);
    assert_eq!(
        standard_module_root_secret(&guardian, federation_id(1), 4).to_random_bytes::<32>(),
        [
            81, 84, 13, 216, 49, 108, 109, 140, 151, 37, 237, 108, 130, 69, 123, 247, 148, 175,
            248, 252, 30, 196, 119, 146, 9, 204, 90, 32, 62, 33, 38, 224
        ]
    );
    assert_ne!(
        standard_module_root_secret(
            &guardian_scope_root(&guardian, "seat-a"),
            federation_id(1),
            4
        )
        .to_random_bytes::<32>(),
        standard_module_root_secret(
            &guardian_scope_root(&guardian, "seat-b"),
            federation_id(1),
            4
        )
        .to_random_bytes::<32>()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn prefix_mappings_persist_across_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let first = payment(1);
    let second = guardian(1, 2);
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(reserve_prefix(&wallet.database, &first).await.unwrap(), 1);
    assert_eq!(reserve_prefix(&wallet.database, &second).await.unwrap(), 2);
    drop(wallet);
    let reopened = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(reopened.prefixes.read().await.get(&first), Some(&1));
    assert_eq!(reopened.prefixes.read().await.get(&second), Some(&2));
}

#[tokio::test(flavor = "multi_thread")]
async fn reopen_keeps_guardian_scope_dormant_until_fee_operation() {
    let temp = tempfile::tempdir().unwrap();
    let scope = guardian(1, 2);
    let wallet = Wallet::open_guarding(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        &WalletSecret([43; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(reserve_prefix(&wallet.database, &scope).await.unwrap(), 1);
    drop(wallet);

    let reopened = Wallet::open_guarding(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        &WalletSecret([43; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(reopened.prefixes.read().await.get(&scope), Some(&1));
    assert!(reopened.federations.read().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn reopen_keeps_removed_payment_scope_dormant() {
    let temp = tempfile::tempdir().unwrap();
    let scope = payment(1);
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(reserve_prefix(&wallet.database, &scope).await.unwrap(), 1);
    drop(wallet);

    let reopened = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    assert_eq!(reopened.prefixes.read().await.get(&scope), Some(&1));
    assert!(reopened.federation_ids().await.is_empty());
    assert_eq!(
        reopened.retained_federation_ids().await,
        vec![scope.federation_id()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reserved_failed_join_prefix_is_never_reused() {
    let temp = tempfile::tempdir().unwrap();
    let wallet = Wallet::open(
        temp.path().to_owned(),
        &WalletSecret([42; 64]),
        WalletOrigin::Fresh,
    )
    .await
    .unwrap();
    // Joining can fail after reservation; the next federation must not get its state.
    assert_eq!(
        reserve_prefix(&wallet.database, &payment(1)).await.unwrap(),
        1
    );
    assert_eq!(
        reserve_prefix(&wallet.database, &payment(2)).await.unwrap(),
        2
    );
}

async fn test_database() -> (tempfile::TempDir, Database) {
    let temp = tempfile::tempdir().unwrap();
    let database = fedimint_rocksdb::RocksDb::build(temp.path().join("client.db"))
        .open()
        .await
        .unwrap()
        .into();
    (temp, database)
}

#[tokio::test(flavor = "multi_thread")]
async fn load_prefixes_rejects_reserved_zero_and_duplicates() {
    let (_temp, database) = test_database().await;
    let global = global_db(&database);
    let mut tx = global.begin_transaction().await;
    tx.raw_insert_bytes(&scope_key(0), &payment(1).consensus_encode_to_vec())
        .await
        .unwrap();
    tx.commit_tx().await;
    assert!(format!("{:#}", load_prefixes(&database).await.unwrap_err()).contains("prefix 0"));

    let (_temp, database) = test_database().await;
    let global = global_db(&database);
    let mut tx = global.begin_transaction().await;
    for prefix in [1, 2] {
        tx.raw_insert_bytes(&scope_key(prefix), &payment(1).consensus_encode_to_vec())
            .await
            .unwrap();
    }
    tx.commit_tx().await;
    assert!(format!("{:#}", load_prefixes(&database).await.unwrap_err()).contains("duplicate"));
}

#[test]
fn mismatched_prefix_federation_is_rejected() {
    let error = validate_scope_prefix(1, &payment(1), federation_id(2)).unwrap_err();
    assert!(format!("{error:#}").contains("client scope prefix 1 contains a different federation"));
}

#[tokio::test(start_paused = true)]
async fn recovery_stall_warnings_fire_only_while_no_module_advances() {
    use std::time::Duration;

    const INTERVAL: Duration = Duration::from_secs(300);
    let progress = |complete| RecoveryProgress {
        complete,
        total: 100,
    };

    // Module 1 advances at 1 and 4 minutes, then stays at 7/100.
    let (tx, rx) = futures::channel::mpsc::unbounded();
    tokio::spawn(async move {
        // Sent at 0 s, 60 s, 240 s, and an unchanged repeat at 640 s, which
        // is not progress.
        for (after_secs, complete) in [(0, 5), (60, 6), (180, 7), (400, 7)] {
            tokio::time::sleep(Duration::from_secs(after_secs)).await;
            tx.unbounded_send((1, progress(complete))).unwrap();
        }
        std::future::pending::<()>().await;
    });

    let started = tokio::time::Instant::now();
    let mut stalls = Vec::new();
    let result = wait_warning_on_stall(
        tokio::time::sleep(Duration::from_secs(21 * 60)),
        rx,
        INTERVAL,
        |stalled_for, latest| {
            stalls.push((
                started.elapsed().as_secs(),
                stalled_for.as_secs(),
                latest.get(&1).map(|p| p.complete),
            ));
        },
    )
    .await;

    assert_eq!(result, ());
    // The last change is at 240 s; the repeat at 640 s does not reset it.
    // Warnings come 5, 10 and 15 minutes after that change, each with the
    // time since it, until the wait ends at 21 minutes.
    assert_eq!(
        stalls,
        vec![
            (540, 300, Some(7)),
            (840, 600, Some(7)),
            (1140, 900, Some(7))
        ]
    );
}
