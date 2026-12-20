//! L4 seat lifecycle: allocation and the in-memory registry of seats.
//!
//! SQLite is the serialization point for cross-seat admission and the
//! lifetime port cursor. The registry map is a `std` `RwLock` held only for
//! lookup/insert. Everything about one particular seat after its
//! allocation — the lifecycle commands and the per-seat task that serializes
//! them — lives on `Seat`. SQLite records decisions made by that task.
//! Bounded live facts and outstanding payment hand-offs are loaded by
//! [`Fleet::open`].

mod payout;
mod seat_grant;
mod social_recovery;
mod transfer;

pub use seat_grant::{IssuedSeatGrant, IssuedSeatGrantStatus};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::anyhow;
use fedi_decentralized_domain::Pubkey;
use fedi_decentralized_service_manifold_guardian::{
    CreateSeatResponse, FaId, FederationId, GuardianTelemetrySeat, Plan, QuoteId, QuoteTerms,
    RefundTransaction, RefusalReason, SEAT_CAPACITY_EVENT, SafeEventJournal, SeatId,
    SeatScopedFaRequest, SignedResponse, TelemetryCapability, VerifiedFaRequest,
};
use tokio::sync::{Notify, Semaphore};

use crate::guardian_fee::{
    AccountId, Collected, FederationFeeStatus, FeePolicy, GuardianFeeAccountKey, GuardianFeeMeta,
    GuardianFeeVault, Remittance,
};
use crate::wallet::EcashPayoutWorker;
use crate::wallet::{ClaimOutcome, EcashClaimWorker, EcashWallet, Msats, VerifiedLockedPayment};

use crate::backup::BackupSink;
use crate::backup_worker::BackupWorker;
use crate::db::{
    Db, NewPayment, NewSeat, NewSeatGrant, Offer, QuoteSettings, SeatAdmissionResult, SeatRecord,
    SeatsConfigUpdate,
};
use crate::facts::{PortBase, SeatPorts};
use crate::host_pressure::{PressureSample, PressureState};
use crate::identity::RootMnemonic;
use crate::ordering_latency::OrderingLatencyState;
use crate::payout_wire::WalletDrainStatusWire;
use crate::push_callback::{CompletionCallbackInvoker, CompletionHookWorker, PushGatewayOrigin};
use crate::seat::{
    PaymentClaimStatus, Seat, SeatDurableState, SeatReport, SeatRuntimeDependencies, SeatSummary,
    SeatVerbError,
};
use crate::seat_process::{RespawnPolicy, SeatProcessConfig, SeatProcessSpawner};
use crate::seat_readiness::{
    ReadinessOutcome, ReadinessReport, UPTIME_SLOT_SECS, Uptime, UptimeGate, UptimeHistory,
};

// No `Debug`: [`SeatProcessConfig`] may hold a bitcoind password.
#[derive(Clone)]
pub struct FleetConfig {
    /// The environment this data root was bound to before onboarding.
    pub manifold_environment: fedi_decentralized_manifold_environment::ManifoldEnvironment,
    /// First port block base; a release constant, not an operator knob.
    /// Already a [`PortBase`] so an unusable base fails at configuration
    /// time instead of silently exhausting the port grid.
    pub first_port_base: PortBase,
    pub respawn: RespawnPolicy,
    pub process: SeatProcessConfig,
    /// Whether this environment's profile carries a setup-payment publisher.
    /// Without one no common set can ever be admitted, so a price could
    /// never be paid; `set_offered_price` refuses rather than selling seats
    /// no one can buy.
    pub setup_payments_configured: bool,
    /// Deployment-owned Guardian Verification Fee account used both when
    /// admitting votes and when judging the live policy shown to operators.
    pub guardian_verification_fee_account: Option<stability_pool_client::common::Account>,
    /// How often the backup worker rescans every seat with nothing marked
    /// ([`crate::backup_worker::DEFAULT_SCAN_INTERVAL`]).
    pub backup_scan_interval: Duration,
    /// Exact public push-gateway origin accepted for FA callback capabilities.
    /// `None` keeps ordinary MG operation available and ignores callbacks.
    pub push_gateway_origin: Option<PushGatewayOrigin>,
    /// Probe/retry cadence while one DKG completion callback is pending.
    pub push_callback_retry_interval: Duration,
    /// Network capability supplied by the binary composition root.
    pub completion_callback_invoker: Arc<dyn CompletionCallbackInvoker>,
    /// Process-boundary capability used to start supervised seat children.
    pub process_spawner: SeatProcessSpawner,
    /// Native guardian module validation, supplied by the binary that selects
    /// the bundled server modules and supported Bitcoin network.
    pub guardian_config_validator: Arc<dyn crate::transfer_native::GuardianConfigValidator>,
    /// Outbound RPC transport; retries and acceptance belong to this fleet.
    pub transfer_source: Arc<dyn crate::transfer_source::TransferSource>,
    /// Fresh destination trust admission, independent of the FA's grant.
    pub replacement_guardian_verifier:
        Arc<dyn crate::replacement_guardian::ReplacementGuardianVerifier>,
    /// The admitted feature policy the seats' fedimintd switches follow
    /// ([`crate::fedimintd_features`]). The fleet reads it before its first
    /// seat starts, so each child starts with the current switches before it
    /// builds its first iroh endpoint.
    pub fedimintd_features_policy:
        tokio::sync::watch::Receiver<Option<fedi_decentralized_domain::AdmittedFeaturePolicy>>,
}

/// How long one seat may take to stop its child for a seat runtime switch.
const SWITCH_STOP_TIMEOUT: Duration = Duration::from_secs(120);

/// Payment has already been authenticated and verified offline. Fleet owns
/// only the serialized allocation/refusal decision that follows verification.
pub struct VerifiedCreateSeat {
    pub fa_id: FaId,
    pub quote_id: QuoteId,
    pub quote_terms: QuoteTerms,
    /// `Paid` iff the quote is paid — the boundary verified that
    /// correlation along with the payment itself, so the fleet never
    /// re-derives paid-ness from the price.
    pub payment: VerifiedPayment,
    /// The grant the quote redeems, its signature verified by the boundary
    /// from the quote's own terms. Admission decides whether its nonce is
    /// still unused.
    pub seat_grant: Option<fedi_decentralized_service_manifold_guardian::SeatGrant>,
}

/// Why [`Fleet::create_seat`] answered with an error rather than a signed
/// acceptance or refusal.
#[derive(Debug, thiserror::Error)]
pub enum CreateSeatError {
    /// The quote redeems a grant whose nonce another seat already used, or
    /// that the operator revoked.
    #[error("seat grant already used or revoked")]
    SeatGrantUnusable,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<crate::db::DbError> for CreateSeatError {
    fn from(error: crate::db::DbError) -> Self {
        Self::Internal(error.into())
    }
}

/// The already-verified payment accompanying a creation: free, or an
/// offline-verified locked payment carrying everything its own settlement
/// needs — the claim's addressing, the evidence to persist, and (inside
/// the opaque wallet payment) the fee-checked FA refund outputs. The
/// refund transaction is instantiated only after the durable admission
/// decision returns a refusal.
pub enum VerifiedPayment {
    Free,
    Locked {
        federation_id: FederationId,
        payment: VerifiedLockedPayment,
    },
    /// Test-only paid payment: its claim is a no-op and the refund bytes are
    /// supplied directly, so allocation tests can exercise the paid decision
    /// paths without any wallet cryptography.
    #[cfg(test)]
    TestRefund {
        federation_id: FederationId,
        transaction: RefundTransaction,
    },
}

impl VerifiedPayment {
    /// The payment ledger row persisted with an accepted paid seat.
    fn accepted_payment(&self) -> Option<NewPayment> {
        match self {
            VerifiedPayment::Locked { payment, .. } => Some(NewPayment {
                evidence: payment.claim_evidence().clone(),
            }),
            VerifiedPayment::Free => None,
            #[cfg(test)]
            VerifiedPayment::TestRefund { .. } => Some(NewPayment {
                evidence: crate::wallet::EcashClaimEvidence::test(0),
            }),
        }
    }

    /// A paid payment's refund settlement material: the federation it
    /// settles against and the signed refund transaction. `None` for free.
    fn into_refund(self) -> Option<(FederationId, RefundTransaction)> {
        match self {
            VerifiedPayment::Free => None,
            VerifiedPayment::Locked {
                federation_id,
                payment,
                ..
            } => Some((federation_id, payment.into_refund_transaction())),
            #[cfg(test)]
            VerifiedPayment::TestRefund {
                federation_id,
                transaction,
            } => Some((federation_id, transaction)),
        }
    }
}

/// Operator-facing state of one accepted payment federation.
#[derive(Clone, Debug)]
pub struct PaymentFederationStatus {
    pub federation_id: FederationId,
    /// Member of the currently admitted common setup-payment set. A
    /// `false` here is a durable wallet leftover of a removed member; after a
    /// restart, listing and sweep reopen its client on demand.
    pub accepted: bool,
    pub receivable: bool,
    /// Explicit, fail-closed wallet value and operation projection.
    pub wallet: WalletDrainStatusWire,
}

/// The operator-controlled input to quoting, and nothing else. Quote terms are
/// a function of this value and the request; the offer epoch labels the
/// exact value under which they were priced.
/// The shared availability view used by RPC and to gate advertising.
///
/// Capacity leaves the daemon only as the RPC boolean and as the decision to
/// publish or skip an advertisement. The seat count remains operator-private.
pub(crate) struct AvailabilitySnapshot {
    pub(crate) accepting_seats: bool,
    pub(crate) limits: crate::db::SeatLimits,
    /// `None` before the first CPU measurement.
    pub(crate) cpu_capacity: Option<crate::cpu_capacity::CpuCapacity>,
    pub(crate) available_seats: u32,
    pub(crate) plans: Vec<Plan>,
}

pub struct FleetNostrHost {
    fleet: Arc<Fleet>,
    iroh_endpoint_id: String,
    /// Commitment-signing service pubkey, the same value the locator
    /// carries, so advertisement and locator can never disagree.
    service_pubkey: secp256k1::XOnlyPublicKey,
}

impl FleetNostrHost {
    pub fn new(
        fleet: Arc<Fleet>,
        iroh_endpoint_id: String,
        service_pubkey: secp256k1::XOnlyPublicKey,
    ) -> Self {
        Self {
            fleet,
            iroh_endpoint_id,
            service_pubkey,
        }
    }

    /// What a directory runtime reads out of the daemon each cycle.
    ///
    /// Read-only and whole: `None` suppresses publication while the MG is not
    /// accepting seats; otherwise the snapshot contains the whole advertisement.
    pub async fn advertisement(&self) -> Option<crate::directory::AdvertisementSnapshot> {
        let snapshot = self.fleet.availability_snapshot().await;
        // Each advertisement cycle reports capacity, even without publication.
        tracing::info!(
            safe_to_share = true,
            mg_version = env!("CARGO_PKG_VERSION"),
            max_seats = snapshot.limits.max_seats,
            memory_max_seats = snapshot.limits.memory_max_seats,
            policy_max_seats = snapshot.limits.policy_max_seats,
            cpu_max_seats = snapshot.limits.cpu_max_seats,
            cpu_count = snapshot
                .cpu_capacity
                .as_ref()
                .map(|cpu| cpu.cpu_count.get()),
            cpu_iterations_per_sec = snapshot
                .cpu_capacity
                .as_ref()
                .map(|cpu| cpu.iterations_per_sec),
            cpu_single_core_iterations_per_sec = snapshot
                .cpu_capacity
                .as_ref()
                .map(|cpu| cpu.single_core_iterations_per_sec),
            disk_max_seats = snapshot.limits.disk_max_seats,
            unlock_max_seats = snapshot.limits.unlock_max_seats,
            monthly_data_budget = %snapshot.limits.monthly_data_budget,
            available_seats = snapshot.available_seats,
            accepting_seats = snapshot.accepting_seats,
            "{SEAT_CAPACITY_EVENT}"
        );
        snapshot
            .accepting_seats
            .then_some(crate::directory::AdvertisementSnapshot {
                iroh_endpoint_id: self.iroh_endpoint_id.clone(),
                service_pubkey: self.service_pubkey,
                plans: snapshot.plans,
                uptime: self
                    .fleet
                    .seat_readiness()
                    .and_then(|report| report.uptime_comparison)
                    .map(|comparison| comparison.scores),
            })
    }

    /// Wait until daemon-owned state that contributes to the advertisement may
    /// have changed. Notifications coalesce: the publisher always rebuilds one
    /// complete snapshot instead of replaying individual mutations.
    pub async fn advertisement_changed(&self) {
        self.fleet.advertisement_changed.notified().await;
    }
}

/// Couples durable retention of the admitted setup-payment publication to
/// this fleet's quote policy: the nostr boundary's admission calls back into
/// this store, which replaces the retained event and the derived accepted
/// membership — bumping the offer epoch when a member was removed — in one
/// database transaction ([`Db::replace_setup_payment_policy`]).
pub struct FleetSetupPaymentPolicyStore {
    db: Db,
}

/// Durable cache owned by the fleet and populated only by explicit
/// Holder-authorization enrollment refreshes from the Nostr boundary.
pub struct FleetHolderAuthorizationStore {
    db: Db,
}

impl FleetHolderAuthorizationStore {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    pub async fn load(&self, max_issued_at: u64) -> anyhow::Result<Option<String>> {
        Ok(self
            .db
            .holder_authorization_event_json(max_issued_at)
            .await?)
    }

    pub async fn replace(
        &self,
        authorization_issued_at: u64,
        event_json: &str,
        max_issued_at: u64,
    ) -> anyhow::Result<()> {
        self.db
            .replace_holder_authorization_event(authorization_issued_at, event_json, max_issued_at)
            .await?;
        Ok(())
    }
}

impl FleetSetupPaymentPolicyStore {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Load the durably retained complete event JSON, if any.
    pub async fn load(&self) -> anyhow::Result<Option<String>> {
        Ok(self.db.setup_payment_event_json().await?)
    }

    /// Atomically retain a newly admitted event (already authenticated and
    /// strictly above the stored one in replacement order) together with its
    /// admitted membership.
    ///
    /// The event and its policy consequences — the derived accepted
    /// membership, and a fresh offer epoch when a member was removed — land in
    /// one database transaction, so a crash can never retain a replacement
    /// without its policy effect. This is not the only offer-epoch writer, so
    /// it composes with concurrent bumps rather than owning the epoch.
    pub async fn replace(
        &self,
        event_json: &str,
        admitted: &fedi_decentralized_domain::AdmittedSetupPaymentFederations,
    ) -> anyhow::Result<()> {
        let member_ids: Vec<FederationId> = admitted
            .iter()
            .map(|(federation_id, _)| FederationId(federation_id.0.clone()))
            .collect();
        self.db
            .replace_setup_payment_policy(event_json, &member_ids)
            .await?;
        Ok(())
    }
}

pub struct Fleet {
    config: FleetConfig,
    db: Db,
    identity: Arc<RootMnemonic>,
    wallet: Arc<dyn EcashWallet>,
    /// The reconciling publisher of recovery documents
    /// (SPEC-nostr-backup-restore). A worker with no sink is inert, which is
    /// a test-only construction: the daemon's relay comes from the Manifold
    /// environment profile.
    backup: Arc<BackupWorker>,
    completion_hooks: CompletionHookWorker,
    transfers: crate::transfer_worker::TransferWorker,
    fedimint_connectors: fedimint_connectors::ConnectorRegistry,
    claims: Arc<dyn EcashClaimWorker>,
    payouts: Arc<dyn EcashPayoutWorker>,
    seats: Arc<RwLock<HashMap<SeatId, Arc<Seat>>>>,
    telemetry_generation: AtomicU64,
    telemetry_registration_changed: Notify,
    /// Edge trigger for the Nostr runtime to rebuild its advertisement. This is
    /// deliberately independent of the offer epoch, whose only job is quote
    /// validation.
    advertisement_changed: Arc<Notify>,
    /// Fail-fast bound on admitted transfer requests, shared by every seat and
    /// held through the seat reply, below the transport's shared RPC limit.
    replacement_admissions: Semaphore,
    /// The daemon's latest readiness report, for the operator. Admission
    /// reads the durable verdict instead.
    seat_readiness: Mutex<Option<ReadinessReport>>,
    /// The operator's linked phone: offer and evaluator memory
    /// ([`crate::guardian_link`]).
    pub(crate) guardian_link: crate::guardian_link::GuardianLinkState,
    /// The runtime switches seats set on their fedimintd
    /// ([`crate::fedimintd_features`]); every seat loop watches them.
    pub(crate) fedimintd_features: tokio::sync::watch::Sender<crate::fedimintd_features::Features>,
    /// How seat children start; `None` while [`Self::switch_seat_runtime`]
    /// has them stopped. Every seat loop watches it.
    seat_spawner: tokio::sync::watch::Sender<Option<SeatProcessSpawner>>,
    /// This MG's private draw source for staged rollouts.
    rollout_seed: crate::rollout::RolloutSeed,
    /// The seat runtime in force, held for the whole of a switch.
    placed: tokio::sync::Mutex<crate::seat_runtime::Placed>,
    /// The admitted feature policy, bound once by the daemon when its Nostr
    /// boundary exists. Unbound reads as no policy admitted yet.
    feature_policy: std::sync::OnceLock<
        tokio::sync::watch::Receiver<Option<fedi_decentralized_domain::AdmittedFeaturePolicy>>,
    >,
    /// This daemon's Iroh endpoint id, bound once the router exists; the link
    /// offer names it so the phone can dial back.
    iroh_endpoint_id: std::sync::OnceLock<String>,
}

/// Failure while resolving a capability-scoped guardian metrics target.
#[derive(Debug)]
pub enum TelemetryAccessError {
    /// Capability mismatch.
    Unauthorized,
    /// The capability is valid but the child has not reached Running, is
    /// decommissioned, or cannot currently report its lifecycle.
    Unavailable,
}

impl Fleet {
    /// Open the store, rebuild the in-memory registry from it, and respawn
    /// every created seat's child. Ordinary ceremony phase is rederived by
    /// probing whenever a verb needs it. Completion callbacks are the explicit
    /// exception: their pending/operator-blocked/terminal outcome is durable,
    /// and one fleet-wide worker reconstructs delivery independently of seats.
    pub async fn open(
        db: Db,
        config: FleetConfig,
        wallet: Arc<dyn EcashWallet>,
    ) -> anyhow::Result<Self> {
        // A discarding sink, not an absent one: every fleet has a backup
        // worker, and callers without a relay — tests — get one whose
        // "relay" confirms everything and stores nothing.
        Self::open_with_wallet(
            db,
            config,
            async |_| Ok(wallet),
            async |_| Ok(Arc::new(crate::backup::DiscardBackupSink) as _),
        )
        .await
    }

    /// Like [`Fleet::open`], but the wallet is built from the install's
    /// root identity (which lives in this fleet's database, so it is not
    /// known before open).
    pub async fn open_with_wallet(
        db: Db,
        config: FleetConfig,
        wallet: impl AsyncFnOnce(&RootMnemonic) -> anyhow::Result<Arc<dyn EcashWallet>>,
        backup: impl AsyncFnOnce(&RootMnemonic) -> anyhow::Result<Arc<dyn BackupSink>>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !config.push_callback_retry_interval.is_zero(),
            "push callback retry interval must be nonzero"
        );
        tokio::fs::create_dir_all(&config.process.data_root)
            .await
            .map_err(|err| {
                anyhow!(
                    "create fleet data root {}: {err}",
                    config.process.data_root.display()
                )
            })?;
        db.bind_manifold_environment(config.manifold_environment)
            .await?;
        anyhow::ensure!(
            db.onboarding_stage().await? == crate::db::OnboardingStage::Complete,
            "this Manifold Fedimint Guardian has not completed setup"
        );
        // A fleet is opened against an identity that already exists. Acquiring
        // one is onboarding's job ([`crate::onboarding`]), and it happens
        // before this: every key below derives from the phrase, so there is
        // nothing here that could run without it.
        let identity = Arc::new(
            db.load_identity()
                .await?
                .ok_or_else(|| anyhow!("this Manifold Fedimint Guardian has not been set up"))?,
        );
        let telemetry_generation = db.telemetry_capability_generation().await?;
        let wallet = wallet(&identity).await?;
        let claims = wallet.clone().start_claim_worker(db.clone());
        let payout_identity = identity.clone();
        let payouts = wallet.clone().start_payout_worker(
            db.clone(),
            Arc::new(move |seat_id| payout_identity.derive_guardian_fee_account_key(seat_id)),
        );
        // The worker's first scan covers the whole fleet, so startup needs no
        // per-seat marking: anything whose durable state moved while the
        // daemon was down — or whose last publish confirmed but crashed
        // before its record — is found by comparison, and everything else
        // costs a hash, not a relay round trip.
        // Seats written by a release before the plaintext layout convert
        // here, before the backup worker's first scan can look for their
        // archive and before any child starts. Every seat, not only those
        // with a formed row: a ceremony whose `ConfigPersisted` was lost has
        // a legacy directory and no row yet, and the child's own
        // already-configured recovery would otherwise form it unmigrated. A
        // private config this fleet's own derived credential cannot open is
        // unreadable or mismatched recovery material — a corrupt file is as
        // likely as a wrong mnemonic — and the daemon refuses to start
        // rather than run a guardian it cannot back up.
        for seat in db.list_seats().await? {
            let seat_id = &seat.facts.seat_id;
            let data_dir = crate::seat_process::seat_data_dir(&config.process, seat.facts.seat_no);
            // Both events carry only the opaque seat id and a fixed label:
            // the error's text may name files or dependency output, so it
            // goes to the startup error alone.
            match crate::legacy_layout::migrate_seat_data_dir(
                &data_dir,
                &identity.derive_seat_keys(seat_id).api_auth,
            )
            .await
            {
                Ok(outcome) => tracing::info!(
                    safe_to_share = true,
                    seat_id = %seat_id,
                    stage = "config_layout_migration",
                    outcome = outcome.as_str(),
                    "guardian config layout checked"
                ),
                Err(error) => {
                    tracing::error!(
                        safe_to_share = true,
                        seat_id = %seat_id,
                        stage = "config_layout_migration",
                        failure_kind = error.kind(),
                        "guardian config layout migration failed; refusing to start"
                    );
                    return Err(anyhow::Error::from(error).context(format!(
                        "seat {seat_id}: its guardian config is unreadable or does not belong to \
                         this mnemonic; refusing to start"
                    )));
                }
            }
        }
        let backup = BackupWorker::new(backup(&identity).await?, config.backup_scan_interval);
        db.validate_completion_callbacks().await?;
        backup.spawn(db.clone(), config.process.clone());
        let completion_hooks = CompletionHookWorker::new(
            db.clone(),
            config.push_gateway_origin.clone(),
            config.push_callback_retry_interval,
            config.completion_callback_invoker.clone(),
        );
        let fedimint_connectors =
            fedimint_connectors::ConnectorRegistry::build_from_server_defaults()
                .bind()
                .await;
        let transfer_wake = crate::transfer_worker::TransferWake::default();
        let fedimintd_features =
            crate::fedimintd_features::follow_policy(config.fedimintd_features_policy.clone());
        let seat_records = db.list_seats().await?;
        // Placed with every seat stopped, before the first one starts; a later
        // change switches them live (`crate::seat_runtime`).
        let rollout_seed = crate::rollout::RolloutSeed::load(&db).await?;
        let seat_runtime = crate::seat_runtime::wanted_now(
            &config.process_spawner,
            config.fedimintd_features_policy.borrow().as_ref(),
            &rollout_seed,
        );
        let seat_nos: Vec<_> = seat_records
            .iter()
            .map(|record| record.facts.seat_no)
            .collect();
        let spawner = crate::seat_runtime::place(
            &config.process,
            &seat_nos,
            seat_runtime,
            &config.process_spawner,
            fedimintd_features.subscribe(),
        )
        .await?;
        let seat_spawner = tokio::sync::watch::Sender::new(Some(spawner.clone()));
        let mut map = HashMap::new();
        for seat in seat_records {
            let SeatRecord {
                facts,
                decommissioned_at_ms,
            } = seat;
            let formed_invite = db.formed_federation_invite(&facts.seat_id).await?;
            let transfer_phase = db.transfer_phase(&facts.seat_id).await?;
            let ports =
                SeatPorts::from_base(facts.seat_no.port_base(config.first_port_base).ok_or_else(
                    || anyhow!("stored seat_no {} exceeds port grid", facts.seat_no.0),
                )?);
            let keys = crate::transfer_native::load_effective_keys(&db, &identity, &facts).await?;
            let seat = Seat::start(
                SeatDurableState {
                    facts,
                    formed_invite,
                    decommissioned_at_ms,
                    transfer_phase,
                },
                SeatRuntimeDependencies {
                    db: db.clone(),
                    process: config.process.clone(),
                    policy: config.respawn,
                    keys,
                    own_mg_pubkey: attestation_pubkey(&identity),
                    ports,
                    fedimint_connectors: fedimint_connectors.clone(),
                    backup: backup.clone(),
                    completion_hooks: completion_hooks.wake_handle(),
                    transfer_wake: transfer_wake.clone(),
                    process_spawner: seat_spawner.subscribe(),
                    fedimintd_features: fedimintd_features.subscribe(),
                },
            );
            map.insert(seat.facts().seat_id.clone(), seat);
        }

        let seats = Arc::new(RwLock::new(map));
        let advertisement_changed = Arc::new(Notify::new());
        let transfers = crate::transfer_worker::TransferWorker::new(
            db.clone(),
            config.clone(),
            identity.clone(),
            seats.clone(),
            advertisement_changed.clone(),
            transfer_wake,
        );
        let fleet = Self {
            config,
            db,
            identity,
            wallet,
            backup,
            completion_hooks,
            transfers,
            fedimint_connectors,
            claims,
            payouts,
            seats,
            telemetry_generation: AtomicU64::new(telemetry_generation),
            telemetry_registration_changed: Notify::new(),
            advertisement_changed,
            replacement_admissions: Semaphore::new(4),
            seat_readiness: Mutex::new(None),
            guardian_link: Default::default(),
            fedimintd_features,
            seat_spawner,
            rollout_seed,
            placed: tokio::sync::Mutex::new(crate::seat_runtime::Placed {
                runtime: seat_runtime,
                spawner,
                closed: false,
            }),
            feature_policy: std::sync::OnceLock::new(),
            iroh_endpoint_id: std::sync::OnceLock::new(),
        };
        Ok(fleet)
    }

    /// Supply the admitted feature policy whose switches the fleet's
    /// operator features read: the guardian link, ecash payouts and
    /// bring-your-own guardians. Set once;
    /// a second call is ignored.
    pub fn bind_feature_policy(
        &self,
        policy: tokio::sync::watch::Receiver<
            Option<fedi_decentralized_domain::AdmittedFeaturePolicy>,
        >,
    ) {
        let _ = self.feature_policy.set(policy);
    }

    /// The feature policy this MG holds now, or `None` before one is admitted.
    pub(crate) fn feature_policy(
        &self,
    ) -> Option<fedi_decentralized_domain::AdmittedFeaturePolicy> {
        self.feature_policy
            .get()
            .and_then(|policy| policy.borrow().clone())
    }

    /// The admitted feature policy as it changes, or `None` before the daemon
    /// binds it.
    pub(crate) fn feature_policy_changes(
        &self,
    ) -> Option<
        tokio::sync::watch::Receiver<Option<fedi_decentralized_domain::AdmittedFeaturePolicy>>,
    > {
        self.feature_policy.get().cloned()
    }

    /// Whether this network offers bring-your-own guardians, from the
    /// feature policy this MG holds now, or its Manifold environment's default
    /// ([`REQ-bring-your-own-guardians`](../../../../specs/REQ-bring-your-own-guardians.md)).
    /// It gates nothing in the daemon: an MG that already runs without a badge
    /// keeps issuing guardian codes when the flag turns off.
    pub fn badgeless_mg(&self) -> bool {
        self.config().manifold_environment.badgeless_mg(
            self.feature_policy()
                .and_then(|policy| policy.badgeless_mg()),
        )
    }

    pub fn identity(&self) -> &RootMnemonic {
        &self.identity
    }

    /// One root-derived bearer for every telemetry resource owned by this
    /// MG. It is handed only to the enrollment transport.
    pub fn telemetry_capability(&self) -> TelemetryCapability {
        self.telemetry_registration_capability().1
    }

    /// Return one coherent generation and capability pair for registration.
    ///
    /// Repeated reads are idempotent until an owner explicitly rotates the
    /// MG-wide capability.
    pub fn telemetry_registration_capability(&self) -> (u64, TelemetryCapability) {
        let generation = self.telemetry_generation.load(Ordering::SeqCst);
        let capability = self.identity.derive_telemetry_capability(generation);
        (generation, capability)
    }

    /// Rotate the one MG-wide telemetry capability and wake registration.
    /// The previous capability stops authorizing every telemetry surface
    /// before this returns.
    pub async fn reenroll_telemetry(&self) -> anyhow::Result<()> {
        let generation = self.db.rotate_telemetry_capability_generation().await?;
        // Concurrent owner-local commands may finish on different runtime
        // threads. Never let a later continuation reinstall an older durable
        // generation in memory.
        self.telemetry_generation
            .fetch_max(generation, Ordering::SeqCst);
        self.telemetry_registration_changed.notify_one();
        Ok(())
    }

    /// Wait until an operator rotation requires immediate re-registration.
    pub async fn telemetry_registration_changed(&self) {
        self.telemetry_registration_changed.notified().await;
    }

    /// Snapshot all known seats, decommissioned ones included, each with the
    /// lifecycle state its status report derives. Seat identity is resource
    /// discovery, not an authorization scope. A seat whose data directory
    /// cannot be inspected makes the listing unavailable rather than misstate
    /// that seat.
    pub fn telemetry_seats(&self) -> Result<Vec<GuardianTelemetrySeat>, TelemetryAccessError> {
        let seats = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut advertised = Vec::with_capacity(seats.len());
        for seat in seats {
            let report = seat
                .current_report()
                .map_err(|_| TelemetryAccessError::Unavailable)?;
            advertised.push(GuardianTelemetrySeat {
                seat_id: seat.facts().seat_id.clone(),
                state: report.telemetry_state(),
            });
        }
        advertised.sort_by(|left, right| left.seat_id.cmp(&right.seat_id));
        Ok(advertised)
    }

    /// Validate the common MG telemetry bearer without inspecting a seat or
    /// journal selection.
    pub fn authorize_telemetry(
        &self,
        supplied: &TelemetryCapability,
    ) -> Result<(), TelemetryAccessError> {
        let expected = self.telemetry_capability();
        if constant_time_eq::constant_time_eq(expected.as_bytes(), supplied.as_bytes()) {
            Ok(())
        } else {
            Err(TelemetryAccessError::Unauthorized)
        }
    }

    /// Validate the common bearer before selecting a running seat's fixed
    /// loopback metrics port.
    pub async fn authorize_telemetry_scrape(
        &self,
        seat_id: &SeatId,
        supplied: &TelemetryCapability,
    ) -> Result<u16, TelemetryAccessError> {
        self.authorize_telemetry(supplied)?;
        let seat = self
            .seat_by_id(seat_id)
            .ok_or(TelemetryAccessError::Unavailable)?;
        running_metrics_port(&seat)
            .await
            .ok_or(TelemetryAccessError::Unavailable)
    }

    /// The loopback metrics port of every seat whose child is running, for
    /// the readiness ordering latency check.
    pub async fn running_seat_metrics_ports(&self) -> Vec<(SeatId, u16)> {
        let seats = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .iter()
            .map(|(seat_id, seat)| (seat_id.clone(), seat.clone()))
            .collect::<Vec<_>>();
        let mut running = Vec::with_capacity(seats.len());
        for (seat_id, seat) in seats {
            if let Some(port) = running_metrics_port(&seat).await {
                running.push((seat_id, port));
            }
        }
        running
    }

    pub fn safe_event_journals(&self) -> Vec<SafeEventJournal> {
        let mut journals = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .keys()
            .cloned()
            .map(|seat_id| SafeEventJournal::Seat { seat_id })
            .collect::<Vec<_>>();
        journals.sort();
        journals.insert(0, SafeEventJournal::Mg);
        // Listed once a seats host has written it, and kept after the MG
        // returns to a process per seat so its tail can still be collected.
        if self
            .safe_event_journal_dir(&SafeEventJournal::SeatsHost)
            .is_some()
        {
            journals.push(SafeEventJournal::SeatsHost);
        }
        journals
    }

    pub fn safe_event_journal_dir(&self, journal: &SafeEventJournal) -> Option<PathBuf> {
        match journal {
            SafeEventJournal::Mg => Some(self.config.process.data_root.join("safe-events/fman")),
            SafeEventJournal::Seat { seat_id } => self.seat_by_id(seat_id).map(|seat| {
                crate::seat_process::safe_event_dir(&self.config.process, seat.facts().seat_no)
            }),
            SafeEventJournal::SeatsHost => Some(crate::seat_process::seats_host_safe_event_dir(
                &self.config.process,
            ))
            .filter(|directory| directory.is_dir()),
        }
    }

    /// Shared database pool handed to deep infrastructure modules that own
    /// their private tables and queries.
    pub fn database_pool(&self) -> sqlx::SqlitePool {
        self.db.pool().clone()
    }

    pub fn config(&self) -> &FleetConfig {
        &self.config
    }

    pub(crate) fn db(&self) -> &Db {
        &self.db
    }

    /// Record the Iroh endpoint id the daemon serves on. Set once; a second
    /// call with the same id is a no-op.
    pub fn bind_iroh_endpoint_id(&self, id: String) {
        let _ = self.iroh_endpoint_id.set(id);
    }

    pub(crate) fn iroh_endpoint_id(&self) -> Option<String> {
        self.iroh_endpoint_id.get().cloned()
    }

    /// This MG's private draw source for staged rollouts.
    pub(crate) fn rollout_seed(&self) -> &crate::rollout::RolloutSeed {
        &self.rollout_seed
    }

    /// The spawner the daemon was configured with, before any seats host.
    pub(crate) fn base_spawner(&self) -> &SeatProcessSpawner {
        &self.config.process_spawner
    }

    /// Run every seat under `to`: stop every seat's child, move the stores,
    /// and start the children again under the new runtime, without
    /// restarting the daemon. A seat that cannot stop now (its DKG runs, or a
    /// transfer moves it) refuses the switch, and every seat runs on as
    /// before.
    pub async fn switch_seat_runtime(
        &self,
        to: fedi_decentralized_domain::SeatRuntime,
    ) -> anyhow::Result<crate::seat_runtime::Switched> {
        use crate::seat_runtime::Switched;
        let mut placed = self.placed.lock().await;
        if placed.closed {
            return Ok(Switched::Closed);
        }
        let from = placed.runtime;
        if from == to {
            return Ok(Switched::Already);
        }
        tracing::info!(
            safe_to_share = true,
            ?from,
            ?to,
            "switching the seat runtime"
        );
        // From here no child starts until the switch publishes a spawner.
        self.seat_spawner.send_replace(None);
        let seats = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for seat in &seats {
            let stopped = tokio::time::timeout(SWITCH_STOP_TIMEOUT, seat.stop_for_switch())
                .await
                .unwrap_or(Err(crate::seat::SwitchRefused::Unanswered));
            if let Err(reason) = stopped {
                tracing::info!(
                    safe_to_share = true,
                    seat_id = %seat.facts().seat_id,
                    reason = reason.kind(),
                    ?to,
                    "seat runtime switch waits for a seat"
                );
                self.seat_spawner.send_replace(Some(placed.spawner.clone()));
                return Ok(Switched::Refused);
            }
        }
        if let SeatProcessSpawner::Hosted(host) = &placed.spawner {
            // Releases the shared store, which the move needs.
            host.stop().await;
        }
        let seat_nos = self
            .db
            .list_seats()
            .await?
            .iter()
            .map(|record| record.facts.seat_no)
            .collect::<Vec<_>>();
        let spawner = match crate::seat_runtime::place(
            &self.config.process,
            &seat_nos,
            to,
            &self.config.process_spawner,
            self.fedimintd_features.subscribe(),
        )
        .await
        {
            Ok(spawner) => spawner,
            Err(error) => {
                // Some seats may have moved: place them back for the runtime
                // they ran under, which a seat that cannot move survives.
                let spawner = match crate::seat_runtime::place(
                    &self.config.process,
                    &seat_nos,
                    from,
                    &self.config.process_spawner,
                    self.fedimintd_features.subscribe(),
                )
                .await
                {
                    Ok(spawner) => spawner,
                    Err(back) => {
                        tracing::warn!(
                            error = format_args!("{back:#}"),
                            "could not place the seats back for their runtime"
                        );
                        placed.spawner.clone()
                    }
                };
                placed.spawner = spawner.clone();
                self.seat_spawner.send_replace(Some(spawner));
                return Err(error);
            }
        };
        placed.runtime = to;
        placed.spawner = spawner.clone();
        self.seat_spawner.send_replace(Some(spawner));
        tracing::info!(
            safe_to_share = true,
            ?from,
            ?to,
            "switched the seat runtime"
        );
        Ok(Switched::Done)
    }

    /// Stop every supervised child. Used by the daemon before process exit and
    /// by embedders before dropping the runtime; `Drop` remains best-effort.
    pub async fn shutdown(&self) {
        // No switch starts children again after this.
        self.placed.lock().await.closed = true;
        self.transfers.shutdown().await;
        self.completion_hooks.shutdown().await;
        self.claims.shutdown().await;
        let seats = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for seat in seats {
            seat.stop().await;
        }
    }

    /// One coherent epoch for quote policy and operator reads.
    pub(crate) async fn operator_settings(&self) -> QuoteSettings {
        self.db
            .offer_snapshot(self.config.first_port_base)
            .await
            .expect("stored quote settings are valid")
            .offer
            .settings
    }

    pub async fn offered_plans(&self) -> Vec<Plan> {
        self.operator_settings().await.plans()
    }

    /// The payment wallet, for the boundary's quote/verification calls.
    /// The fleet's own job stays the serialized allocation decision;
    /// wallet operations that need no such serialization go straight to
    /// the wallet.
    pub fn wallet(&self) -> &Arc<dyn EcashWallet> {
        &self.wallet
    }

    /// Replace the operator's offer: a price to sell seats at, or nothing to
    /// stop selling. There is one plan to offer, so a price is the whole
    /// offer; [`Fleet::offered_plans`] renders it as the wire states it.
    pub async fn set_offered_price(&self, price: Option<Msats>) -> anyhow::Result<()> {
        if matches!(price, Some(Msats(price)) if price > 0)
            && !self.config.setup_payments_configured
        {
            anyhow::bail!(
                "this environment has no setup-payment publisher, so a paid seat could never \
                 be paid for; a zero price or no price remains available"
            );
        }
        self.db.set_offered_price(price).await?;
        self.advertisement_changed.notify_one();
        Ok(())
    }

    /// The operator's limit on total seats; `None` is automatic.
    pub async fn max_seats(&self) -> Option<u32> {
        self.db
            .max_seats()
            .await
            .expect("stored max seats are valid")
    }

    pub async fn set_max_seats(&self, max_seats: Option<u32>) -> anyhow::Result<()> {
        self.update_seats_config(SeatsConfigUpdate {
            max_seats: Some(max_seats),
            ..SeatsConfigUpdate::default()
        })
        .await?;
        Ok(())
    }

    /// Replace the operator's monthly data budget. Only a GB budget limits
    /// seats, and it only stops new sales; running seats keep running.
    pub async fn set_monthly_data_budget(
        &self,
        monthly_data_budget: fedi_decentralized_service_manifold_guardian::MonthlyDataBudget,
    ) -> anyhow::Result<()> {
        self.update_seats_config(SeatsConfigUpdate {
            monthly_data_budget: Some(monthly_data_budget),
            ..SeatsConfigUpdate::default()
        })
        .await?;
        Ok(())
    }

    /// Apply one change to what limits admission; see
    /// [`crate::db::Db::update_seats_config`]. Returns whether a stored value
    /// changed.
    pub(crate) async fn update_seats_config(
        &self,
        update: SeatsConfigUpdate,
    ) -> anyhow::Result<bool> {
        let changed = self
            .db
            .update_seats_config(update, self.config.first_port_base)
            .await?;
        if changed {
            self.advertisement_changed.notify_one();
        }
        Ok(changed)
    }

    pub async fn available_slots(&self) -> u32 {
        self.db
            .offer_snapshot(self.config.first_port_base)
            .await
            .expect("offer snapshot")
            .slots
    }

    /// Capacity, epoch, and quote settings used to mint a quote, read in
    /// one database transaction.
    pub(crate) async fn quote_offer(&self) -> Option<Offer> {
        let snapshot = self
            .db
            .offer_snapshot(self.config.first_port_base)
            .await
            .expect("offer snapshot");
        (snapshot.slots > 0 && snapshot.ready_for_new_seats).then_some(snapshot.offer)
    }

    /// Record the daemon's latest readiness report.
    ///
    /// The verdict is durable, so a restart resumes it. A change draws a fresh
    /// offer epoch atomically with it, so quotes issued before a failure are
    /// refused with their refund instead of admitting a seat this MG may not
    /// serve. A failed write changes neither, and the next report retries.
    pub async fn set_seat_readiness(&self, report: ReadinessReport) -> anyhow::Result<()> {
        *self
            .seat_readiness
            .lock()
            .expect("readiness lock is never poisoned") = Some(report);
        // A failing check is something to tell the linked phone.
        self.guardian_link.changed.notify_one();
        let ready = report.ready();
        let update = SeatsConfigUpdate {
            ready_for_new_seats: Some(ready),
            ..SeatsConfigUpdate::default()
        };
        if !self.update_seats_config(update).await? {
            return Ok(());
        }
        if ready {
            tracing::info!(
                safe_to_share = true,
                "readiness checks passed; accepting new seats"
            );
        } else {
            tracing::warn!(
                safe_to_share = true,
                "readiness checks failed; not accepting new seats"
            );
        }
        Ok(())
    }

    /// Close the readiness verdict when the held feature policy requires an
    /// uptime history that the stored one does not pass: too short, or
    /// failing a minimum once judged on what it measured. The daemon calls it
    /// before it serves a seat RPC or publishes, so an MG that was ready
    /// under an earlier policy or release does not sell until its first
    /// readiness run says so. A history an earlier release kept has no
    /// measured age before that run, so an upgraded MG starts closed under a
    /// required history, unless `now` is still in the slot that release last
    /// recorded and the identity was old enough by then. Without one nothing
    /// changes.
    pub async fn hold_new_seats_for_uptime_history(&self, now: SystemTime) -> anyhow::Result<()> {
        let Some(policy) = self.feature_policy() else {
            return Ok(());
        };
        let min_history_days = policy.min_uptime_history_days();
        if min_history_days == 0 {
            return Ok(());
        }
        let slot = now
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_secs()
            / UPTIME_SLOT_SECS;
        let uptime = self.uptime().await?.filter(|uptime| {
            // Scores an earlier release kept are judged only within the slot
            // it last recorded: after that, the time the MG was stopped has
            // not been counted yet.
            !matches!(uptime.history, UptimeHistory::UpgradePending { .. }) || uptime.slot == slot
        });
        let gate = UptimeGate::new(uptime, min_history_days);
        if gate.outcome(policy.min_uptime_percent()) == ReadinessOutcome::Pass {
            return Ok(());
        }
        let update = SeatsConfigUpdate {
            ready_for_new_seats: Some(false),
            ..SeatsConfigUpdate::default()
        };
        if self.update_seats_config(update).await? {
            tracing::warn!(
                safe_to_share = true,
                "uptime history does not pass the required one; not accepting new seats"
            );
        }
        Ok(())
    }

    /// Record the current slot of uptime, up or not, under a required uptime
    /// history of `min_history_days`, and return the uptime history, `None`
    /// before the first up slot. Slots since the last record count as down;
    /// slots before the first up one do not count.
    pub async fn record_uptime_slot(
        &self,
        now: SystemTime,
        up: bool,
        min_history_days: u32,
    ) -> anyhow::Result<Option<Uptime>> {
        let slot = now
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_secs()
            / UPTIME_SLOT_SECS;
        Ok(self
            .db
            .record_uptime_slot(slot, up, min_history_days)
            .await?)
    }

    /// The uptime history, `None` before the first up slot.
    pub async fn uptime(&self) -> anyhow::Result<Option<Uptime>> {
        Ok(self.db.uptime().await?)
    }

    /// Account for this run's pressure reading, `None` when the counters
    /// could not be read, and return the pressure history after it.
    pub async fn record_host_pressure(
        &self,
        reading: Option<PressureSample>,
    ) -> anyhow::Result<Option<PressureState>> {
        Ok(self.db.record_host_pressure(reading).await?)
    }

    /// Account for a run that read its running seats' ordering latency at
    /// `at`, with the median of their interval means, `None` when no seat's
    /// interval said anything, and return the history after it.
    pub async fn record_ordering_latency(
        &self,
        at: SystemTime,
        median_secs: Option<f64>,
    ) -> anyhow::Result<OrderingLatencyState> {
        Ok(self.db.record_ordering_latency(at, median_secs).await?)
    }

    /// The durable verdict that gates admission.
    pub async fn ready_for_new_seats(&self) -> bool {
        self.db
            .offer_snapshot(self.config.first_port_base)
            .await
            .expect("offer snapshot")
            .ready_for_new_seats
    }

    /// The latest readiness report since this process started; the verdict
    /// that gates admission is the durable one.
    pub fn seat_readiness(&self) -> Option<ReadinessReport> {
        *self
            .seat_readiness
            .lock()
            .expect("readiness lock is never poisoned")
    }

    /// What the advertisement and `GetAvailability` say: whether a seat
    /// would be allocated right now. False with no free capacity, when the
    /// operator has configured no offer, and when the daemon's readiness
    /// checks have not passed. Payment-policy membership and
    /// retained wallet-client readiness are RPC concerns, not advertisement
    /// availability; `GetQuote` remains authoritative.
    /// No advertisement is produced while this is false; an earlier one ages
    /// out at its signed expiry.
    pub(crate) async fn availability_snapshot(&self) -> AvailabilitySnapshot {
        let snapshot = self
            .db
            .offer_snapshot(self.config.first_port_base)
            .await
            .expect("offer snapshot");
        let settings = snapshot.offer.settings;
        AvailabilitySnapshot {
            accepting_seats: snapshot.slots > 0
                && settings.price.is_some()
                && snapshot.ready_for_new_seats,
            limits: snapshot.limits,
            cpu_capacity: snapshot.cpu_capacity,
            available_seats: snapshot.slots,
            plans: settings.plans(),
        }
    }

    /// Make the single durable allocation decision for a preverified quote.
    pub async fn create_seat(
        &self,
        input: VerifiedCreateSeat,
        sign: impl FnOnce(&SeatId) -> anyhow::Result<SignedResponse<CreateSeatResponse>>,
        sign_refusal: impl FnOnce(
            RefusalReason,
            Option<&RefundTransaction>,
        ) -> anyhow::Result<SignedResponse<CreateSeatResponse>>,
    ) -> Result<SignedResponse<CreateSeatResponse>, CreateSeatError> {
        let seat_id = SeatId::from(input.quote_id);
        // Signing can fail and must do so before the durable acceptance. SQLite
        // then decides replay, epoch validity, capacity, allocation, payment
        // persistence, and last-slot epoch rotation under one writer boundary.
        let commitment = sign(&seat_id)?;
        let plan = input.quote_terms.request.plan;
        let federation_size = input.quote_terms.request.federation_size;
        let payment = input.payment.accepted_payment();
        let paid = payment.is_some();
        let result = self
            .db
            .admit_seat(
                NewSeat {
                    seat_id: seat_id.clone(),
                    fa_id: input.fa_id,
                    plan,
                    federation_size,
                    payment,
                    seat_grant: input.seat_grant.map(|grant| NewSeatGrant {
                        installation: grant.installation,
                        redemption: crate::facts::SeatGrantRedemption {
                            grant_nonce: grant.grant_nonce,
                            label: grant.label,
                        },
                    }),
                },
                input.quote_terms.offer_epoch,
                self.config.first_port_base,
            )
            .await?;

        let (durable, inserted) = match result {
            SeatAdmissionResult::OfferChanged => {
                let refund = input.payment.into_refund().map(|(_, refund)| refund);
                return Ok(sign_refusal(RefusalReason::OfferChanged, refund.as_ref())?);
            }
            SeatAdmissionResult::SeatGrantUnusable => {
                return Err(CreateSeatError::SeatGrantUnusable);
            }
            SeatAdmissionResult::Inserted(facts) => (
                SeatDurableState {
                    facts,
                    formed_invite: None,
                    decommissioned_at_ms: None,
                    transfer_phase: None,
                },
                true,
            ),
            SeatAdmissionResult::Existing(facts) => (
                SeatDurableState {
                    formed_invite: self.db.formed_federation_invite(&facts.seat_id).await?,
                    decommissioned_at_ms: self.db.decommissioned_at_ms(&facts.seat_id).await?,
                    transfer_phase: self.db.transfer_phase(&facts.seat_id).await?,
                    facts,
                },
                false,
            ),
        };

        let installed = if self.seat_by_id(&durable.facts.seat_id).is_some() {
            false
        } else {
            let keys = if inserted {
                // Fresh admission still publishes synchronously after commit.
                self.identity.derive_seat_keys(&durable.facts.seat_id)
            } else {
                crate::transfer_native::load_effective_keys(
                    &self.db,
                    &self.identity,
                    &durable.facts,
                )
                .await?
            };
            self.ensure_seat_runtime(durable, keys).1
        };
        if inserted || installed {
            // Hint, never await: an FA's CreateSeat must not wait on the
            // operator's relay, and neither must anything downstream of it.
            self.backup.mark();
        }
        if paid || !inserted {
            self.claims.mark();
        }
        Ok(commitment)
    }

    /// Publish one durable seat into the process registry. Fresh admission
    /// installs synchronously after commit; a durable replay can first hydrate
    /// lifecycle state to repair an older interrupted publication.
    fn ensure_seat_runtime(
        &self,
        durable: SeatDurableState,
        keys: crate::identity::SeatKeys,
    ) -> (Arc<Seat>, bool) {
        let SeatDurableState {
            facts,
            formed_invite,
            decommissioned_at_ms,
            transfer_phase,
        } = durable;
        if let Some(seat) = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .get(&facts.seat_id)
            .cloned()
        {
            return (seat, false);
        }

        let ports = SeatPorts::from_base(
            facts
                .seat_no
                .port_base(self.config.first_port_base)
                .expect("admitted seat_no has a port block"),
        );
        let mut seats = self
            .seats
            .write()
            .expect("seat registry lock is never poisoned");
        if let Some(seat) = seats.get(&facts.seat_id).cloned() {
            return (seat, false);
        }
        let seat = Seat::start(
            SeatDurableState {
                facts,
                formed_invite,
                decommissioned_at_ms,
                transfer_phase,
            },
            SeatRuntimeDependencies {
                db: self.db.clone(),
                process: self.config.process.clone(),
                policy: self.config.respawn,
                keys,
                own_mg_pubkey: attestation_pubkey(&self.identity),
                ports,
                fedimint_connectors: self.fedimint_connectors.clone(),
                backup: self.backup.clone(),
                completion_hooks: self.completion_hooks.wake_handle(),
                transfer_wake: self.transfers.wake_handle(),
                process_spawner: self.seat_spawner.subscribe(),
                fedimintd_features: self.fedimintd_features.subscribe(),
            },
        );
        seats.insert(seat.facts().seat_id.clone(), seat.clone());
        (seat, true)
    }

    /// Operator view of one seat, including terminal seats: durable facts
    /// plus the live report.
    pub async fn admin_seat_status(
        &self,
        seat_id: &SeatId,
    ) -> anyhow::Result<Option<(SeatSummary, SeatReport)>> {
        let Some(seat) = self.seat_by_id(seat_id) else {
            return Ok(None);
        };
        let report = seat.report().await.map_err(anyhow::Error::new)?;
        Ok(Some((self.seat_summary(&seat).await?, report)))
    }

    /// Operator listing of every durable seat.
    pub async fn seat_summaries(&self) -> anyhow::Result<Vec<SeatSummary>> {
        let seats: Vec<_> = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .values()
            .cloned()
            .collect();
        let mut summaries = Vec::with_capacity(seats.len());
        for seat in seats {
            summaries.push(self.seat_summary(&seat).await?);
        }
        summaries.sort_by_key(|summary| summary.created_at_ms);
        Ok(summaries)
    }

    async fn seat_summary(&self, seat: &Seat) -> anyhow::Result<SeatSummary> {
        let claim = match self.db.payment(&seat.facts().seat_id).await? {
            None => PaymentClaimStatus::NotPaid,
            Some(payment) => match (payment.outcome, payment.outcome_at_ms) {
                (Some(ClaimOutcome::Success), Some(at_ms)) => PaymentClaimStatus::Success { at_ms },
                (Some(ClaimOutcome::AlreadySpent), Some(at_ms)) => {
                    PaymentClaimStatus::AlreadySpent { at_ms }
                }
                _ => PaymentClaimStatus::Pending,
            },
        };
        let backup = self
            .db
            .backup_publication(&seat.facts().seat_id, self.backup.format_version())
            .await?
            .map(|record| crate::seat::SeatBackupStatus {
                published_at_ms: record.published_at_ms,
                archive_confirmed: record.archive_digest.is_some(),
            });
        let completion_callback = self
            .db
            .completion_callback_status(&seat.facts().seat_id)
            .await?
            .unwrap_or(crate::facts::CompletionCallbackStatus::NotConfigured);
        Ok(seat.summary(claim, completion_callback, backup))
    }

    /// The backup worker's last completed reconciliation pass, for the
    /// operator's health view. `None` before the first scan finishes (or with
    /// no relay configured); a stale timestamp means the worker is wedged.
    pub fn backup_scan(&self) -> Option<crate::backup_worker::BackupScanOutcome> {
        self.backup.last_scan()
    }

    /// Operator decommission (`Seat::decommission`): frees the live
    /// capacity slot while the historical port block remains allocated
    /// forever.
    pub async fn decommission_seat(&self, seat_id: &SeatId) -> anyhow::Result<bool> {
        let seat = self
            .seat_by_id(seat_id)
            .ok_or_else(|| anyhow!("unknown seat"))?;
        self.decommission(&seat).await
    }

    /// Decommission a seat the caller already resolved and authorized.
    ///
    /// The FA-facing release verb needs the same effect as the operator verb
    /// above but must reach it through `authorize`, so seat selection stays
    /// owner-bound (`CLAIM-manifold-guardian-selects-only-owned-seat-authority`).
    pub(crate) async fn decommission(&self, seat: &Seat) -> anyhow::Result<bool> {
        let decommissioned = seat.decommission().await?;
        if decommissioned {
            // Hint a republish so the document carries the tombstone promptly:
            // a restore that read the previous version would bring this
            // guardian back into a federation the operator deliberately left.
            // Nothing waits on it — the decommission is already durable
            // locally, and an unreachable relay must not delay an operator
            // retiring a seat.
            self.backup.mark();
            self.advertisement_changed.notify_one();
        }
        Ok(decommissioned)
    }

    /// Operator listing of payment federations with wallet health and
    /// drain state: every accepted member of the common set plus wallet-only
    /// leftovers of removed members. Wallet query failures remain explicit and
    /// prevent a drained conclusion without failing the whole listing.
    pub async fn payment_federation_statuses(&self) -> Vec<PaymentFederationStatus> {
        let accepted = self.operator_settings().await.payment_federations;
        let mut listed: Vec<FederationId> = accepted.clone();
        for retained in self.wallet.retained_federation_ids().await {
            if !listed.contains(&retained) {
                listed.push(retained);
            }
        }
        let mut statuses = Vec::new();
        for federation_id in listed {
            let receivable = self.wallet.receivable(&federation_id).await;
            let wallet = self.payouts.payment_drain_status(&federation_id).await;
            statuses.push(PaymentFederationStatus {
                accepted: accepted.contains(&federation_id),
                federation_id,
                receivable,
                wallet,
            });
        }
        statuses
    }

    pub async fn payout_destination(&self) -> anyhow::Result<Option<String>> {
        Ok(self.db.payout_destination().await?)
    }

    pub async fn set_payout_destination(&self, destination: Option<&str>) -> anyhow::Result<()> {
        if let Some(destination) = destination {
            anyhow::ensure!(
                !destination.trim().is_empty(),
                "payout destination is empty"
            );
            anyhow::ensure!(destination.len() <= 1024, "payout destination is too long");
        }
        self.db.set_payout_destination(destination).await?;
        Ok(())
    }

    /// What payers have remitted into this seat's guardian-fee account, and
    /// what is withdrawable now.
    pub async fn guardian_fee_status(
        &self,
        seat_id: &SeatId,
    ) -> anyhow::Result<FederationFeeStatus> {
        let invite_code = self.seat_federation(seat_id).await?;
        self.guardian_fee_vault()?
            .status(&invite_code, seat_id, &self.guardian_fee_key(seat_id))
            .await
    }

    /// The account payers must remit this seat's share to. This is the value
    /// that belongs in the federation's guardian-fee metadata.
    ///
    /// Answerable for a seat that has no federation yet — deliberately, since
    /// the account has to be known before the ceremony that would carry it
    /// ([SPEC-guardian-fee-policy](../../specs/SPEC-guardian-fee-policy.md)).
    pub fn guardian_fee_account(&self, seat_id: &SeatId) -> anyhow::Result<String> {
        let account = self.guardian_fee_key(seat_id).account();
        Ok(serde_json::to_string(&account)?)
    }

    /// The account id this seat's recipient entry must carry.
    pub(crate) fn guardian_fee_account_id(&self, seat_id: &SeatId) -> AccountId {
        self.guardian_fee_key(seat_id).account().id()
    }

    /// The full account descriptor this seat requires in fee metadata.
    pub(crate) fn guardian_fee_account_descriptor(
        &self,
        seat_id: &SeatId,
    ) -> stability_pool_client::common::Account {
        self.guardian_fee_key(seat_id).account()
    }

    /// The wallet's fee vault, or the one error every fee verb gives when
    /// this install has no wallet that can reach a guarded federation.
    fn guardian_fee_vault(&self) -> anyhow::Result<&dyn GuardianFeeVault> {
        self.wallet
            .guardian_fees()
            .ok_or_else(|| anyhow!("guardian-fee collection is unavailable"))
    }

    /// This seat's remittance account key, derived from the mnemonic and the
    /// seat id alone.
    fn guardian_fee_key(&self, seat_id: &SeatId) -> GuardianFeeAccountKey {
        self.identity.derive_guardian_fee_account_key(seat_id)
    }

    /// Recent remittances into this seat's guardian-fee account, newest
    /// first, with each payer's sealed breakdown opened.
    pub async fn guardian_fee_remittances(
        &self,
        seat_id: &SeatId,
        limit: u64,
    ) -> anyhow::Result<Vec<Remittance>> {
        let invite_code = self.seat_federation(seat_id).await?;
        self.guardian_fee_vault()?
            .remittances(
                &invite_code,
                seat_id,
                &self.guardian_fee_key(seat_id),
                limit,
            )
            .await
    }

    /// Everything payers have ever remitted into this seat's guardian-fee
    /// account, whether it is still in the pool or has long since been swept
    /// out.
    ///
    /// The lifetime figure a dashboard needs, read as its own scalar so no
    /// consumer is tempted to total the windowed list from
    /// [`Self::guardian_fee_remittances`].
    pub async fn guardian_fee_total_remitted(
        &self,
        seat_id: &SeatId,
    ) -> anyhow::Result<fedimint_core::Amount> {
        let invite_code = self.seat_federation(seat_id).await?;
        self.guardian_fee_vault()?
            .total_remitted(&invite_code, seat_id, &self.guardian_fee_key(seat_id))
            .await
    }

    /// Read-only destruction-safety projection for one seat's collected-fee wallet.
    pub async fn guardian_fee_drain_status(
        &self,
        seat_id: &SeatId,
    ) -> anyhow::Result<WalletDrainStatusWire> {
        let invite_code = fedi_decentralized_service_manifold_guardian::InviteCode(
            self.seat_federation(seat_id).await?.to_string(),
        );
        self.payouts
            .guardian_drain_status(&invite_code, seat_id)
            .await
    }

    /// Move everything remitted so far out of the pool. Locked deposits leave
    /// only at the next cycle turnover, so the result distinguishes what was
    /// claimed from what a later collection will pick up.
    pub async fn guardian_fee_collect(&self, seat_id: &SeatId) -> anyhow::Result<Collected> {
        let invite_code = self.seat_federation(seat_id).await?;
        self.guardian_fee_vault()?
            .collect(&invite_code, seat_id, &self.guardian_fee_key(seat_id))
            .await
    }

    /// What this seat's federation metadata currently says about guardian
    /// fees, and whether this MG is still a named recipient.
    pub async fn guardian_fee_policy(&self, seat_id: &SeatId) -> anyhow::Result<FeePolicy> {
        self.guardian_fee_meta(seat_id).await?.policy
    }

    /// The federation's name beside its guardian-fee policy, from one read of
    /// its metadata. The read itself failing is the outer error; a policy
    /// that does not parse leaves the name readable.
    pub async fn guardian_fee_meta(&self, seat_id: &SeatId) -> anyhow::Result<GuardianFeeMeta> {
        let seat = self
            .seat_by_id(seat_id)
            .ok_or_else(|| anyhow!("unknown seat"))?;
        seat.guardian_fee_meta(
            self.guardian_fee_account_id(seat_id),
            self.config.guardian_verification_fee_account.clone(),
        )
        .await
        .map_err(anyhow::Error::new)
    }

    /// Collected ecash sitting in the guardian-fee client, not yet swept.
    pub async fn guardian_fee_ecash_balance(
        &self,
        seat_id: &SeatId,
    ) -> anyhow::Result<fedimint_core::Amount> {
        let invite_code = self.seat_federation(seat_id).await?;
        self.guardian_fee_vault()?
            .ecash_balance(&invite_code, seat_id, &self.guardian_fee_key(seat_id))
            .await
    }

    /// The federation a seat guards, as a client invite code.
    ///
    /// Collection is an ordinary client operation
    /// ([REQ-guardian-fee-remittance](../../../../specs/REQ-guardian-fee-remittance.md)),
    /// so this is the only thing guardian-fee work takes from the seat: the
    /// same public invite code any member of the federation holds.
    async fn seat_federation(
        &self,
        seat_id: &SeatId,
    ) -> anyhow::Result<fedimint_core::invite_code::InviteCode> {
        let seat = self
            .seat_by_id(seat_id)
            .ok_or_else(|| anyhow!("unknown seat"))?;
        let report = seat.report().await.map_err(anyhow::Error::new)?;
        let SeatReport::Active {
            phase: crate::seat::SeatPhase::Running { invite_code },
            ..
        } = report
        else {
            anyhow::bail!("seat has no federation yet: guardian fees start after DKG completes");
        };
        invite_code
            .0
            .parse()
            .map_err(|err| anyhow!("seat reported an unparsable invite code: {err}"))
    }

    fn seat_by_id(&self, seat_id: &SeatId) -> Option<Arc<Seat>> {
        self.seats
            .read()
            .expect("seat registry lock is never poisoned")
            .get(seat_id)
            .cloned()
    }

    /// The only crate-visible seat-selection path: resolve the verified
    /// request's typed seat id and check the request's signer owns that
    /// seat's immutable durable row. Missing seats and wrong owners are
    /// intentionally indistinguishable, and both exit before any other
    /// seat state (lifecycle, policy, unsupported-verb) is consulted.
    /// `seat_by_id` stays module-private, so FA-facing code cannot select
    /// a seat except through this comparison.
    pub(crate) fn authorize<T: SeatScopedFaRequest>(
        &self,
        request: &VerifiedFaRequest<T>,
    ) -> Result<Arc<Seat>, SeatVerbError> {
        let seat = self
            .seat_by_id(request.seat_id())
            .ok_or(SeatVerbError::UnknownSeat)?;
        if seat.facts().fa_id != *request.signer() {
            return Err(SeatVerbError::UnknownSeat);
        }
        Ok(seat)
    }
}

/// The public key this install signs peer attestations with — the same
/// service Nostr identity [`crate::service`] signs `GetPeerAttestation`
/// responses under. A seat-binding directory this fleet's guardians vote for
/// must bind each of their seats to exactly this key.
/// `seat`'s loopback metrics port while its child is running.
async fn running_metrics_port(seat: &Seat) -> Option<u16> {
    let report = seat.report().await.ok()?;
    matches!(
        report,
        SeatReport::Active {
            phase: crate::seat::SeatPhase::Running { .. },
            ..
        }
    )
    .then(|| seat.metrics_port())
}

fn attestation_pubkey(identity: &RootMnemonic) -> Pubkey {
    Pubkey(
        identity
            .derive_service_nostr_keys()
            .public_key()
            .to_string(),
    )
}

#[cfg(test)]
#[path = "../tests/fleet.rs"]
mod tests;
