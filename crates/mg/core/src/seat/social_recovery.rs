//! A member's social recovery, as the seat's `fedimintd` holds it in its
//! `fedi-social` module
//! ([`SPEC-guardian-link`](../../../specs/SPEC-guardian-link.md)). The linked
//! operator device reviews the member's video and approves; the seat's own
//! API password authorizes both calls and never leaves the MG.

use fedi_social_server::common::KIND as FEDI_SOCIAL_KIND;
use fedi_social_server::common::common::{RecoveryId, VerificationDocument};

use super::{Seat, SeatCommand, SeatLoop, SeatVerbError};

impl Seat {
    /// The verification document of recovery `id`, if this seat's federation
    /// has `fedi-social` and holds that recovery.
    pub(crate) async fn social_recovery_document(
        &self,
        id: RecoveryId,
    ) -> Result<Option<VerificationDocument>, SeatVerbError> {
        self.verb_request(|reply| SeatCommand::SocialRecoveryDocument { id, reply })
            .await
    }

    /// Release this guardian's decryption share of recovery `id`.
    pub(crate) async fn approve_social_recovery(
        &self,
        id: RecoveryId,
    ) -> Result<(), SeatVerbError> {
        self.verb_request(|reply| SeatCommand::ApproveSocialRecovery { id, reply })
            .await
    }
}

impl SeatLoop {
    pub(super) async fn social_recovery_document(
        &mut self,
        id: RecoveryId,
    ) -> Result<Option<VerificationDocument>, SeatVerbError> {
        let (client, config) = self.running_client_config().await?;
        // A federation formed without the module holds no recoveries.
        let Some(module) = config
            .modules
            .iter()
            .find(|(_, module)| module.kind == FEDI_SOCIAL_KIND)
            .map(|(instance_id, _)| *instance_id)
        else {
            return Ok(None);
        };
        client
            .social_recovery_document(module, id)
            .await
            .map_err(SeatVerbError::child_needed)
    }

    pub(super) async fn approve_social_recovery(
        &mut self,
        id: RecoveryId,
    ) -> Result<(), SeatVerbError> {
        let (client, config) = self.running_client_config().await?;
        let module = super::module_id(&config, &FEDI_SOCIAL_KIND)?;
        client
            .approve_social_recovery(module, id)
            .await
            .map_err(SeatVerbError::child_needed)
    }
}
