//! Data exchanged between metrics admission, polling, persistence, and exposition.

use std::collections::BTreeMap;

use fedi_decentralized_service_manifold_guardian::GuardianTelemetrySeatState;

/// One admitted seat observation. Target identity comes only from the fenced work item.
pub(crate) struct SeatObservation {
    pub(crate) guardian_seat_id: String,
    /// Canonical federation id derived from the discovered seat invite.
    pub(crate) federation_id: String,
    /// Canonical form of the invite the authenticated MG asserted for this seat,
    /// absent when that invite has no canonical form.
    pub(crate) invite_code: Option<String>,
    pub(crate) observed_at_ms: i64,
    pub(crate) samples: Vec<String>,
}

/// One revision-fenced durable mutation from a metrics attempt.
pub(crate) struct MetricsCommit {
    /// Authoritative seats and their stated states when discovery succeeded;
    /// `None` retains prior seats.
    pub(crate) listed_seats: Option<BTreeMap<String, ListedSeatState>>,
    /// Independently successful fresh seat observations.
    pub(crate) snapshots: Vec<SeatObservation>,
    /// Whether discovery and the collection of every running seat succeeded.
    pub(crate) complete: bool,
}

/// Result of one revision-fenced metrics commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MetricsCommitOutcome {
    /// Every observation was stored.
    Committed,
    /// The commit was applied, but at least one observation did not fit the
    /// persisted-state cap and that seat kept its previous snapshot.
    Saturated,
    /// Lease, status, or revision changed and the output was discarded.
    Stale,
}

/// The lifecycle state an MG stated for one listed seat, without the invite.
/// Stored with the listing and exported as the `state` label of
/// `cloud_fman_telemetry_seat_fresh`; the value set is fixed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ListedSeatState {
    Forming,
    TransferringIn,
    Running,
    DataLoss,
    Transferred,
    Removed,
    Decommissioned,
    /// The MG stated no state this collector knows, or the listing was
    /// stored before the collector recorded states.
    Unknown,
}

impl ListedSeatState {
    /// The label value and stored form.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Forming => "forming",
            Self::TransferringIn => "transferring_in",
            Self::Running => "running",
            Self::DataLoss => "data_loss",
            Self::Transferred => "transferred",
            Self::Removed => "removed",
            Self::Decommissioned => "decommissioned",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn from_stored(value: &str) -> Option<Self> {
        Some(match value {
            "forming" => Self::Forming,
            "transferring_in" => Self::TransferringIn,
            "running" => Self::Running,
            "data_loss" => Self::DataLoss,
            "transferred" => Self::Transferred,
            "removed" => Self::Removed,
            "decommissioned" => Self::Decommissioned,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }
}

impl From<&GuardianTelemetrySeatState> for ListedSeatState {
    fn from(state: &GuardianTelemetrySeatState) -> Self {
        match state {
            GuardianTelemetrySeatState::Forming => Self::Forming,
            GuardianTelemetrySeatState::TransferringIn => Self::TransferringIn,
            GuardianTelemetrySeatState::Running { .. } => Self::Running,
            GuardianTelemetrySeatState::DataLoss { .. } => Self::DataLoss,
            GuardianTelemetrySeatState::Transferred => Self::Transferred,
            GuardianTelemetrySeatState::Removed => Self::Removed,
            GuardianTelemetrySeatState::Decommissioned => Self::Decommissioned,
            GuardianTelemetrySeatState::Unknown => Self::Unknown,
        }
    }
}
