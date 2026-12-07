//! MG-wide capability-scoped guardian telemetry protocol.
//!
//! This is deliberately a separate Iroh ALPN from the FA-facing Manifold Guardian
//! service. One verified MG registration grants the collector access to seat
//! discovery, guardian metrics, and explicitly-shareable event journals.

use fedi_decentralized_services::domain::{HolderAuthorizationEnvelope, InviteCode, ProtocolV1};
use fedi_iroh_rpc::service;
use serde::{Deserialize, Serialize};

use crate::{SeatId, ServiceResult};

/// Dedicated Iroh ALPN for collector-to-MG guardian telemetry.
pub const GUARDIAN_TELEMETRY_ALPN: &[u8] = b"fedi/fman/guardian-telemetry/1";

/// Maximum byte length of the upstream Prometheus response body.
pub const MAX_GUARDIAN_METRICS_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Maximum complete JSONL bytes returned by one journal pull.
pub const MAX_SAFE_EVENT_BATCH_BYTES: usize = 768 * 1024;

/// Maximum JSON request body accepted by the Fedi telemetry receiver.
pub const MAX_GUARDIAN_TELEMETRY_REGISTRATION_BYTES: usize = 64 * 1024;

/// High-entropy bearer authorizing all telemetry owned by one MG.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct TelemetryCapability([u8; 32]);

impl TelemetryCapability {
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl core::fmt::Debug for TelemetryCapability {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("TelemetryCapability([REDACTED])")
    }
}

/// One MG registration sent periodically to the governed Fedi receiver.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuardianTelemetryRegistrationRequest {
    pub version: ProtocolV1,
    /// Stable Iroh endpoint hosting this MG's telemetry service.
    pub iroh_endpoint_id: String,
    /// Durable monotone generation of the MG-wide capability.
    pub generation: u64,
    /// One bearer for seat discovery, metrics, and safe-event journals.
    pub capability: TelemetryCapability,
    /// Current Holder authorization carrying the MG's PeerBadge. An MG
    /// without one omits it and registers with the unbadged collector instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_authorization: Option<HolderAuthorizationEnvelope>,
}

impl core::fmt::Debug for GuardianTelemetryRegistrationRequest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("GuardianTelemetryRegistrationRequest")
            .field("version", &self.version)
            .field("iroh_endpoint_id", &"<redacted>")
            .field("generation", &self.generation)
            .field("capability", &self.capability)
            .field("holder_authorization", &"<redacted>")
            .finish()
    }
}

/// Successful acceptance of one MG registration.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuardianTelemetryRegistrationResponse {
    pub version: ProtocolV1,
}

/// One seat advertised by the authenticated MG.
///
/// Decoding also accepts the `{ seat_id, invite_code }` shape that MG releases
/// before seat states sent: an invite reads as [`GuardianTelemetrySeatState::Running`]
/// and its absence as [`GuardianTelemetrySeatState::Unknown`]. Encoding always
/// uses the stated shape.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(from = "GuardianTelemetrySeatWire")]
pub struct GuardianTelemetrySeat {
    pub seat_id: SeatId,
    pub state: GuardianTelemetrySeatState,
}

/// A listed seat's lifecycle state, as the MG's own seat status report
/// derives it. Only a `Running` seat can be scraped.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GuardianTelemetrySeatState {
    /// Created, or its DKG is in progress; no federation yet.
    Forming,
    /// Pulling its guardian from another MG under a transfer grant.
    TransferringIn,
    /// Consensus is serving.
    Running { invite_code: InviteCode },
    /// Formed, but the guardian's final data directory is absent.
    DataLoss { invite_code: InviteCode },
    /// The guardian moved to another MG; this seat is stopped for good.
    Transferred,
    /// Transferred, and its guardian data deleted.
    Removed,
    /// Ended by the operator.
    Decommissioned,
    /// The MG did not state a state this build knows: an MG release from
    /// before seat states listing a seat without an invite, or a state added
    /// after this build. An MG never sends it.
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GuardianTelemetrySeatWire {
    Stated(StatedGuardianTelemetrySeat),
    Legacy(LegacyGuardianTelemetrySeat),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatedGuardianTelemetrySeat {
    seat_id: SeatId,
    state: GuardianTelemetrySeatState,
}

/// The shape MG releases before seat states sent.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyGuardianTelemetrySeat {
    seat_id: SeatId,
    invite_code: Option<InviteCode>,
}

impl From<GuardianTelemetrySeatWire> for GuardianTelemetrySeat {
    fn from(wire: GuardianTelemetrySeatWire) -> Self {
        match wire {
            GuardianTelemetrySeatWire::Stated(StatedGuardianTelemetrySeat { seat_id, state }) => {
                Self { seat_id, state }
            }
            GuardianTelemetrySeatWire::Legacy(LegacyGuardianTelemetrySeat {
                seat_id,
                invite_code,
            }) => Self {
                seat_id,
                state: invite_code.map_or(GuardianTelemetrySeatState::Unknown, |invite_code| {
                    GuardianTelemetrySeatState::Running { invite_code }
                }),
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ListGuardianTelemetrySeatsRequest {
    pub capability: TelemetryCapability,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ListGuardianTelemetrySeatsResponse {
    pub seats: Vec<GuardianTelemetrySeat>,
}

/// Request one policy-projected scrape of a guardian's loopback Prometheus endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScrapeGuardianMetricsRequest {
    /// Resource selection, not an authorization scope.
    pub seat_id: SeatId,
    pub capability: TelemetryCapability,
}

/// Projected guardian metrics response transported over Iroh.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct GuardianMetricsResponse {
    pub status_code: u16,
    pub content_type: Option<String>,
    pub content_encoding: Option<String>,
    #[serde(with = "serde_bytes")]
    pub body: Vec<u8>,
}

/// One independently retained safe-event journal.
#[derive(Clone, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SafeEventJournal {
    #[serde(rename = "fman")]
    Mg,
    Seat {
        seat_id: SeatId,
    },
    /// The process that runs an MG's seats when they share one process. Its
    /// own events land here; collectors released before it cannot decode it,
    /// so only `list_safe_event_journals_v2` lists it.
    SeatsHost,
}

impl SafeEventJournal {
    /// Whether `list_safe_event_journals`, which deployed collectors call,
    /// may list this journal.
    #[must_use]
    pub fn listed_in_v1(&self) -> bool {
        match self {
            Self::Mg | Self::Seat { .. } => true,
            Self::SeatsHost => false,
        }
    }
}

impl core::fmt::Debug for SafeEventJournal {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("SafeEventJournal([REDACTED])")
    }
}

/// Durable identity of one safe-event journal storage generation.
///
/// Wire parsing requires canonical lowercase UUIDv7 text. The complete value is
/// identity; its embedded timestamp has no ordering authority.
#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct SafeEventJournalIncarnation(String);

impl SafeEventJournalIncarnation {
    /// Return the opaque incarnation text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A journal incarnation was not a canonical lowercase UUIDv7.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct InvalidSafeEventJournalIncarnation;

impl core::fmt::Debug for InvalidSafeEventJournalIncarnation {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("InvalidSafeEventJournalIncarnation")
    }
}

impl core::fmt::Display for InvalidSafeEventJournalIncarnation {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("invalid safe-event journal incarnation")
    }
}

impl std::error::Error for InvalidSafeEventJournalIncarnation {}

impl core::str::FromStr for SafeEventJournalIncarnation {
    type Err = InvalidSafeEventJournalIncarnation;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.to_owned().try_into()
    }
}

impl TryFrom<String> for SafeEventJournalIncarnation {
    type Error = InvalidSafeEventJournalIncarnation;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let uuid = uuid::Uuid::parse_str(&value).map_err(|_| InvalidSafeEventJournalIncarnation)?;
        if uuid.get_version() != Some(uuid::Version::SortRand) || uuid.to_string() != value {
            return Err(InvalidSafeEventJournalIncarnation);
        }
        Ok(Self(value))
    }
}

impl<'de> Deserialize<'de> for SafeEventJournalIncarnation {
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

impl core::fmt::Debug for SafeEventJournalIncarnation {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("SafeEventJournalIncarnation([REDACTED])")
    }
}

/// One listed journal and its current storage generation.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SafeEventJournalInfo {
    pub journal: SafeEventJournal,
    pub incarnation: SafeEventJournalIncarnation,
}

impl core::fmt::Debug for SafeEventJournalInfo {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("SafeEventJournalInfo([REDACTED])")
    }
}

/// Byte position immediately after a complete stored JSONL record.
#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SafeEventCursor {
    /// Storage generation in which the byte coordinates were issued.
    pub incarnation: SafeEventJournalIncarnation,
    /// Durable segment number within this incarnation.
    pub segment: u64,
    /// Byte position immediately after a complete record.
    pub offset: u64,
}

impl core::fmt::Debug for SafeEventCursor {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("SafeEventCursor([REDACTED])")
    }
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ListSafeEventJournalsRequest {
    pub capability: TelemetryCapability,
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ListSafeEventJournalsResponse {
    pub journals: Vec<SafeEventJournalInfo>,
}

impl core::fmt::Debug for ListSafeEventJournalsResponse {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("ListSafeEventJournalsResponse")
            .field("journal_count", &self.journals.len())
            .finish()
    }
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FetchSafeEventJournalRequest {
    pub capability: TelemetryCapability,
    pub journal: SafeEventJournal,
    /// Journal identity obtained from listing or the previous fetch.
    pub incarnation: SafeEventJournalIncarnation,
    pub cursor: Option<SafeEventCursor>,
}

impl core::fmt::Debug for FetchSafeEventJournalRequest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("FetchSafeEventJournalRequest([REDACTED])")
    }
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FetchSafeEventJournalResponse {
    /// The requested generation is current and the response contains its data.
    Current {
        /// Current durable journal identity.
        incarnation: SafeEventJournalIncarnation,
        /// Complete JSONL records returned by this bounded fetch.
        #[serde(with = "serde_bytes")]
        jsonl: Vec<u8>,
        /// Position after the last returned record.
        next_cursor: Option<SafeEventCursor>,
        /// Retention or invalid coordinates interrupted continuity.
        continuity_gap: bool,
    },
    /// The request or cursor generation is stale and no data was selected.
    IncarnationChanged {
        /// Current durable journal identity.
        incarnation: SafeEventJournalIncarnation,
    },
}

impl core::fmt::Debug for FetchSafeEventJournalResponse {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Current {
                jsonl,
                continuity_gap,
                ..
            } => formatter
                .debug_struct("FetchSafeEventJournalResponse::Current")
                .field("jsonl_bytes", &jsonl.len())
                .field("continuity_gap", continuity_gap)
                .finish(),
            Self::IncarnationChanged { .. } => {
                formatter.write_str("FetchSafeEventJournalResponse::IncarnationChanged")
            }
        }
    }
}

/// Message of the safe event an MG journals on every advertisement cycle,
/// with the fields of [`SeatCapacityEvent`]. Released MGs emit this text, so
/// it never changes.
pub const SEAT_CAPACITY_EVENT: &str = "seat capacity";

/// Message of the safe event an MG journals after every seat readiness run,
/// with the fields of [`SeatReadinessEvent`]. Released MGs emit this text, so
/// it never changes.
pub const SEAT_READINESS_EVENT: &str = "seat readiness check completed";

/// Fields of a [`SEAT_CAPACITY_EVENT`] journal record. The MG owns this
/// shape and the telemetry collector decodes it from archived journals, so a
/// field keeps its name and meaning once released. The collector also uses
/// these field names for its stored reports and private exports. Releases before 0.1.4
/// journal only the seat counts, the accepting flag and the operator limit,
/// releases before 0.1.16 no CPU limit, CPU capacity or monthly data
/// budget, releases before 0.1.17 no disk limit, and releases before 0.1.23
/// no unlock limit.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct SeatCapacityEvent {
    pub available_seats: u32,
    pub accepting_seats: bool,
    /// The operator's limit; absent while it is automatic.
    #[serde(default)]
    pub max_seats: Option<u32>,
    #[serde(default)]
    pub memory_max_seats: Option<u32>,
    #[serde(default)]
    pub policy_max_seats: Option<u32>,
    /// The CPU limit; absent while the publication sets no per-seat CPU
    /// budget.
    #[serde(default)]
    pub cpu_max_seats: Option<u32>,
    /// The CPUs the MG's CPU benchmark measured with, one worker each;
    /// absent before the first measurement, like the two scores.
    #[serde(default)]
    pub cpu_count: Option<u32>,
    /// The measured CPU capacity, in benchmark iterations per second summed
    /// over all workers.
    #[serde(default)]
    pub cpu_iterations_per_sec: Option<u32>,
    /// The benchmark iterations per second of one worker alone.
    #[serde(default)]
    pub cpu_single_core_iterations_per_sec: Option<u32>,
    /// The disk limit; absent while the MG does not measure its data
    /// filesystem.
    #[serde(default)]
    pub disk_max_seats: Option<u32>,
    /// The seats unlocked so far.
    #[serde(default)]
    pub unlock_max_seats: Option<u32>,
    /// The operator's monthly data answer, as its token. Releases before
    /// 0.1.16 do not journal it, and a token this release does not know
    /// decodes as absent rather than refusing the record.
    #[serde(default, deserialize_with = "known_monthly_data_budget")]
    pub monthly_data_budget: Option<crate::MonthlyDataBudget>,
    #[serde(default)]
    pub mg_version: Option<String>,
}

/// Decode a monthly data token, or `None` for one this release does not
/// know, such as an answer a later release adds: the rest of the record
/// stays valid.
fn known_monthly_data_budget<'de, D>(
    deserializer: D,
) -> Result<Option<crate::MonthlyDataBudget>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Token {
        Known(crate::MonthlyDataBudget),
        Unknown(serde::de::IgnoredAny),
    }
    Ok(match Option::<Token>::deserialize(deserializer)? {
        Some(Token::Known(budget)) => Some(budget),
        Some(Token::Unknown(_)) | None => None,
    })
}

/// Fields of a [`SEAT_READINESS_EVENT`] journal record, with the same
/// ownership as [`SeatCapacityEvent`]. Releases before 0.1.4 journal no
/// uptime outcome, scores or minimums, releases before 0.1.9 no version
/// outcome, and releases before 0.1.16 no pressure outcome or figures. The
/// averages are absent where the MG cannot read the counters or has not yet
/// measured an interval.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct SeatReadinessEvent {
    pub ready: bool,
    pub relay: String,
    pub discovery: String,
    pub bitcoin: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub pressure: Option<String>,
    /// The MG cgroup's 6-hour and 3.5-day average CPU and IO pressure (PSI
    /// `some`), in percent of wall time.
    #[serde(default)]
    pub cpu_pressure_6h_pct: Option<f64>,
    #[serde(default)]
    pub cpu_pressure_3_5d_pct: Option<f64>,
    #[serde(default)]
    pub io_pressure_6h_pct: Option<f64>,
    #[serde(default)]
    pub io_pressure_3_5d_pct: Option<f64>,
    /// The maximums those averages compared against, in the same unit.
    #[serde(default)]
    pub max_cpu_pressure_6h_pct: Option<f64>,
    #[serde(default)]
    pub max_cpu_pressure_3_5d_pct: Option<f64>,
    #[serde(default)]
    pub max_io_pressure_6h_pct: Option<f64>,
    #[serde(default)]
    pub max_io_pressure_3_5d_pct: Option<f64>,
    /// The same averages and maximums for memory pressure.
    #[serde(default)]
    pub memory_pressure_6h_pct: Option<f64>,
    #[serde(default)]
    pub memory_pressure_3_5d_pct: Option<f64>,
    #[serde(default)]
    pub max_memory_pressure_6h_pct: Option<f64>,
    #[serde(default)]
    pub max_memory_pressure_3_5d_pct: Option<f64>,
    /// The ordering latency outcome: how fast the MG's running seats order
    /// their own consensus items. Releases before the check journal none.
    #[serde(default)]
    pub ordering_latency: Option<String>,
    /// The 6-hour average of the per-run median seat's mean ordering
    /// latency, in milliseconds; absent where the check does not apply or
    /// nothing has been measured yet.
    #[serde(default)]
    pub ordering_latency_6h_ms: Option<u32>,
    /// The maximum that average compared against, in milliseconds.
    #[serde(default)]
    pub max_ordering_latency_6h_ms: Option<u32>,
    #[serde(default)]
    pub uptime: Option<String>,
    #[serde(default)]
    pub uptime_1d_pct: Option<f64>,
    #[serde(default)]
    pub uptime_7d_pct: Option<f64>,
    #[serde(default)]
    pub uptime_30d_pct: Option<f64>,
    #[serde(default)]
    pub min_uptime_1d_pct: Option<f64>,
    #[serde(default)]
    pub min_uptime_7d_pct: Option<f64>,
    #[serde(default)]
    pub min_uptime_30d_pct: Option<f64>,
}

pub type TelemetryResult<T> = ServiceResult<T>;

#[service]
pub trait GuardianTelemetryApi {
    /// List all known seats, including seats without a completed formation.
    async fn list_guardian_telemetry_seats(
        &self,
        request: ListGuardianTelemetrySeatsRequest,
    ) -> TelemetryResult<ListGuardianTelemetrySeatsResponse>;

    async fn scrape_guardian_metrics(
        &self,
        request: ScrapeGuardianMetricsRequest,
    ) -> TelemetryResult<GuardianMetricsResponse>;

    async fn list_safe_event_journals(
        &self,
        request: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse>;

    /// Every journal, including the kinds `list_safe_event_journals` leaves
    /// out for deployed collectors. An MG released before this method
    /// answers it as an unknown method.
    async fn list_safe_event_journals_v2(
        &self,
        request: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse>;

    async fn fetch_safe_event_journal(
        &self,
        request: FetchSafeEventJournalRequest,
    ) -> TelemetryResult<FetchSafeEventJournalResponse>;
}

#[cfg(test)]
mod tests {
    use blind_rsa_signatures::Signature as PbrsaSignature;
    use fedi_decentralized_services::domain::{HolderAuthorizationEnvelope, SchnorrSignatureProof};
    use nostr::{Keys, secp256k1::Message};
    use peerbadge_protocol::{
        Credential, CredentialDigest, CredentialProof, HolderAuthorization,
        HolderAuthorizationStatement, HolderId, IssuerId, SignedCredential, SubjectPubkey,
        Timestamp as CredentialTimestamp,
    };

    use super::*;
    use crate::QuoteId;

    fn holder_authorization() -> HolderAuthorizationEnvelope {
        let mg = Keys::parse(&format!("{:064x}", 0x7001_u64)).unwrap();
        let holder = Keys::parse(&format!("{:064x}", 0x7002_u64)).unwrap();
        let issuer = Keys::parse(&format!("{:064x}", 0x7003_u64)).unwrap();
        let credential = Credential {
            issuer_id_pubkey: IssuerId(issuer.public_key()),
            info: serde_json::json!({"schema": "fedi-trust-score-v1.0"}),
            blind_msg: serde_json::json!(holder.public_key().to_string()),
        };
        let statement = HolderAuthorizationStatement {
            holder_id_pubkey: HolderId(holder.public_key()),
            subject_pubkey: SubjectPubkey(mg.public_key()),
            credential_digest: CredentialDigest(credential.digest().unwrap()),
            issued_at: CredentialTimestamp(41),
        };
        let signature =
            holder.sign_schnorr(&Message::from_digest(statement.digest().unwrap().into()));
        HolderAuthorizationEnvelope {
            holder_authorization: HolderAuthorization {
                version: ProtocolV1,
                authorization: statement,
                proof: SchnorrSignatureProof { signature },
            },
            signed_credential: SignedCredential {
                version: ProtocolV1,
                credential,
                proof: CredentialProof {
                    signature: PbrsaSignature(vec![1, 2, 3, 4]),
                },
            },
        }
    }

    fn registration_fixture() -> GuardianTelemetryRegistrationRequest {
        GuardianTelemetryRegistrationRequest {
            version: ProtocolV1,
            iroh_endpoint_id: "endpoint-a".to_owned(),
            generation: 17,
            capability: TelemetryCapability::from_bytes([9; 32]),
            holder_authorization: Some(holder_authorization()),
        }
    }

    #[test]
    fn capability_and_registration_debug_are_redacted() {
        let capability = TelemetryCapability::from_bytes([0x42; 32]);
        assert_eq!(format!("{capability:?}"), "TelemetryCapability([REDACTED])");
        let debug = format!("{:?}", registration_fixture());
        assert!(!debug.contains("holder_authorization: Holder"));
        assert!(!debug.contains("endpoint-a"));
        assert!(!debug.contains("[9, 9"));
    }

    #[test]
    fn request_wire_shape_is_stable() {
        let registration = registration_fixture();
        assert_eq!(
            serde_json::to_value(&registration).unwrap(),
            serde_json::json!({
                "version": 1,
                "iroh_endpoint_id": "endpoint-a",
                "generation": 17,
                "capability": vec![9; 32],
                "holder_authorization": serde_json::to_value(
                    &registration.holder_authorization
                ).unwrap(),
            })
        );
        let mut legacy = serde_json::to_value(&registration).unwrap();
        legacy.as_object_mut().unwrap().remove("generation");
        assert!(
            serde_json::from_value::<GuardianTelemetryRegistrationRequest>(legacy).is_err(),
            "the required generation deliberately rejects the old wire shape"
        );
        // An MG without a badge omits the field instead of sending null, so
        // the badged body that deployed collectors parse keeps its bytes.
        let unbadged = GuardianTelemetryRegistrationRequest {
            holder_authorization: None,
            ..registration_fixture()
        };
        let unbadged_json = serde_json::to_value(&unbadged).unwrap();
        assert_eq!(
            unbadged_json,
            serde_json::json!({
                "version": 1,
                "iroh_endpoint_id": "endpoint-a",
                "generation": 17,
                "capability": vec![9; 32],
            })
        );
        assert!(
            serde_json::from_value::<GuardianTelemetryRegistrationRequest>(unbadged_json)
                .unwrap()
                .holder_authorization
                .is_none()
        );

        let request = ListGuardianTelemetrySeatsRequest {
            capability: TelemetryCapability::from_bytes([8; 32]),
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({"capability": vec![8; 32]})
        );

        let request = FetchSafeEventJournalRequest {
            capability: TelemetryCapability::from_bytes([8; 32]),
            journal: SafeEventJournal::Seat {
                seat_id: SeatId::from(QuoteId([7; 32])),
            },
            incarnation: "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap(),
            cursor: Some(SafeEventCursor {
                incarnation: "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap(),
                segment: 42,
                offset: 512,
            }),
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "capability": vec![8; 32],
                "journal": {
                    "kind": "seat",
                    "seat_id": hex::encode([7; 32]),
                },
                "incarnation": "018f22d0-4e5f-7abc-8def-0123456789ab",
                "cursor": {
                    "incarnation": "018f22d0-4e5f-7abc-8def-0123456789ab",
                    "segment": 42,
                    "offset": 512
                },
            })
        );
    }

    #[test]
    fn seat_listing_wire_shape_states_each_seat() {
        let seat_id = SeatId::from(QuoteId([7; 32]));
        let invite = InviteCode("fed11running".to_owned());
        let response = ListGuardianTelemetrySeatsResponse {
            seats: vec![
                GuardianTelemetrySeat {
                    seat_id: seat_id.clone(),
                    state: GuardianTelemetrySeatState::Running {
                        invite_code: invite.clone(),
                    },
                },
                GuardianTelemetrySeat {
                    seat_id: seat_id.clone(),
                    state: GuardianTelemetrySeatState::Transferred,
                },
            ],
        };
        let json = serde_json::json!({
            "seats": [
                {
                    "seat_id": hex::encode([7; 32]),
                    "state": {"kind": "running", "invite_code": "fed11running"},
                },
                {
                    "seat_id": hex::encode([7; 32]),
                    "state": {"kind": "transferred"},
                },
            ]
        });
        assert_eq!(serde_json::to_value(&response).unwrap(), json);
        assert_eq!(
            serde_json::from_value::<ListGuardianTelemetrySeatsResponse>(json).unwrap(),
            response
        );

        // The production transport is CBOR; every state round-trips there.
        for state in [
            GuardianTelemetrySeatState::Forming,
            GuardianTelemetrySeatState::TransferringIn,
            GuardianTelemetrySeatState::Running {
                invite_code: invite.clone(),
            },
            GuardianTelemetrySeatState::DataLoss {
                invite_code: invite.clone(),
            },
            GuardianTelemetrySeatState::Transferred,
            GuardianTelemetrySeatState::Removed,
            GuardianTelemetrySeatState::Decommissioned,
        ] {
            let seat = GuardianTelemetrySeat {
                seat_id: seat_id.clone(),
                state,
            };
            let mut encoded = Vec::new();
            ciborium::into_writer(&seat, &mut encoded).unwrap();
            assert_eq!(
                ciborium::from_reader::<GuardianTelemetrySeat, _>(encoded.as_slice()).unwrap(),
                seat
            );
        }
    }

    #[test]
    fn seat_listing_decodes_mg_releases_before_seat_states() {
        #[derive(Serialize)]
        struct LegacySeat {
            seat_id: SeatId,
            invite_code: Option<InviteCode>,
        }
        let seat_id = SeatId::from(QuoteId([7; 32]));
        let decode = |invite_code: Option<InviteCode>| {
            let mut encoded = Vec::new();
            ciborium::into_writer(
                &LegacySeat {
                    seat_id: seat_id.clone(),
                    invite_code,
                },
                &mut encoded,
            )
            .unwrap();
            ciborium::from_reader::<GuardianTelemetrySeat, _>(encoded.as_slice())
                .unwrap()
                .state
        };
        assert_eq!(
            decode(Some(InviteCode("fed11legacy".to_owned()))),
            GuardianTelemetrySeatState::Running {
                invite_code: InviteCode("fed11legacy".to_owned())
            }
        );
        assert_eq!(decode(None), GuardianTelemetrySeatState::Unknown);

        // A state added by a later MG is unknown, not a failed listing.
        assert_eq!(
            serde_json::from_value::<GuardianTelemetrySeat>(serde_json::json!({
                "seat_id": hex::encode([7; 32]),
                "state": {"kind": "paused", "since": 4},
            }))
            .unwrap()
            .state,
            GuardianTelemetrySeatState::Unknown
        );
        // A seat stating both shapes, or another field, is malformed.
        for malformed in [
            serde_json::json!({
                "seat_id": hex::encode([7; 32]),
                "state": {"kind": "transferred"},
                "invite_code": "fed11legacy",
            }),
            serde_json::json!({
                "seat_id": hex::encode([7; 32]),
                "state": {"kind": "transferred"},
                "extra": 1,
            }),
        ] {
            assert!(serde_json::from_value::<GuardianTelemetrySeat>(malformed).is_err());
        }
    }

    #[test]
    fn maximum_safe_event_batch_has_bounded_cbor_encoding() {
        let response = FetchSafeEventJournalResponse::Current {
            incarnation: "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap(),
            jsonl: vec![0x7f; MAX_SAFE_EVENT_BATCH_BYTES],
            next_cursor: Some(SafeEventCursor {
                incarnation: "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap(),
                segment: 42,
                offset: MAX_SAFE_EVENT_BATCH_BYTES as u64,
            }),
            continuity_gap: false,
        };
        let mut encoded = Vec::new();
        ciborium::into_writer(&response, &mut encoded).unwrap();
        assert!(encoded.len() < 769 * 1024);
    }

    #[test]
    fn incarnation_validation_and_fetch_wire_variants_are_exact() {
        let text = "018f22d0-4e5f-7abc-8def-0123456789ab";
        let incarnation: SafeEventJournalIncarnation = text.parse().unwrap();
        for invalid in [
            "not-a-uuid",
            "00000000-0000-0000-0000-000000000000",
            "018F22D0-4E5F-7ABC-8DEF-0123456789AB",
        ] {
            assert!(invalid.parse::<SafeEventJournalIncarnation>().is_err());
            assert!(
                serde_json::from_value::<SafeEventJournalIncarnation>(serde_json::Value::String(
                    invalid.to_owned()
                ))
                .is_err()
            );
        }

        let list = ListSafeEventJournalsResponse {
            journals: vec![SafeEventJournalInfo {
                journal: SafeEventJournal::Mg,
                incarnation: incarnation.clone(),
            }],
        };
        assert_eq!(
            serde_json::to_value(list).unwrap(),
            serde_json::json!({
                "journals": [{
                    "journal": {"kind": "fman"},
                    "incarnation": text,
                }]
            })
        );

        let cursor = SafeEventCursor {
            incarnation: incarnation.clone(),
            segment: 42,
            offset: 512,
        };
        let current = FetchSafeEventJournalResponse::Current {
            incarnation: incarnation.clone(),
            jsonl: b"{\"safe\":true}\n".to_vec(),
            next_cursor: Some(cursor),
            continuity_gap: false,
        };
        assert_eq!(
            serde_json::to_value(current).unwrap(),
            serde_json::json!({
                "status": "current",
                "incarnation": text,
                "jsonl": b"{\"safe\":true}\n".to_vec(),
                "next_cursor": {
                    "incarnation": text,
                    "segment": 42,
                    "offset": 512,
                },
                "continuity_gap": false,
            })
        );
        assert_eq!(
            serde_json::to_value(FetchSafeEventJournalResponse::IncarnationChanged { incarnation })
                .unwrap(),
            serde_json::json!({
                "status": "incarnation_changed",
                "incarnation": text,
            })
        );
    }

    #[test]
    fn safe_event_protocol_debug_redacts_selectors_coordinates_and_body() {
        let incarnation: SafeEventJournalIncarnation =
            "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap();
        let seat_id = SeatId::from(QuoteId([0x7a; 32]));
        let cursor = SafeEventCursor {
            incarnation: incarnation.clone(),
            segment: 987_654,
            offset: 123_456,
        };
        let request = FetchSafeEventJournalRequest {
            capability: TelemetryCapability::from_bytes([8; 32]),
            journal: SafeEventJournal::Seat {
                seat_id: seat_id.clone(),
            },
            incarnation: incarnation.clone(),
            cursor: Some(cursor.clone()),
        };
        let list = ListSafeEventJournalsResponse {
            journals: vec![SafeEventJournalInfo {
                journal: SafeEventJournal::Seat { seat_id },
                incarnation: incarnation.clone(),
            }],
        };
        let current = FetchSafeEventJournalResponse::Current {
            incarnation: incarnation.clone(),
            jsonl: b"SECRET_BODY_SENTINEL\n".to_vec(),
            next_cursor: Some(cursor),
            continuity_gap: false,
        };
        let changed = FetchSafeEventJournalResponse::IncarnationChanged { incarnation };

        for debug in [
            format!("{request:?}"),
            format!("{list:?}"),
            format!("{current:?}"),
            format!("{changed:?}"),
        ] {
            assert!(!debug.contains("018f22d0"));
            assert!(!debug.contains("987654"));
            assert!(!debug.contains("123456"));
            assert!(!debug.contains("7a7a7a"));
            assert!(!debug.contains("SECRET_BODY_SENTINEL"));
        }
    }
}
