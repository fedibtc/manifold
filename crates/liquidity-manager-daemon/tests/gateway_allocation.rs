use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use bitcoin::secp256k1::{Secp256k1, SecretKey};
use bitcoin::{Address, CompressedPublicKey, Network};
use fedi_decentralized_service_liquidity_manager::{
    AbandonGatewayItemRequest, AdvertisementConfig, AllocationItemTarget, AttestationSummary,
    BitcoinNetwork, CancelAllocationRequest, CapacityConfig, CapacityMode,
    ChainObserverBackendView, ChainObserverConfigView, DurationSecs, FederationId,
    FundingPolicyConfig, GatewayApiUrl, GatewayConfigView, GatewayId, GatewayName,
    ItemAllocationStatus, ItemId, LiquidityFailureCode, ManualOperationStatus,
    ManualReviewResolution, ProviderPolicy, ReplenishmentConfig, ResolveManualReviewRequest,
    RetryFundingStepRequest, RpcEndpointAddress, RpcEndpointConfig, RpcEndpointId, RpcProtocolName,
    RpcTransport, SourceType, Timestamp, Url, WalletOperationType,
};
use tokio::sync::Mutex;

use super::*;
use crate::allocation_store::{
    GatewayAllocationStep, active_gateway_items, gateway_observation,
    load_allocation_status_by_federation,
};
use crate::gateway::{
    DepositClaimQuery, GatewayDepositClaim, GatewayFederationSnapshot, GatewaySnapshot,
};
use crate::manual_ops::{
    abandon_gateway_item_awaiting, abandon_gateway_item_with_database,
    cancel_allocation_with_database, resolve_manual_review_with_database_for_test,
    retry_funding_step_with_database,
};
use crate::test_support::{AllocationSeed, ItemSeed, test_sqlite_path};
use crate::wallet::{
    SyncedWalletStatus, TestFundsWallet, WalletOperationSync, apply_sync_update,
    mark_operation_failed, mark_operation_in_doubt, mark_withdrawal_broadcast,
    wallet_operation_for_item,
};

#[tokio::test]
async fn gateway_allocation_in_doubt_is_not_resubmitted() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-in-doubt")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    wallet.set_submit_in_doubt("lost gatewayd response").await;
    let gateway = FakeGateway::new(setup.network, regtest_address());

    let advanced = process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    assert_eq!(advanced, 1);
    assert_eq!(wallet.submitted_count().await, 1);

    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    assert_eq!(operation.status, WalletOperationStatus::InDoubt);

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    assert_eq!(wallet.submitted_count().await, 1);
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Running
    );
    Ok(())
}

async fn reserved_amount(database: &Database) -> anyhow::Result<Sats> {
    let mut tx = database.begin_write().await?;
    Ok(crate::wallet::active_reserved_amount_tx(&mut tx).await?)
}

/// A refusal is certain, so the operator can act on the item right away. It
/// is still a decision for them: nothing is sent again until they ask.
#[tokio::test]
async fn a_refused_funding_send_waits_for_the_operator_with_its_amount_reserved()
-> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-send-refused")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    wallet
        .set_submit_failed("available: 7 sat, needed: 25000 sat")
        .await;
    let gateway = FakeGateway::new(setup.network, regtest_address());
    let process = || {
        process_gateway_allocations_with(
            &database,
            &setup,
            &wallet,
            &gateway,
            crate::endpoint_policy::EndpointPolicy::AllowPrivate,
        )
    };
    let reserved_before = reserved_amount(&database).await?;
    assert!(reserved_before.0 >= 25_000);

    process().await?;
    process().await?;
    assert_eq!(wallet.submitted_count().await, 1);

    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    assert_eq!(operation.status, WalletOperationStatus::Failed);
    assert_eq!(
        operation.failure.expect("refusal recorded").message,
        "available: 7 sat, needed: 25000 sat"
    );
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::ActionRequired
    );
    let failure = status.item_statuses[0]
        .failure
        .as_ref()
        .expect("failure recorded");
    assert_eq!(failure.code, LiquidityFailureCode::WithdrawFailed);
    let reason = failure.reason.as_deref().expect("reason recorded");
    assert!(
        !reason.contains("sat"),
        "the requesting federation must not learn the provider's balance: {reason}"
    );
    assert_eq!(reserved_amount(&database).await?, reserved_before);

    wallet.set_submit_success("ab".repeat(32)).await;
    let retry = retry_funding_step_with_database(
        &database,
        RetryFundingStepRequest {
            federation_id: federation_id.clone(),
            item_id: Some(item_id.clone()),
            operation_id: None,
        },
    )
    .await?;
    assert_eq!(retry.status, ManualOperationStatus::Accepted);
    process().await?;
    assert_eq!(wallet.submitted_count().await, 2);
    let operation = crate::wallet::get_wallet_operation(&database, &operation.operation_id).await?;
    assert_eq!(operation.status, WalletOperationStatus::Broadcast);
    Ok(())
}

/// Chain evidence that settles the operation while the refused call is in
/// flight wins, and the item is not stopped underneath it.
#[tokio::test]
async fn a_refusal_does_not_stop_an_item_whose_operation_was_settled_meanwhile()
-> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-refused-after-evidence")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    wallet.set_submit_failed("insufficient funds").await;
    let (submit_started, submit_release) = wallet.pause_submission().await;
    let gateway = FakeGateway::new(setup.network, regtest_address());
    let worker = tokio::spawn({
        let database = database.clone();
        let setup = setup.clone();
        let wallet = wallet.clone();
        let gateway = gateway.clone();
        async move {
            process_gateway_allocations_with(
                &database,
                &setup,
                &wallet,
                &gateway,
                crate::endpoint_policy::EndpointPolicy::AllowPrivate,
            )
            .await
        }
    });

    submit_started.notified().await;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("operation is fenced");
    apply_sync_update(
        &database,
        &WalletOperationSync {
            operation_id: operation.operation_id.clone(),
            status: SyncedWalletStatus::Broadcast,
            txid: Some("cd".repeat(32)),
            confirmation_count: Some(0),
            amount: None,
            detail: None,
        },
    )
    .await?;
    submit_release.notify_one();
    worker.await??;

    let operation = crate::wallet::get_wallet_operation(&database, &operation.operation_id).await?;
    assert_eq!(operation.status, WalletOperationStatus::Broadcast);
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Running
    );
    Ok(())
}

/// This deliberately records the unsafe manual-recovery boundary: the test
/// wallet accepts the first send but loses its response, then an incorrect
/// `SafeToRetry` assertion makes the resumed worker submit again.
#[tokio::test]
async fn manual_safe_to_retry_resubmits_an_accepted_unknown_gateway_send() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-manual-retry-duplicate")).await?;
    let setup = test_setup_config();
    let (_federation_id, item_id) =
        seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    // `TestFundsWallet` records the prepared send before returning this
    // transport-style error, modelling an externally accepted send whose
    // response/txid FLIP did not receive.
    wallet
        .set_submit_in_doubt("accepted send; response lost")
        .await;
    let gateway = FakeGateway::new(setup.network, regtest_address());

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    assert_eq!(wallet.submitted_count().await, 1);
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    assert_eq!(operation.status, WalletOperationStatus::InDoubt);
    assert_eq!(operation.txid, None, "the first response was lost");

    assert!(
        crate::wallet::escalate_in_doubt_to_manual_review(
            &database,
            &operation.operation_id,
            0,
            "no chain or target-side evidence is available",
        )
        .await?
    );
    let operation = crate::wallet::get_wallet_operation(&database, &operation.operation_id).await?;
    assert_eq!(
        operation.status,
        WalletOperationStatus::ManualReviewRequired
    );

    let response = resolve_manual_review_with_database_for_test(
        &database,
        ResolveManualReviewRequest {
            operation_id: operation.operation_id.clone(),
            resolution: ManualReviewResolution::SafeToRetry,
            txid: None,
            reason: Some("mistakenly concluded the first send did not happen".to_owned()),
        },
    )
    .await?;
    assert_eq!(response.status, ManualOperationStatus::Accepted);
    assert_eq!(
        crate::wallet::get_wallet_operation(&database, &operation.operation_id)
            .await?
            .status,
        WalletOperationStatus::Pending
    );

    wallet.set_submit_success("second-send-txid").await;
    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    assert_eq!(
        wallet.submitted_count().await,
        2,
        "the resumed worker sent the persisted operation a second time"
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_winning_submission_race_prevents_send_and_stale_writes() -> anyhow::Result<()>
{
    let database = Database::connect(test_sqlite_path("gateway-cancel-wins-race")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let mut item = allocation_store::active_gateway_items(&database)
        .await?
        .pop()
        .expect("active item exists");
    item.step.deposit_address = Some(regtest_address());
    allocation_store::update_item_step(&database, &item_id, &item.step).await?;
    let operation = allocation_funding::ensure_wallet_operation(
        &database,
        &setup,
        &gateway_funding_step(&item),
    )
    .await?
    .expect("pending operation created");

    let cancelled = cancel_allocation_with_database(
        &database,
        CancelAllocationRequest {
            federation_id: federation_id.clone(),
            reason: Some("race winner".to_owned()),
        },
    )
    .await?;
    assert_eq!(cancelled.status, ManualOperationStatus::Accepted);

    allocation_funding::submit_funding_withdrawal(
        &database,
        &setup,
        &wallet,
        &gateway_funding_step(&item),
        &operation.operation_id,
    )
    .await?;
    assert_eq!(wallet.submitted_count().await, 0);

    allocation_store::fail_item(
        &database,
        &federation_id,
        &item_id,
        LiquidityFailureCode::WithdrawFailed,
        "stale worker failure",
    )
    .await?;
    item.step.gateway_connected = true;
    allocation_store::update_item_step(&database, &item_id, &item.step).await?;
    apply_sync_update(
        &database,
        &WalletOperationSync {
            operation_id: operation.operation_id.clone(),
            status: SyncedWalletStatus::Completed,
            txid: Some("stale-txid".to_owned()),
            confirmation_count: Some(1),
            amount: None,
            detail: None,
        },
    )
    .await?;
    mark_withdrawal_broadcast(&database, &operation.operation_id, "delayed-response-txid").await?;
    mark_operation_in_doubt(&database, &operation.operation_id, "delayed ambiguity").await?;
    mark_operation_failed(&database, &operation.operation_id, "delayed failure").await?;

    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Cancelled
    );
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Cancelled
    );
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("operation remains");
    assert_eq!(operation.status, WalletOperationStatus::Cancelled);
    assert_eq!(operation.txid, None);
    Ok(())
}

#[tokio::test]
async fn submission_fence_winning_race_makes_cancellation_reject() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-submit-wins-race")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let (submit_started, submit_release) = wallet.pause_submission().await;
    let gateway = FakeGateway::new(setup.network, regtest_address());
    let worker = tokio::spawn({
        let database = database.clone();
        let setup = setup.clone();
        let wallet = wallet.clone();
        let gateway = gateway.clone();
        async move {
            process_gateway_allocations_with(
                &database,
                &setup,
                &wallet,
                &gateway,
                crate::endpoint_policy::EndpointPolicy::AllowPrivate,
            )
            .await
        }
    });

    submit_started.notified().await;
    let cancellation = cancel_allocation_with_database(
        &database,
        CancelAllocationRequest {
            federation_id,
            reason: Some("too late".to_owned()),
        },
    )
    .await?;
    assert_eq!(cancellation.status, ManualOperationStatus::Rejected);
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("operation is fenced");
    assert_eq!(operation.status, WalletOperationStatus::InDoubt);

    submit_release.notify_one();
    worker.await??;
    assert_eq!(wallet.submitted_count().await, 1);
    Ok(())
}

#[tokio::test]
async fn completed_wallet_operation_persists_gateway_completion_evidence() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-completion")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    assert_eq!(operation.status, WalletOperationStatus::Broadcast);

    apply_sync_update(
        &database,
        &WalletOperationSync {
            operation_id: operation.operation_id.clone(),
            status: SyncedWalletStatus::Completed,
            txid: Some("txid-1".to_owned()),
            confirmation_count: Some(1),
            amount: None,
            detail: None,
        },
    )
    .await?;
    // The gateway's Fedimint client claims the output the funding operation
    // paid. This is the only credit that completes the item.
    gateway.claim_deposit("txid-1", 0, Sats(25_000)).await;
    gateway.set_balance("federation-1", Sats(25_000)).await;

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Completed
    );
    assert_eq!(status.item_statuses[0].fulfilled_amount, Some(Sats(25_000)));
    let evidence = status.item_statuses[0]
        .completion_evidence
        .as_ref()
        .expect("completion evidence exists");
    match evidence {
        fedi_decentralized_service_liquidity_manager::CompletionEvidence::Gateway(evidence) => {
            assert_eq!(evidence.gateway_id, setup.gateway.gateway_id);
            assert_eq!(evidence.fulfilled_amount, Sats(25_000));
            assert_eq!(evidence.observed_gateway_balance, Sats(25_000));
            assert_eq!(evidence.withdrawal_txid.as_deref(), Some("txid-1"));
            assert_eq!(evidence.wallet_operation_id, Some(operation.operation_id));
        }
        other => panic!("expected gateway evidence, got {other:?}"),
    }

    let list = allocation_store::list_allocations(
        &database,
        allocation_store::ListAllocationsStoreRequest {
            page: fedi_decentralized_service_liquidity_manager::PageRequest {
                cursor: None,
                limit: 10,
            },
            time_range: None,
        },
    )
    .await?;
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].federation_id, federation_id);

    let admin_detail =
        allocation_store::get_admin_allocation(&database, &list.items[0].federation_id).await?;
    assert_eq!(admin_detail.allocation.wallet_operations.len(), 1);
    assert!(admin_detail.allocation.failures.is_empty());
    Ok(())
}

/// A federation balance this item did not cause — e-cash held before the
/// gateway connected, or a concurrent deposit the gateway claimed — must not
/// complete it. Only a `deposit-confirmed` claim naming this item's own
/// funding txid is attribution; every aggregate-balance increase is not.
#[tokio::test]
async fn unrelated_target_credit_does_not_complete_gateway_item() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-unrelated-credit")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    // The federation holds far more than this item commits, and the gateway
    // claims another deposit entirely — the exact pairing the aggregate
    // inequality accepted.
    gateway.set_connect_balance(Sats(40_000)).await;

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    apply_sync_update(
        &database,
        &WalletOperationSync {
            operation_id: operation.operation_id.clone(),
            status: SyncedWalletStatus::Completed,
            txid: Some("txid-1".to_owned()),
            confirmation_count: Some(1),
            amount: None,
            detail: None,
        },
    )
    .await?;

    gateway.set_balance("federation-1", Sats(65_000)).await;
    gateway.claim_deposit("other-txid", 1, Sats(25_000)).await;
    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Running,
        "a credit that names another txid is not evidence for this item"
    );

    // The item completes once the gateway claims its own funding output.
    gateway.claim_deposit("txid-1", 0, Sats(25_000)).await;
    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Completed
    );
    Ok(())
}

/// One transaction can pay two items' deposit addresses in separate outputs,
/// so a shared txid is not attribution. Once chain observation has verified
/// which output this item's send paid, only a claim of that output completes
/// it.
#[tokio::test]
async fn claimed_output_index_gates_gateway_completion() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-claimed-vout")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");

    let funding_txid = operation.txid.clone().expect("the send was broadcast");

    // Chain evidence is the settlement writer for a funding send, and it
    // records the output index it verified.
    let claim = crate::wallet::claim_chain_evidence(
        &database,
        &operation.operation_id,
        &[crate::chain_observer::ChainOutputEvidence {
            txid: funding_txid.clone(),
            vout: 1,
            address: Some(regtest_address()),
            script_pubkey: String::new(),
            amount_sats: 25_000,
            confirmations: 6,
        }],
        1,
    )
    .await?;
    assert!(
        matches!(claim, crate::wallet::ChainEvidenceClaim::Applied(_)),
        "{claim:?}"
    );

    gateway.set_balance("federation-1", Sats(25_000)).await;
    gateway.claim_deposit(&funding_txid, 0, Sats(25_000)).await;
    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Running,
        "another output of the same transaction is not evidence for this item"
    );

    gateway.claim_deposit(&funding_txid, 1, Sats(25_000)).await;
    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Completed
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_wallet_operation_marks_gateway_item_failed() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-cancelled-wallet")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    sqlx::query("UPDATE wallet_operations SET status = 'cancelled' WHERE operation_id = ?")
        .bind(&operation.operation_id.0)
        .execute(database.pool())
        .await?;

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(status.item_statuses[0].status, ItemAllocationStatus::Failed);
    assert_eq!(
        status.item_statuses[0]
            .failure
            .as_ref()
            .map(|failure| failure.code.clone()),
        Some(LiquidityFailureCode::WithdrawFailed)
    );
    Ok(())
}

/// A withdrawal refused at prepare sends nothing and fails the item cleanly.
///
/// `submit_funding_withdrawal` distinguishes three endings, and this is the
/// only one that is certain: the backend refused before anything irreversible,
/// so the item can be failed outright rather than left in doubt. The other two
/// — in doubt, and broadcast — are pinned elsewhere.
///
/// Reaching it needs `TestFundsWallet::set_prepare_failed`: rejecting the
/// address does not work, because `validate_deposit_address` refuses a bad one
/// earlier in the pass, so the backend has to refuse a well-formed address.
#[tokio::test]
async fn a_withdrawal_refused_at_prepare_sends_nothing_and_fails_the_item() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-prepare-refused")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    wallet
        .set_prepare_failed("gatewayd refused to prepare")
        .await;

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;

    assert_eq!(
        wallet.submitted_count().await,
        0,
        "a refusal at prepare must not reach the backend"
    );

    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("the funding operation was created before the prepare attempt");
    assert_eq!(
        operation.status,
        WalletOperationStatus::Failed,
        "a refusal before the irreversible call is certain, so the operation \
         is failed rather than left in doubt"
    );

    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::ActionRequired
    );
    assert_eq!(
        status.item_statuses[0]
            .failure
            .as_ref()
            .map(|failure| failure.code.clone()),
        Some(LiquidityFailureCode::WithdrawFailed)
    );
    Ok(())
}

#[tokio::test]
async fn wrong_network_gateway_deposit_address_fails_before_withdrawal() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-wrong-network")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, address_for_network(Network::Bitcoin));

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    assert_eq!(wallet.submitted_count().await, 0);
    assert!(
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .is_none()
    );

    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::ActionRequired
    );
    assert_eq!(
        status.item_statuses[0]
            .failure
            .as_ref()
            .map(|failure| failure.code.clone()),
        Some(LiquidityFailureCode::GatewayAttachFailed)
    );
    Ok(())
}

/// The production policy has to reach the gateway attach path, not only
/// the target-client join: `connect_federation` hands the requester's
/// invite to the operator's gateway process, which dials the API URLs it
/// names. Being another process's socket does not make it another
/// process's exposure.
#[tokio::test]
async fn a_non_global_invite_endpoint_is_refused_before_the_gateway_dials() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-endpoint-policy")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());

    // The seeded invite names a loopback guardian, which is exactly the
    // substitution the finding describes once the policy is production.
    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::GlobalOnly,
    )
    .await?;

    assert_eq!(
        gateway.connect_attempts().await,
        0,
        "the refusal must land before the gateway is asked to attach"
    );
    assert_eq!(wallet.submitted_count().await, 0);
    assert!(
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .is_none()
    );

    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::ActionRequired
    );
    assert_eq!(
        status.item_statuses[0]
            .failure
            .as_ref()
            .map(|failure| failure.code.clone()),
        Some(LiquidityFailureCode::GatewayAttachFailed)
    );
    Ok(())
}

/// An address-class filter cannot stop a dial to a third-party global
/// host, so what is left to deny the requester is the *result*. The reason
/// travels back through `get_allocation_status`, so it must not
/// distinguish refused from timed out from wrong certificate.
#[tokio::test]
async fn an_attach_failure_does_not_report_the_dial_outcome() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-attach-oracle")).await?;
    let setup = test_setup_config();
    let (federation_id, _item_id) =
        seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway
        .set_connect_error("tcp connect to 203.0.113.7:8443: connection refused")
        .await;

    process_gateway_allocations_with(
        &database,
        &setup,
        &wallet,
        &gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;

    assert_eq!(gateway.connect_attempts().await, 1);
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::ActionRequired
    );
    let failure = status.item_statuses[0]
        .failure
        .as_ref()
        .expect("the item records a failure");
    assert_eq!(failure.code, LiquidityFailureCode::GatewayAttachFailed);
    let reason = failure.reason.clone().unwrap_or_default();
    for leak in [
        "203.0.113.7",
        "8443",
        "refused",
        "connect",
        "tcp",
        "certificate",
        "timed out",
    ] {
        assert!(
            !reason.to_lowercase().contains(leak),
            "the requester-visible reason discloses the dial outcome: {reason}"
        );
    }
    Ok(())
}

/// A wait long enough to deserve attention is recorded, and the item keeps
/// reconciling.
///
/// Missing confirmation does not establish that the deposit was lost: the
/// gateway may have been offline, resyncing, or behind on its log. So passing
/// the threshold raises the delay for an operator and changes nothing else.
/// The item stays active, the next pass reads the gateway's log again, and a
/// claim the gateway reports afterwards completes the item with no operator
/// action at all.
#[tokio::test]
async fn a_long_unattributed_wait_is_raised_without_stopping_reconciliation() -> anyhow::Result<()>
{
    let database = Database::connect(test_sqlite_path("gateway-attribution-delay")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;

    // The gateway has claimed nothing, but the send settled moments ago.
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    assert_eq!(
        sole_gateway_step(&database)
            .await?
            .attribution_overdue_since,
        None,
        "a wait shorter than the threshold is an ordinary wait"
    );

    backdate_operation_update(
        &database,
        &operation.operation_id.0,
        setup.funding_policy.gateway_claim_review_after_secs + 60,
    )
    .await?;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;

    assert!(
        sole_gateway_step(&database)
            .await?
            .attribution_overdue_since
            .is_some(),
        "a wait past the threshold is recorded for an operator"
    );
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Running,
        "the item stays active so the worker keeps reading the gateway's log"
    );

    // Evidence that arrives after the threshold still completes the item.
    gateway.set_balance("federation-1", Sats(65_000)).await;
    gateway.claim_deposit("txid-1", 0, Sats(25_000)).await;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;

    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Completed,
        "a claim reported after the threshold completes the item unaided"
    );
    Ok(())
}

/// Zero turns the notice off, and nothing else changes.
#[tokio::test]
async fn a_zero_review_threshold_raises_no_delay() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-attribution-off")).await?;
    let mut setup = test_setup_config();
    setup.funding_policy.gateway_claim_review_after_secs = 0;
    let (_federation_id, item_id) =
        seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;
    backdate_operation_update(&database, &operation.operation_id.0, 1_000_000).await?;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;

    assert_eq!(
        sole_gateway_step(&database)
            .await?
            .attribution_overdue_since,
        None
    );
    Ok(())
}

/// A gateway that cannot answer has said nothing about any item.
///
/// The outage is recorded once, dated from when it began, and no item is
/// touched by it. In particular it is not attribution: a gateway that is down
/// reports no claim, and reading that silence as "the deposit never arrived"
/// would turn every outage into a permanent verdict. When the gateway answers
/// again the item completes from the evidence it then reports.
#[tokio::test]
async fn an_unreachable_gateway_is_recorded_once_and_convicts_no_item() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-unreachable")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;
    // Long enough that attribution would count as overdue if anything had
    // actually reported on it.
    backdate_operation_update(
        &database,
        &operation.operation_id.0,
        setup.funding_policy.gateway_claim_review_after_secs + 60,
    )
    .await?;

    gateway.set_unreachable(true).await;
    assert_eq!(
        process_gateway_allocations_with(
            &database,
            &setup,
            &wallet,
            &gateway,
            crate::endpoint_policy::EndpointPolicy::AllowPrivate,
        )
        .await?,
        0,
        "an outage advances nothing"
    );

    let outage = gateway_observation(&database, &setup.gateway.gateway_id)
        .await?
        .expect("the outage is recorded");
    assert_eq!(outage.status, "unavailable");
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Running
    );
    assert_eq!(
        sole_gateway_step(&database)
            .await?
            .attribution_overdue_since,
        None,
        "an outage is not the gateway reporting that it has no such claim"
    );

    // A second pass leaves the recorded start alone, so the row keeps saying
    // how long this has been going on.
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    assert_eq!(
        gateway_observation(&database, &setup.gateway.gateway_id)
            .await?
            .expect("the outage is still recorded")
            .observed_at,
        outage.observed_at
    );

    gateway.set_unreachable(false).await;
    gateway.set_balance("federation-1", Sats(65_000)).await;
    gateway.claim_deposit("txid-1", 0, Sats(25_000)).await;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Completed,
        "the item completes from evidence the recovered gateway reports"
    );
    Ok(())
}

/// A gateway behind on the chain is in the same position as one that is down:
/// it has not read the deposits it is being asked about.
#[tokio::test]
async fn an_unsynced_gateway_advances_nothing_and_convicts_no_item() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-unsynced")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;
    backdate_operation_update(
        &database,
        &operation.operation_id.0,
        setup.funding_policy.gateway_claim_review_after_secs + 60,
    )
    .await?;

    gateway.set_synced_to_chain(false).await;
    assert_eq!(
        process_gateway_allocations_with(
            &database,
            &setup,
            &wallet,
            &gateway,
            crate::endpoint_policy::EndpointPolicy::AllowPrivate,
        )
        .await?,
        0
    );
    assert_eq!(
        gateway_observation(&database, &setup.gateway.gateway_id)
            .await?
            .expect("the condition is recorded")
            .status,
        "unavailable"
    );
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Running
    );
    assert_eq!(
        sole_gateway_step(&database)
            .await?
            .attribution_overdue_since,
        None
    );
    Ok(())
}

/// One resync is one outage, however many passes run during it.
///
/// Two workers read the same gateway on different schedules. If either records
/// a gateway that answers but has not caught up as usable, it overwrites the
/// outage row and its start time, and the next pass opens a fresh outage for
/// the same interruption. The operator then cannot tell how long the gateway
/// has been out, which is the one thing the record exists to say.
#[tokio::test]
async fn one_resync_stays_one_outage_across_both_workers() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-resync-one-outage")).await?;
    let setup = test_setup_config();
    let (_federation_id, _item_id) =
        seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;
    gateway.set_balance("federation-1", Sats(40_000)).await;

    gateway.set_synced_to_chain(false).await;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    // Age the record before the alternating passes. Immediate calls can all
    // land in one Unix second, which would hide a reset behind equality.
    backdate_gateway_observation(&database, &setup.gateway.gateway_id, 3_600).await?;
    let began = gateway_observation(&database, &setup.gateway.gateway_id)
        .await?
        .expect("the outage is recorded");
    assert_eq!(began.status, "unavailable");

    // The observation worker sees the same unsynced gateway. It must leave the
    // outage alone rather than record a live-looking state over it.
    observe_configured_gateway_with(&database, &setup, &gateway).await?;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    observe_configured_gateway_with(&database, &setup, &gateway).await?;

    let during = gateway_observation(&database, &setup.gateway.gateway_id)
        .await?
        .expect("the outage is still recorded");
    assert_eq!(during.status, "unavailable");
    assert_eq!(
        during.observed_at, began.observed_at,
        "the outage keeps the time it began, so its length stays readable"
    );

    // Catching up is the recovery, and only then does the row follow the
    // gateway's own state again.
    gateway.set_synced_to_chain(true).await;
    observe_configured_gateway_with(&database, &setup, &gateway).await?;
    let recovered = gateway_observation(&database, &setup.gateway.gateway_id)
        .await?
        .expect("the gateway is observed");
    assert_ne!(
        recovered.status, "unavailable",
        "a caught-up gateway is recorded by its own state"
    );
    assert!(
        !active_gateway_items(&database).await?.is_empty(),
        "the item waited through the resync rather than being convicted by it"
    );
    assert!(
        sole_gateway_step(&database)
            .await?
            .attribution_overdue_since
            .is_none(),
        "a resync is not the gateway reporting that it has no such claim"
    );
    Ok(())
}

/// Abandonment is the operator's decision about a wait FLIP reported, so it is
/// admitted only once FLIP has recorded the item as overdue.
///
/// An item still inside the review threshold is simply in progress. Writing it
/// off there would give up on funding the gateway may be about to attribute.
#[tokio::test]
async fn abandoning_an_item_flip_has_not_reported_is_refused() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-abandon-early")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;

    let response = abandon_gateway_item_with_database(
        &database,
        AbandonGatewayItemRequest {
            federation_id: federation_id.clone(),
            reason: "gateway database replaced".to_owned(),
        },
    )
    .await?;

    assert_eq!(response.status, ManualOperationStatus::Rejected);
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Running
    );
    Ok(())
}

/// Writing off delivered funds needs a reason on the record.
#[tokio::test]
async fn abandoning_without_a_reason_is_refused() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-abandon-no-reason")).await?;
    let setup = test_setup_config();
    let (federation_id, _item_id) =
        seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;

    let response = abandon_gateway_item_with_database(
        &database,
        AbandonGatewayItemRequest {
            federation_id,
            reason: "   ".to_owned(),
        },
    )
    .await?;

    assert_eq!(response.status, ManualOperationStatus::Rejected);
    Ok(())
}

/// Once FLIP has reported the wait, the operator can write the item off, and
/// the reservation it held is released.
///
/// The failure code is its own, not the one a gateway that could not be
/// attached before any value was sent carries: value reached the gateway here,
/// and the two situations call for opposite remediation.
#[tokio::test]
async fn abandoning_a_reported_item_releases_its_reservation() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-abandon-reported")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;
    backdate_operation_update(
        &database,
        &operation.operation_id.0,
        setup.funding_policy.gateway_claim_review_after_secs + 60,
    )
    .await?;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    assert!(
        sole_gateway_step(&database)
            .await?
            .attribution_overdue_since
            .is_some(),
        "the wait is reported before the operator decides anything"
    );

    let response = abandon_gateway_item_with_database(
        &database,
        AbandonGatewayItemRequest {
            federation_id: federation_id.clone(),
            reason: "gateway database replaced; deposit confirmed on chain".to_owned(),
        },
    )
    .await?;

    assert_eq!(response.status, ManualOperationStatus::Accepted);
    assert_eq!(response.abandoned_amount, Some(Sats(25_000)));

    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(status.item_statuses[0].status, ItemAllocationStatus::Failed);
    // The write-off carries a code every already-installed app can read. A
    // reader that meets a code it does not know refuses the whole item, so the
    // reserved `GatewayAttributionAbandoned` waits until tolerant builds are
    // the ones in the field. Until then the operator's reason carries the
    // distinction.
    let failure = status.item_statuses[0]
        .failure
        .as_ref()
        .expect("the write-off is recorded");
    assert_eq!(failure.code, LiquidityFailureCode::GatewayAttachFailed);
    assert!(
        failure
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("wrote off")),
        "the reason says a delivery was written off, not that an attach failed"
    );
    assert!(
        active_gateway_items(&database).await?.is_empty(),
        "a failed item no longer reserves capacity"
    );

    // The item now holds no reservation, so there is nothing left to write
    // off. A repeat must not record a second write-off of the same value.
    let repeat = abandon_gateway_item_with_database(
        &database,
        AbandonGatewayItemRequest {
            federation_id: federation_id.clone(),
            reason: "same operator, second attempt".to_owned(),
        },
    )
    .await?;
    assert_eq!(repeat.status, ManualOperationStatus::Rejected);
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Failed
    );
    Ok(())
}

/// A late claim completes an overdue item, and completion is final.
///
/// Completion does not clear the overdue marker, so the item still carries the
/// evidence that it was once overdue. Abandonment must not read that marker as
/// permission to rewrite a settled outcome: the value is accounted for, the
/// reservation is already released, and a write-off here would replace a real
/// completion with one that never happened.
#[tokio::test]
async fn abandoning_an_item_that_completed_after_going_overdue_is_refused() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-abandon-completed")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;
    backdate_operation_update(
        &database,
        &operation.operation_id.0,
        setup.funding_policy.gateway_claim_review_after_secs + 60,
    )
    .await?;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;

    // The gateway reports the claim after the wait was raised, so the item
    // completes on its own.
    gateway.set_balance("federation-1", Sats(65_000)).await;
    gateway.claim_deposit("txid-1", 0, Sats(25_000)).await;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Completed
    );

    let response = abandon_gateway_item_with_database(
        &database,
        AbandonGatewayItemRequest {
            federation_id: federation_id.clone(),
            reason: "operator acting on a stale dashboard".to_owned(),
        },
    )
    .await?;

    assert_eq!(response.status, ManualOperationStatus::Rejected);
    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Completed,
        "a completed item keeps its outcome"
    );
    assert!(
        status.item_statuses[0].failure.is_none(),
        "a completed item records no write-off"
    );
    Ok(())
}

/// A claim that lands while abandonment is in flight keeps the completion.
///
/// Abandonment reads the item, judges it eligible, and only then takes its
/// write transaction. A late claim can complete the item inside that window,
/// and completion leaves the overdue marker in place, so every check made on
/// the value that was read still passes. Only the update's own status predicate
/// can refuse at that point, and this is the interleaving that exercises it:
/// with the predicate removed, the earlier check would still admit the request
/// and the write would overwrite a real completion.
#[tokio::test]
async fn a_claim_completing_mid_abandonment_keeps_the_completion() -> anyhow::Result<()> {
    let database = Database::connect(test_sqlite_path("gateway-abandon-interleaved")).await?;
    let setup = test_setup_config();
    let (federation_id, item_id) = seed_gateway_allocation(&database, &setup, Sats(25_000)).await?;
    let wallet = TestFundsWallet::new(setup.network, Sats(100_000), regtest_address());
    let gateway = FakeGateway::new(setup.network, regtest_address());
    gateway.set_connect_balance(Sats(40_000)).await;

    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    let operation =
        wallet_operation_for_item(&database, WalletOperationType::GatewayFunding, &item_id)
            .await?
            .expect("wallet operation exists");
    settle_funding_send(&database, &operation.operation_id.0, "txid-1").await?;
    backdate_operation_update(
        &database,
        &operation.operation_id.0,
        setup.funding_policy.gateway_claim_review_after_secs + 60,
    )
    .await?;
    run_gateway_pass(&database, &setup, &wallet, &gateway).await?;
    assert_eq!(
        sole_item_status(&database, &federation_id).await?,
        ItemAllocationStatus::Running,
        "the item is eligible for abandonment when the operator asks"
    );

    // The gateway reports the claim after abandonment has read the item and
    // before it takes the write transaction.
    let outcome = abandon_gateway_item_awaiting(
        &database,
        AbandonGatewayItemRequest {
            federation_id: federation_id.clone(),
            reason: "operator acting on a view that is about to go stale".to_owned(),
        },
        || async {
            gateway.set_balance("federation-1", Sats(65_000)).await;
            gateway.claim_deposit("txid-1", 0, Sats(25_000)).await;
            process_gateway_allocations_with(
                &database,
                &setup,
                &wallet,
                &gateway,
                crate::endpoint_policy::EndpointPolicy::AllowPrivate,
            )
            .await?;
            assert_eq!(
                sole_item_status(&database, &federation_id)
                    .await
                    .expect("status"),
                ItemAllocationStatus::Completed,
                "the claim completed the item inside the window"
            );
            Ok(())
        },
    )
    .await;

    assert!(
        outcome.is_err(),
        "abandonment must not report success against an item that completed under it"
    );

    let status = load_allocation_status_by_federation(&database, &federation_id)
        .await?
        .expect("allocation status exists");
    assert_eq!(
        status.item_statuses[0].status,
        ItemAllocationStatus::Completed,
        "the completion stands"
    );
    assert_eq!(
        status.item_statuses[0].fulfilled_amount,
        Some(Sats(25_000)),
        "the fulfilled accounting is untouched"
    );
    assert!(
        status.item_statuses[0].failure.is_none(),
        "no write-off is recorded against a completed item"
    );
    assert_eq!(
        accepted_abandon_audits(&database).await?,
        0,
        "no accepted write-off is audited"
    );
    Ok(())
}

/// How many accepted `abandon_gateway_item` outcomes the audit log holds.
async fn accepted_abandon_audits(database: &Database) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE action = ? \
         AND detail_json LIKE '%\"outcome\":\"accepted\"%'",
    )
    .bind("abandon_gateway_item")
    .fetch_one(database.pool())
    .await?;
    Ok(count)
}

async fn run_gateway_pass(
    database: &Database,
    setup: &SetupConfigView,
    wallet: &TestFundsWallet,
    gateway: &FakeGateway,
) -> anyhow::Result<()> {
    process_gateway_allocations_with(
        database,
        setup,
        wallet,
        gateway,
        crate::endpoint_policy::EndpointPolicy::AllowPrivate,
    )
    .await?;
    Ok(())
}

async fn settle_funding_send(
    database: &Database,
    operation_id: &str,
    txid: &str,
) -> anyhow::Result<()> {
    apply_sync_update(
        database,
        &WalletOperationSync {
            operation_id: WalletOperationId(operation_id.to_owned()),
            status: SyncedWalletStatus::Completed,
            txid: Some(txid.to_owned()),
            confirmation_count: Some(1),
            amount: None,
            detail: None,
        },
    )
    .await?;
    Ok(())
}

/// Ages the gateway observation row, so a reset shows as a changed timestamp
/// rather than hiding inside the same Unix second.
async fn backdate_gateway_observation(
    database: &Database,
    gateway_id: &GatewayId,
    seconds: u64,
) -> anyhow::Result<()> {
    // Through the store, so the recorded time moves wherever the row keeps it
    // rather than only in the column a reader might not use.
    let mut observation = gateway_observation(database, gateway_id)
        .await?
        .expect("an observation to backdate");
    observation.observed_at = Timestamp(observation.observed_at.0.saturating_sub(seconds));
    crate::allocation_store::upsert_gateway_observation(database, &observation).await?;
    Ok(())
}

/// Ages the operation the way waiting would, without making the test wait.
async fn backdate_operation_update(
    database: &Database,
    operation_id: &str,
    seconds: u64,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE wallet_operations SET updated_at = unixepoch() - ? WHERE operation_id = ?")
        .bind(i64::try_from(seconds)?)
        .bind(operation_id)
        .execute(database.pool())
        .await?;
    Ok(())
}

async fn sole_gateway_step(database: &Database) -> anyhow::Result<GatewayAllocationStep> {
    let items = active_gateway_items(database).await?;
    let [item] = items.as_slice() else {
        anyhow::bail!("expected exactly one active gateway item");
    };
    Ok(item.step.clone())
}

async fn sole_item_status(
    database: &Database,
    federation_id: &FederationId,
) -> anyhow::Result<ItemAllocationStatus> {
    let status = load_allocation_status_by_federation(database, federation_id)
        .await?
        .expect("allocation status exists");
    let [item] = status.item_statuses.as_slice() else {
        anyhow::bail!("expected exactly one seeded item");
    };
    Ok(item.status)
}

async fn seed_gateway_allocation(
    database: &Database,
    setup: &SetupConfigView,
    amount: Sats,
) -> anyhow::Result<(FederationId, ItemId)> {
    let federation_id = FederationId("federation-1".to_owned());
    let item_id = allocation_store::item_id(&federation_id, SourceType::Gateway);
    AllocationSeed {
        federation_id: federation_id.clone(),
        network: setup.network.to_string(),
        committed_amount: amount,
        reserved_amount: amount,
        items: vec![ItemSeed {
            source_type: SourceType::Gateway,
            committed_amount: amount,
            reserved_amount: amount,
            item_target: Some(AllocationItemTarget::Gateway {
                item_id: item_id.clone(),
                gateway_id: setup.gateway.gateway_id.clone(),
                gateway_name: setup.gateway.gateway_name.clone(),
                amount,
            }),
            ..ItemSeed::default()
        }],
        ..AllocationSeed::default()
    }
    .insert(database)
    .await?;
    Ok((federation_id, item_id))
}

fn test_setup_config() -> SetupConfigView {
    SetupConfigView {
        network: BitcoinNetwork::Regtest,
        gateway: GatewayConfigView {
            gateway_id: GatewayId("gateway-1".to_owned()),
            gateway_name: GatewayName("Gateway One".to_owned()),
            admin_url: "http://127.0.0.1:8175".to_owned(),
            has_admin_credential: true,
            identity_metadata: Vec::new(),
        },
        chain_observer: ChainObserverConfigView {
            backend: ChainObserverBackendView::Esplora {
                url: Url("http://127.0.0.1:3002".to_owned()),
            },
        },
        relays: Vec::new(),
        capacity: CapacityConfig {
            mode: CapacityMode::AvailableFunds,
            explicit_cap: None,
            supported_sources: vec![SourceType::Gateway],
        },
        funding_policy: FundingPolicyConfig::defaults_for_network(BitcoinNetwork::Regtest),
        replenishment: ReplenishmentConfig {
            warning_threshold: Sats(10_000),
            critical_threshold: Sats(5_000),
        },
        advertised_endpoint: RpcEndpointConfig {
            endpoint_id: Some(RpcEndpointId("endpoint-1".to_owned())),
            transport: RpcTransport::Iroh,
            address: RpcEndpointAddress("iroh-node-id".to_owned()),
            discovery_hints: Vec::new(),
            rpc_protocol_name: RpcProtocolName("fedi/flip/public-liquidity/1".to_owned()),
        },
        advertisement: AdvertisementConfig {
            republish_interval: DurationSecs(600),
            ready_advertisement_enabled: true,
        },
        provider_display: None,
        policy: ProviderPolicy {
            accepted_attester_policies: Vec::new(),
            supported_networks: vec![BitcoinNetwork::Regtest],
        },
        attestation_summary: AttestationSummary::default(),
    }
}

fn regtest_address() -> String {
    address_for_network(Network::Regtest)
}

fn address_for_network(network: Network) -> String {
    let secp = Secp256k1::new();
    let secret_key = SecretKey::from_slice(&[1_u8; 32]).expect("valid test secret key");
    let public_key = CompressedPublicKey(bitcoin::secp256k1::PublicKey::from_secret_key(
        &secp,
        &secret_key,
    ));
    Address::p2wpkh(&public_key, network).to_string()
}

#[derive(Clone, Debug)]
struct FakeGateway {
    inner: Arc<Mutex<FakeGatewayState>>,
}

#[derive(Clone, Debug)]
struct FakeGatewayState {
    network: BitcoinNetwork,
    synced_to_chain: bool,
    deposit_address: String,
    federations: BTreeMap<String, Sats>,
    connect_balance: Sats,
    connect_error: Option<String>,
    connect_attempts: usize,
    deposit_claims: Vec<GatewayDepositClaim>,
    unreachable: bool,
}

impl FakeGateway {
    fn new(network: BitcoinNetwork, deposit_address: String) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeGatewayState {
                network,
                synced_to_chain: true,
                deposit_address,
                federations: BTreeMap::new(),
                connect_balance: Sats(0),
                connect_error: None,
                connect_attempts: 0,
                deposit_claims: Vec::new(),
                unreachable: false,
            })),
        }
    }

    async fn set_balance(&self, federation_id: &str, balance: Sats) {
        self.inner
            .lock()
            .await
            .federations
            .insert(federation_id.to_owned(), balance);
    }

    /// Balance the federation already holds when the gateway connects to it.
    /// `connect_federation` reports `balance_msat` for a federation the
    /// gateway may have joined or recovered earlier, so this is not
    /// necessarily zero.
    async fn set_connect_balance(&self, balance: Sats) {
        self.inner.lock().await.connect_balance = balance;
    }

    /// Makes every read fail, as a stopped or unroutable gatewayd does.
    async fn set_unreachable(&self, unreachable: bool) {
        self.inner.lock().await.unreachable = unreachable;
    }

    /// Reports whether gatewayd has caught up with the chain.
    async fn set_synced_to_chain(&self, synced: bool) {
        self.inner.lock().await.synced_to_chain = synced;
    }

    /// Makes the attach fail with the kind of detail a real dial produces.
    async fn set_connect_error(&self, error: &str) {
        self.inner.lock().await.connect_error = Some(error.to_owned());
    }

    async fn connect_attempts(&self) -> usize {
        self.inner.lock().await.connect_attempts
    }

    /// Reports a deposit the gateway's Fedimint client has claimed.
    async fn claim_deposit(&self, txid: &str, out_idx: u32, amount: Sats) {
        self.inner
            .lock()
            .await
            .deposit_claims
            .push(GatewayDepositClaim {
                txid: txid.to_owned(),
                out_idx,
                amount,
            });
    }
}

#[async_trait]
impl GatewayClient for FakeGateway {
    async fn gateway_info(&self) -> anyhow::Result<GatewaySnapshot> {
        let state = self.inner.lock().await;
        if state.unreachable {
            anyhow::bail!("connection refused");
        }
        Ok(GatewaySnapshot {
            state: "running".to_owned(),
            network: state.network,
            synced_to_chain: state.synced_to_chain,
            gateway_api: GatewayApiUrl::try_from("https://gateway.example").unwrap(),
            federations: state
                .federations
                .iter()
                .map(|(federation_id, balance)| GatewayFederationSnapshot {
                    federation_id: federation_id.clone(),
                    balance: *balance,
                })
                .collect(),
        })
    }

    async fn connect_federation(
        &self,
        _invite_code: &str,
    ) -> anyhow::Result<GatewayFederationSnapshot> {
        let mut state = self.inner.lock().await;
        state.connect_attempts += 1;
        if let Some(error) = state.connect_error.clone() {
            anyhow::bail!(error);
        }
        let connect_balance = state.connect_balance;
        let balance = *state
            .federations
            .entry("federation-1".to_owned())
            .or_insert(connect_balance);
        Ok(GatewayFederationSnapshot {
            federation_id: "federation-1".to_owned(),
            balance,
        })
    }

    async fn deposit_address(
        &self,
        _federation_id: &str,
        _expected_network: BitcoinNetwork,
    ) -> anyhow::Result<String> {
        Ok(self.inner.lock().await.deposit_address.clone())
    }

    async fn recheck_deposit_address(
        &self,
        _federation_id: &str,
        _address: &str,
        _expected_network: BitcoinNetwork,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn find_deposit_claim(
        &self,
        _federation_id: &str,
        query: &DepositClaimQuery<'_>,
    ) -> anyhow::Result<Option<GatewayDepositClaim>> {
        Ok(self
            .inner
            .lock()
            .await
            .deposit_claims
            .iter()
            .find(|claim| query.matches(claim))
            .cloned())
    }
}
