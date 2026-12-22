//! FA client errors.

/// FA client result.
pub type FaResult<T> = Result<T, FaError>;

/// A runtime capability not yet connected to the engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Registry discovery and trust-material refresh.
    Registry,
    /// MG RPC transport.
    #[serde(rename = "fleet_manager_transport")]
    ManifoldGuardianTransport,
    /// Consumer wallet payment.
    Payments,
    /// FLIP RPC and independent completion verification.
    Liquidity,
    /// Post-formation guardian fee metadata arrangement.
    FeeArrangement,
}

/// Typed reason the active formation is past its value-safe abandon window.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AbandonUnavailableReason {
    /// The wallet output-generation call was durably armed. The tombstone
    /// survives quote or authorization replacement, and teardown now requires
    /// exact payment recovery.
    PaymentOutputsStarted,
    /// DKG finished; the saved invite and guardian state must be retained.
    DkgComplete,
}

impl std::fmt::Display for AbandonUnavailableReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::PaymentOutputsStarted => {
                "payment output generation started; exact recovery must finish before teardown"
            }
            Self::DkgComplete => "federation key generation is complete",
        })
    }
}

/// Typed reason a Pay-and-create attempt must return to fresh user approval.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionReauthorizationReason {
    /// The advertisement preview's five-minute approval window elapsed.
    PreviewExpired,
    /// The consumer's limit is below the advertisement estimate it displayed.
    AdvertisementEstimateExceedsLimit,
    /// A selected MG no longer advertises compatible live availability.
    #[serde(rename = "selected_fman_unavailable")]
    SelectedMgUnavailable,
    /// The exact signed quote total exceeds the approved spending limit.
    QuoteTotalExceedsLimit,
    /// An exact quote changed before output generation could begin.
    QuoteTermsChanged,
    /// The explicitly selected payer is no longer admitted and ready.
    SelectedPayerUnavailable,
    /// The selected live offer requires payment, but this Pay-and-create
    /// attempt deliberately supplied no payer.
    PaymentFederationRequired,
    /// The selected payer cannot cover the exact quote aggregate plus wallet
    /// fees and required reserve without starting output generation.
    SelectedPayerInsufficientFunds,
    /// The active verifier profile differs from the one that admitted the
    /// approved guardian set.
    VerifierEnvironmentChanged,
}

impl std::fmt::Display for SelectionReauthorizationReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::PreviewExpired => "the verified selection preview expired",
            Self::AdvertisementEstimateExceedsLimit => {
                "the approved limit is below the displayed advertisement estimate"
            }
            Self::SelectedMgUnavailable => {
                "a selected Manifold Guardian is no longer available under the approved offer"
            }
            Self::QuoteTotalExceedsLimit => {
                "the exact setup quote total exceeds the approved limit"
            }
            Self::QuoteTermsChanged => {
                "an exact setup quote changed before payment output generation"
            }
            Self::SelectedPayerUnavailable => {
                "the selected payment federation is no longer admitted and ready"
            }
            Self::PaymentFederationRequired => {
                "a selected Manifold Guardian requires a payment federation"
            }
            Self::SelectedPayerInsufficientFunds => {
                "the selected payment federation cannot fund the exact aggregate and fees"
            }
            Self::VerifierEnvironmentChanged => {
                "the PeerBadge verifier environment changed since guardian approval"
            }
        })
    }
}

/// Why one guardian code cannot give a seat, grouped by what the FA can do
/// about it ([SPEC-seat-grant](../../mg/specs/SPEC-seat-grant.md)).
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize, thiserror::Error,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SeatGrantError {
    /// The guardian did not answer. Try again later.
    #[error("the guardian could not be reached")]
    Unreachable,
    /// The code itself cannot be used. Ask the operator for a new one.
    #[error("the guardian code cannot be used: {reason}")]
    NewCodeRequired {
        /// What is wrong with the code, for display only: the FA's action is
        /// the same for every reason.
        reason: NewCodeReason,
    },
    /// The guardian has no free seat. Its operator must make room first.
    #[error("the guardian has no free seat")]
    NoFreeSeats,
    /// Another code in the list is for the same guardian. Remove one; a
    /// guardian holds one seat of a federation.
    #[error("guardian code {index} is for the same guardian")]
    AlreadyAdded {
        /// Position of the first code for this guardian.
        index: u16,
    },
    /// The code is for a guardian that hosts, or once hosted, a guardian of
    /// the federation a replacement is for. A guardian cannot take a second
    /// seat of one federation: ask another operator for a code.
    #[error("the guardian already hosts or hosted a guardian of this federation")]
    AlreadyInFederation,
    /// The guardian's software cannot serve this formation, or it runs
    /// another Fedimint release line than the other guardians. Its operator
    /// must update it.
    #[error("the guardian's software cannot serve this federation")]
    GuardianIncompatible,
}

/// Why a guardian code needs replacing by a new one from its operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NewCodeReason {
    /// The code was already used, revoked, or issued before the guardian was
    /// restored. The MG does not say which, by design.
    Unusable,
    /// The text is not a guardian code, or its signature does not match the
    /// guardian it names.
    Invalid,
    /// The code is for another Manifold environment than this app's.
    WrongEnvironment,
}

impl std::fmt::Display for NewCodeReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Unusable => "already used or revoked",
            Self::Invalid => "not a valid guardian code",
            Self::WrongEnvironment => "for another environment",
        })
    }
}

impl SeatGrantError {
    /// Classify an MG failure while previewing a code or redeeming its seat.
    pub(crate) fn from_mg_failure(failure: &MgFailure) -> Self {
        match &failure.cause {
            MgCause::SeatGrantUnusable => Self::NewCodeRequired {
                reason: NewCodeReason::Unusable,
            },
            // A quote refused as unauthorized names the grant: this MG did
            // not sign it, so the code's key and node name different MGs.
            MgCause::Unauthorized if failure.operation == MgOperation::GetQuote => {
                Self::NewCodeRequired {
                    reason: NewCodeReason::Invalid,
                }
            }
            MgCause::CapacityExhausted => Self::NoFreeSeats,
            // An MG from before grants, one on another release line, or one
            // that answers outside the protocol.
            MgCause::UnsupportedVersion
            | MgCause::UnsupportedFederationSize
            | MgCause::UnsupportedVerb
            | MgCause::PlanNotOffered
            | MgCause::InvalidPayment
            | MgCause::InvalidResponse => Self::GuardianIncompatible,
            _ => Self::Unreachable,
        }
    }
}

/// One guardian code that cannot give a seat, by its position in the list.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct SeatGrantFailure {
    /// Position of the code in the list the FA supplied.
    pub index: u16,
    pub error: SeatGrantError,
}

/// What a Manifold Guardian does in a guardian transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardianTransferRole {
    /// The MG the FA would buy the new seat on.
    Destination,
    /// The MG that hosts the moved guardian.
    Source,
    /// The MG of a guardian that stays, which votes on the move.
    Guardian {
        /// The guardian's seat index.
        seat_index: u16,
    },
}

/// A Manifold Guardian that cannot take part in a guardian transfer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnsupportedTransferMg {
    /// What the MG does in the transfer.
    pub role: GuardianTransferRole,
    /// The MG's identity.
    pub mg_id: nostr_sdk::PublicKey,
}

/// Stable progress-facing error category.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FaErrorCode {
    /// Consumer intent failed validation.
    InvalidIntent,
    /// Formation run options failed validation.
    InvalidOptions,
    /// Durable state could not be read or written.
    Storage,
    /// The consumer-provided identity could not be used.
    Identity,
    /// Another driver is already active.
    Busy,
    /// No active formation exists.
    NoActiveFormation,
    /// The active formation can no longer be abandoned value-safely.
    AbandonUnavailable,
    /// A registry relay operation failed.
    Registry,
    /// Verified seat selection or its advertised estimate failed.
    Selection,
    /// A fresh preview or explicit approval is required before payment.
    SelectionReauthorizationRequired,
    /// A later-stage capability is unavailable.
    CapabilityUnavailable,
    /// Manifold Guardian inputs, responses, or published formation metadata were invalid.
    #[serde(rename = "invalid_fleet_managers")]
    InvalidManifoldGuardians,
    /// A Manifold Guardian request failed, or a local verdict rejected a seat.
    #[serde(rename = "fleet_manager")]
    ManifoldGuardian,
    /// Consumer payment or refund settlement failed.
    Payment,
    /// FLIP discovery, trust admission, request, or recovery failed.
    Liquidity,
    /// A maintenance verb was attempted outside the formed lifecycle state.
    MaintenanceWrongState,
    /// A guardian terminally rejected an otherwise valid maintenance request.
    MaintenanceRejected,
    /// The federation's complete consensus metadata object exceeded policy.
    MaintenanceConsensusTooLarge,
    /// The federation's consensus metadata was not a usable JSON object.
    MaintenanceConsensusInvalid,
    /// Maintenance could not reach consensus before the caller's deadline.
    MaintenanceConvergence,
    /// An operation, including formation or selection preview, missed its
    /// caller-visible deadline.
    Timeout,
    /// One or more guardian codes cannot give a seat.
    SeatGrants,
}

/// Whether an unchanged formation should resume without a user command.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureDisposition {
    /// A later attempt can succeed without new authorization or state repair.
    Retryable,
    /// Stop automatic retries until an explicit command or a fresh launch.
    ///
    /// This does not authorize abandonment and does not mean funds are lost.
    Terminal,
}

/// Runtime-only formation failure. Durable recovery remains the source of truth
/// and a fresh launch rechecks it rather than persisting a failure verdict.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct FormationFailure {
    /// Stable progress-facing category.
    pub code: FaErrorCode,
    /// Manifold-owned automatic retry policy.
    pub disposition: FailureDisposition,
}

impl From<&FaError> for FormationFailure {
    fn from(error: &FaError) -> Self {
        Self {
            code: error.code(),
            disposition: error.disposition(),
        }
    }
}

/// A failure produced by one identity-bound Manifold Guardian operation.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("MG {mg} {operation}: {cause}")]
pub struct MgFailure {
    pub mg: secp256k1::XOnlyPublicKey,
    pub operation: MgOperation,
    pub cause: MgCause,
}

/// Closed request names; never supplied by a remote peer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MgOperation {
    Connect,
    GetAvailability,
    GetQuote,
    CreateSeat,
    GetDkgCode,
    StartDkg,
    RestartDkg,
    GetStatus,
    GetInviteCode,
    GetPeerAttestation,
    ProposeFormationMeta,
    WaitForRunning,
    PullSeat,
    RemoveSeat,
    GetVersion,
}
impl MgOperation {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::GetAvailability => "get_availability",
            Self::GetQuote => "get_quote",
            Self::CreateSeat => "create_seat",
            Self::GetDkgCode => "get_dkg_code",
            Self::StartDkg => "start_dkg",
            Self::RestartDkg => "restart_dkg",
            Self::GetStatus => "get_status",
            Self::GetInviteCode => "get_invite_code",
            Self::GetPeerAttestation => "get_peer_attestation",
            Self::ProposeFormationMeta => "propose_formation_meta",
            Self::WaitForRunning => "wait_for_running",
            Self::PullSeat => "pull_seat",
            Self::RemoveSeat => "remove_seat",
            Self::GetVersion => "get_version",
        }
    }
}
impl std::fmt::Display for MgOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Request causes, independent of the formation policy that handles them.
/// Remote free text is deliberately absent.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum MgCause {
    #[error("timeout")]
    Timeout,
    #[error("transport")]
    Transport,
    #[error("invalid_response")]
    InvalidResponse,
    #[error("not_accepting_seats")]
    NotAcceptingSeats,
    #[error("offer_changed")]
    OfferChanged,
    #[error("not_running")]
    NotRunning,
    #[error("plan_not_offered")]
    PlanNotOffered,
    #[error("payment_federation_not_accepted")]
    PaymentFederationNotAccepted,
    #[error("payment_federation_unavailable")]
    PaymentFederationUnavailable,
    #[error("invalid_payment")]
    InvalidPayment,
    #[error("capacity_exhausted")]
    CapacityExhausted,
    #[error("unknown_seat")]
    UnknownSeat,
    #[error("unsupported_version")]
    UnsupportedVersion,
    #[error("unsupported_federation_size")]
    UnsupportedFederationSize,
    #[error("unauthorized")]
    Unauthorized,
    #[error("seat_unavailable")]
    SeatUnavailable,
    #[error("federation_is_running")]
    FederationIsRunning,
    #[error("invalid_dkg_input")]
    InvalidDkgInput,
    #[error("meta_key_refused")]
    MetaKeyRefused,
    #[error("meta_value_invalid")]
    MetaValueInvalid,
    #[error("guardian_verification_fee_account_unavailable")]
    GuardianVerificationFeeAccountUnavailable,
    #[error("guardian_verification_fee_account_mismatch")]
    GuardianVerificationFeeAccountMismatch,
    #[error("meta_consensus_changed")]
    MetaConsensusChanged,
    #[error("formation_meta_already_published")]
    FormationMetaAlreadyPublished,
    #[error("meta_target_conflict")]
    MetaTargetConflict,
    #[error("invalid_gateway_api_url")]
    InvalidGatewayApiUrl,
    #[error("seat_transfer_grant_mismatch")]
    SeatTransferGrantMismatch,
    #[error("federation_already_hosted")]
    FederationAlreadyHosted,
    /// The guardian code was already used or revoked; the FA asks its
    /// operator for a new one (SPEC-seat-grant).
    #[error("seat_grant_unusable")]
    SeatGrantUnusable,
    #[error("unsupported_verb")]
    UnsupportedVerb,
    #[error("other")]
    Other,
    #[error("wrong_state: {0}")]
    WrongState(fedi_decentralized_service_manifold_guardian::ServiceStatus),
    #[error("terminal_status: {0}")]
    TerminalStatus(fedi_decentralized_service_manifold_guardian::ServiceStatus),
}

impl From<fedi_decentralized_service_manifold_guardian::ManifoldGuardianError> for MgCause {
    fn from(error: fedi_decentralized_service_manifold_guardian::ManifoldGuardianError) -> Self {
        use fedi_decentralized_service_manifold_guardian::ManifoldGuardianError as E;
        match error {
            E::PlanNotOffered => Self::PlanNotOffered,
            E::PaymentFederationNotAccepted => Self::PaymentFederationNotAccepted,
            E::PaymentFederationUnavailable => Self::PaymentFederationUnavailable,
            E::InvalidPayment => Self::InvalidPayment,
            E::CapacityExhausted => Self::CapacityExhausted,
            E::UnknownSeat => Self::UnknownSeat,
            E::UnsupportedVersion => Self::UnsupportedVersion,
            E::UnsupportedFederationSize => Self::UnsupportedFederationSize,
            E::Unauthorized => Self::Unauthorized,
            // Only a transfer source answers these, and only to its
            // destination MG; for an FA they are a retryable unavailable seat.
            E::SeatUnavailable | E::AwaitingSessionEnd | E::AwaitingBackup => Self::SeatUnavailable,
            E::FederationIsRunning => Self::FederationIsRunning,
            E::MetaKeyRefused => Self::MetaKeyRefused,
            E::MetaValueInvalid => Self::MetaValueInvalid,
            E::GuardianVerificationFeeAccountUnavailable => {
                Self::GuardianVerificationFeeAccountUnavailable
            }
            E::GuardianVerificationFeeAccountMismatch => {
                Self::GuardianVerificationFeeAccountMismatch
            }
            E::MetaConsensusChanged => Self::MetaConsensusChanged,
            E::FormationMetaAlreadyPublished => Self::FormationMetaAlreadyPublished,
            E::MetaTargetConflict => Self::MetaTargetConflict,
            E::InvalidGatewayApiUrl => Self::InvalidGatewayApiUrl,
            E::SeatTransferGrantMismatch => Self::SeatTransferGrantMismatch,
            E::FederationAlreadyHosted => Self::FederationAlreadyHosted,
            E::SeatGrantUnusable => Self::SeatGrantUnusable,
            E::WrongState { status } => Self::WrongState(status),
            E::InvalidDkgInput(_) => Self::InvalidDkgInput,
            E::UnsupportedVerb { .. } => Self::UnsupportedVerb,
            E::Other(_) => Self::Other,
        }
    }
}

/// Error returned by FA client operations.
#[derive(Debug, thiserror::Error)]
pub enum FaError {
    #[error(transparent)]
    Mg(#[from] MgFailure),
    /// Consumer intent failed validation.
    #[error("invalid formation intent: {0}")]
    InvalidIntent(String),
    /// Formation run options failed validation.
    #[error(transparent)]
    InvalidOptions(#[from] crate::InvalidFormationRunOptions),
    /// Durable state could not be read or written.
    #[error("FA storage failure: {0}")]
    Storage(String),
    /// Durable or in-memory recovery facts violate an engine invariant.
    /// Retrying unchanged facts cannot repair them; this is not database I/O.
    #[error("FA storage invariant failure: {0}")]
    StorageInvariant(String),
    /// The consumer-provided identity could not be used.
    #[error("FA identity failure: {0}")]
    Identity(String),
    /// Another driver is already active.
    #[error("formation operation already running")]
    Busy,
    /// No active formation exists.
    #[error("no active formation")]
    NoActiveFormation,
    /// The active formation is past its value-safe abandon window: wallet
    /// output generation was durably armed or the federation already formed.
    /// Commercial authorization alone does not close the window.
    #[error("formation cannot be abandoned: {0}")]
    AbandonUnavailable(AbandonUnavailableReason),
    /// A registry relay operation failed.
    #[error("FA registry failure: {0}")]
    Registry(String),
    /// A verified selection could not be represented safely (for example,
    /// because its aggregate estimate or validity deadline overflowed).
    #[error("FA selection failure: {0}")]
    Selection(String),
    /// The selection walk could not verified-fill the requested seat count.
    ///
    /// Initial public preview maps its absolute deadline to
    /// [`Self::SelectionPreviewTimeout`]. Lower-level and replacement walks can
    /// also produce this shortfall when their pool or walk deadline is
    /// exhausted.
    #[error(
        "selected only {selected} of {requested} MG seats ({seen} advertisements seen, \
         {eligible} eligible)"
    )]
    InsufficientMgSeats {
        /// Requested federation size.
        requested: u16,
        /// Seats the walk verified-filled before running out.
        selected: u16,
        /// Total advertisements the bounded enumeration observed.
        seen: usize,
        /// Statically admitted, currently eligible candidates.
        eligible: usize,
    },
    /// Selection preview did not complete strictly before its configured
    /// absolute deadline; expiry wins simultaneous readiness.
    #[error("MG selection preview timed out")]
    SelectionPreviewTimeout,
    /// The selected seats' advertised setup-price estimate cannot be
    /// represented in millisatoshis.
    #[error("aggregate advertised MG setup-price estimate overflowed")]
    SelectionEstimateOverflow,
    /// The preview, selected set, exact price, or payer changed before the
    /// wallet output-generation boundary.
    #[error("fresh selection authorization required: {reason}")]
    SelectionReauthorizationRequired {
        reason: SelectionReauthorizationReason,
        failure: Option<MgFailure>,
    },
    /// A later-stage capability is unavailable.
    #[error("FA capability unavailable: {0:?}")]
    CapabilityUnavailable(Capability),
    /// A guardian set failed local validation.
    #[error("invalid Manifold Guardian set: {0}")]
    InvalidManifoldGuardians(String),
    /// A local verdict about a seat; no remote request is attributed.
    #[error("Manifold Guardian {index} failure: {message}")]
    ManifoldGuardian { index: u16, message: String },
    /// Consumer wallet operation failed.
    #[error("FA payment failure: {0}")]
    Payment(String),
    /// Post-formation FLIP operation failed without exposing private payloads.
    #[error("FA liquidity failure: {0}")]
    Liquidity(String),
    /// A non-terminal liquidity operation already covers this federation.
    /// Providers hold at most one allocation per federation, so minting a
    /// second live request identity risks double-accepted liquidity; resume
    /// the named operation instead.
    /// [`crate::FaClient::current_liquidity_operation`] returns its snapshot
    /// without paging.
    #[error(
        "liquidity operation {} for this federation is still live; fetch it with \
         current_liquidity_operation and resume it instead of starting a new request",
        .operation_id.0
    )]
    LiquidityOperationExists {
        /// Semantic id of the live operation to resume.
        operation_id: crate::LiquidityOperationId,
    },
    /// The setup-payment policy this FA holds does not let MGs start a
    /// guardian transfer, so the FA does not buy a seat for one. Fedi turns
    /// transfer on by republishing the policy.
    #[error("the setup-payment policy does not enable guardian transfer")]
    GuardianTransferDisabled,
    /// The transfer cannot run on these Manifold Guardians, so the FA does
    /// not buy a seat. Either the destination or the source is below the MG
    /// API version with the guardian transfer this client drives, or fewer
    /// staying guardians reach it than the move's binding vote needs. An MG
    /// from before `GetVersion` is below every API version. An old MG needs
    /// an upgrade first.
    #[error(
        "guardian transfer unsupported: Manifold Guardians below the API version: {unsupported:?}; \
         {voters} guardians that can vote the move, {threshold} needed"
    )]
    GuardianTransferUnsupported {
        /// Every MG that answered without support, the destination first,
        /// then in seat order.
        unsupported: Vec<UnsupportedTransferMg>,
        /// Guardians that would vote the move's binding and reach the API
        /// version: the destination, in the source's place, and each
        /// staying guardian that answered with support.
        voters: u16,
        /// The federation's consensus threshold, which the vote needs.
        threshold: u16,
    },
    /// A post-formation maintenance verb was attempted in another phase.
    #[error("federation maintenance requires formed state, found {phase:?}")]
    MaintenanceWrongState {
        /// Durable phase observed before any maintenance network effect.
        phase: crate::FormationPhase,
    },
    /// A post-formation maintenance verb was attempted before this run
    /// checked the formed federation against consensus. A resume does that.
    #[error("federation maintenance requires a reconciled formed federation")]
    MaintenanceUnsynced,
    /// One guardian returned a terminal typed refusal for this maintenance
    /// request. Retryable unavailability and stale-base responses never use
    /// this variant.
    #[error("Manifold Guardian {index} terminally rejected federation maintenance: {reason}")]
    MaintenanceRejected {
        /// Stable federation seat index.
        index: u16,
        /// Exact typed MG protocol refusal.
        reason: fedi_decentralized_service_manifold_guardian::ManifoldGuardianError,
    },
    /// Too many guardians explicitly refused the metadata key to reach consensus.
    #[error(
        "not enough guardians support this setting yet; try again after more guardians upgrade"
    )]
    MaintenanceUnsupported {
        /// Seats that explicitly refused the key; unavailable seats are not included.
        unsupported: Vec<u16>,
        /// Number of guardian votes needed for adoption.
        required: usize,
    },
    /// Fedi published another minimum fee after the ambassador reviewed one.
    /// Nothing was sent to the guardians.
    #[error(
        "Fedi's minimum fee changed since it was reviewed: {reviewed_ppm:?} ppm, now {published_ppm:?} ppm"
    )]
    GuardianFeeMinimumChanged {
        /// The minimum the ambassador saw, if any.
        reviewed_ppm: Option<u64>,
        /// The minimum published now, if any.
        published_ppm: Option<u64>,
    },
    /// A real consensus read returned a metadata object too large to hash,
    /// parse, clone, or fan out under Manifold's bounded maintenance policy.
    #[error(
        "federation consensus metadata is {actual_bytes} bytes; maintenance permits at most \
         {max_bytes} bytes"
    )]
    MaintenanceConsensusTooLarge {
        /// Raw object length returned by the consensus reader.
        actual_bytes: usize,
        /// Shared FA/MG whole-object ceiling.
        max_bytes: usize,
    },
    /// A real consensus read returned metadata that cannot support a typed
    /// field update.
    #[error("federation consensus metadata is invalid: {reason}")]
    MaintenanceConsensusInvalid {
        /// Sanitized structural reason; never includes raw metadata bytes.
        reason: String,
    },
    /// The bounded maintenance run ended without fresh consensus readback.
    #[error(
        "could not confirm the change; it may still take effect; retry to check; \
         unresolved guardians: {unresolved:?}; \
         last guardian errors: {guardian_errors:?}; last consensus error: {consensus_error:?}"
    )]
    MaintenanceConvergence {
        /// Seats that never acknowledged the current consensus-base mutation.
        unresolved: Vec<u16>,
        /// Last sanitized retryable transport/service failure per unresolved seat.
        guardian_errors: Vec<(u16, String)>,
        /// Last sanitized consumer consensus-read failure, when one occurred.
        consensus_error: Option<String>,
    },
    /// No guardian answered a federation stats request.
    #[error(
        "no guardian reported federation stats; without the verb: {unsupported:?}; \
         failed: {failed:?}"
    )]
    FederationStatsUnavailable {
        /// Guardians whose MG predates the verb. When `failed` is empty, stats
        /// arrive only once guardians update.
        unsupported: Vec<u16>,
        /// Sanitized failure per guardian that could not answer now.
        failed: Vec<(u16, String)>,
    },
    /// Formation polling reached its deadline.
    #[error("formation timed out while {0}")]
    Timeout(String),
    /// Guardian codes that cannot give a seat, each with what the FA can do
    /// about it. Before a code-based formation is saved, every failing code
    /// is listed and nothing was saved; during one, the failing seat's code.
    #[error("guardian codes cannot be used: {failures:?}")]
    SeatGrants { failures: Vec<SeatGrantFailure> },
}

impl FaError {
    /// Classify automatic retries at the source, without parsing error text.
    /// Unknown transport, wallet and storage failures remain retryable.
    #[must_use]
    pub fn disposition(&self) -> FailureDisposition {
        match self {
            Self::Mg(failure) => match failure.cause {
                MgCause::InvalidResponse
                | MgCause::FormationMetaAlreadyPublished
                | MgCause::OfferChanged
                | MgCause::SeatGrantUnusable
                | MgCause::TerminalStatus(_) => FailureDisposition::Terminal,
                _ => FailureDisposition::Retryable,
            },
            Self::SeatGrants { failures } => {
                if failures
                    .iter()
                    .all(|failure| failure.error == SeatGrantError::Unreachable)
                {
                    FailureDisposition::Retryable
                } else {
                    FailureDisposition::Terminal
                }
            }
            Self::Storage(_)
            | Self::Busy
            | Self::Registry(_)
            | Self::ManifoldGuardian { .. }
            | Self::Payment(_)
            | Self::Liquidity(_)
            | Self::MaintenanceConvergence { .. }
            | Self::FederationStatsUnavailable { .. }
            | Self::Timeout(_) => FailureDisposition::Retryable,
            Self::InvalidIntent(_)
            | Self::InvalidOptions(_)
            | Self::StorageInvariant(_)
            | Self::Identity(_)
            | Self::NoActiveFormation
            | Self::AbandonUnavailable(_)
            | Self::Selection(_)
            | Self::InsufficientMgSeats { .. }
            | Self::SelectionPreviewTimeout
            | Self::SelectionEstimateOverflow
            | Self::SelectionReauthorizationRequired { .. }
            | Self::CapabilityUnavailable(_)
            | Self::GuardianTransferDisabled
            | Self::GuardianTransferUnsupported { .. }
            | Self::InvalidManifoldGuardians(_)
            | Self::LiquidityOperationExists { .. }
            | Self::MaintenanceWrongState { .. }
            | Self::MaintenanceUnsynced
            | Self::MaintenanceRejected { .. }
            | Self::MaintenanceUnsupported { .. }
            | Self::GuardianFeeMinimumChanged { .. }
            | Self::MaintenanceConsensusTooLarge { .. }
            | Self::MaintenanceConsensusInvalid { .. } => FailureDisposition::Terminal,
        }
    }

    /// Return the stable error category used by progress surfaces.
    #[must_use]
    pub fn code(&self) -> FaErrorCode {
        match self {
            Self::Mg(failure) => match failure.cause {
                MgCause::Timeout => FaErrorCode::Timeout,
                MgCause::InvalidResponse | MgCause::FormationMetaAlreadyPublished => {
                    FaErrorCode::InvalidManifoldGuardians
                }
                _ => FaErrorCode::ManifoldGuardian,
            },
            Self::InvalidIntent(_) | Self::GuardianFeeMinimumChanged { .. } => {
                FaErrorCode::InvalidIntent
            }
            Self::InvalidOptions(_) => FaErrorCode::InvalidOptions,
            Self::Storage(_) | Self::StorageInvariant(_) => FaErrorCode::Storage,
            Self::Identity(_) => FaErrorCode::Identity,
            Self::Busy => FaErrorCode::Busy,
            Self::NoActiveFormation => FaErrorCode::NoActiveFormation,
            Self::AbandonUnavailable(_) => FaErrorCode::AbandonUnavailable,
            Self::Registry(_) => FaErrorCode::Registry,
            Self::Selection(_)
            | Self::InsufficientMgSeats { .. }
            | Self::SelectionEstimateOverflow => FaErrorCode::Selection,
            Self::SelectionPreviewTimeout => FaErrorCode::Timeout,
            Self::SelectionReauthorizationRequired { .. } => {
                FaErrorCode::SelectionReauthorizationRequired
            }
            // An existing category, so consumers need no new code; the Rust
            // variant tells the two apart.
            Self::CapabilityUnavailable(_)
            | Self::GuardianTransferDisabled
            | Self::GuardianTransferUnsupported { .. } => FaErrorCode::CapabilityUnavailable,
            Self::InvalidManifoldGuardians(_) => FaErrorCode::InvalidManifoldGuardians,
            Self::ManifoldGuardian { .. } | Self::FederationStatsUnavailable { .. } => {
                FaErrorCode::ManifoldGuardian
            }
            Self::Payment(_) => FaErrorCode::Payment,
            Self::Liquidity(_) | Self::LiquidityOperationExists { .. } => FaErrorCode::Liquidity,
            Self::MaintenanceWrongState { .. } | Self::MaintenanceUnsynced => {
                FaErrorCode::MaintenanceWrongState
            }
            // Keep the serialized category stable; callers can distinguish
            // unsupported metadata through the public Rust error variant.
            Self::MaintenanceRejected { .. } | Self::MaintenanceUnsupported { .. } => {
                FaErrorCode::MaintenanceRejected
            }
            Self::MaintenanceConsensusTooLarge { .. } => FaErrorCode::MaintenanceConsensusTooLarge,
            Self::MaintenanceConsensusInvalid { .. } => FaErrorCode::MaintenanceConsensusInvalid,
            Self::MaintenanceConvergence { .. } => FaErrorCode::MaintenanceConvergence,
            Self::Timeout(_) => FaErrorCode::Timeout,
            Self::SeatGrants { .. } => FaErrorCode::SeatGrants,
        }
    }
}
