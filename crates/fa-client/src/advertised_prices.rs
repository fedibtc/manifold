//! Seat prices other Manifold Guardians advertise, as an FA would trust them.
//!
//! The same discovery and PeerBadge checks as selection decide which
//! advertisements count, so a figure built from this list rests on offers an
//! FA could actually select, not on whatever an open-write relay serves
//! (`specs/ARCH-fa-client-discovery-selection.md`, *Advertised prices*).

use std::collections::BTreeSet;

use fedi_decentralized_nostr_clients::FaNostrClient;
use fedimint_core::runtime::{Instant, timeout};
use nostr_sdk::PublicKey;

use crate::discovery::{
    AdvertisementRejection, MgCandidateRequirements, MgDiscoveryOptions,
    discover_mg_candidates_with,
};
use crate::selection::{MgSelectionQuery, SelectionBadgeVerifier, verify_bound_badge};
use crate::{FaError, FaResult};

/// One badge holder's advertised seat price.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifiedAdvertisedPrice {
    /// Authenticated author of the advertisement.
    pub mg_id: PublicKey,
    /// Holder of the verified badge the advertisement carries.
    pub holder: PublicKey,
    /// Advertised one-time price of the `InfiniteBestEffort` plan.
    pub price_msats: u64,
}

impl<N, F> MgSelectionQuery<N, F>
where
    N: FaNostrClient,
{
    /// Every currently advertised seat price whose badge verifies, one per
    /// badge holder.
    ///
    /// Discovery admits the advertisements exactly as for selection; then
    /// every candidate's badge is verified, not only the ones a selection
    /// walk would reach. A holder whose badge vouches for several MGs counts
    /// once, at the lowest of their prices: the one selection would seat.
    ///
    /// # Errors
    ///
    /// Returns [`FaError::Registry`] when the enumeration fails and
    /// [`FaError::Timeout`] when verification does not finish before the
    /// deadline, rather than a list that silently lacks the rest.
    pub async fn verified_advertised_prices(
        &self,
        requirements: &MgCandidateRequirements,
        options: MgDiscoveryOptions,
    ) -> FaResult<Vec<VerifiedAdvertisedPrice>> {
        let now = fedimint_core::time::duration_since_epoch().as_secs();
        let deadline = Instant::now()
            .checked_add(options.timeout())
            .expect("clamped discovery timeout fits the monotonic deadline domain");
        timeout(
            options.timeout(),
            verified_advertised_prices_with(
                &self.registry,
                &self.peer_badge_verifier,
                requirements,
                deadline,
                now,
            ),
        )
        .await
        .unwrap_or_else(|_| Err(timed_out()))
    }
}

fn timed_out() -> FaError {
    FaError::Timeout("verifying advertised seat prices".to_owned())
}

pub(crate) async fn verified_advertised_prices_with(
    registry: &impl FaNostrClient,
    verifier: &impl SelectionBadgeVerifier,
    requirements: &MgCandidateRequirements,
    deadline: Instant,
    now: u64,
) -> FaResult<Vec<VerifiedAdvertisedPrice>> {
    let mut candidates = discover_mg_candidates_with(registry, requirements, deadline, now)
        .await?
        .candidates;
    // Cheapest first, so the first verified advertisement of a holder is
    // their lowest price.
    candidates.sort_by_key(|candidate| candidate.advertised_price_msats);
    let mut holders = BTreeSet::new();
    let mut prices = Vec::new();
    for candidate in candidates {
        match verify_bound_badge(verifier, &candidate, deadline).await {
            Ok(badge) => {
                if holders.insert(badge.holder) {
                    prices.push(VerifiedAdvertisedPrice {
                        mg_id: candidate.mg_id,
                        holder: badge.holder,
                        price_msats: candidate.advertised_price_msats,
                    });
                }
            }
            Err(AdvertisementRejection::DeadlineExpired) => return Err(timed_out()),
            Err(_) => {}
        }
    }
    Ok(prices)
}
