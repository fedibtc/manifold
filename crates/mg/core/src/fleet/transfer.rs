use fedi_decentralized_service_manifold_guardian::{
    Timestamp, TransferSeatRequest, TransferSeatResponse,
};

use super::{Fleet, Seat, SeatVerbError};
use crate::transfer_state::TransferPhase;
use std::sync::Arc;

impl Fleet {
    /// `request` carries the caller's verified service key. Only a caller
    /// holding the key the FA named in the grant receives the guardian,
    /// however it obtained the grant. Without `may_start`, only a seat that
    /// already stopped for a transfer answers. Destination PeerBadge admission
    /// applies to every request, including retries after retirement, unless
    /// the seat came from a SeatGrant: its operator delegated replacement to
    /// the FA, so the destination the FA's grant names is admitted as is.
    pub(crate) async fn transfer_seat(
        &self,
        request: TransferSeatRequest,
        admission: fedi_decentralized_service_manifold_guardian::DestinationAdmission,
        may_start: bool,
    ) -> Result<TransferSeatResponse, SeatVerbError> {
        let signed = request.grant;
        let grant = signed
            .verify(Timestamp((crate::db::now_ms() / 1000) as u64))
            .map_err(|_| SeatVerbError::TransferGrantMismatch)?;
        if grant.destination_service_pubkey != request.destination_service_pubkey {
            return Err(SeatVerbError::TransferGrantMismatch);
        }
        let seat = self
            .seat_by_id(&grant.source_seat_id)
            .ok_or(SeatVerbError::UnknownSeat)?;
        if seat.facts().fa_id != grant.fa_id {
            return Err(SeatVerbError::UnknownSeat);
        }
        if grant.source.service_pubkey != self.identity.derive_service_pubkey() {
            return Err(SeatVerbError::TransferGrantMismatch);
        }
        if !may_start && !matches!(seat.transfer_phase(), Some(TransferPhase::Outgoing(_))) {
            return Err(SeatVerbError::TransferDisabled);
        }
        // The FA owns the seat, not the authority to bypass the source's trust
        // policy. Check before both the irreversible stop and every release.
        // Never queue here: queued handlers would still occupy the transport's
        // shared RPC permits and starve unrelated seat operations.
        // Hold the permit through the seat reply, including its internal queue.
        let _admission = self
            .replacement_admissions
            .try_acquire()
            .map_err(|_| SeatVerbError::ReplacementGuardianUnverified)?;
        // A seat from a SeatGrant was given to whichever FA redeemed it, with
        // every later replacement, so the FA's grant is the whole admission.
        // A restore keeps the redemption with the seat.
        let from_seat_grant = self
            .db
            .seat_grant_redemption(&seat.facts().seat_id)
            .await
            .map_err(|err| SeatVerbError::Internal(err.into()))?
            .is_some();
        if !from_seat_grant {
            self.config
                .replacement_guardian_verifier
                .verify(&admission)
                .await
                .map_err(|_| SeatVerbError::ReplacementGuardianUnverified)?;
        }
        let key = self.identity.derive_service_signing_key();
        let material = seat.transfer_out(signed, key).await;
        // The guardian's stop, which frees its capacity, lands between
        // retries.
        self.advertisement_changed.notify_one();
        Ok(TransferSeatResponse {
            material: material?.into_wire(),
        })
    }

    /// The caller already authorized this exact seat against its fresh FA
    /// RemoveSeat envelope. A failed attempt leaves the seat stopped; the
    /// caller retries.
    pub(crate) async fn remove_transferred_seat(
        &self,
        seat: &Arc<Seat>,
    ) -> Result<bool, SeatVerbError> {
        let removed = seat.remove_transferred().await;
        self.advertisement_changed.notify_one();
        removed
    }
}
