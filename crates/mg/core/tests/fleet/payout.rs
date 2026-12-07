//! The feature policy's `ecash_payouts_disabled` switch at the fleet's payout
//! verbs: it refuses new ecash payouts and leaves Lightning payouts and the
//! ecash payouts already issued alone.

use std::collections::BTreeMap;
use std::sync::Mutex;

use anyhow::Context as _;
use fedi_decentralized_domain::{AdmittedFeaturePolicy, FeatureConfigContent};
use fedi_decentralized_service_manifold_guardian::{
    InviteCode, LockedBlindedSignature, PaymentTerms, QuoteTerms, RefundIssuance, RefundTransaction,
};
use tokio::sync::watch;

use super::*;
use crate::fleet::payout::EcashPayoutsDisabled;
use crate::payout_wire::{
    EcashPayoutStateWire, EcashPayoutsWire, PayoutJobOperationWire, PayoutJobStatusWire,
    PayoutJobWire, PayoutMethodWire, PayoutNativeStatusWire, PayoutScopeWire,
    WalletDrainStatusWire,
};
use crate::wallet::{EcashPayoutWorker, EcashWallet, PayoutRail, PayoutRequestId};

/// A payout ledger in memory: an ecash sweep issues a token at once, a
/// cancel reclaims it, and every call is recorded.
#[derive(Default)]
struct FakePayouts {
    jobs: Mutex<BTreeMap<String, (PayoutJobWire, EcashPayoutStateWire)>>,
    calls: Mutex<Vec<&'static str>>,
}

impl FakePayouts {
    fn record(&self, call: &'static str) {
        self.calls.lock().unwrap().push(call);
    }
    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
    fn status(&self, request_id: &PayoutRequestId) -> anyhow::Result<PayoutJobStatusWire> {
        let jobs = self.jobs.lock().unwrap();
        let (job, state) = jobs
            .get(request_id.as_str())
            .context("unknown payout request id")?;
        Ok(PayoutJobStatusWire {
            job: job.clone(),
            native: PayoutNativeStatusWire::Ecash {
                ecash: Some(state.clone()),
            },
        })
    }
}

#[async_trait::async_trait]
impl EcashPayoutWorker for FakePayouts {
    async fn sweep_payment_fees(
        &self,
        federation_id: &FederationId,
        request_id: &PayoutRequestId,
        rail: PayoutRail,
    ) -> anyhow::Result<PayoutJobWire> {
        self.record("sweep_payment_fees");
        let job = PayoutJobWire {
            request_id: request_id.clone(),
            scope: PayoutScopeWire::PaymentFederation {
                federation_id: federation_id.clone(),
            },
            method: match rail {
                PayoutRail::Lightning => PayoutMethodWire::Lightning {
                    destination: "operator@example.com".to_owned(),
                },
                PayoutRail::Ecash => PayoutMethodWire::Ecash,
            },
            operation: Some(PayoutJobOperationWire {
                operation_id: format!("op-{}", request_id.as_str()),
                amount_msat: 1_000,
                capped: None,
                committed_at_ms: 1,
                confirmed_at_ms: None,
            }),
            created_at_ms: 1,
        };
        self.jobs.lock().unwrap().insert(
            request_id.as_str().to_owned(),
            (job.clone(), EcashPayoutStateWire::Issued { token: None }),
        );
        Ok(job)
    }
    async fn sweep_guardian_fees(
        &self,
        _: &InviteCode,
        _: &SeatId,
        _: &PayoutRequestId,
        _: PayoutRail,
    ) -> anyhow::Result<PayoutJobWire> {
        self.record("sweep_guardian_fees");
        anyhow::bail!("not used")
    }
    async fn resume_guardian_sweep(
        &self,
        _: &SeatId,
        _: &PayoutRequestId,
        _: PayoutRail,
    ) -> anyhow::Result<Option<PayoutJobWire>> {
        self.record("resume_guardian_sweep");
        Ok(None)
    }
    async fn confirm_ecash_payout(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobWire> {
        self.record("confirm_ecash_payout");
        Ok(self.status(request_id)?.job)
    }
    async fn cancel_ecash_payout(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobStatusWire> {
        self.record("cancel_ecash_payout");
        if let Some((_, state)) = self.jobs.lock().unwrap().get_mut(request_id.as_str()) {
            *state = EcashPayoutStateWire::Reclaimed;
        }
        self.status(request_id)
    }
    async fn list_payouts(&self) -> anyhow::Result<Vec<PayoutJobStatusWire>> {
        self.record("list_payouts");
        let ids: Vec<String> = self.jobs.lock().unwrap().keys().cloned().collect();
        ids.iter()
            .map(|id| self.status(&id.parse().unwrap()))
            .collect()
    }
    async fn payout_status(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobStatusWire> {
        self.record("payout_status");
        self.status(request_id)
    }
    async fn await_payout(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobStatusWire> {
        self.record("await_payout");
        self.status(request_id)
    }
    async fn payment_drain_status(&self, _: &FederationId) -> WalletDrainStatusWire {
        WalletDrainStatusWire::unavailable()
    }
    async fn guardian_drain_status(
        &self,
        _: &InviteCode,
        _: &SeatId,
    ) -> anyhow::Result<WalletDrainStatusWire> {
        Ok(WalletDrainStatusWire::unavailable())
    }
}

/// [`NoWallet`] whose payout worker is a shared [`FakePayouts`].
struct PayoutsWallet(Arc<FakePayouts>);

#[async_trait::async_trait]
impl EcashWallet for PayoutsWallet {
    fn start_payout_worker(
        self: Arc<Self>,
        _db: Db,
        _guardian_key: Arc<
            dyn Fn(&SeatId) -> crate::guardian_fee::GuardianFeeAccountKey + Send + Sync,
        >,
    ) -> Arc<dyn EcashPayoutWorker> {
        self.0.clone()
    }
    async fn quote_locked(
        &self,
        federation_id: &FederationId,
        price: crate::wallet::Msats,
        quote_nonce: &[u8; 32],
    ) -> Result<PaymentTerms, crate::wallet::LockedPaymentPrepareError> {
        NoWallet
            .quote_locked(federation_id, price, quote_nonce)
            .await
    }
    async fn validate_quote_refund(
        &self,
        payment: &PaymentTerms,
        refund: &RefundIssuance,
    ) -> Result<(), crate::wallet::LockedPaymentPrepareError> {
        NoWallet.validate_quote_refund(payment, refund).await
    }
    async fn verify_locked(
        &self,
        quote_id: &QuoteId,
        terms: &QuoteTerms,
        payment_signatures: &[LockedBlindedSignature],
    ) -> Result<crate::wallet::VerifiedLockedPayment, crate::wallet::LockedPaymentPrepareError>
    {
        NoWallet
            .verify_locked(quote_id, terms, payment_signatures)
            .await
    }
    async fn submit_refund_transaction(
        &self,
        federation_id: &FederationId,
        transaction: &RefundTransaction,
    ) -> anyhow::Result<()> {
        NoWallet
            .submit_refund_transaction(federation_id, transaction)
            .await
    }
    async fn receivable(&self, federation_id: &FederationId) -> bool {
        NoWallet.receivable(federation_id).await
    }
    async fn joined_federation_ids(&self) -> Vec<FederationId> {
        NoWallet.joined_federation_ids().await
    }
    async fn retained_federation_ids(&self) -> Vec<FederationId> {
        NoWallet.retained_federation_ids().await
    }
    async fn join(&self, invite_code: &str) -> Result<FederationId, crate::wallet::JoinError> {
        NoWallet.join(invite_code).await
    }
}

fn feature_policy(field: &str) -> AdmittedFeaturePolicy {
    serde_json::from_str::<FeatureConfigContent>(&format!(
        r#"{{"version":1,"fman_version":"99.0.0"{field}}}"#
    ))
    .unwrap()
    .features
    .admit()
    .unwrap()
}

#[tokio::test]
async fn the_switch_refuses_new_ecash_payouts_and_keeps_issued_ones_reclaimable() {
    let temp = TempDir::new().unwrap();
    let payouts = Arc::new(FakePayouts::default());
    let fleet = open_fleet(
        config(&temp, 1, reserved_port_base(1)).await,
        Arc::new(PayoutsWallet(payouts.clone())),
    )
    .await
    .unwrap();
    let (publish, policies) = watch::channel(None);
    fleet.bind_feature_policy(policies);
    let federation = FederationId("f".repeat(64));
    let request = |name: &str| -> PayoutRequestId { name.parse().unwrap() };

    // No policy yet, then one without the switch: ecash payouts are on.
    assert_eq!(fleet.ecash_payouts(), EcashPayoutsWire::Enabled);
    publish.send_replace(Some(feature_policy("")));
    let issued = request("issued-before-the-switch");
    fleet
        .payout_payment_fees(&federation, &issued, PayoutRail::Ecash)
        .await
        .unwrap();

    // The policy the running MG admits next turns them off.
    publish.send_replace(Some(feature_policy(r#","ecash_payouts_disabled":true"#)));
    let calls_before = payouts.calls();
    let refused = fleet
        .payout_payment_fees(&federation, &request("new-ecash"), PayoutRail::Ecash)
        .await
        .unwrap_err();
    assert!(refused.is::<EcashPayoutsDisabled>(), "{refused:#}");
    assert_eq!(
        crate::admin::AdminError::from_error(&refused).message,
        "ecash payouts are turned off for now; withdraw over Lightning instead"
    );
    // A retry of the issued request is refused too, and a guardian-fee
    // payout is refused before the seat is even looked up.
    assert!(
        fleet
            .payout_payment_fees(&federation, &issued, PayoutRail::Ecash)
            .await
            .unwrap_err()
            .is::<EcashPayoutsDisabled>()
    );
    assert!(
        fleet
            .payout_guardian_fees(
                &SeatId::from(QuoteId([9; 32])),
                &request("new-guardian"),
                PayoutRail::Ecash
            )
            .await
            .unwrap_err()
            .is::<EcashPayoutsDisabled>()
    );
    assert_eq!(payouts.calls(), calls_before, "nothing reached the wallet");

    // The issued payout stays visible, readable and reclaimable.
    let listed = fleet.list_payouts().await.unwrap();
    assert_eq!(listed.ecash_payouts, EcashPayoutsWire::Disabled);
    assert_eq!(listed.payouts.len(), 1);
    assert_eq!(
        serde_json::to_value(&listed).unwrap()["ecash_payouts"],
        "disabled"
    );
    fleet.payout_job_status(&issued).await.unwrap();
    fleet.confirm_ecash_payout(&issued).await.unwrap();
    let reclaimed = fleet.cancel_ecash_payout(&issued).await.unwrap();
    assert_eq!(
        reclaimed.native,
        PayoutNativeStatusWire::Ecash {
            ecash: Some(EcashPayoutStateWire::Reclaimed)
        }
    );

    // Lightning payouts are not affected.
    fleet
        .payout_payment_fees(&federation, &request("lightning"), PayoutRail::Lightning)
        .await
        .unwrap();

    // Lifting the switch, by `false` or by omission, allows ecash again.
    publish.send_replace(Some(feature_policy(r#","ecash_payouts_disabled":false"#)));
    assert_eq!(fleet.ecash_payouts(), EcashPayoutsWire::Enabled);
    fleet
        .payout_payment_fees(&federation, &request("after-the-switch"), PayoutRail::Ecash)
        .await
        .unwrap();
    assert_eq!(
        fleet.list_payouts().await.unwrap().ecash_payouts,
        EcashPayoutsWire::Enabled
    );
    fleet.shutdown().await;
}
