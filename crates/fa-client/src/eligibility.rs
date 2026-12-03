//! Replacement decisions belong to the FA, using peer observations and signed TSP policy.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use fedi_decentralized_domain::{
    AdmittedFeaturePolicy, GetMgTrustMaterialRequest, GuardianReports, MgSeatBindings, ProtocolV1,
    Pubkey, federation_seats, parse_protocol_peer_id,
};
use fedi_decentralized_nostr_clients::FaNostrClient;
use fedi_decentralized_peer_badge_verifier::PeerBadgeVerificationError;
use fedi_decentralized_service_manifold_guardian::ManifoldGuardianService;
use fedimint_core::peer_availability::{
    PEER_AVAILABILITY_WINDOWS_SECS, PeerAvailability, merge_peer_availability,
};
use fedimint_core::runtime::timeout;
use fedimint_core::{NumPeersExt as _, PeerId};
use futures::future::join_all;
use serde::Serialize;

use crate::formation::{PostFormedAuthority, PostFormedSeat, invite_federation_id, now_secs};
use crate::liquidity::liquidity_seat_bindings_field;
use crate::{
    FaClient, FaError, FaIdentity, FaPayments, FaResult, FederationConsensusReader, FederationId,
    FormationRunOptions, ManifoldGuardianConnector, SeatId,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Evidence supporting replacement. Missing reports never become a reason.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementReason {
    Offline {
        last_seen_secs: u64,
    },
    /// f+1 other peers report disconnection, but duration cannot be established.
    Disconnected,
    LowWeekScore {
        basis_points: u16,
    },
    LowMonthScore {
        basis_points: u16,
    },
    HolderRevoked,
}

/// Whether to replace a flagged guardian now or wait for it to come back,
/// judged against the policy's [`fedi_decentralized_domain::ReplacementAdvice`].
/// Advice only; a waiting guardian can still be replaced.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplacementAdvice {
    /// The evidence fits a short outage.
    Wait,
    /// `reason` is the strongest evidence that crossed an advice threshold,
    /// never [`ReplacementReason::Disconnected`], which has no duration. Its
    /// value need not be among the candidate's `reasons`, which use the
    /// flag's own thresholds.
    Replace { reason: ReplacementReason },
}

/// A guardian that met at least one replacement condition.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReplacementCandidate {
    pub seat_index: u16,
    pub mg_id: nostr_sdk::PublicKey,
    pub seat_id: SeatId,
    pub reasons: Vec<ReplacementReason>,
    pub advice: ReplacementAdvice,
}

/// What the peer reports say about one guardian.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct PeerAssessment {
    reasons: Vec<ReplacementReason>,
    /// The strongest evidence crossing an advice threshold, if any.
    replace: Option<ReplacementReason>,
}

impl PeerAssessment {
    /// Add confirmed holder revocation, which outranks every report.
    fn revoked(mut self) -> Self {
        self.reasons.push(ReplacementReason::HolderRevoked);
        self.replace = Some(ReplacementReason::HolderRevoked);
        self
    }

    fn advice(&self) -> ReplacementAdvice {
        self.replace
            .clone()
            .map_or(ReplacementAdvice::Wait, |reason| {
                ReplacementAdvice::Replace { reason }
            })
    }
}

/// One complete check. An empty list does not assert that every guardian is healthy.
#[derive(Clone, Debug, Serialize)]
pub struct ReplacementCheck {
    /// Internal context for binding receipts, not part of the displayed result.
    #[serde(skip)]
    pub(crate) formation_id: crate::FormationId,
    /// In-memory approvals are not serialized with display data.
    #[serde(skip)]
    pub(crate) receipts: BTreeMap<u16, crate::ReplacementReceipt>,
    pub federation_id: FederationId,
    pub checked_at: u64,
    pub candidates: Vec<ReplacementCandidate>,
    /// Unfinished liquidity blocking every candidate as of `checked_at`.
    /// This reflects saved state. Resume the named operation with
    /// [`FaClient::resume_liquidity`], then refresh replacement eligibility
    /// with [`FaClient::check_replacement_candidates`]. Starting replacement
    /// checks the blocker again.
    pub blocking_liquidity_operation: Option<crate::LiquidityOperationId>,
}

impl<I, P, N, F, C> FaClient<I, P, N, F, C>
where
    I: FaIdentity,
    P: FaPayments,
    N: FaNostrClient,
    F: ManifoldGuardianConnector,
    C: FederationConsensusReader,
{
    /// Check the formed federation now, using the authenticated TSP publication.
    /// Reports that cannot be fetched or verified provide no replacement evidence.
    pub(crate) async fn collect_replacement_candidates(&self) -> FaResult<ReplacementCheck> {
        // An idle or unreconciled client has no guardian set to judge.
        self.maintenance_authority(self.fa_id()?).await?;
        match self
            .refresh_maintenance_policy(FormationRunOptions::default())
            .await
        {
            Ok(_) | Err(FaError::Timeout(_)) => {}
            Err(error) => return Err(error),
        }
        // A relay timeout does not erase an authenticated retained policy.
        // Missing or invalid stored policy still fails below.
        let policy = self.replacement_policy().await?;
        let _guard = self.inner.run_guard.try_lock().map_err(|_| FaError::Busy)?;
        let authority = self.maintenance_authority(self.fa_id()?).await?;
        let federation_id = FederationId(invite_federation_id(&authority.invite_code)?.to_string());
        // Without the seats' peer ids, peer reports say nothing about a seat.
        let seat_peers = self.seat_peers(&authority).await.unwrap_or_default();
        let peers = seat_peers.values().copied().collect::<BTreeSet<_>>();
        let reports = async {
            if peers.is_empty() {
                return None;
            }
            self.guardian_reports(&authority, &federation_id, &peers)
                .await
        };
        let revoked = join_all(authority.seats.iter().map(|seat| self.revoked_holder(seat)));
        let (reports, revoked) = futures::join!(reports, revoked);
        let reports = reports.unwrap_or_else(|| GuardianReports {
            federation_id: federation_id.clone(),
            peers: peers.clone(),
            disconnected: BTreeMap::new(),
            availability: BTreeMap::new(),
        });
        let now = now_secs()?;
        let assessments = replacement_reasons(&reports, &policy, now);
        let candidates = authority
            .seats
            .iter()
            .zip(revoked)
            .filter_map(|(seat, revoked)| {
                let mut assessment = seat_peers
                    .get(&seat.index)
                    .and_then(|peer| assessments.get(peer))
                    .cloned()
                    .unwrap_or_default();
                if revoked {
                    assessment = assessment.revoked();
                }
                (!assessment.reasons.is_empty()).then(|| ReplacementCandidate {
                    seat_index: seat.index,
                    mg_id: seat.mg_id,
                    seat_id: seat.seat_id.clone(),
                    advice: assessment.advice(),
                    reasons: assessment.reasons,
                })
            })
            .collect();
        Ok(ReplacementCheck {
            formation_id: authority.formation_id,
            receipts: BTreeMap::new(),
            federation_id,
            checked_at: now,
            candidates,
            blocking_liquidity_operation: self.replacement_liquidity_blocker().await?,
        })
    }

    /// Each seat's Fedimint peer id, from the verified consensus seat
    /// binding that names the seat's MG. The seat index is the FA's order of
    /// the seats, not the peer id. `None` when the bindings cannot be read
    /// or verified, or do not name every seat's MG exactly once.
    async fn seat_peers(&self, authority: &PostFormedAuthority) -> Option<BTreeMap<u16, PeerId>> {
        let invite = &authority.invite_code;
        let consensus = timeout(
            REQUEST_TIMEOUT,
            self.inner.ports.consensus_reader.read_consensus(&invite),
        )
        .await
        .ok()?
        .ok()?;
        let federation = federation_seats(&consensus.config).ok()?;
        let directory = liquidity_seat_bindings_field(&consensus.meta_value).ok()??;
        let bindings = MgSeatBindings::parse_canonical(&directory)
            .and_then(|bindings| bindings.verify_for_federation(&federation))
            .ok()?;
        authority
            .seats
            .iter()
            .map(|seat| {
                let mut named = bindings
                    .iter()
                    .filter(|binding| binding.mg_pubkey.0 == seat.mg_id.to_string());
                let binding = named.next()?;
                if named.next().is_some() {
                    return None;
                }
                Some((seat.index, parse_protocol_peer_id(&binding.peer_id)?))
            })
            .collect()
    }

    async fn guardian_reports(
        &self,
        authority: &PostFormedAuthority,
        federation_id: &FederationId,
        peers: &BTreeSet<PeerId>,
    ) -> Option<GuardianReports> {
        let invite = &authority.invite_code;
        // The invite reader allows 30s for setup and 10s for reports.
        timeout(
            Duration::from_secs(45),
            self.inner
                .ports
                .consensus_reader
                .read_guardian_reports(&invite),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|report| {
            report.federation_id == *federation_id
                && report.peers == *peers
                && (!report.disconnected.is_empty() || !report.availability.is_empty())
        })
    }

    async fn revoked_holder(&self, seat: &PostFormedSeat) -> bool {
        timeout(REQUEST_TIMEOUT, async {
            let client = self
                .inner
                .ports
                .mg_connector
                .connect(&seat.locator)
                .await
                .ok()?;
            let response = client
                .get_fman_trust_material(GetMgTrustMaterialRequest {
                    version: ProtocolV1,
                })
                .await
                .ok()?;
            let now = now_secs().ok()?;
            let material = response
                .verify_for_mg(
                    &Pubkey(seat.mg_id.to_string()),
                    fedi_decentralized_domain::Timestamp(now),
                    4 * 60 * 60,
                )
                .ok()?;
            if material.holder_authorizations.is_empty() {
                return None;
            }
            // A failed lookup is not a revocation. Authenticate issuance first:
            // the verifier may find a revocation before checking envelope proofs.
            for envelope in &material.holder_authorizations {
                self.inner
                    .peer_badge_verifier
                    .verify_issuance_at(envelope, now)
                    .ok()?;
                if !matches!(
                    self.inner.peer_badge_verifier.verify(envelope).await,
                    Err(PeerBadgeVerificationError::CredentialRevoked)
                ) {
                    return Some(false);
                }
            }
            Some(true)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
    }
}

/// Share of a score window, in basis points, that the reporters must have
/// observed before a low score advises replacing: about 2 days of the week's
/// window and 8.6 days of the month's. Below it, as just after a guardian
/// transfer resets the moved peer or soon after formation, a score reflects
/// minutes or hours and advises waiting. The flag itself is unaffected.
const MIN_ADVICE_COVERAGE_BPS: u16 = 2_500;

/// How much of window `index` the reporters other than `peer` observed for
/// it: the [`NumPeers::one_honest`]-th highest coverage, so that `f` lying
/// reporters cannot raise it above every honest one. Coverage since the
/// peer's reset replaces the shared coverage. `None` with fewer reports.
fn observed_coverage(
    availability: &BTreeMap<PeerId, PeerAvailability>,
    index: usize,
    peer: PeerId,
    one_honest: usize,
) -> Option<u16> {
    let mut coverages = availability
        .iter()
        .filter(|(reporter, _)| **reporter != peer)
        .filter_map(|(_, report)| report.windows.get(index))
        .filter(|window| Some(&window.window_secs) == PEER_AVAILABILITY_WINDOWS_SECS.get(index))
        .map(|window| {
            window
                .peer_coverage_bps
                .get(&peer)
                .copied()
                .unwrap_or(window.coverage_bps)
        })
        .filter(|coverage| *coverage <= 10_000)
        .collect::<Vec<_>>();
    coverages.sort_unstable_by(|a, b| b.cmp(a));
    coverages.get(one_honest.checked_sub(1)?).copied()
}

fn replacement_reasons(
    reports: &GuardianReports,
    policy: &AdmittedFeaturePolicy,
    now: u64,
) -> BTreeMap<PeerId, PeerAssessment> {
    let num_peers = reports.peers.to_num_peers();
    let mut availability = reports.availability.clone();
    availability.retain(|reporter, _| reports.peers.contains(reporter));
    for report in availability.values_mut() {
        report
            .last_seen_secs
            .retain(|peer, seen| reports.peers.contains(peer) && *seen <= now);
        for window in &mut report.windows {
            if window.coverage_bps > 10_000 {
                window.peers.clear();
            }
            window
                .peers
                .retain(|peer, score| reports.peers.contains(peer) && *score <= 10_000);
        }
    }
    let merged = merge_peer_availability(&availability, num_peers);
    let min = policy.min_uptime_percent();
    let advice = policy.replacement_advice();
    reports
        .peers
        .iter()
        .map(|peer| {
            let mut reasons = Vec::new();
            // Strongest first: absence, then the week's score, then the month's.
            let mut replace = Vec::new();
            if let Some(last_seen) = merged.last_seen_secs.get(peer) {
                let offline = ReplacementReason::Offline {
                    last_seen_secs: *last_seen,
                };
                let absent = now.saturating_sub(*last_seen);
                if absent >= advice.offline_secs {
                    replace.push(offline.clone());
                }
                if absent > policy.max_guardian_offline_secs() {
                    reasons.push(offline);
                }
            } else {
                // Unknown history is not itself evidence. Without a last-seen
                // time, f+1 other peers must explicitly report disconnection now.
                // It says nothing about duration, so it never advises replacing.
                let disconnected = reports
                    .disconnected
                    .iter()
                    .filter(|(reporter, disconnected)| {
                        *reporter != peer
                            && reports.peers.contains(reporter)
                            && disconnected.contains(peer)
                    })
                    .count();
                if disconnected >= num_peers.one_honest() {
                    reasons.push(ReplacementReason::Disconnected);
                }
            }
            for (index, minimum, advised) in
                [(0, min.week, advice.week), (1, min.month, advice.month)]
            {
                let Some(score) = merged
                    .windows
                    .get(index)
                    .and_then(|scores| scores.get(peer))
                else {
                    continue;
                };
                let reason = if index == 0 {
                    ReplacementReason::LowWeekScore {
                        basis_points: *score,
                    }
                } else {
                    ReplacementReason::LowMonthScore {
                        basis_points: *score,
                    }
                };
                if *score < u16::from(advised) * 100
                    && observed_coverage(&availability, index, *peer, num_peers.one_honest())
                        .is_some_and(|coverage| coverage >= MIN_ADVICE_COVERAGE_BPS)
                {
                    replace.push(reason.clone());
                }
                if *score < u16::from(minimum) * 100 {
                    reasons.push(reason);
                }
            }
            (
                *peer,
                PeerAssessment {
                    reasons,
                    replace: replace.into_iter().next(),
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests;
