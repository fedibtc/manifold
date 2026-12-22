//! Authenticated common-set refresh, durable high-water retention, and selection.

use std::collections::HashSet;

use fedi_decentralized_domain::DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM;
use fedi_decentralized_nostr::feature_config::FeatureConfigEvent;
use fedi_decentralized_nostr::setup_payment_federations::{
    AdmittedSetupPaymentFederationsEvent, admit_setup_payment_federations_event,
    restore_durably_admitted_setup_payment_federations_event,
};
use fedi_decentralized_nostr_clients::{FaNostrClient, SETUP_PAYMENT_FEDERATIONS_CANDIDATE_LIMIT};
use fedi_decentralized_service_manifold_guardian::{FederationId, InviteCode};
use nostr_sdk::{PublicKey, Timestamp};

use crate::formation::{DriverRun, finish_driver_run, start_driver_run};
use crate::{
    FaClient, FaError, FaIdentity, FaPayments, FaResult, FederationConsensusReader,
    ManifoldGuardianConnector,
};

/// One authenticated setup-payment federation and the invite that joins it.
///
/// The publication carries invites, not ids: the id is derived from the invite
/// during admission ([`SPEC-setup-payment-federations`]). A consumer that has
/// not joined a member yet therefore needs the invite as well as the id, which
/// is what [`SPEC-setup-payment-federations`] means by the signed invite being
/// the member's join material.
///
/// [`SPEC-setup-payment-federations`]: ../../../specs/SPEC-setup-payment-federations.md
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmittedSetupPaymentFederation {
    /// Canonical federation id derived from `invite_code` during admission.
    federation_id: FederationId,

    /// Signed public invite this member is joined with. Never carries an API
    /// bearer secret: admission rejects a publication whose invite does.
    invite_code: InviteCode,
}

impl AdmittedSetupPaymentFederation {
    /// Canonical federation id derived from the admitted invite.
    #[must_use]
    pub fn federation_id(&self) -> &FederationId {
        &self.federation_id
    }

    /// Signed public invite admitted as this member's join material.
    #[must_use]
    pub fn invite_code(&self) -> &InviteCode {
        &self.invite_code
    }
}

/// The guardian-fee minimums Fedi publishes, in ppm of payment volume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuardianFeeMinimums {
    /// The lowest rate, except where `min_fedi_fee_ppm` replaces it.
    pub min_send_ppm: u64,

    /// Fedi's own minimum share, if one is published. It is also the lowest
    /// rate for a federation whose ambassador brought the guardians.
    pub min_fedi_fee_ppm: Option<u64>,
}

impl<I, P, N, F, C> FaClient<I, P, N, F, C>
where
    I: FaIdentity,
    P: FaPayments,
    N: FaNostrClient,
    F: ManifoldGuardianConnector,
    C: FederationConsensusReader,
{
    /// Return the authenticated setup-payment policy set in canonical order,
    /// each member paired with the signed invite that joins it.
    ///
    /// This includes admitted federations whose joined wallet currently has
    /// zero balance. Consumers can intersect the members with their own joined
    /// wallet projection to render payer/refill choices; Pay-and-create still
    /// validates the selected payer through [`FaPayments::payable_federations`]
    /// and the exact aggregate funding preflight.
    ///
    /// A consumer needs the invite to offer a member it has **not** joined: an
    /// id cannot be turned back into an invite.
    pub async fn admitted_setup_payment_federations(
        &self,
        options: crate::FormationRunOptions,
    ) -> FaResult<Vec<AdmittedSetupPaymentFederation>> {
        let _run = self.inner.run_guard.try_lock().map_err(|_| FaError::Busy)?;
        options.validate_for_start(&self.inner.store)?;
        let (deadline, lease) = start_driver_run(&self.inner.store, options).await?;
        let run = DriverRun::new(options, deadline, &lease);
        let result = self.refresh_setup_payment_federations(run).await;
        finish_driver_run(result, self.inner.store.release_driver_lease(lease).await)
    }

    /// The published guardian-fee minimums, for a fee screen to show before
    /// the ambassador picks a rate.
    ///
    /// Asks the relays for a newer publication first. If that fails, or another
    /// operation is running, the retained publication answers instead.
    pub async fn guardian_fee_minimums(
        &self,
        options: crate::FormationRunOptions,
    ) -> GuardianFeeMinimums {
        if let Err(error) = self.refresh_guardian_fee_minimums(options).await {
            tracing::warn!(%error, "showing the retained guardian-fee minimums");
        }
        GuardianFeeMinimums {
            min_send_ppm: self.min_guardian_fee_ppm().await,
            min_fedi_fee_ppm: self.min_fedi_fee_ppm().await,
        }
    }

    async fn refresh_guardian_fee_minimums(
        &self,
        options: crate::FormationRunOptions,
    ) -> FaResult<()> {
        let _run = self.inner.run_guard.try_lock().map_err(|_| FaError::Busy)?;
        options.validate_for_start(&self.inner.store)?;
        let (deadline, lease) = start_driver_run(&self.inner.store, options).await?;
        self.refresh_published_fees(DriverRun::new(options, deadline, &lease))
            .await;
        finish_driver_run(Ok(()), self.inner.store.release_driver_lease(lease).await)
    }

    /// Whether MGs start a guardian transfer now: the effective feature
    /// policy's flag, or, without one, the Manifold
    /// environment's default, resolved as the MG resolves it. A relay
    /// timeout falls back to the retained policy, as the replacement check
    /// does.
    pub(crate) async fn guardian_transfer_enabled(&self, run: DriverRun<'_>) -> FaResult<bool> {
        self.refresh_feature_sources(run).await?;
        let published = self
            .replacement_policy()
            .await
            .ok()
            .and_then(|policy| policy.guardian_transfer_v2());
        Ok(self
            .inner
            .manifold_environment
            .guardian_transfer_v2(published))
    }

    /// Refresh feature policy for maintenance without requiring a payment publication.
    pub(crate) async fn refresh_maintenance_policy(
        &self,
        options: crate::FormationRunOptions,
    ) -> FaResult<()> {
        let _run = self.inner.run_guard.try_lock().map_err(|_| FaError::Busy)?;
        options.validate_for_start(&self.inner.store)?;
        let (deadline, lease) = start_driver_run(&self.inner.store, options).await?;
        let result = self
            .refresh_feature_sources(DriverRun::new(options, deadline, &lease))
            .await;
        finish_driver_run(result, self.inner.store.release_driver_lease(lease).await)
    }

    async fn refresh_feature_sources(&self, run: DriverRun<'_>) -> FaResult<()> {
        let has_snapshot = self.refresh_features(run).await?;
        if let Some(publisher) = self.inner.setup_payment_publisher {
            match self.refresh_setup_payment_policy(publisher, run).await {
                Ok(_) | Err(FaError::Timeout(_)) => (),
                // A payment-cache failure still blocks paid operations. It must
                // not invalidate a separately authenticated feature snapshot.
                Err(FaError::Storage(_)) if has_snapshot => (),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(crate) async fn replacement_policy(
        &self,
    ) -> FaResult<fedi_decentralized_domain::AdmittedFeaturePolicy> {
        let feature = match self.inner.feature_config_publisher {
            Some(key) => FeatureConfigEvent::select(
                self.inner.store.load_feature_config_event(key).await,
                key,
                [],
                Timestamp::now(),
            )
            .map_err(|err| FaError::Storage(format!("restore feature policy: {err}")))?
            .map(FeatureConfigEvent::into_policy),
            None => None,
        };
        let legacy = match self.inner.setup_payment_publisher {
            Some(key) => self
                .inner
                .store
                .load_setup_payment_federations_event()
                .await
                .and_then(|event| {
                    restore_durably_admitted_setup_payment_federations_event(&event, key).ok()
                }),
            None => None,
        };
        fedi_decentralized_domain::AdmittedFeaturePolicy::resolve(
            feature,
            legacy.as_ref().map(|p| p.set()),
        )
        .ok_or_else(|| FaError::Registry("no authenticated TSP policy available".to_owned()))
    }

    /// The smallest guardian fee rate this FA may propose right now, in ppm.
    ///
    /// Reads the durably admitted publication rather than refreshing it: the
    /// floor gates a local intent before any guardian is contacted, so it has
    /// to hold with the relays unreachable. Fails safe upwards exactly like
    /// the MG-side resolution — a deployment with no pinned publisher, no
    /// stored event, or a stored event that no longer authenticates gets
    /// [`DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM`], never zero. Only a publication
    /// Fedi actually signed can lower it below that default.
    pub(crate) async fn min_guardian_fee_ppm(&self) -> u64 {
        self.durable_setup_payment_event()
            .await
            .map_or(DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM, |admitted| {
                admitted.set().min_fee_ppm()
            })
    }

    /// Fedi's minimum share of payment volume, in ppm, if one is published.
    /// Read like [`Self::min_guardian_fee_ppm`].
    pub(crate) async fn min_fedi_fee_ppm(&self) -> Option<u64> {
        self.durable_setup_payment_event()
            .await?
            .set()
            .min_fedi_fee_ppm()
    }

    /// Bring the published fee minimums up to date if the relays answer. A
    /// federation formed without a setup payment may never have fetched them.
    /// On failure the retained publication stands.
    pub(crate) async fn refresh_published_fees(&self, run: DriverRun<'_>) {
        if let Some(publisher) = self.inner.setup_payment_publisher
            && let Err(error) = self.refresh_setup_payment_policy(publisher, run).await
        {
            tracing::warn!(%error, "could not refresh the published guardian-fee minimums");
        }
    }

    async fn durable_setup_payment_event(&self) -> Option<AdmittedSetupPaymentFederationsEvent> {
        let publisher = self.inner.setup_payment_publisher?;
        let event = self
            .inner
            .store
            .load_setup_payment_federations_event()
            .await?;
        restore_durably_admitted_setup_payment_federations_event(&event, publisher).ok()
    }

    /// Validate one consumer-selected payer against authenticated policy and
    /// current wallet readiness without changing the caller's choice.
    ///
    /// Policy membership is checked before the wallet is asked: a payer the
    /// policy removed needs fresh authorization even while the wallet cannot
    /// answer, and a wallet failure alone stays a retryable payment error.
    pub(crate) async fn require_setup_payment_federation(
        &self,
        requested: &FederationId,
        run: DriverRun<'_>,
    ) -> FaResult<FederationId> {
        let unavailable = || FaError::SelectionReauthorizationRequired {
            reason: crate::SelectionReauthorizationReason::SelectedPayerUnavailable,
            failure: None,
        };
        let policy_ids = self.setup_payment_policy_ids(run).await?;
        if !policy_ids.contains(requested) {
            return Err(unavailable());
        }
        if !self
            .payable_policy_members(&policy_ids, run)
            .await?
            .contains(requested)
        {
            return Err(unavailable());
        }
        Ok(requested.clone())
    }

    #[cfg(test)]
    pub(crate) async fn payable_setup_payment_federations(
        &self,
        run: DriverRun<'_>,
    ) -> FaResult<(Vec<FederationId>, HashSet<FederationId>)> {
        let policy_ids = self.setup_payment_policy_ids(run).await?;
        let payable = self.payable_policy_members(&policy_ids, run).await?;
        Ok((policy_ids, payable))
    }

    async fn setup_payment_policy_ids(&self, run: DriverRun<'_>) -> FaResult<Vec<FederationId>> {
        Ok(self
            .refresh_setup_payment_federations(run)
            .await?
            .into_iter()
            .map(|member| member.federation_id)
            .collect())
    }

    /// Ask the wallet which members of the authenticated policy set it can
    /// pay from.
    async fn payable_policy_members(
        &self,
        policy_ids: &[FederationId],
        run: DriverRun<'_>,
    ) -> FaResult<HashSet<FederationId>> {
        if policy_ids.is_empty() {
            return Ok(HashSet::new());
        }
        Ok(run
            .call("selecting a payable federation", || {
                Ok(self.inner.ports.payments.payable_federations(policy_ids))
            })
            .await?
            .map_err(|error| FaError::Payment(error.to_string()))?
            .into_iter()
            .collect())
    }

    async fn refresh_setup_payment_federations(
        &self,
        run: DriverRun<'_>,
    ) -> FaResult<Vec<AdmittedSetupPaymentFederation>> {
        let publisher = self.inner.setup_payment_publisher.ok_or_else(|| {
            FaError::Payment(
                "paid formation requires a deployment-pinned setup-payment publisher".to_owned(),
            )
        })?;
        let admitted = self
            .refresh_setup_payment_policy(publisher, run)
            .await?
            .ok_or_else(|| {
                FaError::Payment(
                    "no authenticated setup-payment federation set is available".to_owned(),
                )
            })?;
        Ok(admitted
            .set()
            .iter()
            .map(
                |(federation_id, invite_code)| AdmittedSetupPaymentFederation {
                    federation_id: federation_id.clone(),
                    invite_code: invite_code.clone(),
                },
            )
            .collect::<Vec<_>>())
    }

    /// Refresh only the separately pinned feature publication.
    async fn refresh_features(&self, run: DriverRun<'_>) -> FaResult<bool> {
        let Some(key) = self.inner.feature_config_publisher else {
            return Ok(false);
        };
        let stored = self.inner.store.load_feature_config_event(key).await;
        let old = stored.as_ref().map(|event| event.id);
        let candidates = match run
            .call_with_timeout(
                "refreshing feature policy",
                run.request_timeout() / 2,
                || {
                    Ok(self
                        .inner
                        .ports
                        .registry
                        .fetch_feature_config(key, run.request_timeout() / 2))
                },
            )
            .await
        {
            Ok(Ok(events)) => events,
            Ok(Err(_)) | Err(FaError::Timeout(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        let now = Timestamp::from(fedimint_core::time::duration_since_epoch().as_secs());
        let current = FeatureConfigEvent::select(
            stored,
            key,
            candidates
                .into_iter()
                .take(usize::from(SETUP_PAYMENT_FEDERATIONS_CANDIDATE_LIMIT)),
            now,
        )
        .map_err(|err| FaError::Storage(format!("restore feature policy: {err}")))?;
        if let Some(next) = &current
            && Some(next.event().id) != old
        {
            self.inner
                .store
                .store_feature_config_event(next.event().clone())
                .await?;
        }
        Ok(current.is_some())
    }

    /// Fetch `publisher`'s policy candidates, admit the newest authenticated
    /// one over the retained publication, and retain it. `None` when the
    /// publisher has published nothing this FA could admit.
    async fn refresh_setup_payment_policy(
        &self,
        publisher: PublicKey,
        run: DriverRun<'_>,
    ) -> FaResult<Option<AdmittedSetupPaymentFederationsEvent>> {
        let request_timeout = run.request_timeout();
        let current =
            self.inner
                .store
                .load_setup_payment_federations_event()
                .await
                .map(|event| {
                    restore_durably_admitted_setup_payment_federations_event(&event, publisher)
                        .map_err(|_| {
                            FaError::Storage(
                                "stored setup-payment publication failed authentication".to_owned(),
                            )
                        })
                })
                .transpose()?;

        let candidates = run
            .call("refreshing setup-payment policy", || {
                Ok(self
                    .inner
                    .ports
                    .registry
                    .fetch_setup_payment_federations(publisher, request_timeout))
            })
            .await?
            .unwrap_or_default();

        let now = Timestamp::from(fedimint_core::time::duration_since_epoch().as_secs());
        let mut admitted = current;
        for candidate in candidates
            .into_iter()
            .take(usize::from(SETUP_PAYMENT_FEDERATIONS_CANDIDATE_LIMIT))
        {
            if let Ok(candidate) =
                admit_setup_payment_federations_event(&candidate, publisher, now, admitted.as_ref())
            {
                admitted = Some(candidate);
            }
        }
        if let Some(admitted) = &admitted {
            self.inner
                .store
                .store_setup_payment_federations_event(admitted.event().clone())
                .await?;
        }
        Ok(admitted)
    }
}
