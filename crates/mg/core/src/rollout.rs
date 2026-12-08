//! Staged rollouts of MG features
//! (`specs/SPEC-setup-payment-federations.md#staged-rollouts`).
//!
//! Each MG holds one private random [`RolloutSeed`]. Its draw for a feature
//! hashes the seed with the feature name, so draws are uniform, stable
//! across restarts, and independent between features and MGs; the publisher
//! cannot choose which MGs a percentage selects.

use fedi_decentralized_domain::{RolloutDraw, RolloutFeature};
use rand::RngCore as _;
use sha2::{Digest as _, Sha256};

use crate::db::Db;

#[cfg(test)]
#[path = "../tests/rollout.rs"]
mod tests;

/// Domain separation for [`RolloutSeed::draw`]; a new version draws anew.
const DRAW_DOMAIN: &[u8] = b"fedi-manifold-guardian/rollout-draw/v1";

/// Scope tag of a draw for the whole MG.
const MG_SCOPE: u8 = 2;

/// This MG's private rollout seed: 32 random bytes from the OS RNG, stored
/// once in the database. It is not derived from the root mnemonic, so no
/// emitted rollout state depends on an identity secret. Never log it or a
/// draw: knowing them tells whether a percentage selects this MG.
#[derive(Clone)]
pub struct RolloutSeed([u8; 32]);

impl RolloutSeed {
    #[cfg(test)]
    pub(crate) fn for_test(seed: [u8; 32]) -> Self {
        Self(seed)
    }

    /// The stored seed, created on the first call for this data root.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn load(db: &Db) -> anyhow::Result<Self> {
        let mut fresh = [0; 32];
        rand::rngs::OsRng.fill_bytes(&mut fresh);
        Ok(Self(db.rollout_seed(fresh).await?))
    }

    /// This MG's uniform draw for `feature`: the first four bytes of SHA-256
    /// over the domain, the seed, the MG scope tag `2` and the feature name.
    /// The tag keeps a per-seat draw, should a feature need one, apart.
    #[must_use]
    pub fn draw(&self, feature: &RolloutFeature) -> RolloutDraw {
        let digest = Sha256::new()
            .chain_update(DRAW_DOMAIN)
            .chain_update(self.0)
            .chain_update([MG_SCOPE])
            .chain_update(feature.as_str())
            .finalize();
        RolloutDraw::new(u32::from_be_bytes(
            digest[..4].try_into().expect("SHA-256 has four bytes"),
        ))
    }
}
