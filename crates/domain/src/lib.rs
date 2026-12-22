//! Domain types and data shapes for decentralized federation.
//!
//! Several wrappers here are still provisional protocol placeholders. They are
//! expected to move toward PeerBadge SDK types and canonical binary
//! representations as the cross-component contracts settle.

mod federation_config;
mod gateway;
mod guardian_reports;
mod mg_federation_directory;
mod mg_peer_attestation;
mod mg_seat_bindings;
mod rollout;
mod setup_payment_federations;
mod signed_json;
pub mod test_support;
mod trust_score;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

pub use federation_config::{
    FEDERATION_CONFIG_HASH_DOMAIN_SEPARATOR, FederationConfigError, FederationSeat,
    FederationSeats, consensus_threshold, federation_config_hash, federation_id, federation_seats,
    has_byo_guardians, parse_protocol_peer_id, protocol_peer_id,
};
pub use gateway::{GatewayApiUrl, InvalidGatewayApiUrl};
pub use guardian_reports::GuardianReports;
pub use mg_federation_directory::{
    GetMgTrustMaterialRequest, GetMgTrustMaterialResponse, MG_API_URL_MAX_BYTES,
    MG_API_URLS_MAX_COUNT, MG_API_URLS_MAX_VALUE_BYTES, MG_API_URLS_META_FIELD_KEY,
    MG_HOLDER_AUTHORIZATION_MAX_FUTURE_SKEW_SECS, MG_TRUST_MATERIAL_CANONICAL_TYPE,
    MG_TRUST_MATERIAL_MAX_AGE_SECS, MG_TRUST_MATERIAL_MAX_FUTURE_SKEW_SECS,
    MG_TRUST_MATERIAL_MAX_HOLDER_AUTHORIZATIONS, MG_TRUST_MATERIAL_MAX_RESPONSE_BYTES,
    MG_TRUST_MATERIAL_SIGNATURE_DOMAIN_SEPARATOR, MgApiUrlsMetadata, MgApiUrlsMetadataError,
    MgTrustMaterial, MgTrustMaterialVerificationError, validate_mg_api_url,
};
pub use mg_peer_attestation::{
    MG_PEER_ATTESTATION_CANONICAL_TYPE, MG_PEER_ATTESTATION_SIGNATURE_DOMAIN_SEPARATOR,
    MG_SEAT_ENDPOINT_PROOF_DOMAIN, MgPeerAttestation, MgPeerAttestationStatement,
    MgPeerAttestationVerificationError, SeatEndpointProof,
};
pub use mg_seat_bindings::{
    MG_SEAT_BINDINGS_MAX_COUNT, MG_SEAT_BINDINGS_MAX_VALUE_BYTES, MG_SEAT_BINDINGS_META_FIELD_KEY,
    MgSeatBindings, MgSeatBindingsError, VerifiedSeatBinding,
};
pub use peerbadge_protocol::{ProtocolV1, SchnorrSignatureProof};
pub use rollout::{
    InvalidRolloutFeature, InvalidRolloutSchedule, ROLLOUT_FEATURE_NAME_MAX_BYTES,
    ROLLOUT_MAX_FEATURES, ROLLOUT_MAX_POINTS, RolloutDraw, RolloutFeature, RolloutPoint,
    RolloutSchedule, Rollouts, SEAT_RUNTIME_ROLLOUT, TooManyRolloutFeatures,
};
pub use setup_payment_federations::{
    AdmittedFeaturePolicy, AdmittedSetupPaymentFederations, DEFAULT_MAX_SEATS_PER_MG,
    DEFAULT_SEAT_DISK_GB, DEFAULT_SEAT_DISK_GB_BTRFS, DEFAULT_SEAT_MEMORY_BUDGET_MIB,
    DEFAULT_SEAT_MONTHLY_DATA_GB, DEFAULT_SEAT_UNLOCK_PER_WEEK, DEFAULT_SEAT_UNLOCK_START_SEATS,
    DEFAULT_SETUP_PAYMENT_MIN_FEDI_FEE_PPM, DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM,
    FeatureConfigContent, FeaturePolicy, MaxPressurePercent, MaxPressureWindows, MgVersion,
    MinUptimePercent, PolicyContentError, SETUP_PAYMENT_ALEPH_IDLE_ROUND_DELAY_MS_RANGE,
    SETUP_PAYMENT_FEDERATION_INVITE_MAX_BYTES, SETUP_PAYMENT_FEDERATIONS_MAX_CONTENT_BYTES,
    SETUP_PAYMENT_FEDERATIONS_MAX_COUNT, SETUP_PAYMENT_MAX_MIN_FEE_PPM,
    SETUP_PAYMENT_MAX_MIN_UPTIME_HISTORY_DAYS, SETUP_PAYMENT_MAX_SEATS_PER_MG,
    SETUP_PAYMENT_SEAT_CPU_ITERATIONS_PER_SEC_RANGE, SETUP_PAYMENT_SEAT_DISK_GB_RANGE,
    SETUP_PAYMENT_SEAT_MEMORY_BUDGET_MIB_RANGE, SETUP_PAYMENT_SEAT_MONTHLY_DATA_GB_RANGE,
    SeatRuntime, SeatUnlock, SetupPaymentFederationsContent, SetupPaymentFederationsContentError,
};
pub use signed_json::{
    PurposeTag, SIGNED_JSON_ENVELOPE_MAX_BYTES, SIGNED_JSON_PAYLOAD_MAX_BYTES, SignedJsonEnvelope,
    SignedJsonError,
};
pub use trust_score::{
    HolderAuthorizationEnvelope, HolderTrustEnvelopeError, PeerBadgeTrustPolicy,
    PeerBadgeTrustPolicyConfigError, PeerBadgeTrustPolicyError, TRUST_SCORE_LEVEL_MAX,
    TRUST_SCORE_LEVEL_MIN, TRUST_SCORE_SCHEMA_V1, TrustScoreBadgeV1, TrustScoreSchemaError,
    parse_trust_score_badge_v1, trust_score_blind_msg_v1, trust_score_info_v1,
    verify_holder_trust_envelope,
};

/// Public key used as a protocol actor identity.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct Pubkey(pub String);

/// Protocol timestamp used for freshness and replay protection.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct Timestamp(pub u64);

/// Protocol version used by component API payloads.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct ProtocolVersion(pub u16);

/// Federation display name.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct FederationName(pub String);

/// Fedimint federation id.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct FederationId(pub String);

/// Fedimint invite code.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct InviteCode(pub String);

/// Fedimint peer id or guardian seat identifier.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct PeerId(pub String);

/// Seat identifier assigned by the app or formation protocol.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct FleetSeatId(pub String);

/// Guardian or consensus public identity from the final federation config.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct GuardianIdentity(pub String);

/// Bitcoin amount denominated in sats.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct Sats(pub u64);

/// Supported Bitcoin network.
#[derive(
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    strum::Display,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
pub enum BitcoinNetwork {
    /// Bitcoin mainnet.
    #[strum(serialize = "bitcoin")]
    Bitcoin,

    /// Bitcoin testnet.
    #[strum(serialize = "testnet")]
    Testnet,

    /// Bitcoin signet.
    #[strum(serialize = "signet")]
    Signet,

    /// Bitcoin regtest.
    #[strum(serialize = "regtest")]
    Regtest,
}

/// Canonical hash bytes.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct HashBytes(pub Vec<u8>);

/// Opaque canonical payload bytes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct CanonicalPayload(pub Vec<u8>);

/// Signature bytes over a canonical protocol payload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Signature(pub Vec<u8>);

/// Signed deterministic protocol payload document.
///
/// This follows the MG Nostr convention: the signed document is portable
/// outside Nostr, `proof.signature` signs canonical `payload`, and all version,
/// freshness, and actor identity fields live inside the typed payload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Signed<T> {
    /// Typed protocol payload.
    pub payload: T,

    /// Proof over canonical payload bytes.
    pub proof: PayloadProof,
}

/// Proof over a canonical signed payload.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PayloadProof {
    /// Signature over canonical payload bytes.
    pub signature: Signature,
}

/// Sensitive operator-provided value.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SecretString(pub String);

/// URL used in provisional wire payloads.
///
/// This is a temporary string wrapper. Replace it with a proper URL type from a
/// URL parsing crate once the serialization and validation profile is settled.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct Url(pub String);

/// Legacy opaque proof binding a fleet-manager identity to a federation seat.
///
/// New FLIP/MG flows use [`MgPeerAttestation`] instead. This wrapper remains
/// only for old provisional call sites that have not yet been updated.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SeatBindingProof(pub Vec<u8>);

/// Opaque id of a federation domain object.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct DomainId(String);

impl DomainId {
    /// Creates a new domain id.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
