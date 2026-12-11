//! The destination seat of a guardian transfer: its selection and purchase.
//!
//! A guardian transfer first buys one seat on a fresh MG, then moves the
//! guardian onto it. The purchase is the transfer's first stage and lives in
//! the transfer row, so the paid seat always belongs to one move. In a
//! code-based federation the seat comes from the destination operator's
//! guardian code instead of a verified selection
//! ([`crate::seat_grants`]); it is free, and every quote presents the code's
//! grant.
//!
//! The purchase pays through the same [`FaPayments`] port as formation, as an
//! aggregate of one member under the transfer's reservation scope. Its
//! value-safety rules are formation's, for one seat:
//!
//! - A paid quote is persisted before its wallet reservation, so a crash can
//!   always find and release the reservation.
//! - Until the durable output boundary is armed, a stored paid quote is
//!   refreshed: its reservation is released and a fresh quote obtained, so a
//!   payment never starts against a stale offer.
//! - After the boundary, the exact quote is replayed and never refreshed,
//!   because funds may be locked to its blind nonces.
//! - A free quote is replayed exactly until the MG accepts or signs a
//!   refusal, so a lost acceptance cannot allocate a second seat.

use std::collections::{BTreeMap, BTreeSet};

use fedi_decentralized_nostr_clients::FaNostrClient;
use fedi_decentralized_service_manifold_guardian::{
    CODE_SEAT_TRANSFER_API_VERSION, FedimintdDkgVersion, FedimintdVersion,
    GUARDIAN_TRANSFER_V2_API_VERSION, GetQuoteResponse, InviteCode, Locator, MgApiVersion,
    SeatGrant, SeatId, SignatureVerified, SignedResponse, Timestamp,
};
use fedimint_core::runtime::Instant;
use nostr_sdk::PublicKey;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use stability_pool_common::Account;
use tokio::sync::OnceCell;

use crate::db::{FaRecovery, GuardianTransferWrite};
use crate::formation::{
    DriverRun, FreeSeatQuote, PaidSeatQuote, QuoteAttemptPolicy, SeatCreation, SeatPresentation,
    now_secs,
};
use crate::mg::MgClient;
use crate::seat_grants::PreviewedCode;
use crate::selection::{
    SelectionBadgeVerifier, TransferDestinationApproval, TransferDestinationPreview, dkg_line,
};
use crate::transfer::{StoredGuardianTransfer, TransferStage};
use crate::{
    FaClient, FaError, FaIdentity, FaPayments, FaResult, FederationConsensusReader, FederationId,
    FederationName, FederationSize, FormationId, GuardianSource, ManifoldGuardianConnector,
    MgCause, MgDiscoveryOptions, PaymentRequirements, PaymentReservationRecovery, PlanPreference,
    ResolvedFormationIntent, SeatGrantError, SeatGrantFailure, SeatPaymentRecovery,
    SeatPaymentRequirement,
};

/// The seat a transfer moves the guardian onto.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredDestinationSeat {
    #[serde(rename = "fman_id")]
    pub(crate) mg_id: PublicKey,
    pub(crate) locator: Locator,
    pub(crate) seat_id: SeatId,
    /// The MG-signed account from the seat's acceptance. Absent for a
    /// destination restored from a backup, which carries no acceptance.
    pub(crate) guardian_fee_account: Option<Account>,
    /// Verified badge holder at purchase. Absent for a restored destination.
    pub(crate) holder: Option<PublicKey>,
}

/// The purchase of a transfer's destination seat.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(try_from = "purchase_row::Row", into = "purchase_row::Row")]
pub(crate) struct StoredSeatPurchase {
    pub(crate) mg_id: PublicKey,
    pub(crate) admission: DestinationAdmission,
    pub(crate) locator: Locator,
    /// What every quote must match: the federation's size and the Fedimint
    /// line it ran when the seat was selected.
    pub(crate) terms: ResolvedFormationIntent,
    /// Spending cap the user approved for this seat.
    pub(crate) max_msats: u64,
    /// Current quote. Replaced only while it is free of value effects.
    pub(crate) signed_quote: Option<SignedResponse<GetQuoteResponse>>,
    /// Durable output boundary: once set, the quote is replayed exactly.
    pub(crate) outputs_started: bool,
    /// Explicit payer, absent for a free seat.
    pub(crate) payment_federation_id: Option<FederationId>,
}

/// What admits the FA to the destination seat. It follows the federation's
/// [`GuardianSource`]: no federation mixes the two.
#[derive(Clone, Debug)]
pub(crate) enum DestinationAdmission {
    /// A verified selection, by the badge holder it verified.
    PeerBadge { holder: PublicKey },
    /// The destination operator's guardian code. Every quote presents its
    /// grant, so the seat is free and stays a code seat for later moves
    /// ([SPEC-seat-grant](../../mg/specs/SPEC-seat-grant.md)).
    SeatGrant { grant: SignedResponse<SeatGrant> },
}

impl DestinationAdmission {
    /// The verified badge holder, which a seat from a code has none of.
    pub(crate) fn holder(&self) -> Option<PublicKey> {
        match self {
            Self::PeerBadge { holder } => Some(*holder),
            Self::SeatGrant { .. } => None,
        }
    }

    pub(crate) fn seat_grant(&self) -> Option<&SignedResponse<SeatGrant>> {
        match self {
            Self::PeerBadge { .. } => None,
            Self::SeatGrant { grant } => Some(grant),
        }
    }

    /// The MG API version the destination must answer `GetVersion` with: a
    /// destination without a badge pulls without an admission proof, which
    /// sources take only from `CODE_SEAT_TRANSFER_API_VERSION`
    /// ([SPEC-guardian-transfer](../../mg/specs/SPEC-guardian-transfer.md#enabling-transfer)).
    /// Every MG release that issues guardian codes is already at that
    /// version, so for a code seat this check is defensive: it refuses an
    /// MG that answers below it instead of assuming none does.
    pub(crate) fn destination_api_version(&self) -> MgApiVersion {
        match self {
            Self::PeerBadge { .. } => GUARDIAN_TRANSFER_V2_API_VERSION,
            Self::SeatGrant { .. } => CODE_SEAT_TRANSFER_API_VERSION,
        }
    }
}

/// The stored shape of a purchase. A purchase from a verified selection keeps
/// the shape it had before guardian codes: `holder` and no `seat_grant`.
mod purchase_row {
    use super::{DestinationAdmission, StoredSeatPurchase};
    use crate::{FederationId, ResolvedFormationIntent};
    use fedi_decentralized_service_manifold_guardian::{
        GetQuoteResponse, Locator, SeatGrant, SignedResponse,
    };
    use nostr_sdk::PublicKey;

    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Row {
        #[serde(rename = "fman_id")]
        mg_id: PublicKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<PublicKey>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seat_grant: Option<SignedResponse<SeatGrant>>,
        locator: Locator,
        terms: ResolvedFormationIntent,
        max_msats: u64,
        signed_quote: Option<SignedResponse<GetQuoteResponse>>,
        outputs_started: bool,
        payment_federation_id: Option<FederationId>,
    }

    impl TryFrom<Row> for StoredSeatPurchase {
        type Error = &'static str;

        fn try_from(row: Row) -> Result<Self, Self::Error> {
            let admission = match (row.holder, row.seat_grant) {
                (Some(holder), None) => DestinationAdmission::PeerBadge { holder },
                (None, Some(grant)) => DestinationAdmission::SeatGrant { grant },
                _ => return Err("a destination purchase has exactly one holder or seat grant"),
            };
            Ok(Self {
                mg_id: row.mg_id,
                admission,
                locator: row.locator,
                terms: row.terms,
                max_msats: row.max_msats,
                signed_quote: row.signed_quote,
                outputs_started: row.outputs_started,
                payment_federation_id: row.payment_federation_id,
            })
        }
    }

    impl From<StoredSeatPurchase> for Row {
        fn from(purchase: StoredSeatPurchase) -> Self {
            let (holder, seat_grant) = match purchase.admission {
                DestinationAdmission::PeerBadge { holder } => (Some(holder), None),
                DestinationAdmission::SeatGrant { grant } => (None, Some(grant)),
            };
            Self {
                mg_id: purchase.mg_id,
                holder,
                seat_grant,
                locator: purchase.locator,
                terms: purchase.terms,
                max_msats: purchase.max_msats,
                signed_quote: purchase.signed_quote,
                outputs_started: purchase.outputs_started,
                payment_federation_id: purchase.payment_federation_id,
            }
        }
    }
}

/// The formed federation a transfer works on, from a formation this device
/// ran or from a restored backup.
pub(crate) struct TransferFederation {
    pub(crate) formation_id: FormationId,
    invite_code: InviteCode,
    federation_name: FederationName,
    pub(crate) federation_size: FederationSize,
    /// MG identity, locator, and seat id of every guardian seat.
    pub(crate) seats: Vec<(PublicKey, Locator, SeatId)>,
    /// Known badge holders of the seats and of past hosts. Unknown after a
    /// restore.
    pub(crate) holders: BTreeSet<PublicKey>,
    /// MGs that hosted a peer before a transfer moved it away.
    pub(crate) past_mgs: BTreeSet<PublicKey>,
    /// Where the guardians come from, and so where a replacement comes from.
    pub(crate) guardian_source: GuardianSource,
}

impl TransferFederation {
    /// The federation's id, from its invite.
    pub(crate) fn federation_id(&self) -> FaResult<FederationId> {
        Ok(FederationId(
            crate::formation::invite_federation_id(&self.invite_code)?.to_string(),
        ))
    }

    /// Whether an MG or holder hosts, or hosted, a peer of the federation.
    /// Such a host could hold two key shares.
    pub(crate) fn has_custody(&self, mg_id: PublicKey, holder: Option<PublicKey>) -> bool {
        self.seats
            .iter()
            .any(|(seat_mg_id, _, _)| *seat_mg_id == mg_id)
            || self.past_mgs.contains(&mg_id)
            || holder.is_some_and(|holder| self.holders.contains(&holder))
    }

    /// Refuse a replacement from another source than the federation's
    /// guardians came from: a code-based federation is maintained from
    /// guardian codes alone, and a verified one from verified selection
    /// ([REQ-bring-your-own-guardians](../../../specs/REQ-bring-your-own-guardians.md)).
    pub(crate) fn require_guardian_source(&self, source: GuardianSource) -> FaResult<()> {
        if self.guardian_source == source {
            return Ok(());
        }
        Err(FaError::InvalidIntent(
            match self.guardian_source {
                GuardianSource::SeatGrants => {
                    "a guardian of a code-based federation is replaced from a guardian code"
                }
                GuardianSource::VerifiedSelection => {
                    "a guardian of a verified federation is replaced through verified selection"
                }
            }
            .to_owned(),
        ))
    }
}

impl<I, P, N, F, C> FaClient<I, P, N, F, C>
where
    I: FaIdentity,
    P: FaPayments,
    N: FaNostrClient,
    F: ManifoldGuardianConnector,
    C: FederationConsensusReader,
{
    /// Select one fresh MG to receive a guardian of the formed federation.
    ///
    /// The MG holds no seat of this federation, never held one, and its badge
    /// holder vouches for none of them.
    pub async fn preview_transfer_destination(
        &self,
        options: MgDiscoveryOptions,
    ) -> FaResult<TransferDestinationPreview> {
        self.preview_transfer_destination_with_verifier(options, &self.inner.peer_badge_verifier)
            .await
    }

    pub(crate) async fn preview_transfer_destination_with_verifier(
        &self,
        options: MgDiscoveryOptions,
        verifier: &impl SelectionBadgeVerifier,
    ) -> FaResult<TransferDestinationPreview> {
        let fa_id = self.fa_id()?;
        let federation = self.transfer_federation(fa_id).await?;
        federation.require_guardian_source(GuardianSource::VerifiedSelection)?;
        let mut excluded = BTreeSet::new();
        let mut retained_service_pubkeys = BTreeMap::new();
        for (mg_id, locator, _) in &federation.seats {
            excluded.insert(*mg_id);
            retained_service_pubkeys.insert(locator.service_pubkey, *mg_id);
        }
        excluded.extend(federation.past_mgs.iter().copied());
        let now = fedimint_core::time::duration_since_epoch().as_secs();
        let deadline = Instant::now()
            .checked_add(options.timeout())
            .expect("clamped discovery timeout fits the monotonic deadline domain");
        // The guardians report their own build. MG advertisements would not
        // do: an MG that is full or offline, which is when a guardian needs
        // a new host, advertises nothing.
        let versions = self
            .guardian_fedimintd_versions(&federation, deadline)
            .await;
        crate::selection::preview_transfer_destination_with(
            &self.inner.ports.registry,
            verifier,
            &crate::selection::TransferDestinationProber {
                connector: self.inner.ports.mg_connector.as_ref(),
            },
            self.inner.peer_badge_verifier.provenance(),
            federation.federation_id()?,
            federation.federation_size,
            federation_dkg_line(&versions)?,
            excluded,
            retained_service_pubkeys,
            federation.holders,
            deadline,
            now,
            || fedimint_core::time::duration_since_epoch().as_secs(),
            &mut StdRng::from_entropy(),
        )
        .await
    }

    /// What the guardians report from `fedimintd_version`, read through the
    /// saved invite. It names f+1 guardians, so the guardian that needs a new
    /// host does not block the read.
    pub(crate) async fn guardian_fedimintd_versions(
        &self,
        federation: &TransferFederation,
        deadline: Instant,
    ) -> Vec<String> {
        fedimint_core::runtime::timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.inner
                .ports
                .consensus_reader
                .read_fedimintd_versions(&federation.invite_code),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
    }

    /// The purchase the approval allows, before any network call.
    pub(crate) fn seat_purchase(
        &self,
        approval: TransferDestinationApproval,
        federation: &TransferFederation,
        payment_federation_id: Option<FederationId>,
    ) -> FaResult<StoredSeatPurchase> {
        federation.require_guardian_source(GuardianSource::VerifiedSelection)?;
        if federation.has_custody(approval.seat.mg_id, Some(approval.seat.holder)) {
            return Err(FaError::InvalidIntent(
                "the destination MG or holder hosts or hosted a peer of this federation".to_owned(),
            ));
        }
        if approval.valid_until <= Timestamp(now_secs()?) {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: crate::SelectionReauthorizationReason::PreviewExpired,
                failure: None,
            });
        }
        // The approval is a public value: it may come from a preview of
        // another federation, whose name, size and guardians differ.
        if approval.federation_id != federation.federation_id()? {
            return Err(FaError::InvalidIntent(
                "the destination was previewed for another federation".to_owned(),
            ));
        }
        // The preview kept the destination off the guardians' service keys,
        // but the guardians may have changed since.
        if federation
            .seats
            .iter()
            .any(|(_, locator, _)| locator.service_pubkey == approval.seat.locator.service_pubkey)
        {
            return Err(FaError::InvalidIntent(
                "the destination shares a service key with a guardian of this federation"
                    .to_owned(),
            ));
        }
        if approval.verifier_provenance != self.inner.peer_badge_verifier.provenance() {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: crate::SelectionReauthorizationReason::VerifierEnvironmentChanged,
                failure: None,
            });
        }
        // A seat advertised with a price cannot be bought without a payer;
        // refuse before the transfer is saved rather than leave it open with
        // nothing to pay.
        if 0 < approval.advertised_price_msats && payment_federation_id.is_none() {
            return Err(FaError::SelectionReauthorizationRequired {
                reason: crate::SelectionReauthorizationReason::PaymentFederationRequired,
                failure: None,
            });
        }
        Ok(StoredSeatPurchase {
            mg_id: approval.seat.mg_id,
            admission: DestinationAdmission::PeerBadge {
                holder: approval.seat.holder,
            },
            locator: approval.seat.locator,
            terms: ResolvedFormationIntent {
                federation_name: federation.federation_name.clone(),
                federation_size: federation.federation_size,
                plan: PlanPreference::default(),
                fedimintd_versions: dkg_line(&approval.fedimintd_dkg_version)?,
                fedimintd_dkg_version: approval.fedimintd_dkg_version,
                max_total_msats: Some(approval.max_msats),
            },
            max_msats: approval.max_msats,
            signed_quote: None,
            outputs_started: false,
            payment_federation_id,
        })
    }

    /// The purchase of the seat a previewed guardian code gives: free, at
    /// the quote the preview got.
    pub(crate) fn seat_grant_purchase(
        &self,
        code: PreviewedCode,
        federation: &TransferFederation,
    ) -> FaResult<StoredSeatPurchase> {
        let fedimintd_dkg_version = code.preview.fedimintd_version.dkg_version();
        Ok(StoredSeatPurchase {
            mg_id: code.preview.mg_id,
            admission: DestinationAdmission::SeatGrant { grant: code.grant },
            locator: code.locator,
            terms: ResolvedFormationIntent {
                federation_name: federation.federation_name.clone(),
                federation_size: federation.federation_size,
                plan: PlanPreference::InfiniteBestEffort,
                fedimintd_versions: dkg_line(&fedimintd_dkg_version)?,
                fedimintd_dkg_version,
                max_total_msats: Some(0),
            },
            max_msats: 0,
            signed_quote: Some(code.signed_quote),
            outputs_started: false,
            payment_federation_id: None,
        })
    }

    pub(crate) async fn transfer_federation(
        &self,
        fa_id: crate::FaId,
    ) -> FaResult<TransferFederation> {
        match self.inner.store.load_recovery(fa_id).await? {
            FaRecovery::Formed(snapshot) => {
                let (holders, past_mgs) = self.inner.store.formed_custody().await;
                Ok(TransferFederation {
                    guardian_source: snapshot.guardian_source,
                    invite_code: snapshot.federation_invite,
                    federation_size: FederationSize(u16::try_from(snapshot.seats.len()).map_err(
                        |_| FaError::Storage("formed federation has too many seats".to_owned()),
                    )?),
                    federation_name: snapshot.federation_name.unwrap_or_else(|| {
                        // Only a restored federation without a name in
                        // consensus gets here; no creation time is known.
                        crate::formation::default_federation_name(fa_id, 0)
                    }),
                    formation_id: snapshot.formation_id,
                    seats: snapshot
                        .seats
                        .into_iter()
                        .map(|seat| (seat.mg_identity, seat.locator, seat.seat_id))
                        .collect(),
                    holders,
                    past_mgs,
                })
            }
            FaRecovery::Idle | FaRecovery::Formation(_) => Err(FaError::NoActiveFormation),
        }
    }

    /// Buy the transfer's destination seat. Every change to the purchase is
    /// saved in the transfer row. A purchase that ends without a seat and
    /// without value at risk closes the transfer.
    pub(crate) async fn drive_seat_purchase(
        &self,
        transfer: &StoredGuardianTransfer,
        mut purchase: StoredSeatPurchase,
        fa_id: crate::FaId,
        run: DriverRun<'_>,
    ) -> FaResult<StoredDestinationSeat> {
        let lease = run.lease();
        let intent = &purchase.terms.clone();
        let client = MgClient::connect(
            self.inner.ports.mg_connector.as_ref(),
            &purchase.locator,
            run,
        )
        .await?;
        let payment_federation = OnceCell::new();

        // A stored paid quote whose outputs never started may be stale; give
        // back its reservation and quote again before any value moves.
        if !purchase.outputs_started
            && let Some(signed) = &purchase.signed_quote
        {
            let quote = self.verify_quote(
                0,
                signed,
                &purchase.locator,
                intent,
                fa_id,
                purchase.payment_federation_id.as_ref(),
            )?;
            if quote.terms.payment.is_some() {
                let requirements = purchase_requirements(&transfer.transfer_id, &purchase, &quote)?;
                let quotes = [quote];
                let preflight = crate::ExactPaymentPreflight::new(&requirements, &quotes)?;
                let reservation_id =
                    crate::db::payment_reservation_id(&transfer.transfer_id, &requirements);
                let recovered = run
                    .call("recovering destination seat reservation", || {
                        Ok(self
                            .inner
                            .ports
                            .payments
                            .recover_payment_reservation(&reservation_id, &preflight))
                    })
                    .await?
                    .map_err(|error| FaError::Payment(error.to_string()))?;
                if let PaymentReservationRecovery::Existing(reservation) = recovered {
                    run.call("releasing stale destination seat reservation", || {
                        Ok(self
                            .inner
                            .ports
                            .payments
                            .release_payment_reservation(reservation))
                    })
                    .await?
                    .map_err(|error| FaError::Payment(error.to_string()))?;
                }
                purchase.signed_quote = None;
                save_purchase(transfer, &purchase, fa_id, run).await?;
            }
        }

        // A code's MG that refuses the seat because its offer changed is
        // quoted again with the same grant, until the run's deadline, as in
        // formation. Any other refusal ends the purchase.
        loop {
            if purchase.signed_quote.is_none() {
                let signed = self
                    .quote_destination_seat(&purchase, &client, &payment_federation, run)
                    .await?;
                purchase.signed_quote = Some(signed);
                save_purchase(transfer, &purchase, fa_id, run).await?;
            }

            let signed = purchase
                .signed_quote
                .clone()
                .expect("the purchase holds a quote here");
            let verified = self.verify_quote(
                0,
                &signed,
                &purchase.locator,
                intent,
                fa_id,
                purchase.payment_federation_id.as_ref(),
            )?;
            let presentation = if verified.terms.payment.is_none() {
                SeatPresentation::Free(FreeSeatQuote { signed, verified })
            } else {
                let prepared = self
                    .fund_seat_purchase(transfer, &mut purchase, &verified, fa_id, run)
                    .await?;
                let Some(prepared) = prepared else {
                    // The wallet proved the payment rejected and refunded.
                    lease
                        .write_guardian_transfer(fa_id, GuardianTransferWrite::Close)
                        .await?;
                    // The payer could not pay this quote. A new approval can
                    // pick another payer.
                    return Err(FaError::SelectionReauthorizationRequired {
                        reason: crate::SelectionReauthorizationReason::SelectedPayerUnavailable,
                        failure: None,
                    });
                };
                SeatPresentation::Paid {
                    quote: PaidSeatQuote { signed, verified },
                    prepared,
                }
            };
            let created = match self
                .present_seat(
                    &transfer.transfer_id,
                    0,
                    &client,
                    &purchase.locator,
                    fa_id,
                    presentation,
                    run,
                )
                .await
            {
                // A replay of a quote the MG already accepted returns the
                // existing seat, so these refusals mean no seat was created:
                // the code was used by another quote or revoked, or the MG is
                // full.
                Err(FaError::Mg(failure))
                    if purchase.admission.seat_grant().is_some()
                        && matches!(
                            failure.cause,
                            MgCause::SeatGrantUnusable | MgCause::CapacityExhausted
                        ) =>
                {
                    lease
                        .write_guardian_transfer(fa_id, GuardianTransferWrite::Close)
                        .await?;
                    return Err(code_failure(SeatGrantError::from_mg_failure(&failure)));
                }
                created => created?,
            };
            match created {
                SeatCreation::Accepted(acceptance) => {
                    return Ok(StoredDestinationSeat {
                        mg_id: purchase.mg_id,
                        locator: purchase.locator,
                        seat_id: acceptance.seat_id,
                        guardian_fee_account: Some(acceptance.guardian_fee_account),
                        holder: purchase.admission.holder(),
                    });
                }
                SeatCreation::Refused(refusal) => {
                    if let Some(proof) = refusal.release_proof {
                        run.call("releasing refused destination seat payment", || {
                            Ok(self
                                .inner
                                .ports
                                .payments
                                .release_seat_payment_reservation(proof))
                        })
                        .await?
                        .map_err(|error| FaError::Payment(error.to_string()))?;
                    }
                    if purchase.admission.seat_grant().is_some() {
                        // The MG signed the refusal, so the quote allocated
                        // nothing and the grant is still unused.
                        purchase.signed_quote = None;
                        save_purchase(transfer, &purchase, fa_id, run).await?;
                        continue;
                    }
                    lease
                        .write_guardian_transfer(fa_id, GuardianTransferWrite::Close)
                        .await?;
                    // As in Pay-and-create: the refusing MG is not available
                    // for this approval, and a new preview picks another.
                    return Err(FaError::SelectionReauthorizationRequired {
                        reason: crate::SelectionReauthorizationReason::SelectedMgUnavailable,
                        failure: Some(refusal.error),
                    });
                }
            }
        }
    }

    /// Quote the destination seat. A quote that cannot succeed closes the
    /// transfer, since nothing is reserved or paid without a quote: a
    /// selected MG that no longer sells this seat needs a new selection, and
    /// a code its MG no longer honours needs a new code.
    async fn quote_destination_seat(
        &self,
        purchase: &StoredSeatPurchase,
        client: &MgClient<F::Client>,
        payment_federation: &OnceCell<FederationId>,
        run: DriverRun<'_>,
    ) -> FaResult<SignedResponse<GetQuoteResponse>> {
        let fa_id = self.fa_id()?;
        let close = || async {
            run.lease()
                .write_guardian_transfer(fa_id, GuardianTransferWrite::Close)
                .await
        };
        let seat_grant = purchase.admission.seat_grant();
        let quoted = self
            .request_new_quote(
                0,
                client,
                &purchase.locator,
                &purchase.terms,
                fa_id,
                // A code's grant is never swapped for a selection.
                if seat_grant.is_some() {
                    QuoteAttemptPolicy::ExactRecovery
                } else {
                    QuoteAttemptPolicy::ReplaceableSelection
                },
                purchase.payment_federation_id.as_ref(),
                Some(payment_federation),
                seat_grant,
                run,
            )
            .await;
        let (signed, quote) = match quoted {
            Ok(quoted) => quoted,
            // A retry with the same payer and approval cannot succeed.
            Err(error @ FaError::SelectionReauthorizationRequired { .. }) => {
                close().await?;
                return Err(error);
            }
            Err(FaError::Mg(failure)) if seat_grant.is_some() => {
                let error = SeatGrantError::from_mg_failure(&failure);
                if error == SeatGrantError::Unreachable {
                    return Err(failure.into());
                }
                close().await?;
                return Err(code_failure(error));
            }
            Err(error) => return Err(error),
        };
        if purchase.max_msats < quote.terms.price_msats {
            close().await?;
            return Err(FaError::SelectionReauthorizationRequired {
                reason: crate::SelectionReauthorizationReason::QuoteTotalExceedsLimit,
                failure: None,
            });
        }
        Ok(signed)
    }

    /// Fund the purchase's paid quote, or replay its existing funding.
    ///
    /// `None` means the wallet proved the funding rejected and refunded.
    async fn fund_seat_purchase(
        &self,
        transfer: &StoredGuardianTransfer,
        purchase: &mut StoredSeatPurchase,
        quote: &SignatureVerified<GetQuoteResponse>,
        fa_id: crate::FaId,
        run: DriverRun<'_>,
    ) -> FaResult<Option<crate::PreparedSeatPayment<P::RefundContext>>> {
        let requirements = purchase_requirements(&transfer.transfer_id, purchase, quote)?;
        let reservation_id =
            crate::db::payment_reservation_id(&transfer.transfer_id, &requirements);
        if purchase.outputs_started {
            let recovered = run
                .call("recovering destination seat payment", || {
                    Ok(self
                        .inner
                        .ports
                        .payments
                        .recover_seat_payment(&reservation_id, quote))
                })
                .await?
                .map_err(|error| FaError::Payment(error.to_string()))?;
            match recovered {
                SeatPaymentRecovery::Prepared(prepared) => return Ok(Some(prepared)),
                SeatPaymentRecovery::Rejected(proof) => {
                    run.call("releasing rejected destination seat payment", || {
                        Ok(self
                            .inner
                            .ports
                            .payments
                            .release_seat_payment_reservation(proof))
                    })
                    .await?
                    .map_err(|error| FaError::Payment(error.to_string()))?;
                    return Ok(None);
                }
                SeatPaymentRecovery::NotStarted => {}
            }
        }
        let payer = quote
            .terms
            .payment
            .as_ref()
            .map(|terms| terms.federation_id().clone())
            .ok_or_else(|| {
                FaError::Storage("a free destination seat quote has no payment".to_owned())
            })?;
        let preflight =
            crate::ExactPaymentPreflight::new(&requirements, std::slice::from_ref(quote))?;
        let recovered = run
            .call("recovering destination seat reservation", || {
                Ok(self
                    .inner
                    .ports
                    .payments
                    .recover_payment_reservation(&reservation_id, &preflight))
            })
            .await?
            .map_err(|error| FaError::Payment(error.to_string()))?;
        let reservation = match recovered {
            PaymentReservationRecovery::Existing(reservation) => reservation,
            PaymentReservationRecovery::Absent if purchase.outputs_started => {
                return Err(FaError::Storage(
                    "destination seat payment started but its wallet reservation is absent"
                        .to_owned(),
                ));
            }
            PaymentReservationRecovery::Absent => run
                .call("reserving destination seat payment", || {
                    Ok(self
                        .inner
                        .ports
                        .payments
                        .reserve_payment_requirements(&reservation_id, &preflight))
                })
                .await?
                .map_err(|error| FaError::Payment(error.to_string()))?,
        };
        // The payer was checked when the quote was made. A payment that
        // never started may resume much later, so the current policy must
        // still allow the payer before any value moves.
        if purchase.outputs_started {
            match self.require_setup_payment_federation(&payer, run).await {
                Ok(_) => {}
                Err(error @ FaError::SelectionReauthorizationRequired { .. }) => {
                    // Mark the payment unstarted first: a crash before the
                    // close then replays as a stale quote, which releases the
                    // reservation and closes on the same policy check.
                    purchase.outputs_started = false;
                    save_purchase(transfer, purchase, fa_id, run).await?;
                    run.call("releasing destination seat reservation", || {
                        Ok(self
                            .inner
                            .ports
                            .payments
                            .release_payment_reservation(reservation))
                    })
                    .await?
                    .map_err(|error| FaError::Payment(error.to_string()))?;
                    run.lease()
                        .write_guardian_transfer(fa_id, GuardianTransferWrite::Close)
                        .await?;
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        } else {
            purchase.outputs_started = true;
            save_purchase(transfer, purchase, fa_id, run).await?;
        }
        let budget = run
            .prepare_value_call_budget("funding destination seat payment")
            .await?;
        let prepared = budget
            .poll_value_call(
                run,
                self.inner
                    .ports
                    .payments
                    .create_seat_payment(&reservation, quote),
            )
            .await?
            .map_err(|error| FaError::Payment(error.to_string()))?;
        Ok(Some(prepared))
    }
}

/// The failure of the one guardian code a replacement uses.
pub(crate) fn code_failure(error: SeatGrantError) -> FaError {
    FaError::SeatGrants {
        failures: vec![SeatGrantFailure { index: 0, error }],
    }
}

/// Save the purchase's progress in its transfer row.
async fn save_purchase(
    transfer: &StoredGuardianTransfer,
    purchase: &StoredSeatPurchase,
    fa_id: crate::FaId,
    run: DriverRun<'_>,
) -> FaResult<()> {
    let mut row = transfer.clone();
    row.stage = TransferStage::Buying(purchase.clone());
    run.lease()
        .write_guardian_transfer(fa_id, GuardianTransferWrite::Update(row))
        .await
}

/// The purchase's payment as an aggregate of one member.
fn purchase_requirements(
    transfer_id: &FormationId,
    purchase: &StoredSeatPurchase,
    quote: &SignatureVerified<GetQuoteResponse>,
) -> FaResult<PaymentRequirements> {
    let terms = quote.terms.payment.as_ref().ok_or_else(|| {
        FaError::Storage("a free destination seat quote has no payment".to_owned())
    })?;
    let seats = vec![SeatPaymentRequirement {
        index: 0,
        mg_id: purchase.mg_id,
        quote_id: quote.quote_id(),
        payment_federation_id: terms.federation_id().clone(),
        amount_msats: quote.terms.price_msats,
    }];
    let total_msats = quote.terms.price_msats;
    Ok(PaymentRequirements {
        authorization_id: crate::db::payment_authorization_id(transfer_id, total_msats, &seats),
        total_msats,
        max_total_msats: Some(purchase.max_msats),
        seats,
    })
}

/// The Fedimint line most of the answering guardians run, and the newer one
/// on a tie. During an upgrade the guardians can disagree.
pub(crate) fn federation_dkg_line(versions: &[String]) -> FaResult<FedimintdDkgVersion> {
    let mut lines = BTreeMap::<FedimintdDkgVersion, usize>::new();
    for version in versions {
        if let Ok(version) = version.parse::<FedimintdVersion>() {
            *lines.entry(version.dkg_version()).or_default() += 1;
        }
    }
    lines
        .into_iter()
        .max_by(|(left_line, left), (right_line, right)| {
            left.cmp(right).then_with(|| left_line.cmp(right_line))
        })
        .map(|(line, _)| line)
        .ok_or_else(|| {
            FaError::Selection("no guardian reported the fedimintd version it runs".to_owned())
        })
}
