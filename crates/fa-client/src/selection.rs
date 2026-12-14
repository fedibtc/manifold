//! Randomized MG seat selection with lazy PeerBadge verification.
//!
//! Selection reduces discovery's statically admitted candidate pool to a
//! verified seat set for one formation intent: it draws candidates at random
//! among those that keep the set within a price budget and a per-issuer seat
//! cap, so federations formed close together get different guardians.
//! The expensive relay-backed PeerBadge verification runs *inside* this
//! walk, in selection order, so only candidates the walk actually reaches
//! cost verifier round trips; a candidate whose badge fails to verify, to
//! bind to the advertisement author, or to match its claimed issuer is
//! dropped with a typed rejection and the walk continues. Verified authors
//! that advertise a service key already owned by a selected seat are likewise
//! rejected, so one commitment-signing authority cannot occupy multiple
//! seats. When the caller holds an MG connector, each reached, verified,
//! non-duplicate candidate is additionally probed for live availability —
//! the same four-check predicate quoting applies — so a stale advertisement
//! costs its author the seat here instead of invalidating the sealed
//! approval at quote time. The rules and their rationale are recorded in
//! `specs/ARCH-fa-client-discovery-selection.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use fedi_decentralized_domain::{HolderAuthorizationEnvelope, TrustScoreBadgeV1};
use fedi_decentralized_nostr::mg::{ApiEndpoint, Availability};
use fedi_decentralized_nostr_clients::FaNostrClient;
use fedi_decentralized_peer_badge_verifier::{
    PeerBadgeVerificationError, PeerBadgeVerifier, PeerBadgeVerifierProvenance,
};
use fedi_decentralized_service_manifold_guardian::{
    FederationId, FederationSize, FedimintdDkgVersion, FedimintdVersion, FedimintdVersionCore,
    GUARDIAN_TRANSFER_V2_API_VERSION, GetAvailabilityRequest, GetAvailabilityResponse,
    GetVersionRequest, Locator, ManifoldGuardianError, ManifoldGuardianService as _, MgName, Plan,
    Timestamp,
};
use fedimint_core::runtime::{Instant, sleep_until};
use futures::future::{Either, select};
use nostr_sdk::PublicKey;
use rand::rngs::StdRng;
use rand::seq::SliceRandom as _;
use rand::{Rng, SeedableRng as _};

use crate::discovery::{
    AdvertisementRejection, EligibleMgCandidate, MG_ADVERTISEMENT_MAX_HOLDER_AUTHORIZATIONS,
    MgCandidateRequirements, MgRegistryQuery, RejectedAdvertisement, discover_mg_candidates_with,
};
use crate::state::{
    FedimintdVersionRange, MAX_FEDERATION_SIZE, MAX_FEDERATION_SIZE_EXCLUSIVE, MIN_FEDERATION_SIZE,
};
use crate::{
    FaClient, FaError, FaIdentity, FaPayments, FaResult, FederationConsensusReader,
    GuardianReplacementRequirements, ManifoldGuardianConnector, PlanPreference,
    SelectionReauthorizationReason,
};

/// How long one freshly fetched advertisement selection may authorize the
/// start of a Pay-and-create operation and each pre-effect resume. Once an
/// admission is effect-authorized, this deadline no longer applies. This
/// freshness allowance does not size the consumer's retry budget.
pub const MG_SELECTION_PREVIEW_VALIDITY: Duration = Duration::from_secs(5 * 60);

/// Per-candidate budget for one live availability probe inside the walk.
///
/// Bounded separately from the walk's absolute deadline so a single
/// unresponsive MG degrades to a typed per-candidate rejection and the
/// walk continues, instead of silently consuming the remaining preview
/// budget and failing the whole preview.
pub const MG_SELECTION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Verified facts projected from one authentic PeerBadge envelope.
///
/// This is the selection-facing projection of the shared verifier's
/// `VerifiedPeerBadge`: the issuer, holder, and authorized subject
/// identities plus the typed trust-score badge. Fields are sealed: only the
/// selection walk constructs one, so a consumer can never fabricate a
/// verified trust conclusion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedBadgeFacts {
    /// Trusted issuer identity that signed the backing credential authority.
    pub(crate) issuer: PublicKey,

    /// Holder identity bound into the credential and authorization.
    pub(crate) holder: PublicKey,

    /// Service identity the holder authorized to present the badge.
    pub(crate) subject: PublicKey,

    /// Typed `fedi-trust-score-v1.0` claims.
    pub(crate) badge: TrustScoreBadgeV1,
}

impl VerifiedBadgeFacts {
    /// Trusted issuer identity that signed the backing credential authority.
    #[must_use]
    pub fn issuer(&self) -> PublicKey {
        self.issuer
    }

    /// Holder identity bound into the credential and authorization.
    #[must_use]
    pub fn holder(&self) -> PublicKey {
        self.holder
    }

    /// Service identity the holder authorized to present the badge.
    #[must_use]
    pub fn subject(&self) -> PublicKey {
        self.subject
    }

    /// Typed `fedi-trust-score-v1.0` claims.
    #[must_use]
    pub fn badge(&self) -> &TrustScoreBadgeV1 {
        &self.badge
    }
}

/// One fully verified, currently eligible MG advertisement.
///
/// Fields are sealed: only the selection walk constructs one, so a consumer
/// can never fabricate a verified candidate.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedCandidate {
    /// Authenticated MG identity: the advertisement event author, equal to
    /// the signed payload's `fman_id_pubkey` and to the verified badge
    /// subject.
    pub(crate) mg_id: PublicKey,

    /// Ad-declared pre-formation RPC endpoints; non-trust dialing hints.
    pub(crate) api_endpoints: Vec<ApiEndpoint>,

    /// Dialing locator built during static admission.
    pub(crate) locator: Locator,

    /// Advertised one-time numeric price of the ad's `InfiniteBestEffort`
    /// plan, in millisatoshis.
    pub(crate) advertised_price_msats: u64,

    /// Advertised service compatibility; non-trust hints re-checked live
    /// during a probing selection walk and again at quote time.
    pub(crate) availability: Availability,

    /// Unix seconds at which the MG issued the advertisement.
    pub(crate) issued_at: Timestamp,

    /// Unix seconds after which the advertisement expires.
    pub(crate) expires_at: Timestamp,

    /// Facts from the first embedded envelope that verified, bound to the
    /// event author, and matched the claimed issuer.
    pub(crate) badge: VerifiedBadgeFacts,
}

impl VerifiedCandidate {
    /// Authenticated MG identity: the advertisement event author, equal to
    /// the signed payload's `fman_id_pubkey` and to the verified badge
    /// subject.
    #[must_use]
    pub fn mg_id(&self) -> PublicKey {
        self.mg_id
    }

    /// Stable two-word display name derived from the authenticated MG id.
    ///
    /// Names can collide and never substitute for [`Self::mg_id`] in
    /// identity, trust, or deduplication.
    #[must_use]
    pub fn mg_name(&self) -> MgName {
        MgName::from_mg_id(self.mg_id)
    }

    /// Ad-declared pre-formation RPC endpoints; non-trust dialing hints.
    #[must_use]
    pub fn api_endpoints(&self) -> &[ApiEndpoint] {
        &self.api_endpoints
    }

    /// Dialing locator for this MG, preserved from static admission.
    #[must_use]
    pub fn locator(&self) -> &Locator {
        &self.locator
    }

    /// Advertised one-time price of the ad's `InfiniteBestEffort` plan, in
    /// millisatoshis.
    #[must_use]
    pub fn advertised_price_msats(&self) -> u64 {
        self.advertised_price_msats
    }

    /// Advertised service compatibility; non-trust hints re-checked live
    /// during a probing selection walk and again at quote time.
    #[must_use]
    pub fn availability(&self) -> &Availability {
        &self.availability
    }

    /// Unix seconds at which the MG issued the advertisement.
    #[must_use]
    pub fn issued_at(&self) -> Timestamp {
        self.issued_at
    }

    /// Unix seconds after which the advertisement expires.
    #[must_use]
    pub fn expires_at(&self) -> Timestamp {
        self.expires_at
    }

    /// Facts from the first embedded envelope that verified, bound to the
    /// event author, and matched the claimed issuer.
    #[must_use]
    pub fn badge(&self) -> &VerifiedBadgeFacts {
        &self.badge
    }
}

/// Attestation provenance of one selected seat.
///
/// Every selected seat is Fedi-attested. Seats of a code-based federation are
/// never selected: they come from SeatGrants (`crate::seat_grants`), so the
/// walk only produces Fedi-attested seats; the enum is non-exhaustive so a
/// separately governed future provenance can arrive without a breaking change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SeatProvenance {
    /// Seat verified through a badge from a trusted issuer root.
    FediAttested,
}

impl SeatProvenance {
    /// Stable machine code for consumer serialization and branching.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::FediAttested => "fedi_attested",
        }
    }
}

/// One verified seat produced by the selection walk.
///
/// Fields are sealed: only the selection walk constructs one.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectedMgSeat {
    pub(crate) candidate: VerifiedCandidate,
    pub(crate) provenance: SeatProvenance,
}

/// Stable authenticated identity and current dialing material sealed into an
/// approved selection.
///
/// The Nostr event author is the identity vouched for by PeerBadge.  The
/// locator's service key is only the currently advertised commitment key and
/// can rotate, so replacement identity exclusion uses `fman_id` rather than
/// deriving identity from `locator`. Service-key uniqueness is checked
/// independently to prevent two distinct authors from occupying seats as one
/// commitment-signing authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApprovedMgSeat {
    pub(crate) mg_id: PublicKey,
    pub(crate) holder: PublicKey,
    pub(crate) locator: Locator,
}

impl From<SelectedMgSeat> for ApprovedMgSeat {
    fn from(seat: SelectedMgSeat) -> Self {
        Self {
            mg_id: seat.candidate.mg_id,
            holder: seat.candidate.badge.holder,
            locator: seat.candidate.locator,
        }
    }
}

impl SelectedMgSeat {
    /// The fully verified candidate seated by the walk.
    #[must_use]
    pub fn candidate(&self) -> &VerifiedCandidate {
        &self.candidate
    }

    /// The advertised `InfiniteBestEffort` price in millisatoshis.
    ///
    /// An informational estimate from the advertisement; the exact signed
    /// quote obtained at formation time is the commercial term.
    #[must_use]
    pub fn advertised_price_msats(&self) -> u64 {
        self.candidate.advertised_price_msats()
    }

    /// Attestation provenance of this seat.
    #[must_use]
    pub fn provenance(&self) -> SeatProvenance {
        self.provenance
    }
}

/// Validated inputs for one read-only selection preview.
///
/// Construction enforces the product federation-size range and the
/// currently supported plan family, mirroring `FormationIntent` discipline,
/// so invalid inputs cannot reach registry or verifier work.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MgSelectionRequest {
    federation_size: FederationSize,
    fedimintd_versions: FedimintdVersionRange,
    plan: PlanPreference,
}

/// Read-only verified-selection capability.
///
/// This purpose-specific client owns exactly the registry transport and
/// concrete PeerBadge verifier required for lazy verified selection. It has no
/// FA identity, durable database, payment capability, consensus reader,
/// driver lease, or formation state. Without an MG connector its preview
/// seats candidates on advertised claims alone; [`Self::with_mg_connector`]
/// adds the transport capability that lets the walk probe each reached
/// candidate's live availability before seating it.
#[derive(Clone)]
pub struct MgSelectionQuery<N, F = crate::UnavailableManifoldGuardianConnector> {
    registry: N,
    peer_badge_verifier: PeerBadgeVerifier,
    /// `None` previews on advertised claims alone; `Some` probes live
    /// availability during the walk.
    mg_connector: Option<F>,
}

impl<N> MgRegistryQuery<N> {
    /// Add the trust-verification capability required for selection preview.
    #[must_use]
    pub fn with_verifier(self, peer_badge_verifier: PeerBadgeVerifier) -> MgSelectionQuery<N> {
        MgSelectionQuery {
            registry: self.registry,
            peer_badge_verifier,
            mg_connector: None,
        }
    }
}

impl<N, F> MgSelectionQuery<N, F> {
    /// Add the MG transport capability that upgrades the preview from
    /// advertised claims to live-probed availability.
    ///
    /// The connector carries no identity or durable state: probing stays a
    /// read-only query, but the walk contacts each reached candidate over
    /// this transport before seating it.
    #[must_use]
    pub fn with_mg_connector<F2: ManifoldGuardianConnector>(
        self,
        mg_connector: F2,
    ) -> MgSelectionQuery<N, F2> {
        MgSelectionQuery {
            registry: self.registry,
            peer_badge_verifier: self.peer_badge_verifier,
            mg_connector: Some(mg_connector),
        }
    }
}

impl MgSelectionRequest {
    /// Construct a selection request with an FA-controlled compatibility range.
    ///
    /// # Errors
    ///
    /// Returns [`FaError::InvalidIntent`] for a federation size outside the
    /// product range 7..20 or a plan other than `InfiniteBestEffort` —
    /// free-plan capacity is not yet surfaced by discovery
    /// (`specs/ARCH-fa-client-discovery-selection.md`, *Discovery*).
    pub fn new(
        federation_size: FederationSize,
        fedimintd_versions: FedimintdVersionRange,
        plan: PlanPreference,
    ) -> FaResult<Self> {
        if !(MIN_FEDERATION_SIZE..MAX_FEDERATION_SIZE_EXCLUSIVE).contains(&federation_size.0) {
            return Err(FaError::InvalidIntent(format!(
                "federation size must be between {MIN_FEDERATION_SIZE} and \
                 {MAX_FEDERATION_SIZE}, inclusive"
            )));
        }
        if plan != PlanPreference::InfiniteBestEffort {
            return Err(FaError::InvalidIntent(
                "selection currently supports only the InfiniteBestEffort plan; free capacity \
                 is not yet surfaced by discovery"
                    .to_owned(),
            ));
        }
        Ok(Self {
            federation_size,
            fedimintd_versions,
            plan,
        })
    }

    /// Requested guardian count.
    #[must_use]
    pub fn federation_size(&self) -> FederationSize {
        self.federation_size
    }

    /// FA-approved Fedimint release range.
    #[must_use]
    pub fn fedimintd_versions(&self) -> &FedimintdVersionRange {
        &self.fedimintd_versions
    }

    /// Requested plan family.
    #[must_use]
    pub fn plan(&self) -> PlanPreference {
        self.plan
    }
}

/// Outcome of one read-only selection preview.
///
/// No durable state exists and no seat is reserved. The exact verified set is
/// nevertheless sealed into approval: any later unavailability requires a
/// fresh preview and renewed authorization; Pay-and-create never silently
/// substitutes a different guardian.
#[derive(Debug)]
pub struct MgSelectionPreview {
    /// Complete request whose verified selection this preview represents.
    request: MgSelectionRequest,

    /// Fedimint major/minor/vendor identity shared by every selected MG.
    fedimintd_dkg_version: FedimintdDkgVersion,

    /// Immutable trust configuration used to verify every selected seat.
    verifier_provenance: PeerBadgeVerifierProvenance,

    /// Verified seats in the order the walk drew them; exactly the
    /// requested federation size.
    seats: Vec<SelectedMgSeat>,

    /// Checked sum of every seat's advertised price, in millisatoshis.
    ///
    /// An estimate from advertisements, not a quoted commercial term.
    total_advertised_msats: u64,

    /// Total advertisements the bounded enumeration observed.
    seen: usize,

    /// Statically admitted, currently eligible candidates before the walk.
    eligible: usize,

    /// Static non-admissions plus typed failures encountered while producing
    /// the chosen cohort. Unneeded candidates and failures from cohorts the
    /// preview did not choose do not appear here.
    rejected: Vec<RejectedAdvertisement>,

    /// Wall-clock deadline used only to reject a stale approval before any
    /// durable, network, or wallet effect.
    valid_until: Timestamp,
}

impl MgSelectionPreview {
    /// Fedimint major/minor/vendor identity shared by every selected MG.
    #[must_use]
    pub fn fedimintd_dkg_version(&self) -> &FedimintdDkgVersion {
        &self.fedimintd_dkg_version
    }

    /// Verified seats in deterministic selection order.
    #[must_use]
    pub fn seats(&self) -> &[SelectedMgSeat] {
        &self.seats
    }

    /// Number of verified seats the walk selected.
    #[must_use]
    pub fn selected(&self) -> usize {
        self.seats.len()
    }

    /// Checked aggregate advertised estimate in millisatoshis.
    #[must_use]
    pub fn total_advertised_msats(&self) -> u64 {
        self.total_advertised_msats
    }

    /// Advertisements observed by the bounded enumeration.
    #[must_use]
    pub fn seen(&self) -> usize {
        self.seen
    }

    /// Statically eligible candidates before the verified walk.
    #[must_use]
    pub fn eligible(&self) -> usize {
        self.eligible
    }

    /// Typed non-admissions and chosen-cohort verification failures.
    #[must_use]
    pub fn rejected(&self) -> &[RejectedAdvertisement] {
        &self.rejected
    }

    /// Unix timestamp at which this uncached preview becomes stale.
    #[must_use]
    pub fn valid_until(&self) -> Timestamp {
        self.valid_until
    }

    /// Bind the displayed verified set to the user's maximum setup spend.
    ///
    /// This is commercial approval, not the irreversible wallet boundary.
    /// The returned sealed value can start Pay-and-create for five minutes;
    /// the wallet-output boundary is durably recorded only immediately before
    /// `FaPayments::create_seat_payment` is polled. A zero limit is valid only
    /// for an all-zero advertisement estimate and can be consumed only by the
    /// no-payer bootstrap entry.
    pub fn approve(self, max_total_msats: u64) -> FaResult<MgSelectionApproval> {
        if max_total_msats < self.total_advertised_msats {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::AdvertisementEstimateExceedsLimit,
                failure: None,
            });
        }
        Ok(MgSelectionApproval {
            request: self.request,
            fedimintd_dkg_version: self.fedimintd_dkg_version,
            verifier_provenance: self.verifier_provenance,
            seats: self.seats.into_iter().map(ApprovedMgSeat::from).collect(),
            advertised_total_msats: self.total_advertised_msats,
            max_total_msats,
            valid_until: self.valid_until,
        })
    }
}

/// Sealed, short-lived approval of one verified advertisement selection.
///
/// Consumers can retain and return this capability but cannot construct or
/// alter its verified seats. It is intentionally not serializable: a bridge
/// keeps it only for the active five-minute screen flow and refetches when the
/// user backs out and re-enters.
#[derive(Clone, Debug)]
pub struct MgSelectionApproval {
    pub(crate) request: MgSelectionRequest,
    pub(crate) fedimintd_dkg_version: FedimintdDkgVersion,
    pub(crate) verifier_provenance: PeerBadgeVerifierProvenance,
    pub(crate) seats: Vec<ApprovedMgSeat>,
    pub(crate) advertised_total_msats: u64,
    pub(crate) max_total_msats: u64,
    pub(crate) valid_until: Timestamp,
}

impl MgSelectionApproval {
    /// Approved maximum aggregate setup spend.
    #[must_use]
    pub fn max_total_msats(&self) -> u64 {
        self.max_total_msats
    }

    /// Advertisement estimate shown when approval was obtained.
    #[must_use]
    pub fn advertised_total_msats(&self) -> u64 {
        self.advertised_total_msats
    }

    /// Unix timestamp at which Pay-and-create must reject this approval.
    #[must_use]
    pub fn valid_until(&self) -> Timestamp {
        self.valid_until
    }

    pub(crate) fn into_seats_at(self, now: Timestamp) -> FaResult<Vec<ApprovedMgSeat>> {
        if self.valid_until <= now {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::PreviewExpired,
                failure: None,
            });
        }
        Ok(self.seats)
    }
}

/// Read-only verified selection for only the rows proven safe to replace.
#[derive(Debug)]
pub struct MgReplacementPreview {
    requirements: GuardianReplacementRequirements,
    verifier_provenance: PeerBadgeVerifierProvenance,
    seats: Vec<SelectedMgSeat>,
    total_advertised_msats: u64,
    valid_until: Timestamp,
}

impl MgReplacementPreview {
    /// Exact durable rows this preview replaces.
    #[must_use]
    pub fn requirements(&self) -> &GuardianReplacementRequirements {
        &self.requirements
    }

    /// Fresh verified replacements in stable row order.
    #[must_use]
    pub fn seats(&self) -> &[SelectedMgSeat] {
        &self.seats
    }

    /// Aggregate advertisement estimate for the replacement subset.
    #[must_use]
    pub fn total_advertised_msats(&self) -> u64 {
        self.total_advertised_msats
    }

    /// Unix timestamp at which this uncached replacement preview becomes stale.
    #[must_use]
    pub fn valid_until(&self) -> Timestamp {
        self.valid_until
    }

    /// Seal this exact subset to renewed user authorization.
    pub fn approve(self, max_total_msats: u64) -> FaResult<MgReplacementApproval> {
        if max_total_msats == 0 || max_total_msats < self.total_advertised_msats {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::AdvertisementEstimateExceedsLimit,
                failure: None,
            });
        }
        Ok(MgReplacementApproval {
            requirements: self.requirements,
            verifier_provenance: self.verifier_provenance,
            seats: self.seats.into_iter().map(ApprovedMgSeat::from).collect(),
            max_total_msats,
            valid_until: self.valid_until,
        })
    }
}

/// Sealed renewed approval for a proven-safe replacement subset.
#[derive(Clone, Debug)]
pub struct MgReplacementApproval {
    pub(crate) requirements: GuardianReplacementRequirements,
    pub(crate) verifier_provenance: PeerBadgeVerifierProvenance,
    pub(crate) seats: Vec<ApprovedMgSeat>,
    pub(crate) max_total_msats: u64,
    pub(crate) valid_until: Timestamp,
}

impl MgReplacementApproval {
    /// Exact replacement action this approval satisfies.
    #[must_use]
    pub fn requirements(&self) -> &GuardianReplacementRequirements {
        &self.requirements
    }

    /// Approved maximum aggregate spend for the replacement subset.
    #[must_use]
    pub fn max_total_msats(&self) -> u64 {
        self.max_total_msats
    }

    /// Unix timestamp at which applying this replacement approval must fail.
    #[must_use]
    pub fn valid_until(&self) -> Timestamp {
        self.valid_until
    }

    pub(crate) fn into_seats_at(self, now: Timestamp) -> FaResult<Vec<ApprovedMgSeat>> {
        if self.valid_until <= now {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::PreviewExpired,
                failure: None,
            });
        }
        Ok(self.seats)
    }
}

/// Selection-facing PeerBadge verification port.
///
/// The shared concrete verifier performs bounded relay I/O on every call and
/// exposes no test seam of its own, so the walk depends on this narrow
/// trait and tests substitute deterministic outcomes.
pub(crate) trait SelectionBadgeVerifier {
    /// Verify one envelope and project the selection-facing badge facts.
    async fn verify_badge(
        &self,
        envelope: &HolderAuthorizationEnvelope,
    ) -> Result<VerifiedBadgeFacts, PeerBadgeVerificationError>;

    /// Whether a badge from `issuer` can verify at all: the issuer is one of
    /// the environment's trusted issuer roots.
    fn trusts_issuer(&self, issuer: &PublicKey) -> bool;
}

impl SelectionBadgeVerifier for PeerBadgeVerifier {
    fn trusts_issuer(&self, issuer: &PublicKey) -> bool {
        PeerBadgeVerifier::trusts_issuer(self, issuer)
    }

    async fn verify_badge(
        &self,
        envelope: &HolderAuthorizationEnvelope,
    ) -> Result<VerifiedBadgeFacts, PeerBadgeVerificationError> {
        self.verify(envelope)
            .await
            .map(|verified| VerifiedBadgeFacts {
                issuer: verified.issuer().0,
                holder: verified.holder().0,
                subject: verified.subject().0,
                badge: verified.badge().clone(),
            })
    }
}

/// Outcome of one live availability probe against a reached candidate.
pub(crate) enum LiveProbeOutcome {
    /// The caller holds no MG transport capability; seat the candidate on
    /// its advertised claims, exactly the pre-probe preview behavior.
    Skipped,

    /// A live availability response to check against the request.
    Available(GetAvailabilityResponse),

    /// The probe produced no usable response. The description comes from the
    /// sanitized-by-contract local connector error types or is a fixed
    /// marker for a Manifold Guardian-returned error; the MG's own error text
    /// is never embedded.
    Unreachable(String),

    /// The MG is below the API version with the guardian transfer a transfer
    /// destination needs.
    NoGuardianTransfer,
}

/// Selection-facing live availability port.
///
/// Like [`SelectionBadgeVerifier`], this narrow seam keeps the walk testable:
/// the concrete implementation dials the consumer's MG connector, and tests
/// substitute deterministic outcomes.
pub(crate) trait SelectionAvailabilityProber {
    /// Probe one reached candidate's live availability.
    async fn probe(&self, locator: &Locator) -> LiveProbeOutcome;
}

/// Live probe over the consumer's MG connector, or the ad-only walk when
/// the caller holds no transport capability.
///
/// Holding the absence inside the prober keeps "no connector" representable
/// exactly once: every entry point makes one unconditional
/// `preview_*` call, and only this type decides whether a candidate is
/// dialed or seated on advertised claims.
pub(crate) struct LiveAvailabilityProber<'a, F> {
    pub(crate) connector: Option<&'a F>,
}

impl<F: ManifoldGuardianConnector> SelectionAvailabilityProber for LiveAvailabilityProber<'_, F> {
    async fn probe(&self, locator: &Locator) -> LiveProbeOutcome {
        let Some(connector) = self.connector else {
            return LiveProbeOutcome::Skipped;
        };
        let client = match connector.connect(locator).await {
            Ok(client) => client,
            Err(error) => return LiveProbeOutcome::Unreachable(error.to_string()),
        };
        probe_availability(connector, &client).await
    }
}

async fn probe_availability<F: ManifoldGuardianConnector>(
    connector: &F,
    client: &F::Client,
) -> LiveProbeOutcome {
    match connector
        .get_availability(client, GetAvailabilityRequest)
        .await
    {
        Ok(Ok(availability)) => LiveProbeOutcome::Available(availability),
        // The inner error is MG-authored wire content. A fixed marker
        // keeps remote free text out of the consumer-visible rejection;
        // the typed refusal itself adds nothing a probe caller may act on.
        Ok(Err(_)) => LiveProbeOutcome::Unreachable(
            "Manifold Guardian returned an error to the availability probe".to_owned(),
        ),
        Err(error) => LiveProbeOutcome::Unreachable(error.to_string()),
    }
}

/// Live probe of a guardian transfer destination: its availability, and
/// then whether its API version has the guardian transfer this client drives.
pub(crate) struct TransferDestinationProber<'a, F> {
    pub(crate) connector: &'a F,
}

impl<F: ManifoldGuardianConnector> SelectionAvailabilityProber
    for TransferDestinationProber<'_, F>
{
    async fn probe(&self, locator: &Locator) -> LiveProbeOutcome {
        let client = match self.connector.connect(locator).await {
            Ok(client) => client,
            Err(error) => return LiveProbeOutcome::Unreachable(error.to_string()),
        };
        let outcome = probe_availability(self.connector, &client).await;
        if !matches!(outcome, LiveProbeOutcome::Available(_)) {
            return outcome;
        }
        match client.get_version(GetVersionRequest).await {
            Ok(version) if version.supports(GUARDIAN_TRANSFER_V2_API_VERSION) => outcome,
            // An MG from before `GetVersion` answers `UnsupportedVerb`.
            Ok(_) | Err(ManifoldGuardianError::UnsupportedVerb { .. }) => {
                LiveProbeOutcome::NoGuardianTransfer
            }
            Err(_) => LiveProbeOutcome::Unreachable(
                "Manifold Guardian returned an error to the version probe".to_owned(),
            ),
        }
    }
}

/// Why one live availability response cannot serve one request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AvailabilityMismatch {
    /// The MG is not accepting new seats.
    NotAcceptingSeats,
    /// The requested federation size is not offered.
    FederationSize,
    /// The live version is outside the selected DKG identity or FA range.
    FedimintdVersion,
    /// No offered plan matches the requested plan preference.
    Plan,
}

impl From<AvailabilityMismatch> for AdvertisementRejection {
    fn from(mismatch: AvailabilityMismatch) -> Self {
        match mismatch {
            AvailabilityMismatch::NotAcceptingSeats => Self::LiveNotAcceptingSeats,
            AvailabilityMismatch::FederationSize => Self::LiveUnsupportedFederationSize,
            AvailabilityMismatch::FedimintdVersion => Self::LiveUnsupportedFedimintdVersion,
            AvailabilityMismatch::Plan => Self::LiveNoRequestedPlan,
        }
    }
}

/// Exact live build and plan chosen for one compatible MG.
pub(crate) struct MatchedAvailability<'a> {
    pub(crate) fedimintd_version: &'a FedimintdVersion,
    pub(crate) plan: &'a Plan,
}

/// The one definition of "this live availability serves the request".
///
/// Shared by the selection walk's probe and formation's quote-time gate so
/// the two stages can never disagree about what a compatible MG is. On
/// success returns the MG's exact build plus the offered plan matching
/// the preference. Quoting uses both; selection discards the build and plan.
/// Deliberately price-blind: the
/// signed quote remains the only commercial term, so a live price drift
/// still surfaces at quote time, not here.
pub(crate) fn match_requested_availability<'a>(
    availability: &'a GetAvailabilityResponse,
    federation_size: FederationSize,
    fedimintd_versions: &FedimintdVersionRange,
    fedimintd_dkg_version: &FedimintdDkgVersion,
    plan: PlanPreference,
) -> Result<MatchedAvailability<'a>, AvailabilityMismatch> {
    if !availability.accepting_seats {
        return Err(AvailabilityMismatch::NotAcceptingSeats);
    }
    if !availability.federation_sizes.contains(&federation_size) {
        return Err(AvailabilityMismatch::FederationSize);
    }
    let fedimintd_version = &availability.fedimintd_version;
    if fedimintd_version.dkg_version() != *fedimintd_dkg_version
        || !fedimintd_versions.contains(fedimintd_version)
    {
        return Err(AvailabilityMismatch::FedimintdVersion);
    }
    let plan = availability
        .plans
        .iter()
        .find(|offered| plan.matches(offered))
        .ok_or(AvailabilityMismatch::Plan)?;
    Ok(MatchedAvailability {
        fedimintd_version,
        plan,
    })
}

impl<I, P, N, F, C> FaClient<I, P, N, F, C>
where
    I: FaIdentity,
    P: FaPayments,
    N: FaNostrClient,
    F: ManifoldGuardianConnector,
    C: FederationConsensusReader,
{
    /// Preview the verified seat set one formation intent would select.
    ///
    /// This is a read-only query: it writes no durable state, takes no
    /// driver lease, reserves no seat, and publishes no status. It runs the
    /// bounded enumeration, static admission, and the randomized
    /// selection walk with lazy badge verification, and returns the selected
    /// seats, the aggregate advertised estimate, and an honest
    /// seen/eligible/selected rejection summary. The result is
    /// informational until approved: the pool is not reserved. Once approved,
    /// Pay-and-create uses exactly this set or returns typed reauthorization.
    ///
    /// The preview shares [`MgDiscoveryOptions`](crate::MgDiscoveryOptions)
    /// with [`FaClient::discover_mg_candidates`], including its
    /// clamped-timeout semantics: one absolute deadline derived from the
    /// clamped timeout covers enumeration, admission, and the walk, including
    /// an in-flight badge verification or live availability probe. The
    /// preview must complete strictly
    /// before that deadline; expiry wins simultaneous readiness and cancels the
    /// preview. It deliberately does not take formation run options — no lease
    /// or driver timing applies to a read-only query.
    ///
    /// The walk probes each reached, verified, non-duplicate candidate's live
    /// availability over the consumer's MG connector before seating it, so
    /// a stale advertisement is rejected here instead of surviving into a
    /// sealed approval that quote time must then invalidate.
    ///
    /// # Errors
    ///
    /// Returns [`FaError::Registry`] when the bounded relay enumeration
    /// fails, [`FaError::SelectionPreviewTimeout`] when the absolute deadline
    /// elapses, [`FaError::InsufficientMgSeats`] when the candidate pool is
    /// exhausted before the walk verified-fills the requested seat count, and
    /// [`FaError::SelectionEstimateOverflow`] when every seat fills but the
    /// aggregate advertised estimate is unrepresentable.
    pub async fn preview_mg_selection(
        &self,
        request: &MgSelectionRequest,
        options: crate::MgDiscoveryOptions,
    ) -> FaResult<MgSelectionPreview> {
        let now = fedimint_core::time::duration_since_epoch().as_secs();
        // `with_timeout` clamps into the runtime timer domain (at most
        // `i32::MAX` milliseconds), so the checked deadline sum cannot fail.
        let deadline = Instant::now()
            .checked_add(options.timeout())
            .expect("clamped discovery timeout fits the monotonic deadline domain");
        preview_mg_selection_until(
            &self.inner.ports.registry,
            &self.inner.peer_badge_verifier,
            &LiveAvailabilityProber {
                connector: Some(self.inner.ports.mg_connector.as_ref()),
            },
            self.inner.peer_badge_verifier.provenance(),
            request,
            deadline,
            now,
            || fedimint_core::time::duration_since_epoch().as_secs(),
            &mut StdRng::from_entropy(),
        )
        .await
    }
}

impl<N, F> MgSelectionQuery<N, F>
where
    N: FaNostrClient,
    F: ManifoldGuardianConnector,
{
    /// Preview verified MG selection without FA identity or durable state.
    ///
    /// With an MG connector added through [`Self::with_mg_connector`],
    /// the walk probes each reached candidate's live availability exactly
    /// like [`FaClient::preview_mg_selection`]; without one the preview
    /// seats candidates on advertised claims alone.
    ///
    /// # Errors
    ///
    /// Returns the same typed timeout, registry, shortfall, and selection errors as
    /// [`FaClient::preview_mg_selection`].
    pub async fn preview_mg_selection(
        &self,
        request: &MgSelectionRequest,
        options: crate::MgDiscoveryOptions,
    ) -> FaResult<MgSelectionPreview> {
        let now = fedimint_core::time::duration_since_epoch().as_secs();
        let deadline = Instant::now()
            .checked_add(options.timeout())
            .expect("clamped discovery timeout fits the monotonic deadline domain");
        preview_mg_selection_until(
            &self.registry,
            &self.peer_badge_verifier,
            &LiveAvailabilityProber {
                connector: self.mg_connector.as_ref(),
            },
            self.peer_badge_verifier.provenance(),
            request,
            deadline,
            now,
            || fedimint_core::time::duration_since_epoch().as_secs(),
            &mut StdRng::from_entropy(),
        )
        .await
    }
}

/// Run the complete selection preview under one absolute runtime deadline.
///
/// Accepts an inner result only when observed strictly before the deadline.
/// Returns [`FaError::SelectionPreviewTimeout`] when the operation starts,
/// remains pending, or completes at or after the deadline.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn preview_mg_selection_until(
    registry: &impl FaNostrClient,
    verifier: &impl SelectionBadgeVerifier,
    prober: &impl SelectionAvailabilityProber,
    verifier_provenance: PeerBadgeVerifierProvenance,
    request: &MgSelectionRequest,
    deadline: Instant,
    now: u64,
    completed_at: impl FnOnce() -> u64,
    rng: &mut impl Rng,
) -> FaResult<MgSelectionPreview> {
    if !(Instant::now() < deadline) {
        return Err(FaError::SelectionPreviewTimeout);
    }
    let deadline_timer = sleep_until(deadline);
    let preview = preview_mg_selection_with(
        registry,
        verifier,
        prober,
        verifier_provenance,
        request,
        deadline,
        now,
        completed_at,
        rng,
    );
    futures::pin_mut!(deadline_timer, preview);
    match select(deadline_timer, preview).await {
        // Polling the absolute timer first makes deadline expiry win when both
        // futures become ready on the same executor turn.
        Either::Left(((), _preview)) => Err(FaError::SelectionPreviewTimeout),
        Either::Right((result, _deadline_timer)) => {
            preview_result_before_deadline(result, deadline)
        }
    }
}

/// Return an inner preview result only when it completed strictly before the
/// absolute deadline.
pub(crate) fn preview_result_before_deadline(
    result: FaResult<MgSelectionPreview>,
    deadline: Instant,
) -> FaResult<MgSelectionPreview> {
    if Instant::now() < deadline {
        result
    } else {
        Err(FaError::SelectionPreviewTimeout)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn preview_mg_selection_with(
    registry: &impl FaNostrClient,
    verifier: &impl SelectionBadgeVerifier,
    prober: &impl SelectionAvailabilityProber,
    verifier_provenance: PeerBadgeVerifierProvenance,
    request: &MgSelectionRequest,
    deadline: Instant,
    now: u64,
    completed_at: impl FnOnce() -> u64,
    rng: &mut impl Rng,
) -> FaResult<MgSelectionPreview> {
    let requirements = MgCandidateRequirements {
        federation_size: request.federation_size,
        fedimintd_versions: request.fedimintd_versions.clone(),
    };
    let discovery = discover_mg_candidates_with(registry, &requirements, deadline, now).await?;
    let seen = discovery.seen();
    let eligible = discovery.candidates.len();
    let mut cohorts = BTreeMap::<FedimintdDkgVersion, Vec<EligibleMgCandidate>>::new();
    for candidate in discovery.candidates {
        cohorts
            .entry(candidate.fedimintd_dkg_version.clone())
            .or_default()
            .push(candidate);
    }
    let mut best = None;
    let mut largest_partial = 0;
    let mut complete_overflowed = false;
    for (dkg_version, candidates) in cohorts.into_iter().rev() {
        let mut cohort_rejected = Vec::new();
        let seats = select_mg_seats(
            verifier,
            prober,
            request,
            &dkg_version,
            candidates,
            request.federation_size,
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            deadline,
            &mut cohort_rejected,
            rng,
        )
        .await;
        largest_partial = largest_partial.max(seats.len());
        if seats.len() < usize::from(request.federation_size.0) {
            continue;
        }
        let Some(total) = seats.iter().try_fold(0u64, |total, seat| {
            total.checked_add(seat.advertised_price_msats())
        }) else {
            complete_overflowed = true;
            continue;
        };
        let replace = best.as_ref().is_none_or(|(best_total, best_dkg, _, _)| {
            total < *best_total || (total == *best_total && dkg_version > *best_dkg)
        });
        if replace {
            best = Some((total, dkg_version, seats, cohort_rejected));
        }
    }

    let Some((total_advertised_msats, fedimintd_dkg_version, seats, cohort_rejected)) = best else {
        if complete_overflowed {
            return Err(FaError::SelectionEstimateOverflow);
        }
        return Err(FaError::InsufficientMgSeats {
            requested: request.federation_size.0,
            selected: u16::try_from(largest_partial).expect("selected seats fit the requested u16"),
            seen,
            eligible,
        });
    };
    let mut rejected = discovery.rejected;
    rejected.extend(cohort_rejected);
    let valid_until = completed_at()
        .checked_add(MG_SELECTION_PREVIEW_VALIDITY.as_secs())
        .ok_or_else(|| FaError::Selection("selection preview expiry overflows".to_owned()))?;
    Ok(MgSelectionPreview {
        request: request.clone(),
        fedimintd_dkg_version,
        verifier_provenance,
        seats,
        total_advertised_msats,
        seen,
        eligible,
        rejected,
        valid_until: Timestamp(valid_until),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn preview_mg_replacements_with(
    registry: &impl FaNostrClient,
    verifier: &impl SelectionBadgeVerifier,
    prober: &impl SelectionAvailabilityProber,
    verifier_provenance: PeerBadgeVerifierProvenance,
    request: &MgSelectionRequest,
    fedimintd_dkg_version: &FedimintdDkgVersion,
    requirements: GuardianReplacementRequirements,
    excluded: BTreeSet<PublicKey>,
    retained_service_pubkeys: BTreeMap<secp256k1::XOnlyPublicKey, PublicKey>,
    retained_holders: BTreeSet<PublicKey>,
    deadline: Instant,
    now: u64,
    completed_at: impl FnOnce() -> u64,
    rng: &mut impl Rng,
) -> FaResult<MgReplacementPreview> {
    let discovery_requirements = MgCandidateRequirements {
        federation_size: request.federation_size,
        fedimintd_versions: request.fedimintd_versions.clone(),
    };
    let mut discovery =
        discover_mg_candidates_with(registry, &discovery_requirements, deadline, now).await?;
    let retained_issuer_seats =
        retained_issuer_seats(&discovery.candidates, &retained_service_pubkeys);
    discovery
        .candidates
        .retain(|candidate| !excluded.contains(&candidate.mg_id));
    let seen = discovery.seen();
    let eligible = discovery.candidates.len();
    let requested = u16::try_from(requirements.seats.len())
        .map_err(|_| FaError::Selection("too many replacement rows".to_owned()))?;
    let seats = select_mg_seats(
        verifier,
        prober,
        request,
        fedimintd_dkg_version,
        discovery.candidates,
        FederationSize(requested),
        retained_service_pubkeys,
        retained_holders,
        retained_issuer_seats,
        deadline,
        &mut discovery.rejected,
        rng,
    )
    .await;
    if seats.len() != usize::from(requested) {
        return Err(FaError::InsufficientMgSeats {
            requested,
            selected: u16::try_from(seats.len()).expect("selected replacements fit u16"),
            seen,
            eligible,
        });
    }
    let total_advertised_msats = seats.iter().try_fold(0u64, |total, seat| {
        total.checked_add(seat.advertised_price_msats())
    });
    let total_advertised_msats = total_advertised_msats.ok_or_else(|| {
        FaError::Selection("replacement advertisement estimate overflows".to_owned())
    })?;
    let valid_until = completed_at()
        .checked_add(MG_SELECTION_PREVIEW_VALIDITY.as_secs())
        .ok_or_else(|| FaError::Selection("replacement preview expiry overflows".to_owned()))?;
    Ok(MgReplacementPreview {
        requirements,
        verifier_provenance,
        seats,
        total_advertised_msats,
        valid_until: Timestamp(valid_until),
    })
}

/// Read-only verified selection of one MG to receive a transferred guardian.
#[derive(Debug)]
pub struct TransferDestinationPreview {
    /// The federation whose guardian moves onto the selected seat.
    federation_id: FederationId,
    verifier_provenance: PeerBadgeVerifierProvenance,
    fedimintd_dkg_version: FedimintdDkgVersion,
    seat: SelectedMgSeat,
    valid_until: Timestamp,
}

impl TransferDestinationPreview {
    /// The verified MG this preview selected.
    #[must_use]
    pub fn seat(&self) -> &SelectedMgSeat {
        &self.seat
    }

    /// Advertised price of the seat.
    #[must_use]
    pub fn advertised_price_msats(&self) -> u64 {
        self.seat.advertised_price_msats()
    }

    /// Unix timestamp at which this uncached preview becomes stale.
    #[must_use]
    pub fn valid_until(&self) -> Timestamp {
        self.valid_until
    }

    /// Seal this selection to user authorization of at most `max_msats`.
    /// A zero limit approves only a seat advertised as free.
    pub fn approve(self, max_msats: u64) -> FaResult<TransferDestinationApproval> {
        if max_msats < self.seat.advertised_price_msats() {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::AdvertisementEstimateExceedsLimit,
                failure: None,
            });
        }
        Ok(TransferDestinationApproval {
            federation_id: self.federation_id,
            verifier_provenance: self.verifier_provenance,
            fedimintd_dkg_version: self.fedimintd_dkg_version,
            advertised_price_msats: self.seat.advertised_price_msats(),
            seat: self.seat.into(),
            max_msats,
            valid_until: self.valid_until,
        })
    }
}

/// Sealed, short-lived approval to buy the seat of one guardian transfer.
#[derive(Clone, Debug)]
pub struct TransferDestinationApproval {
    /// The federation the preview selected for. Starting a transfer of any
    /// other federation with this approval fails.
    pub(crate) federation_id: FederationId,
    pub(crate) verifier_provenance: PeerBadgeVerifierProvenance,
    /// The Fedimint line the federation ran at preview time.
    pub(crate) fedimintd_dkg_version: FedimintdDkgVersion,
    pub(crate) seat: ApprovedMgSeat,
    pub(crate) advertised_price_msats: u64,
    pub(crate) max_msats: u64,
    pub(crate) valid_until: Timestamp,
}

impl TransferDestinationApproval {
    /// Approved maximum price.
    #[must_use]
    pub fn max_msats(&self) -> u64 {
        self.max_msats
    }

    /// Unix timestamp at which buying with this approval must fail.
    #[must_use]
    pub fn valid_until(&self) -> Timestamp {
        self.valid_until
    }
}

/// Every release of the Fedimint major/minor line a DKG identity names.
pub(crate) fn dkg_line(dkg_version: &FedimintdDkgVersion) -> FaResult<FedimintdVersionRange> {
    let (major, minor) = dkg_version.major_minor();
    FedimintdVersionRange::from_cores(
        FedimintdVersionCore {
            major,
            minor,
            patch: 0,
        },
        FedimintdVersionCore {
            major,
            minor: minor.saturating_add(1),
            patch: 0,
        },
    )
}

/// Select one fresh MG, outside `excluded`, that advertises the Fedimint
/// line the federation runs.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn preview_transfer_destination_with(
    registry: &impl FaNostrClient,
    verifier: &impl SelectionBadgeVerifier,
    prober: &impl SelectionAvailabilityProber,
    verifier_provenance: PeerBadgeVerifierProvenance,
    federation_id: FederationId,
    federation_size: FederationSize,
    fedimintd_dkg_version: FedimintdDkgVersion,
    excluded: BTreeSet<PublicKey>,
    retained_service_pubkeys: BTreeMap<secp256k1::XOnlyPublicKey, PublicKey>,
    retained_holders: BTreeSet<PublicKey>,
    deadline: Instant,
    now: u64,
    completed_at: impl FnOnce() -> u64,
    rng: &mut impl Rng,
) -> FaResult<TransferDestinationPreview> {
    // Only MGs on the federation's DKG line can host one of its guardians.
    let discovery_requirements = MgCandidateRequirements {
        federation_size,
        fedimintd_versions: dkg_line(&fedimintd_dkg_version)?,
    };
    let mut discovery =
        discover_mg_candidates_with(registry, &discovery_requirements, deadline, now).await?;
    let request = MgSelectionRequest::new(
        federation_size,
        dkg_line(&fedimintd_dkg_version)?,
        PlanPreference::default(),
    )?;
    // The guardian that moves is not chosen yet, so every current seat
    // counts toward its issuer's cap.
    let retained_issuer_seats =
        retained_issuer_seats(&discovery.candidates, &retained_service_pubkeys);
    discovery.candidates.retain(|candidate| {
        !excluded.contains(&candidate.mg_id)
            && candidate.fedimintd_dkg_version == fedimintd_dkg_version
    });
    // Skip, before any dial, an MG whose advertisement reports an API version
    // without the guardian transfer. One that reports none, a legacy
    // advertisement or an MG from before the field, is left to the live
    // probe, which admits a transfer-capable one as before. The probe and the
    // payment preflight also check the MGs that report it, since the
    // advertisement is self-asserted.
    let rejected = &mut discovery.rejected;
    discovery.candidates.retain(|candidate| {
        let advertised = candidate
            .advertised_api_version
            .is_none_or(|version| GUARDIAN_TRANSFER_V2_API_VERSION <= version);
        if !advertised {
            rejected.push(RejectedAdvertisement {
                author: candidate.mg_id,
                reason: AdvertisementRejection::NoAdvertisedGuardianTransfer,
            });
        }
        advertised
    });
    let seen = discovery.seen();
    let eligible = discovery.candidates.len();
    let seat = select_mg_seats(
        verifier,
        prober,
        &request,
        &fedimintd_dkg_version,
        discovery.candidates,
        FederationSize(1),
        retained_service_pubkeys,
        retained_holders,
        retained_issuer_seats,
        deadline,
        &mut discovery.rejected,
        rng,
    )
    .await
    .pop()
    .ok_or(FaError::InsufficientMgSeats {
        requested: 1,
        selected: 0,
        seen,
        eligible,
    })?;
    let valid_until = completed_at()
        .checked_add(MG_SELECTION_PREVIEW_VALIDITY.as_secs())
        .ok_or_else(|| {
            FaError::Selection("transfer destination preview expiry overflows".to_owned())
        })?;
    Ok(TransferDestinationPreview {
        federation_id,
        verifier_provenance,
        fedimintd_dkg_version,
        seat,
        valid_until: Timestamp(valid_until),
    })
}

/// Most seats one claimed issuer may hold in a federation of
/// `federation_size` before selection has to loosen the cap: the number of
/// faulty guardians the federation tolerates, `(n - 1) / 3`, and at least one.
fn issuer_seat_cap(federation_size: FederationSize) -> usize {
    (usize::from(federation_size.0).saturating_sub(1) / 3).max(1)
}

/// Seats each claimed issuer holds among the `retained` MGs of a federation.
///
/// The database stores no issuer, so each retained MG's issuer is the one
/// its own advertisement claims in this discovery run. A retained MG without
/// a current eligible advertisement counts toward no issuer.
fn retained_issuer_seats(
    candidates: &[EligibleMgCandidate],
    retained_service_pubkeys: &BTreeMap<secp256k1::XOnlyPublicKey, PublicKey>,
) -> BTreeMap<PublicKey, usize> {
    let retained = retained_service_pubkeys.values().collect::<BTreeSet<_>>();
    let mut issuer_seats = BTreeMap::new();
    for candidate in candidates {
        if retained.contains(&candidate.mg_id) {
            *issuer_seats.entry(candidate.claimed_issuer).or_insert(0) += 1;
        }
    }
    issuer_seats
}

/// Price budget and issuer cap of one randomized selection walk.
///
/// The walk fills `seats_to_fill` seats. Before each draw, [`Self::fitting`]
/// names the pool candidates that can still complete a seat set within the
/// budget and the cap; the walk draws one of them uniformly at random.
#[derive(Debug)]
pub(crate) struct SeatDraw {
    seats_to_fill: usize,
    /// Most the walk's seats may cost together, in millisatoshis: 1.5 times
    /// the round-robin set of `seats_to_fill` candidates not yet rejected.
    /// It only rises.
    budget_msats: u128,
    /// Most seats one claimed issuer may hold, retained seats included. It
    /// rises by one only while the candidates not yet rejected have too few
    /// distinct claimed issuers to fill the seats under it.
    issuer_cap: usize,
    /// Seats each claimed issuer holds among the seats this walk keeps.
    retained_issuer_seats: BTreeMap<PublicKey, usize>,
    /// Advertised price and claimed issuer of the seats this walk filled.
    seated: Vec<(u64, PublicKey)>,
}

impl SeatDraw {
    pub(crate) fn new(
        seats_to_fill: usize,
        federation_size: FederationSize,
        retained_issuer_seats: BTreeMap<PublicKey, usize>,
    ) -> Self {
        Self {
            seats_to_fill,
            budget_msats: 0,
            issuer_cap: issuer_seat_cap(federation_size),
            retained_issuer_seats,
            seated: Vec::new(),
        }
    }

    /// Current budget for the seats this walk fills, in millisatoshis.
    #[cfg(test)]
    pub(crate) fn budget_msats(&self) -> u128 {
        self.budget_msats
    }

    /// Current per-issuer seat cap.
    #[cfg(test)]
    pub(crate) fn issuer_cap(&self) -> usize {
        self.issuer_cap
    }

    /// Record a seat filled from a candidate with this price and issuer.
    pub(crate) fn seat(&mut self, price_msats: u64, issuer: PublicKey) {
        self.seated.push((price_msats, issuer));
    }

    /// Seats `issuer` holds: retained seats and seats this walk filled.
    fn held(&self, issuer: &PublicKey) -> usize {
        self.retained_issuer_seats.get(issuer).copied().unwrap_or(0)
            + self
                .seated
                .iter()
                .filter(|(_, seated)| seated == issuer)
                .count()
    }

    /// The set the round-robin walk would pick from the filled seats and
    /// `pool`: candidates bucketed by claimed issuer, buckets in issuer-key
    /// order, each bucket cheapest first, one seat per bucket per pass until
    /// `seats_to_fill` are taken. Returns its total and the indices of the
    /// pool candidates in it.
    fn round_robin(&self, pool: &[(u64, PublicKey)]) -> (u128, Vec<usize>) {
        let mut buckets = BTreeMap::<PublicKey, Vec<(u64, Option<usize>)>>::new();
        for &(price, issuer) in &self.seated {
            buckets.entry(issuer).or_default().push((price, None));
        }
        for (index, &(price, issuer)) in pool.iter().enumerate() {
            buckets
                .entry(issuer)
                .or_default()
                .push((price, Some(index)));
        }
        for bucket in buckets.values_mut() {
            bucket.sort_by_key(|&(price, _)| price);
        }
        let mut total = 0u128;
        let mut members = Vec::new();
        let mut taken = 0;
        'passes: for pass in 0.. {
            let mut any = false;
            for bucket in buckets.values() {
                let Some(&(price, member)) = bucket.get(pass) else {
                    continue;
                };
                any = true;
                total += u128::from(price);
                members.extend(member);
                taken += 1;
                if taken == self.seats_to_fill {
                    break 'passes;
                }
            }
            if !any {
                break;
            }
        }
        (total, members)
    }

    /// Indices of the `pool` candidates in the round-robin set the budget is
    /// taken from, or none when the pool cannot fill the remaining seats and
    /// no budget applies. The walk verifies their badges before the budget
    /// uses them, so an advertisement that will not verify cannot set it.
    pub(crate) fn baseline_members(&self, pool: &[(u64, PublicKey)]) -> Vec<usize> {
        if pool.len() < self.seats_to_fill - self.seated.len() {
            return Vec::new();
        }
        self.round_robin(pool).1
    }

    /// Indices of the `pool` candidates, given as advertised price and
    /// claimed issuer, that the walk may draw next.
    ///
    /// First the cap rises while the pool cannot fill the remaining seats
    /// under it at any price; another advertisement only adds room, so it
    /// never loosens the cap. Then the budget rises to 1.5 times the total of
    /// the round-robin set ([`Self::round_robin`]), whose pool members the
    /// walk has verified. For this draw alone the budget also covers the
    /// filled seats plus their cheapest completion under the cap if that is
    /// higher, so some candidate always fits; that completion may hold
    /// unverified candidates, so it does not raise the budget for later
    /// draws. A candidate fits when it is under the cap and the filled seats,
    /// the candidate, and the cheapest completion of the remaining seats from
    /// the rest of the pool under the cap cost at most the budget. When the pool is smaller than the seats left to fill the walk
    /// cannot complete, and every candidate fits, so the walk still examines
    /// the whole pool and reports how many seats verified.
    pub(crate) fn fitting(&mut self, pool: &[(u64, PublicKey)]) -> Vec<usize> {
        let remaining = self.seats_to_fill - self.seated.len();
        if pool.len() < remaining {
            return (0..pool.len()).collect();
        }
        let mut by_issuer = BTreeMap::<PublicKey, Vec<u64>>::new();
        for &(price, issuer) in pool {
            by_issuer.entry(issuer).or_default().push(price);
        }
        let held = by_issuer
            .keys()
            .map(|issuer| (*issuer, self.held(issuer)))
            .collect::<BTreeMap<_, _>>();
        let room = |cap: usize| {
            by_issuer
                .iter()
                .map(|(issuer, prices)| prices.len().min(cap.saturating_sub(held[issuer])))
                .sum::<usize>()
        };
        // The pool holds at least `remaining` candidates, so the cap stops
        // rising once every issuer has room for all of them.
        let mut cap = self.issuer_cap;
        while room(cap) < remaining {
            cap += 1;
        }
        self.issuer_cap = cap;

        let (baseline_msats, _) = self.round_robin(pool);
        let seated_msats = self
            .seated
            .iter()
            .map(|&(price, _)| u128::from(price))
            .sum::<u128>();
        let mut completion_prices = Vec::<u64>::new();
        for (issuer, prices) in &mut by_issuer {
            prices.sort_unstable();
            completion_prices.extend(prices.iter().take(cap.saturating_sub(self.held(issuer))));
        }
        completion_prices.sort_unstable();
        let cheapest_completion = seated_msats
            + completion_prices[..remaining]
                .iter()
                .map(|&price| u128::from(price))
                .sum::<u128>();
        // Only the verified round-robin set raises the budget for good. The
        // cheapest completion may hold unverified candidates, so it widens
        // this draw alone: were it kept, a dear candidate that later fails
        // its badge would leave its price as the budget.
        self.budget_msats = self.budget_msats.max(baseline_msats * 3 / 2);
        let budget_msats = self.budget_msats.max(cheapest_completion);

        let fitting = self.fitting_under_cap(pool, cap, seated_msats, remaining, budget_msats);
        debug_assert!(!fitting.is_empty(), "the cheapest completion fits");
        fitting
    }

    /// Indices of the cheapest completion of the remaining seats from the
    /// rest of `pool` under the current cap once candidate `drawn` is
    /// seated: the set that let it fit. The walk verifies its badges before
    /// seating `drawn`, so an advertisement that will not verify cannot make
    /// a dearer candidate fit.
    pub(crate) fn completion_members(&self, pool: &[(u64, PublicKey)], drawn: usize) -> Vec<usize> {
        let remaining = self.seats_to_fill - self.seated.len();
        let drawn_issuer = pool[drawn].1;
        let mut by_issuer = BTreeMap::<PublicKey, Vec<usize>>::new();
        for (index, (_, issuer)) in pool.iter().enumerate() {
            if index != drawn {
                by_issuer.entry(*issuer).or_default().push(index);
            }
        }
        let mut union = Vec::new();
        for (issuer, members) in &mut by_issuer {
            members.sort_by_key(|&index| pool[index].0);
            let free = self
                .issuer_cap
                .saturating_sub(self.held(issuer) + usize::from(*issuer == drawn_issuer));
            union.extend(members.iter().take(free).copied());
        }
        union.sort_by_key(|&index| pool[index].0);
        union.truncate(remaining.saturating_sub(1));
        union
    }

    /// Candidates that fit `budget_msats` under `cap`.
    ///
    /// The cheapest completion under a per-issuer cap is the cheapest
    /// `remaining - 1` candidates of the union of each issuer's cheapest
    /// candidates up to its free seats (a partition matroid, so this is
    /// exact). Taking candidate `x` uses one of its issuer's free seats: the
    /// union loses `x` when `x` is among those cheapest, and otherwise the
    /// issuer's last one.
    fn fitting_under_cap(
        &self,
        pool: &[(u64, PublicKey)],
        cap: usize,
        seated_msats: u128,
        remaining: usize,
        budget_msats: u128,
    ) -> Vec<usize> {
        let free = |issuer: &PublicKey| cap.saturating_sub(self.held(issuer));
        let mut by_issuer = BTreeMap::<PublicKey, Vec<usize>>::new();
        for (index, (_, issuer)) in pool.iter().enumerate() {
            by_issuer.entry(*issuer).or_default().push(index);
        }
        let mut union = Vec::new();
        for (issuer, members) in &mut by_issuer {
            members.sort_by_key(|&index| pool[index].0);
            union.extend(members.iter().take(free(issuer)).copied());
        }
        union.sort_by_key(|&index| pool[index].0);
        let mut union_position = vec![None; pool.len()];
        for (position, &index) in union.iter().enumerate() {
            union_position[index] = Some(position);
        }
        let mut union_prefix_msats = Vec::with_capacity(union.len() + 1);
        union_prefix_msats.push(0u128);
        for &index in &union {
            let last = *union_prefix_msats.last().expect("starts with zero");
            union_prefix_msats.push(last + u128::from(pool[index].0));
        }

        let completion = remaining - 1;
        if union.len() < remaining {
            return Vec::new();
        }
        let mut fitting = Vec::new();
        for (index, (price, issuer)) in pool.iter().enumerate() {
            let free = free(issuer);
            if free == 0 {
                continue;
            }
            let removed = if union_position[index].is_some() {
                index
            } else {
                by_issuer[issuer][free - 1]
            };
            let removed_position =
                union_position[removed].expect("the removed one is in the union");
            let completion_msats = if removed_position < completion {
                union_prefix_msats[completion + 1] - u128::from(pool[removed].0)
            } else {
                union_prefix_msats[completion]
            };
            if seated_msats + u128::from(*price) + completion_msats <= budget_msats {
                fitting.push(index);
            }
        }
        fitting
    }
}

/// Fill seats with candidates drawn at random within a price budget and a
/// per-issuer cap, verifying lazily.
///
/// Candidates claiming an issuer outside the verifier's trusted roots are
/// rejected first, without verifier work. [`SeatDraw`] holds the rules: a
/// claimed issuer may hold at most `max(1, (n - 1) / 3)` seats of the
/// federation of `n` the request names, `retained_issuer_seats` included,
/// unless the candidates not yet rejected have too few issuers to fill the
/// seats under that cap, and the budget is 1.5 times the set the former
/// round-robin walk would pick from those candidates. Before that set sets
/// the budget, its members' badges are verified and failures rejected, so
/// only valid badges set it; a verified member drawn later keeps its facts.
/// Likewise the cheapest completion that lets a drawn candidate fit is
/// verified before the candidate is seated; the walk keeps its draw while
/// that completion verifies and draws again only after a rejection, so every
/// fitting candidate is equally likely. Once a seat is filled, verified
/// candidates sharing its service key or badge holder are rejected at once,
/// so they neither set the budget nor complete a set.
/// Each drawn candidate leaves the pool and runs the checks in order: badge verification bound to the advertisement author and to
/// its claimed issuer, the duplicate service key, the duplicate badge
/// holder, then the live availability probe. A candidate failing any of
/// them is dropped with a typed rejection and the walk draws again, so a
/// stale advertisement costs its author the seat instead of poisoning the
/// sealed approval. The walk stops when the requested seat count is
/// verified-filled, the pool is exhausted, or the deadline expires; the
/// caller turns a shortfall into the typed partial-failure error.
/// `seats_to_fill` is the number of seats to fill, which during replacement
/// and transfer is smaller than the request's federation size.
/// `selected_service_pubkeys` and `selected_holders` hold the service keys
/// and badge holders of retained seats, which initial selection leaves
/// empty.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn select_mg_seats(
    verifier: &impl SelectionBadgeVerifier,
    prober: &impl SelectionAvailabilityProber,
    request: &MgSelectionRequest,
    fedimintd_dkg_version: &FedimintdDkgVersion,
    candidates: Vec<EligibleMgCandidate>,
    seats_to_fill: FederationSize,
    mut selected_service_pubkeys: BTreeMap<secp256k1::XOnlyPublicKey, PublicKey>,
    mut selected_holders: BTreeSet<PublicKey>,
    retained_issuer_seats: BTreeMap<PublicKey, usize>,
    deadline: Instant,
    rejected: &mut Vec<RejectedAdvertisement>,
    rng: &mut impl Rng,
) -> Vec<SelectedMgSeat> {
    let needed = usize::from(seats_to_fill.0);
    let mut draw = SeatDraw::new(needed, request.federation_size, retained_issuer_seats);
    // A claim naming an issuer outside the trusted roots can never verify.
    // Dropping it here, before the draw, keeps it out of the cap count and
    // the price budget too.
    let (mut pool, untrusted): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|candidate| verifier.trusts_issuer(&candidate.claimed_issuer));
    rejected.extend(
        untrusted
            .into_iter()
            .map(|candidate| RejectedAdvertisement {
                author: candidate.mg_id,
                reason: AdvertisementRejection::UntrustedClaimedIssuer,
            }),
    );
    // Badge facts of pool candidates verified for the budget before drawn.
    let mut verified: Vec<Option<VerifiedBadgeFacts>> = vec![None; pool.len()];
    // The candidate drawn for the next seat, kept while its cheapest
    // completion verifies. Each successful verification leaves the pool,
    // and so the fitting set, unchanged: drawing again would favour the
    // candidates whose completion was already verified.
    let mut drawn: Option<usize> = None;
    let mut seats = Vec::new();
    while seats.len() < needed {
        let offers = pool
            .iter()
            .map(|candidate| (candidate.advertised_price_msats, candidate.claimed_issuer))
            .collect::<Vec<_>>();
        // Only advertisements whose badges verify may set the budget, or make
        // a dearer candidate fit by completing the set cheaply. Verify the
        // round-robin set's unverified members, then the drawn candidate's
        // cheapest completion, one at a time, and draw again only after a
        // rejection changes the pool.
        let baseline = draw.baseline_members(&offers);
        if drawn.is_none() && baseline.iter().all(|&member| verified[member].is_some()) {
            let Some(&index) = draw.fitting(&offers).choose(rng) else {
                break;
            };
            drawn = Some(index);
        }
        let unverified = match drawn {
            None => baseline,
            Some(index) => draw.completion_members(&offers, index),
        }
        .into_iter()
        .find(|&member| verified[member].is_none());
        if let Some(member) = unverified {
            let badge = match verify_bound_badge(verifier, &pool[member], deadline).await {
                Ok(badge) => duplicate_of_seated(
                    &pool[member],
                    &badge,
                    &selected_service_pubkeys,
                    &selected_holders,
                )
                .map_or(Ok(badge), Err),
                Err(reason) => Err(reason),
            };
            match badge {
                Ok(badge) => verified[member] = Some(badge),
                Err(reason) => {
                    drawn = None;
                    let expired = matches!(reason, AdvertisementRejection::DeadlineExpired);
                    let candidate = pool.swap_remove(member);
                    verified.swap_remove(member);
                    rejected.push(RejectedAdvertisement {
                        author: candidate.mg_id,
                        reason,
                    });
                    if expired {
                        break;
                    }
                }
            }
            continue;
        }
        let index = drawn
            .take()
            .expect("a verified round-robin set leads to a draw");
        let candidate = pool.swap_remove(index);
        let cached = verified.swap_remove(index);
        let badge = match cached {
            Some(badge) => Ok(badge),
            None => verify_bound_badge(verifier, &candidate, deadline).await,
        };
        let badge = match badge {
            Ok(badge) => badge,
            Err(reason) => {
                // Only the candidate the deadline actually cut off is a typed
                // rejection; undrawn candidates were never reached and stay
                // out of the summary.
                let expired = matches!(reason, AdvertisementRejection::DeadlineExpired);
                rejected.push(RejectedAdvertisement {
                    author: candidate.mg_id,
                    reason,
                });
                if expired {
                    break;
                }
                continue;
            }
        };
        if let Some(reason) = duplicate_of_seated(
            &candidate,
            &badge,
            &selected_service_pubkeys,
            &selected_holders,
        ) {
            rejected.push(RejectedAdvertisement {
                author: candidate.mg_id,
                reason,
            });
            continue;
        }
        // Probe after the duplicate checks so a candidate that can never seat
        // is not dialed at all.
        if let Err(reason) =
            probe_reached_candidate(prober, &candidate, request, fedimintd_dkg_version, deadline)
                .await
        {
            let expired = matches!(reason, AdvertisementRejection::DeadlineExpired);
            rejected.push(RejectedAdvertisement {
                author: candidate.mg_id,
                reason,
            });
            if expired {
                break;
            }
            continue;
        }
        selected_service_pubkeys.insert(candidate.locator.service_pubkey, candidate.mg_id);
        selected_holders.insert(badge.holder);
        draw.seat(candidate.advertised_price_msats, candidate.claimed_issuer);
        // A candidate verified before this seat may share its service key or
        // badge holder and so can never seat. Reject it now, before it sets
        // the budget or completes a set it can never join.
        for member in (0..pool.len()).rev() {
            let Some(badge) = &verified[member] else {
                continue;
            };
            if let Some(reason) = duplicate_of_seated(
                &pool[member],
                badge,
                &selected_service_pubkeys,
                &selected_holders,
            ) {
                let duplicate = pool.swap_remove(member);
                verified.swap_remove(member);
                rejected.push(RejectedAdvertisement {
                    author: duplicate.mg_id,
                    reason,
                });
            }
        }
        seats.push(SelectedMgSeat {
            candidate: VerifiedCandidate {
                mg_id: candidate.mg_id,
                api_endpoints: candidate.api_endpoints,
                locator: candidate.locator,
                advertised_price_msats: candidate.advertised_price_msats,
                availability: candidate.availability,
                issued_at: candidate.issued_at,
                expires_at: candidate.expires_at,
                badge,
            },
            provenance: SeatProvenance::FediAttested,
        });
    }
    seats
}

/// Why a verified candidate can never seat beside the seats already taken:
/// its service key or its badge holder belongs to one of them.
fn duplicate_of_seated(
    candidate: &EligibleMgCandidate,
    badge: &VerifiedBadgeFacts,
    selected_service_pubkeys: &BTreeMap<secp256k1::XOnlyPublicKey, PublicKey>,
    selected_holders: &BTreeSet<PublicKey>,
) -> Option<AdvertisementRejection> {
    if let Some(&selected_mg) = selected_service_pubkeys.get(&candidate.locator.service_pubkey) {
        return Some(AdvertisementRejection::DuplicateServicePubkey { selected_mg });
    }
    selected_holders
        .contains(&badge.holder)
        .then_some(AdvertisementRejection::DuplicateBadgeHolder)
}

/// Verify embedded envelopes until one authentic badge seats the candidate.
///
/// The subject binding is the security point of registry selection: a valid
/// badge stolen from another operator's advertisement names that operator's
/// service key as its subject and must fail here. The claimed-issuer
/// equality keeps the untrusted issuer claim the cap counts honest: a
/// candidate that claimed one issuer but verifies under another is dropped
/// rather than seated against the wrong issuer's cap. When no examined envelope seats the
/// candidate, the reported reason is the first failure in examination
/// order, except that a verified-but-issuer-mismatched badge is decisive
/// and overrides earlier failures.
async fn verify_bound_badge(
    verifier: &impl SelectionBadgeVerifier,
    candidate: &EligibleMgCandidate,
    deadline: Instant,
) -> Result<VerifiedBadgeFacts, AdvertisementRejection> {
    let mut first_failure = None;
    for envelope in candidate
        .holder_authorizations
        .iter()
        .take(MG_ADVERTISEMENT_MAX_HOLDER_AUTHORIZATIONS)
    {
        if Instant::now() >= deadline {
            return Err(AdvertisementRejection::DeadlineExpired);
        }
        match verifier.verify_badge(envelope).await {
            Ok(facts) => {
                if facts.subject != candidate.mg_id {
                    first_failure.get_or_insert(AdvertisementRejection::SubjectMismatch);
                } else if facts.issuer != candidate.claimed_issuer {
                    // A verified, author-bound badge under a different issuer
                    // than the claimed one is the decisive reason this
                    // candidate cannot seat; it overrides earlier envelopes'
                    // failures instead of being masked by them.
                    first_failure = Some(AdvertisementRejection::ClaimedIssuerMismatch);
                } else {
                    return Ok(facts);
                }
            }
            Err(error) => {
                first_failure.get_or_insert(AdvertisementRejection::BadgeRejected(error));
            }
        }
    }
    // Discovery eligibility rejects an advertisement with no embedded
    // envelope, so the examined prefix is non-empty here.
    Err(first_failure.expect("non-empty envelope prefix records a failure"))
}

/// Probe one verified, non-duplicate candidate's live availability under a
/// per-candidate budget capped by the walk deadline.
///
/// Only a probe the walk deadline actually cut off is `DeadlineExpired` (the
/// caller stops the walk); a probe that merely exhausted its own budget is a
/// per-candidate `ProbeFailed` rejection and the walk continues. The live
/// response is checked with the same predicate formation applies at quote
/// time, so selection cannot seat a candidate quoting would reject.
async fn probe_reached_candidate(
    prober: &impl SelectionAvailabilityProber,
    candidate: &EligibleMgCandidate,
    request: &MgSelectionRequest,
    fedimintd_dkg_version: &FedimintdDkgVersion,
    deadline: Instant,
) -> Result<(), AdvertisementRejection> {
    if Instant::now() >= deadline {
        return Err(AdvertisementRejection::DeadlineExpired);
    }
    let budget = Instant::now()
        .checked_add(MG_SELECTION_PROBE_TIMEOUT)
        .map_or(deadline, |cutoff| cutoff.min(deadline));
    let timer = sleep_until(budget);
    let probe = prober.probe(&candidate.locator);
    futures::pin_mut!(timer, probe);
    let outcome = match select(timer, probe).await {
        // Polling the budget timer first makes expiry win simultaneous
        // readiness, mirroring the preview's absolute-deadline discipline.
        Either::Left(((), _probe)) => {
            return Err(if Instant::now() >= deadline {
                AdvertisementRejection::DeadlineExpired
            } else {
                AdvertisementRejection::ProbeFailed {
                    message: "live availability probe timed out".to_owned(),
                }
            });
        }
        Either::Right((outcome, _timer)) => outcome,
    };
    match outcome {
        LiveProbeOutcome::Skipped => Ok(()),
        LiveProbeOutcome::Unreachable(message) => {
            Err(AdvertisementRejection::ProbeFailed { message })
        }
        LiveProbeOutcome::NoGuardianTransfer => Err(AdvertisementRejection::LiveNoGuardianTransfer),
        LiveProbeOutcome::Available(availability) => match_requested_availability(
            &availability,
            request.federation_size,
            &request.fedimintd_versions,
            fedimintd_dkg_version,
            request.plan,
        )
        .map(|_availability| ())
        .map_err(AdvertisementRejection::from),
    }
}
