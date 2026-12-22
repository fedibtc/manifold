//! Status and federation metadata messages.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;

use fedi_decentralized_services::domain::{
    MG_SEAT_BINDINGS_MAX_COUNT, MgPeerAttestation, SeatEndpointProof,
};
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use stability_pool_common::{Account, AccountId, AccountType};

use crate::{
    FaId, FedimintStats, GatewayApiUrl, GuardianCode, InviteCode, MetaConsensusBase, MetaFieldKey,
    MetaFieldValue, SeatHealth, SeatId, Timestamp, ValidUntilDate,
};

/// Request for DKG or running federation status.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetStatusRequest {
    /// Freshness challenge timestamp (±1h window, SPEC-signed-envelopes).
    pub ts: Timestamp,

    /// Federation Ambassador identity.
    #[serde(rename = "fi_id")]
    pub fa_id: FaId,

    /// Seat being queried.
    pub seat_id: SeatId,
}

/// Overall DKG or federation status.
///
/// `Display` emits the canonical cross-program wire status strings
/// (SPEC-fa-rpc boundary), not the Rust variant names.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq, strum::Display)]
pub enum ServiceStatus {
    /// Seat has no durable formation and no live ceremony.
    #[strum(serialize = "new")]
    New,

    /// DKG is in process.
    #[strum(serialize = "DKG in process")]
    DkgInProcess,

    /// A formed record exists but the guardian's final data directory is absent.
    #[strum(serialize = "guardian data loss")]
    DataLoss,

    /// Federation is formed.
    #[strum(serialize = "running")]
    Running,

    /// Seat was decommissioned by the operator (an `InfiniteBestEffort` seat
    /// never expires, so only the operator ends it).
    #[strum(serialize = "decommissioned")]
    Decommissioned,

    /// Bought seat is pulling a guardian from another MG under an FA grant.
    #[strum(serialize = "awaiting transfer")]
    AwaitingTransfer,

    /// The guardian moved to another MG; this seat is stopped for good and
    /// still holds the guardian data.
    #[strum(serialize = "transferred")]
    Transferred,

    /// A transferred seat whose guardian data and backup were deleted.
    #[strum(serialize = "removed")]
    Removed,
}

/// Extra status data specific to the current status. The MG projects its
/// finer-grained lifecycle onto the canonical wire status and carries
/// the status-specific info here.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub enum StatusDetail {
    /// Guardian code generated.
    GuardianCode(GuardianCode),

    /// DKG-specific status data.
    Dkg(DkgStatusInfo),

    /// Running or in-grace federation status data.
    Federation(FederationStatusInfo),

    /// Suspended for non-payment.
    Suspended(SuspendedStatusInfo),

    /// Deleted for non-payment, or operator-decommissioned.
    Ended(EndedStatusInfo),

    /// No additional detail is available yet.
    None,
}

/// DKG-specific status information.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct DkgStatusInfo {
    /// Peer connection information.
    pub peer_connections: Vec<PeerConnectionInfo>,
}

/// Information about a peer connection during DKG.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct PeerConnectionInfo {
    /// Peer identifier, provisional until the domain type exists.
    pub peer_id: String,

    /// Whether this peer is connected.
    pub connected: bool,

    /// Latency in milliseconds, if known.
    pub latency_ms: Option<u64>,
}

/// Running (or in-grace) federation status information.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct FederationStatusInfo {
    /// Date paid through.
    pub valid_until_date: Option<ValidUntilDate>,

    /// Federation invite code, once running.
    pub invite_code: Option<InviteCode>,

    /// Guardian peer connections and latencies.
    pub peer_connections: Vec<PeerConnectionInfo>,

    /// Whether the seat is in the post-`valid_until` grace window.
    pub in_grace: bool,

    /// Grace deadline, when `in_grace`.
    pub grace_deadline: Option<Timestamp>,
}

/// Status info for a suspended-for-non-payment seat.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct SuspendedStatusInfo {
    /// When the seat was suspended.
    pub suspended_since: Timestamp,

    /// Deadline after which a suspended seat is deleted.
    pub retention_deadline: Timestamp,
}

/// Why a seat reached a terminal state.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq, strum::Display)]
pub enum EndedReason {
    /// Deleted after the non-payment retention window elapsed.
    DeletedForNoPayment,

    /// Stopped by the operator.
    Decommissioned,
}

/// Status info for a terminal (deleted or decommissioned) seat.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct EndedStatusInfo {
    /// Why the seat ended.
    pub reason: EndedReason,

    /// When it ended.
    pub at: Timestamp,

    /// Optional operator note (e.g. decommission reason).
    pub note: Option<String>,
}

/// Response containing DKG or running federation status.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetStatusResponse {
    /// Overall status.
    pub status: ServiceStatus,

    /// Additional status-specific information.
    pub detail: StatusDetail,

    /// Seat-health marker: not `Healthy` while the seat's `fedimintd` is not
    /// serving, so the FA can tell "retry shortly" from "stuck". `None` where
    /// no child should exist: pre-`Confirmed`, `Suspended` (intentionally
    /// stopped), and terminal states.
    pub seat_health: Option<SeatHealth>,

    /// The published minimum Fedi fee this MG would record with a new
    /// guardian-fee rate, in ppm. Zero means that none is published. `None`
    /// comes from an MG that predates the minimum and votes for the rate alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_fedi_fee_ppm: Option<u64>,
}

/// Request for a running seat's federation invite code.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetInviteCodeRequest {
    /// Freshness challenge timestamp (±1h window, SPEC-signed-envelopes).
    pub ts: Timestamp,

    /// Federation Ambassador identity.
    #[serde(rename = "fi_id")]
    pub fa_id: FaId,

    /// Seat being queried.
    pub seat_id: SeatId,
}

/// Response containing the federation invite code.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetInviteCodeResponse {
    /// Federation invite code. Available once the seat is `Running`.
    pub invite_code: InviteCode,
}

/// Request for the running seat's MG peer attestation.
///
/// This is FA/seat-scoped maintenance data. External verifiers and FLIP read
/// the authoritative bindings out of the `fedi:fman_seat_bindings` consensus
/// metadata the FA assembles from these responses, never from the FA's own
/// word ([`SPEC-federation-trust-directory`](../../domain/specs/SPEC-federation-trust-directory.md)).
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetPeerAttestationRequest {
    /// Freshness challenge timestamp (±1h window, SPEC-signed-envelopes).
    pub ts: Timestamp,

    /// Federation Ambassador identity.
    #[serde(rename = "fi_id")]
    pub fa_id: FaId,

    /// Running seat being attested.
    pub seat_id: SeatId,
}

/// Response containing the running seat's MG peer attestation.
///
/// The returned signed object can be stored for FA recovery or diagnostics,
/// and is the input the FA assembles the directory from, but it is not itself
/// the federation-eligibility trust-material source for FLIP.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetPeerAttestationResponse {
    /// MG-signed binding between this service identity and its Fedimint peer.
    #[serde(rename = "fman_peer_attestation")]
    pub mg_peer_attestation: MgPeerAttestation,

    /// Endpoint-key endorsement used when admitting the binding to consensus.
    pub seat_endpoint_proof: SeatEndpointProof,
}

/// Request to set a federation metadata field.
///
/// The MG serves only keys in its compiled validator set, so this is a
/// proposal rather than a write. `fedi:fman_seat_bindings` has cross-component
/// semantics: after DKG the FA must submit the exact same canonical directory
/// through every running seat, because the value becomes consensus only once
/// threshold guardians have submitted byte-identical bytes
/// ([`SPEC-federation-trust-directory`](../../domain/specs/SPEC-federation-trust-directory.md)).
/// All whole-object mutations use the guarded merge/rebase protocol in
/// [`SPEC-fa-metadata-maintenance`](../../mg/specs/SPEC-fa-metadata-maintenance.md).
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct SetMetaFieldRequest {
    /// Freshness challenge timestamp (±1h window, SPEC-signed-envelopes).
    pub ts: Timestamp,

    /// Federation Ambassador identity.
    #[serde(rename = "fi_id")]
    pub fa_id: FaId,

    /// Seat being modified.
    pub seat_id: SeatId,

    /// Exact consensus occurrence on which this read-modify-write is based:
    /// the meta module's monotone revision together with the raw object.
    ///
    /// A stale request is refused rather than merged into a newer object. The
    /// FA must reread consensus, rebase the same typed mutation, and retry.
    /// Byte-identical content readopted later carries a fresh revision and so
    /// a fresh base; a request bound to the earlier occurrence stays stale.
    pub expected_base: MetaConsensusBase,

    /// Metadata field key.
    pub key: MetaFieldKey,

    /// Metadata field value.
    pub value: MetaFieldValue,

    /// With the guardian-fee rate, the published minimum Fedi fee to record, in
    /// ppm. Zero means that none is published. An MG that knows another value
    /// refuses before it votes, so what it votes for depends only on the request
    /// and the base. An FA that predates the field omits it, and the MG then
    /// leaves the recorded minimum alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_fedi_fee_ppm: Option<u64>,
}

/// Response to a metadata update request. Success acknowledges one guardian
/// vote submission, not threshold consensus adoption; callers must read the
/// live consensus value back.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Default, Eq, PartialEq)]
pub struct SetMetaFieldResponse;

/// Ask one guardian to store a gateway in its local LNv2 module.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RegisterGatewayRequest {
    /// Envelope timestamp.
    pub ts: Timestamp,

    /// Federation Ambassador identity bound to the seat.
    #[serde(rename = "fi_id")]
    pub fa_id: FaId,

    /// MG seat whose guardian should register the gateway.
    pub seat_id: SeatId,

    /// Client-reachable LNv2 gateway API URL.
    pub gateway_api: GatewayApiUrl,
}

/// Result of registering one gateway with one guardian.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RegisterGatewayResponse {
    /// Whether this call inserted a new URL; false means it was already present.
    pub was_added: bool,
}

/// Full payer-compatible account for one guardian-fee recipient.
///
/// The wrapper makes the fee-account domain explicit at the protocol boundary
/// while preserving the stability-pool module's exact JSON shape. Construction
/// and deserialization reject every account except a single-signature
/// `BtcDepositor` account.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
#[serde(try_from = "Account", into = "Account")]
pub struct GuardianFeeAccount(Account);

impl GuardianFeeAccount {
    /// Return the canonical stability-pool account identifier.
    #[must_use]
    pub fn account_id(&self) -> String {
        self.0.id().to_string()
    }

    /// Borrow the validated full stability-pool account.
    #[must_use]
    pub fn as_account(&self) -> &Account {
        &self.0
    }

    /// Consume the protocol wrapper at the MG policy boundary.
    #[must_use]
    pub fn into_account(self) -> Account {
        self.0
    }
}

impl TryFrom<Account> for GuardianFeeAccount {
    type Error = GuardianFeeAccountError;

    fn try_from(account: Account) -> Result<Self, Self::Error> {
        if account.acc_type() != AccountType::BtcDepositor || account.as_single().is_none() {
            return Err(GuardianFeeAccountError);
        }
        Ok(Self(account))
    }
}

impl From<GuardianFeeAccount> for Account {
    fn from(account: GuardianFeeAccount) -> Self {
        account.0
    }
}

/// A fee recipient account was not a single-signature `BtcDepositor` account.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("guardian-fee account must be a single-signature BtcDepositor account")]
pub struct GuardianFeeAccountError;

/// One recipient of the federation's guardian-fee remittances.
///
/// The MG chooses the metadata version; it is not FA-selectable.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GuardianFeeRecipient {
    /// Complete validated account descriptor.
    pub account: GuardianFeeAccount,

    /// This account's share of guardian-fee remittances.
    pub weight: u64,
}

impl GuardianFeeRecipient {
    /// Construct the only self-consistent wire entry for an account.
    #[must_use]
    pub fn new(account: GuardianFeeAccount, weight: u64) -> Self {
        Self { account, weight }
    }
}

/// Maximum weighted-recipient list length accepted by the payer.
pub const MAX_GUARDIAN_FEE_RECIPIENTS: usize = 32;
/// Maximum canonical bytes for one validated full account.
pub const MAX_GUARDIAN_FEE_ACCOUNT_BYTES: usize = 256;
/// Maximum canonical bytes for the complete versioned recipient value.
pub const MAX_GUARDIAN_FEE_RECIPIENT_LIST_BYTES: usize = 8_192;
/// Metadata key holding the guardian-fee send rate.
pub const GUARDIAN_FEE_SEND_PPM_META_FIELD_KEY: &str = "fedi:guardian_fee_send_ppm";
/// Metadata key holding the fixed weighted recipient list.
pub const GUARDIAN_FEE_RECIPIENTS_META_FIELD_KEY: &str = "fedi:guardian_fee_remittance_account";
/// Metadata key holding Fedi's minimum fee ([`FediMinFee`]).
pub const FEDI_MIN_FEE_META_FIELD_KEY: &str = "fedi:fedi_min_fee";
/// Maximum canonical bytes for one [`FediMinFee`] value.
pub const MAX_FEDI_MIN_FEE_BYTES: usize = 256;

/// The guardian-fee rate a new federation starts at, in ppm, unless the
/// published lowest rate is higher.
pub const DEFAULT_GUARDIAN_FEE_SEND_PPM: u32 = 5_000;

/// Fixed FA share in the Manifold MVP policy.
pub const FA_GUARDIAN_FEE_WEIGHT: u64 = 4;
/// Fixed share for each accepted guardian.
pub const GUARDIAN_GUARDIAN_FEE_WEIGHT: u64 = 1;
/// Fixed weight for the Guardian Verification Fee.
pub const GUARDIAN_VERIFICATION_FEE_WEIGHT: u64 = 1;

/// Fedi's minimum fee as recorded in federation metadata.
///
/// Payers give `account_id` at least `min_ppm` of payment volume and split the
/// rest of the fee between the other recipients by weight. A `min_ppm` above
/// the send rate is valid: the whole fee then goes to `account_id`. Zero is
/// what a minimum becomes once Fedi no longer publishes one: it guarantees
/// nothing, and the account still names who is owed what payers collected.
#[derive(serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FediMinFee {
    version: u16,
    /// The recipient the minimum belongs to.
    #[serde(with = "account_id_string")]
    pub account_id: AccountId,
    /// Minimum share of payment volume, in parts per million.
    pub min_ppm: u64,
}

/// A value that is not the canonical version-1 [`FediMinFee`] encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("Fedi minimum-fee metadata is not a canonical version-1 value")]
pub struct FediMinFeeError;

impl FediMinFee {
    const VERSION: u16 = 1;

    #[must_use]
    pub fn new(account_id: AccountId, min_ppm: u64) -> Self {
        Self {
            version: Self::VERSION,
            account_id,
            min_ppm,
        }
    }

    /// Encode the exact metadata value every guardian votes for.
    pub fn canonical_string(&self) -> Result<String, FediMinFeeError> {
        serde_json_canonicalizer::to_string(self).map_err(|_| FediMinFeeError)
    }

    /// Parse a metadata value, refusing any encoding but the canonical one.
    pub fn parse_canonical(value: &str) -> Result<Self, FediMinFeeError> {
        if value.len() > MAX_FEDI_MIN_FEE_BYTES {
            return Err(FediMinFeeError);
        }
        let parsed: Self = serde_json::from_str(value).map_err(|_| FediMinFeeError)?;
        if parsed.version != Self::VERSION || parsed.canonical_string()? != value {
            return Err(FediMinFeeError);
        }
        Ok(parsed)
    }
}

/// The [`FediMinFee`] that metadata `fields` must carry together with the rate
/// `send_ppm`, given the published `min_fedi_fee_ppm` (zero if none is) and
/// Fedi's `account_id`.
///
/// `None` leaves the metadata as it is: Fedi's weighted share reaches the
/// minimum and none was recorded, or the recipient list does not pay
/// `account_id`. A minimum recorded earlier is always brought up to date.
#[must_use]
pub fn fedi_min_fee_for_rate(
    fields: &BTreeMap<String, serde_json::Value>,
    account_id: AccountId,
    send_ppm: u64,
    min_fedi_fee_ppm: u64,
) -> Option<FediMinFee> {
    let share_is_below = fedi_share_is_below(fields, account_id, send_ppm, min_fedi_fee_ppm)?;
    (share_is_below || fields.contains_key(FEDI_MIN_FEE_META_FIELD_KEY))
        .then(|| FediMinFee::new(account_id, min_fedi_fee_ppm))
}

/// Whether the weighted share of `account_id` at the rate `send_ppm` is below
/// `min_fedi_fee_ppm`. `None` if the recipient list in `fields` does not pay
/// that account.
#[must_use]
pub fn fedi_share_is_below(
    fields: &BTreeMap<String, serde_json::Value>,
    account_id: AccountId,
    send_ppm: u64,
    min_fedi_fee_ppm: u64,
) -> Option<bool> {
    let list = fields
        .get(GUARDIAN_FEE_RECIPIENTS_META_FIELD_KEY)?
        .as_str()?;
    let list: ParsedGuardianFeeRecipientList = serde_json::from_str(list).ok()?;
    let weights = |only: Option<AccountId>| -> u128 {
        list.recipients
            .iter()
            .filter(|recipient| only.is_none_or(|id| recipient.account.as_account().id() == id))
            .map(|recipient| u128::from(recipient.weight))
            .sum()
    };
    let fedi_weight = weights(Some(account_id));
    (0 < fedi_weight)
        .then(|| u128::from(send_ppm) * fedi_weight < u128::from(min_fedi_fee_ppm) * weights(None))
}

#[derive(serde::Deserialize)]
struct ParsedGuardianFeeRecipientList {
    recipients: Vec<GuardianFeeRecipient>,
}

mod account_id_string {
    use serde::{Deserialize as _, Deserializer, Serializer, de::Error as _};
    use stability_pool_common::AccountId;

    pub(super) fn serialize<S: Serializer>(id: &AccountId, out: S) -> Result<S::Ok, S::Error> {
        out.collect_str(id)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<AccountId, D::Error> {
        String::deserialize(input)?
            .parse()
            .map_err(D::Error::custom)
    }
}

#[derive(serde::Serialize)]
struct GuardianFeeRecipientList<'a> {
    version: u16,
    recipients: &'a [GuardianFeeRecipient],
}

/// Why a recipient vector cannot be encoded into the version-1 metadata shape.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum GuardianFeeRecipientListError {
    #[error("guardian-fee recipient count must be between 1 and 32")]
    InvalidCount,
    #[error("guardian-fee recipient account exceeds the canonical byte cap")]
    AccountTooLarge,
    #[error("guardian-fee recipient weight must be positive and the total must not overflow")]
    InvalidWeight,
    #[error("guardian-fee recipients must be unique and strictly sorted by account id")]
    NotCanonical,
    #[error("guardian-fee recipient metadata could not be canonicalized")]
    Encoding,
    #[error("guardian-fee recipient metadata exceeds the canonical byte cap")]
    ListTooLarge,
}

/// Validate and encode the exact weighted-recipient metadata contract.
pub fn canonical_guardian_fee_recipient_list(
    recipients: &[GuardianFeeRecipient],
) -> Result<String, GuardianFeeRecipientListError> {
    if recipients.is_empty() || recipients.len() > MAX_GUARDIAN_FEE_RECIPIENTS {
        return Err(GuardianFeeRecipientListError::InvalidCount);
    }
    let mut previous = None;
    let mut total = 0_u64;
    for recipient in recipients {
        let account_bytes = serde_json_canonicalizer::to_vec(recipient.account.as_account())
            .map_err(|_| GuardianFeeRecipientListError::Encoding)?;
        if account_bytes.len() > MAX_GUARDIAN_FEE_ACCOUNT_BYTES {
            return Err(GuardianFeeRecipientListError::AccountTooLarge);
        }
        let id = recipient.account.as_account().id();
        if previous.as_ref().is_some_and(|previous| previous >= &id) {
            return Err(GuardianFeeRecipientListError::NotCanonical);
        }
        previous = Some(id);
        total = total
            .checked_add(recipient.weight)
            .filter(|_| recipient.weight != 0)
            .ok_or(GuardianFeeRecipientListError::InvalidWeight)?;
    }
    if total == 0 {
        return Err(GuardianFeeRecipientListError::InvalidWeight);
    }
    let bytes = serde_json_canonicalizer::to_vec(&GuardianFeeRecipientList {
        version: 1,
        recipients,
    })
    .map_err(|_| GuardianFeeRecipientListError::Encoding)?;
    if bytes.len() > MAX_GUARDIAN_FEE_RECIPIENT_LIST_BYTES {
        return Err(GuardianFeeRecipientListError::ListTooLarge);
    }
    String::from_utf8(bytes).map_err(|_| GuardianFeeRecipientListError::Encoding)
}

/// FA proposal for the immutable formation metadata bundle.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct ProposeFormationMetaRequest {
    /// Freshness challenge timestamp (±1h window, SPEC-signed-envelopes).
    pub ts: Timestamp,

    /// Federation Ambassador identity.
    #[serde(rename = "fi_id")]
    pub fa_id: FaId,

    /// Seat whose guardian casts this vote.
    pub seat_id: SeatId,

    /// Exact consensus object on which this formation write is based.
    pub expected_base: MetaConsensusBase,

    /// Attestations paired with their API-endpoint-key endorsements. Each MG
    /// independently constructs the canonical seat-binding directory.
    #[serde(deserialize_with = "deserialize_formation_seat_bindings")]
    pub seat_bindings: Vec<FormationSeatBinding>,

    /// Residual FA recipient account for the fixed fee split.
    #[serde(rename = "fi_fee_account")]
    pub fa_fee_account: GuardianFeeAccount,

    /// Deployment-pinned Guardian Verification Fee account every MG must
    /// match before voting.
    /// The FA states the expected configuration; it does not choose the account.
    pub guardian_verification_fee_account: GuardianFeeAccount,

    /// Guardian-fee send rate in parts per million.
    pub send_ppm: u64,
}

/// One prospective federation peer's signed identity binding and endpoint-key
/// endorsement.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct FormationSeatBinding {
    /// MG-signed identity and fee-account binding for this prospective peer.
    pub attestation: MgPeerAttestation,
    /// Proof that the final-config endpoint key endorses the attestation.
    pub endpoint_proof: SeatEndpointProof,
}

fn deserialize_formation_seat_bindings<'de, D>(
    deserializer: D,
) -> Result<Vec<FormationSeatBinding>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct BoundedSeatBindingsVisitor;

    impl<'de> Visitor<'de> for BoundedSeatBindingsVisitor {
        type Value = Vec<FormationSeatBinding>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {MG_SEAT_BINDINGS_MAX_COUNT} formation seat bindings"
            )
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut bindings = Vec::with_capacity(
                seq.size_hint()
                    .unwrap_or_default()
                    .min(MG_SEAT_BINDINGS_MAX_COUNT),
            );
            while bindings.len() < MG_SEAT_BINDINGS_MAX_COUNT {
                let Some(binding) = seq.next_element()? else {
                    return Ok(bindings);
                };
                bindings.push(binding);
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom(format_args!(
                    "formation seat bindings exceed maximum count {MG_SEAT_BINDINGS_MAX_COUNT}"
                )));
            }
            Ok(bindings)
        }
    }

    deserializer.deserialize_seq(BoundedSeatBindingsVisitor)
}

/// Response to a formation metadata submission. Success acknowledges one
/// guardian vote submission, not threshold consensus adoption.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Default, Eq, PartialEq)]
pub struct ProposeFormationMetaResponse;

/// Request for the FA Stats figures this seat's guardian reports.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetFedimintStatsRequest {
    /// Freshness challenge timestamp (±1h window, SPEC-signed-envelopes).
    pub ts: Timestamp,

    /// Federation Ambassador identity.
    #[serde(rename = "fi_id")]
    pub fa_id: FaId,

    /// Seat being queried.
    pub seat_id: SeatId,
}

/// The FA Stats figures this seat's guardian reports.
#[derive(serde::Deserialize, serde::Serialize, Clone, Debug, Eq, PartialEq)]
pub struct GetFedimintStatsResponse {
    pub stats: FedimintStats,
}
