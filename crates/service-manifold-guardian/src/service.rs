//! Manifold Guardian service trait.

use fedi_iroh_rpc::service;

use crate::status::{GetFedimintStatsRequest, GetFedimintStatsResponse};
use crate::{
    CODE_SEAT_TRANSFER_API_VERSION, CreateSeatRequest, CreateSeatResponse, DecommissionSeatRequest,
    DecommissionSeatResponse, GUARDIAN_TRANSFER_V2_API_VERSION, GetAvailabilityRequest,
    GetAvailabilityResponse, GetDkgCodeRequest, GetDkgCodeResponse, GetInviteCodeRequest,
    GetInviteCodeResponse, GetMgTrustMaterialRequest, GetMgTrustMaterialResponse,
    GetPeerAttestationRequest, GetPeerAttestationResponse, GetQuoteRequest, GetQuoteResponse,
    GetStatusRequest, GetStatusResponse, GetVersionRequest, GetVersionResponse,
    ManifoldGuardianError, MgApiVersion, ProposeFormationMetaRequest, ProposeFormationMetaResponse,
    PullSeatRequest, PullSeatResponse, RegisterGatewayRequest, RegisterGatewayResponse,
    RemoveSeatRequest, RemoveSeatResponse, ReplaceSeatBindingRequest, ReplaceSeatBindingResponse,
    RestartDkgRequest, RestartDkgResponse, SetMetaFieldRequest, SetMetaFieldResponse,
    SignedRequest, SignedResponse, StartDkgRequest, StartDkgResponse, TransferSeatCall,
    TransferSeatResponse,
};

/// Result type for Manifold Guardian protocol calls.
pub type FmResult<T> = Result<T, ManifoldGuardianError>;

/// Fedi App ↔ Manifold Guardian protocol.
///
/// Each method names the [`MgApiVersion`] that added it in its current
/// shape. Version 1 is the first, with `get_version`: releases before it
/// changed several shapes without a version, so an MG from before
/// `get_version` promises no current shape. A new or changed method names
/// the next version, and [`crate::MG_API_VERSION`] follows.
///
/// FA-authenticated requests travel as [`SignedRequest`] envelopes and MG
/// commitment responses as [`SignedResponse`] envelopes (see
/// [`crate::signing`]); read/status responses stay unsigned.
#[service(api_version = MgApiVersion)]
pub trait ManifoldGuardianService {
    /// Public endpoint for clients checking if this FM has capacity.
    #[added_in(MgApiVersion(1))]
    async fn get_availability(
        &self,
        request: GetAvailabilityRequest,
    ) -> FmResult<GetAvailabilityResponse>;

    /// Public endpoint for clients checking this MG's release and the
    /// protocol versions it speaks. An MG from before this verb answers
    /// `UnsupportedVerb`, so it promises no versioned shape.
    #[added_in(MgApiVersion(1))]
    async fn get_version(&self, request: GetVersionRequest) -> FmResult<GetVersionResponse>;

    /// Return a stateless signed key-locked ecash quote.
    #[added_in(MgApiVersion(1))]
    async fn get_quote(
        &self,
        request: GetQuoteRequest,
    ) -> FmResult<SignedResponse<GetQuoteResponse>>;

    /// Verify a quote payment offline and accept or refund it.
    #[added_in(MgApiVersion(1))]
    async fn create_seat(
        &self,
        request: SignedRequest<CreateSeatRequest>,
    ) -> FmResult<SignedResponse<CreateSeatResponse>>;

    /// Get this guardian's DKG code.
    #[added_in(MgApiVersion(1))]
    async fn get_dkg_code(
        &self,
        request: SignedRequest<GetDkgCodeRequest>,
    ) -> FmResult<GetDkgCodeResponse>;

    /// Start DKG after all guardian codes are available.
    #[added_in(MgApiVersion(1))]
    async fn start_dkg(
        &self,
        request: SignedRequest<StartDkgRequest>,
    ) -> FmResult<StartDkgResponse>;

    /// Replace the current child and start DKG on its fresh session.
    #[added_in(MgApiVersion(1))]
    async fn restart_dkg(
        &self,
        request: SignedRequest<RestartDkgRequest>,
    ) -> FmResult<RestartDkgResponse>;

    /// Get current DKG or running-federation status.
    #[added_in(MgApiVersion(1))]
    async fn get_status(
        &self,
        request: SignedRequest<GetStatusRequest>,
    ) -> FmResult<GetStatusResponse>;

    /// Get the federation invite code for a running seat.
    #[added_in(MgApiVersion(1))]
    async fn get_invite_code(
        &self,
        request: SignedRequest<GetInviteCodeRequest>,
    ) -> FmResult<GetInviteCodeResponse>;

    /// Get the MG-signed peer attestation for a running seat.
    ///
    /// This FA/seat-scoped read remains useful for diagnostics and FA
    /// backups. It is not the FLIP trust-material discovery path.
    #[added_in(MgApiVersion(1))]
    async fn get_peer_attestation(
        &self,
        request: SignedRequest<GetPeerAttestationRequest>,
    ) -> FmResult<GetPeerAttestationResponse>;

    /// Get this MG's public signed current trust material.
    ///
    /// This unauthenticated read-only API is the FLIP/external-verifier source
    /// for holder authorizations and backing trust badges after consensus
    /// `fedi:fman_seat_bindings` metadata identifies this MG as an operator.
    ///
    /// The method name is the RPC wire name, so it keeps the old `fman` form.
    #[added_in(MgApiVersion(1))]
    async fn get_fman_trust_material(
        &self,
        request: GetMgTrustMaterialRequest,
    ) -> FmResult<GetMgTrustMaterialResponse>;

    /// Set a metadata field on the running federation.
    #[added_in(MgApiVersion(1))]
    async fn set_meta_field(
        &self,
        request: SignedRequest<SetMetaFieldRequest>,
    ) -> FmResult<SetMetaFieldResponse>;

    /// Propose the directory and fee policy as one formation-only metadata vote.
    #[added_in(MgApiVersion(1))]
    async fn propose_formation_meta(
        &self,
        request: SignedRequest<ProposeFormationMetaRequest>,
    ) -> FmResult<ProposeFormationMetaResponse>;

    /// Store a client-reachable gateway URL in this guardian's LNv2 module.
    #[added_in(MgApiVersion(1))]
    async fn register_gateway(
        &self,
        request: SignedRequest<RegisterGatewayRequest>,
    ) -> FmResult<RegisterGatewayResponse>;

    /// Get the FA Stats figures this seat's guardian reports. An MG below
    /// API version 2 answers `UnsupportedVerb`.
    #[added_in(MgApiVersion(2))]
    async fn get_fedimint_stats(
        &self,
        request: SignedRequest<GetFedimintStatsRequest>,
    ) -> FmResult<GetFedimintStatsResponse>;

    /// Decommission the caller's own seat (development and staging only).
    ///
    /// Terminal and idempotent, with exactly the effect of an operator
    /// decommission. Production daemons refuse it with `UnsupportedVerb`; see
    /// [`crate::DecommissionSeatRequest`] for why it exists at all.
    #[added_in(MgApiVersion(1))]
    async fn decommission_seat(
        &self,
        request: SignedRequest<DecommissionSeatRequest>,
    ) -> FmResult<DecommissionSeatResponse>;

    /// Make a bought `New` seat pull a guardian from the grant's source MG.
    #[added_in(GUARDIAN_TRANSFER_V2_API_VERSION)]
    async fn pull_seat(
        &self,
        request: SignedRequest<PullSeatRequest>,
    ) -> FmResult<PullSeatResponse>;

    /// Stop this MG's seat named by the grant and hand its guardian over to
    /// the grant's destination, which signs this call. A seat that came from
    /// a SeatGrant needs no destination admission proof from
    /// [`CODE_SEAT_TRANSFER_API_VERSION`]; earlier MGs required one for every
    /// seat.
    #[added_in(CODE_SEAT_TRANSFER_API_VERSION)]
    async fn transfer_seat(&self, request: TransferSeatCall) -> FmResult<TransferSeatResponse>;

    /// Vote to replace one moved peer's directory entry and fee recipient.
    #[added_in(GUARDIAN_TRANSFER_V2_API_VERSION)]
    async fn replace_seat_binding(
        &self,
        request: SignedRequest<ReplaceSeatBindingRequest>,
    ) -> FmResult<ReplaceSeatBindingResponse>;

    /// Delete a transferred seat's guardian data and backup.
    #[added_in(GUARDIAN_TRANSFER_V2_API_VERSION)]
    async fn remove_seat(
        &self,
        request: SignedRequest<RemoveSeatRequest>,
    ) -> FmResult<RemoveSeatResponse>;
}

#[cfg(test)]
mod tests;
