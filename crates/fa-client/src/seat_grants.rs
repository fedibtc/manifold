//! Formation from guardian codes: one operator-issued SeatGrant per seat
//! ([SPEC-seat-grant](../../mg/specs/SPEC-seat-grant.md),
//! [REQ-bring-your-own-guardians](../../../specs/REQ-bring-your-own-guardians.md)).
//!
//! There is no discovery or selection: the FA supplies every code, and the
//! federation size is the number of codes. Every code is previewed with a
//! write-free `GetQuote` before any seat exists, and the formation is saved
//! with those quotes only once every code in the final set previewed, since
//! each seat is bound to its federation size. The formation then runs as any
//! free formation does.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use fedi_decentralized_domain::{MG_TRUST_MATERIAL_MAX_AGE_SECS, ProtocolV1};
use fedi_decentralized_manifold_environment::ManifoldEnvironment;
use fedi_decentralized_nostr_clients::FaNostrClient;
use fedi_decentralized_service_manifold_guardian::{
    DkgCompletionCallback, FaId, FederationName, FederationSize, FedimintdDkgVersion,
    FedimintdVersion, GetAvailabilityRequest, GetMgTrustMaterialRequest, GetQuoteRequest,
    GetQuoteResponse, InvalidSeatGrantCode, Locator, MgName, Plan, SEAT_GRANT_FEDERATION_SIZES,
    SeatGrant, SeatGrantCode, SignedResponse, Timestamp,
};
use fedimint_core::runtime::{Instant, timeout};
use futures::stream::{FuturesOrdered, StreamExt as _};
use nostr_sdk::PublicKey;

use crate::db::{InitialSeat, MgAdmission};
use crate::{
    FaClient, FaError, FaIdentity, FaPayments, FaResult, FederationConsensusReader,
    FedimintdVersionRange, FormationIntent, FormationRunOptions, ManifoldGuardianConnector,
    MgCause, MgDiscoveryOptions, MgFailure, MgOperation, NewCodeReason, SeatGrantError,
    SeatGrantFailure,
};

/// Longest a formation start spends previewing its codes, within its run
/// deadline. A guardian that has not answered by then is unreachable.
const SEAT_GRANT_PREVIEW_TIMEOUT: Duration = crate::MG_DISCOVERY_TIMEOUT;

/// What one guardian code gives, as its MG answered a preview.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeatGrantPreview {
    /// The MG's Nostr identity, as it signs its trust material and, after
    /// DKG, its peer attestation.
    pub mg_id: PublicKey,
    /// The operator's label for the code, if it has one.
    pub label: Option<String>,
    /// When the operator issued the code.
    pub issued_at: Timestamp,
    /// The Fedimint release the guardian would run.
    pub fedimintd_version: FedimintdVersion,
}

impl SeatGrantPreview {
    /// Stable two-word display name derived from [`Self::mg_id`].
    #[must_use]
    pub fn mg_name(&self) -> MgName {
        MgName::from_mg_id(self.mg_id)
    }
}

/// One code that previewed: what it gives and the free quote it was given.
struct PreviewedCode {
    locator: Locator,
    grant: SignedResponse<SeatGrant>,
    preview: SeatGrantPreview,
    signed_quote: SignedResponse<GetQuoteResponse>,
}

/// Whether an MG's live release can join a formation on this release line.
pub(crate) fn release_matches(
    version: &FedimintdVersion,
    range: &FedimintdVersionRange,
    dkg: &FedimintdDkgVersion,
) -> bool {
    version.dkg_version() == *dkg && range.contains(version)
}

/// The free quote request that presents a guardian code's grant.
pub(crate) fn seat_grant_quote_request(
    fa_id: FaId,
    fedimintd_version: FedimintdVersion,
    federation_size: FederationSize,
    grant: SignedResponse<SeatGrant>,
) -> GetQuoteRequest {
    GetQuoteRequest {
        fa_id,
        fedimintd_version,
        federation_size,
        plan: Plan::InfiniteBestEffort { price_msats: 0 },
        payment_federation_id: None,
        refund_issuance: None,
        seat_grant: Some(grant),
    }
}

fn parse_error(error: InvalidSeatGrantCode) -> SeatGrantError {
    SeatGrantError::NewCodeRequired {
        reason: match error {
            InvalidSeatGrantCode::WrongEnvironment { .. } => NewCodeReason::WrongEnvironment,
            InvalidSeatGrantCode::Malformed | InvalidSeatGrantCode::BadSignature => {
                NewCodeReason::Invalid
            }
        },
    }
}

fn code_count(codes: &[String]) -> FaResult<u16> {
    u16::try_from(codes.len())
        .ok()
        .filter(|count| *count <= *SEAT_GRANT_FEDERATION_SIZES.end())
        .ok_or_else(|| {
            FaError::InvalidIntent(format!(
                "a federation has at most {} guardians",
                SEAT_GRANT_FEDERATION_SIZES.end()
            ))
        })
}

/// Preview every code against `federation_size`, all before `deadline`.
///
/// Each code is parsed for `environment`, and its MG is asked for its trust
/// material (its Nostr identity), its live release and a free quote for the
/// grant. Quotes write nothing on the MG. A later code for an MG key or
/// identity an earlier code already names is `AlreadyAdded`, and codes off the
/// release line most codes share are `GuardianIncompatible`, so every
/// accepted code can form one federation.
async fn preview_codes<F: ManifoldGuardianConnector>(
    connector: &F,
    environment: ManifoldEnvironment,
    fa_id: FaId,
    codes: &[String],
    federation_size: FederationSize,
    fedimintd_versions: &FedimintdVersionRange,
    deadline: Instant,
) -> Vec<Result<PreviewedCode, SeatGrantError>> {
    let mut first_by_key = BTreeMap::new();
    let parsed = codes
        .iter()
        .enumerate()
        .map(|(index, code)| {
            let code = SeatGrantCode::parse(code.trim(), environment).map_err(parse_error)?;
            let index = u16::try_from(index).expect("code count checked");
            if let Some(first) = first_by_key.insert(code.locator().service_pubkey, index) {
                first_by_key.insert(code.locator().service_pubkey, first);
                return Err(SeatGrantError::AlreadyAdded { index: first });
            }
            Ok(code)
        })
        .collect::<Vec<_>>();
    let mut previews = parsed
        .into_iter()
        .map(|code| async move {
            let code = code?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            timeout(
                remaining,
                preview_code(connector, fa_id, &code, federation_size, fedimintd_versions),
            )
            .await
            .unwrap_or(Err(SeatGrantError::Unreachable))
        })
        .collect::<FuturesOrdered<_>>()
        .collect::<Vec<_>>()
        .await;

    // Two keys can still name one MG identity, which holds one seat.
    let mut first_by_mg = HashMap::new();
    for (index, preview) in previews.iter_mut().enumerate() {
        if let Ok(previewed) = preview {
            let index = u16::try_from(index).expect("code count checked");
            let first = *first_by_mg.entry(previewed.preview.mg_id).or_insert(index);
            if first != index {
                *preview = Err(SeatGrantError::AlreadyAdded { index: first });
            }
        }
    }

    // One DKG runs one release line: the line most codes share, the newer
    // one on a tie.
    let mut lines = BTreeMap::<FedimintdDkgVersion, usize>::new();
    for previewed in previews.iter().flatten() {
        *lines
            .entry(previewed.preview.fedimintd_version.dkg_version())
            .or_default() += 1;
    }
    if let Some((line, _)) = lines
        .into_iter()
        .max_by(|(left, left_count), (right, right_count)| {
            left_count.cmp(right_count).then_with(|| left.cmp(right))
        })
    {
        for preview in &mut previews {
            if preview
                .as_ref()
                .is_ok_and(|previewed| previewed.preview.fedimintd_version.dkg_version() != line)
            {
                *preview = Err(SeatGrantError::GuardianIncompatible);
            }
        }
    }
    previews
}

/// Ask one code's MG who it is, what it runs and for a free quote.
async fn preview_code<F: ManifoldGuardianConnector>(
    connector: &F,
    fa_id: FaId,
    code: &SeatGrantCode,
    federation_size: FederationSize,
    fedimintd_versions: &FedimintdVersionRange,
) -> Result<PreviewedCode, SeatGrantError> {
    let locator = code.locator();
    let failure = |operation, cause| {
        SeatGrantError::from_mg_failure(&MgFailure {
            mg: locator.service_pubkey,
            operation,
            cause,
        })
    };
    let client = connector
        .connect(locator)
        .await
        .map_err(|_| failure(MgOperation::Connect, MgCause::Transport))?;

    let trust_material = crate::mg::fold_transport(
        connector
            .get_mg_trust_material(
                &client,
                GetMgTrustMaterialRequest {
                    version: ProtocolV1,
                },
            )
            .await,
    )
    // Trust material is not a formation verb; any refusal of it means the
    // MG cannot take part, while a lost call is worth a retry.
    .map_err(|cause| match cause {
        MgCause::Transport => SeatGrantError::Unreachable,
        _ => SeatGrantError::GuardianIncompatible,
    })?;
    let now = Timestamp(fedimint_core::time::duration_since_epoch().as_secs());
    let material = trust_material
        .verify_for_mg_age(
            &trust_material.material.mg_pubkey,
            now,
            MG_TRUST_MATERIAL_MAX_AGE_SECS,
        )
        .map_err(|_| SeatGrantError::GuardianIncompatible)?;
    let mg_id = PublicKey::parse(&material.mg_pubkey.0)
        .map_err(|_| SeatGrantError::GuardianIncompatible)?;

    let availability = crate::mg::fold_transport(
        connector
            .get_availability(&client, GetAvailabilityRequest)
            .await,
    )
    .map_err(|cause| failure(MgOperation::GetAvailability, cause))?;
    let fedimintd_version = availability.fedimintd_version;
    if !fedimintd_versions.contains(&fedimintd_version)
        || !fedimintd_version.dkg_version().is_fedi()
    {
        return Err(SeatGrantError::GuardianIncompatible);
    }

    let request = seat_grant_quote_request(
        fa_id,
        fedimintd_version.clone(),
        federation_size,
        code.signed_grant().clone(),
    );
    let signed_quote =
        crate::mg::fold_transport(connector.get_quote(&client, request.clone()).await)
            .map_err(|cause| failure(MgOperation::GetQuote, cause))?;
    let quote = signed_quote
        .verify(&locator.service_pubkey)
        .map_err(|_| SeatGrantError::GuardianIncompatible)?;
    if quote.terms.request != request
        || quote.terms.payment.is_some()
        || quote.terms.check_coherent().is_err()
    {
        return Err(SeatGrantError::GuardianIncompatible);
    }
    let grant = code.grant();
    Ok(PreviewedCode {
        locator: locator.clone(),
        grant: code.signed_grant().clone(),
        preview: SeatGrantPreview {
            mg_id,
            label: grant.label.as_ref().map(|label| label.as_str().to_owned()),
            issued_at: grant.issued_at,
            fedimintd_version,
        },
        signed_quote,
    })
}

impl<I, P, N, F, C> FaClient<I, P, N, F, C>
where
    I: FaIdentity,
    P: FaPayments,
    N: FaNostrClient,
    F: ManifoldGuardianConnector,
    C: FederationConsensusReader,
{
    /// Preview guardian codes, the list in the order the FA added them.
    ///
    /// Read-only: no state is written and no lease taken, and each MG only
    /// quotes, which writes nothing on its side either, so call it as often
    /// as the list changes. Each code gets its own result. A code is
    /// `AlreadyAdded` when an earlier code names the same MG, and
    /// `GuardianIncompatible` when its MG runs another Fedimint release line
    /// than most codes. Codes are quoted for a federation of their own count,
    /// at least 4; a federation has at most 20 guardians, and a longer list is
    /// an invalid intent. One deadline from `options` covers every code; a code
    /// whose MG has not answered by then is `Unreachable`.
    pub async fn preview_seat_grants(
        &self,
        codes: &[String],
        fedimintd_versions: &FedimintdVersionRange,
        options: MgDiscoveryOptions,
    ) -> FaResult<Vec<Result<SeatGrantPreview, SeatGrantError>>> {
        let count = code_count(codes)?;
        let federation_size = FederationSize(count.max(*SEAT_GRANT_FEDERATION_SIZES.start()));
        let deadline = Instant::now()
            .checked_add(options.timeout())
            .expect("clamped discovery timeout fits the monotonic deadline domain");
        Ok(preview_codes(
            self.inner.ports.mg_connector.as_ref(),
            self.inner.manifold_environment,
            self.fa_id()?,
            codes,
            federation_size,
            fedimintd_versions,
            deadline,
        )
        .await
        .into_iter()
        .map(|preview| preview.map(|previewed| previewed.preview))
        .collect())
    }

    /// Form a federation from guardian codes, one seat per code, in the
    /// order given. The federation has as many guardians as there are codes,
    /// 4 through 20.
    ///
    /// Every code is previewed again for this exact size first. If any code
    /// fails, [`FaError::SeatGrants`] lists every failing code and nothing
    /// is saved. Otherwise the formation is saved with each code's free
    /// quote, and runs as [`Self::create_without_payer`] does: no payment, no
    /// setup-payment policy, and the usual guardian-fee arrangement after DKG.
    /// An MG that refuses a quote because its offer changed is quoted again
    /// with the same code. Once saved, a failing code is reported as
    /// [`FaError::SeatGrants`] for its seat, and the formation stays for
    /// resume or abandon: other codes may already have given their seats.
    pub async fn create_from_seat_grants(
        &self,
        federation_name: Option<FederationName>,
        fedimintd_versions: FedimintdVersionRange,
        codes: &[String],
        options: FormationRunOptions,
    ) -> FaResult<()> {
        self.create_from_seat_grants_inner(
            federation_name,
            fedimintd_versions,
            codes,
            None,
            options,
        )
        .await
    }

    /// [`Self::create_from_seat_grants`] with one DKG completion callback,
    /// handled as in [`Self::pay_and_create_with_callback`].
    pub async fn create_from_seat_grants_with_callback(
        &self,
        federation_name: Option<FederationName>,
        fedimintd_versions: FedimintdVersionRange,
        codes: &[String],
        completion_callback: DkgCompletionCallback,
        options: FormationRunOptions,
    ) -> FaResult<()> {
        self.create_from_seat_grants_inner(
            federation_name,
            fedimintd_versions,
            codes,
            Some(completion_callback),
            options,
        )
        .await
    }

    async fn create_from_seat_grants_inner(
        &self,
        federation_name: Option<FederationName>,
        fedimintd_versions: FedimintdVersionRange,
        codes: &[String],
        completion_callback: Option<DkgCompletionCallback>,
        options: FormationRunOptions,
    ) -> FaResult<()> {
        let federation_size = FederationSize(code_count(codes)?);
        let intent =
            FormationIntent::for_seat_grants(federation_name, federation_size, fedimintd_versions)?;
        let deadline = Instant::now()
            .checked_add(SEAT_GRANT_PREVIEW_TIMEOUT.min(options.run_timeout()))
            .expect("preview timeout fits the monotonic deadline domain");
        let previews = preview_codes(
            self.inner.ports.mg_connector.as_ref(),
            self.inner.manifold_environment,
            self.fa_id()?,
            codes,
            federation_size,
            intent.fedimintd_versions(),
            deadline,
        )
        .await;
        let failures = previews
            .iter()
            .enumerate()
            .filter_map(|(index, preview)| {
                preview.as_ref().err().map(|error| SeatGrantFailure {
                    index: u16::try_from(index).expect("code count checked"),
                    error: *error,
                })
            })
            .collect::<Vec<_>>();
        if !failures.is_empty() {
            return Err(FaError::SeatGrants { failures });
        }
        let previews = previews.into_iter().flatten().collect::<Vec<_>>();
        let fedimintd_dkg_version = previews
            .first()
            .expect("the size check admits at least four codes")
            .preview
            .fedimintd_version
            .dkg_version();
        let seats = previews
            .into_iter()
            .enumerate()
            .map(|(index, previewed)| {
                InitialSeat::quoted(
                    index,
                    previewed.locator,
                    MgAdmission::fresh_seat_grant(previewed.preview.mg_id, previewed.grant),
                    previewed.signed_quote,
                )
            })
            .collect();
        self.create_with_seats_and_callback(
            intent,
            seats,
            None,
            fedimintd_dkg_version,
            completion_callback,
            options,
        )
        .await
    }
}
