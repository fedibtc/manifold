//! All Nostr behavior for a Manifold Guardian.
//!
//! Decoupled from the fleet's verb machinery: each cycle takes a read-only
//! snapshot of the fleet (availability and plans), combines it with durably
//! enrolled Holder authorizations, and publishes the portable signed
//! advertisement in both formats: kind 37701 and the kind-37709 v2. Enrollment is the Holder publishing a kind-37705
//! authorization for this MG's pubkey followed by the operator UI requesting
//! one bounded, verified relay reconciliation.
//!
//! The published document is the shared typed rendering of the
//! `SPEC-mg-nostr-events` schema (`crates/nostr/specs/`) — that record is
//! the cross-program contract. The document types live in
//! `fedi_decentralized_nostr::mg` (re-exported below) so this publisher and
//! the in-repo FA consumer depend on one definition instead of two.

pub mod backup;
pub mod format;
pub mod replacement_guardian;
mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context as _;
use fa_client::{
    FedimintdVersionRange, MIN_FEDERATION_SIZE, MgCandidateRequirements, MgDiscoveryOptions,
    MgRegistryQuery,
};
use fedi_decentralized_domain::AdmittedFeaturePolicy;
use fedi_decentralized_domain::MG_HOLDER_AUTHORIZATION_MAX_FUTURE_SKEW_SECS;
pub use fedi_decentralized_domain::{AdmittedSetupPaymentFederations, HolderAuthorizationEnvelope};
use fedi_decentralized_manifold_environment::ManifoldEnvironmentProfile;
use fedi_decentralized_nostr::feature_config::{FeatureConfigEvent, feature_config_filter};
use fedi_decentralized_nostr::mg::HolderAuthorizationEventContent;
pub use fedi_decentralized_nostr::mg::{
    AdvertisedUptime, AdvertisementDocument, AdvertisementPayload, AdvertisementV2Payload,
    ApiEndpoint, Availability, IROH_API_ENDPOINT_TRANSPORT, IROH_API_ENDPOINT_URL_SCHEME,
    MgAdvertisementFormat, sign_advertisement, sign_advertisement_v2,
    verify_advertisement_self_signature,
};
use fedi_decentralized_nostr::setup_payment_federations::{
    AdmittedSetupPaymentFederationsEvent, SetupPaymentFederationsEventError,
    admit_setup_payment_federations_event, authenticate_setup_payment_federations_address_event,
    restore_durably_admitted_setup_payment_federations_event,
};
use fedi_decentralized_nostr_clients::{NostrFaClient, NostrRelayClient};
use fedi_decentralized_peer_badge_verifier::PeerBadgeVerifier;
use fedi_decentralized_service_manifold_guardian::{
    FEDERATION_SIZES_0_1, FEDIMINTD_VERSION_0_1, FederationSize, FedimintdVersion,
    FedimintdVersionCore,
};
use mg_core::admin::{AdminRequest, SupportChat};
use mg_core::db::Db;
use mg_core::directory::{
    AdvertisementSnapshot, DirectoryPresence, GoingSeatPrice, OnboardingStatus,
};
use mg_core::fleet::{FleetHolderAuthorizationStore, FleetNostrHost, FleetSetupPaymentPolicyStore};
use mg_core::identity::RootMnemonic;
use mg_core::onboarding::{
    FeaturePolicyReader, FetchedHolderAuthorization, HolderAuthorizationFetcher,
};
use nostr_sdk::{Event, EventBuilder, Filter, JsonUtil, Keys, Kind, PublicKey, Tag, Timestamp};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

pub use support::{
    MAX_SUPPORT_MESSAGE_CHARS, support_chat_json, support_message_json, support_read_json,
};

/// Advertisement republish cadence. fa-client's consumer-side
/// `MG_ADVERTISEMENT_MAX_AGE` is derived from this value (4x the cadence),
/// so revisit both together when changing it.
const REPUBLISH_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// Retry cadence for the initial relay connection, matching the poll loops:
/// nothing runs until it succeeds, so waiting a republish interval would
/// silence Nostr for half an hour over a relay that was briefly down at start.
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_secs(15);
const SETUP_PAYMENT_POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);
const LOCAL_E2E_SETUP_PAYMENT_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Both the relay-side filter limit and the local cap on one fetch: at most
/// one candidate replaces the retained event per refresh, so this only needs
/// enough headroom for a relay serving stale duplicates alongside it.
const POLICY_FETCH_LIMIT: u16 = 64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// One Holder authorization read, connections included. With durable
/// publication after it, it must end well inside the operator UI's 60-second
/// request limit: a request the UI abandons is dropped, check and all. The
/// operator waits on it, so it stays short; one relay that answers is enough.
const AUTHORIZATION_REFRESH_TIMEOUT: Duration = Duration::from_secs(12);

/// One bounded, operator-driven Holder enrollment read usable before a Fleet
/// is opened.
pub struct NostrHolderAuthorizationFetcher {
    manifold_environment: ManifoldEnvironmentProfile,
    store: Arc<FleetHolderAuthorizationStore>,
}

impl NostrHolderAuthorizationFetcher {
    pub fn new(
        manifold_environment: ManifoldEnvironmentProfile,
        store: Arc<FleetHolderAuthorizationStore>,
    ) -> Self {
        Self {
            manifold_environment,
            store,
        }
    }
}

#[async_trait::async_trait]
impl HolderAuthorizationFetcher for NostrHolderAuthorizationFetcher {
    async fn retained(
        &self,
        identity: &RootMnemonic,
    ) -> anyhow::Result<Vec<HolderAuthorizationEnvelope>> {
        load_retained_holder_authorizations(
            &self.store,
            identity.derive_service_nostr_keys().public_key(),
        )
        .await
    }

    async fn fetch(
        &self,
        identity: &RootMnemonic,
    ) -> anyhow::Result<(Option<FetchedHolderAuthorization>, u64)> {
        let keys = identity.derive_service_nostr_keys();
        let authorization =
            fetch_newest_holder_authorization(keys.public_key(), &self.manifold_environment)
                .await?
                .map(|candidate| FetchedHolderAuthorization {
                    authorization_issued_at: candidate.authorization_issued_at,
                    event_json: candidate.event.as_json(),
                    authorization: candidate.authorization,
                });
        Ok((
            authorization,
            holder_authorization_max_issued_at(now_secs())?,
        ))
    }
}

/// One read of the feature policy for onboarding, before a fleet or its
/// identity exists: both publications are public, and the profile pins their
/// publishers. It resolves the policy the way the fleet's refresh loop does,
/// over what this host retained and what the relays serve now, but retains
/// nothing: the fleet's loop stays the only writer of the retained policy.
pub struct NostrFeaturePolicyReader {
    manifold_environment: ManifoldEnvironmentProfile,
    db: Db,
}

impl NostrFeaturePolicyReader {
    pub fn new(manifold_environment: ManifoldEnvironmentProfile, db: Db) -> Self {
        Self {
            manifold_environment,
            db,
        }
    }

    /// Every candidate any profile relay serves for `filter`; relays that
    /// cannot be reached contribute none.
    async fn candidates(&self, filter: Filter) -> Vec<Event> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let reads = self
            .manifold_environment
            .nostr_relays()
            .as_urls()
            .iter()
            .map(|relay| {
                let filter = filter.clone();
                async move {
                    let client = NostrRelayClient::connect_without_signer(
                        relay,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .await
                    .ok()?;
                    client
                        .fetch_events_capped(
                            filter,
                            deadline.saturating_duration_since(Instant::now()),
                            POLICY_FETCH_LIMIT,
                        )
                        .await
                        .ok()
                }
            });
        futures_util::future::join_all(reads)
            .await
            .into_iter()
            .flatten()
            .flatten()
            .collect()
    }
}

#[async_trait::async_trait]
impl FeaturePolicyReader for NostrFeaturePolicyReader {
    async fn read(&self) -> anyhow::Result<Option<AdmittedFeaturePolicy>> {
        let now = Timestamp::now();
        let payment = async {
            let Some(publisher) = self.manifold_environment.setup_payment_publisher().copied()
            else {
                return anyhow::Ok(None);
            };
            let candidates = self
                .candidates(setup_payment_federations_filter(publisher))
                .await;
            let stored = FleetSetupPaymentPolicyStore::new(self.db.clone())
                .load()
                .await?;
            Ok(admit(stored, publisher, candidates, now)?
                .admitted
                .map(|admitted| admitted.set().clone()))
        };
        let features = async {
            let Some(publisher) = self
                .manifold_environment
                .feature_config_publisher()
                .copied()
            else {
                return anyhow::Ok(None);
            };
            let candidates = self.candidates(feature_config_filter(publisher)).await;
            let stored: Option<Event> = self
                .db
                .feature_config_json(&publisher.to_hex())
                .await?
                .map(|raw| serde_json::from_str(&raw))
                .transpose()?;
            Ok(
                FeatureConfigEvent::select(stored, publisher, candidates, now)?
                    .map(FeatureConfigEvent::into_policy),
            )
        };
        let (payment, features) = tokio::join!(payment, features);
        Ok(AdmittedFeaturePolicy::resolve(features?, payment?.as_ref()))
    }
}

/// Verify one discovered kind-37705 candidate against the MG pubkey.
pub fn verify_candidate(
    event: &Event,
    mg_pubkey: &PublicKey,
) -> anyhow::Result<HolderAuthorizationEnvelope> {
    let max_issued_at = holder_authorization_max_issued_at(now_secs())?;
    verify_candidate_at(event, mg_pubkey, max_issued_at)
}

/// Verify one discovered kind-37705 candidate against the MG pubkey and a
/// receiver-computed maximum authorization issue time.
pub fn verify_candidate_at(
    event: &Event,
    mg_pubkey: &PublicKey,
    max_issued_at: u64,
) -> anyhow::Result<HolderAuthorizationEnvelope> {
    event.verify().context("invalid event signature")?;
    let content: HolderAuthorizationEventContent =
        serde_json::from_str(&event.content).context("unparsable authorization envelope")?;
    anyhow::ensure!(
        content.holder_id_pubkey == event.pubkey.to_string(),
        "envelope holder pubkey does not match event author"
    );
    let statement = content
        .authorization
        .holder_authorization
        .verify()
        .map_err(|_| anyhow::anyhow!("holder authorization proof invalid"))?;
    anyhow::ensure!(
        statement.holder_id_pubkey.0 == event.pubkey,
        "authorization statement holder does not match event author"
    );
    anyhow::ensure!(
        statement.subject_pubkey.0 == *mg_pubkey,
        "authorization subject is not this MG"
    );
    anyhow::ensure!(
        statement.issued_at.0 <= max_issued_at,
        "authorization issue time exceeds the receiver limit"
    );
    let digest = content
        .authorization
        .signed_credential
        .credential
        .digest()
        .map_err(|err| anyhow::anyhow!("credential digest failed: {err}"))?;
    anyhow::ensure!(
        statement.credential_digest.0 == digest,
        "credential digest does not match the authorized trust badge"
    );
    Ok(content.authorization)
}

fn holder_authorization_max_issued_at(now: u64) -> anyhow::Result<u64> {
    now.checked_add(MG_HOLDER_AUTHORIZATION_MAX_FUTURE_SKEW_SECS)
        .ok_or_else(|| anyhow::anyhow!("receiver time cannot represent authorization skew"))
}

fn holders_of(authorizations: &[HolderAuthorizationEnvelope]) -> Vec<PublicKey> {
    let mut holders = authorizations
        .iter()
        .map(|authorization| {
            authorization
                .holder_authorization
                .authorization
                .holder_id_pubkey
                .0
        })
        .collect::<Vec<_>>();
    holders.sort_by_key(ToString::to_string);
    holders.dedup();
    holders
}

/// What a completed read concludes, from the retained set it produced.
fn observed_status(
    authorizations: &[HolderAuthorizationEnvelope],
    checked_at: Option<u64>,
) -> OnboardingStatus {
    if authorizations.is_empty() {
        match checked_at {
            // A read completed and found nothing. That is a fact, and it is
            // the state a fleet waits in for a Holder to sign.
            Some(checked_at) => OnboardingStatus::NotObserved { checked_at },
            // Nothing retained and no read yet: the honest answer is that we
            // do not know.
            None => OnboardingStatus::Checking,
        }
    } else {
        OnboardingStatus::AuthorizationObserved {
            authorizations: authorizations.len(),
            holders: holders_of(authorizations),
            checked_at,
        }
    }
}

/// Stateful owner of every MG Nostr interaction.
#[derive(Clone)]
pub struct ManifoldGuardianNostr {
    inner: Arc<Inner>,
}

struct Inner {
    /// Owns the relay routing: the boundary publishes to and reads from
    /// every canonical relay the resolved profile lists.
    manifold_environment: ManifoldEnvironmentProfile,
    keys: Keys,
    /// `None` when the environment carries no setup-payment publisher
    /// (production until Fedi's deployment-owned key exists): the policy
    /// watch then stays `None` and no fetch runs, so paid setup is
    /// impossible rather than trusting a substitute key.
    setup_payment_publisher: Option<PublicKey>,
    presence: watch::Sender<DirectoryPresence>,
    holder_authorizations: watch::Sender<Vec<HolderAuthorizationEnvelope>>,
    features: watch::Sender<Option<AdmittedFeaturePolicy>>,
    setup_payment_federations: watch::Sender<Option<AdmittedSetupPaymentFederations>>,
    started: AtomicBool,
    authorization_store: Arc<FleetHolderAuthorizationStore>,
    authorization_refresh: tokio::sync::Mutex<()>,
    db: Db,
    /// The relay pool, once [`Inner::run`] has connected it.
    relays: OnceLock<NostrRelayClient>,
}

impl ManifoldGuardianNostr {
    /// Construct the MG Nostr boundary.
    ///
    /// Takes no daemon handles and does no I/O: the policy the watch starts
    /// from is loaded by the caller ([`load_retained_setup_payment_policy`])
    /// before construction, and the daemon side arrives at [`Self::start`].
    ///
    /// The resolved environment supplies the relay routing: every canonical
    /// relay it lists becomes part of the publish/read pool.
    pub fn new(
        keys: Keys,
        setup_payment_publisher: Option<PublicKey>,
        retained_holder_authorizations: Vec<HolderAuthorizationEnvelope>,
        retained: RetainedPolicy,
        manifold_environment: ManifoldEnvironmentProfile,
        authorization_store: Arc<FleetHolderAuthorizationStore>,
        db: Db,
    ) -> Self {
        let features = AdmittedFeaturePolicy::resolve(retained.features, retained.payment.as_ref());
        let latest_mg_version = features.as_ref().map(|policy| policy.mg_version().clone());
        let (presence, _) = watch::channel(DirectoryPresence {
            service_nostr_pubkey: keys.public_key(),
            // No read has happened yet, so a retained authorization reports
            // itself with no check time rather than borrowing one.
            onboarding: observed_status(&retained_holder_authorizations, None),
            latest_mg_version,
            going_seat_price: None,
        });
        let (holder_authorizations, _) = watch::channel(retained_holder_authorizations);
        let (setup_payment_federations, _) = watch::channel(retained.payment);
        Self {
            inner: Arc::new(Inner {
                db,
                relays: OnceLock::new(),
                manifold_environment,
                keys,
                setup_payment_publisher,
                presence,
                holder_authorizations,
                setup_payment_federations,
                features: watch::channel(features).0,
                started: AtomicBool::new(false),
                authorization_store,
                authorization_refresh: tokio::sync::Mutex::new(()),
            }),
        }
    }

    /// Start the relay loops against the running daemon.
    pub fn start(
        &self,
        host: Arc<FleetNostrHost>,
        setup_payment_store: Arc<FleetSetupPaymentPolicyStore>,
    ) -> tokio::task::JoinHandle<()> {
        assert!(
            !self.inner.started.swap(true, Ordering::AcqRel),
            "ManifoldGuardianNostr may only be started once"
        );
        let inner = self.inner.clone();
        tokio::spawn(async move { inner.run(host, setup_payment_store).await })
    }

    /// This MG's directory presence, as the runtime last observed it: the
    /// admin socket's read, and the way a caller watches for authorization
    /// arriving rather than sampling for it.
    pub fn presence(&self) -> watch::Receiver<DirectoryPresence> {
        self.inner.presence.subscribe()
    }

    /// The durably enrolled Holder authorizations retained by this MG.
    ///
    /// These are the same envelopes the advertisement loop embeds. Startup
    /// revalidates retained events; the operator UI explicitly drives relay
    /// refreshes. Relying verifiers still run fresh issuer-policy and
    /// revocation checks, so retention cannot turn a revoked badge into a
    /// passing one.
    ///
    /// Empty when no authorization is durably retained.
    pub fn holder_authorizations(&self) -> Vec<HolderAuthorizationEnvelope> {
        self.inner.holder_authorizations.borrow().clone()
    }

    /// Co-sign one transfer attempt with the live enrolled badge subject, or
    /// `None` when this MG has no badge: a source seat that came from a
    /// SeatGrant admits such a destination, and every other source refuses
    /// it (SPEC-guardian-transfer).
    ///
    /// Malformed local material makes the attempt unavailable.
    pub fn transfer_admission_proof(
        &self,
        request: &fedi_decentralized_service_manifold_guardian::MgSignedRequest<
            fedi_decentralized_service_manifold_guardian::TransferSeatRequest,
        >,
    ) -> anyhow::Result<
        Option<fedi_decentralized_service_manifold_guardian::DestinationAdmissionProof>,
    > {
        use fedi_decentralized_service_manifold_guardian::{
            DestinationAdmissionProof, ManagerSignature,
        };
        let envelopes = self.holder_authorizations();
        let envelope = match envelopes.as_slice() {
            [] => return Ok(None),
            [envelope] => envelope,
            _ => anyhow::bail!("transfer admission material ambiguous"),
        };
        anyhow::ensure!(
            envelope.holder_authorization.authorization.subject_pubkey.0
                == self.inner.keys.public_key(),
            "transfer admission subject mismatch"
        );
        let digest = DestinationAdmissionProof::signing_digest(request, envelope)?;
        let signature = self
            .inner
            .keys
            .sign_schnorr(&nostr_sdk::secp256k1::Message::from_digest(digest));
        let proof = DestinationAdmissionProof {
            version: 1,
            holder_authorization: envelope.clone(),
            signature: ManagerSignature(secp256k1::schnorr::Signature::from_slice(
                signature.as_ref(),
            )?),
        };
        anyhow::ensure!(
            serde_json::to_vec(&proof)?.len()
                <= fedi_decentralized_service_manifold_guardian::DESTINATION_ADMISSION_MAX_BYTES,
            "transfer admission material too large"
        );
        Ok(Some(proof))
    }

    /// Subscribe to feature policy independently of whether paid setup is available.
    pub fn subscribe_features(&self) -> watch::Receiver<Option<AdmittedFeaturePolicy>> {
        self.inner.features.subscribe()
    }

    pub fn subscribe_setup_payment_federations(
        &self,
    ) -> watch::Receiver<Option<AdmittedSetupPaymentFederations>> {
        self.inner.setup_payment_federations.subscribe()
    }
}

#[async_trait::async_trait]
impl mg_core::directory::HolderAuthorizationRefresher for ManifoldGuardianNostr {
    async fn refresh(&self) -> anyhow::Result<()> {
        let inner = self.inner.clone();
        // Own commit-through-publication independently of the requesting
        // transport: disconnecting must not leave live authority behind SQLite.
        tokio::spawn(async move {
            let _refresh = inner
                .authorization_refresh
                .try_lock()
                .context("an authorization refresh is already in progress")?;
            let fetched = fetch_newest_holder_authorization(
                inner.keys.public_key(),
                &inner.manifold_environment,
            )
            .await?;
            inner.retain_authorization(fetched).await
        })
        .await?
    }
}

#[async_trait::async_trait]
impl SupportChat for ManifoldGuardianNostr {
    async fn answer(&self, request: AdminRequest) -> anyhow::Result<Value> {
        support::answer(&self.inner, request).await
    }
}

impl Inner {
    /// The Fedi support key: the one the effective feature policy names,
    /// else the environment profile's. `None` disables the support chat.
    fn support(&self) -> Option<PublicKey> {
        self.features
            .borrow()
            .as_ref()
            .and_then(|policy| policy.support_nostr_pubkey().copied())
            .or_else(|| self.manifold_environment.support().copied())
    }

    async fn retain_authorization(
        &self,
        fetched: Option<VerifiedHolderAuthorizationEvent>,
    ) -> anyhow::Result<()> {
        if let Some(candidate) = fetched {
            self.authorization_store
                .replace(
                    candidate.authorization_issued_at,
                    &candidate.event.as_json(),
                    holder_authorization_max_issued_at(now_secs())?,
                )
                .await?;
        }
        let retained =
            load_retained_holder_authorizations(&self.authorization_store, self.keys.public_key())
                .await?;
        let status = observed_status(&retained, Some(now_secs()));
        self.holder_authorizations.send_replace(retained);
        self.presence
            .send_modify(|presence| presence.onboarding = status);
        Ok(())
    }

    async fn run(
        self: Arc<Self>,
        host: Arc<FleetNostrHost>,
        setup_payment_store: Arc<FleetSetupPaymentPolicyStore>,
    ) {
        let nostr = loop {
            // The environment profile owns this public routing value. Staging
            // and Production pin it; only Development permits the profile
            // override. One reachable relay is enough to start: the pool
            // keeps reconnecting the rest in the background.
            match NostrRelayClient::connect_pool(
                self.manifold_environment.nostr_relays().as_urls(),
                self.keys.clone(),
                REQUEST_TIMEOUT,
            )
            .await
            {
                Ok(nostr) => break nostr,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "connect to the configured nostr relay failed; retrying"
                    );
                    tracing::warn!(
                        safe_to_share = true,
                        stage = "nostr_relay_connection",
                        failure_kind = "connect_failed",
                        "connect to the configured nostr relay failed; retrying"
                    );
                    tokio::time::sleep(CONNECT_RETRY_INTERVAL).await;
                }
            }
        };
        let _ = self.relays.set(nostr.clone());
        // Its own task: it parses every guardian's advertisement, so a fault
        // there must not stop this MG's own publication and policy loops.
        tokio::spawn(run_going_seat_price_reads(self.clone()));
        tokio::join!(
            run_advertisements(self.clone(), host, nostr.clone()),
            support::run_inbox(self.clone(), nostr.clone()),
            run_setup_payment_refreshes(self, setup_payment_store, nostr),
        );
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after the epoch")
        .as_secs()
}

/// The offer to advertise, or `None` for an MG with no enrolled Holder
/// authorization. Such an MG, whose operator skipped that onboarding stage,
/// is not publicly discoverable; the enrollment watch wakes the
/// advertisement loop once an authorization arrives (SPEC-advertisement).
fn advertisement_payload(
    snapshot: AdvertisementSnapshot,
    holder_authorizations: Vec<HolderAuthorizationEnvelope>,
) -> Option<AdvertisementV2Payload> {
    (!holder_authorizations.is_empty()).then(|| build_payload(snapshot, holder_authorizations))
}

/// Render one daemon snapshot as the unsigned v2 offer. The kind-37701
/// payload derives from it, so both formats publish the same snapshot.
fn build_payload(
    snapshot: AdvertisementSnapshot,
    holder_authorizations: Vec<HolderAuthorizationEnvelope>,
) -> AdvertisementV2Payload {
    let now = now_secs();
    AdvertisementV2Payload {
        service_pubkey: snapshot.service_pubkey.to_string(),
        issued_at: now,
        expires_at: now + 2 * REPUBLISH_INTERVAL.as_secs(),
        api_endpoints: vec![ApiEndpoint {
            transport: IROH_API_ENDPOINT_TRANSPORT.to_owned(),
            url: format!(
                "{IROH_API_ENDPOINT_URL_SCHEME}{}",
                snapshot.iroh_endpoint_id
            ),
        }],
        availability: Availability {
            fedimintd_version: FEDIMINTD_VERSION_0_1
                .parse()
                .expect("the bundled fedimintd version is valid SemVer"),
            federation_sizes: FEDERATION_SIZES_0_1.to_vec(),
        },
        plans: snapshot.plans,
        holder_authorizations,
        // `UptimeScores::permille` clamps to 0..=1000; a value outside it is
        // reported as unreported rather than published.
        uptime_permille: snapshot.uptime.and_then(|scores| {
            AdvertisedUptime::try_from(scores)
                .inspect_err(|error| tracing::warn!(%error, "uptime scores not advertised"))
                .ok()
        }),
        version: Some(mg_core::service::this_build_version()),
    }
}

/// Sign `payload` as one advertisement event of `format`.
fn advertisement_event(
    format: MgAdvertisementFormat,
    payload: &AdvertisementV2Payload,
    keys: &Keys,
) -> anyhow::Result<EventBuilder> {
    let content = match format {
        MgAdvertisementFormat::Legacy => {
            let document = sign_advertisement(payload.to_legacy(keys.public_key()), keys)?;
            serde_json::to_string(&document).context("serialize advertisement")?
        }
        MgAdvertisementFormat::V2 => sign_advertisement_v2(payload, keys)
            .map_err(|err| anyhow::anyhow!("sign advertisement v2: {err}"))?
            .to_json(),
    };
    Ok(
        EventBuilder::new(Kind::Custom(format.kind()), content).tags([
            Tag::parse(["d", format.d_tag()]).expect("valid MG advertisement d tag"),
            Tag::parse(["t", format.hashtag()]).expect("valid MG advertisement hashtag"),
        ]),
    )
}

async fn run_advertisements(inner: Arc<Inner>, host: Arc<FleetNostrHost>, nostr: NostrRelayClient) {
    let mut authorizations = inner.holder_authorizations.subscribe();
    loop {
        let current = authorizations.borrow().clone();
        if let Err(err) = advertise_once(&inner, &host, &nostr, current).await {
            tracing::warn!(?err, "MG advertisement cycle failed");
        }
        tokio::select! {
            () = tokio::time::sleep(REPUBLISH_INTERVAL) => {}
            () = host.advertisement_changed() => {}
            changed = authorizations.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

/// How often a host without a badge reads what other guardians ask for a
/// seat. Advertisements are republished every half hour, so prices move no
/// faster than that; the dashboard needs a figure, not a feed.
const GOING_SEAT_PRICE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// One read: the enumeration plus a PeerBadge check of every advertisement.
const GOING_SEAT_PRICE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Keep [`DirectoryPresence::going_seat_price`] current while this host has
/// no badge, the only state the dashboard shows it in (SPEC-admin-socket,
/// `ShowGoingSeatPrice`). A badged host does not read it, so a fleet of
/// badged guardians does not each verify every other one's badge hourly.
/// Nothing is retained: a restart reads again.
async fn run_going_seat_price_reads(inner: Arc<Inner>) {
    let verifier = match PeerBadgeVerifier::try_from_profile(&inner.manifold_environment) {
        Ok(verifier) => verifier,
        Err(err) => {
            tracing::warn!(%err, "no PeerBadge verifier; the going seat price is not read");
            return;
        }
    };
    let requirements = going_seat_price_requirements();
    let own = inner.keys.public_key();
    let mut interval = tokio::time::interval(GOING_SEAT_PRICE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if inner.presence.borrow().is_authorized() {
            inner
                .presence
                .send_if_modified(|presence| presence.going_seat_price.take().is_some());
            continue;
        }
        // Its own connections, dropped after the read: every guardian's
        // advertisement passes through them, and on the shared pool that
        // burst could overrun the notification channel the support inbox
        // reads.
        let nostr = match NostrRelayClient::connect_pool(
            inner.manifold_environment.nostr_relays().as_urls(),
            inner.keys.clone(),
            REQUEST_TIMEOUT,
        )
        .await
        {
            Ok(nostr) => nostr,
            Err(err) => {
                tracing::warn!(%err, "connecting to read the going seat price failed");
                continue;
            }
        };
        let query = MgRegistryQuery::new(NostrFaClient::new(nostr)).with_verifier(verifier.clone());
        match query
            .verified_advertised_prices(
                &requirements,
                MgDiscoveryOptions::with_timeout(GOING_SEAT_PRICE_TIMEOUT),
            )
            .await
        {
            Ok(prices) => {
                let price = GoingSeatPrice::from_prices(
                    prices
                        .into_iter()
                        .filter(|price| price.mg_id != own)
                        .map(|price| price.price_msats)
                        .collect(),
                    now_secs(),
                );
                inner
                    .presence
                    .send_modify(|presence| presence.going_seat_price = price);
            }
            // The last price stands until it is too old
            // (`GoingSeatPrice::MAX_AGE_SECS`).
            Err(err) => tracing::warn!(%err, "reading the going seat price failed"),
        }
    }
}

/// Offers an FA could select beside this host: the smallest Fedi-verified
/// federation, on this release's Fedimint minor line.
fn going_seat_price_requirements() -> MgCandidateRequirements {
    let core = FEDIMINTD_VERSION_0_1
        .parse::<FedimintdVersion>()
        .expect("the release's Fedimint version parses")
        .core();
    let next_minor = FedimintdVersionCore {
        major: core.major,
        minor: core.minor + 1,
        patch: 0,
    };
    MgCandidateRequirements {
        federation_size: FederationSize(MIN_FEDERATION_SIZE),
        fedimintd_versions: FedimintdVersionRange::from_cores(
            FedimintdVersionCore { patch: 0, ..core },
            next_minor,
        )
        .expect("a minor line is a nonempty range"),
    }
}

async fn run_setup_payment_refreshes(
    inner: Arc<Inner>,
    store: Arc<FleetSetupPaymentPolicyStore>,
    nostr: NostrRelayClient,
) {
    if inner.setup_payment_publisher.is_none()
        && inner
            .manifold_environment
            .feature_config_publisher()
            .is_none()
    {
        return;
    }
    let poll_interval = if std::env::var_os("MG_E2E_LOCAL_IROH").is_some() {
        LOCAL_E2E_SETUP_PAYMENT_POLL_INTERVAL
    } else {
        SETUP_PAYMENT_POLL_INTERVAL
    };
    loop {
        let features = async {
            let Some(key) = inner
                .manifold_environment
                .feature_config_publisher()
                .copied()
            else {
                return Ok(None);
            };
            let candidates = nostr
                .fetch_events_capped(
                    feature_config_filter(key).limit(usize::from(POLICY_FETCH_LIMIT)),
                    REQUEST_TIMEOUT,
                    POLICY_FETCH_LIMIT,
                )
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(?err, "feature policy fetch failed");
                    Vec::new()
                });
            refresh_features(&inner.db, key, candidates).await
        };
        let (payment, features) = tokio::join!(
            async {
                match inner.setup_payment_publisher {
                    Some(publisher) => {
                        refresh_setup_payment_federations(&nostr, publisher, &store).await
                    }
                    None => Ok(None),
                }
            },
            features
        );
        match payment {
            Ok(Some(payment)) => {
                inner
                    .setup_payment_federations
                    .send_if_modified(|old| update_policy(old, payment.set()));
            }
            Ok(None) => (),
            Err(err) => tracing::warn!(?err, "payment policy refresh failed"),
        }
        match features {
            Ok(feature) => {
                let resolved = AdmittedFeaturePolicy::resolve(
                    feature.map(FeatureConfigEvent::into_policy),
                    inner.setup_payment_federations.borrow().as_ref(),
                );
                if let Some(policy) = resolved {
                    inner.presence.send_if_modified(|presence| {
                        update_policy(&mut presence.latest_mg_version, policy.mg_version())
                    });
                    inner
                        .features
                        .send_if_modified(|old| update_policy(old, &policy));
                }
            }
            Err(err) => tracing::warn!(?err, "feature policy refresh failed"),
        }
        tokio::time::sleep(poll_interval).await;
    }
}

fn update_policy<T: Clone + PartialEq>(old: &mut Option<T>, next: &T) -> bool {
    if old.as_ref() == Some(next) {
        return false;
    }
    *old = Some(next.clone());
    true
}

/// Publish both advertisement formats from one snapshot. Each format is
/// attempted even when the other fails; with no snapshot, neither is
/// published and both lapse at their signed expiry.
async fn advertise_once(
    inner: &Inner,
    host: &FleetNostrHost,
    nostr: &NostrRelayClient,
    holder_authorizations: Vec<HolderAuthorizationEnvelope>,
) -> anyhow::Result<()> {
    let Some(snapshot) = host.advertisement().await else {
        return Ok(());
    };
    let Some(payload) = advertisement_payload(snapshot, holder_authorizations) else {
        return Ok(());
    };
    let mut failed = Vec::new();
    for format in MgAdvertisementFormat::ALL {
        let published = async {
            nostr
                .publish_event(advertisement_event(format, &payload, &inner.keys)?)
                .await
                .map_err(|err| anyhow::anyhow!("publish advertisement: {err}"))
        }
        .await;
        match published {
            Ok(_) => tracing::info!(
                safe_to_share = true,
                kind = format.kind(),
                holder_authorizations = payload.holder_authorizations.len(),
                "published MG advertisement"
            ),
            Err(err) => failed.push(format!("kind {}: {err:#}", format.kind())),
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{}", failed.join("; ")))
    }
}

struct VerifiedHolderAuthorizationEvent {
    event: Event,
    authorization: HolderAuthorizationEnvelope,
    authorization_issued_at: u64,
}

fn verified_holder_authorization_event(
    event: Event,
    mg_pubkey: &PublicKey,
    max_issued_at: u64,
) -> anyhow::Result<VerifiedHolderAuthorizationEvent> {
    let authorization = verify_candidate_at(&event, mg_pubkey, max_issued_at)?;
    let statement = &authorization.holder_authorization.authorization;
    Ok(VerifiedHolderAuthorizationEvent {
        authorization_issued_at: statement.issued_at.0,
        event,
        authorization,
    })
}

/// The valid candidate with the greatest signed issue time whose badge a
/// trusted issuer of this environment issued to its holder; the MG presents
/// only that one. Revocation and trust level remain the relying FA's checks.
///
/// Each relay is read on its own, the way FA backup restore reads them, and
/// every read ends at one deadline within [`AUTHORIZATION_REFRESH_TIMEOUT`].
/// The Holder publishes to every relay it knows, so one complete read that
/// holds the authorization is enough, and a relay that never ends the query
/// costs only its own read. Reporting none needs complete reads from a majority
/// of the relays; fewer is an incomplete lookup, not an absent authorization.
async fn fetch_newest_holder_authorization(
    holder: PublicKey,
    manifold_environment: &ManifoldEnvironmentProfile,
) -> anyhow::Result<Option<VerifiedHolderAuthorizationEvent>> {
    let deadline = Instant::now() + AUTHORIZATION_REFRESH_TIMEOUT;
    let issuers = PeerBadgeVerifier::try_from_profile(manifold_environment)
        .context("resolve this environment's trusted PeerBadge issuers")?;
    let max_issued_at = holder_authorization_max_issued_at(now_secs())?;
    let filter = Filter::new()
        .kind(Kind::Custom(
            fedi_decentralized_nostr::mg::HOLDER_AUTHORIZATION_EVENT_KIND,
        ))
        .pubkey(holder)
        .hashtag(fedi_decentralized_nostr::mg::MG_AUTHORIZATION_HASHTAG)
        .limit(64);
    let relays = manifold_environment.nostr_relays().as_urls();
    let reads = relays.iter().map(|relay| {
        let filter = filter.clone();
        async move {
            let client = NostrRelayClient::connect_without_signer(
                relay,
                deadline.saturating_duration_since(Instant::now()),
            )
            .await
            .ok()?;
            client
                .fetch_events_complete_capped(filter, deadline, 64)
                .await
                .ok()
        }
    });
    let complete: Vec<Vec<Event>> = futures_util::future::join_all(reads)
        .await
        .into_iter()
        .flatten()
        .collect();
    let complete_reads = complete.len();
    let newest = newest_issued_candidate(
        complete.into_iter().flatten(),
        &holder,
        &issuers,
        max_issued_at,
    );
    found_or_absent_by_quorum(
        newest,
        complete_reads,
        manifold_environment.empty_read_quorum(),
        relays.len(),
    )
}

/// A found authorization stands on the one read that returned it. None is
/// admitted only once a majority of relays completed their reads.
fn found_or_absent_by_quorum<T>(
    found: Option<T>,
    complete_reads: usize,
    quorum: usize,
    relays: usize,
) -> anyhow::Result<Option<T>> {
    if found.is_none() && complete_reads < quorum {
        anyhow::bail!(
            "only {complete_reads} of {relays} relays answered the authorization lookup; {quorum} must answer before it can report none"
        );
    }
    Ok(found)
}

fn newest_issued_candidate(
    candidates: impl IntoIterator<Item = Event>,
    mg_pubkey: &PublicKey,
    issuers: &PeerBadgeVerifier,
    max_issued_at: u64,
) -> Option<VerifiedHolderAuthorizationEvent> {
    let mut newest: Option<VerifiedHolderAuthorizationEvent> = None;
    for event in candidates {
        // The receiver bound doubles as the authorization's validity time, so
        // the issuer check accepts the same future skew as the carriage check.
        let admitted = verified_holder_authorization_event(event, mg_pubkey, max_issued_at)
            .and_then(|candidate| {
                issuers.verify_issuance_at(&candidate.authorization, max_issued_at)?;
                Ok(candidate)
            });
        match admitted {
            Ok(candidate) => {
                if newest.as_ref().is_none_or(|current| {
                    candidate.authorization_issued_at > current.authorization_issued_at
                }) {
                    newest = Some(candidate);
                }
            }
            Err(_) => tracing::debug!("skipping invalid Holder authorization candidate"),
        }
    }
    newest
}

/// Revalidate the event retained by the fleet before seeding the runtime.
pub async fn load_retained_holder_authorizations(
    store: &FleetHolderAuthorizationStore,
    mg_pubkey: PublicKey,
) -> anyhow::Result<Vec<HolderAuthorizationEnvelope>> {
    let max_issued_at = holder_authorization_max_issued_at(now_secs())?;
    decode_retained_holder_authorizations(
        store.load(max_issued_at).await?,
        mg_pubkey,
        max_issued_at,
    )
}

fn decode_retained_holder_authorizations(
    event_json: Option<String>,
    mg_pubkey: PublicKey,
    max_issued_at: u64,
) -> anyhow::Result<Vec<HolderAuthorizationEnvelope>> {
    event_json
        .into_iter()
        .map(|json| {
            let event = Event::from_json(json).context("parse retained Holder authorization")?;
            verified_holder_authorization_event(event, &mg_pubkey, max_issued_at)
                .map(|candidate| candidate.authorization)
                .context("revalidate retained Holder authorization")
        })
        .collect()
}

fn setup_payment_federations_filter(publisher: PublicKey) -> Filter {
    Filter::new()
        .kind(Kind::Custom(
            fedi_decentralized_nostr::setup_payment_federations::SETUP_PAYMENT_FEDERATIONS_EVENT_KIND,
        ))
        .author(publisher)
        .identifier(
            fedi_decentralized_nostr::setup_payment_federations::SETUP_PAYMENT_FEDERATIONS_D_TAG,
        )
        .limit(usize::from(POLICY_FETCH_LIMIT))
}

async fn refresh_setup_payment_federations(
    nostr: &NostrRelayClient,
    publisher: PublicKey,
    store: &FleetSetupPaymentPolicyStore,
) -> anyhow::Result<Option<AdmittedSetupPaymentFederationsEvent>> {
    let filter = setup_payment_federations_filter(publisher);
    let candidates = match nostr
        .fetch_events_capped(filter, REQUEST_TIMEOUT, POLICY_FETCH_LIMIT)
        .await
    {
        Ok(candidates) => candidates,
        Err(err) => {
            tracing::warn!(
                ?err,
                "fetching setup-payment policy failed; using stored policy"
            );
            Vec::new()
        }
    };
    admit_setup_payment_federations(store, publisher, candidates, Timestamp::now()).await
}

/// Independent revalidated policy records loaded before exposing RPCs.
#[derive(Default)]
pub struct RetainedPolicy {
    payment: Option<AdmittedSetupPaymentFederations>,
    features: Option<AdmittedFeaturePolicy>,
}

/// Restore the payment event and the selected publisher's feature snapshot before serving RPCs.
/// Authentic but unsupported content supplies only a replacement floor. A rotated
/// payment publisher or an integrity error in either selected record fails startup.
/// Other feature publishers' records are neither read nor overwritten.
pub async fn load_retained_setup_payment_policy(
    store: &FleetSetupPaymentPolicyStore,
    publisher: Option<PublicKey>,
    feature_publisher: Option<PublicKey>,
    db: &Db,
) -> anyhow::Result<RetainedPolicy> {
    let payment = match publisher {
        Some(key) => admit_setup_payment_federations(store, key, Vec::new(), Timestamp::now())
            .await?
            .map(|p| p.set().clone()),
        None => None,
    };
    let features = match feature_publisher {
        Some(key) => refresh_features(db, key, Vec::new())
            .await?
            .map(FeatureConfigEvent::into_policy),
        None => None,
    };
    Ok(RetainedPolicy { payment, features })
}

async fn refresh_features(
    db: &Db,
    key: PublicKey,
    candidates: Vec<Event>,
) -> anyhow::Result<Option<FeatureConfigEvent>> {
    let stored: Option<Event> = db
        .feature_config_json(&key.to_hex())
        .await?
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?;
    let old = stored.as_ref().map(|e| e.id);
    let current = FeatureConfigEvent::select(stored, key, candidates, Timestamp::now())?;
    if let Some(next) = &current
        && Some(next.event().id) != old
    {
        db.store_feature_config(&key.to_hex(), &serde_json::to_string(next.event())?)
            .await?;
    }
    Ok(current)
}

async fn admit_setup_payment_federations(
    store: &FleetSetupPaymentPolicyStore,
    publisher: PublicKey,
    candidates: Vec<Event>,
    now: Timestamp,
) -> anyhow::Result<Option<AdmittedSetupPaymentFederationsEvent>> {
    let stored_json = store.load().await.context("load setup-payment policy")?;
    let admission = admit(stored_json, publisher, candidates, now)?;
    if let Some((event_json, admitted)) = admission.retain {
        store
            .replace(&event_json, &admitted)
            .await
            .context("retain setup-payment policy")?;
    }
    Ok(admission.admitted)
}

/// The retained event, the candidates, and what the store must be told —
/// decided without touching the store, so the decision is testable on its own.
#[derive(Debug)]
struct Admission {
    admitted: Option<AdmittedSetupPaymentFederationsEvent>,
    /// `Some` only when the winner differs from what was already retained.
    retain: Option<(String, AdmittedSetupPaymentFederations)>,
}

fn admit(
    stored_json: Option<String>,
    publisher: PublicKey,
    candidates: Vec<Event>,
    now: Timestamp,
) -> anyhow::Result<Admission> {
    let stored = stored_json
        .map(|json| serde_json::from_str::<Event>(&json))
        .transpose()
        .context("decode stored setup-payment policy")?;
    let mut admitted = match stored
        .as_ref()
        .map(|event| restore_durably_admitted_setup_payment_federations_event(event, publisher))
        .transpose()
    {
        Ok(admitted) => admitted,
        // An older release retains content it does not interpret, so an
        // authentic stored event can fail this release's content admission.
        // That is no reason to refuse to start: hold no policy, as before the
        // first admission, until a higher event passes.
        Err(SetupPaymentFederationsEventError::Content(error)) => {
            tracing::warn!(
                %error,
                "retained setup-payment policy fails this release's admission; waiting for a newer one"
            );
            None
        }
        Err(error) => return Err(error).context("restore setup-payment policy"),
    };
    // The stored event stays the replacement high-water mark even when its
    // content no longer admits, so a relay cannot roll the policy back.
    let floor = match (&admitted, &stored) {
        (None, Some(stored)) => Some(
            authenticate_setup_payment_federations_address_event(stored, publisher)
                .context("restore setup-payment policy")?,
        ),
        _ => None,
    };
    for candidate in candidates {
        let below_floor = admitted.is_none()
            && floor.as_ref().is_some_and(|floor| {
                authenticate_setup_payment_federations_address_event(&candidate, publisher)
                    .is_ok_and(|candidate| !candidate.is_newer_than(floor))
            });
        if below_floor {
            continue;
        }
        if let Ok(candidate) =
            admit_setup_payment_federations_event(&candidate, publisher, now, admitted.as_ref())
        {
            admitted = Some(candidate);
        }
    }
    let retain = match admitted {
        Some(ref admitted)
            if stored
                .as_ref()
                .is_none_or(|event| event.id != admitted.event().id) =>
        {
            Some((
                serde_json::to_string(admitted.event())?,
                admitted.set().clone(),
            ))
        }
        _ => None,
    };
    Ok(Admission { admitted, retain })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
