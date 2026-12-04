//! The linked operator device's social-recovery verbs
//! ([`SPEC-guardian-link`](../../specs/SPEC-guardian-link.md)): find the seat
//! whose federation holds a member's recovery, by asking each seat's own
//! `fedimintd`, and act on that seat alone.

use std::sync::Arc;

use fedi_decentralized_service_manifold_guardian::{GuardianLinkError, GuardianLinkResult};
use fedi_social_server::common::common::{RecoveryId, VerificationDocument};

use super::{Fleet, Seat, SeatVerbError};

impl Fleet {
    /// The seat holding recovery `id` and its verification document. A
    /// recovery id derives from the member's secret for one federation, so
    /// at most one seat holds it; the search stops there. Not found is only
    /// answered when every seat that could hold it answered.
    pub(crate) async fn find_social_recovery(
        &self,
        id: RecoveryId,
    ) -> GuardianLinkResult<(Arc<Seat>, VerificationDocument)> {
        let seats: Vec<_> = self
            .seats
            .read()
            .expect("seat registry lock is never poisoned")
            .values()
            .filter(|seat| !seat.is_decommissioned())
            .cloned()
            .collect();
        let mut unanswered = false;
        for seat in seats {
            match seat.social_recovery_document(id).await {
                Ok(Some(document)) => return Ok((seat, document)),
                // Not formed, transferring, or decommissioned meanwhile: the
                // seat serves no federation that could hold the recovery.
                Ok(None) | Err(SeatVerbError::WrongState { .. }) => {}
                Err(error) => {
                    tracing::warn!(
                        seat_id = %seat.facts().seat_id,
                        %error,
                        "seat could not be asked for a social recovery"
                    );
                    unanswered = true;
                }
            }
        }
        Err(if unanswered {
            GuardianLinkError::RecoveryUnavailable
        } else {
            GuardianLinkError::RecoveryNotFound
        })
    }

    /// The member's video, as recorded, from the seat holding recovery `id`.
    pub(crate) async fn social_recovery_video(
        &self,
        id: RecoveryId,
    ) -> GuardianLinkResult<Vec<u8>> {
        let (seat, document) = self.find_social_recovery(id).await?;
        document.to_raw().map_err(|error| {
            tracing::error!(
                seat_id = %seat.facts().seat_id,
                error = format_args!("{error:#}"),
                "stored social recovery video fails its checksum"
            );
            GuardianLinkError::Internal
        })
    }

    /// Approve recovery `id` on the seat holding it.
    pub(crate) async fn approve_social_recovery(&self, id: RecoveryId) -> GuardianLinkResult<()> {
        let (seat, _) = self.find_social_recovery(id).await?;
        match seat.approve_social_recovery(id).await {
            Ok(()) => {
                tracing::info!(
                    seat_id = %seat.facts().seat_id,
                    "social recovery approved from the linked device"
                );
                Ok(())
            }
            Err(SeatVerbError::SeatUnavailable | SeatVerbError::WrongState { .. }) => {
                Err(GuardianLinkError::RecoveryUnavailable)
            }
            Err(error) => {
                tracing::error!(
                    seat_id = %seat.facts().seat_id,
                    %error,
                    "social recovery approval failed"
                );
                Err(GuardianLinkError::Internal)
            }
        }
    }
}
