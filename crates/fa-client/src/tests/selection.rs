//! Tests for the randomized selection walk and its preview API.
//!
//! The price budget, issuer cap, random draw, lazy badge verification
//! order, bounded envelope prefix, and deadline semantics these tests pin
//! are recorded in
//! `crates/fa-client/specs/ARCH-fa-client-discovery-selection.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use fedi_decentralized_domain::{HolderAuthorizationEnvelope, parse_trust_score_badge_v1};
use fedi_decentralized_peer_badge_verifier::{
    PeerBadgeVerificationError, PeerBadgeVerifierProvenance,
};
use fedi_decentralized_service_manifold_guardian::{
    FmResult, GetAvailabilityRequest, GetAvailabilityResponse, GetQuoteRequest, GetQuoteResponse,
    ManifoldGuardianError, SignedResponse,
};
use fedimint_core::runtime::Instant;
use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};

use super::discovery::{
    AD_PRICE_MSATS, NOW, ad_event, envelope, envelope_with_issuer, generous_deadline, holder_keys,
    issuer_keys, mg_keys, payload, registry, requirements, self_authorized_payload, service_pubkey,
};
use super::*;
use crate::discovery::discover_mg_candidates_with;
use crate::selection::{
    LiveAvailabilityProber, LiveProbeOutcome, SeatDraw, SelectionAvailabilityProber,
    SelectionBadgeVerifier, preview_mg_replacements_with, preview_mg_selection_until,
    preview_mg_selection_with, select_mg_seats,
};

/// The draw a test without its own seed uses, so its selection is
/// reproducible.
fn test_rng() -> StdRng {
    StdRng::seed_from_u64(0)
}

/// Ad-only walk for tests that pin pre-probe selection semantics: no
/// transport capability, every probe is skipped.
struct AdOnlySelection;

impl SelectionAvailabilityProber for AdOnlySelection {
    async fn probe(&self, _locator: &crate::Locator) -> LiveProbeOutcome {
        LiveProbeOutcome::Skipped
    }
}
use crate::{
    GuardianReplacementId, GuardianReplacementRequirements, GuardianReplacementSeat,
    MgReplacementPreview, MgSelectionRequest, SeatProvenance,
};

/// Deterministic stand-in for the shared verifier: verification succeeds
/// with facts projected from the envelope unless the envelope's subject is
/// in the injected rejection set.
#[derive(Clone, Default)]
struct StubBadgeVerifier {
    reject_subjects: Arc<Mutex<HashSet<PublicKey>>>,
    /// Issuers outside the trusted roots; every other issuer is trusted.
    untrusted_issuers: Arc<Mutex<HashSet<PublicKey>>>,
    calls: Arc<AtomicUsize>,
    attempted_subjects: Arc<Mutex<Vec<PublicKey>>>,
    delay: Option<Duration>,
}

impl StubBadgeVerifier {
    fn rejecting(subject: PublicKey) -> Self {
        let stub = Self::default();
        stub.reject_subjects
            .lock()
            .expect("test lock")
            .insert(subject);
        stub
    }

    fn slowly_rejecting(subjects: impl IntoIterator<Item = PublicKey>, delay: Duration) -> Self {
        let mut stub = Self::default();
        stub.reject_subjects
            .lock()
            .expect("test lock")
            .extend(subjects);
        stub.delay = Some(delay);
        stub
    }
}

impl SelectionBadgeVerifier for StubBadgeVerifier {
    fn trusts_issuer(&self, issuer: &PublicKey) -> bool {
        !self
            .untrusted_issuers
            .lock()
            .expect("test lock")
            .contains(issuer)
    }

    async fn verify_badge(
        &self,
        envelope: &HolderAuthorizationEnvelope,
    ) -> Result<crate::VerifiedBadgeFacts, PeerBadgeVerificationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let subject = envelope.holder_authorization.authorization.subject_pubkey.0;
        self.attempted_subjects
            .lock()
            .expect("test lock")
            .push(subject);
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        if self
            .reject_subjects
            .lock()
            .expect("test lock")
            .contains(&subject)
        {
            return Err(PeerBadgeVerificationError::CredentialRevoked);
        }
        Ok(crate::VerifiedBadgeFacts {
            issuer: envelope.signed_credential.credential.issuer_id_pubkey.0,
            holder: envelope
                .holder_authorization
                .authorization
                .holder_id_pubkey
                .0,
            subject,
            badge: parse_trust_score_badge_v1(&envelope.signed_credential.credential)
                .expect("test badge parses"),
        })
    }
}

/// Verifier whose only in-flight work is cancelled when its future is dropped.
struct PendingBadgeVerifier {
    started: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

impl SelectionBadgeVerifier for PendingBadgeVerifier {
    fn trusts_issuer(&self, _issuer: &PublicKey) -> bool {
        true
    }

    async fn verify_badge(
        &self,
        _envelope: &HolderAuthorizationEnvelope,
    ) -> Result<crate::VerifiedBadgeFacts, PeerBadgeVerificationError> {
        struct CancellationGuard(Arc<AtomicBool>);

        impl Drop for CancellationGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let _guard = CancellationGuard(Arc::clone(&self.cancelled));
        self.started.notify_one();
        pending().await
    }
}

/// Fully compatible live availability for the shared test request shape.
fn compatible_availability() -> GetAvailabilityResponse {
    GetAvailabilityResponse {
        accepting_seats: true,
        fedimintd_version: FEDIMINTD_VERSION_0_1.parse().expect("test version parses"),
        federation_sizes: vec![FederationSize(MIN_FEDERATION_SIZE)],
        plans: vec![
            fedi_decentralized_service_manifold_guardian::Plan::InfiniteBestEffort {
                price_msats: AD_PRICE_MSATS,
            },
        ],
        additional_info: Vec::new(),
    }
}

/// Configured live outcome for one stubbed service key.
#[derive(Clone)]
enum StubProbeOutcome {
    Available(GetAvailabilityResponse),
    Unreachable,
    Hang,
}

/// Deterministic stand-in for the live availability probe: outcomes come
/// from a per-service-key table, unlisted keys answer with a fully
/// compatible live response, and every dialed key is recorded in walk
/// order.
#[derive(Clone, Default)]
struct StubProber {
    outcomes: Arc<Mutex<BTreeMap<secp256k1::XOnlyPublicKey, StubProbeOutcome>>>,
    dialed: Arc<Mutex<Vec<secp256k1::XOnlyPublicKey>>>,
}

impl StubProber {
    fn with_outcome(service_pubkey: secp256k1::XOnlyPublicKey, outcome: StubProbeOutcome) -> Self {
        let stub = Self::default();
        stub.outcomes
            .lock()
            .expect("test lock")
            .insert(service_pubkey, outcome);
        stub
    }

    fn dialed(&self) -> Vec<secp256k1::XOnlyPublicKey> {
        self.dialed.lock().expect("test lock").clone()
    }
}

impl SelectionAvailabilityProber for StubProber {
    async fn probe(&self, locator: &crate::Locator) -> LiveProbeOutcome {
        self.dialed
            .lock()
            .expect("test lock")
            .push(locator.service_pubkey);
        let outcome = self
            .outcomes
            .lock()
            .expect("test lock")
            .get(&locator.service_pubkey)
            .cloned();
        match outcome {
            None => LiveProbeOutcome::Available(compatible_availability()),
            Some(StubProbeOutcome::Available(availability)) => {
                LiveProbeOutcome::Available(availability)
            }
            Some(StubProbeOutcome::Unreachable) => {
                LiveProbeOutcome::Unreachable("stub MG is unreachable".to_owned())
            }
            Some(StubProbeOutcome::Hang) => pending().await,
        }
    }
}

async fn eligible(events: Vec<Event>) -> Vec<crate::EligibleMgCandidate> {
    let discovery =
        discover_mg_candidates_with(&registry(events), &requirements(), generous_deadline(), NOW)
            .await
            .expect("discovery completes");
    assert!(discovery.rejected.is_empty(), "{:?}", discovery.rejected);
    // Discovery shuffles the pool; a fixed order makes a seeded walk
    // reproducible.
    let mut candidates = discovery.candidates;
    candidates.sort_by_key(|candidate| candidate.mg_id);
    candidates
}

async fn select(
    events: Vec<Event>,
    verifier: &StubBadgeVerifier,
    seats: u16,
) -> (Vec<crate::SelectedMgSeat>, Vec<RejectedAdvertisement>) {
    let candidates = eligible(events).await;
    let mut rejected = Vec::new();
    let selected = select_mg_seats(
        verifier,
        &AdOnlySelection,
        &preview_request(MIN_FEDERATION_SIZE),
        &fedimintd_version().dkg_version(),
        candidates,
        FederationSize(seats),
        BTreeMap::new(),
        BTreeSet::new(),
        BTreeMap::new(),
        generous_deadline(),
        &mut rejected,
        &mut test_rng(),
    )
    .await;
    (selected, rejected)
}

/// Probe walk variant of [`select`] with a configurable prober.
async fn select_probed(
    events: Vec<Event>,
    verifier: &StubBadgeVerifier,
    prober: &StubProber,
    seats: u16,
) -> (Vec<crate::SelectedMgSeat>, Vec<RejectedAdvertisement>) {
    let candidates = eligible(events).await;
    let mut rejected = Vec::new();
    let selected = select_mg_seats(
        verifier,
        prober,
        &preview_request(MIN_FEDERATION_SIZE),
        &fedimintd_version().dkg_version(),
        candidates,
        FederationSize(seats),
        BTreeMap::new(),
        BTreeSet::new(),
        BTreeMap::new(),
        generous_deadline(),
        &mut rejected,
        &mut test_rng(),
    )
    .await;
    (selected, rejected)
}

#[tokio::test]
async fn replacement_preview_excludes_every_persisted_sibling_locator() {
    let excluded_mg = mg_keys(1);
    let fresh_mg = mg_keys(2);
    let mut excluded_payload = self_authorized_payload(&excluded_mg);
    excluded_payload.service_pubkey = excluded_mg.public_key().to_string();
    let mut fresh_payload = self_authorized_payload(&fresh_mg);
    fresh_payload.service_pubkey = fresh_mg.public_key().to_string();
    let events = vec![
        ad_event(&excluded_mg, excluded_payload),
        ad_event(&fresh_mg, fresh_payload),
    ];
    let previous_locator = locator(0);
    let requirements = GuardianReplacementRequirements {
        replacement_id: GuardianReplacementId::from_digest([17; 32]),
        seats: vec![GuardianReplacementSeat {
            index: 3,
            previous_mg_id: test_mg_id(0),
            previous_quote_id: QuoteId([41; 32]),
            previous_locator,
        }],
    };
    let request = MgSelectionRequest::new(
        FederationSize(MIN_FEDERATION_SIZE),
        fedimintd_version_range(),
        PlanPreference::InfiniteBestEffort,
    )
    .unwrap();
    let excluded_service_key = excluded_mg
        .public_key()
        .to_string()
        .parse()
        .expect("Nostr x-only key is a service key");
    let preview = preview_mg_replacements_with(
        &registry(events),
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        test_peer_badge_verifier().provenance(),
        &request,
        &fedimintd_version().dkg_version(),
        requirements.clone(),
        BTreeSet::from([excluded_service_key]),
        BTreeMap::new(),
        BTreeSet::new(),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .unwrap();

    assert_eq!(preview.requirements(), &requirements);
    assert_eq!(preview.seats().len(), 1);
    assert_eq!(preview.valid_until(), Timestamp(NOW + 300));
    assert_eq!(
        preview.seats()[0]
            .candidate()
            .locator()
            .service_pubkey
            .to_string(),
        fresh_mg.public_key().to_string(),
        "preview must not offer an existing or terminal sibling again",
    );
}

#[tokio::test]
async fn replacement_preview_skips_a_retained_service_key_and_draws_again() {
    let colliding_mg = mg_keys(1);
    let fallback_mg = mg_keys(2);
    let issuer = issuer_keys(1);
    let retained_service_pubkey = manager_key(0).x_only_public_key().0;
    let fallback_service_pubkey = manager_key(1).x_only_public_key().0;
    let events = vec![
        issuer_ad_with_service_pubkey(&colliding_mg, &issuer, 0, 1, retained_service_pubkey),
        issuer_ad_with_service_pubkey(&fallback_mg, &issuer, 1, 1, fallback_service_pubkey),
    ];
    let requirements = GuardianReplacementRequirements {
        replacement_id: serde_json::from_value(serde_json::json!("42".repeat(32)))
            .expect("canonical replacement digest parses"),
        seats: vec![GuardianReplacementSeat {
            index: 3,
            previous_mg_id: test_mg_id(3),
            previous_quote_id: QuoteId([42; 32]),
            previous_locator: locator(3),
        }],
    };
    let request = MgSelectionRequest::new(
        FederationSize(MIN_FEDERATION_SIZE),
        fedimintd_version_range(),
        PlanPreference::InfiniteBestEffort,
    )
    .unwrap();
    let retained_mg = test_mg_id(0);
    let verifier = StubBadgeVerifier::default();

    let preview = preview_mg_replacements_with(
        &registry(events),
        &verifier,
        &AdOnlySelection,
        test_peer_badge_verifier().provenance(),
        &request,
        &fedimintd_version().dkg_version(),
        requirements,
        BTreeSet::new(),
        BTreeMap::from([(retained_service_pubkey, retained_mg)]),
        BTreeSet::new(),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .expect("the walk continues after the retained-authority collision");

    assert_eq!(preview.seats().len(), 1);
    assert_eq!(
        preview.seats()[0].candidate().mg_id(),
        fallback_mg.public_key(),
    );
    assert!(preview.seats()[0].candidate().locator().service_pubkey == fallback_service_pubkey);
    assert_eq!(
        verifier.calls.load(Ordering::SeqCst),
        2,
        "the cheaper colliding candidate is drawn first, verified, and rejected",
    );
}

#[tokio::test]
async fn replacement_counts_retained_issuers_toward_the_cap() {
    // Two retained siblings advertise under one issuer, which therefore
    // already holds the two seats a federation of seven allows it. The
    // replacement must come from the other issuer, read from the siblings'
    // own advertisements although the walk excludes them.
    let crowded = issuer_keys(1);
    let retained = [mg_keys(1), mg_keys(2)];
    let same_issuer = mg_keys(3);
    let other_issuer = mg_keys(4);
    let events = vec![
        issuer_ad(&retained[0], &crowded, 1_000, 1),
        issuer_ad(&retained[1], &crowded, 1_000, 1),
        issuer_ad(&same_issuer, &crowded, 1_000, 1),
        issuer_ad(&other_issuer, &issuer_keys(2), 1_000, 1),
    ];
    let requirements = GuardianReplacementRequirements {
        replacement_id: GuardianReplacementId::from_digest([23; 32]),
        seats: vec![GuardianReplacementSeat {
            index: 3,
            previous_mg_id: test_mg_id(3),
            previous_quote_id: QuoteId([43; 32]),
            previous_locator: locator(3),
        }],
    };
    let replace = async |retained_service_pubkeys: BTreeMap<_, _>, seed| {
        preview_mg_replacements_with(
            &registry(events.clone()),
            &StubBadgeVerifier::default(),
            &AdOnlySelection,
            test_peer_badge_verifier().provenance(),
            &preview_request(MIN_FEDERATION_SIZE),
            &fedimintd_version().dkg_version(),
            requirements.clone(),
            retained.iter().map(Keys::public_key).collect(),
            retained_service_pubkeys,
            BTreeSet::new(),
            generous_deadline(),
            NOW,
            || NOW,
            &mut StdRng::seed_from_u64(seed),
        )
        .await
        .expect("one replacement fits")
        .seats()[0]
            .candidate()
            .mg_id()
    };
    let retained_service_pubkeys = retained
        .iter()
        .map(|mg| (service_pubkey(mg), mg.public_key()))
        .collect::<BTreeMap<_, _>>();

    for seed in 0..16 {
        assert_eq!(
            replace(retained_service_pubkeys.clone(), seed).await,
            other_issuer.public_key(),
            "seed {seed}"
        );
    }
    // Without the retained siblings the cap has room for both candidates.
    let mut drawn = BTreeSet::new();
    for seed in 0..16 {
        drawn.insert(replace(BTreeMap::new(), seed).await);
    }
    assert!(drawn.contains(&same_issuer.public_key()));
}

async fn replacement_preview_for_public_approval(
    requirements: GuardianReplacementRequirements,
    excluded: BTreeSet<PublicKey>,
    advertised_price_msats: u64,
    completed_at: u64,
) -> MgReplacementPreview {
    replacement_preview_for_version(
        requirements,
        excluded,
        advertised_price_msats,
        FEDIMINTD_VERSION_0_1,
        completed_at,
    )
    .await
}

async fn replacement_preview_for_version(
    requirements: GuardianReplacementRequirements,
    excluded: BTreeSet<PublicKey>,
    advertised_price_msats: u64,
    version: &str,
    completed_at: u64,
) -> MgReplacementPreview {
    let mg = mg_keys(19);
    let issuer = issuer_keys(1);
    let service_pubkey = manager_key(usize::from(MAX_FEDERATION_SIZE))
        .x_only_public_key()
        .0;
    let event = issuer_ad_for_version_and_service_key_at(
        &mg,
        &issuer,
        advertised_price_msats,
        version,
        service_pubkey,
        NOW,
    );
    let registry = registry(vec![event]);
    let request = MgSelectionRequest::new(
        FederationSize(MIN_FEDERATION_SIZE),
        FedimintdVersionRange::new(
            "0.12.0".parse().expect("range minimum parses"),
            "0.12.3".parse().expect("range maximum parses"),
        )
        .expect("replacement range is ordered"),
        PlanPreference::InfiniteBestEffort,
    )
    .expect("test replacement request is valid");

    preview_mg_replacements_with(
        &registry,
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        test_peer_badge_verifier().provenance(),
        &request,
        &fedimintd_version().dkg_version(),
        requirements,
        excluded,
        BTreeMap::new(),
        BTreeSet::new(),
        generous_deadline(),
        NOW,
        || completed_at,
        &mut test_rng(),
    )
    .await
    .expect("replacement preview succeeds")
}

#[tokio::test]
async fn replacement_preview_accepts_patch_skew_in_the_selected_dkg_identity() {
    let requirements = GuardianReplacementRequirements {
        replacement_id: GuardianReplacementId::from_digest([99; 32]),
        seats: vec![GuardianReplacementSeat {
            index: 3,
            previous_mg_id: test_mg_id(0),
            previous_quote_id: QuoteId([42; 32]),
            previous_locator: locator(0),
        }],
    };
    let preview = replacement_preview_for_version(
        requirements,
        BTreeSet::new(),
        AD_PRICE_MSATS,
        "0.12.2+fedi",
        NOW,
    )
    .await;

    assert_eq!(preview.seats().len(), 1);
}

#[tokio::test]
async fn replacement_preview_public_approval_seals_cap_and_expires_before_effects() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database, payments, mg_state.clone(), config).await;
    let initial_cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);
    let error = client
        .pay_and_create(
            intent(),
            selection_approval(initial_cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            FaError::Mg(MgFailure {
                cause: MgCause::OfferChanged,
                ..
            })
        ),
        "{error:?}"
    );
    let status = client.status();
    let initial_formation = formation(&status);
    let FormationActionRequired::ReplaceGuardians(requirements) = initial_formation
        .action_required
        .clone()
        .expect("the refused selected seat requires replacement")
    else {
        panic!("selected refusal exposed the wrong recovery action")
    };
    let replaced_index = requirements.seats[0].index;
    let excluded = initial_formation
        .seats
        .iter()
        .map(|seat| {
            PublicKey::from_slice(&seat.locator.service_pubkey.serialize())
                .expect("formation service key is a valid Nostr public key")
        })
        .collect::<BTreeSet<_>>();

    let below_estimate = replacement_preview_for_public_approval(
        requirements.clone(),
        excluded.clone(),
        PAYMENT_AMOUNT_MSATS,
        test_now_secs(),
    )
    .await;
    assert_eq!(
        below_estimate.total_advertised_msats(),
        PAYMENT_AMOUNT_MSATS
    );
    let error = below_estimate
        .approve(PAYMENT_AMOUNT_MSATS - 1)
        .unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::AdvertisementEstimateExceedsLimit,
            failure: None
        }
    ));

    let expired_completed_at =
        test_now_secs().saturating_sub(crate::MG_SELECTION_PREVIEW_VALIDITY.as_secs() + 1);
    let expired = replacement_preview_for_public_approval(
        requirements.clone(),
        excluded.clone(),
        PAYMENT_AMOUNT_MSATS,
        expired_completed_at,
    )
    .await
    .approve(PAYMENT_AMOUNT_MSATS)
    .expect("the displayed estimate fits its cap before expiry is consumed");
    assert_eq!(expired.requirements(), &requirements);
    assert_eq!(expired.max_total_msats(), PAYMENT_AMOUNT_MSATS);
    assert_eq!(
        expired.valid_until(),
        Timestamp(expired_completed_at + crate::MG_SELECTION_PREVIEW_VALIDITY.as_secs())
    );
    let payment_calls_before_expired = payment_state.create_calls.load(Ordering::SeqCst);
    let quote_calls_before_expired = mg_state.quote_calls.load(Ordering::SeqCst);
    let create_calls_before_expired = mg_state.create_calls.load(Ordering::SeqCst);
    let error = client
        .apply_mg_replacements(expired, options())
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    let status_after_expiry = client.status();
    assert_eq!(
        formation(&status_after_expiry).action_required,
        Some(FormationActionRequired::ReplaceGuardians(
            requirements.clone()
        ))
    );
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        payment_calls_before_expired
    );
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        quote_calls_before_expired
    );
    assert_eq!(
        mg_state.create_calls.load(Ordering::SeqCst),
        create_calls_before_expired
    );

    let preview_completed_at = test_now_secs();
    let preview = replacement_preview_for_public_approval(
        requirements.clone(),
        excluded,
        PAYMENT_AMOUNT_MSATS,
        preview_completed_at,
    )
    .await;
    assert_eq!(preview.valid_until(), Timestamp(preview_completed_at + 300));
    let replacement_locator = preview.seats()[0].candidate().locator().clone();
    let approval = preview
        .approve(PAYMENT_AMOUNT_MSATS)
        .expect("the displayed estimate fits the renewed cap");
    assert_eq!(approval.requirements(), &requirements);
    assert_eq!(approval.max_total_msats(), PAYMENT_AMOUNT_MSATS);
    assert_eq!(
        approval.valid_until(),
        Timestamp(preview_completed_at + 300)
    );
    client
        .apply_mg_replacements(approval, options())
        .await
        .unwrap();

    let formed_status = client.status();
    let formed = formed(&formed_status);
    assert_eq!(
        formed.seats[usize::from(replaced_index)].locator,
        replacement_locator
    );
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        payment_calls_before_expired + 1,
        "the sealed public replacement approval funds only its exact row"
    );
}

fn priced_payload(
    mg: &Keys,
    envelopes: Vec<HolderAuthorizationEnvelope>,
    price_msats: u64,
    _slots: u32,
) -> fedi_decentralized_nostr::mg::AdvertisementPayload {
    let mut payload = payload(mg, envelopes);
    payload.plans = vec![Plan::InfiniteBestEffort { price_msats }];
    payload
}

fn issuer_ad(mg: &Keys, issuer: &Keys, price_msats: u64, slots: u32) -> Event {
    ad_event(
        mg,
        priced_payload(
            mg,
            vec![envelope_with_issuer(mg, mg.public_key(), issuer)],
            price_msats,
            slots,
        ),
    )
}

pub(super) fn issuer_ad_for_version(
    mg: &Keys,
    issuer: &Keys,
    price_msats: u64,
    version: &str,
) -> Event {
    issuer_ad_for_version_at(mg, issuer, price_msats, version, NOW)
}

pub(super) fn issuer_ad_for_version_at(
    mg: &Keys,
    issuer: &Keys,
    price_msats: u64,
    version: &str,
    now: u64,
) -> Event {
    issuer_ad_for_version_and_service_key_at(
        mg,
        issuer,
        price_msats,
        version,
        service_pubkey(mg),
        now,
    )
}

pub(super) fn issuer_ad_for_version_and_service_key_at(
    mg: &Keys,
    issuer: &Keys,
    price_msats: u64,
    version: &str,
    service_pubkey: secp256k1::XOnlyPublicKey,
    now: u64,
) -> Event {
    ad_event(
        mg,
        issuer_payload_for_version_and_service_key_at(
            mg,
            issuer,
            price_msats,
            version,
            service_pubkey,
            now,
        ),
    )
}

pub(super) fn issuer_payload_for_version_and_service_key_at(
    mg: &Keys,
    issuer: &Keys,
    price_msats: u64,
    version: &str,
    service_pubkey: secp256k1::XOnlyPublicKey,
    now: u64,
) -> fedi_decentralized_nostr::mg::AdvertisementPayload {
    let mut payload = priced_payload(
        mg,
        vec![envelope_with_issuer(mg, mg.public_key(), issuer)],
        price_msats,
        1,
    );
    payload.issued_at = now.saturating_sub(1);
    payload.expires_at = now + 3_600;
    payload.availability.fedimintd_version = version.parse().expect("test version parses");
    payload.service_pubkey = service_pubkey.to_string();
    payload
}

fn issuer_ad_with_service_pubkey(
    mg: &Keys,
    issuer: &Keys,
    price_msats: u64,
    slots: u32,
    service_pubkey: secp256k1::XOnlyPublicKey,
) -> Event {
    let mut payload = priced_payload(
        mg,
        vec![envelope_with_issuer(mg, mg.public_key(), issuer)],
        price_msats,
        slots,
    );
    payload.service_pubkey = service_pubkey.to_string();
    ad_event(mg, payload)
}

async fn verified_zero_price_selection_approval() -> MgSelectionApproval {
    let issuer = issuer_keys(1);
    let events = (0..usize::from(MIN_FEDERATION_SIZE))
        .map(|index| {
            issuer_ad_with_service_pubkey(
                &super::mg_keys(index),
                &issuer,
                0,
                1,
                manager_key(index).x_only_public_key().0,
            )
        })
        .collect::<Vec<_>>();
    let preview = preview_mg_selection_with(
        &registry(events),
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        test_peer_badge_verifier().provenance(),
        &preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        test_now_secs,
        &mut test_rng(),
    )
    .await
    .expect("the product selection is fully verified");
    assert_eq!(preview.total_advertised_msats(), 0);
    preview
        .approve(0)
        .expect("a zero cap seals an all-zero bootstrap estimate")
}

#[tokio::test]
async fn selected_verified_zero_price_bootstrap_needs_no_publisher_or_payer() {
    let approval = verified_zero_price_selection_approval().await;
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client_that_cannot_pay(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;

    client
        .create_without_payer(intent(), approval, options())
        .await
        .expect("the first verified federation forms from all-zero quotes");

    formed(&client.status());
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE),
    );
    assert!(
        mg_state
            .quote_records
            .lock()
            .expect("test quote records")
            .iter()
            .all(|record| record.payment_federation_id.is_none()),
    );
}

#[tokio::test]
async fn selected_without_payer_rejects_a_priced_live_offer_before_effects() {
    let approval = verified_zero_price_selection_approval().await;
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client_that_cannot_pay(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;

    let error = client
        .create_without_payer(intent(), approval, options())
        .await
        .expect_err("a priced live offer requires a payer retry");

    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PaymentFederationRequired,
            failure: None
        }
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn walk_seats_verified_candidates_and_projects_badge_facts() {
    let mg = mg_keys(1);
    let verifier = StubBadgeVerifier::default();
    let (seats, rejected) = select(
        vec![ad_event(&mg, self_authorized_payload(&mg))],
        &verifier,
        1,
    )
    .await;

    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(seats.len(), 1);
    let seat = &seats[0];
    assert_eq!(seat.candidate().mg_id(), mg.public_key());
    assert_eq!(
        seat.candidate().mg_name(),
        fedi_decentralized_service_manifold_guardian::MgName::from_mg_id(mg.public_key()),
    );
    assert_eq!(seat.candidate().advertised_price_msats(), AD_PRICE_MSATS);
    assert_eq!(seat.advertised_price_msats(), AD_PRICE_MSATS);
    assert_eq!(seat.provenance(), SeatProvenance::FediAttested);
    assert_eq!(seat.candidate().badge().subject(), mg.public_key());
    assert_eq!(seat.candidate().badge().holder(), mg.public_key());
    assert_eq!(
        seat.candidate().badge().issuer(),
        issuer_keys(0).public_key()
    );
    assert_eq!(
        seat.candidate().badge().badge().trust_level,
        test_peer_badge_minimum_trust_level()
    );
}

#[tokio::test]
async fn badge_subject_binding_mismatch_is_rejected() {
    // A valid badge authorizing another operator's service key, presented on
    // this MG's otherwise-valid advertisement, must fail the author binding.
    let mg = mg_keys(1);
    let other_subject = mg_keys(9).public_key();
    let event = ad_event(
        &mg,
        payload(&mg, vec![envelope(&holder_keys(), other_subject)]),
    );

    let verifier = StubBadgeVerifier::default();
    let (seats, rejected) = select(vec![event], &verifier, 1).await;
    assert!(seats.is_empty());
    assert_eq!(rejected.len(), 1);
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::SubjectMismatch
    ));
}

#[tokio::test]
async fn verifier_rejection_is_propagated() {
    let mg = mg_keys(1);
    let event = ad_event(&mg, self_authorized_payload(&mg));

    let verifier = StubBadgeVerifier::rejecting(mg.public_key());
    let (seats, rejected) = select(vec![event], &verifier, 1).await;
    assert!(seats.is_empty());
    assert_eq!(rejected.len(), 1);
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::BadgeRejected(PeerBadgeVerificationError::CredentialRevoked)
    ));
}

#[tokio::test(start_paused = true)]
async fn preview_deadline_cancels_an_in_flight_verification() {
    let events = (1..=MIN_FEDERATION_SIZE)
        .map(|index| {
            let mg = mg_keys(u8::try_from(index).expect("small test index"));
            ad_event(&mg, self_authorized_payload(&mg))
        })
        .collect::<Vec<_>>();
    let verification_started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let verifier = PendingBadgeVerifier {
        started: Arc::clone(&verification_started),
        cancelled: Arc::clone(&cancelled),
    };
    let started = verification_started.notified();
    let began = Instant::now();
    let deadline = began + Duration::from_secs(1);

    let task = tokio::spawn(async move {
        preview_mg_selection_until(
            &registry(events),
            &verifier,
            &AdOnlySelection,
            PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
            &preview_request(MIN_FEDERATION_SIZE),
            deadline,
            NOW,
            || NOW,
            &mut test_rng(),
        )
        .await
    });

    started.await;
    assert!(Instant::now() < deadline);
    assert!(!cancelled.load(Ordering::SeqCst));
    tokio::time::advance(Duration::from_secs(1)).await;

    let error = task
        .await
        .expect("selection task does not panic")
        .expect_err("the preview deadline expires");
    assert!(matches!(error, FaError::SelectionPreviewTimeout), "{error}");
    assert_eq!(Instant::now().duration_since(began), Duration::from_secs(1));
    assert!(
        cancelled.load(Ordering::SeqCst),
        "timing out the preview drops the in-flight verifier future"
    );
}

#[tokio::test(start_paused = true)]
async fn already_expired_preview_returns_timeout_before_inner_shortfall() {
    let verifier = StubBadgeVerifier::default();

    let error = preview_mg_selection_until(
        &registry(Vec::new()),
        &verifier,
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        Instant::now(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .expect_err("the absolute deadline already elapsed");

    assert!(matches!(error, FaError::SelectionPreviewTimeout), "{error}");
    assert_eq!(verifier.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn completion_at_deadline_is_timeout_even_before_timer_wake() {
    let deadline = Instant::now();
    let inner_shortfall = Err(FaError::InsufficientMgSeats {
        requested: MIN_FEDERATION_SIZE,
        selected: 0,
        seen: 0,
        eligible: 0,
    });

    let error = crate::selection::preview_result_before_deadline(inner_shortfall, deadline)
        .expect_err("completion at the deadline is a timeout");

    assert!(matches!(error, FaError::SelectionPreviewTimeout), "{error}");
}

#[tokio::test(start_paused = true)]
async fn registry_only_public_preview_uses_its_configured_deadline() {
    let query = MgRegistryQuery::new(super::discovery::SlowRegistry {
        registry: registry(Vec::new()),
        delay: Duration::from_secs(10),
    })
    .with_verifier(test_peer_badge_verifier());
    let began = Instant::now();

    let error = query
        .preview_mg_selection(
            &preview_request(MIN_FEDERATION_SIZE),
            MgDiscoveryOptions::with_timeout(Duration::from_secs(1)),
        )
        .await
        .expect_err("the public registry-only preview times out");

    assert!(matches!(error, FaError::SelectionPreviewTimeout), "{error}");
    assert_eq!(Instant::now().duration_since(began), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn full_client_public_preview_uses_its_configured_deadline() {
    let registry = TestRegistry {
        advertisement_delay: Duration::from_secs(10),
        ..TestRegistry::default()
    };
    let (payments, _) = TestPayments::new();
    let client = open_client_with_registry(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
        registry,
    )
    .await;
    let began = Instant::now();

    let error = client
        .preview_mg_selection(
            &preview_request(MIN_FEDERATION_SIZE),
            MgDiscoveryOptions::with_timeout(Duration::from_secs(1)),
        )
        .await
        .expect_err("the full public preview times out");

    assert!(matches!(error, FaError::SelectionPreviewTimeout), "{error}");
    assert_eq!(Instant::now().duration_since(began), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn preview_completing_before_the_deadline_preserves_selection() {
    let events = (1..=MIN_FEDERATION_SIZE)
        .map(|index| {
            let mg = mg_keys(u8::try_from(index).expect("small test index"));
            ad_event(&mg, self_authorized_payload(&mg))
        })
        .collect::<Vec<_>>();
    let verifier = StubBadgeVerifier {
        delay: Some(Duration::from_millis(100)),
        ..StubBadgeVerifier::default()
    };
    let began = Instant::now();
    let deadline = began + Duration::from_secs(1);

    let preview = preview_mg_selection_until(
        &registry(events),
        &verifier,
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        deadline,
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .expect("selection completes within its deadline");

    assert_eq!(preview.seats().len(), usize::from(MIN_FEDERATION_SIZE));
    assert_eq!(
        Instant::now().duration_since(began),
        Duration::from_millis(700)
    );
    assert!(Instant::now() < deadline);
}

#[tokio::test]
async fn a_badge_verifying_under_a_different_issuer_cannot_seat_the_candidate() {
    // The claimed issuer is the first envelope's untrusted claim. Here the
    // first envelope fails the subject binding, and the second verifies and
    // binds — but under a different issuer than the claim. Seating it would
    // count a verified candidate against an issuer cap it does not belong
    // to, so the candidate is dropped with the decisive typed issuer
    // mismatch.
    let mg = mg_keys(1);
    let claim = envelope_with_issuer(&holder_keys(), mg_keys(9).public_key(), &issuer_keys(1));
    let other_issuer = envelope_with_issuer(&holder_keys(), mg.public_key(), &issuer_keys(2));
    let event = ad_event(&mg, payload(&mg, vec![claim, other_issuer]));

    let verifier = StubBadgeVerifier::default();
    let (seats, rejected) = select(vec![event], &verifier, 1).await;
    assert!(seats.is_empty());
    assert_eq!(rejected.len(), 1);
    assert!(
        matches!(
            rejected[0].reason,
            AdvertisementRejection::ClaimedIssuerMismatch
        ),
        "the verified-but-mismatched badge is the decisive reason: {:?}",
        rejected[0].reason
    );
    assert_eq!(verifier.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn envelope_examination_stops_at_the_bounded_prefix() {
    // Five embedded envelopes, all failing: only the first
    // MG_ADVERTISEMENT_MAX_HOLDER_AUTHORIZATIONS cost verifier work.
    let mg = mg_keys(1);
    let other_subject = mg_keys(9).public_key();
    let envelopes = (0..5)
        .map(|_| envelope(&holder_keys(), other_subject))
        .collect::<Vec<_>>();
    let event = ad_event(&mg, payload(&mg, envelopes));

    let verifier = StubBadgeVerifier::default();
    let (seats, rejected) = select(vec![event], &verifier, 1).await;
    assert!(seats.is_empty());
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::SubjectMismatch
    ));
    assert_eq!(
        verifier.calls.load(Ordering::SeqCst),
        MG_ADVERTISEMENT_MAX_HOLDER_AUTHORIZATIONS,
        "examination stops at the bounded envelope prefix",
    );
}

#[tokio::test]
async fn later_envelope_in_the_prefix_can_seat_the_candidate() {
    // The first envelope fails the author binding; the second verifies,
    // binds, and matches the claimed issuer, so the candidate seats.
    let mg = mg_keys(1);
    let other_subject = mg_keys(9).public_key();
    let event = ad_event(
        &mg,
        payload(
            &mg,
            vec![
                envelope(&holder_keys(), other_subject),
                envelope(&holder_keys(), mg.public_key()),
            ],
        ),
    );

    let verifier = StubBadgeVerifier::default();
    let (seats, rejected) = select(vec![event], &verifier, 1).await;
    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(seats.len(), 1);
    assert_eq!(seats[0].candidate().badge().subject(), mg.public_key());
    assert_eq!(verifier.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn mixed_envelope_failures_report_the_first_in_examination_order() {
    // The reported reason follows examination order, not any preference
    // between failure kinds: whichever envelope fails first names the reason.
    let mg = mg_keys(1);
    let mismatched_subject = mg_keys(9).public_key();
    let rejected_subject = mg_keys(8).public_key();
    let mismatch = envelope(&holder_keys(), mismatched_subject);
    let rejected_envelope = envelope(&holder_keys(), rejected_subject);

    let verifier = StubBadgeVerifier::rejecting(rejected_subject);
    let (_, rejected) = select(
        vec![ad_event(
            &mg,
            payload(&mg, vec![mismatch.clone(), rejected_envelope.clone()]),
        )],
        &verifier,
        1,
    )
    .await;
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::SubjectMismatch
    ));

    let verifier = StubBadgeVerifier::rejecting(rejected_subject);
    let (_, rejected) = select(
        vec![ad_event(
            &mg,
            payload(&mg, vec![rejected_envelope, mismatch]),
        )],
        &verifier,
        1,
    )
    .await;
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::BadgeRejected(PeerBadgeVerificationError::CredentialRevoked)
    ));
}

#[tokio::test]
async fn preview_estimate_overflow_is_a_typed_selection_error() {
    // Every seat fills, but the aggregate advertised estimate overflows:
    // that is a selection outcome, not a registry failure.
    let issuer = issuer_keys(1);
    let events = (1..=MIN_FEDERATION_SIZE)
        .map(|index| {
            issuer_ad(
                &mg_keys(u8::try_from(index).expect("small test index")),
                &issuer,
                u64::MAX,
                3,
            )
        })
        .collect::<Vec<_>>();

    let error = preview_mg_selection_with(
        &registry(events),
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(error, FaError::SelectionEstimateOverflow),
        "{error}"
    );
    assert_eq!(error.code(), FaErrorCode::Selection);
}

/// The ad-only walk over `candidates` for a federation of `federation_size`,
/// filling `seats` with the draw seeded by `seed`.
async fn select_seeded(
    candidates: Vec<crate::EligibleMgCandidate>,
    federation_size: u16,
    seats: u16,
    verifier: &StubBadgeVerifier,
    seed: u64,
) -> (Vec<crate::SelectedMgSeat>, Vec<RejectedAdvertisement>) {
    let mut rejected = Vec::new();
    let selected = select_mg_seats(
        verifier,
        &AdOnlySelection,
        &preview_request(federation_size),
        &fedimintd_version().dkg_version(),
        candidates,
        FederationSize(seats),
        BTreeMap::new(),
        BTreeSet::new(),
        BTreeMap::new(),
        generous_deadline(),
        &mut rejected,
        &mut StdRng::seed_from_u64(seed),
    )
    .await;
    (selected, rejected)
}

/// Seats each verified issuer holds in `seats`.
fn seats_per_issuer(seats: &[crate::SelectedMgSeat]) -> BTreeMap<PublicKey, usize> {
    let mut per_issuer = BTreeMap::new();
    for seat in seats {
        *per_issuer
            .entry(seat.candidate().badge().issuer())
            .or_insert(0) += 1;
    }
    per_issuer
}

/// Advertisements of `count` MGs from `first_mg` on, all claiming `issuer`
/// at `price_msats`.
fn issuer_ads(first_mg: u8, count: u8, issuer: &Keys, price_msats: u64) -> Vec<Event> {
    (first_mg..first_mg + count)
        .map(|index| issuer_ad(&mg_keys(index), issuer, price_msats, 1))
        .collect()
}

#[tokio::test]
async fn issuer_cap_holds_whenever_a_set_under_it_fits_the_budget() {
    // Seven equally priced MGs claim one issuer and six more spread over
    // three others. Seven seats fit under the cap of two per issuer, so no
    // draw may give the crowded issuer a third seat, although most of the
    // pool claims it.
    let crowded = issuer_keys(1);
    let mut events = issuer_ads(1, 7, &crowded, 1_000);
    for (offset, issuer) in [issuer_keys(2), issuer_keys(3), issuer_keys(4)]
        .iter()
        .enumerate()
    {
        let first = 8 + 2 * u8::try_from(offset).expect("small index");
        events.extend(issuer_ads(first, 2, issuer, 1_000));
    }
    let candidates = eligible(events).await;

    for seed in 0..64 {
        let (seats, rejected) = select_seeded(
            candidates.clone(),
            MIN_FEDERATION_SIZE,
            MIN_FEDERATION_SIZE,
            &StubBadgeVerifier::default(),
            seed,
        )
        .await;
        assert!(rejected.is_empty(), "{rejected:?}");
        assert_eq!(seats.len(), usize::from(MIN_FEDERATION_SIZE));
        let per_issuer = seats_per_issuer(&seats);
        assert!(
            per_issuer.values().all(|&count| count <= 2),
            "seed {seed}: {per_issuer:?}"
        );
    }
}

#[tokio::test]
async fn issuer_cap_loosens_only_as_far_as_the_pool_needs() {
    // Two other issuers offer two MGs each, so seven seats need the
    // crowded issuer to hold three: the cap of two loosens by exactly one.
    let crowded = issuer_keys(1);
    let mut events = issuer_ads(1, 7, &crowded, 1_000);
    events.extend(issuer_ads(8, 2, &issuer_keys(2), 1_000));
    events.extend(issuer_ads(10, 2, &issuer_keys(3), 1_000));
    let candidates = eligible(events).await;

    for seed in 0..32 {
        let (seats, _) = select_seeded(
            candidates.clone(),
            MIN_FEDERATION_SIZE,
            MIN_FEDERATION_SIZE,
            &StubBadgeVerifier::default(),
            seed,
        )
        .await;
        assert_eq!(seats.len(), usize::from(MIN_FEDERATION_SIZE));
        assert_eq!(
            seats_per_issuer(&seats).get(&crowded.public_key()),
            Some(&3),
            "seed {seed}"
        );
    }
}

#[tokio::test]
async fn issuer_cap_never_loosens_for_price() {
    // Seven MGs of one issuer cost 100 each; three other issuers offer two
    // MGs each at 1,000. The cheapest seven would take six seats from the
    // cheap issuer, but the other issuers can fill the rest under the cap
    // of two, so the cap holds: two cheap seats and five at 1,000, every
    // seed, within 1.5 times that capped set.
    let cheap = issuer_keys(1);
    let mut events = issuer_ads(1, 7, &cheap, 100);
    events.extend(issuer_ads(8, 2, &issuer_keys(2), 1_000));
    events.extend(issuer_ads(10, 2, &issuer_keys(3), 1_000));
    events.extend(issuer_ads(12, 2, &issuer_keys(4), 1_000));
    let candidates = eligible(events).await;

    for seed in 0..32 {
        let (seats, _) = select_seeded(
            candidates.clone(),
            MIN_FEDERATION_SIZE,
            MIN_FEDERATION_SIZE,
            &StubBadgeVerifier::default(),
            seed,
        )
        .await;
        assert_eq!(seats.len(), usize::from(MIN_FEDERATION_SIZE));
        assert_eq!(
            seats_per_issuer(&seats).get(&cheap.public_key()),
            Some(&2),
            "seed {seed}"
        );
    }
}

#[test]
fn seat_draw_applies_the_issuer_cap_for_each_federation_size() {
    // The draw starts from a cap of max(1, (n-1)/3) and loosens it by one
    // only when the candidate's issuer already holds that many seats.
    let issuer = issuer_keys(1).public_key();
    for (federation_size, cap) in [(4, 1), (7, 2), (9, 2), (10, 3), (13, 4), (20, 6)] {
        let mut draw = SeatDraw::new(1, FederationSize(federation_size), BTreeMap::new());
        assert!(!draw.fitting(&[(1_000, issuer)]).is_empty());
        assert_eq!(draw.issuer_cap(), cap, "federation of {federation_size}");

        // With the issuer already holding `cap` retained seats, the draw
        // has to loosen the cap by one to seat the same candidate.
        let mut draw = SeatDraw::new(
            1,
            FederationSize(federation_size),
            BTreeMap::from([(issuer, cap)]),
        );
        assert_eq!(draw.fitting(&[(1_000, issuer)]), vec![0]);
        assert_eq!(
            draw.issuer_cap(),
            cap + 1,
            "federation of {federation_size}"
        );
    }
}

#[tokio::test]
async fn one_holder_cannot_fill_multiple_seats_even_across_issuers() {
    for retained in [false, true] {
        let holder = holder_keys();
        let mut events = (1..=10)
            .map(|index| {
                let mg = mg_keys(index);
                ad_event(
                    &mg,
                    priced_payload(
                        &mg,
                        vec![envelope_with_issuer(
                            &holder,
                            mg.public_key(),
                            &issuer_keys(index % 2),
                        )],
                        0,
                        1,
                    ),
                )
            })
            .collect::<Vec<_>>();
        let fallback = mg_keys(11);
        events.push(issuer_ad(&fallback, &issuer_keys(0), 1, 1));
        let prober = StubProber::default();
        let mut rejected = Vec::new();
        let seats = select_mg_seats(
            &StubBadgeVerifier::default(),
            &prober,
            &preview_request(MIN_FEDERATION_SIZE),
            &fedimintd_version().dkg_version(),
            eligible(events).await,
            FederationSize(3),
            BTreeMap::new(),
            if retained {
                BTreeSet::from([holder.public_key()])
            } else {
                BTreeSet::new()
            },
            BTreeMap::new(),
            generous_deadline(),
            &mut rejected,
            &mut test_rng(),
        )
        .await;
        assert_eq!(seats.len(), if retained { 1 } else { 2 });
        assert!(
            seats
                .iter()
                .any(|seat| seat.candidate().mg_id() == fallback.public_key())
        );
        assert_eq!(prober.dialed().len(), seats.len());
        assert_eq!(rejected.len(), if retained { 10 } else { 9 });
        assert!(
            rejected
                .iter()
                .all(|entry| matches!(entry.reason, AdvertisementRejection::DuplicateBadgeHolder))
        );
    }
}

#[tokio::test]
async fn distinct_verified_authors_sharing_a_service_key_cannot_both_seat() {
    let issuer = issuer_keys(1);
    let first = mg_keys(1);
    let duplicate = mg_keys(2);
    let shared_service_pubkey = service_pubkey(&first);
    let events = vec![
        issuer_ad_with_service_pubkey(&first, &issuer, 1_000, 3, shared_service_pubkey),
        issuer_ad_with_service_pubkey(&duplicate, &issuer, 2_000, 3, shared_service_pubkey),
    ];
    let candidates = eligible(events).await;

    // Either author may be drawn first; the second one drawn is rejected
    // naming the first.
    let mut first_seated = BTreeSet::new();
    for seed in 0..16 {
        let verifier = StubBadgeVerifier::default();
        let (seats, rejected) =
            select_seeded(candidates.clone(), MIN_FEDERATION_SIZE, 2, &verifier, seed).await;

        assert_eq!(seats.len(), 1);
        let seated = seats[0].candidate().mg_id();
        first_seated.insert(seated);
        assert_eq!(rejected.len(), 1);
        assert_ne!(rejected[0].author, seated);
        assert!(matches!(
            &rejected[0].reason,
            AdvertisementRejection::DuplicateServicePubkey { selected_mg }
                if *selected_mg == seated
        ));
        assert_eq!(
            rejected[0].reason.code(),
            "duplicate_service_pubkey",
            "the collision is a stable diagnostic, not a generic badge failure",
        );
        assert_eq!(
            verifier.calls.load(Ordering::SeqCst),
            2,
            "the duplicate author must verify before its service-key claim can be rejected",
        );
    }
    assert_eq!(
        first_seated,
        BTreeSet::from([first.public_key(), duplicate.public_key()]),
        "a key's first verified author is whichever the walk draws first",
    );
}

#[tokio::test]
async fn a_duplicate_service_key_is_rejected_and_the_walk_draws_again() {
    // Two free MGs share a service key and two others cost 2,000. The
    // budget is 1.5 times the cheapest three, 3,000, so while both free MGs
    // are in the pool every fitting set holds both of them: the walk always
    // draws the duplicate before it fills the three seats.
    let first = mg_keys(1);
    let first_backup = mg_keys(2);
    let duplicate = mg_keys(3);
    let duplicate_backup = mg_keys(4);
    let shared_service_pubkey = service_pubkey(&first);
    let events = vec![
        issuer_ad_with_service_pubkey(&first, &issuer_keys(1), 0, 3, shared_service_pubkey),
        issuer_ad(&first_backup, &issuer_keys(1), 2_000, 3),
        issuer_ad_with_service_pubkey(&duplicate, &issuer_keys(2), 0, 3, shared_service_pubkey),
        issuer_ad(&duplicate_backup, &issuer_keys(2), 2_000, 3),
    ];
    let candidates = eligible(events).await;

    for seed in 0..16 {
        let verifier = StubBadgeVerifier::default();
        let (seats, rejected) =
            select_seeded(candidates.clone(), MIN_FEDERATION_SIZE, 3, &verifier, seed).await;

        let selected = seats
            .iter()
            .map(|seat| seat.candidate().mg_id())
            .collect::<BTreeSet<_>>();
        assert_eq!(selected.len(), 3);
        assert!(selected.contains(&first_backup.public_key()));
        assert!(selected.contains(&duplicate_backup.public_key()));
        assert_eq!(rejected.len(), 1, "seed {seed}");
        assert!(matches!(
            &rejected[0].reason,
            AdvertisementRejection::DuplicateServicePubkey { selected_mg }
                if selected.contains(selected_mg)
        ));
        assert_eq!(verifier.calls.load(Ordering::SeqCst), 4);
    }
}

#[tokio::test]
async fn one_seat_never_costs_more_than_one_and_a_half_times_the_cheapest() {
    // One seat from one issuer: the round-robin set is the cheapest, 100, so 150 is the most a seat may cost.
    // 150 is drawn on some seeds and 151 on none.
    let at_budget = mg_keys(2);
    let over_budget = mg_keys(3);
    let events = vec![
        issuer_ad(&mg_keys(1), &issuer_keys(1), 100, 1),
        issuer_ad(&at_budget, &issuer_keys(1), 150, 1),
        issuer_ad(&over_budget, &issuer_keys(1), 151, 1),
    ];
    let candidates = eligible(events).await;

    let mut drawn = BTreeSet::new();
    for seed in 0..32 {
        let (seats, _) = select_seeded(
            candidates.clone(),
            MIN_FEDERATION_SIZE,
            1,
            &StubBadgeVerifier::default(),
            seed,
        )
        .await;
        drawn.insert(seats[0].candidate().mg_id());
    }
    assert!(drawn.contains(&at_budget.public_key()));
    assert!(!drawn.contains(&over_budget.public_key()));
}

#[tokio::test]
async fn a_seat_set_never_costs_more_than_one_and_a_half_times_the_cheapest() {
    // Two seats from two issuers: the round-robin pair is each issuer's
    // cheapest, 200 together, so a pair may cost 300. The MG at 200 fits
    // beside one at 100; the MG at 201 fits beside nothing.
    let at_budget = mg_keys(3);
    let over_budget = mg_keys(4);
    let events = vec![
        issuer_ad(&mg_keys(1), &issuer_keys(1), 100, 1),
        issuer_ad(&mg_keys(2), &issuer_keys(2), 100, 1),
        issuer_ad(&at_budget, &issuer_keys(1), 200, 1),
        issuer_ad(&over_budget, &issuer_keys(2), 201, 1),
    ];
    let candidates = eligible(events).await;

    let mut drawn = BTreeSet::new();
    for seed in 0..64 {
        let (seats, _) = select_seeded(
            candidates.clone(),
            MIN_FEDERATION_SIZE,
            2,
            &StubBadgeVerifier::default(),
            seed,
        )
        .await;
        let total = seats
            .iter()
            .map(crate::SelectedMgSeat::advertised_price_msats)
            .sum::<u64>();
        assert!(total <= 300, "seed {seed}: {total}");
        drawn.extend(seats.iter().map(|seat| seat.candidate().mg_id()));
    }
    assert!(drawn.contains(&at_budget.public_key()));
    assert!(!drawn.contains(&over_budget.public_key()));
}

#[tokio::test]
async fn a_rejected_cheap_candidate_raises_the_budget() {
    // One issuer, one seat: the round-robin set is the cheapest MG. It
    // fails its badge when verified for the budget, so the budget follows
    // the cheapest MG left, 1,000, to 1,500, and the MG at 1,400 can seat as
    // well as the one at 1,000.
    let failing = mg_keys(1);
    let near = mg_keys(3);
    let events = vec![
        issuer_ad(&failing, &issuer_keys(1), 100, 1),
        issuer_ad(&mg_keys(2), &issuer_keys(1), 1_000, 1),
        issuer_ad(&near, &issuer_keys(1), 1_400, 1),
        issuer_ad(&mg_keys(4), &issuer_keys(1), 1_501, 1),
    ];
    let candidates = eligible(events).await;

    let mut drawn = BTreeSet::new();
    for seed in 0..32 {
        let (seats, rejected) = select_seeded(
            candidates.clone(),
            MIN_FEDERATION_SIZE,
            1,
            &StubBadgeVerifier::rejecting(failing.public_key()),
            seed,
        )
        .await;
        assert_eq!(rejected.len(), 1, "the cheapest MG is verified first");
        assert_eq!(rejected[0].author, failing.public_key());
        assert!(seats[0].advertised_price_msats() <= 1_500);
        drawn.insert(seats[0].candidate().mg_id());
    }
    assert!(drawn.contains(&near.public_key()));
}

#[test]
fn seat_draw_raises_the_budget_rather_than_strand_a_filled_seat() {
    // A filled seat costs 1,000 and three free-ish candidates remain. The
    // round-robin pair takes each issuer's cheapest, 1 and 1, so 1.5 times
    // it is 3, below the 1,001 the filled seat and the cheapest completion
    // cost. This draw may spend 1,001, so the cheapest candidates still
    // complete the set: selection never fails where an exhaustive walk
    // would fill. The budget kept for later draws stays 3, since the
    // completion is not yet verified.
    let issuers = [1, 2].map(|index| issuer_keys(index).public_key());
    let mut draw = SeatDraw::new(2, FederationSize(MIN_FEDERATION_SIZE), BTreeMap::new());
    draw.seat(1_000, issuers[0]);
    let pool = [(1, issuers[0]), (1, issuers[1]), (2, issuers[1])];

    assert_eq!(draw.fitting(&pool), vec![0, 1]);
    assert_eq!(draw.budget_msats(), 3);
}

/// The two issuers `issuer_keys(1)` and `issuer_keys(2)`, lower key first.
fn ordered_issuer_pair() -> [Keys; 2] {
    let mut issuers = [issuer_keys(1), issuer_keys(2)];
    issuers.sort_by_key(Keys::public_key);
    issuers
}

#[tokio::test]
async fn a_dear_candidate_that_fails_its_badge_leaves_no_trace_in_the_budget() {
    // One replacement seat in a federation of seven, whose cap is two. The
    // lower issuer already holds two retained seats, so its own MGs at 1,000
    // and 10,000 cannot fill the seat under the cap, and the round-robin set,
    // its MG at 1,000, puts the budget at 1,500. Only the other issuer's MG
    // at 100,000 fits under the cap, so this one draw may spend 100,000. It
    // fails its badge, the cap then rises, and the budget must be 1,500
    // again: the MG at 10,000 never seats.
    let [crowded, other] = ordered_issuer_pair();
    let cheap = mg_keys(1);
    let dear = mg_keys(2);
    let failing = mg_keys(3);
    let candidates = eligible(vec![
        issuer_ad(&cheap, &crowded, 1_000, 1),
        issuer_ad(&dear, &crowded, 10_000, 1),
        issuer_ad(&failing, &other, 100_000, 1),
    ])
    .await;

    for seed in 0..32 {
        let mut rejected = Vec::new();
        let seats = select_mg_seats(
            &StubBadgeVerifier::rejecting(failing.public_key()),
            &AdOnlySelection,
            &preview_request(7),
            &fedimintd_version().dkg_version(),
            candidates.clone(),
            FederationSize(1),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::from([(crowded.public_key(), 2)]),
            generous_deadline(),
            &mut rejected,
            &mut StdRng::seed_from_u64(seed),
        )
        .await;
        assert_eq!(rejected.len(), 1, "seed {seed}");
        assert_eq!(rejected[0].author, failing.public_key(), "seed {seed}");
        assert_eq!(seats.len(), 1, "seed {seed}");
        assert_eq!(
            seats[0].candidate().mg_id(),
            cheap.public_key(),
            "seed {seed}: the seat must cost at most 1.5 times 1,000",
        );
    }
}

#[tokio::test]
async fn a_verified_candidate_sharing_a_filled_seats_holder_cannot_complete_a_set() {
    // Three seats in a federation of seven, whose cap is two. The lower
    // issuer offers MGs at 0 and 2,000, the higher at 0, 1,000 and 2,900,
    // and both free MGs share one badge holder. Both are verified for the
    // first budget, 1.5 times 0 + 0 + 2,000. Once either free MG seats, the
    // other can never seat; were it still counted, the MG at 2,900 could fit
    // beside it and force the MG at 2,000 into the set. Rejected at once, it
    // leaves a round-robin set of 3,000, so the seats cost at most 4,500.
    // A walk that seats the MG at 2,900 first is not this case: it fits
    // beside both free MGs, which only a joint check of the completion
    // would catch, so the bound is checked on walks that seat a free MG
    // first.
    let [lower, higher] = ordered_issuer_pair();
    let holder = holder_keys();
    let shared_holder_ad = |mg: &Keys, issuer: &Keys| {
        ad_event(
            mg,
            priced_payload(
                mg,
                vec![envelope_with_issuer(&holder, mg.public_key(), issuer)],
                0,
                1,
            ),
        )
    };
    let candidates = eligible(vec![
        shared_holder_ad(&mg_keys(1), &lower),
        issuer_ad(&mg_keys(2), &lower, 2_000, 1),
        shared_holder_ad(&mg_keys(3), &higher),
        issuer_ad(&mg_keys(4), &higher, 1_000, 1),
        issuer_ad(&mg_keys(5), &higher, 2_900, 1),
    ])
    .await;

    let mut free_first = 0;
    for seed in 0..64 {
        let mut rejected = Vec::new();
        let seats = select_mg_seats(
            &StubBadgeVerifier::default(),
            &AdOnlySelection,
            &preview_request(7),
            &fedimintd_version().dkg_version(),
            candidates.clone(),
            FederationSize(3),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            generous_deadline(),
            &mut rejected,
            &mut StdRng::seed_from_u64(seed),
        )
        .await;
        assert_eq!(seats.len(), 3, "seed {seed}");
        if seats[0].advertised_price_msats() == 0 {
            free_first += 1;
            let total = seats
                .iter()
                .map(crate::SelectedMgSeat::advertised_price_msats)
                .sum::<u64>();
            assert!(total <= 4_500, "seed {seed}: {total} > 4,500");
        }
        assert_eq!(rejected.len(), 1, "seed {seed}: {rejected:?}");
        assert!(matches!(
            rejected[0].reason,
            AdvertisementRejection::DuplicateBadgeHolder
        ));
    }
    assert!(
        free_first >= 16,
        "only {free_first} walks seat a free MG first"
    );
}

#[tokio::test]
async fn verifying_a_completion_does_not_bias_the_draw() {
    // Two seats from three issuers' MGs at 100, 100 and 50, lowest issuer
    // first. Every MG fits beside any other, so each must take the first
    // seat with probability 1/3. The round-robin set, the first two, is
    // verified before the first draw; the cheapest completion of either of
    // them is the third, which is verified after the draw. Drawing again
    // after that verification would seat the third first with 5/9.
    let mut issuers = [issuer_keys(1), issuer_keys(2), issuer_keys(3)];
    issuers.sort_by_key(Keys::public_key);
    let mgs = [mg_keys(1), mg_keys(2), mg_keys(3)];
    let candidates = eligible(vec![
        issuer_ad(&mgs[0], &issuers[0], 100, 1),
        issuer_ad(&mgs[1], &issuers[1], 100, 1),
        issuer_ad(&mgs[2], &issuers[2], 50, 1),
    ])
    .await;

    // Over 3,000 fixed seeds each MG should seat first about 1,000 times,
    // with a standard deviation near 26; the biased draw gives the third
    // about 1,667. The seeds are fixed, so the check is deterministic.
    const RUNS: u64 = 3_000;
    let mut first_seats = BTreeMap::<PublicKey, u64>::new();
    for seed in 0..RUNS {
        let mut rejected = Vec::new();
        let seats = select_mg_seats(
            &StubBadgeVerifier::default(),
            &AdOnlySelection,
            &preview_request(MIN_FEDERATION_SIZE),
            &fedimintd_version().dkg_version(),
            candidates.clone(),
            FederationSize(2),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            generous_deadline(),
            &mut rejected,
            &mut StdRng::seed_from_u64(seed),
        )
        .await;
        assert_eq!(seats.len(), 2, "seed {seed}");
        assert!(rejected.is_empty(), "seed {seed}");
        *first_seats.entry(seats[0].candidate().mg_id()).or_insert(0) += 1;
    }
    for mg in &mgs {
        let count = first_seats.get(&mg.public_key()).copied().unwrap_or(0);
        assert!(
            count.abs_diff(RUNS / 3) <= 150,
            "{count} of {RUNS} first seats, not about a third: {first_seats:?}",
        );
    }
}

#[test]
fn seat_draw_matches_an_exhaustive_search() {
    // Random small pools, filled seats, retained seats, and caps: the draw's
    // fitting candidates, budget, and cap must equal what a search over
    // every subset finds.
    let issuers = [1, 2, 3, 4].map(|index| issuer_keys(index).public_key());
    let mut generator = StdRng::seed_from_u64(7);
    for case in 0..400 {
        let federation_size: u16 = [4, 7, 10][generator.gen_range(0..3)];
        let seats_to_fill = generator.gen_range(1..=usize::from(federation_size.min(5)));
        let mut retained = BTreeMap::new();
        for _ in 0..generator.gen_range(0..=usize::from(federation_size) - seats_to_fill) {
            *retained
                .entry(issuers[generator.gen_range(0..issuers.len())])
                .or_insert(0) += 1;
        }
        let mut draw = SeatDraw::new(
            seats_to_fill,
            FederationSize(federation_size),
            retained.clone(),
        );
        let mut held = retained.clone();
        let mut seated = Vec::new();
        let mut budget = 0u128;
        let mut cap = usize::from(((federation_size - 1) / 3).max(1));
        let mut pool = (0..generator.gen_range(seats_to_fill..=seats_to_fill + 5))
            .map(|_| {
                (
                    [0, 10, 15, 20, 40][generator.gen_range(0..5)],
                    issuers[generator.gen_range(0..issuers.len())],
                )
            })
            .collect::<Vec<_>>();
        while seated.len() < seats_to_fill && seats_to_fill - seated.len() <= pool.len() {
            let fitting = draw.fitting(&pool);
            let remaining = seats_to_fill - seated.len();
            let seated_msats = seated
                .iter()
                .map(|&(price, _)| u128::from(price))
                .sum::<u128>();

            // The cap rises, from the last one, only while no completion of
            // the remaining seats exists under it at any price.
            while cheapest_capped(&pool, remaining, &held, cap).is_none() {
                cap += 1;
            }
            assert_eq!(draw.issuer_cap(), cap, "case {case}");

            // The budget: 1.5 times the round-robin set from the filled seats
            // and the pool, never lower than before. This draw alone may
            // also spend the filled seats plus their cheapest completion
            // under the cap, whichever is higher; that never carries over.
            let baseline_pool = seated.iter().chain(&pool).copied().collect::<Vec<_>>();
            let baseline = round_robin_oracle(&baseline_pool, seats_to_fill);
            let completion =
                cheapest_capped(&pool, remaining, &held, cap).expect("the cap admits one");
            budget = budget.max(baseline * 3 / 2);
            assert_eq!(draw.budget_msats(), budget, "case {case}");
            let draw_budget = budget.max(seated_msats + completion);

            let fits = (0..pool.len())
                .filter(|&candidate| {
                    exhaustive_fit(
                        &pool,
                        candidate,
                        remaining,
                        &held,
                        cap,
                        seated_msats,
                        draw_budget,
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(fitting, fits, "case {case}");

            let drawn = fitting[generator.gen_range(0..fitting.len())];
            let (price, issuer) = pool.swap_remove(drawn);
            if generator.gen_bool(0.7) {
                draw.seat(price, issuer);
                seated.push((price, issuer));
                *held.entry(issuer).or_insert(0) += 1;
            }
        }
    }
}

/// Total of the `size` seats the round-robin walk picks from `items`, given
/// as price and claimed issuer: one queue per issuer in issuer-key order,
/// each cheapest first, popping one per queue per pass.
fn round_robin_oracle(items: &[(u64, PublicKey)], size: usize) -> u128 {
    let mut queues = BTreeMap::<PublicKey, Vec<u64>>::new();
    for &(price, issuer) in items {
        queues.entry(issuer).or_default().push(price);
    }
    let mut queues = queues
        .into_values()
        .map(|mut prices| {
            prices.sort_unstable();
            std::collections::VecDeque::from(prices)
        })
        .collect::<Vec<_>>();
    let mut picked = Vec::new();
    while picked.len() < size && queues.iter().any(|queue| !queue.is_empty()) {
        for queue in &mut queues {
            if picked.len() < size
                && let Some(price) = queue.pop_front()
            {
                picked.push(price);
            }
        }
    }
    picked.into_iter().map(u128::from).sum()
}

/// Cheapest total of `size` of `items`, given as price and claimed issuer,
/// such that every issuer the set takes from holds at most `cap` seats with
/// the `held` ones, by trying every subset; `None` when there is none.
fn cheapest_capped(
    items: &[(u64, PublicKey)],
    size: usize,
    held: &BTreeMap<PublicKey, usize>,
    cap: usize,
) -> Option<u128> {
    (0u32..1 << items.len())
        .filter(|set| set.count_ones() as usize == size)
        .filter_map(|set| {
            let mut counts = held.clone();
            let mut total = 0u128;
            let mut taken = BTreeSet::new();
            for (index, (price, issuer)) in items.iter().enumerate() {
                if set & (1 << index) != 0 {
                    *counts.entry(*issuer).or_insert(0) += 1;
                    total += u128::from(*price);
                    taken.insert(*issuer);
                }
            }
            taken
                .iter()
                .all(|issuer| counts[issuer] <= cap)
                .then_some(total)
        })
        .min()
}

/// Live probe outcome by service key: listed keys are unreachable, every
/// other one is skipped as if the walk had no transport.
struct UnreachableKeys(BTreeSet<secp256k1::XOnlyPublicKey>);

impl SelectionAvailabilityProber for UnreachableKeys {
    async fn probe(&self, locator: &crate::Locator) -> LiveProbeOutcome {
        if self.0.contains(&locator.service_pubkey) {
            LiveProbeOutcome::Unreachable("stub MG is unreachable".to_owned())
        } else {
            LiveProbeOutcome::Skipped
        }
    }
}

/// Keys of the test badge holder `index`.
fn indexed_holder_keys(index: usize) -> Keys {
    Keys::parse(&format!("{:064x}", 0x5000 + index)).expect("test holder key parses")
}

#[tokio::test]
async fn randomized_walk_fills_whenever_the_pool_can() {
    // Random pools with random prices and issuers, operators running
    // several MGs under one badge holder or one service key, badge and probe
    // failures, and retained seats. An operator's MGs can fill at most one
    // seat, and any of its MGs that passes every check can fill it, so the
    // pool can fill `min(seats, operators with a passing MG)` seats in any
    // order. The walk must fill exactly that many, within the budget
    // whenever it fills every seat.
    let mut generator = StdRng::seed_from_u64(11);
    let mut filled_pools = 0;
    let mut short_pools = 0;
    let mut priced_pools = 0;
    for case in 0..250 {
        let federation_size: u16 = [7, 10, 13][generator.gen_range(0..3)];
        let seats_to_fill = if generator.gen_bool(0.5) {
            federation_size
        } else {
            generator.gen_range(1..=3)
        };
        let replacing = seats_to_fill < federation_size;
        let pool_size = (usize::from(seats_to_fill) + generator.gen_range(0..=8))
            .saturating_sub(2)
            .max(1);

        let verifier = StubBadgeVerifier::default();
        let mut unreachable = BTreeSet::new();
        let mut retained_service_pubkeys = BTreeMap::new();
        let mut retained_holders = BTreeSet::new();
        // Per operator: whether retained seats block it, and whether any of
        // its MGs passes every check.
        let mut operators: Vec<(bool, bool)> = Vec::new();
        // Per operator: the shared holder or the shared service key.
        let mut shared: Vec<Result<Keys, secp256k1::XOnlyPublicKey>> = Vec::new();
        let mut events = Vec::new();
        let mut prices = BTreeMap::new();
        let mut issuer_of = BTreeMap::new();
        for index in 0..pool_size {
            let mg = mg_keys(u8::try_from(index + 1).expect("small pool"));
            let operator = if operators.is_empty() || generator.gen_bool(0.7) {
                let blocked = replacing && generator.gen_bool(0.15);
                let share = if generator.gen_bool(0.5) {
                    let holder = indexed_holder_keys(operators.len());
                    if blocked {
                        retained_holders.insert(holder.public_key());
                    }
                    Ok(holder)
                } else {
                    let key = service_pubkey(&mg);
                    if blocked {
                        retained_service_pubkeys.insert(key, mg_keys(200).public_key());
                    }
                    Err(key)
                };
                operators.push((blocked, false));
                shared.push(share);
                operators.len() - 1
            } else {
                generator.gen_range(0..operators.len())
            };
            let (holder, key) = match &shared[operator] {
                Ok(holder) => (holder.clone(), service_pubkey(&mg)),
                Err(key) => (indexed_holder_keys(1_000 + index), *key),
            };
            let badge_passes = generator.gen_bool(0.8);
            if !badge_passes {
                verifier
                    .reject_subjects
                    .lock()
                    .expect("test lock")
                    .insert(mg.public_key());
            }
            // An unreachable key fails every MG advertising it.
            if generator.gen_bool(0.15) {
                unreachable.insert(key);
            }
            let price = if badge_passes {
                [0, 1_000, 1_500, 2_000, 5_000, 10_000][generator.gen_range(0..6)]
            } else {
                [0, 1_000, 1_000_000][generator.gen_range(0..3)]
            };
            prices.insert(mg.public_key(), price);
            let issuer = issuer_keys(generator.gen_range(1..=4));
            issuer_of.insert(mg.public_key(), issuer.public_key());
            let mut payload = priced_payload(
                &mg,
                vec![envelope_with_issuer(&holder, mg.public_key(), &issuer)],
                price,
                1,
            );
            payload.service_pubkey = key.to_string();
            events.push((
                mg.public_key(),
                operator,
                badge_passes,
                key,
                ad_event(&mg, payload),
            ));
        }
        for (_, operator, badge_passes, key, _) in &events {
            if *badge_passes && !unreachable.contains(key) {
                operators[*operator].1 = true;
            }
        }
        let fillable = operators
            .iter()
            .filter(|(blocked, passes)| !blocked && *passes)
            .count();
        let mut retained_issuers = BTreeMap::new();
        if replacing {
            for _ in 0..generator.gen_range(0..=usize::from(federation_size - seats_to_fill)) {
                *retained_issuers
                    .entry(issuer_keys(generator.gen_range(1..=4)).public_key())
                    .or_insert(0) += 1;
            }
        }

        let mut rejected = Vec::new();
        let seats = select_mg_seats(
            &verifier,
            &UnreachableKeys(unreachable),
            &preview_request(federation_size),
            &fedimintd_version().dkg_version(),
            eligible(events.iter().map(|event| event.4.clone()).collect()).await,
            FederationSize(seats_to_fill),
            retained_service_pubkeys,
            retained_holders,
            retained_issuers,
            generous_deadline(),
            &mut rejected,
            &mut StdRng::seed_from_u64(case),
        )
        .await;

        let seats_to_fill = usize::from(seats_to_fill);
        assert_eq!(seats.len(), fillable.min(seats_to_fill), "case {case}");
        let mut operators_seated = BTreeSet::new();
        for seat in &seats {
            let operator = events
                .iter()
                .find(|event| event.0 == seat.candidate().mg_id())
                .expect("a seat comes from the pool")
                .1;
            assert!(operators_seated.insert(operator), "case {case}");
        }
        if seats.len() < seats_to_fill {
            short_pools += 1;
            continue;
        }
        filled_pools += 1;
        // When only badge failures were rejected, every badge-valid
        // candidate is still seated or undrawn, the budget came from their
        // round-robin set, and each seat was drawn with a verified cheap
        // completion: the seats cost at most 1.5 times that set.
        let only_badge_failures = rejected.iter().all(|entry| {
            matches!(
                entry.reason,
                AdvertisementRejection::BadgeRejected(_)
                    | AdvertisementRejection::SubjectMismatch
                    | AdvertisementRejection::ClaimedIssuerMismatch
            )
        });
        if !only_badge_failures {
            continue;
        }
        priced_pools += 1;
        let valid = events
            .iter()
            .filter(|event| event.2)
            .map(|event| (prices[&event.0], issuer_of[&event.0]))
            .collect::<Vec<_>>();
        let bound = round_robin_oracle(&valid, seats_to_fill);
        let total = seats
            .iter()
            .map(crate::SelectedMgSeat::advertised_price_msats)
            .sum::<u64>();
        assert!(
            2 * u128::from(total) <= 3 * bound,
            "case {case}: {total} > 1.5 * {bound}"
        );
    }
    assert!(
        filled_pools > 50 && short_pools > 50 && priced_pools > 20,
        "{filled_pools} filled, {short_pools} short, {priced_pools} priced"
    );
}

#[tokio::test]
async fn draws_on_one_pool_differ_and_reach_every_mg_within_the_budget() {
    // Twelve MGs of four issuers at spread prices and two far over budget.
    // An exhaustive search names every MG that belongs to some seven-seat
    // set within the budget and the cap of two; repeated draws must reach
    // exactly those, and two draws in a row must rarely repeat a set.
    let prices = [
        1_000, 1_000, 1_100, 1_200, 1_300, 1_400, 1_500, 1_600, 1_700, 1_800, 2_000, 2_200, 20_000,
        30_000,
    ];
    let pool = prices
        .iter()
        .enumerate()
        .map(|(index, &price)| {
            (
                price,
                issuer_keys(u8::try_from(index % 4 + 1).expect("small")).public_key(),
            )
        })
        .collect::<Vec<_>>();
    let events = pool
        .iter()
        .enumerate()
        .map(|(index, &(price, _))| {
            issuer_ad(
                &mg_keys(u8::try_from(index + 1).expect("small")),
                &issuer_keys(u8::try_from(index % 4 + 1).expect("small")),
                price,
                1,
            )
        })
        .collect();
    let candidates = eligible(events).await;
    let mut cheapest = prices;
    cheapest.sort_unstable();
    let budget = u128::from(cheapest[..7].iter().sum::<u64>()) * 3 / 2;
    let reachable = (0..pool.len())
        .filter(|&index| exhaustive_fit(&pool, index, 7, &BTreeMap::new(), 2, 0, budget))
        .map(|index| mg_keys(u8::try_from(index + 1).expect("small")).public_key())
        .collect::<BTreeSet<_>>();
    assert_eq!(reachable.len(), 12, "only the two dearest are out of reach");

    let mut drawn = BTreeSet::new();
    let mut sets = BTreeSet::new();
    let mut repeats = 0;
    let mut previous = BTreeSet::new();
    let mut rng = StdRng::seed_from_u64(3);
    for _ in 0..200 {
        let mut rejected = Vec::new();
        let seats = select_mg_seats(
            &StubBadgeVerifier::default(),
            &AdOnlySelection,
            &preview_request(MIN_FEDERATION_SIZE),
            &fedimintd_version().dkg_version(),
            candidates.clone(),
            FederationSize(MIN_FEDERATION_SIZE),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            generous_deadline(),
            &mut rejected,
            &mut rng,
        )
        .await;
        let set = seats
            .iter()
            .map(|seat| seat.candidate().mg_id())
            .collect::<BTreeSet<_>>();
        assert_eq!(set.len(), usize::from(MIN_FEDERATION_SIZE));
        if set == previous {
            repeats += 1;
        }
        drawn.extend(set.iter().copied());
        sets.insert(set.clone());
        previous = set;
    }
    assert_eq!(drawn, reachable);
    assert!(repeats <= 5, "{repeats} draws repeated the one before");
    assert!(sets.len() >= 120, "only {} distinct sets", sets.len());
}

/// Twelve honest MGs over four issuers, three each, at 1,000 to 2,100.
fn honest_offers() -> Vec<(u8, u64, u8)> {
    (0..12u8)
        .map(|index| (index + 1, 1_000 + 100 * u64::from(index), index % 4 + 1))
        .collect()
}

fn honest_pool() -> Vec<Event> {
    honest_offers()
        .into_iter()
        .map(|(mg, price, issuer)| issuer_ad(&mg_keys(mg), &issuer_keys(issuer), price, 1))
        .collect()
}

/// Total of the seven seats the round-robin walk picks from the honest pool.
fn honest_round_robin_msats() -> u64 {
    let offers = honest_offers()
        .into_iter()
        .map(|(_, price, issuer)| (price, issuer_keys(issuer).public_key()))
        .collect::<Vec<_>>();
    u64::try_from(round_robin_oracle(&offers, 7)).expect("small total")
}

/// Fill seven seats from `events` over many seeds and check that every walk
/// fills, keeps each verified issuer within the cap of two, and costs at
/// most 1.5 times the honest pool's round-robin set.
async fn assert_spam_cannot_loosen_cap_or_raise_budget(
    events: Vec<Event>,
    verifier: &StubBadgeVerifier,
    prober: &impl SelectionAvailabilityProber,
) {
    let candidates = eligible(events).await;
    for seed in 0..200 {
        let mut rejected = Vec::new();
        let seats = select_mg_seats(
            verifier,
            prober,
            &preview_request(MIN_FEDERATION_SIZE),
            &fedimintd_version().dkg_version(),
            candidates.clone(),
            FederationSize(MIN_FEDERATION_SIZE),
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
            generous_deadline(),
            &mut rejected,
            &mut StdRng::seed_from_u64(seed),
        )
        .await;
        assert_eq!(seats.len(), usize::from(MIN_FEDERATION_SIZE), "seed {seed}");
        let per_issuer = seats_per_issuer(&seats);
        assert!(
            per_issuer.values().all(|&count| count <= 2),
            "seed {seed}: {per_issuer:?}"
        );
        let total = seats
            .iter()
            .map(crate::SelectedMgSeat::advertised_price_msats)
            .sum::<u64>();
        assert!(
            2 * total <= 3 * honest_round_robin_msats(),
            "seed {seed}: {total}"
        );
    }
}

#[tokio::test]
async fn ads_that_fail_their_badge_cannot_loosen_the_cap_or_raise_the_budget() {
    // Seven advertisements, as many as the seats, claim one trusted issuer,
    // either an honest MG's or one with no honest MGs, and none verifies.
    // Free or very dear, they must not loosen the cap for the honest seats
    // or raise the budget above 1.5 times the honest round-robin set.
    let spam = (21..28).map(mg_keys).collect::<Vec<_>>();
    for spam_issuer in [issuer_keys(1), issuer_keys(9)] {
        for price in [0, 1_000_000] {
            let mut events = honest_pool();
            events.extend(spam.iter().map(|mg| issuer_ad(mg, &spam_issuer, price, 1)));
            let verifier = StubBadgeVerifier::default();
            verifier
                .reject_subjects
                .lock()
                .expect("test lock")
                .extend(spam.iter().map(Keys::public_key));

            assert_spam_cannot_loosen_cap_or_raise_budget(events, &verifier, &AdOnlySelection)
                .await;
        }
    }
}

#[tokio::test]
async fn free_ads_that_fail_the_probe_cannot_loosen_the_cap() {
    // As above, but the free MGs hold valid badges and do not answer. Valid
    // badges may set the budget; only the cap and the honest seats' price
    // are at stake here.
    let spam = (21..28).map(mg_keys).collect::<Vec<_>>();
    for spam_issuer in [issuer_keys(1), issuer_keys(9)] {
        let mut events = honest_pool();
        events.extend(spam.iter().map(|mg| issuer_ad(mg, &spam_issuer, 0, 1)));

        assert_spam_cannot_loosen_cap_or_raise_budget(
            events,
            &StubBadgeVerifier::default(),
            &UnreachableKeys(spam.iter().map(service_pubkey).collect()),
        )
        .await;
    }
}

#[tokio::test]
async fn a_forged_dear_ad_in_a_short_bucket_cannot_raise_the_budget() {
    // Issuer A has one MG and issuer B five, all at 1,000, plus a B MG at
    // 2,600. Three seats: the round-robin set takes A, B, B for 3,000, so
    // the budget is 4,500 and the 2,600 MG never fits. A forged 1,000,000
    // ad claiming A would give A a second turn and lift the round-robin
    // set to 1,002,000; it fails its badge when verified for the budget, so
    // the budget stays 4,500.
    let issuer_a = issuer_keys(1);
    let issuer_b = issuer_keys(2);
    let dear = mg_keys(7);
    let forged = mg_keys(8);
    let mut events = vec![issuer_ad(&mg_keys(1), &issuer_a, 1_000, 1)];
    events.extend((2..=6).map(|index| issuer_ad(&mg_keys(index), &issuer_b, 1_000, 1)));
    events.push(issuer_ad(&dear, &issuer_b, 2_600, 1));
    events.push(issuer_ad(&forged, &issuer_a, 1_000_000, 1));
    let candidates = eligible(events).await;

    for seed in 0..64 {
        let verifier = StubBadgeVerifier::rejecting(forged.public_key());
        let (seats, rejected) =
            select_seeded(candidates.clone(), MIN_FEDERATION_SIZE, 3, &verifier, seed).await;
        assert_eq!(seats.len(), 3, "seed {seed}");
        assert!(
            seats
                .iter()
                .all(|seat| seat.candidate().mg_id() != dear.public_key()),
            "seed {seed}"
        );
        assert!(
            rejected
                .iter()
                .any(|entry| entry.author == forged.public_key())
        );
    }

    let issuers = [issuer_a.public_key(), issuer_b.public_key()];
    let mut pool = vec![(1_000, issuers[0])];
    pool.extend([(1_000, issuers[1]); 5]);
    pool.push((2_600, issuers[1]));
    let mut draw = SeatDraw::new(3, FederationSize(MIN_FEDERATION_SIZE), BTreeMap::new());
    draw.fitting(&pool);
    assert_eq!(draw.budget_msats(), 4_500);
}

#[tokio::test]
async fn untrusted_claimed_issuers_are_dropped_before_selection() {
    // Advertisements claiming an issuer outside the trusted roots, free or
    // very dear, are rejected up front without verifier work, and the walk
    // draws exactly as it would without them.
    let made_up = (20..27).map(issuer_keys).collect::<Vec<_>>();
    let mut fakes = Vec::new();
    for (index, issuer) in made_up.iter().enumerate() {
        let index = u8::try_from(index).expect("small index");
        fakes.push(issuer_ad(&mg_keys(30 + index), issuer, 0, 1));
        fakes.push(issuer_ad(&mg_keys(40 + index), issuer, 1_000_000, 1));
    }
    let honest = eligible(honest_pool()).await;
    let with_fakes = eligible(honest_pool().into_iter().chain(fakes).collect()).await;
    assert_eq!(with_fakes.len(), honest.len() + 14);

    for seed in 0..32 {
        let verifier = StubBadgeVerifier::default();
        verifier
            .untrusted_issuers
            .lock()
            .expect("test lock")
            .extend(made_up.iter().map(Keys::public_key));
        let (seats, rejected) = select_seeded(
            with_fakes.clone(),
            MIN_FEDERATION_SIZE,
            MIN_FEDERATION_SIZE,
            &verifier,
            seed,
        )
        .await;
        assert_eq!(rejected.len(), 14);
        assert!(
            rejected.iter().all(|entry| matches!(
                entry.reason,
                AdvertisementRejection::UntrustedClaimedIssuer
            ))
        );
        assert_eq!(rejected[0].reason.code(), "untrusted_claimed_issuer");
        let honest_calls = StubBadgeVerifier::default();
        let (honest_seats, _) = select_seeded(
            honest.clone(),
            MIN_FEDERATION_SIZE,
            MIN_FEDERATION_SIZE,
            &honest_calls,
            seed,
        )
        .await;
        assert_eq!(
            seats
                .iter()
                .map(|seat| seat.candidate().mg_id())
                .collect::<Vec<_>>(),
            honest_seats
                .iter()
                .map(|seat| seat.candidate().mg_id())
                .collect::<Vec<_>>(),
            "seed {seed}"
        );
        assert_eq!(
            verifier.calls.load(Ordering::SeqCst),
            honest_calls.calls.load(Ordering::SeqCst),
            "the dropped ads cost no verification"
        );
    }
}

#[tokio::test]
async fn failing_ads_over_many_issuers_cannot_raise_the_budget() {
    // Seven made-up issuers each advertise one free and one very expensive
    // MG, and none verifies. Free ones lower the budget until they are
    // drawn; expensive ones must never raise it.
    let mut events = honest_pool();
    let mut spam = Vec::new();
    for index in 0..7u8 {
        let issuer = issuer_keys(20 + index);
        for (offset, price) in [(0, 0), (7, 1_000_000)] {
            let mg = mg_keys(30 + index + offset);
            events.push(issuer_ad(&mg, &issuer, price, 1));
            spam.push(mg.public_key());
        }
    }
    let verifier = StubBadgeVerifier::default();
    verifier
        .reject_subjects
        .lock()
        .expect("test lock")
        .extend(spam);

    assert_spam_cannot_loosen_cap_or_raise_budget(events, &verifier, &AdOnlySelection).await;
}

#[tokio::test]
async fn free_failing_ads_in_unreached_buckets_cannot_seat_a_dear_mg() {
    // Nine trusted issuers. Seven honest MGs at 1,000 sit under the seven
    // lowest issuer keys, so the round-robin set is those seven, 7,000, and
    // the budget 10,500. A dear honest MG under the lowest key would cost
    // more than that beside six others. Free ads claiming the two highest
    // keys are never in the round-robin set and never verify; they must not
    // make the dear MG fit by completing the set cheaply.
    let mut issuers = (1..=9).map(issuer_keys).collect::<Vec<_>>();
    issuers.sort_by_key(Keys::public_key);
    for dear_price in [5_000, 8_500] {
        let mut events = (0..7u8)
            .map(|index| issuer_ad(&mg_keys(index + 1), &issuers[usize::from(index)], 1_000, 1))
            .collect::<Vec<_>>();
        let dear = mg_keys(8);
        events.push(issuer_ad(&dear, &issuers[0], dear_price, 1));
        let spam = (20..28).map(mg_keys).collect::<Vec<_>>();
        for (index, mg) in spam.iter().enumerate() {
            events.push(issuer_ad(mg, &issuers[7 + index % 2], 0, 1));
        }
        let candidates = eligible(events).await;

        for seed in 0..200 {
            let verifier = StubBadgeVerifier::default();
            verifier
                .reject_subjects
                .lock()
                .expect("test lock")
                .extend(spam.iter().map(Keys::public_key));
            let (seats, _) = select_seeded(
                candidates.clone(),
                MIN_FEDERATION_SIZE,
                MIN_FEDERATION_SIZE,
                &verifier,
                seed,
            )
            .await;
            assert_eq!(seats.len(), usize::from(MIN_FEDERATION_SIZE), "seed {seed}");
            let total = seats
                .iter()
                .map(crate::SelectedMgSeat::advertised_price_msats)
                .sum::<u64>();
            assert!(total <= 10_500, "seed {seed}: {total}");
            assert!(seats_per_issuer(&seats).values().all(|&count| count <= 2));
        }
    }
}

/// Whether some set of `remaining` pool candidates that includes
/// `candidate` keeps every issuer at or under `cap` and the filled seats
/// plus the set within `budget`.
fn exhaustive_fit(
    pool: &[(u64, PublicKey)],
    candidate: usize,
    remaining: usize,
    held: &BTreeMap<PublicKey, usize>,
    cap: usize,
    seated_msats: u128,
    budget: u128,
) -> bool {
    (0u32..1 << pool.len()).any(|set| {
        if set & (1 << candidate) == 0 || set.count_ones() as usize != remaining {
            return false;
        }
        let mut counts = held.clone();
        let mut total = seated_msats;
        for (index, (price, issuer)) in pool.iter().enumerate() {
            if set & (1 << index) != 0 {
                *counts.entry(*issuer).or_insert(0) += 1;
                total += u128::from(*price);
            }
        }
        // Only issuers the set adds to are held to the cap: a retained
        // seat over it does not bar other issuers' candidates.
        pool.iter()
            .enumerate()
            .all(|(index, (_, issuer))| set & (1 << index) == 0 || counts[issuer] <= cap)
            && total <= budget
    })
}

#[tokio::test]
async fn a_failing_candidate_is_replaced_from_the_pool() {
    // The free MG is in every set within the budget, so it is drawn before
    // the walk fills; it fails its badge and the other two seat.
    let failing = mg_keys(1);
    let backup = mg_keys(2);
    let other_issuer = mg_keys(3);
    let events = vec![
        issuer_ad(&failing, &issuer_keys(1), 0, 3),
        issuer_ad(&backup, &issuer_keys(1), 2_000, 3),
        issuer_ad(&other_issuer, &issuer_keys(2), 1_500, 3),
    ];
    let candidates = eligible(events).await;

    for seed in 0..16 {
        let (seats, rejected) = select_seeded(
            candidates.clone(),
            MIN_FEDERATION_SIZE,
            2,
            &StubBadgeVerifier::rejecting(failing.public_key()),
            seed,
        )
        .await;
        assert_eq!(rejected.len(), 1);
        assert!(matches!(
            rejected[0].reason,
            AdvertisementRejection::BadgeRejected(_)
        ));
        assert_eq!(
            seats
                .iter()
                .map(|seat| seat.candidate().mg_id())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([backup.public_key(), other_issuer.public_key()]),
        );
    }
}

#[tokio::test]
async fn unwalked_candidates_cost_no_verifier_work() {
    // Verification reaches only the round-robin set the budget comes from
    // and the drawn candidates: at most twice the seats, however large the
    // pool.
    let issuer = issuer_keys(1);
    let events = (1..=10)
        .map(|index| issuer_ad(&mg_keys(index), &issuer, 1_000, 3))
        .collect::<Vec<_>>();

    for seed in 0..16 {
        let verifier = StubBadgeVerifier::default();
        let (seats, rejected) = select_seeded(
            eligible(events.clone()).await,
            MIN_FEDERATION_SIZE,
            2,
            &verifier,
            seed,
        )
        .await;
        assert!(rejected.is_empty(), "{rejected:?}");
        assert_eq!(seats.len(), 2);
        assert!(verifier.calls.load(Ordering::SeqCst) <= 4, "seed {seed}");
    }
}

/// Connector whose availability call yields a configurable result after a
/// successful connect, for probing the concrete prober's error-arm mapping.
struct AvailabilityArmConnector {
    result: fn() -> Result<FmResult<GetAvailabilityResponse>, crate::ManifoldGuardianCallError>,
}

impl crate::ManifoldGuardianConnector for AvailabilityArmConnector {
    type Client = crate::unavailable::UnavailableManifoldGuardianClient;

    async fn get_mg_trust_material(
        &self,
        _client: &Self::Client,
        _request: fedi_decentralized_service_manifold_guardian::GetMgTrustMaterialRequest,
    ) -> Result<
        FmResult<fedi_decentralized_service_manifold_guardian::GetMgTrustMaterialResponse>,
        crate::ManifoldGuardianCallError,
    > {
        Err(crate::ManifoldGuardianCallError::new(
            "unused in probe tests",
        ))
    }

    async fn connect(
        &self,
        _locator: &crate::Locator,
    ) -> Result<Self::Client, crate::ManifoldGuardianConnectorError> {
        Ok(crate::unavailable::UnavailableManifoldGuardianClient)
    }

    async fn get_availability(
        &self,
        _client: &Self::Client,
        _request: GetAvailabilityRequest,
    ) -> Result<FmResult<GetAvailabilityResponse>, crate::ManifoldGuardianCallError> {
        (self.result)()
    }

    async fn get_quote(
        &self,
        _client: &Self::Client,
        _request: GetQuoteRequest,
    ) -> Result<FmResult<SignedResponse<GetQuoteResponse>>, crate::ManifoldGuardianCallError> {
        Err(crate::ManifoldGuardianCallError::new(
            "unused in probe tests",
        ))
    }
}

#[tokio::test]
async fn concrete_prober_maps_every_arm_without_remote_text() {
    let target = locator(0);

    // No connector: the probe is skipped, the ad-only walk.
    let skipped =
        LiveAvailabilityProber::<crate::UnavailableManifoldGuardianConnector> { connector: None };
    assert!(matches!(
        skipped.probe(&target).await,
        LiveProbeOutcome::Skipped
    ));

    // Local connect failure: the sanitized connector error is reported.
    let unreachable = LiveAvailabilityProber {
        connector: Some(&crate::UnavailableManifoldGuardianConnector),
    };
    assert!(matches!(
        unreachable.probe(&target).await,
        LiveProbeOutcome::Unreachable(message)
            if message == "MG transport capability unavailable"
    ));

    // Local call failure after connect: the sanitized call error is reported.
    let call_failure = AvailabilityArmConnector {
        result: || Err(crate::ManifoldGuardianCallError::new("local stream loss")),
    };
    let prober = LiveAvailabilityProber {
        connector: Some(&call_failure),
    };
    assert!(matches!(
        prober.probe(&target).await,
        LiveProbeOutcome::Unreachable(message) if message == "local stream loss"
    ));

    // MG-returned wire error: a fixed marker, never the remote error text.
    let wire_error = AvailabilityArmConnector {
        result: || {
            Ok(Err(ManifoldGuardianError::Other(
                "remote-authored text".to_owned(),
            )))
        },
    };
    let prober = LiveAvailabilityProber {
        connector: Some(&wire_error),
    };
    assert!(matches!(
        prober.probe(&target).await,
        LiveProbeOutcome::Unreachable(message)
            if message == "Manifold Guardian returned an error to the availability probe"
    ));

    // Live response: passed through for the predicate.
    let available = AvailabilityArmConnector {
        result: || Ok(Ok(compatible_availability())),
    };
    let prober = LiveAvailabilityProber {
        connector: Some(&available),
    };
    assert!(matches!(
        prober.probe(&target).await,
        LiveProbeOutcome::Available(availability) if availability == compatible_availability()
    ));
}

#[tokio::test]
async fn unverified_candidate_is_never_dialed() {
    let issuers = [issuer_keys(1), issuer_keys(2)];
    let unverifiable = mg_keys(1);
    let backup = mg_keys(2);
    let events = vec![
        issuer_ad(&unverifiable, &issuers[0], 1_000, 3),
        issuer_ad(&backup, &issuers[0], 2_000, 3),
    ];

    let verifier = StubBadgeVerifier::rejecting(unverifiable.public_key());
    let prober = StubProber::default();
    let (seats, rejected) = select_probed(events, &verifier, &prober, 1).await;

    assert_eq!(seats.len(), 1);
    assert_eq!(rejected.len(), 1);
    assert_eq!(
        prober.dialed(),
        vec![service_pubkey(&backup)],
        "a candidate that fails badge verification costs no dial",
    );
}

#[tokio::test]
async fn live_unavailable_candidate_is_replaced_from_the_pool() {
    // The free MG is in every set within the budget, so it is drawn before
    // the walk fills. It advertises seats but its live response is closed,
    // and the other two seat.
    let stale = mg_keys(1);
    let backup = mg_keys(2);
    let other_issuer = mg_keys(3);
    let events = vec![
        issuer_ad(&stale, &issuer_keys(1), 0, 3),
        issuer_ad(&backup, &issuer_keys(1), 2_000, 3),
        issuer_ad(&other_issuer, &issuer_keys(2), 1_500, 3),
    ];

    let prober = StubProber::with_outcome(
        service_pubkey(&stale),
        StubProbeOutcome::Available(GetAvailabilityResponse {
            accepting_seats: false,
            ..compatible_availability()
        }),
    );
    let (seats, rejected) = select_probed(events, &StubBadgeVerifier::default(), &prober, 2).await;

    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].author, stale.public_key());
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::LiveNotAcceptingSeats
    ));
    assert_eq!(
        seats
            .iter()
            .map(|seat| seat.candidate().mg_id())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([backup.public_key(), other_issuer.public_key()]),
    );
}

#[tokio::test]
async fn unreachable_candidate_is_replaced_from_the_pool() {
    // As above, but the free MG does not answer the probe.
    let dead = mg_keys(1);
    let backup = mg_keys(2);
    let other_issuer = mg_keys(3);
    let events = vec![
        issuer_ad(&dead, &issuer_keys(1), 0, 3),
        issuer_ad(&backup, &issuer_keys(1), 2_000, 3),
        issuer_ad(&other_issuer, &issuer_keys(2), 1_500, 3),
    ];

    let prober = StubProber::with_outcome(service_pubkey(&dead), StubProbeOutcome::Unreachable);
    let (seats, rejected) = select_probed(events, &StubBadgeVerifier::default(), &prober, 2).await;

    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].author, dead.public_key());
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::ProbeFailed { .. }
    ));
    assert_eq!(
        seats
            .iter()
            .map(|seat| seat.candidate().mg_id())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([backup.public_key(), other_issuer.public_key()]),
    );
}

#[tokio::test]
async fn live_mismatches_reject_with_their_typed_reasons() {
    let incompatible = [
        (
            GetAvailabilityResponse {
                federation_sizes: vec![FederationSize(MIN_FEDERATION_SIZE + 1)],
                ..compatible_availability()
            },
            "live_unsupported_federation_size",
        ),
        (
            GetAvailabilityResponse {
                fedimintd_version: "9.9.9+fedi".parse().expect("test version parses"),
                ..compatible_availability()
            },
            "live_unsupported_fedimintd_version",
        ),
        (
            GetAvailabilityResponse {
                fedimintd_version: "0.11.1+acme".parse().expect("test version parses"),
                ..compatible_availability()
            },
            "live_unsupported_fedimintd_version",
        ),
        (
            GetAvailabilityResponse {
                plans: Vec::new(),
                ..compatible_availability()
            },
            "live_no_requested_plan",
        ),
    ];
    for (availability, expected_code) in incompatible {
        let mg = mg_keys(1);
        let events = vec![ad_event(&mg, self_authorized_payload(&mg))];
        let prober = StubProber::with_outcome(
            service_pubkey(&mg),
            StubProbeOutcome::Available(availability),
        );

        let (seats, rejected) =
            select_probed(events, &StubBadgeVerifier::default(), &prober, 1).await;

        assert!(seats.is_empty());
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].reason.code(), expected_code);
    }
}

#[tokio::test]
async fn duplicate_service_key_candidate_is_never_dialed() {
    // As in the test above, the budget makes the walk draw both free MGs
    // sharing a key before it fills the three seats.
    let issuers = [issuer_keys(1), issuer_keys(2)];
    let first = mg_keys(1);
    let first_backup = mg_keys(2);
    let duplicate = mg_keys(3);
    let duplicate_backup = mg_keys(4);
    let shared_service_pubkey = service_pubkey(&first);
    let events = vec![
        issuer_ad_with_service_pubkey(&first, &issuers[0], 0, 3, shared_service_pubkey),
        issuer_ad(&first_backup, &issuers[0], 2_000, 3),
        issuer_ad_with_service_pubkey(&duplicate, &issuers[1], 0, 3, shared_service_pubkey),
        issuer_ad(&duplicate_backup, &issuers[1], 2_000, 3),
    ];

    let prober = StubProber::default();
    let (seats, rejected) = select_probed(events, &StubBadgeVerifier::default(), &prober, 3).await;

    assert_eq!(seats.len(), 3);
    assert_eq!(rejected.len(), 1);
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::DuplicateServicePubkey { .. }
    ));
    // The duplicate is rejected before the probe, so exactly the three
    // seated candidates were dialed.
    assert_eq!(prober.dialed().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn hung_probe_exhausts_its_budget_and_the_walk_continues() {
    let issuer = issuer_keys(1);
    let hung = mg_keys(1);
    let backup = mg_keys(2);
    let events = vec![
        issuer_ad(&hung, &issuer, 1_000, 3),
        issuer_ad(&backup, &issuer, 2_000, 3),
    ];

    let prober = StubProber::with_outcome(service_pubkey(&hung), StubProbeOutcome::Hang);
    let began = Instant::now();
    let (seats, rejected) = select_probed(events, &StubBadgeVerifier::default(), &prober, 1).await;

    assert_eq!(rejected.len(), 1);
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::ProbeFailed { .. }
    ));
    assert_eq!(
        seats
            .iter()
            .map(|seat| seat.candidate().mg_id())
            .collect::<Vec<_>>(),
        vec![backup.public_key()],
        "a hung probe costs only its per-candidate budget, not the preview",
    );
    assert_eq!(
        Instant::now().duration_since(began),
        crate::MG_SELECTION_PROBE_TIMEOUT,
    );
}

#[tokio::test(start_paused = true)]
async fn hung_probe_at_the_walk_deadline_is_deadline_expired() {
    let issuer = issuer_keys(1);
    let hung = mg_keys(1);
    let unexamined = mg_keys(2);
    let events = vec![
        issuer_ad(&hung, &issuer, 1_000, 3),
        issuer_ad(&unexamined, &issuer, 2_000, 3),
    ];
    let candidates = eligible(events).await;
    // A walk deadline shorter than the per-probe budget: the deadline cut
    // the probe, so the typed reason is expiry and the walk stops.
    let deadline = Instant::now() + Duration::from_secs(2);

    let prober = StubProber::with_outcome(service_pubkey(&hung), StubProbeOutcome::Hang);
    let mut rejected = Vec::new();
    let seats = select_mg_seats(
        &StubBadgeVerifier::default(),
        &prober,
        &preview_request(MIN_FEDERATION_SIZE),
        &fedimintd_version().dkg_version(),
        candidates,
        FederationSize(1),
        BTreeMap::new(),
        BTreeSet::new(),
        BTreeMap::new(),
        deadline,
        &mut rejected,
        &mut test_rng(),
    )
    .await;

    assert!(seats.is_empty());
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].author, hung.public_key());
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::DeadlineExpired
    ));
    assert_eq!(prober.dialed().len(), 1, "the walk stops at expiry");
}

#[tokio::test]
async fn probing_preview_backfills_stale_ads_from_the_pool() {
    let issuer = issuer_keys(1);
    let stale = mg_keys(101);
    let mut events = vec![issuer_ad(&stale, &issuer, 1_000, 3)];
    events.extend((1..=MIN_FEDERATION_SIZE).map(|index| {
        let mg = mg_keys(u8::try_from(index).expect("small test index"));
        issuer_ad(&mg, &issuer, 2_000, 3)
    }));

    // Seats are drawn at random, so some seeds draw the stale candidate and
    // others don't. Every seed must fill the federation from the live
    // candidates. A seed that draws the stale one must reject it and fill
    // its seat from the pool.
    let mut backfilled = 0;
    for seed in 0..32 {
        let prober = StubProber::with_outcome(
            service_pubkey(&stale),
            StubProbeOutcome::Available(GetAvailabilityResponse {
                accepting_seats: false,
                ..compatible_availability()
            }),
        );
        let preview = preview_mg_selection_with(
            &registry(events.clone()),
            &StubBadgeVerifier::default(),
            &prober,
            test_peer_badge_verifier().provenance(),
            &preview_request(MIN_FEDERATION_SIZE),
            generous_deadline(),
            NOW,
            || NOW,
            &mut StdRng::seed_from_u64(seed),
        )
        .await
        .expect("the pool backfills the stale candidate");

        assert_eq!(preview.selected(), usize::from(MIN_FEDERATION_SIZE));
        assert_eq!(
            preview.total_advertised_msats(),
            u64::from(MIN_FEDERATION_SIZE) * 2_000
        );
        assert!(
            preview
                .seats()
                .iter()
                .all(|seat| seat.candidate().mg_id() != stale.public_key()),
            "seed {seed}: the stale candidate is never seated"
        );
        let stale_rejections = preview
            .rejected()
            .iter()
            .filter(|rejection| rejection.author == stale.public_key())
            .collect::<Vec<_>>();
        assert!(stale_rejections.iter().all(|rejection| matches!(
            rejection.reason,
            AdvertisementRejection::LiveNotAcceptingSeats
        )));
        if !stale_rejections.is_empty() {
            backfilled += 1;
        }
    }
    assert!(
        backfilled > 0,
        "some seed draws the stale candidate and backfills its seat"
    );
}

#[tokio::test]
async fn deadline_expiry_stops_the_walk_with_a_typed_rejection() {
    let mg = mg_keys(1);
    let candidates = eligible(vec![ad_event(&mg, self_authorized_payload(&mg))]).await;

    let verifier = StubBadgeVerifier::default();
    let mut rejected = Vec::new();
    let seats = select_mg_seats(
        &verifier,
        &AdOnlySelection,
        &preview_request(MIN_FEDERATION_SIZE),
        &fedimintd_version().dkg_version(),
        candidates,
        FederationSize(1),
        BTreeMap::new(),
        BTreeSet::new(),
        BTreeMap::new(),
        // Already-expired deadline: the walk must not verify anything.
        Instant::now(),
        &mut rejected,
        &mut test_rng(),
    )
    .await;

    assert!(seats.is_empty());
    assert_eq!(rejected.len(), 1);
    assert!(matches!(
        rejected[0].reason,
        AdvertisementRejection::DeadlineExpired
    ));
    assert_eq!(verifier.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn cheap_slow_spam_times_out_before_honest_badge_verification() {
    // Publisher-controlled free spam, twice as many as the seats, keeps the
    // budget at zero for as long as the deadline lets the walk reject it, so
    // the walk draws only spam. The fake verifier consumes one second per
    // spam candidate (within the concrete verifier's ten-second bound).
    let issuer = issuer_keys(1);
    let spam = (1..=14).map(mg_keys).collect::<Vec<_>>();
    let honest = (15..=21).map(mg_keys).collect::<Vec<_>>();
    let honest_events = honest
        .iter()
        .map(|mg| issuer_ad(mg, &issuer, 1_000, 3))
        .collect::<Vec<_>>();

    // The retained honest advertisements are enough and badge-valid under the
    // same selection port when the attacker does not consume the deadline.
    let honest_preview = preview_mg_selection_with(
        &registry(honest_events.clone()),
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        Instant::now() + Duration::from_secs(10),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .expect("honest candidates fill the requested selection");
    assert_eq!(honest_preview.selected(), usize::from(MIN_FEDERATION_SIZE));

    let mut events = spam
        .iter()
        .map(|mg| issuer_ad(mg, &issuer, 0, 3))
        .collect::<Vec<_>>();
    events.extend(honest_events);
    let retained = eligible(events.clone()).await;
    assert_eq!(retained.len(), spam.len() + honest.len());
    let retained_authors = retained
        .into_iter()
        .map(|candidate| candidate.mg_id())
        .collect::<HashSet<_>>();
    assert!(
        spam.iter()
            .chain(&honest)
            .all(|mg| retained_authors.contains(&mg.public_key())),
        "combined discovery retains every spam and honest candidate"
    );
    let verifier = StubBadgeVerifier::slowly_rejecting(
        spam.iter().map(Keys::public_key),
        Duration::from_secs(1),
    );
    let error = preview_mg_selection_until(
        &registry(events),
        &verifier,
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        Instant::now() + Duration::from_secs(7),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .expect_err("the slow cheapest spam consumes the shared deadline");

    assert!(matches!(error, FaError::SelectionPreviewTimeout), "{error}");
    assert_eq!(
        verifier.calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE),
        "the deadline prevents verification of any honest candidate"
    );
    let attempted_subjects = verifier.attempted_subjects.lock().expect("test lock");
    assert!(
        attempted_subjects
            .iter()
            .all(|subject| spam.iter().any(|mg| mg.public_key() == *subject)),
        "every reached verification belongs to a spam candidate"
    );
}

fn preview_request(size: u16) -> MgSelectionRequest {
    MgSelectionRequest::new(
        FederationSize(size),
        fedimintd_version_range(),
        PlanPreference::InfiniteBestEffort,
    )
    .expect("test request is valid")
}

fn multi_release_preview_request(size: u16) -> MgSelectionRequest {
    MgSelectionRequest::new(
        FederationSize(size),
        FedimintdVersionRange::new(
            "0.11.1".parse().expect("range minimum parses"),
            "0.13.0".parse().expect("range maximum parses"),
        )
        .expect("test range is ordered"),
        PlanPreference::InfiniteBestEffort,
    )
    .expect("test request is valid")
}

fn cohort_ads(start: u8, count: u8, price: u64, version: &str) -> Vec<Event> {
    let issuer = issuer_keys(1);
    (start..start + count)
        .map(|index| issuer_ad_for_version(&mg_keys(index), &issuer, price, version))
        .collect()
}

async fn preview_cohorts(events: Vec<Event>) -> FaResult<MgSelectionPreview> {
    preview_mg_selection_with(
        &registry(events),
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &multi_release_preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
}

#[tokio::test]
async fn preview_accepts_patch_skew_within_the_fedi_minor_line() {
    let preview = preview_cohorts(cohort_ads(
        1,
        u8::try_from(MIN_FEDERATION_SIZE).expect("small test size"),
        1_000,
        "0.11.2-rc.1+fedi",
    ))
    .await
    .expect("Fedi patch skew stays in the same DKG cohort");

    assert_eq!(preview.fedimintd_dkg_version().to_string(), "0.11+fedi");
}

#[tokio::test]
async fn preview_never_mixes_minor_lines_to_fill_a_federation() {
    let mut events = cohort_ads(1, 4, 1_000, "0.11.1+fedi");
    events.extend(cohort_ads(5, 3, 1_000, "0.12.0+fedi"));
    let error = preview_cohorts(events)
        .await
        .expect_err("partial cohorts cannot be combined");

    assert!(matches!(
        error,
        FaError::InsufficientMgSeats {
            requested: 7,
            selected: 4,
            ..
        }
    ));
}

#[tokio::test]
async fn preview_chooses_cheapest_complete_cohort_then_newer_on_a_tie() {
    let count = u8::try_from(MIN_FEDERATION_SIZE).expect("small test size");
    for (new_price, expected_dkg) in [(2_000, "0.11+fedi"), (1_000, "0.12+fedi")] {
        let mut events = cohort_ads(1, count, 1_000, "0.11.1+fedi");
        events.extend(cohort_ads(8, count, new_price, "0.12.0+fedi"));
        let preview = preview_cohorts(events)
            .await
            .expect("both cohorts can fill the federation");
        assert_eq!(preview.fedimintd_dkg_version().to_string(), expected_dkg);
        assert_eq!(
            preview.total_advertised_msats(),
            u64::from(MIN_FEDERATION_SIZE) * 1_000
        );
    }
}

#[tokio::test]
async fn preview_returns_selected_seats_estimate_and_summary() {
    let issuer_a = issuer_keys(1);
    let issuer_b = issuer_keys(2);
    let mut events = (1..=4)
        .map(|index| issuer_ad(&mg_keys(index), &issuer_a, 1_000, 3))
        .collect::<Vec<_>>();
    events.extend((5..=8).map(|index| issuer_ad(&mg_keys(index), &issuer_b, 2_000, 3)));
    // One ineligible advertisement contributes to `seen` but not `eligible`.
    let free_only = mg_keys(9);
    let mut free_payload = self_authorized_payload(&free_only);
    free_payload.plans = vec![Plan::SubscriptionBased {
        initial_price_msats: 1_000,
        renewal_price_msats: 1_000,
        period: "every-30-days".to_owned(),
    }];
    events.push(ad_event(&free_only, free_payload));

    let verifier = StubBadgeVerifier::default();
    let preview = preview_mg_selection_with(
        &registry(events),
        &verifier,
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .expect("preview succeeds");

    assert_eq!(preview.seats().len(), usize::from(MIN_FEDERATION_SIZE));
    assert_eq!(preview.selected(), usize::from(MIN_FEDERATION_SIZE));
    assert_eq!(preview.seen(), 9);
    assert_eq!(preview.eligible(), 8);
    // Two issuers can fill seven seats only with four and three. The
    // cheapest such set costs 10,000 and the other 11,000, both within the
    // 15,000 budget.
    let expected_total = preview
        .seats()
        .iter()
        .map(crate::SelectedMgSeat::advertised_price_msats)
        .sum::<u64>();
    assert!(
        [10_000, 11_000].contains(&expected_total),
        "{expected_total}"
    );
    assert_eq!(preview.total_advertised_msats(), expected_total);
    assert_eq!(preview.valid_until(), Timestamp(NOW + 300));
    assert_eq!(preview.rejected().len(), 1, "{:?}", preview.rejected());
    assert!(matches!(
        preview.rejected()[0].reason,
        AdvertisementRejection::NoInfiniteBestEffortPlan
    ));
    assert!(
        verifier.calls.load(Ordering::SeqCst) <= 2 * usize::from(MIN_FEDERATION_SIZE),
        "preview verification reaches only the budget's set and the draws",
    );
    let approval = preview
        .approve(expected_total)
        .expect("displayed estimate is an admissible cap");
    assert_eq!(approval.advertised_total_msats(), expected_total);
    assert_eq!(approval.max_total_msats(), expected_total);
    assert_eq!(approval.valid_until(), Timestamp(NOW + 300));
}

#[tokio::test]
async fn preview_validity_starts_when_the_verified_walk_completes() {
    let issuer = issuer_keys(1);
    let events = (1..=MIN_FEDERATION_SIZE)
        .map(|index| {
            issuer_ad(
                &mg_keys(u8::try_from(index).expect("small test index")),
                &issuer,
                1_000,
                3,
            )
        })
        .collect::<Vec<_>>();
    let completed_at = NOW + 90;

    let preview = preview_mg_selection_with(
        &registry(events),
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        || completed_at,
        &mut test_rng(),
    )
    .await
    .expect("preview succeeds after a slow verified walk");

    assert_eq!(preview.valid_until(), Timestamp(completed_at + 300));
    let approval = preview.approve(7_000).expect("exact advertised cap");
    assert_eq!(
        approval
            .clone()
            .into_seats_at(Timestamp(completed_at + 299))
            .expect("the full five-minute window is available")
            .len(),
        usize::from(MIN_FEDERATION_SIZE),
    );
    for now in [completed_at + 300, completed_at + 301] {
        assert!(matches!(
            approval.clone().into_seats_at(Timestamp(now)),
            Err(FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::PreviewExpired,
                failure: None
            }),
        ));
    }
}

#[tokio::test]
async fn preview_shortfall_is_a_typed_partial_failure() {
    let issuer = issuer_keys(1);
    let events = (1..=3)
        .map(|index| issuer_ad(&mg_keys(index), &issuer, 1_000, 3))
        .collect::<Vec<_>>();

    let error = preview_mg_selection_with(
        &registry(events.clone()),
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            error,
            FaError::InsufficientMgSeats {
                requested: 7,
                selected: 3,
                seen: 3,
                eligible: 3,
            }
        ),
        "{error}"
    );
    assert_eq!(error.code(), FaErrorCode::Selection);

    let verifier = StubBadgeVerifier::slowly_rejecting(
        (1..=3).map(|index| mg_keys(index).public_key()),
        Duration::ZERO,
    );
    let error = preview_mg_selection_with(
        &registry(events),
        &verifier,
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        FaError::InsufficientMgSeats { selected: 0, .. }
    ));
    assert_eq!(verifier.calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn preview_relay_failure_is_a_typed_registry_error() {
    let registry = TestRegistry::default();
    registry.fail.store(true, Ordering::SeqCst);
    let error = preview_mg_selection_with(
        &registry,
        &StubBadgeVerifier::default(),
        &AdOnlySelection,
        PeerBadgeVerifierProvenance::ExplicitTestConfiguration,
        &preview_request(MIN_FEDERATION_SIZE),
        generous_deadline(),
        NOW,
        || NOW,
        &mut test_rng(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, FaError::Registry(_)), "{error}");
}

#[test]
fn selection_request_enforces_product_size_and_plan() {
    let versions = fedimintd_version_range();
    assert!(
        MgSelectionRequest::new(
            FederationSize(MIN_FEDERATION_SIZE),
            versions.clone(),
            PlanPreference::InfiniteBestEffort,
        )
        .is_ok()
    );
    assert!(
        MgSelectionRequest::new(
            FederationSize(MAX_FEDERATION_SIZE_EXCLUSIVE - 1),
            versions.clone(),
            PlanPreference::InfiniteBestEffort,
        )
        .is_ok()
    );
    assert!(matches!(
        MgSelectionRequest::new(
            FederationSize(MIN_FEDERATION_SIZE - 1),
            versions.clone(),
            PlanPreference::InfiniteBestEffort,
        ),
        Err(FaError::InvalidIntent(_))
    ));
    assert!(matches!(
        MgSelectionRequest::new(
            FederationSize(MAX_FEDERATION_SIZE_EXCLUSIVE),
            versions.clone(),
            PlanPreference::InfiniteBestEffort,
        ),
        Err(FaError::InvalidIntent(_))
    ));
}

#[tokio::test]
async fn walk_fills_the_inclusive_custom_size_ceiling() {
    let events = (1..=MAX_FEDERATION_SIZE_EXCLUSIVE - 1)
        .map(|index| {
            let mg = mg_keys(u8::try_from(index).expect("test index fits u8"));
            ad_event(&mg, self_authorized_payload(&mg))
        })
        .collect();
    let verifier = StubBadgeVerifier::default();

    let (seats, rejected) = select(events, &verifier, MAX_FEDERATION_SIZE_EXCLUSIVE - 1).await;

    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(seats.len(), usize::from(MAX_FEDERATION_SIZE_EXCLUSIVE - 1));
    assert_eq!(
        verifier.calls.load(Ordering::SeqCst),
        usize::from(MAX_FEDERATION_SIZE_EXCLUSIVE - 1)
    );
}
