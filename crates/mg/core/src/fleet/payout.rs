//! Intent-level delegation to the wallet-owned payout orchestrator.
use super::Fleet;
use crate::payout_wire::{EcashPayoutsWire, PayoutJobStatusWire, PayoutJobWire, PayoutsWire};
use crate::wallet::{PayoutRail, PayoutRequestId};
use fedi_decentralized_service_manifold_guardian::{FederationId, SeatId};

/// Why a new ecash payout is refused: the feature policy switched them off.
/// The message is what the dashboard shows.
#[derive(Debug, thiserror::Error)]
#[error("ecash payouts are turned off for now; withdraw over Lightning instead")]
pub struct EcashPayoutsDisabled;

impl Fleet {
    /// Whether new ecash payouts may start: the feature policy's
    /// `ecash_payouts_disabled` switch, read on every request, so a policy
    /// the MG admits while running takes effect without a restart. No policy
    /// yet means enabled.
    pub fn ecash_payouts(&self) -> EcashPayoutsWire {
        if self
            .feature_policy()
            .is_some_and(|policy| policy.ecash_payouts_disabled())
        {
            EcashPayoutsWire::Disabled
        } else {
            EcashPayoutsWire::Enabled
        }
    }

    /// Refuse an ecash payout request while the switch is off, retries of an
    /// earlier request id included: a token already issued stays readable and
    /// reclaimable through `PayoutStatus`, `ListPayouts` and
    /// `CancelEcashPayout`, which the switch does not gate.
    fn ensure_rail_enabled(&self, rail: PayoutRail) -> anyhow::Result<()> {
        match (rail, self.ecash_payouts()) {
            (PayoutRail::Ecash, EcashPayoutsWire::Disabled) => Err(EcashPayoutsDisabled.into()),
            (PayoutRail::Ecash, EcashPayoutsWire::Enabled) | (PayoutRail::Lightning, _) => Ok(()),
        }
    }

    pub async fn payout_payment_fees(
        &self,
        federation_id: &FederationId,
        request_id: &PayoutRequestId,
        rail: PayoutRail,
    ) -> anyhow::Result<PayoutJobWire> {
        self.ensure_rail_enabled(rail)?;
        self.payouts
            .sweep_payment_fees(federation_id, request_id, rail)
            .await
    }
    pub async fn payout_guardian_fees(
        &self,
        seat_id: &SeatId,
        request_id: &PayoutRequestId,
        rail: PayoutRail,
    ) -> anyhow::Result<PayoutJobWire> {
        self.ensure_rail_enabled(rail)?;
        if let Some(job) = self
            .payouts
            .resume_guardian_sweep(seat_id, request_id, rail)
            .await?
        {
            return Ok(job);
        }
        let invite = fedi_decentralized_service_manifold_guardian::InviteCode(
            self.seat_federation(seat_id).await?.to_string(),
        );
        self.payouts
            .sweep_guardian_fees(&invite, seat_id, request_id, rail)
            .await
    }
    pub async fn payout_job_status(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobStatusWire> {
        self.payouts.payout_status(request_id).await
    }
    pub async fn await_payout_job(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobStatusWire> {
        self.payouts.await_payout(request_id).await
    }
    pub async fn confirm_ecash_payout(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobWire> {
        self.payouts.confirm_ecash_payout(request_id).await
    }
    pub async fn cancel_ecash_payout(
        &self,
        request_id: &PayoutRequestId,
    ) -> anyhow::Result<PayoutJobStatusWire> {
        self.payouts.cancel_ecash_payout(request_id).await
    }
    pub async fn list_payouts(&self) -> anyhow::Result<PayoutsWire> {
        Ok(PayoutsWire {
            ecash_payouts: self.ecash_payouts(),
            payouts: self.payouts.list_payouts().await?,
        })
    }
}
