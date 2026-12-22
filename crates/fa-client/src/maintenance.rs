//! Typed, threshold-live post-formation metadata maintenance.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use fedi_decentralized_nostr_clients::FaNostrClient;
use fedi_decentralized_service_manifold_guardian::{
    FaId, FederationMetadataUpdate, GatewayApiUrl, GetStatusRequest, ManifoldGuardianError,
    ManifoldGuardianService, MetaConsensusBase, MetaFieldKey, MetaFieldValue,
    RegisterGatewayRequest, Timestamp,
};
use fedimint_core::runtime::Instant;
use futures::stream::{FuturesUnordered, StreamExt as _};

use crate::formation::{
    DriverRun, FeeMinimum, FormationRunOptions, FormationRunOptionsConfig, FormationTimingField,
    InvalidFormationRunOptions, MetaFieldSubmission, MetaFieldSubmissionError, SeatSession,
    finish_driver_run, meta_field_matches, now_secs, sleep_for_retry, snapshot_meta_consensus,
    start_driver_run, validate_consensus_metadata_size,
};
use crate::{
    FaClient, FaError, FaIdentity, FaPayments, FaResult, FaStatus, FederationConsensusReader,
    FederationConsensusSnapshot, FormationFreshness, ManifoldGuardianConnector,
};

const MAINTENANCE_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);
/// Sanitized diagnosis for a guardian that pinned the active consensus base
/// to a different admitted target. Distinguishable from a stale base so an
/// app can stop expecting same-base retries to help.
const MAINTENANCE_TARGET_CONFLICT: &str = "guardian already admitted a different metadata target for this consensus base; retrying \
     cannot help until the conflicting write converges or the guardian's operator restarts it";

/// One timing field in [`MaintenanceRunOptionsConfig`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaintenanceTimingField {
    /// Delay between convergence/readback attempts.
    PollInterval,
    /// Maximum elapsed time for one maintenance invocation.
    RunTimeout,
    /// Maximum time for one consensus, connection, signing, or RPC call.
    RequestTimeout,
}

impl std::fmt::Display for MaintenanceTimingField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::PollInterval => "poll interval",
            Self::RunTimeout => "run timeout",
            Self::RequestTimeout => "request timeout",
        })
    }
}

/// Reason maintenance timing options could not be constructed.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum InvalidMaintenanceRunOptions {
    /// A timer would truncate below the shared runtime quantum.
    #[error("invalid maintenance options: {field} must be at least one millisecond")]
    BelowMinimum {
        /// Invalid configuration field.
        field: MaintenanceTimingField,
    },
    /// A timer exceeds the shared native/WASM representation.
    #[error("invalid maintenance options: {field} exceeds the runtime timer range")]
    AboveMaximum {
        /// Invalid configuration field.
        field: MaintenanceTimingField,
    },
    /// A duration would be truncated by the WASM millisecond timer.
    #[error("invalid maintenance options: {field} must be an integral millisecond value")]
    NonIntegral {
        /// Invalid configuration field.
        field: MaintenanceTimingField,
    },
    /// A derived durable lease duration overflowed.
    #[error("invalid maintenance options: deadline is too large")]
    LeaseOverflow,
    /// A runtime monotonic deadline could not represent the value.
    #[error("invalid maintenance options: {field} is too large")]
    DeadlineOverflow {
        /// Invalid configuration field.
        field: MaintenanceTimingField,
    },
}

/// Named inputs for checked metadata-maintenance timing bounds.
pub struct MaintenanceRunOptionsConfig {
    /// Delay between convergence/readback attempts.
    pub poll_interval: Duration,
    /// Maximum elapsed time for one maintenance invocation.
    pub run_timeout: Duration,
    /// Maximum time for one consensus, connection, signing, or RPC call.
    pub request_timeout: Duration,
}

impl Default for MaintenanceRunOptionsConfig {
    fn default() -> Self {
        let defaults = FormationRunOptionsConfig::default();
        Self {
            poll_interval: defaults.poll_interval,
            run_timeout: defaults.run_timeout,
            request_timeout: defaults.request_timeout,
        }
    }
}

/// Timing and deadline policy for one metadata-maintenance invocation.
#[derive(Clone, Copy, Debug)]
pub struct MaintenanceRunOptions(FormationRunOptions);

impl MaintenanceRunOptions {
    /// Construct timing options valid on native and WASM runtimes.
    pub fn new(config: MaintenanceRunOptionsConfig) -> Result<Self, InvalidMaintenanceRunOptions> {
        FormationRunOptions::new(FormationRunOptionsConfig {
            poll_interval: config.poll_interval,
            run_timeout: config.run_timeout,
            request_timeout: config.request_timeout,
        })
        .map(Self)
        .map_err(InvalidMaintenanceRunOptions::from)
    }

    pub(crate) fn run_options(self) -> FormationRunOptions {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn lease_duration(self) -> Duration {
        self.0.lease_duration()
    }

    #[cfg(test)]
    pub(crate) fn lease_renewal_duration(self) -> Duration {
        self.0.lease_renewal_duration()
    }
}

impl Default for MaintenanceRunOptions {
    fn default() -> Self {
        Self::new(MaintenanceRunOptionsConfig::default())
            .expect("default maintenance timings are valid")
    }
}

impl From<InvalidFormationRunOptions> for InvalidMaintenanceRunOptions {
    fn from(error: InvalidFormationRunOptions) -> Self {
        fn field(field: FormationTimingField) -> MaintenanceTimingField {
            match field {
                FormationTimingField::PollInterval => MaintenanceTimingField::PollInterval,
                FormationTimingField::RunTimeout => MaintenanceTimingField::RunTimeout,
                FormationTimingField::RequestTimeout => MaintenanceTimingField::RequestTimeout,
            }
        }

        match error {
            InvalidFormationRunOptions::BelowMinimum { field: invalid } => Self::BelowMinimum {
                field: field(invalid),
            },
            InvalidFormationRunOptions::AboveMaximum { field: invalid } => Self::AboveMaximum {
                field: field(invalid),
            },
            InvalidFormationRunOptions::NonIntegral { field: invalid } => Self::NonIntegral {
                field: field(invalid),
            },
            InvalidFormationRunOptions::LeaseOverflow => Self::LeaseOverflow,
            InvalidFormationRunOptions::DeadlineOverflow { field: invalid } => {
                Self::DeadlineOverflow {
                    field: field(invalid),
                }
            }
        }
    }
}

pub(crate) enum MaintenanceConnection<C> {
    Connected(SeatSession<C>),
    Retryable { index: u16, message: String },
}

impl<I, P, N, F, C> FaClient<I, P, N, F, C>
where
    I: FaIdentity,
    P: FaPayments,
    N: FaNostrClient,
    F: ManifoldGuardianConnector,
    C: FederationConsensusReader,
{
    /// Ask every formed-federation guardian to store an LNv2 gateway URL.
    ///
    /// Calls are non-short-circuiting and exact retries are idempotent. The
    /// operation succeeds once the federation's consensus threshold of
    /// guardians acknowledged their local insertion; unavailable or
    /// decommissioned minority seats do not make a usable gateway impossible.
    pub async fn register_gateway(
        &self,
        gateway_api: GatewayApiUrl,
        options: MaintenanceRunOptions,
    ) -> FaResult<()> {
        let _guard = self.inner.run_guard.try_lock().map_err(|_| FaError::Busy)?;
        let options = options.0;
        options.validate_for_start(&self.inner.store)?;
        let fa_id = self.fa_id()?;
        let (deadline, lease) = start_driver_run(&self.inner.store, options).await?;
        let run = DriverRun::new(options, deadline, &lease);
        let result = self.register_gateway_pinned(gateway_api, fa_id, run).await;
        finish_driver_run(result, self.inner.store.release_driver_lease(lease).await)
    }

    pub(crate) async fn register_gateway_pinned(
        &self,
        gateway_api: GatewayApiUrl,
        fa_id: FaId,
        run: DriverRun<'_>,
    ) -> FaResult<()> {
        let authority = self.maintenance_authority(fa_id).await?;
        let snapshot = self
            .read_formed_consensus(&authority, run)
            .await?
            .map_err(|error| FaError::MaintenanceConvergence {
                unresolved: authority.seats.iter().map(|seat| seat.index).collect(),
                guardian_errors: Vec::new(),
                consensus_error: Some(error.to_string()),
            })?;
        let federation =
            fedi_decentralized_domain::federation_seats(&snapshot.config).map_err(|error| {
                FaError::InvalidManifoldGuardians(format!(
                    "previewed federation config is not usable: {error}"
                ))
            })?;
        let threshold = usize::try_from(federation.consensus_threshold())
            .map_err(|_| FaError::Storage("federation threshold does not fit usize".to_owned()))?;
        let all = authority
            .seats
            .iter()
            .map(|seat| seat.index)
            .collect::<BTreeSet<_>>();
        let mut accepted = BTreeSet::new();
        let mut terminal: BTreeMap<u16, ManifoldGuardianError> = BTreeMap::new();
        let mut guardian_errors = BTreeMap::new();
        let mut consensus_error = None;
        let mut retry_delay = run.poll_interval();
        let invite = &authority.invite_code;

        loop {
            if accepted.len() >= threshold {
                let view = run
                    .call("reading the LNv2 gateway view", || {
                        Ok(self
                            .inner
                            .ports
                            .consensus_reader
                            .read_lnv2_gateways(&invite))
                    })
                    .await;
                match view {
                    Ok(Ok(gateways)) if gateways.contains(&gateway_api) => return Ok(()),
                    Ok(Ok(_)) => {
                        consensus_error = Some(
                            "registered gateway is absent from the fresh LNv2 view".to_owned(),
                        );
                    }
                    Ok(Err(error)) => consensus_error = Some(error.to_string()),
                    Err(FaError::Timeout(message)) => consensus_error = Some(message),
                    Err(error) => return Err(error),
                }
            }
            let unresolved = all
                .difference(&accepted)
                .filter(|index| !terminal.contains_key(*index))
                .copied()
                .collect::<BTreeSet<_>>();
            if accepted.len() + unresolved.len() < threshold {
                let (&index, reason) = terminal
                    .iter()
                    .next()
                    .expect("threshold became impossible only after a refusal");
                return Err(FaError::MaintenanceRejected {
                    index,
                    reason: reason.clone(),
                });
            }

            let mut sessions = Vec::with_capacity(unresolved.len());
            for outcome in self
                .connect_unresolved_formed_sessions(&authority, &unresolved, run)
                .await?
            {
                match outcome {
                    MaintenanceConnection::Connected(session) => sessions.push(session),
                    MaintenanceConnection::Retryable { index, message } => {
                        guardian_errors.insert(index, message);
                    }
                }
            }

            let mut pending = FuturesUnordered::new();
            for session in &sessions {
                let gateway_api = gateway_api.clone();
                pending.push(async move {
                    let result = async {
                        let request = RegisterGatewayRequest {
                            ts: crate::Timestamp(crate::formation::now_secs()?),
                            fa_id,
                            seat_id: session.seat_id.clone(),
                            gateway_api,
                        };
                        let request = run
                            .construct("signing RegisterGateway request", || self.sign(&request))
                            .await?;
                        run.call("registering LNv2 gateway", || {
                            Ok(session.client.register_gateway(request))
                        })
                        .await
                    }
                    .await;
                    (session.index, result)
                });
            }
            while let Some((index, result)) = pending.next().await {
                match result {
                    Ok(Ok(_)) => {
                        accepted.insert(index);
                        guardian_errors.remove(&index);
                    }
                    Ok(Err(ManifoldGuardianError::SeatUnavailable)) => {
                        guardian_errors
                            .insert(index, ManifoldGuardianError::SeatUnavailable.to_string());
                    }
                    Ok(Err(error)) => {
                        terminal.insert(index, error);
                    }
                    Err(FaError::Timeout(message)) => {
                        guardian_errors.insert(index, message);
                    }
                    Err(error) => return Err(error),
                }
            }
            let unresolved = all
                .difference(&accepted)
                .filter(|index| !terminal.contains_key(*index))
                .copied()
                .collect::<BTreeSet<_>>();
            sleep_for_maintenance_retry(
                run,
                &mut retry_delay,
                &unresolved,
                &guardian_errors,
                consensus_error.clone(),
            )
            .await?;
        }
    }

    /// Propose one supported metadata change through threshold-live guardians.
    ///
    /// Values are constructed with the shared validated protocol
    /// types before this method can acquire a lease or touch the network. The
    /// MG repeats the same validation and remains the authoritative
    /// authorization boundary. This operation first reads live consensus, so
    /// an already-adopted update succeeds even when every MG is offline.
    /// Otherwise it binds one best-effort, non-short-circuiting submission wave
    /// to that exact whole-object base and reads consensus back after every
    /// partial wave.
    ///
    /// Acknowledged seats are retained for that base: retries reconnect and
    /// resubmit only unresolved rows, with bounded exponential backoff. A new
    /// consensus base resets the row set because every guardian must sign the
    /// newly rebased mutation. This prevents an unavailable minority from
    /// amplifying already accepted near-limit metadata on every poll.
    ///
    /// An MG acknowledgement is only one guardian vote. Success means a
    /// fresh consensus read contains the exact requested value. Retryable
    /// transport, temporary-seat, stale-base, and consensus-read failures are
    /// retained until the bounded run ends in [`FaError::MaintenanceConvergence`].
    /// A guardian answering `MetaTargetConflict` has pinned the active base to
    /// a different admitted target: that seat receives no further same-base
    /// submissions (retrying is refused work until the conflicting write
    /// converges or the guardian restarts) and its distinguishable diagnosis
    /// is retained in the convergence result. Typed policy/lifecycle refusals
    /// return [`FaError::MaintenanceRejected`]. A `MetaKeyRefused` response
    /// stops retries to that seat, but returns [`FaError::MaintenanceUnsupported`]
    /// only when too few other seats remain to reach the threshold. A formation
    /// that is not formed returns [`FaError::MaintenanceWrongState`], and a
    /// formed federation that this run has not reconciled returns
    /// [`FaError::MaintenanceUnsynced`], both before connector work.
    pub async fn update_federation_metadata(
        &self,
        update: FederationMetadataUpdate,
        options: MaintenanceRunOptions,
    ) -> FaResult<()> {
        let _guard = self.inner.run_guard.try_lock().map_err(|_| FaError::Busy)?;
        let options = options.0;
        options.validate_for_start(&self.inner.store)?;
        let fa_id = self.fa_id()?;
        let (deadline, lease) = start_driver_run(&self.inner.store, options).await?;
        let run = DriverRun::new(options, deadline, &lease);
        let (key, value) = update.into_field();
        let result = self
            .update_meta_field_pinned(key, value, None, fa_id, run)
            .await;
        finish_driver_run(result, self.inner.store.release_driver_lease(lease).await)
    }

    /// `fee_minimum` accompanies a guardian-fee rate: the guardians record it in
    /// the same vote if the rate needs it, and success then also requires the
    /// readback to carry it. A rate goes only to guardians that would vote for
    /// the same metadata, and only once those can reach the threshold: a vote
    /// binds a guardian to its target for this base, so a minority vote would
    /// block every later change. A guardian that refuses the rate, such as one
    /// from the public pool, does not stop the others.
    pub(crate) async fn update_meta_field_pinned(
        &self,
        key: MetaFieldKey,
        value: MetaFieldValue,
        fee_minimum: Option<FeeMinimum>,
        fa_id: FaId,
        run: DriverRun<'_>,
    ) -> FaResult<()> {
        let authority = self.maintenance_authority(fa_id).await?;
        let all_indices = authority
            .seats
            .iter()
            .map(|seat| seat.index)
            .collect::<BTreeSet<_>>();
        let updated = |meta_value: Option<&[u8]>| -> FaResult<bool> {
            Ok(meta_field_matches(meta_value, &key, &value)?
                && match &fee_minimum {
                    Some(minimum) => minimum.is_recorded(meta_value)?,
                    None => true,
                })
        };
        let mut active_base = None;
        let mut unresolved = all_indices.clone();
        let mut guardian_errors = BTreeMap::new();
        // Key support does not depend on the metadata base. Retry these seats
        // only on a later invocation, after their operators may have upgraded.
        let mut unsupported = BTreeSet::new();
        // Seats whose policy refused the rate. Enough others may still agree, so
        // these too are retried only on a later invocation.
        let mut rejected = BTreeMap::new();
        // Seats that predate Fedi's minimum fee, while the vote on the active
        // base has to record it or needs the lower floor that comes with it.
        let mut outdated = BTreeSet::new();
        // Seats that answered `MetaTargetConflict` for the active base: their
        // live target pin names a different value, so same-base retries
        // are refused work. They stay unresolved (the diagnosis survives into
        // the convergence result) but receive no further submissions until a
        // fresh base clears the pin.
        let mut pinned_conflicts: BTreeSet<u16> = BTreeSet::new();
        let mut consensus_error = None;
        let mut retry_delay = run.poll_interval();

        loop {
            if Instant::now() >= run.deadline() {
                return Err(maintenance_convergence(
                    &unresolved,
                    &guardian_errors,
                    consensus_error,
                ));
            }
            let snapshot = match self.read_formed_consensus(&authority, run).await {
                Ok(Ok(snapshot)) => snapshot,
                Ok(Err(error)) => {
                    consensus_error = Some(error.to_string());
                    sleep_for_maintenance_retry(
                        run,
                        &mut retry_delay,
                        &unresolved,
                        &guardian_errors,
                        consensus_error.clone(),
                    )
                    .await?;
                    continue;
                }
                Err(FaError::Timeout(message)) => {
                    consensus_error = Some(message);
                    sleep_for_maintenance_retry(
                        run,
                        &mut retry_delay,
                        &unresolved,
                        &guardian_errors,
                        consensus_error.clone(),
                    )
                    .await?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            validate_consensus_metadata_size(snapshot.meta_value.as_deref()).map_err(|error| {
                FaError::MaintenanceConsensusTooLarge {
                    actual_bytes: error.actual_bytes,
                    max_bytes: error.max_bytes,
                }
            })?;
            if updated(snapshot.meta_value.as_deref())? {
                return Ok(());
            }

            let federation = fedi_decentralized_domain::federation_seats(&snapshot.config)
                .map_err(|error| {
                    FaError::InvalidManifoldGuardians(format!(
                        "previewed federation config is not usable: {error}"
                    ))
                })?;
            let threshold = usize::try_from(federation.consensus_threshold()).map_err(|_| {
                FaError::Storage("federation threshold does not fit usize".to_owned())
            })?;

            let expected_base = MetaConsensusBase::from_consensus(
                snapshot_meta_consensus(&snapshot)
                    .map_err(|reason| FaError::MaintenanceConsensusInvalid { reason })?,
            );
            if active_base != Some(expected_base) {
                active_base = Some(expected_base);
                unresolved.clone_from(&all_indices);
                // A refusal of the value may depend on the metadata it joins, so
                // only a missing key outlives the base.
                guardian_errors.retain(|index, _| unsupported.contains(index));
                rejected.clear();
                pinned_conflicts.clear();
                outdated.clear();
                retry_delay = run.poll_interval();
            }

            let submit_rows = unresolved
                .difference(&pinned_conflicts)
                .filter(|index| {
                    !unsupported.contains(*index)
                        && !rejected.contains_key(*index)
                        && !outdated.contains(*index)
                })
                .copied()
                .collect::<BTreeSet<_>>();
            let mut sessions = Vec::with_capacity(submit_rows.len());
            for outcome in self
                .connect_unresolved_formed_sessions(&authority, &submit_rows, run)
                .await?
            {
                match outcome {
                    MaintenanceConnection::Connected(session) => sessions.push(session),
                    MaintenanceConnection::Retryable { index, message } => {
                        guardian_errors.insert(index, message);
                    }
                }
            }

            // Seats that read another publication than this FA.
            let mut out_of_step = 0;
            if let Some(minimum) = &fee_minimum {
                let needs_update = minimum.send_ppm < minimum.min_send_ppm
                    || !minimum.is_recorded(snapshot.meta_value.as_deref())?;
                let mut agreeing = BTreeSet::new();
                for (index, result) in self.read_seat_fee_minimums(&sessions, fa_id, run).await {
                    match result {
                        Ok(Some(ppm)) if ppm == minimum.min_fedi_fee_ppm => {
                            agreeing.insert(index);
                        }
                        Ok(Some(ppm)) => {
                            out_of_step += 1;
                            guardian_errors
                                .insert(index, format!("knows a minimum Fedi fee of {ppm} ppm"));
                        }
                        Ok(None) if needs_update => {
                            outdated.insert(index);
                            guardian_errors
                                .insert(index, "predates the minimum Fedi fee".to_owned());
                        }
                        Ok(None) => {
                            agreeing.insert(index);
                        }
                        Err(error) => {
                            guardian_errors.insert(index, error.to_string());
                        }
                    }
                }
                let accepted = all_indices.len() - unresolved.len();
                if accepted + agreeing.len() < threshold {
                    agreeing.clear();
                }
                sessions.retain(|session| agreeing.contains(&session.index));
            }

            for (index, result) in self
                .submit_meta_field_wave(
                    &sessions,
                    fa_id,
                    expected_base,
                    &key,
                    &value,
                    fee_minimum.map(|minimum| minimum.min_fedi_fee_ppm),
                    run,
                )
                .await
            {
                match result {
                    Ok(MetaFieldSubmission::Accepted) => {
                        unresolved.remove(&index);
                        guardian_errors.remove(&index);
                    }
                    Ok(MetaFieldSubmission::BaseChanged) => {
                        guardian_errors.insert(index, "consensus metadata base changed".to_owned());
                    }
                    // A lost or hung response is ambiguous, never proof of
                    // refusal: it surfaces as the request timeout here (or as
                    // a connector-layer retryable outcome before the wave).
                    // A serialized `ManifoldGuardianError` can never prove local
                    // transport failure (see `ManifoldGuardianCallError` in
                    // `ports.rs`), so everything below is a wire-typed answer.
                    Err(MetaFieldSubmissionError::Driver(FaError::Timeout(message))) => {
                        guardian_errors.insert(index, message);
                    }
                    Err(MetaFieldSubmissionError::Driver(error)) => return Err(error),
                    Err(MetaFieldSubmissionError::ManifoldGuardian(
                        ManifoldGuardianError::MetaKeyRefused,
                    )) => {
                        unsupported.insert(index);
                        guardian_errors
                            .insert(index, ManifoldGuardianError::MetaKeyRefused.to_string());
                    }
                    Err(MetaFieldSubmissionError::ManifoldGuardian(
                        ManifoldGuardianError::SeatUnavailable,
                    )) => {
                        guardian_errors
                            .insert(index, ManifoldGuardianError::SeatUnavailable.to_string());
                    }
                    // Not retryable for this base and not a policy refusal of
                    // the value either: the guardian pinned this base to a
                    // different admitted target. Stop submitting to that seat
                    // and keep polling — the conflicting write converging (a
                    // fresh base) or an operator restart is what clears it.
                    Err(MetaFieldSubmissionError::ManifoldGuardian(
                        ManifoldGuardianError::MetaTargetConflict,
                    )) => {
                        pinned_conflicts.insert(index);
                        guardian_errors.insert(index, MAINTENANCE_TARGET_CONFLICT.to_owned());
                    }
                    Err(MetaFieldSubmissionError::ManifoldGuardian(error)) => {
                        guardian_errors.insert(index, error.to_string());
                        rejected.insert(index, error);
                    }
                }
            }

            // Read back immediately even when some connects/submissions
            // failed. A threshold may already have adopted the value while a
            // late sibling returned a terminal refusal or timeout.
            match self.read_formed_consensus(&authority, run).await {
                Ok(Ok(snapshot)) => {
                    consensus_error = None;
                    validate_consensus_metadata_size(snapshot.meta_value.as_deref()).map_err(
                        |error| FaError::MaintenanceConsensusTooLarge {
                            actual_bytes: error.actual_bytes,
                            max_bytes: error.max_bytes,
                        },
                    )?;
                    if updated(snapshot.meta_value.as_deref())? {
                        return Ok(());
                    }
                    let observed_base = MetaConsensusBase::from_consensus(
                        snapshot_meta_consensus(&snapshot)
                            .map_err(|reason| FaError::MaintenanceConsensusInvalid { reason })?,
                    );
                    if observed_base != expected_base {
                        active_base = None;
                        continue;
                    }
                }
                Ok(Err(error)) => consensus_error = Some(error.to_string()),
                Err(FaError::Timeout(message)) => consensus_error = Some(message),
                Err(error) => return Err(error),
            }

            let is_tolerated = |reason: &ManifoldGuardianError| {
                fee_minimum.is_some() && *reason == ManifoldGuardianError::MetaValueInvalid
            };
            let possible = all_indices.len() - unsupported.len() - rejected.len() - outdated.len();
            if let Some((index, reason)) = rejected
                .iter()
                .find(|(_, reason)| possible < threshold || !is_tolerated(reason))
            {
                return Err(FaError::MaintenanceRejected {
                    index: *index,
                    reason: reason.clone(),
                });
            }
            if possible < threshold {
                return Err(FaError::MaintenanceUnsupported {
                    unsupported: unsupported.union(&outdated).copied().collect(),
                    required: threshold,
                });
            }
            // Guardians poll the publication every few minutes, longer than a
            // caller should wait here.
            if possible - out_of_step < threshold {
                return Err(maintenance_convergence(
                    &unresolved,
                    &guardian_errors,
                    consensus_error,
                ));
            }
            sleep_for_maintenance_retry(
                run,
                &mut retry_delay,
                &unresolved,
                &guardian_errors,
                consensus_error.clone(),
            )
            .await?;
        }
    }

    /// Ask each seat which minimum Fedi fee it would record.
    async fn read_seat_fee_minimums(
        &self,
        sessions: &[SeatSession<F::Client>],
        fa_id: FaId,
        run: DriverRun<'_>,
    ) -> Vec<(u16, FaResult<Option<u64>>)> {
        let mut pending = sessions
            .iter()
            .map(|session| async move {
                let result = async {
                    let request = GetStatusRequest {
                        ts: Timestamp(now_secs()?),
                        fa_id,
                        seat_id: session.seat_id.clone(),
                    };
                    let request = run
                        .construct("signing GetStatus request", || self.sign(&request))
                        .await?;
                    let status = run
                        .call("reading a guardian's minimum Fedi fee", || {
                            Ok(session.client.get_status(request))
                        })
                        .await?
                        .map_err(|error| FaError::Registry(error.to_string()))?;
                    Ok(status.min_fedi_fee_ppm)
                }
                .await;
                (session.index, result)
            })
            .collect::<FuturesUnordered<_>>();
        let mut minimums = Vec::with_capacity(sessions.len());
        while let Some(minimum) = pending.next().await {
            minimums.push(minimum);
        }
        minimums
    }

    pub(crate) async fn connect_unresolved_formed_sessions(
        &self,
        authority: &crate::formation::PostFormedAuthority,
        unresolved: &BTreeSet<u16>,
        run: DriverRun<'_>,
    ) -> FaResult<Vec<MaintenanceConnection<F::Client>>> {
        let mut pending = FuturesUnordered::new();
        for seat in &authority.seats {
            if !unresolved.contains(&seat.index) {
                continue;
            }
            let index = seat.index;
            let seat_id = seat.seat_id.clone();
            let locator = seat.locator.clone();
            pending.push(async move {
                let result = run
                    .call("reconnecting to formed Manifold Guardian", || {
                        Ok(self.inner.ports.mg_connector.connect(&locator))
                    })
                    .await;
                (index, seat_id, result)
            });
        }

        let mut outcomes = Vec::with_capacity(unresolved.len());
        while let Some((index, seat_id, result)) = pending.next().await {
            match result {
                Ok(Ok(client)) => outcomes.push(MaintenanceConnection::Connected(SeatSession {
                    index,
                    client,
                    seat_id,
                })),
                Ok(Err(error)) => outcomes.push(MaintenanceConnection::Retryable {
                    index,
                    message: error.to_string(),
                }),
                Err(FaError::Timeout(message)) => {
                    outcomes.push(MaintenanceConnection::Retryable { index, message });
                }
                Err(error) => return Err(error),
            }
        }
        Ok(outcomes)
    }

    /// Read the formed federation's config and metadata, retrying a failed read
    /// until the run deadline.
    pub(crate) async fn read_maintenance_consensus(
        &self,
        fa_id: FaId,
        run: DriverRun<'_>,
    ) -> FaResult<FederationConsensusSnapshot> {
        let authority = self.maintenance_authority(fa_id).await?;
        let seats = authority.seats.iter().map(|seat| seat.index).collect();
        let mut retry_delay = run.poll_interval();
        loop {
            let error = match self.read_formed_consensus(&authority, run).await {
                Ok(Ok(snapshot)) => return Ok(snapshot),
                Ok(Err(error)) => error.to_string(),
                Err(FaError::Timeout(message)) => message,
                Err(error) => return Err(error),
            };
            sleep_for_maintenance_retry(
                run,
                &mut retry_delay,
                &seats,
                &BTreeMap::new(),
                Some(error),
            )
            .await?;
        }
    }

    pub(crate) async fn maintenance_authority(
        &self,
        fa_id: FaId,
    ) -> FaResult<crate::formation::PostFormedAuthority> {
        match self.inner.store.load_recovery(fa_id).await? {
            crate::db::FaRecovery::Idle => return Err(FaError::NoActiveFormation),
            crate::db::FaRecovery::Formation(recovery) => {
                return Err(FaError::MaintenanceWrongState {
                    phase: recovery.snapshot.phase,
                });
            }
            crate::db::FaRecovery::Formed(snapshot)
                if !matches!(
                    self.status(),
                    FaStatus::Formed(current)
                        if current.freshness == FormationFreshness::Fresh
                            && current.formation_id == snapshot.formation_id
                ) =>
            {
                return Err(FaError::MaintenanceUnsynced);
            }
            crate::db::FaRecovery::Formed(_) => {}
        }
        self.post_formed_authority(fa_id).await
    }
}

pub(crate) fn maintenance_convergence(
    unresolved: &BTreeSet<u16>,
    guardian_errors: &BTreeMap<u16, String>,
    consensus_error: Option<String>,
) -> FaError {
    FaError::MaintenanceConvergence {
        unresolved: unresolved.iter().copied().collect(),
        guardian_errors: guardian_errors
            .iter()
            .map(|(index, message)| (*index, message.clone()))
            .collect(),
        consensus_error,
    }
}

pub(crate) async fn sleep_for_maintenance_retry(
    run: DriverRun<'_>,
    delay: &mut Duration,
    unresolved: &BTreeSet<u16>,
    guardian_errors: &BTreeMap<u16, String>,
    consensus_error: Option<String>,
) -> FaResult<()> {
    if sleep_for_retry(run.deadline(), *delay).await.is_err() {
        return Err(maintenance_convergence(
            unresolved,
            guardian_errors,
            consensus_error,
        ));
    }
    // The public poll interval is a lower bound selected by the caller. The
    // private five-second value only caps exponential growth when that would
    // not silently make a larger caller-selected interval more aggressive.
    *delay = next_maintenance_retry_delay(run.poll_interval(), *delay);
    Ok(())
}

fn next_maintenance_retry_delay(configured_poll_interval: Duration, delay: Duration) -> Duration {
    let maximum_delay = configured_poll_interval.max(MAINTENANCE_RETRY_MAX_DELAY);
    delay.saturating_mul(2).min(maximum_delay)
}

#[cfg(test)]
pub(crate) fn first_three_maintenance_retry_delays(
    configured_poll_interval: Duration,
) -> [Duration; 3] {
    let first = configured_poll_interval;
    let second = next_maintenance_retry_delay(configured_poll_interval, first);
    [
        first,
        second,
        next_maintenance_retry_delay(configured_poll_interval, second),
    ]
}
