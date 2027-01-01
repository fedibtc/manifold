//! One guardian seat's runtime: a cheap command-and-snapshot handle and
//! the single task that owns its lifecycle (the durable vocabulary it acts
//! on lives in [`crate::facts`]).
//!
//! `SeatLoop` carries everything one active seat's verbs need — the durable
//! store, process configuration, derived keys, child process, and mutable state
//! — so a verb never reaches back into the fleet. It executes lifecycle
//! commands and periodic health checks one at a time, which makes partial
//! lifecycle observations and interleaved child mutations structurally
//! impossible. `Seat` sends commands and reads the shared watch value. A
//! decommissioned seat has no loop.
//!
//! Setup progress comes from the driven-DKG event stream, while accepted
//! ceremony inputs are durable for child/daemon restart. MG never probes a
//! setup network API. Once configured, only the periodic watchdog uses [`FedimintApi::probe`]; requests read its published health.
//! The immutable formed row and final data directory make missing guardian
//! data detectable after every crash window.

mod active_wallets;
mod import;
mod social_recovery;
mod transfer;
mod transfer_binding;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use fedi_decentralized_domain::{
    FederationSeat, FederationSeats, MG_SEAT_BINDINGS_META_FIELD_KEY, MgPeerAttestationStatement,
    MgSeatBindings, PeerId, Pubkey, SeatEndpointProof, VerifiedSeatBinding, federation_seats,
    has_byo_guardians, parse_protocol_peer_id, protocol_peer_id,
};
use fedi_decentralized_service_manifold_guardian::{
    FEDERATION_METADATA_OBJECT_MAX_BYTES, FEDI_MIN_FEE_META_FIELD_KEY, FaId, FederationName,
    FediMinFee, FedimintStats, FormationSeatBinding, GuardianCode, GuardianTelemetrySeatState,
    InviteCode, MetaConsensusBase, MetaFieldKey, MetaFieldValue, Plan, SeatHealth, SeatId,
    ServiceStatus,
};
use fedi_social_server::common::common::{RecoveryId, VerificationDocument};
use fedimint_core::base32::{self, FEDIMINT_PREFIX};
use fedimint_core::config::ClientConfig;
use fedimint_core::core::{ModuleInstanceId, ModuleKind};
use fedimint_core::invite_code::InviteCode as FedimintInviteCode;
use fedimint_core::setup_code::{PeerEndpoints, PeerSetupCode};
use fedimint_core::util::SafeUrl;
use fedimint_meta_common::{DEFAULT_META_KEY, MetaValue};
use fedimint_server::config::driven::{
    ChildState, DrivenDkgClient, DrivenDkgEvent, DrivenFeatures, RunDkgParams,
};
use mg_meta_fields::{MetaFieldError, validate_meta_field};
use stability_pool_client::common::Account;
use tokio::sync::{mpsc, oneshot, watch};

use crate::backup_worker::BackupWorker;
use crate::db::Db;
use crate::facts::{CompletionCallbackStatus, DkgCodeSet, SeatFacts, SeatPorts};
use crate::fedimint_api::{FedimintApi, FedimintApiError};
use crate::fedimint_stats::{GuardianReadings, fedimint_stats};
use crate::fedimintd_features::Features;
use crate::guardian_fee::{AccountId, GuardianFeeMeta};
use crate::identity::SeatKeys;
use crate::push_callback::{CompletionHookWake, ValidatedDkgCompletionCallback};
use crate::seat_process::{
    DKG_START_TIMEOUT, ObservedSeatExit, RespawnPolicy, SeatProcess, SeatProcessConfig,
    SeatProcessError, SeatProcessSpawner, effective_iroh_api_key, effective_iroh_p2p_key,
    seat_data_dir,
};
use crate::transfer_state::{TransferPhase, TransferStatus};

/// Content digest of one candidate whole-object metadata target.
///
/// Deliberately not a [`MetaConsensusBase`]: a candidate submission has no
/// consensus revision until adopted, so its admission identity is content
/// alone — exact replay under the same base must keep matching.
type MetaTargetDigest = [u8; 32];

#[derive(Debug, thiserror::Error)]
pub enum SeatVerbError {
    /// Unknown seat id — or a known one queried by the wrong FA:
    /// seat ids are unguessable, so refusing to distinguish the two
    /// keeps them recipient-binding without an information oracle.
    #[error("unknown seat")]
    UnknownSeat,
    /// The seat's fedimintd is not serving; retryable.
    #[error("seat unavailable")]
    SeatUnavailable,
    /// A transfer source's guardian has not yet stopped at a session
    /// boundary; retryable.
    #[error("guardian stops after its current session")]
    AwaitingSessionEnd,
    /// A transfer source's guardian has stopped, but the relays do not yet
    /// confirm a backup recording that; retryable.
    #[error("guardian transfer awaits its backup")]
    AwaitingBackup,
    /// Formation and cancellation are unavailable after the seat is formed.
    #[error("the seat's federation is running")]
    FederationIsRunning,
    #[error("wrong state: {status:?}")]
    WrongState { status: ServiceStatus },
    #[error("invalid DKG input: {0}")]
    InvalidDkgInput(String),
    /// `SetMetaField` named a key with no compiled validator.
    #[error("meta key refused")]
    MetaKeyRefused,
    /// `SetMetaField` carried a value its key's validator rejected.
    #[error("meta value invalid")]
    MetaValueInvalid,
    /// A metadata mutation was based on an older consensus metadata object.
    #[error("meta consensus changed")]
    MetaConsensusChanged,
    /// The formation directory is already consensus and cannot be replaced.
    #[error("formation metadata already published")]
    FormationMetaAlreadyPublished,
    /// A metadata mutation named an exact base this process already admitted
    /// for a *different* whole-object target. Unlike a stale base, rereading
    /// cannot clear it: the base stays pinned to its first admitted target
    /// until consensus moves or this process restarts. Exact replay of the
    /// admitted target remains permitted.
    #[error("meta target conflict")]
    MetaTargetConflict,
    #[error("seat transfer grant does not match this seat")]
    TransferGrantMismatch,
    /// The setup-payment policy does not let this MG start a new guardian
    /// transfer, and the seat stores none to continue.
    #[error("guardian transfer is not enabled")]
    TransferDisabled,
    /// The destination failed independent PeerBadge admission.
    #[error("replacement guardian is not verified")]
    ReplacementGuardianUnverified,
    #[error(transparent)]
    Internal(anyhow::Error),
}

impl SeatVerbError {
    fn internal(err: impl Into<anyhow::Error>) -> Self {
        SeatVerbError::Internal(err.into())
    }

    /// Maps a fedimintd client failure for verbs that need the child serving.
    fn child_needed(err: FedimintApiError) -> Self {
        match err {
            FedimintApiError::Unreachable(_) => SeatVerbError::SeatUnavailable,
            other => SeatVerbError::internal(other),
        }
    }
}

fn seat_verb_error_kind(error: &SeatVerbError) -> &'static str {
    match error {
        SeatVerbError::UnknownSeat => "unknown_seat",
        SeatVerbError::SeatUnavailable => "seat_unavailable",
        SeatVerbError::AwaitingSessionEnd => "awaiting_session_end",
        SeatVerbError::AwaitingBackup => "awaiting_backup",
        SeatVerbError::FederationIsRunning => "federation_is_running",
        SeatVerbError::WrongState { .. } => "wrong_state",
        SeatVerbError::InvalidDkgInput(_) => "invalid_dkg_input",
        SeatVerbError::MetaKeyRefused => "meta_key_refused",
        SeatVerbError::MetaValueInvalid => "meta_value_invalid",
        SeatVerbError::MetaConsensusChanged => "meta_consensus_changed",
        SeatVerbError::FormationMetaAlreadyPublished => "formation_meta_already_published",
        SeatVerbError::MetaTargetConflict => "meta_target_conflict",
        SeatVerbError::TransferGrantMismatch => "transfer_grant_mismatch",
        SeatVerbError::TransferDisabled => "transfer_disabled",
        SeatVerbError::ReplacementGuardianUnverified => "replacement_guardian_unverified",
        SeatVerbError::Internal(_) => "internal",
    }
}

const HEALTHY_WATCHDOG_INTERVAL: Duration = Duration::from_secs(60);
const WATCHDOG_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Operator-facing durable facts of one seat (admin `seats list`).
#[derive(Clone, Debug)]
pub struct SeatSummary {
    pub seat_id: SeatId,
    pub fa_id: FaId,
    pub plan: Plan,
    pub created_at_ms: i64,
    /// Claim state for the accepted payment, including terminal rejection.
    pub payment_claim: PaymentClaimStatus,
    /// Operator-decommissioned (terminal).
    pub decommissioned: bool,
    /// Sanitized callback delivery state; never includes bearer material.
    pub completion_callback: CompletionCallbackStatus,
    /// Last relay-confirmed publication of this seat's recovery document.
    /// `None` on an install with a relay configured means the relay holds
    /// nothing current for this seat — the absence an operator needs to see,
    /// not infer.
    pub backup: Option<SeatBackupStatus>,
    /// The SeatGrant the seat was redeemed from, for a seat the operator
    /// gave away rather than sold.
    pub seat_grant: Option<crate::facts::SeatGrantRedemption>,
}

/// What the semi-trusted relay demonstrably serves for one seat
/// (`seat_backup_publications`): the worker records a publication only after
/// reading the event back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeatBackupStatus {
    pub published_at_ms: i64,
    /// The published document names a guardian archive whose events are
    /// confirmed on the relay: a formed seat showing `false` here is backed
    /// up in name only.
    pub archive_confirmed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaymentClaimStatus {
    NotPaid,
    Pending,
    Success { at_ms: i64 },
    AlreadySpent { at_ms: i64 },
}

/// What a seat knows about itself when asked for status. `GetStatus`'s
/// wire shape is projected from this at the RPC boundary. Health exists only
/// for a created seat — before creation no child exists to be healthy
/// — so the shape carries it only there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SeatReport {
    /// Operator-decommissioned (terminal).
    Decommissioned { at_ms: i64 },
    /// Live seat: the derived ceremony phase plus the child's health.
    Active {
        phase: SeatPhase,
        health: SeatHealth,
    },
}

impl SeatReport {
    /// The lifecycle state the telemetry seat listing states for this seat.
    /// Projected from the report, so telemetry and `GetStatus` cannot
    /// disagree about a seat.
    #[must_use]
    pub fn telemetry_state(self) -> GuardianTelemetrySeatState {
        match self {
            Self::Decommissioned { .. } => GuardianTelemetrySeatState::Decommissioned,
            Self::Active { phase, .. } => match phase {
                SeatPhase::Created | SeatPhase::DkgInProgress => {
                    GuardianTelemetrySeatState::Forming
                }
                SeatPhase::Transfer {
                    status: TransferStatus::AwaitingTransfer,
                } => GuardianTelemetrySeatState::TransferringIn,
                SeatPhase::Transfer {
                    status: TransferStatus::Transferred,
                } => GuardianTelemetrySeatState::Transferred,
                SeatPhase::Transfer {
                    status: TransferStatus::Removed,
                } => GuardianTelemetrySeatState::Removed,
                SeatPhase::DataLoss { invite_code } => {
                    GuardianTelemetrySeatState::DataLoss { invite_code }
                }
                SeatPhase::Running { invite_code } => {
                    GuardianTelemetrySeatState::Running { invite_code }
                }
            },
        }
    }
}

/// A created seat's ceremony phase derived from runtime and durable evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SeatPhase {
    /// Durable transfer work or retirement, preceding formed/directory status.
    Transfer { status: TransferStatus },
    /// fedimintd holds no local params yet.
    Created,
    /// DKG was started and fedimintd is inside its API gap.
    DkgInProgress,
    /// A formed record exists but the final data directory is absent.
    DataLoss { invite_code: InviteCode },
    /// Consensus is serving.
    Running { invite_code: InviteCode },
}

/// One registry entry. `Arc` clones are cheap handles; an active seat loop
/// owns lifecycle publication and process state. Once a command enters its
/// queue, dropping the caller cannot cancel the operation.
pub(crate) struct Seat {
    facts: Arc<SeatFacts>,
    #[allow(dead_code)] // exposed to process-probing tests
    ports: SeatPorts,
    commands: mpsc::Sender<SeatCommand>,
    data_dir: PathBuf,
    state: watch::Sender<SeatRuntimeFacts>,
}

/// The sole publisher of an active seat's lifecycle and owner of its
/// child process.
struct SeatLoop {
    facts: Arc<SeatFacts>,
    db: Db,
    process: SeatProcessConfig,
    data_dir: PathBuf,
    policy: RespawnPolicy,
    keys: SeatKeys,
    /// The public key this install signs peer attestations with. The
    /// seat-binding validator requires the directory's entry for this
    /// guardian's own seat to carry exactly this key.
    own_mg_pubkey: Pubkey,
    ports: SeatPorts,
    fedimint_api: FedimintApi,
    wallet_samples: Arc<active_wallets::DailyWalletSamples>,
    state: watch::Sender<SeatRuntimeFacts>,
    /// Where this seat's recovery-document publication is hinted. The loop
    /// marks; nothing here ever waits on, or reads back from, a relay.
    backup: Arc<BackupWorker>,
    /// The one whole-object target admitted for the live consensus
    /// occurrence. The guarded verbs consult it only with the freshly read
    /// current base, and a superseded occurrence can never become current
    /// again (bases are bound to the module's monotone revision), so a pin
    /// for any other base is unreachable by construction and is simply
    /// replaced on the next admission — no history, cap, or eviction policy.
    /// A restart clears the pin together with every delayed handler it
    /// fences.
    meta_admission: Option<(MetaConsensusBase, MetaTargetDigest)>,
    completion_hooks: CompletionHookWake,
    transfer_wake: crate::transfer_worker::TransferWake,
    /// How children start; `None` while the fleet switches its seat
    /// runtime ([`crate::fleet::Fleet::switch_seat_runtime`]).
    process_spawner: watch::Receiver<Option<SeatProcessSpawner>>,
    /// A child is due once the switch ends.
    awaiting_spawner: bool,
    child: ProcessSlot,
    child_started: Option<tokio::time::Instant>,
    respawn_at: Option<tokio::time::Instant>,
    watchdog_at: Option<tokio::time::Instant>,
    /// First failed watchdog probe of the current child since it last
    /// answered.
    unresponsive_since: Option<tokio::time::Instant>,
    backoff: Duration,
    /// The switches the child should run with. After the fleet's watch is
    /// gone it keeps the last set.
    fedimintd_features: watch::Receiver<Features>,
}

enum ProcessSlot {
    Empty,
    Parked {
        child: SeatProcess,
        client: DrivenDkgClient<tokio::net::UnixStream>,
    },
    DkgAcknowledged {
        child: SeatProcess,
        client: DrivenDkgClient<tokio::net::UnixStream>,
    },
    Configured {
        child: SeatProcess,
        control: ConfiguredControl,
    },
    /// A consuming stop failed, so exit was not proved and replacement is
    /// permanently refused for this daemon lifetime.
    ExitUnproven,
}

/// The driven control channel of a configured child.
enum ConfiguredControl {
    /// Lifecycle events until consensus starts.
    Setup(DrivenDkgClient<tokio::net::UnixStream>),
    /// Runtime switches once consensus runs ([`crate::fedimintd_features`]).
    Running(DrivenFeatures<tokio::net::UnixStream>),
}

#[derive(Clone, Copy)]
enum ProcessSlotPhase {
    Empty,
    Parked,
    DkgAcknowledged,
    Configured,
    ExitUnproven,
}

enum ProcessObservation {
    Driven(Option<anyhow::Result<DrivenDkgEvent>>),
    Exited(Result<ObservedSeatExit, SeatProcessError>),
}

impl ProcessSlot {
    fn phase(&self) -> ProcessSlotPhase {
        match self {
            Self::Empty => ProcessSlotPhase::Empty,
            Self::Parked { .. } => ProcessSlotPhase::Parked,
            Self::DkgAcknowledged { .. } => ProcessSlotPhase::DkgAcknowledged,
            Self::Configured { .. } => ProcessSlotPhase::Configured,
            Self::ExitUnproven => ProcessSlotPhase::ExitUnproven,
        }
    }

    async fn observe(&mut self) -> ProcessObservation {
        match self {
            Self::Parked { child, client, .. } | Self::DkgAcknowledged { child, client, .. } => {
                tokio::select! {
                    biased;
                    event = client.next_event() => ProcessObservation::Driven(event),
                    exit = child.wait() => ProcessObservation::Exited(exit),
                }
            }
            Self::Configured {
                child,
                control: ConfiguredControl::Setup(client),
            } => tokio::select! {
                biased;
                event = client.next_event() => ProcessObservation::Driven(event),
                exit = child.wait() => ProcessObservation::Exited(exit),
            },
            Self::Configured {
                child,
                control: ConfiguredControl::Running(_),
            } => ProcessObservation::Exited(child.wait().await),
            Self::Empty | Self::ExitUnproven => unreachable!("live child guard"),
        }
    }

    fn client(&self) -> Option<&DrivenDkgClient<tokio::net::UnixStream>> {
        match self {
            Self::Parked { client, .. } | Self::DkgAcknowledged { client, .. } => Some(client),
            Self::Configured {
                control: ConfiguredControl::Setup(client),
                ..
            } => Some(client),
            Self::Configured { .. } | Self::Empty | Self::ExitUnproven => None,
        }
    }

    fn client_mut(&mut self) -> Option<&mut DrivenDkgClient<tokio::net::UnixStream>> {
        match self {
            Self::Parked { client, .. } | Self::DkgAcknowledged { client, .. } => Some(client),
            Self::Configured {
                control: ConfiguredControl::Setup(client),
                ..
            } => Some(client),
            Self::Configured { .. } | Self::Empty | Self::ExitUnproven => None,
        }
    }

    fn is_live(&self) -> bool {
        matches!(
            self,
            Self::Parked { .. } | Self::DkgAcknowledged { .. } | Self::Configured { .. }
        )
    }
}

/// Durable inputs reconstructed before starting one seat runtime.
pub(crate) struct SeatDurableState {
    /// Immutable seat facts.
    pub(crate) facts: SeatFacts,
    /// The immutable formed federation, which permanently closes restart.
    pub(crate) formed_invite: Option<InviteCode>,
    /// Terminal decommission timestamp.
    pub(crate) decommissioned_at_ms: Option<i64>,
    /// Transfer fence loaded before any possible child spawn.
    pub(crate) transfer_phase: Option<TransferPhase>,
}

/// Runtime capabilities and process configuration owned by one seat.
pub(crate) struct SeatRuntimeDependencies {
    /// Fleet database handle.
    pub(crate) db: Db,
    /// Supervised child-process configuration.
    pub(crate) process: SeatProcessConfig,
    /// Child restart policy.
    pub(crate) policy: RespawnPolicy,
    /// Root-derived per-seat authorities.
    pub(crate) keys: SeatKeys,
    /// This MG's public service identity.
    pub(crate) own_mg_pubkey: Pubkey,
    /// Non-reused child port allocation.
    pub(crate) ports: SeatPorts,
    /// Native Fedimint connector registry shared by all local guardian APIs.
    pub(crate) fedimint_connectors: fedimint_connectors::ConnectorRegistry,
    /// Durable encrypted-backup publisher.
    pub(crate) backup: Arc<BackupWorker>,
    /// Fleet-wide durable completion-hook reconciler.
    pub(crate) completion_hooks: CompletionHookWake,
    pub(crate) transfer_wake: crate::transfer_worker::TransferWake,
    /// How children start; `None` while the fleet switches its seat runtime.
    pub(crate) process_spawner: watch::Receiver<Option<SeatProcessSpawner>>,
    /// The runtime switches the child should run with
    /// ([`crate::fedimintd_features`]).
    pub(crate) fedimintd_features: watch::Receiver<Features>,
}

#[derive(Clone)]
struct SeatRuntimeFacts {
    formed_invite: Option<InviteCode>,
    process_slot: ProcessSlotPhase,
    decommissioned_at_ms: Option<i64>,
    /// Transfer provenance or terminal fence, independent of formed state.
    transfer_phase: Option<TransferPhase>,
    health: SeatHealth,
}

enum SeatCommand {
    ReplaceSeatBinding {
        expected_base: MetaConsensusBase,
        binding: FormationSeatBinding,
        reply: oneshot::Sender<Result<(), SeatVerbError>>,
    },
    Import(import::ImportCommand),
    TransferOut {
        grant: fedi_decentralized_service_manifold_guardian::SignedRequest<
            fedi_decentralized_service_manifold_guardian::SeatTransferGrant,
        >,
        service_key: secp256k1::Keypair,
        reply: oneshot::Sender<Result<crate::transfer_native::TransferMaterial, SeatVerbError>>,
    },
    RemoveTransferred {
        reply: oneshot::Sender<Result<bool, SeatVerbError>>,
    },
    #[cfg(test)]
    WatchdogTick {
        reply: oneshot::Sender<()>,
    },
    DkgCode {
        federation_name: Option<FederationName>,
        reply: oneshot::Sender<Result<GuardianCode, SeatVerbError>>,
    },
    StartDkg {
        codes: Vec<GuardianCode>,
        completion_callback: Option<ValidatedDkgCompletionCallback>,
        reply: oneshot::Sender<Result<(), SeatVerbError>>,
    },
    RestartDkg {
        codes: Vec<GuardianCode>,
        reply: oneshot::Sender<Result<ServiceStatus, SeatVerbError>>,
    },
    InviteCode {
        reply: oneshot::Sender<Result<InviteCode, SeatVerbError>>,
    },
    FederationBinding {
        reply: oneshot::Sender<Result<SeatFederationBinding, SeatVerbError>>,
    },
    SignEndpointProof {
        statement: MgPeerAttestationStatement,
        reply: oneshot::Sender<Result<SeatEndpointProof, SeatVerbError>>,
    },
    ProposeFormationMeta {
        expected_base: MetaConsensusBase,
        seat_bindings: Vec<FormationSeatBinding>,
        fa_fee_account: Account,
        send_ppm: u64,
        fee_requirements: crate::guardian_fee::FeeRequirements,
        guardian_verification_fee_account: Account,
        reply: oneshot::Sender<Result<(), SeatVerbError>>,
    },
    SubmitMetaField {
        expected_base: MetaConsensusBase,
        key: MetaFieldKey,
        value: MetaFieldValue,
        min_fedi_fee_ppm: Option<u64>,
        fee_requirements: crate::guardian_fee::FeeRequirements,
        reply: oneshot::Sender<Result<(), SeatVerbError>>,
    },
    RegisterGateway {
        gateway_api: SafeUrl,
        reply: oneshot::Sender<Result<bool, SeatVerbError>>,
    },
    FedimintStats {
        reply: oneshot::Sender<Result<FedimintStats, SeatVerbError>>,
    },
    SocialRecoveryDocument {
        id: RecoveryId,
        reply: oneshot::Sender<Result<Option<VerificationDocument>, SeatVerbError>>,
    },
    ApproveSocialRecovery {
        id: RecoveryId,
        reply: oneshot::Sender<Result<(), SeatVerbError>>,
    },
    GuardianFeeMeta {
        our_account_id: AccountId,
        guardian_verification_fee_account: Option<Account>,
        reply: oneshot::Sender<Result<GuardianFeeMeta, SeatVerbError>>,
    },
    Decommission {
        reply: oneshot::Sender<anyhow::Result<bool>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    /// Stop the child for a seat runtime switch; it starts again once the
    /// fleet publishes the new spawner.
    StopForSwitch {
        reply: oneshot::Sender<Result<(), SwitchRefused>>,
    },
}

/// Why a seat cannot stop for a seat runtime switch now.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SwitchRefused {
    /// Its distributed key generation runs; stopping would fail it.
    #[error("the seat's DKG is running")]
    Dkg,
    /// The seat waits for a transferred guardian, whose child the transfer
    /// worker starts.
    #[error("a guardian transfer is in progress")]
    Transfer,
    #[error("the child could not be stopped: {0:#}")]
    Stop(anyhow::Error),
    /// The seat's loop ended, or did not answer in time.
    #[error("the seat did not answer")]
    Unanswered,
}

impl SwitchRefused {
    /// A fixed name of the reason, safe to share.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Dkg => "dkg",
            Self::Transfer => "transfer",
            Self::Stop(_) => "stop_failed",
            Self::Unanswered => "unanswered",
        }
    }
}

/// What one running seat can prove about the federation it is a guardian of.
///
/// Both halves come from the seat's own live `fedimintd`: `federation` is
/// derived from the final client config, and `seat` is the entry in it for
/// the peer this guardian actually is. Together they are exactly the material
/// an [`MgPeerAttestation`](fedi_decentralized_domain::MgPeerAttestation)
/// binds, which is why the two travel as one value — deriving them from
/// different reads would let an attestation name a seat from another config.
#[derive(Clone, Debug)]
pub struct SeatFederationBinding {
    /// Durable seat id used to derive this seat's fee account.
    pub seat_id: SeatId,

    /// Authoritative facts derived from the seat's final client config.
    pub federation: FederationSeats,

    /// This guardian's own entry in that config's peer set.
    pub seat: FederationSeat,
}

impl Seat {
    pub(crate) fn transfer_exit_unproven(&self) -> bool {
        matches!(
            self.state.borrow().process_slot,
            ProcessSlotPhase::ExitUnproven
        )
    }
    #[cfg(test)]
    pub(crate) fn child_slot_empty_for_test(&self) -> bool {
        matches!(self.state.borrow().process_slot, ProcessSlotPhase::Empty)
    }
    #[cfg(test)]
    pub(crate) fn child_configured_for_test(&self) -> bool {
        matches!(
            self.state.borrow().process_slot,
            ProcessSlotPhase::Configured
        )
    }
    /// The seat's stored transfer, if any: incoming provenance or the
    /// outgoing retirement fence.
    pub(crate) fn transfer_phase(&self) -> Option<TransferPhase> {
        self.state.borrow().transfer_phase
    }
    #[cfg(test)]
    pub(crate) async fn wait_for_transfer_phase_for_test(&self, phase: TransferPhase) {
        self.state
            .subscribe()
            .wait_for(|state| state.transfer_phase == Some(phase))
            .await
            .unwrap();
    }
    /// Bring a durably created seat to life: install the runtime mirror and
    /// spawn the supervised fedimintd (unless decommissioned). Shared by the
    /// startup rebuild and fresh creation. Registry publication uses an exclusive map
    /// entry so concurrent durable replays can start at most one runtime.
    pub(crate) fn start(durable: SeatDurableState, runtime: SeatRuntimeDependencies) -> Arc<Self> {
        let SeatDurableState {
            facts,
            formed_invite,
            decommissioned_at_ms,
            transfer_phase,
        } = durable;
        let SeatRuntimeDependencies {
            db,
            process,
            policy,
            keys,
            own_mg_pubkey,
            ports,
            fedimint_connectors,
            backup,
            completion_hooks,
            transfer_wake,
            process_spawner,
            fedimintd_features,
        } = runtime;
        let facts = Arc::new(facts);
        let data_dir = seat_data_dir(&process, facts.seat_no);
        let (state, _state_rx) = watch::channel(SeatRuntimeFacts {
            formed_invite,
            process_slot: ProcessSlotPhase::Empty,
            decommissioned_at_ms,
            transfer_phase,
            health: SeatHealth::Unavailable,
        });
        // Keep only the next lifecycle command queued behind the one in progress.
        let (commands, command_rx) = mpsc::channel(1);

        if decommissioned_at_ms.is_none() {
            let fedimint_api =
                FedimintApi::new(fedimint_connectors.clone(), ports.api(), &keys.api_auth);
            let samples = Arc::new(active_wallets::DailyWalletSamples::new(
                db.clone(),
                facts.seat_id.clone(),
                fedimint_api.clone(),
            ));
            let runtime = state.subscribe();
            let seat_loop = SeatLoop {
                facts: facts.clone(),
                db,
                process,
                data_dir: data_dir.clone(),
                policy,
                keys,
                own_mg_pubkey,
                ports,
                fedimint_api,
                wallet_samples: samples.clone(),
                state: state.clone(),
                backup,
                meta_admission: None,
                completion_hooks,
                transfer_wake,
                process_spawner,
                awaiting_spawner: false,
                child: ProcessSlot::Empty,
                child_started: None,
                respawn_at: None,
                watchdog_at: None,
                unresponsive_since: None,
                backoff: policy.initial_backoff,
                fedimintd_features,
            };
            tokio::spawn(async move {
                // Sampling is independent of lifecycle commands, but ends with this seat.
                tokio::select! {
                    () = seat_loop.run(command_rx) => {}
                    () = samples.run(runtime) => {}
                }
            });
        } else {
            // Closing the receiver makes every lifecycle request fail without
            // keeping an otherwise inert task alive.
            drop(command_rx);
        }

        Arc::new(Self {
            facts,
            ports,
            commands,
            data_dir,
            state,
        })
    }

    pub(crate) fn facts(&self) -> &SeatFacts {
        &self.facts
    }

    /// Live seats consume capacity; the fleet's allocation counting and
    /// operator listing read this.
    pub(crate) fn is_decommissioned(&self) -> bool {
        self.state.borrow().decommissioned_at_ms.is_some()
    }

    /// A decommissioned seat refuses mutation. Used by RPC callers as a fast
    /// precheck; the closed command channel is the terminal backstop.
    pub(crate) fn reject_decommissioned(&self) -> Result<(), SeatVerbError> {
        self.state.borrow().reject_decommissioned()
    }

    #[cfg(test)]
    pub(crate) fn ports(&self) -> SeatPorts {
        self.ports
    }

    #[cfg(test)]
    pub(crate) fn cached_report_for_test(&self) -> SeatReport {
        self.state
            .borrow()
            .report(self.data_dir.try_exists().unwrap())
    }

    #[cfg(test)]
    pub(crate) async fn watchdog_tick_for_test(&self) {
        self.request(|reply| SeatCommand::WatchdogTick { reply })
            .await
            .unwrap();
    }

    /// Loopback Prometheus port of this seat's child.
    ///
    /// Kept as a narrow scalar rather than exposing all child ports to the
    /// telemetry adapter. The adapter still checks the seat is Running before
    /// returning it to a loopback-only HTTP client.
    pub(crate) fn metrics_port(&self) -> u16 {
        self.ports.metrics()
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<T>) -> SeatCommand,
    ) -> anyhow::Result<T> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(build(reply))
            .await
            .map_err(|_| anyhow!("seat command loop stopped"))?;
        response
            .await
            .map_err(|_| anyhow!("seat command loop stopped before replying"))
    }

    async fn verb_request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, SeatVerbError>>) -> SeatCommand,
    ) -> Result<T, SeatVerbError> {
        match self.request(build).await {
            Ok(result) => result,
            Err(err) => {
                self.commands.closed().await;
                self.state.borrow().reject_decommissioned()?;
                Err(SeatVerbError::internal(anyhow!(
                    "seat command loop closed before replying: {err}"
                )))
            }
        }
    }

    /// Stop the supervised child if one is running (daemon shutdown).
    pub(crate) async fn stop(&self) {
        if self.is_decommissioned() {
            // A concurrent decommission publishes its durable marker before
            // its loop exits; do not race daemon shutdown past the loop.
            self.commands.closed().await;
            return;
        }
        let _ = self.request(|reply| SeatCommand::Shutdown { reply }).await;
        self.commands.closed().await;
    }

    /// Stop the child for a seat runtime switch
    /// ([`SeatCommand::StopForSwitch`]). A decommissioned seat runs nothing.
    pub(crate) async fn stop_for_switch(&self) -> Result<(), SwitchRefused> {
        match self
            .request(|reply| SeatCommand::StopForSwitch { reply })
            .await
        {
            Ok(result) => result,
            Err(_) if self.is_decommissioned() => Ok(()),
            Err(_) => Err(SwitchRefused::Unanswered),
        }
    }

    pub(crate) async fn dkg_code(
        &self,
        federation_name: Option<&FederationName>,
    ) -> Result<GuardianCode, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::DkgCode {
            federation_name: federation_name.cloned(),
            reply,
        })
        .await
    }

    pub(crate) async fn start_dkg(
        &self,
        codes: &[GuardianCode],
        completion_callback: Option<ValidatedDkgCompletionCallback>,
    ) -> Result<(), SeatVerbError> {
        self.verb_request(|reply| SeatCommand::StartDkg {
            codes: codes.to_vec(),
            completion_callback,
            reply,
        })
        .await
    }

    pub(crate) async fn restart_dkg(
        &self,
        codes: &[GuardianCode],
    ) -> Result<ServiceStatus, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::RestartDkg {
            codes: codes.to_vec(),
            reply,
        })
        .await
    }

    pub(crate) async fn report(&self) -> Result<SeatReport, SeatVerbError> {
        self.current_report()
    }

    /// The report from the shared runtime mirror and one data-directory
    /// check. It never probes the child or waits behind a lifecycle command,
    /// so telemetry discovery can read it synchronously.
    pub(crate) fn current_report(&self) -> Result<SeatReport, SeatVerbError> {
        let final_data_exists = self.data_dir.try_exists().map_err(|error| {
            SeatVerbError::internal(anyhow!("inspect final seat data dir: {error}"))
        })?;
        Ok(self.state.borrow().report(final_data_exists))
    }

    /// Operator summary: durable facts plus the decommission flag.
    pub(crate) fn summary(
        &self,
        payment_claim: PaymentClaimStatus,
        completion_callback: CompletionCallbackStatus,
        backup: Option<SeatBackupStatus>,
    ) -> SeatSummary {
        SeatSummary {
            seat_id: self.facts.seat_id.clone(),
            fa_id: self.facts.fa_id,
            plan: self.facts.plan.clone(),
            created_at_ms: self.facts.created_at_ms,
            payment_claim,
            decommissioned: self.is_decommissioned(),
            completion_callback,
            backup,
            seat_grant: self.facts.seat_grant.clone(),
        }
    }

    pub(crate) async fn decommission(&self) -> anyhow::Result<bool> {
        if self.is_decommissioned() {
            // A concurrent first call may still be stopping the child.
            self.commands.closed().await;
            return Ok(false);
        }
        match self
            .request(|reply| SeatCommand::Decommission { reply })
            .await
        {
            Ok(result) => {
                if self.is_decommissioned() {
                    self.commands.closed().await;
                }
                result
            }
            Err(err) => {
                self.commands.closed().await;
                if self.is_decommissioned() {
                    Ok(false)
                } else {
                    Err(anyhow!(
                        "seat command loop closed during decommission: {err}"
                    ))
                }
            }
        }
    }

    pub(crate) async fn invite_code(&self) -> Result<InviteCode, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::InviteCode { reply })
            .await
    }

    /// `GetPeerAttestation`'s unsigned material: what this seat can prove
    /// about its federation and its own place in it.
    pub(crate) async fn federation_binding(&self) -> Result<SeatFederationBinding, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::FederationBinding { reply })
            .await
    }

    /// Sign an attestation with this seat's configured API endpoint key.
    pub(crate) async fn sign_endpoint_proof(
        &self,
        statement: MgPeerAttestationStatement,
    ) -> Result<SeatEndpointProof, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::SignEndpointProof { statement, reply })
            .await
    }

    /// Validate and cast one formation-only metadata vote.
    pub(crate) async fn propose_formation_meta(
        &self,
        expected_base: MetaConsensusBase,
        seat_bindings: Vec<FormationSeatBinding>,
        fa_fee_account: Account,
        send_ppm: u64,
        fee_requirements: crate::guardian_fee::FeeRequirements,
        guardian_verification_fee_account: Account,
    ) -> Result<(), SeatVerbError> {
        self.verb_request(|reply| SeatCommand::ProposeFormationMeta {
            expected_base,
            seat_bindings,
            fa_fee_account,
            send_ppm,
            fee_requirements,
            guardian_verification_fee_account,
            reply,
        })
        .await
    }

    /// `SetMetaField`: validate the proposal and cast this guardian's vote.
    pub(crate) async fn submit_meta_field(
        &self,
        expected_base: MetaConsensusBase,
        key: MetaFieldKey,
        value: MetaFieldValue,
        min_fedi_fee_ppm: Option<u64>,
        fee_requirements: crate::guardian_fee::FeeRequirements,
    ) -> Result<(), SeatVerbError> {
        self.verb_request(|reply| SeatCommand::SubmitMetaField {
            expected_base,
            key,
            value,
            min_fedi_fee_ppm,
            fee_requirements,
            reply,
        })
        .await
    }

    /// Store a gateway URL in this guardian's local LNv2 module.
    pub(crate) async fn register_gateway(
        &self,
        gateway_api: SafeUrl,
    ) -> Result<bool, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::RegisterGateway { gateway_api, reply })
            .await
    }

    /// Read the FA Stats figures through this seat's own fedimintd.
    pub(crate) async fn fedimint_stats(&self) -> Result<FedimintStats, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::FedimintStats { reply })
            .await
    }

    /// Read the federation's name and guardian-fee policy through this seat's
    /// own fedimintd.
    pub(crate) async fn guardian_fee_meta(
        &self,
        our_account_id: AccountId,
        guardian_verification_fee_account: Option<Account>,
    ) -> Result<GuardianFeeMeta, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::GuardianFeeMeta {
            our_account_id,
            guardian_verification_fee_account,
            reply,
        })
        .await
    }
}

impl SeatRuntimeFacts {
    fn transfer_status(&self) -> Option<TransferStatus> {
        self.transfer_phase.and_then(TransferPhase::transfer_status)
    }

    fn unformed_status(&self) -> ServiceStatus {
        if let Some(status) = self.transfer_status() {
            return status.service_status();
        }
        match self.process_slot {
            ProcessSlotPhase::DkgAcknowledged => ServiceStatus::DkgInProcess,
            _ => ServiceStatus::New,
        }
    }

    fn reject_decommissioned(&self) -> Result<(), SeatVerbError> {
        if self.decommissioned_at_ms.is_some() {
            return Err(SeatVerbError::WrongState {
                status: ServiceStatus::Decommissioned,
            });
        }
        Ok(())
    }

    fn reject_transfer_work(&self) -> Result<(), SeatVerbError> {
        if let Some(status) = self.transfer_status() {
            return Err(SeatVerbError::WrongState {
                status: status.service_status(),
            });
        }
        Ok(())
    }

    fn service_status(&self, final_data_exists: bool) -> ServiceStatus {
        if self.decommissioned_at_ms.is_some() {
            ServiceStatus::Decommissioned
        } else if let Some(status) = self.transfer_status() {
            status.service_status()
        } else if self.formed_invite.is_some() {
            if final_data_exists {
                ServiceStatus::Running
            } else {
                ServiceStatus::DataLoss
            }
        } else {
            self.unformed_status()
        }
    }

    fn report(&self, final_data_exists: bool) -> SeatReport {
        if let Some(at_ms) = self.decommissioned_at_ms {
            return SeatReport::Decommissioned { at_ms };
        }
        if let Some(status) = self.transfer_status() {
            return SeatReport::Active {
                phase: SeatPhase::Transfer { status },
                health: SeatHealth::Unavailable,
            };
        }
        let (phase, health) = if let Some(invite_code) = &self.formed_invite {
            (
                if final_data_exists {
                    SeatPhase::Running {
                        invite_code: invite_code.clone(),
                    }
                } else {
                    SeatPhase::DataLoss {
                        invite_code: invite_code.clone(),
                    }
                },
                if final_data_exists {
                    self.health.clone()
                } else {
                    SeatHealth::Unavailable
                },
            )
        } else {
            match self.process_slot {
                ProcessSlotPhase::DkgAcknowledged => {
                    (SeatPhase::DkgInProgress, SeatHealth::Healthy)
                }
                _ => (SeatPhase::Created, SeatHealth::Unavailable),
            }
        };
        SeatReport::Active { phase, health }
    }
}

impl SeatLoop {
    fn final_data_exists(&self) -> Result<bool, SeatVerbError> {
        self.data_dir.try_exists().map_err(|error| {
            SeatVerbError::internal(anyhow!("inspect final seat data dir: {error}"))
        })
    }

    fn watchdog_eligible(&self) -> std::io::Result<bool> {
        if self.state.borrow().transfer_status().is_some() {
            return Ok(false);
        }
        if self.state.borrow().formed_invite.is_none() {
            return Ok(false);
        }
        self.data_dir.try_exists()
    }

    fn deschedule_watchdog(&mut self) {
        self.watchdog_at = None;
        self.state.send_if_modified(|state| {
            if state.health == SeatHealth::Unavailable {
                return false;
            }
            state.health = SeatHealth::Unavailable;
            true
        });
    }

    fn schedule_watchdog(&mut self, delay: Duration) {
        self.watchdog_at = match self.watchdog_eligible() {
            Ok(true) => Some(tokio::time::Instant::now() + delay),
            // Both call sites enter with Unavailable health. Only a watchdog
            // tick can deschedule a previously observed Healthy state.
            Ok(false) => None,
            Err(error) => {
                tracing::warn!(seat_id = %self.facts.seat_id, %error, "failed to inspect watchdog eligibility");
                None
            }
        };
    }

    async fn watchdog_tick(&mut self) {
        match self.watchdog_eligible() {
            Ok(true) => {}
            Ok(false) => {
                self.deschedule_watchdog();
                return;
            }
            Err(error) => {
                tracing::warn!(seat_id = %self.facts.seat_id, %error, "failed to inspect watchdog eligibility");
                self.deschedule_watchdog();
                return;
            }
        }

        let result = tokio::time::timeout(WATCHDOG_PROBE_TIMEOUT, self.client().probe()).await;
        let (health, failure_kind) = match result {
            Ok(Ok(())) => (SeatHealth::Healthy, None),
            Err(_) => (SeatHealth::Unavailable, Some("timeout")),
            Ok(Err(FedimintApiError::Unreachable(_))) => {
                (SeatHealth::Unavailable, Some("unreachable"))
            }
            Ok(Err(FedimintApiError::Rejected { .. })) => {
                (SeatHealth::Unavailable, Some("rejected"))
            }
            Ok(Err(FedimintApiError::InvalidResponse { .. })) => {
                (SeatHealth::Unavailable, Some("invalid_response"))
            }
        };
        let interval = if health == SeatHealth::Healthy {
            HEALTHY_WATCHDOG_INTERVAL
        } else {
            self.policy.unavailable_probe_interval
        };
        self.set_watchdog_health(health == SeatHealth::Healthy, failure_kind);
        self.watchdog_at = Some(tokio::time::Instant::now() + interval);
        if health == SeatHealth::Healthy {
            self.unresponsive_since = None;
        } else {
            self.restart_if_unresponsive(failure_kind).await;
        }
    }

    /// Turn a configured child's control channel into its feature channel
    /// once it reports that consensus started, and send it the current
    /// switches.
    async fn start_fedimintd_features(&mut self) {
        let slot = std::mem::replace(&mut self.child, ProcessSlot::Empty);
        let slot = match slot {
            ProcessSlot::Configured {
                child,
                control: ConfiguredControl::Setup(client),
            } => ProcessSlot::Configured {
                child,
                control: ConfiguredControl::Running(
                    client
                        .into_features()
                        .expect("called after the client reported ConsensusStarted"),
                ),
            },
            other => other,
        };
        self.set_process_slot(slot);
        self.send_fedimintd_features().await;
    }

    /// Send the current switches to a child whose consensus runs. A failed
    /// write means the child is exiting; its replacement gets them when its
    /// consensus starts.
    async fn send_fedimintd_features(&mut self) {
        let ProcessSlot::Configured {
            control: ConfiguredControl::Running(channel),
            ..
        } = &mut self.child
        else {
            return;
        };
        let features = self.fedimintd_features.borrow_and_update().clone();
        match channel.set(&features).await {
            Ok(()) => tracing::info!(
                safe_to_share = true,
                seat_id = %self.facts.seat_id,
                aleph_idle_round_delay_ms = features.aleph_idle_round_delay_ms,
                iroh_legacy_timeouts = features.iroh_legacy_timeouts,
                walletv2_legacy_vote_delay = features.walletv2_legacy_vote_delay,
                p2p_sequential_frame_reads = features.p2p_sequential_frame_reads,
                "seat fedimintd features set"
            ),
            Err(error) => tracing::warn!(
                seat_id = %self.facts.seat_id,
                error = format_args!("{error:#}"),
                "seat fedimintd features not set"
            ),
        }
    }

    /// Kill and respawn a configured child whose local API has failed every
    /// probe for the policy's limit. Probe failures alone never prove the
    /// child is gone, so without this a wedged child would stay up forever.
    async fn restart_if_unresponsive(&mut self, failure_kind: Option<&'static str>) {
        let since = *self
            .unresponsive_since
            .get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() < self.policy.unresponsive_restart_after
            || !matches!(self.child, ProcessSlot::Configured { .. })
        {
            return;
        }
        tracing::warn!(
            safe_to_share = true,
            seat_id = %self.facts.seat_id,
            failure_kind = failure_kind.unwrap_or("unknown"),
            unresponsive_secs = since.elapsed().as_secs(),
            "restarting unresponsive seat fedimintd"
        );
        if self
            .child_started
            .is_some_and(|started| started.elapsed() >= self.policy.backoff_reset_after)
        {
            self.backoff = self.policy.initial_backoff;
        }
        if let Err(error) = self.stop_child().await {
            tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "failed to stop unresponsive seat fedimintd");
            return;
        }
        self.schedule_respawn();
    }

    fn set_watchdog_health(&self, healthy: bool, failure_kind: Option<&'static str>) {
        let health = if healthy {
            SeatHealth::Healthy
        } else {
            SeatHealth::Unavailable
        };
        let changed = self.state.send_if_modified(|state| {
            if state.health == health {
                return false;
            }
            state.health = health.clone();
            true
        });
        if !changed {
            return;
        }
        if healthy {
            tracing::info!(
                safe_to_share = true,
                seat_id = %self.facts.seat_id,
                "seat federation health recovered"
            );
        } else {
            tracing::warn!(
                safe_to_share = true,
                seat_id = %self.facts.seat_id,
                failure_kind = failure_kind.unwrap_or("unknown"),
                "seat federation health became unavailable"
            );
        }
    }

    fn trace_formation_operation<T>(
        &self,
        operation: &'static str,
        result: &Result<T, SeatVerbError>,
    ) {
        match result {
            Ok(_) => tracing::info!(
                safe_to_share = true,
                seat_id = %self.facts.seat_id,
                operation,
                "formation seat operation completed"
            ),
            Err(error) => {
                match error {
                    SeatVerbError::Internal(source) => tracing::warn!(
                        seat_id = %self.facts.seat_id,
                        operation,
                        error = format_args!("{source:#}"),
                        "formation seat operation failed"
                    ),
                    _ => tracing::warn!(
                        seat_id = %self.facts.seat_id,
                        operation,
                        %error,
                        "formation seat operation failed"
                    ),
                }
                tracing::warn!(
                    safe_to_share = true,
                    seat_id = %self.facts.seat_id,
                    operation,
                    failure_kind = seat_verb_error_kind(error),
                    "formation seat operation failed"
                );
            }
        }
    }

    async fn run(mut self, mut commands: mpsc::Receiver<SeatCommand>) {
        if let Err(error) = self.spawn_child().await {
            tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "seat fedimintd spawn failed");
            self.schedule_respawn();
        }
        self.schedule_watchdog(Duration::ZERO);
        loop {
            let command = tokio::select! {
                biased;
                observation = self.child.observe(), if self.child.is_live() => {
                    self.handle_process_observation(observation).await;
                    continue;
                }
                _ = async { tokio::time::sleep_until(self.respawn_at.expect("respawn deadline is present")).await }, if self.respawn_at.is_some() => {
                    self.respawn_at = None;
                    if let Err(error) = self.spawn_child().await {
                        tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "seat fedimintd spawn failed");
                        self.schedule_respawn();
                    }
                    continue;
                }
                _ = async { tokio::time::sleep_until(self.watchdog_at.expect("watchdog deadline is present")).await }, if self.watchdog_at.is_some() => {
                    self.watchdog_at = None;
                    self.watchdog_tick().await;
                    continue;
                }
                changed = self.process_spawner.changed(), if self.awaiting_spawner => {
                    if changed.is_ok() && self.process_spawner.borrow_and_update().is_some() {
                        self.awaiting_spawner = false;
                        self.respawn_at = Some(tokio::time::Instant::now());
                    }
                    continue;
                }
                changed = self.fedimintd_features.changed(), if self.fedimintd_features.has_changed().is_ok() => {
                    if changed.is_ok() {
                        self.send_fedimintd_features().await;
                    }
                    continue;
                }
                command = commands.recv() => command,
            };
            let Some(command) = command else {
                break;
            };
            match command {
                SeatCommand::ReplaceSeatBinding {
                    expected_base,
                    binding,
                    reply,
                } => {
                    let _ = reply.send(self.replace_seat_binding(expected_base, &binding).await);
                }
                SeatCommand::Import(command) => self.handle_import_command(command).await,
                SeatCommand::TransferOut {
                    grant,
                    service_key,
                    reply,
                } => {
                    let _ = reply.send(self.transfer_out(&grant, &service_key).await);
                }
                SeatCommand::RemoveTransferred { reply } => {
                    let _ = reply.send(self.remove_transferred().await);
                }
                #[cfg(test)]
                SeatCommand::WatchdogTick { reply } => {
                    self.watchdog_tick().await;
                    let _ = reply.send(());
                }
                SeatCommand::DkgCode {
                    federation_name,
                    reply,
                } => {
                    let result = self.dkg_code(federation_name.as_ref()).await;
                    self.trace_formation_operation("get_dkg_code", &result);
                    let _ = reply.send(result);
                }
                SeatCommand::StartDkg {
                    codes,
                    completion_callback,
                    reply,
                } => {
                    let result = self.start_dkg(&codes, completion_callback).await;
                    self.trace_formation_operation("start_dkg", &result);
                    let _ = reply.send(result);
                }
                SeatCommand::RestartDkg { codes, reply } => {
                    let result = self.restart_dkg(&codes).await;
                    self.trace_formation_operation("restart_dkg", &result);
                    let _ = reply.send(result);
                }
                SeatCommand::InviteCode { reply } => {
                    let result = self.invite_code().await;
                    self.trace_formation_operation("get_invite_code", &result);
                    let _ = reply.send(result);
                }
                SeatCommand::FederationBinding { reply } => {
                    let result = self.federation_binding().await;
                    let _ = reply.send(result);
                }
                SeatCommand::SignEndpointProof { statement, reply } => {
                    let result = self.sign_endpoint_proof(&statement);
                    let _ = reply.send(result);
                }
                SeatCommand::ProposeFormationMeta {
                    expected_base,
                    seat_bindings,
                    fa_fee_account,
                    send_ppm,
                    fee_requirements,
                    guardian_verification_fee_account,
                    reply,
                } => {
                    let result = self
                        .propose_formation_meta(
                            expected_base,
                            &seat_bindings,
                            &fa_fee_account,
                            send_ppm,
                            &fee_requirements,
                            &guardian_verification_fee_account,
                        )
                        .await;
                    let _ = reply.send(result);
                }
                SeatCommand::SubmitMetaField {
                    expected_base,
                    key,
                    value,
                    min_fedi_fee_ppm,
                    fee_requirements,
                    reply,
                } => {
                    let result = self
                        .submit_meta_field(
                            expected_base,
                            &key,
                            &value,
                            min_fedi_fee_ppm,
                            &fee_requirements,
                        )
                        .await;
                    let _ = reply.send(result);
                }
                SeatCommand::RegisterGateway { gateway_api, reply } => {
                    let result = self.register_gateway(gateway_api).await;
                    let _ = reply.send(result);
                }
                SeatCommand::FedimintStats { reply } => {
                    let result = self.fedimint_stats().await;
                    let _ = reply.send(result);
                }
                SeatCommand::SocialRecoveryDocument { id, reply } => {
                    let result = self.social_recovery_document(id).await;
                    let _ = reply.send(result);
                }
                SeatCommand::ApproveSocialRecovery { id, reply } => {
                    let result = self.approve_social_recovery(id).await;
                    let _ = reply.send(result);
                }
                SeatCommand::GuardianFeeMeta {
                    our_account_id,
                    guardian_verification_fee_account,
                    reply,
                } => {
                    let result = self
                        .guardian_fee_meta(
                            our_account_id,
                            guardian_verification_fee_account.as_ref(),
                        )
                        .await;
                    let _ = reply.send(result);
                }
                SeatCommand::Decommission { reply } => {
                    let result = self.decommission().await;
                    // The database marker is the terminal authority.
                    let terminal = self.state.borrow().decommissioned_at_ms.is_some();
                    let _ = reply.send(result);
                    if terminal {
                        // Dropping the receiver rejects every command ordered
                        // behind durable decommission and signals completion.
                        return;
                    }
                }
                SeatCommand::StopForSwitch { reply } => {
                    let _ = reply.send(self.stop_for_switch().await);
                }
                SeatCommand::Shutdown { reply } => {
                    if let Err(error) = self.stop_child().await {
                        tracing::warn!(seat_id = %self.facts.seat_id, %error, "failed to stop seat during shutdown");
                    }
                    let _ = reply.send(());
                    return;
                }
            }
        }
        if let Err(error) = self.stop_child().await {
            tracing::warn!(seat_id = %self.facts.seat_id, %error, "failed to stop seat after command channel closed");
        }
    }

    async fn handle_process_observation(&mut self, observation: ProcessObservation) {
        match observation {
            ProcessObservation::Driven(event) => match event {
                Some(Ok(event)) => {
                    let terminal_failure = matches!(
                        event,
                        DrivenDkgEvent::ParamsRejected { .. } | DrivenDkgEvent::DkgFailed { .. }
                    );
                    let consensus_started = event == DrivenDkgEvent::ConsensusStarted;
                    if let Err(error) = self.handle_driven_event(Ok(event)).await {
                        tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "driven-DKG event handling failed");
                    }
                    if terminal_failure {
                        if let Err(error) = self.retire_failed_ceremony().await {
                            tracing::warn!(seat_id = %self.facts.seat_id, %error, "failed to retire failed ceremony child");
                        }
                    } else if consensus_started {
                        self.start_fedimintd_features().await;
                    }
                }
                Some(Err(error)) => {
                    if let Err(error) = self.handle_driven_event(Err(error)).await {
                        tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "driven-DKG event handling failed");
                    }
                    if let Err(error) = self.retire_failed_ceremony().await {
                        tracing::warn!(seat_id = %self.facts.seat_id, %error, "failed to retire ceremony child after protocol error");
                    }
                }
                None => {
                    if let Err(error) = self.retire_failed_ceremony().await {
                        tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "failed to stop ceremony child after control stream closed");
                    }
                }
            },
            ProcessObservation::Exited(exit) => self.handle_child_exit(exit).await,
        }
    }

    async fn handle_child_exit(&mut self, exit: Result<ObservedSeatExit, SeatProcessError>) {
        let slot = std::mem::replace(&mut self.child, ProcessSlot::Empty);
        self.set_process_slot(ProcessSlot::Empty);
        let mut client = match slot {
            ProcessSlot::Parked { client, .. } | ProcessSlot::DkgAcknowledged { client, .. } => {
                Some(client)
            }
            ProcessSlot::Configured {
                control: ConfiguredControl::Setup(client),
                ..
            } => Some(client),
            ProcessSlot::Configured {
                control: ConfiguredControl::Running(_),
                ..
            } => None,
            ProcessSlot::Empty | ProcessSlot::ExitUnproven => unreachable!("live child guard"),
        };
        if let Some(mut client) = client.take() {
            while let Some(event) = client.next_event().await {
                match event {
                    Ok(event) => {
                        if let Err(error) = self.handle_driven_event(Ok(event)).await {
                            tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "driven-DKG event handling failed");
                        }
                    }
                    Err(error) => {
                        if let Err(error) = self.handle_driven_event(Err(error)).await {
                            tracing::warn!(seat_id = %self.facts.seat_id, error = format_args!("{error:#}"), "driven-DKG event handling failed");
                        }
                        break;
                    }
                }
            }
        }
        let exit_code = match exit {
            Ok(exit) => {
                tracing::warn!(
                    safe_to_share = true,
                    seat_id = %self.facts.seat_id,
                    exit_code = ?exit.status_code,
                    signal = ?exit.signal,
                    "seat fedimintd exited"
                );
                exit.status_code
            }
            Err(err) => {
                tracing::warn!(seat_id = %self.facts.seat_id, %err, "seat fedimintd wait failed");
                None
            }
        };
        if self.commit_session_boundary_exit(exit_code).await {
            return;
        }
        if self
            .child_started
            .take()
            .is_some_and(|started| started.elapsed() >= self.policy.backoff_reset_after)
        {
            self.backoff = self.policy.initial_backoff;
        }
        self.schedule_respawn();
    }

    fn client(&self) -> FedimintApi {
        self.fedimint_api.clone()
    }

    /// Publish the process slot's source phase alongside the independently
    /// owned durable and runtime facts used by status readers.
    fn set_process_slot(&mut self, slot: ProcessSlot) {
        let phase = slot.phase();
        self.child = slot;
        self.state.send_modify(|state| state.process_slot = phase);
    }

    fn mark_dkg_acknowledged(&mut self) {
        let slot = std::mem::replace(&mut self.child, ProcessSlot::Empty);
        let slot = match slot {
            ProcessSlot::Parked { child, client } => ProcessSlot::DkgAcknowledged { child, client },
            other => other,
        };
        self.set_process_slot(slot);
    }

    fn mark_configured(&mut self) {
        let slot = std::mem::replace(&mut self.child, ProcessSlot::Empty);
        let slot = match slot {
            ProcessSlot::Parked { child, client }
            | ProcessSlot::DkgAcknowledged { child, client } => ProcessSlot::Configured {
                child,
                control: ConfiguredControl::Setup(client),
            },
            other => other,
        };
        self.set_process_slot(slot);
    }

    /// Stop the child for a seat runtime switch, and start it again once
    /// the fleet publishes the new spawner. A seat whose DKG runs refuses,
    /// as stopping would fail the ceremony; so does a destination seat
    /// waiting for a transferred guardian, whose child the transfer worker
    /// starts. A source whose guardian left (`Transferred` or `Removed`)
    /// has no child and never starts one, so it stops at once. A source
    /// still asking its guardian to stop at a session boundary stops like
    /// any seat: the stop is not that boundary, so the restarted guardian
    /// is asked again ([`SPEC-guardian-transfer`](../../specs/SPEC-guardian-transfer.md)).
    async fn stop_for_switch(&mut self) -> Result<(), SwitchRefused> {
        if matches!(self.child, ProcessSlot::DkgAcknowledged { .. }) {
            return Err(SwitchRefused::Dkg);
        }
        if self.state.borrow().transfer_phase == Some(TransferPhase::Waiting) {
            return Err(SwitchRefused::Transfer);
        }
        let wanted = self.child.is_live() || self.respawn_at.is_some() || self.awaiting_spawner;
        self.stop_child().await.map_err(SwitchRefused::Stop)?;
        self.respawn_at = None;
        self.awaiting_spawner = wanted;
        // Mark the current spawner seen, so the next one wakes the loop.
        self.process_spawner.borrow_and_update();
        Ok(())
    }

    async fn stop_child(&mut self) -> anyhow::Result<()> {
        self.respawn_at = None;
        let child = std::mem::replace(&mut self.child, ProcessSlot::Empty);
        self.set_process_slot(ProcessSlot::Empty);
        match child {
            ProcessSlot::Parked { child, .. }
            | ProcessSlot::DkgAcknowledged { child, .. }
            | ProcessSlot::Configured { child, .. } => {
                if let Err(error) = child.stop().await {
                    self.set_process_slot(ProcessSlot::ExitUnproven);
                    return Err(error.into());
                }
            }
            ProcessSlot::ExitUnproven => {
                self.set_process_slot(ProcessSlot::ExitUnproven);
                anyhow::bail!(
                    "a prior child stop failed; process exit is required before replacement"
                );
            }
            ProcessSlot::Empty => {}
        }
        self.child_started = None;
        Ok(())
    }

    async fn spawn_child(&mut self) -> Result<(), SeatVerbError> {
        self.state.borrow().reject_decommissioned()?;
        self.state.borrow().reject_transfer_work()?;
        self.spawn_child_inner(None).await
    }

    /// Only the import install command may bypass the pending-import fence,
    /// once the accepted guardian is durably on disk.
    async fn spawn_child_inner(
        &mut self,
        imported_invite: Option<&InviteCode>,
    ) -> Result<(), SeatVerbError> {
        if !matches!(self.child, ProcessSlot::Empty) {
            return Err(SeatVerbError::internal(anyhow!(
                "child replacement requires a proved empty process slot"
            )));
        }
        let Some(spawner) = self.process_spawner.borrow().clone() else {
            return Err(SeatVerbError::internal(anyhow!(
                "the seat runtime is switching; the child starts after it"
            )));
        };
        let features = self.fedimintd_features.borrow().clone();
        let mut child = spawner
            .start(
                &self.process,
                self.facts.seat_id.clone(),
                self.facts.seat_no,
                self.ports,
                &self.keys.api_auth,
                &features,
            )
            .await
            .map_err(SeatVerbError::internal)?;
        let client = match child.driven_client().await {
            Ok(client) => client,
            Err(error) => {
                if let Err(stop_error) = child.stop().await {
                    self.set_process_slot(ProcessSlot::ExitUnproven);
                    return Err(SeatVerbError::internal(anyhow!(
                        "{error:#}; child stop also failed: {stop_error}"
                    )));
                }
                return Err(SeatVerbError::internal(error));
            }
        };
        let state = client.child_state().clone();
        if let Some(expected) = imported_invite {
            if !matches!(&state, ChildState::AlreadyConfigured { invite_code } if invite_code == &expected.0)
            {
                // Never feed DKG parameters to an accepted import, even if a
                // child unexpectedly claims its installed config is absent.
                if child.stop().await.is_err() {
                    self.set_process_slot(ProcessSlot::ExitUnproven);
                }
                return Err(SeatVerbError::SeatUnavailable);
            }
        }
        self.set_process_slot(match state {
            ChildState::NeedsParams => ProcessSlot::Parked { child, client },
            ChildState::AlreadyConfigured { .. } => ProcessSlot::Configured {
                child,
                control: ConfiguredControl::Setup(client),
            },
        });
        self.child_started = Some(tokio::time::Instant::now());
        self.unresponsive_since = None;
        if let Err(error) = self.handle_child_state(state).await {
            // Revalidation or a database read may fail before RunDkg begins.
            // Do not leave that child parked while respawn is scheduled: the
            // next spawn requires an empty, proven-reaped process slot.
            if self.child.is_live() {
                if let Err(stop_error) = self.stop_child().await {
                    return Err(SeatVerbError::internal(anyhow!(
                        "{error}; child cleanup also failed: {stop_error:#}"
                    )));
                }
            }
            return Err(error);
        }
        Ok(())
    }

    fn schedule_respawn(&mut self) {
        if self.state.borrow().transfer_status().is_some() {
            self.respawn_at = None;
            return;
        }
        if self.process_spawner.borrow().is_none() {
            // The switch's end starts it, without backoff.
            self.respawn_at = None;
            self.awaiting_spawner = true;
            return;
        }
        if self.respawn_at.is_some() || matches!(self.child, ProcessSlot::ExitUnproven) {
            return;
        }
        self.respawn_at = Some(tokio::time::Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(self.policy.max_backoff);
    }

    /// Clear the ephemeral ceremony and replace its child after backoff. A
    /// failed stop deliberately leaves the process slot exit-unproven and
    /// therefore permanently ineligible for replacement in this process.
    async fn retire_failed_ceremony(&mut self) -> anyhow::Result<()> {
        self.stop_child().await?;
        self.schedule_respawn();
        Ok(())
    }

    async fn handle_child_state(&mut self, state: ChildState) -> Result<(), SeatVerbError> {
        match state {
            ChildState::NeedsParams => {
                // Never send params to a configured or formed seat, including the
                // crash window after the final directory was installed but before
                // MG received ConfigPersisted.
                if self.state.borrow().formed_invite.is_some()
                    || self.final_data_exists().map_err(SeatVerbError::internal)?
                {
                    return Ok(());
                }
                if let Some(codes) = self
                    .db
                    .dkg_inputs(&self.facts.seat_id)
                    .await
                    .map_err(SeatVerbError::internal)?
                {
                    let (submitted, own_code) = self.validate_dkg_codes(&codes)?;
                    self.run_validated_dkg(&submitted, &own_code).await?;
                }
                Ok(())
            }
            ChildState::AlreadyConfigured { invite_code } => self
                .handle_persisted_invite(InviteCode(invite_code))
                .await
                .map_err(SeatVerbError::internal),
        }
    }

    async fn handle_driven_event(
        &mut self,
        event: anyhow::Result<DrivenDkgEvent>,
    ) -> anyhow::Result<()> {
        let event = match event {
            Ok(event) => event,
            Err(error) => return Err(error),
        };
        match event {
            DrivenDkgEvent::ConfigPersisted { invite_code, .. } => {
                self.handle_persisted_invite(InviteCode(invite_code))
                    .await?;
            }
            DrivenDkgEvent::DkgStarted => {
                self.mark_dkg_acknowledged();
                tracing::info!(
                    safe_to_share = true,
                    seat_id = %self.facts.seat_id,
                    stage = "dkg_started",
                    "driven DKG start was observed"
                );
            }
            DrivenDkgEvent::ParamsRejected { .. } => {}
            DrivenDkgEvent::DkgFailed { reason: _ } => {
                // The child is stopped right after this report, which can lose
                // the last events of its own journal, written in the
                // background. The MG keeps running and records the failure.
                tracing::warn!(
                    safe_to_share = true,
                    seat_id = %self.facts.seat_id,
                    stage = "dkg_failed",
                    "driven DKG failure was observed"
                );
            }
            DrivenDkgEvent::ConsensusStarted => {}
        }
        Ok(())
    }

    async fn handle_persisted_invite(&mut self, invite_code: InviteCode) -> anyhow::Result<()> {
        self.db
            .record_formed(&self.facts.seat_id, &invite_code)
            .await?;
        self.state
            .send_modify(|state| state.formed_invite = Some(invite_code.clone()));
        self.mark_configured();
        self.schedule_watchdog(Duration::ZERO);
        self.backup.mark();
        self.completion_hooks.mark();
        tracing::info!(
            safe_to_share = true,
            seat_id = %self.facts.seat_id,
            stage = "configuration_persisted",
            "driven DKG configuration is durable"
        );
        Ok(())
    }

    /// `GetDkgCode`: ensure fedimintd has this seat's local params and return
    /// the setup code. Idempotent for a repeated identical request; a request
    /// that disagrees with the active runtime session must be cancelled first.
    async fn dkg_code(
        &mut self,
        federation_name: Option<&FederationName>,
    ) -> Result<GuardianCode, SeatVerbError> {
        let final_data_exists = self.final_data_exists()?;
        let state = self.state.borrow();
        state.reject_decommissioned()?;
        state.reject_transfer_work()?;
        if state.formed_invite.is_some() {
            return Err(SeatVerbError::WrongState {
                status: state.service_status(final_data_exists),
            });
        }
        drop(state);
        self.mint_setup_code(federation_name)
    }

    /// `StartDkg` records the validated envelope before sending it to the child.
    /// Its own code is identified by the seat's Iroh API key and then recomputed byte-for-byte from the
    /// submitted code's federation-name field.
    async fn start_dkg(
        &mut self,
        codes: &[GuardianCode],
        completion_callback: Option<ValidatedDkgCompletionCallback>,
    ) -> Result<(), SeatVerbError> {
        let final_data_exists = self.final_data_exists()?;
        self.state.borrow().reject_decommissioned()?;
        self.state.borrow().reject_transfer_work()?;
        if self.state.borrow().formed_invite.is_some() {
            return Err(SeatVerbError::WrongState {
                status: self.state.borrow().service_status(final_data_exists),
            });
        }
        if final_data_exists {
            return Err(SeatVerbError::internal(anyhow!(
                "unformed seat has a final configuration directory"
            )));
        }
        if self.state.borrow().unformed_status() == ServiceStatus::DkgInProcess {
            return Err(SeatVerbError::WrongState {
                status: ServiceStatus::DkgInProcess,
            });
        }
        if !matches!(
            self.child.client().map(|client| client.child_state()),
            Some(ChildState::NeedsParams)
        ) {
            return Err(SeatVerbError::SeatUnavailable);
        }
        let (submitted, own_code) = self.validate_dkg_codes(codes)?;

        // The parked child has proved that this seat can receive a ceremony.
        // One commit retains both the envelope and the first callback choice
        // before the child can start (or persist) a configuration.
        let callback = completion_callback.map(ValidatedDkgCompletionCallback::into_inner);
        self.db
            .record_dkg_inputs(&self.facts.seat_id, &submitted, callback.as_ref())
            .await
            .map_err(SeatVerbError::internal)?;
        self.completion_hooks.mark();

        self.run_validated_dkg(&submitted, &own_code).await
    }

    /// Validate one complete ceremony envelope without mutating the child.
    fn validate_dkg_codes(
        &self,
        codes: &[GuardianCode],
    ) -> Result<(DkgCodeSet, GuardianCode), SeatVerbError> {
        let own_api_key = effective_iroh_api_key(&self.keys, self.ports).public();
        let mut own = None;
        for code in codes {
            let setup: PeerSetupCode = base32::decode_prefixed(FEDIMINT_PREFIX, &code.0)
                .map_err(|err| SeatVerbError::InvalidDkgInput(err.to_string()))?;
            if matches!(&setup.endpoints, PeerEndpoints::Iroh { api_pk, .. } if api_pk.as_bytes() == own_api_key.as_bytes())
            {
                if own.is_some() {
                    return Err(SeatVerbError::InvalidDkgInput(
                        "multiple guardian codes use this seat's API key".to_owned(),
                    ));
                }
                let expected = self.mint_setup_code(
                    setup
                        .federation_name
                        .as_ref()
                        .map(|name| FederationName(name.clone()))
                        .as_ref(),
                )?;
                if expected != *code {
                    return Err(SeatVerbError::InvalidDkgInput(
                        "own guardian code failed deterministic recomputation".to_owned(),
                    ));
                }
                own = Some(code.clone());
            }
        }
        let own_code = own.ok_or_else(|| {
            SeatVerbError::InvalidDkgInput("own guardian code missing from the set".to_owned())
        })?;
        let submitted = DkgCodeSet::validate(codes, self.facts.federation_size, &own_code)
            .map_err(|err| SeatVerbError::InvalidDkgInput(err.to_string()))?;
        Ok((submitted, own_code))
    }

    /// Send already-validated ceremony parameters and wait through the
    /// child's `DkgStarted` acknowledgement under the shared timeout.
    async fn run_validated_dkg(
        &mut self,
        submitted: &DkgCodeSet,
        own_code: &GuardianCode,
    ) -> Result<(), SeatVerbError> {
        let (our_index, codes) = Self::ceremony_params(submitted, own_code)?;
        let started = tokio::time::timeout(DKG_START_TIMEOUT, async {
            self.child
                .client_mut()
                .ok_or(SeatVerbError::SeatUnavailable)?
                .run_dkg(RunDkgParams {
                    our_index,
                    codes,
                    iroh_api_sk: effective_iroh_api_key(&self.keys, self.ports).to_bytes(),
                    iroh_p2p_sk: effective_iroh_p2p_key(&self.keys, self.ports),
                    tls_key: None,
                    api_auth: self.keys.api_auth.clone(),
                    network: self.process.bitcoin_network.to_string(),
                })
                .await
                .map_err(SeatVerbError::internal)?;
            self.await_dkg_started().await
        })
        .await;
        match started {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => match self.retire_failed_ceremony().await {
                Ok(()) => Err(error),
                Err(cleanup) => Err(SeatVerbError::internal(anyhow!(
                    "{error}; ceremony cleanup also failed: {cleanup:#}"
                ))),
            },
            Err(_) => {
                self.retire_failed_ceremony()
                    .await
                    .map_err(SeatVerbError::internal)?;
                Err(SeatVerbError::internal(anyhow!(
                    "timed out waiting for driven DKG start acknowledgement"
                )))
            }
        }
    }

    fn ceremony_params(
        submitted: &DkgCodeSet,
        own_code: &GuardianCode,
    ) -> Result<(u16, Vec<String>), SeatVerbError> {
        let mut ordered = submitted
            .iter()
            .map(|code| {
                let upstream = code.0.clone();
                let decoded: PeerSetupCode = base32::decode_prefixed(FEDIMINT_PREFIX, &upstream)
                    .map_err(|err| SeatVerbError::InvalidDkgInput(err.to_string()))?;
                Ok((decoded, upstream, code == own_code))
            })
            .collect::<Result<Vec<_>, SeatVerbError>>()?;
        ordered.sort_by(|left, right| left.0.cmp(&right.0));
        let our_index = ordered
            .iter()
            .position(|entry| entry.2)
            .and_then(|index| u16::try_from(index).ok())
            .expect("validated federation size and own code fit a peer id");
        Ok((
            our_index,
            ordered.into_iter().map(|(_, code, _)| code).collect(),
        ))
    }

    async fn await_dkg_started(&mut self) -> Result<(), SeatVerbError> {
        loop {
            let event = self
                .child
                .client_mut()
                .ok_or(SeatVerbError::SeatUnavailable)?
                .next_event()
                .await;
            let Some(event) = event else {
                return Err(SeatVerbError::internal(anyhow!(
                    "driven-DKG event stream closed"
                )));
            };
            let event = event.map_err(SeatVerbError::internal)?;
            match event {
                DrivenDkgEvent::DkgStarted => {
                    self.handle_driven_event(Ok(DrivenDkgEvent::DkgStarted))
                        .await
                        .map_err(SeatVerbError::internal)?;
                    return Ok(());
                }
                DrivenDkgEvent::ConsensusStarted if self.state.borrow().formed_invite.is_some() => {
                    self.start_fedimintd_features().await;
                    return Ok(());
                }
                DrivenDkgEvent::ParamsRejected { reason } => {
                    return Err(SeatVerbError::InvalidDkgInput(reason));
                }
                DrivenDkgEvent::DkgFailed { reason } => {
                    return Err(SeatVerbError::Internal(anyhow!("DKG failed: {reason}")));
                }
                other => {
                    let consensus_started = other == DrivenDkgEvent::ConsensusStarted;
                    self.handle_driven_event(Ok(other))
                        .await
                        .map_err(SeatVerbError::internal)?;
                    if consensus_started {
                        self.start_fedimintd_features().await;
                    }
                }
            }
        }
    }

    /// `RestartDkg`: stop and reap the current child, replace it, and start a
    /// fresh ceremony unless the replacement reports that formation won the
    /// race.
    ///
    /// The final directory is the authoritative destructive-safety gate even
    /// if a prior crash prevented the configured event from reaching this
    /// process. Setup attempts use only the transient directory owned by the
    /// child, so MG never has cryptographic progress to wipe or reconstruct.
    /// Replace the durable inputs before stopping the child. If MG dies
    /// during that stop, its successor starts the newly requested envelope.
    /// The child's staging directory dies with the session; the final
    /// directory is never removed here.
    async fn restart_dkg(
        &mut self,
        codes: &[GuardianCode],
    ) -> Result<ServiceStatus, SeatVerbError> {
        let final_data_exists = self.final_data_exists()?;
        self.state.borrow().reject_decommissioned()?;
        self.state.borrow().reject_transfer_work()?;
        if self.state.borrow().formed_invite.is_some() {
            return Err(SeatVerbError::WrongState {
                status: self.state.borrow().service_status(final_data_exists),
            });
        }
        if final_data_exists {
            return Err(SeatVerbError::internal(anyhow!(
                "unformed seat has a final configuration directory"
            )));
        }
        let (submitted, _) = self.validate_dkg_codes(codes)?;
        self.db
            .record_dkg_inputs(&self.facts.seat_id, &submitted, None)
            .await
            .map_err(SeatVerbError::internal)?;
        self.stop_child().await.map_err(SeatVerbError::internal)?;
        if let Err(error) = self.spawn_child().await {
            self.schedule_respawn();
            return Err(error);
        }
        if self.state.borrow().formed_invite.is_some() {
            return Ok(ServiceStatus::Running);
        }
        // spawn_child has consumed the recorded inputs only for NeedsParams.
        if self.state.borrow().unformed_status() != ServiceStatus::DkgInProcess {
            return Err(SeatVerbError::SeatUnavailable);
        }
        Ok(ServiceStatus::DkgInProcess)
    }

    /// Operator decommission: terminal, idempotent. Stops the child, frees
    /// the capacity slot, retains the lifetime port allocation, and keeps the
    /// seat's durable record (creation commitments and payment evidence stay
    /// dispute material). Only an active loop can execute this command;
    /// repeated calls are answered by the terminal handle without a loop.
    ///
    /// The seat's on-disk guardian data is retained. Decommission is an
    /// operator's own decision about capacity, and it must not be the act
    /// that destroys key shares a federation may still need; removing that
    /// data stays a separate, deliberate step.
    ///
    /// The durable mark lands before the child stops, so a crash between the
    /// two cannot leave a seat that is running but no longer recorded as
    /// live.
    async fn decommission(&mut self) -> anyhow::Result<bool> {
        let at_ms = self.db.decommission_seat(&self.facts.seat_id).await?;
        self.state
            .send_modify(|state| state.decommissioned_at_ms = Some(at_ms));
        self.completion_hooks.mark();
        self.stop_child().await?;
        Ok(true)
    }

    /// `GetInviteCode`: available once the seat's federation is running.
    ///
    /// The recorded invite answers without a probe: it is constant once
    /// consensus has run (the seat's iroh keys are deterministic and the code
    /// names this guardian's peer), so a re-fetch could only agree or mean
    /// the child is momentarily unreachable — neither is worth a round trip
    /// or an availability dependency on the child.
    async fn invite_code(&mut self) -> Result<InviteCode, SeatVerbError> {
        let state = self.state.borrow();
        state
            .formed_invite
            .clone()
            .ok_or_else(|| SeatVerbError::WrongState {
                status: state.unformed_status(),
            })
    }

    /// `GetPeerAttestation`: derive what this seat can attest to.
    ///
    /// The peer id comes from the invite code rather than from any config
    /// lookup ([`own_peer_id`]).
    async fn federation_binding(&mut self) -> Result<SeatFederationBinding, SeatVerbError> {
        if self.state.borrow().formed_invite.is_none() {
            let status = self.state.borrow().unformed_status();
            return Err(SeatVerbError::WrongState { status });
        }
        let (client, config) = self.running_client_config().await?;
        let federation = derive_federation_seats(&config)?;
        let peer_id = own_peer_id(&client).await?;

        let seat = federation.seat(&peer_id).cloned().ok_or_else(|| {
            SeatVerbError::internal(anyhow!(
                "seat's own peer {} is absent from its federation config",
                peer_id.0
            ))
        })?;

        Ok(SeatFederationBinding {
            seat_id: self.facts.seat_id.clone(),
            federation,
            seat,
        })
    }

    fn sign_endpoint_proof(
        &self,
        statement: &MgPeerAttestationStatement,
    ) -> Result<SeatEndpointProof, SeatVerbError> {
        self.state.borrow().reject_decommissioned()?;
        self.state.borrow().reject_transfer_work()?;
        let signature = effective_iroh_api_key(&self.keys, self.ports).sign(
            &statement
                .seat_endpoint_proof_message()
                .map_err(SeatVerbError::internal)?,
        );
        Ok(SeatEndpointProof {
            signature: signature.to_bytes().to_vec(),
        })
    }

    async fn propose_formation_meta(
        &mut self,
        expected_base: MetaConsensusBase,
        seat_bindings: &[FormationSeatBinding],
        fa_fee_account: &Account,
        send_ppm: u64,
        fee_requirements: &crate::guardian_fee::FeeRequirements,
        guardian_verification_fee_account: &Account,
    ) -> Result<(), SeatVerbError> {
        crate::guardian_fee::prevalidate_guardian_fee_rate(send_ppm, fee_requirements.min_send_ppm)
            .map_err(|err| self.fee_policy_refused(&err))?;

        let (client, config) = self.running_client_config().await?;
        let meta_id = meta_module_id(&config).ok_or_else(|| {
            SeatVerbError::internal(anyhow!("federation config carries no meta module"))
        })?;
        let current = client
            .meta_get_consensus(meta_id, DEFAULT_META_KEY)
            .await
            .map_err(SeatVerbError::child_needed)?;
        if let Some(consensus) = &current {
            self.ensure_meta_object_size(consensus.value.as_slice(), "propose_formation_meta")?;
        }
        let actual_base = MetaConsensusBase::from_consensus(
            current
                .as_ref()
                .map(|consensus| (consensus.revision, consensus.value.as_slice())),
        );
        let mut fields: BTreeMap<String, serde_json::Value> = match &current {
            Some(consensus) => {
                serde_json::from_slice(consensus.value.as_slice()).map_err(|err| {
                    SeatVerbError::internal(anyhow!(
                        "federation's consensus metadata is not a JSON object: {err}"
                    ))
                })?
            }
            None => BTreeMap::new(),
        };
        if fields.contains_key(MG_SEAT_BINDINGS_META_FIELD_KEY) {
            return Err(SeatVerbError::FormationMetaAlreadyPublished);
        }
        if actual_base != expected_base {
            return Err(SeatVerbError::MetaConsensusChanged);
        }

        let federation = derive_federation_seats(&config)?;
        let bindings = MgSeatBindings::new(
            seat_bindings
                .iter()
                .map(|binding| binding.attestation.clone()),
        )
        .map_err(|_| SeatVerbError::MetaValueInvalid)?;
        let canonical_bindings = bindings
            .canonical_string()
            .map_err(|_| SeatVerbError::MetaValueInvalid)?;
        let verified = bindings
            .verify_for_federation(&federation)
            .map_err(|_| SeatVerbError::MetaValueInvalid)?;
        let own_peer = own_peer_id(&client).await?;
        if !verified
            .iter()
            .any(|binding| binding.peer_id == own_peer && binding.mg_pubkey == self.own_mg_pubkey)
        {
            return Err(SeatVerbError::MetaValueInvalid);
        }
        self.verify_endpoint_proofs(&config, seat_bindings)?;

        let guardian_accounts = guardian_fee_bindings(&verified);
        let recipients = crate::guardian_fee::canonical_formation_proposal(
            send_ppm,
            &guardian_accounts,
            fa_fee_account,
            guardian_verification_fee_account,
        )
        .map_err(|_| SeatVerbError::MetaValueInvalid)?;
        fields.insert(
            MG_SEAT_BINDINGS_META_FIELD_KEY.to_owned(),
            serde_json::Value::String(canonical_bindings),
        );
        fields.insert(
            crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY.to_owned(),
            serde_json::Value::String(recipients),
        );
        fields.insert(
            crate::guardian_fee::SEND_PPM_META_KEY.to_owned(),
            serde_json::Value::String(send_ppm.to_string()),
        );
        fee_requirements
            .admit_formation_rate(send_ppm, &fields)
            .map_err(|err| self.fee_policy_refused(&err))?;
        let encoded = serde_json_canonicalizer::to_vec(&fields).map_err(|err| {
            SeatVerbError::internal(anyhow!("could not canonicalize consensus metadata: {err}"))
        })?;
        self.ensure_meta_object_size(&encoded, "propose_formation_meta")?;
        self.submit_admitted_meta_target(
            &client,
            meta_id,
            expected_base,
            encoded,
            "propose_formation_meta",
        )
        .await
    }

    fn verify_endpoint_proofs(
        &self,
        config: &ClientConfig,
        bindings: &[FormationSeatBinding],
    ) -> Result<(), SeatVerbError> {
        for binding in bindings {
            let peer_id = &binding.attestation.attestation.peer_id;
            let proof = &binding.endpoint_proof;
            let config_peer =
                parse_protocol_peer_id(peer_id).ok_or(SeatVerbError::MetaValueInvalid)?;
            let endpoint = config
                .global
                .api_endpoints
                .get(&config_peer)
                .ok_or(SeatVerbError::MetaValueInvalid)?;
            let endpoint_key = endpoint
                .url
                .as_str()
                .strip_prefix("iroh://")
                .and_then(|value| value.split('?').next())
                .and_then(|value| value.parse::<iroh_base_035::PublicKey>().ok())
                .ok_or(SeatVerbError::MetaValueInvalid)?;
            let signature = iroh_base_035::Signature::try_from(proof.signature.as_slice())
                .map_err(|_| SeatVerbError::MetaValueInvalid)?;
            endpoint_key
                .verify(
                    &binding
                        .attestation
                        .attestation
                        .seat_endpoint_proof_message()
                        .map_err(SeatVerbError::internal)?,
                    &signature,
                )
                .map_err(|_| SeatVerbError::MetaValueInvalid)?;
        }
        Ok(())
    }

    /// `SetMetaField`: validate the proposal, then cast this guardian's vote.
    ///
    /// Returning `Ok` means *submitted*, not live. The meta module promotes a
    /// value only once `NumPeers::threshold()` guardians have submitted
    /// byte-identical bytes, so the FA learns the write landed by reading
    /// consensus back, never from this response
    /// ([`SPEC-federation-trust-directory`](../../../domain/specs/SPEC-federation-trust-directory.md)).
    ///
    /// The write is a read-modify-write over the whole meta object. The signed
    /// request commits to the exact value the FA read, so a different field
    /// reaching consensus first makes this proposal stale instead of letting
    /// a late whole-object vote silently discard it. The FA serializes typed
    /// maintenance operations and confirms each target by consensus readback.
    async fn submit_meta_field(
        &mut self,
        expected_base: MetaConsensusBase,
        key: &MetaFieldKey,
        value: &MetaFieldValue,
        min_fedi_fee_ppm: Option<u64>,
        fee_requirements: &crate::guardian_fee::FeeRequirements,
    ) -> Result<(), SeatVerbError> {
        validate_meta_field(key, value).map_err(|err| self.meta_field_error(key.0.len(), err))?;
        let send_ppm = (key.0 == crate::guardian_fee::SEND_PPM_META_KEY)
            .then(|| value.0.parse::<u64>())
            .transpose()
            .map_err(|_| SeatVerbError::MetaValueInvalid)?;
        if let Some(send_ppm) = send_ppm {
            fee_requirements
                .prevalidate_rate(send_ppm)
                .map_err(|err| self.fee_policy_refused(&err))?;
        }
        let (client, config) = self.running_client_config().await?;
        let byo_guardians = self.is_byo_guardian(&config);
        // A JSON string field inside the meta object, matching Fedimint's own
        // `ClientConfig::meta` convention and what FLIP's reader expects.
        self.submit_meta_patch(
            &client,
            &config,
            expected_base,
            |fields| {
                if let Some(send_ppm) = send_ppm {
                    fee_requirements.apply_rate(
                        send_ppm,
                        min_fedi_fee_ppm,
                        fields,
                        byo_guardians,
                    )?;
                }
                fields.insert(key.0.clone(), serde_json::Value::String(value.0.clone()));
                Ok(())
            },
            "set_meta_field",
        )
        .await
    }

    /// Whether the ambassador brought this federation's guardians. The marker
    /// module comes from whichever seat led DKG, so this seat also asks whether
    /// its own operator gave it away: a guardian from the public pool keeps the
    /// ordinary floor.
    fn is_byo_guardian(&self, config: &ClientConfig) -> bool {
        self.facts.seat_grant.is_some() && has_byo_guardians(config)
    }

    fn fee_policy_refused(&self, err: &crate::guardian_fee::FeePolicyError) -> SeatVerbError {
        tracing::warn!(
            seat_id = %self.facts.seat_id,
            reason = %err,
            "refusing a guardian-fee change",
        );
        SeatVerbError::MetaValueInvalid
    }

    async fn register_gateway(&mut self, gateway_api: SafeUrl) -> Result<bool, SeatVerbError> {
        let client = self.running_client().await?;
        client
            .add_gateway(gateway_api)
            .await
            .map_err(SeatVerbError::child_needed)
    }

    async fn fedimint_stats(&mut self) -> Result<FedimintStats, SeatVerbError> {
        let (client, config) = self.running_client_config().await?;
        let lnv2_id = module_id(&config, &fedimint_lnv2_common::KIND)?;
        let walletv2_id = module_id(&config, &fedimint_walletv2_common::KIND)?;
        let balances_and_flows = async {
            tokio::try_join!(
                client.audit(),
                client.lnv2_volume_stats(lnv2_id),
                client.walletv2_volume_stats(walletv2_id)
            )
            .map_err(SeatVerbError::child_needed)
        };
        let ((audit, lnv2_volume, walletv2_volume), (active_wallets, history)) =
            tokio::try_join!(balances_and_flows, self.wallet_samples.report())?;
        let readings = GuardianReadings {
            audit,
            active_wallets,
            history,
            lnv2_volume,
            walletv2_volume,
        };
        fedimint_stats(&readings).map_err(SeatVerbError::internal)
    }

    /// Guarded read/merge/canonicalize/submit primitive for one FA field write.
    async fn submit_meta_patch(
        &mut self,
        client: &FedimintApi,
        config: &ClientConfig,
        expected_base: MetaConsensusBase,
        update: impl FnOnce(
            &mut BTreeMap<String, serde_json::Value>,
        ) -> Result<(), crate::guardian_fee::FeePolicyError>,
        operation: &'static str,
    ) -> Result<(), SeatVerbError> {
        let meta_id = meta_module_id(config).ok_or_else(|| {
            SeatVerbError::internal(anyhow!("federation config carries no meta module"))
        })?;
        let current = client
            .meta_get_consensus(meta_id, DEFAULT_META_KEY)
            .await
            .map_err(SeatVerbError::child_needed)?;
        if let Some(consensus) = &current {
            self.ensure_meta_object_size(consensus.value.as_slice(), operation)?;
        }
        let actual_base = MetaConsensusBase::from_consensus(
            current
                .as_ref()
                .map(|consensus| (consensus.revision, consensus.value.as_slice())),
        );
        if actual_base != expected_base {
            tracing::warn!(
                seat_id = %self.facts.seat_id,
                operation,
                "refusing a metadata mutation based on stale consensus",
            );
            return Err(SeatVerbError::MetaConsensusChanged);
        }
        let mut fields: BTreeMap<String, serde_json::Value> = match &current {
            Some(consensus) => {
                serde_json::from_slice(consensus.value.as_slice()).map_err(|err| {
                    SeatVerbError::internal(anyhow!(
                        "federation's consensus metadata is not a JSON object: {err}"
                    ))
                })?
            }
            None => BTreeMap::new(),
        };
        // Judge the change against the same consensus read the vote is built on.
        update(&mut fields).map_err(|err| self.fee_policy_refused(&err))?;
        // Canonicalize rather than merely serialize: guardians reach threshold
        // only on byte-identical submissions, so encoding cannot depend on the
        // input object's field order.
        let encoded = serde_json_canonicalizer::to_vec(&fields).map_err(|err| {
            SeatVerbError::internal(anyhow!("could not canonicalize consensus metadata: {err}"))
        })?;
        self.ensure_meta_object_size(&encoded, operation)?;

        self.submit_admitted_meta_target(client, meta_id, expected_base, encoded, operation)
            .await
    }

    /// Classify whether the live policy has the canonical shape implied by its
    /// live directory. This is reporting validation, not historical identity:
    /// detecting a threshold-replaced formation policy is a seat-lifecycle
    /// concern and is intentionally outside metadata maintenance.
    fn validate_live_guardian_fee_policy(
        &self,
        fields: &BTreeMap<String, serde_json::Value>,
        config: &ClientConfig,
        guardian_verification_fee_account: Option<&Account>,
    ) -> Result<bool, SeatVerbError> {
        let send_ppm = fields.get(crate::guardian_fee::SEND_PPM_META_KEY);
        let recipients = fields.get(crate::guardian_fee::REMITTANCE_ACCOUNT_META_KEY);
        let (Some(send_ppm), Some(recipients)) = (send_ppm, recipients) else {
            return Ok(send_ppm.is_none() && recipients.is_none());
        };
        let Some(send_ppm) = send_ppm
            .as_str()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return Ok(false);
        };
        let Some(recipients) = recipients.as_str() else {
            return Ok(false);
        };
        let Some(guardian_verification_fee_account) = guardian_verification_fee_account else {
            return Ok(false);
        };
        let federation = derive_federation_seats(config)?;
        let Some(directory_value) = fields
            .get(MG_SEAT_BINDINGS_META_FIELD_KEY)
            .and_then(serde_json::Value::as_str)
        else {
            return Ok(false);
        };
        let Ok(bindings) = MgSeatBindings::parse_canonical(directory_value)
            .and_then(|bindings| bindings.verify_for_federation(&federation))
        else {
            return Ok(false);
        };
        if let Some(minimum) = fields.get(FEDI_MIN_FEE_META_FIELD_KEY) {
            let valid = minimum
                .as_str()
                .and_then(|value| FediMinFee::parse_canonical(value).ok())
                .is_some_and(|minimum| {
                    crate::guardian_fee::validate_fedi_min_fee_account(
                        &minimum,
                        fields,
                        Some(guardian_verification_fee_account),
                    )
                    .is_ok()
                });
            if !valid {
                return Ok(false);
            }
        }
        let guardians = guardian_fee_bindings(&bindings);
        Ok(crate::guardian_fee::validate_live_fee_policy_split(
            send_ppm,
            recipients,
            &guardians,
            guardian_verification_fee_account,
        )
        .is_ok())
    }

    async fn submit_admitted_meta_target(
        &mut self,
        client: &FedimintApi,
        meta_id: ModuleInstanceId,
        expected_base: MetaConsensusBase,
        encoded: Vec<u8>,
        operation: &'static str,
    ) -> Result<(), SeatVerbError> {
        let target: MetaTargetDigest = {
            use sha2::Digest as _;
            sha2::Sha256::digest(&encoded).into()
        };
        match &self.meta_admission {
            // The pin names this exact live occurrence: only the admitted
            // target may be submitted or exactly replayed for it.
            Some((base, admitted)) if *base == expected_base => {
                if *admitted != target {
                    tracing::warn!(
                        seat_id = %self.facts.seat_id,
                        operation,
                        "refusing a conflicting whole-metadata target already admitted for this base",
                    );
                    return Err(SeatVerbError::MetaTargetConflict);
                }
            }
            // No pin, or a pin for a superseded occurrence. Callers pass the
            // freshly read current base and a superseded occurrence cannot
            // recur, so the old pin fences nothing and is replaced. Pin
            // before entering the fallible child RPC: an error response
            // cannot prove that the child did not accept the vote, so pinning
            // only after success would reopen the same-occurrence conflict
            // window on an ambiguous result.
            _ => {
                self.meta_admission = Some((expected_base, target));
            }
        }
        client
            .meta_submit(
                meta_id,
                DEFAULT_META_KEY,
                MetaValue::from(encoded.as_slice()),
            )
            .await
            .map_err(SeatVerbError::child_needed)?;
        Ok(())
    }

    fn ensure_meta_object_size(
        &self,
        value: &[u8],
        operation: &'static str,
    ) -> Result<(), SeatVerbError> {
        if value.len() > FEDERATION_METADATA_OBJECT_MAX_BYTES {
            tracing::warn!(
                seat_id = %self.facts.seat_id,
                operation,
                actual_bytes = value.len(),
                max_bytes = FEDERATION_METADATA_OBJECT_MAX_BYTES,
                "refusing an oversized whole consensus-metadata object",
            );
            return Err(SeatVerbError::MetaValueInvalid);
        }
        Ok(())
    }

    fn meta_field_error(&self, key_len: usize, err: MetaFieldError) -> SeatVerbError {
        match err {
            MetaFieldError::UnknownKey => {
                tracing::warn!(
                    seat_id = %self.facts.seat_id,
                    key_len,
                    "refusing a meta field with no compiled validator",
                );
                SeatVerbError::MetaKeyRefused
            }
            MetaFieldError::InvalidValue(reason) => {
                tracing::warn!(
                    seat_id = %self.facts.seat_id,
                    key_len,
                    %reason,
                    "refusing an invalid meta field value",
                );
                SeatVerbError::MetaValueInvalid
            }
        }
    }

    /// Read the consensus meta-map from our own guardian, never from config
    /// metadata or a joined federation wallet client. One read answers both
    /// facts; a policy that does not parse leaves the name readable.
    async fn guardian_fee_meta(
        &mut self,
        our_account_id: AccountId,
        guardian_verification_fee_account: Option<&Account>,
    ) -> Result<GuardianFeeMeta, SeatVerbError> {
        let (client, config) = self.running_client_config().await?;
        let (_, fields) = consensus_meta_fields(&client, &config).await?;
        let policy = self
            .validate_live_guardian_fee_policy(&fields, &config, guardian_verification_fee_account)
            .and_then(|live_policy_matches| {
                crate::guardian_fee::fee_policy_from_meta(
                    &fields,
                    our_account_id,
                    live_policy_matches,
                )
                .map_err(SeatVerbError::internal)
            })
            .map_err(anyhow::Error::new);
        Ok(GuardianFeeMeta {
            federation_name: crate::guardian_fee::federation_name_from_meta(
                &fields,
                &config.global.meta,
            ),
            policy,
        })
    }

    /// The seat's final client config, refusing the pre-consensus phases the
    /// same way [`Self::invite_code`] does: neither verb has an answer until
    /// DKG has produced the config they describe.
    async fn running_client_config(
        &mut self,
    ) -> Result<(FedimintApi, ClientConfig), SeatVerbError> {
        let client = self.running_client().await?;
        let config = client
            .client_config()
            .await
            .map_err(SeatVerbError::child_needed)?;
        Ok((client, config))
    }

    async fn running_client(&mut self) -> Result<FedimintApi, SeatVerbError> {
        self.state.borrow().reject_transfer_work()?;
        if self.state.borrow().formed_invite.is_none() {
            let status = self.state.borrow().unformed_status();
            return Err(SeatVerbError::WrongState { status });
        }
        match self.state.borrow().health.clone() {
            SeatHealth::Healthy => Ok(self.client()),
            SeatHealth::Unavailable | SeatHealth::Failed => Err(SeatVerbError::SeatUnavailable),
        }
    }

    /// Pure deterministic guardian-code construction.
    fn mint_setup_code(
        &self,
        federation_name: Option<&FederationName>,
    ) -> Result<GuardianCode, SeatVerbError> {
        let (federation_name, federation_size, enabled_modules) = match federation_name {
            Some(name) => (
                Some(name.0.clone()),
                Some(u32::from(self.facts.federation_size.0)),
                Some(formation_module_kinds(&self.facts)),
            ),
            None => (None, None, None),
        };
        let seat_id = self.facts.seat_id.to_string();
        let setup = PeerSetupCode {
            name: format!("fm-{}", &seat_id[..8]),
            endpoints: PeerEndpoints::Iroh {
                api_pk: iroh_base_035::PublicKey::from_bytes(
                    effective_iroh_api_key(&self.keys, self.ports)
                        .public()
                        .as_bytes(),
                )
                .expect("an Iroh public key has canonical bytes"),
                p2p_pk: iroh_base_035::SecretKey::from_bytes(&effective_iroh_p2p_key(
                    &self.keys, self.ports,
                ))
                .public(),
            },
            federation_name,
            disable_base_fees: None,
            enabled_modules,
            federation_size,
            network: self.process.bitcoin_network,
            fedimint_version: fedimint_core::version::DkgVersion::parse(
                fedi_decentralized_service_manifold_guardian::FEDIMINTD_VERSION_0_1,
            )
            .expect("FEDIMINTD_VERSION_0_1 is valid SemVer"),
        };
        Ok(GuardianCode(base32::encode_prefixed(
            FEDIMINT_PREFIX,
            &setup,
        )))
    }
}

/// The module kinds a federation this seat leads is formed with: the Manifold
/// v2 set, plus Fedi's `fedi-social` module when the seat was redeemed from a
/// SeatGrant ([SPEC-seat-grant](../../specs/SPEC-seat-grant.md#modules)).
/// The local formation harness can instead form one with Fedimint's v1 mint,
/// Lightning, and wallet modules, as a payment federation the MG joins may
/// have, while the file `MG_E2E_LEGACY_MODULES` names exists.
fn formation_module_kinds(facts: &SeatFacts) -> BTreeSet<ModuleKind> {
    let legacy = std::env::var_os("MG_E2E_LOCAL_IROH").is_some()
        && std::env::var_os("MG_E2E_LEGACY_MODULES")
            .is_some_and(|marker| std::path::Path::new(&marker).is_file());
    let base: &[&str] = if legacy {
        &["ln", "meta", "mint", "multi_sig_stability_pool", "wallet"]
    } else {
        &[
            "lnv2",
            "meta",
            "mintv2",
            "multi_sig_stability_pool",
            "walletv2",
        ]
    };
    base.iter()
        .copied()
        .chain(facts.seat_grant.is_some().then_some("fedi-social"))
        .map(ModuleKind::clone_from_str)
        .collect()
}

/// Return each authenticated guardian account from the verified directory.
fn guardian_fee_bindings(bindings: &[VerifiedSeatBinding]) -> Vec<Account> {
    bindings
        .iter()
        .map(|binding| binding.guardian_fee_account.clone())
        .collect()
}

/// This guardian's own peer id, from the invite code its own fedimintd hands
/// out.
///
/// The invite code is the only trustworthy source: `ServerConfig::get_invite_code`
/// builds the code around `self.local.identity`, so the code a guardian's own
/// fedimintd hands out names *that* guardian's peer. There is no consensus
/// endpoint for a guardian's own id, and matching on the display name would
/// bind the answer to a value the operator chose rather than one consensus
/// enforces.
async fn own_peer_id(client: &FedimintApi) -> Result<PeerId, SeatVerbError> {
    let code = client
        .invite_code()
        .await
        .map_err(SeatVerbError::child_needed)?;
    Ok(protocol_peer_id(
        FedimintInviteCode::from_str(&code)
            .map_err(|err| {
                SeatVerbError::internal(anyhow!(
                    "fedimintd returned an unparsable invite code: {err}"
                ))
            })?
            .peer(),
    ))
}

/// Derive the shared federation facts from a seat's own final config.
///
/// A failure here is an internal error rather than a policy answer: the config
/// came from this seat's own running fedimintd, so a config the shared
/// derivation cannot read means the daemon and its child disagree about what
/// a federation is, not that the caller asked for something invalid.
fn derive_federation_seats(config: &ClientConfig) -> Result<FederationSeats, SeatVerbError> {
    federation_seats(config).map_err(|err| {
        SeatVerbError::internal(anyhow!("seat's own federation config is unusable: {err}"))
    })
}

fn module_id(config: &ClientConfig, kind: &ModuleKind) -> Result<ModuleInstanceId, SeatVerbError> {
    config
        .modules
        .iter()
        .find(|(_, module)| &module.kind == kind)
        .map(|(instance_id, _)| *instance_id)
        .ok_or_else(|| {
            SeatVerbError::internal(anyhow!("federation config carries no {kind} module"))
        })
}

/// The instance id of the federation's `meta` module, if it has one.
///
/// `fedimintd` attaches the meta module by default and the daemon never sets
/// `FM_DISABLE_META_MODULE`, so an MG-formed federation always has one; a
/// federation formed elsewhere might not.
fn meta_module_id(config: &ClientConfig) -> Option<ModuleInstanceId> {
    config
        .modules
        .iter()
        .find(|(_, module)| module.kind == fedimint_meta_common::KIND)
        .map(|(instance_id, _)| *instance_id)
}

/// Read the consensus meta-map through this guardian's own meta module.
/// The read verb calls this directly; the guarded patch primitive and the
/// unguarded fee verb carry their own locate/parse sequence.
async fn consensus_meta_fields(
    client: &FedimintApi,
    config: &ClientConfig,
) -> Result<(ModuleInstanceId, BTreeMap<String, serde_json::Value>), SeatVerbError> {
    let meta_id = meta_module_id(config).ok_or_else(|| {
        SeatVerbError::internal(anyhow!("federation config carries no meta module"))
    })?;
    let current = client
        .meta_get_consensus(meta_id, DEFAULT_META_KEY)
        .await
        .map_err(SeatVerbError::child_needed)?;
    let fields = match current {
        Some(consensus) => serde_json::from_slice(consensus.value.as_slice()).map_err(|err| {
            SeatVerbError::internal(anyhow!(
                "federation's consensus metadata is not a JSON object: {err}"
            ))
        })?,
        None => BTreeMap::new(),
    };
    Ok((meta_id, fields))
}
