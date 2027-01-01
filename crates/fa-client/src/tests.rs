mod callback;
mod discovery;
mod federation_stats;
mod maintenance;
mod recovery_policy;
mod seat_grant_transfer;
mod seat_grants;
mod seat_purchase;
mod selection;
mod transfer;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::pending;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bitcoin::secp256k1::{PublicKey as BitcoinPublicKey, SecretKey as BitcoinSecretKey};
use bitcoin_hashes::{Hash as _, sha256};
use fedi_decentralized_manifold_environment::ManifoldEnvironment;
use fedi_decentralized_nostr::setup_payment_federations::{
    SETUP_PAYMENT_FEDERATIONS_D_TAG, SETUP_PAYMENT_FEDERATIONS_EVENT_KIND,
};
use fedi_decentralized_nostr_clients::{FaNostrClient, NostrClientError, NostrClientResult};
use fedi_decentralized_peer_badge_verifier::PeerBadgeVerifier;
use fedi_decentralized_service_liquidity_manager as liquidity_api;
use fedi_decentralized_service_manifold_guardian::*;
use fedi_iroh_rpc::iroh::{EndpointAddr, SecretKey as IrohSecretKey};
use fedimint_core::PeerId;
use fedimint_core::db::{IRawDatabaseExt as _, mem_impl::MemDatabase};
use fedimint_core::invite_code::InviteCode as FedimintInviteCode;
use fedimint_core::util::SafeUrl;
use nostr_sdk::{Event, EventBuilder, Keys, Kind, PublicKey, Tag};
use secp256k1::{Keypair, SECP256K1, SecretKey};
use stability_pool_common::{Account, AccountType};
use tokio::sync::Notify;

use crate::db::{FaRecovery, QuoteAuthorization};
use crate::liquidity::TestLiquidityBadgeVerifier;

use super::*;

/// For what is about to happen, however long a busy machine takes over it. Below
/// the time after which another driver may take over a lease.
const EVENTUALLY: Duration = Duration::from_secs(20);
const PAYMENT_AMOUNT_MSATS: u64 = 100;
const PAYMENT_INVITE: &str = "fed11qgqpu8rhwden5te0vejkg6tdd9h8gepwd4cxcumxv4jzuen0duhsqqfqh6nl7sgk72caxfx8khtfnn8y436q3nhyrkev3qp8ugdhdllnh86qmp42pm";

fn guardian_fee_account(byte: u8) -> Account {
    Account::single(
        BitcoinPublicKey::from_secret_key(
            bitcoin::secp256k1::SECP256K1,
            &BitcoinSecretKey::from_slice(&[byte; 32]).expect("fixed test scalar is valid"),
        ),
        AccountType::BtcDepositor,
    )
}

#[derive(Clone)]
struct TestFaFeeAccountProvider {
    account: Option<Account>,
    /// Lookups that still answer as if the formed federation were loading.
    lookups_before_joined: Arc<AtomicUsize>,
    requested_federations: Arc<Mutex<Vec<FedimintFederationId>>>,
}

impl TestFaFeeAccountProvider {
    fn new(account: Account) -> Self {
        Self {
            account: Some(account),
            lookups_before_joined: Arc::new(AtomicUsize::new(0)),
            requested_federations: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn unavailable() -> Self {
        Self {
            account: None,
            lookups_before_joined: Arc::new(AtomicUsize::new(0)),
            requested_federations: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// A consumer that is still joining the formed federation for the first
    /// `lookups` lookups.
    fn joined_after(account: Option<Account>, lookups: usize) -> Self {
        Self {
            account,
            lookups_before_joined: Arc::new(AtomicUsize::new(lookups)),
            requested_federations: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requested_federations(&self) -> Vec<FedimintFederationId> {
        self.requested_federations
            .lock()
            .expect("test lock")
            .clone()
    }
}

impl Default for TestFaFeeAccountProvider {
    fn default() -> Self {
        Self::new(guardian_fee_account(30))
    }
}

impl FaFeeAccountProvider for TestFaFeeAccountProvider {
    fn formed_federation_fee_account(
        &self,
        federation_id: &FedimintFederationId,
    ) -> Result<Account, FaFeeAccountError> {
        self.requested_federations
            .lock()
            .expect("test lock")
            .push(*federation_id);
        if self
            .lookups_before_joined
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(FaFeeAccountError::not_joined_yet(
                "test formed federation is still loading",
            ));
        }
        self.account
            .clone()
            .ok_or_else(|| FaFeeAccountError::new("test FA fee account unavailable"))
    }
}

fn test_peer_badge_verifier() -> PeerBadgeVerifier {
    peer_badge_verifier(ManifoldEnvironment::Development)
}

fn test_peer_badge_minimum_trust_level() -> u64 {
    ManifoldEnvironment::Development
        .profile()
        .expect("test environment profile resolves")
        .minimum_peer_badge_trust_level()
}

fn peer_badge_verifier(environment: ManifoldEnvironment) -> PeerBadgeVerifier {
    PeerBadgeVerifier::try_from_profile(
        &environment
            .profile()
            .expect("test environment profile resolves"),
    )
    .expect("test PeerBadge verifier")
}

#[derive(Clone, Copy)]
struct TestIdentity;

impl TestIdentity {
    fn keypair() -> Keypair {
        crate::ports::protocol_keypair(&Self.scoped_root())
    }

    fn fa_id() -> FaId {
        FaId(Self::keypair().x_only_public_key().0)
    }
}

impl FaIdentity for TestIdentity {
    fn scoped_root(&self) -> fedimint_derive_secret::DerivableSecret {
        fedimint_derive_secret::DerivableSecret::new_root(&[7; 64], b"fa-client-test-root")
    }
}

#[derive(Clone, Copy)]
struct OtherIdentity;

impl FaIdentity for OtherIdentity {
    fn scoped_root(&self) -> fedimint_derive_secret::DerivableSecret {
        fedimint_derive_secret::DerivableSecret::new_root(&[8; 64], b"fa-client-test-root")
    }
}

#[derive(Clone, Default)]
struct TestRegistry {
    feature_candidates: Arc<Mutex<Vec<Event>>>,
    feature_pin: Option<PublicKey>,
    candidates: Arc<Mutex<Vec<Event>>>,
    advertisements: Arc<Mutex<Vec<Event>>>,
    fail: Arc<AtomicBool>,
    block_fetch: Arc<AtomicBool>,
    advertisement_delay: Duration,
    fetch_started: Arc<Notify>,
    fetch_continue: Arc<Notify>,
}

impl FaNostrClient for TestRegistry {
    async fn fetch_mg_advertisement(
        &self,
        _mg_pubkey: PublicKey,
        _timeout: Duration,
    ) -> NostrClientResult<Event> {
        Err(NostrClientError::MissingEvent { context: "test" })
    }

    async fn fetch_feature_config(
        &self,
        publisher: PublicKey,
        _timeout: Duration,
    ) -> NostrClientResult<Vec<Event>> {
        assert_eq!(self.feature_pin, Some(publisher));
        Ok(self.feature_candidates.lock().unwrap().clone())
    }

    async fn fetch_setup_payment_federations(
        &self,
        _publisher: PublicKey,
        _timeout: Duration,
    ) -> NostrClientResult<Vec<Event>> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(NostrClientError::MissingEvent { context: "test" });
        }
        if self.block_fetch.load(Ordering::SeqCst) {
            self.fetch_started.notify_one();
            self.fetch_continue.notified().await;
        }
        Ok(self.candidates.lock().expect("test lock").clone())
    }

    async fn fetch_mg_advertisements(&self, _timeout: Duration) -> NostrClientResult<Vec<Event>> {
        if self.fail.load(Ordering::SeqCst) {
            // The registry client's fail-closed enumeration reports a stalled
            // or truncated relay answer as a typed incomplete query.
            return Err(NostrClientError::IncompleteQuery {
                reason: "test relay stalled before EOSE",
            });
        }
        if !self.advertisement_delay.is_zero() {
            tokio::time::sleep(self.advertisement_delay).await;
        }
        Ok(self.advertisements.lock().expect("test lock").clone())
    }

    async fn fetch_liquidity_provider_advertisements(
        &self,
        _timeout: Duration,
    ) -> NostrClientResult<Vec<Event>> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(NostrClientError::IncompleteQuery {
                reason: "test relay stalled before EOSE",
            });
        }
        Ok(self.advertisements.lock().expect("test lock").clone())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TestEffect {
    MgConnected(usize),
    PaymentOutputPolled,
    SeatCheckpointed,
}

#[derive(Default)]
struct PaymentState {
    payable_calls: AtomicUsize,
    fail_payable: AtomicBool,
    readiness_calls: AtomicUsize,
    reservation_recover_calls: AtomicUsize,
    whole_release_calls: AtomicUsize,
    recover_calls: AtomicUsize,
    create_calls: AtomicUsize,
    refund_calls: AtomicUsize,
    funded_quotes: Mutex<HashSet<QuoteId>>,
    created_quotes: Mutex<Vec<QuoteId>>,
    settled_quotes: Mutex<HashSet<QuoteId>>,
    refund_contexts: Mutex<Vec<QuoteId>>,
    reject_recovery: AtomicBool,
    rejected_quotes: Mutex<HashSet<QuoteId>>,
    released_quotes: Mutex<HashSet<QuoteId>>,
    /// Exact terminal releases that fail once before normal proof handling.
    failed_terminal_release_quotes: Mutex<HashSet<QuoteId>>,
    failed_recovery_quotes: Mutex<HashSet<QuoteId>>,
    block_recovery: AtomicBool,
    barrier_recovery: AtomicBool,
    recovery_started: Notify,
    recovery_continue: Notify,
    release_recovery: AtomicBool,
    recovery_release: Notify,
    /// One-based funding call whose committed wallet result is lost.
    hang_funding_on_call: AtomicUsize,
    funding_started: Notify,
    first_payment_acceptance_delay: Mutex<Duration>,
    payment_signatures_delay: Mutex<Duration>,
    hang_first_refund: AtomicBool,
    refund_delay: Mutex<Duration>,
    refund_started: Notify,
    pay_none: AtomicBool,
    insufficient_funds: AtomicBool,
    fail_readiness_on_call: AtomicUsize,
    /// One-based reserve call that persists its journal before losing the
    /// result. The returned generic error deliberately carries no cleanup
    /// proof, so FA recovery must retain and reconstruct the same id.
    lose_reservation_result_on_call: AtomicUsize,
    fail_whole_release: AtomicBool,
    reverse_payable: AtomicBool,
    /// Model a payer whose complete spendable balance is one ecash note.
    /// Funding removes that note until consensus returns its change, so a
    /// concurrently polled sibling observes no spendable input even when the
    /// aggregate value is sufficient.
    single_note_wallet: AtomicBool,
    single_note_balance_msats: AtomicU64,
    single_note_fee_msats: AtomicU64,
    /// Settle under a generation the quote did not name, as a wallet whose
    /// dispatch disagrees with the terms it was handed would.
    settle_wrong_generation: AtomicBool,
    effect_log: Mutex<Option<Arc<Mutex<Vec<TestEffect>>>>>,
    reservations: Mutex<HashMap<String, TestReservation>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TestReservation {
    quote_ids: Vec<QuoteId>,
    started: HashSet<QuoteId>,
    terminal: HashSet<QuoteId>,
    released: HashSet<QuoteId>,
}

#[derive(Clone)]
struct TestPayments(Arc<PaymentState>);

impl TestPayments {
    fn new() -> (Self, Arc<PaymentState>) {
        let state = Arc::new(PaymentState::default());
        (Self(state.clone()), state)
    }

    fn prepared(&self, quote_id: QuoteId) -> PreparedSeatPayment<QuoteId> {
        PreparedSeatPayment {
            payment_signatures: vec![LockedBlindedSignature(vec![1, 2, 3])],
            // The test MG quotes mintv1 terms.
            settled_under: if self.0.settle_wrong_generation.load(Ordering::SeqCst) {
                MintGeneration::MintV2
            } else {
                MintGeneration::MintV1
            },
            refund_context: quote_id,
        }
    }
}

impl FaPayments for TestPayments {
    type RefundContext = QuoteId;
    type PaymentReservation = crate::PaymentReservationId;
    type TerminalReleaseProof = QuoteId;

    async fn payable_federations(
        &self,
        admitted: &[FederationId],
    ) -> Result<Vec<FederationId>, FaPaymentError> {
        self.0.payable_calls.fetch_add(1, Ordering::SeqCst);
        if self.0.fail_payable.load(Ordering::SeqCst) {
            return Err(FaPaymentError::new("wallet capability query interrupted"));
        }
        if self.0.pay_none.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        let mut payable = admitted.to_vec();
        if self.0.reverse_payable.load(Ordering::SeqCst) {
            payable.reverse();
        }
        Ok(payable)
    }

    async fn recover_payment_reservation(
        &self,
        reservation_id: &crate::PaymentReservationId,
        preflight: &crate::ExactPaymentPreflight<'_>,
    ) -> Result<crate::PaymentReservationRecovery<Self::PaymentReservation>, FaPaymentError> {
        self.0
            .reservation_recover_calls
            .fetch_add(1, Ordering::SeqCst);
        let quote_ids = preflight
            .seats()
            .iter()
            .map(crate::ExactSeatPaymentPreflight::quote_id)
            .collect::<Vec<_>>();
        let reservations = self.0.reservations.lock().expect("test lock");
        match reservations.get(reservation_id.as_str()) {
            Some(existing) if existing.quote_ids != quote_ids => Err(FaPaymentError::new(
                "reservation id belongs to a different exact plan",
            )),
            Some(_) => Ok(crate::PaymentReservationRecovery::Existing(
                reservation_id.clone(),
            )),
            None => Ok(crate::PaymentReservationRecovery::Absent),
        }
    }

    async fn reserve_payment_requirements(
        &self,
        reservation_id: &crate::PaymentReservationId,
        preflight: &crate::ExactPaymentPreflight<'_>,
    ) -> Result<Self::PaymentReservation, FaPaymentError> {
        assert!(!preflight.seats().is_empty());
        assert!(
            preflight
                .seats()
                .iter()
                .all(|seat| seat.quote().terms.payment.is_some())
        );
        let quote_ids = preflight
            .seats()
            .iter()
            .map(crate::ExactSeatPaymentPreflight::quote_id)
            .collect::<Vec<_>>();
        if self.0.single_note_wallet.load(Ordering::SeqCst) {
            let fee_msats = self.0.single_note_fee_msats.load(Ordering::SeqCst);
            let required_msats = preflight.seats().iter().try_fold(0u64, |total, seat| {
                total
                    .checked_add(seat.requirement().amount_msats)
                    .and_then(|total| total.checked_add(fee_msats))
            });
            if required_msats.is_none_or(|required| {
                self.0.single_note_balance_msats.load(Ordering::SeqCst) < required
            }) {
                return Err(FaPaymentError::insufficient_funds_without_reservation(
                    "single ecash note cannot cover the aggregate plus fees",
                ));
            }
        }
        let mut reservations = self.0.reservations.lock().expect("test lock");
        match reservations.get(reservation_id.as_str()) {
            Some(existing) if existing.quote_ids != quote_ids => {
                return Err(FaPaymentError::new(
                    "reservation id belongs to a different exact plan",
                ));
            }
            Some(_) => return Ok(reservation_id.clone()),
            None => {
                let call = self.0.readiness_calls.fetch_add(1, Ordering::SeqCst) + 1;
                if self.0.insufficient_funds.load(Ordering::SeqCst)
                    || self.0.fail_readiness_on_call.load(Ordering::SeqCst) == call
                {
                    return Err(FaPaymentError::insufficient_funds_without_reservation(
                        "insufficient funds including fees",
                    ));
                }
                reservations.insert(
                    reservation_id.as_str().to_owned(),
                    TestReservation {
                        quote_ids,
                        started: HashSet::new(),
                        terminal: HashSet::new(),
                        released: HashSet::new(),
                    },
                );
                if self
                    .0
                    .lose_reservation_result_on_call
                    .compare_exchange(call, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return Err(FaPaymentError::new(
                        "payment reservation result was lost after journaling",
                    ));
                }
            }
        }
        Ok(reservation_id.clone())
    }

    async fn release_payment_reservation(
        &self,
        reservation: Self::PaymentReservation,
    ) -> Result<(), FaPaymentError> {
        self.0.whole_release_calls.fetch_add(1, Ordering::SeqCst);
        if self.0.fail_whole_release.load(Ordering::SeqCst) {
            return Err(FaPaymentError::new("injected reservation release failure"));
        }
        let mut reservations = self.0.reservations.lock().expect("test lock");
        let stored = reservations
            .get(reservation.as_str())
            .ok_or_else(|| FaPaymentError::new("reservation is missing"))?;
        if !stored.started.is_empty() {
            return Err(FaPaymentError::new("reservation has started outputs"));
        }
        reservations.remove(reservation.as_str());
        Ok(())
    }

    async fn release_seat_payment_reservation(
        &self,
        proof: Self::TerminalReleaseProof,
    ) -> Result<(), FaPaymentError> {
        if self
            .0
            .failed_terminal_release_quotes
            .lock()
            .expect("test lock")
            .remove(&proof)
        {
            return Err(FaPaymentError::new(
                "injected exact terminal reservation release failure",
            ));
        }
        let terminal = self
            .0
            .rejected_quotes
            .lock()
            .expect("test lock")
            .contains(&proof)
            || self
                .0
                .settled_quotes
                .lock()
                .expect("test lock")
                .contains(&proof)
            || self.0.reject_recovery.load(Ordering::SeqCst);
        if !terminal {
            return Err(FaPaymentError::new(
                "test wallet refused a nonterminal release proof",
            ));
        }
        let mut reservations = self.0.reservations.lock().expect("test lock");
        let mut matched = false;
        for reservation in reservations.values_mut() {
            if reservation.quote_ids.contains(&proof) {
                matched = true;
                if !reservation.terminal.contains(&proof) {
                    return Err(FaPaymentError::new(
                        "test wallet release proof is not journaled terminal",
                    ));
                }
                reservation.released.insert(proof);
            }
        }
        if !matched {
            return Err(FaPaymentError::new(
                "test wallet release proof names no reservation",
            ));
        }
        drop(reservations);
        self.0
            .released_quotes
            .lock()
            .expect("test lock")
            .insert(proof);
        Ok(())
    }

    async fn prepare_quote_refund(
        &self,
        _federation_id: &FederationId,
        _plan: &Plan,
    ) -> Result<RefundIssuance, FaPaymentError> {
        Ok(RefundIssuance::MintV1 {
            refund_nonce: [9; 32],
            issuance: vec![LockedIssuanceRequest {
                amount_msats: PAYMENT_AMOUNT_MSATS,
                blind_nonce: vec![4, 5, 6],
            }],
        })
    }

    async fn recover_seat_payment(
        &self,
        _reservation_id: &crate::PaymentReservationId,
        quote: &SignatureVerified<GetQuoteResponse>,
    ) -> Result<SeatPaymentRecovery<Self::RefundContext, Self::TerminalReleaseProof>, FaPaymentError>
    {
        self.0.recover_calls.fetch_add(1, Ordering::SeqCst);
        let quote_id = quote.quote_id();
        if self.0.barrier_recovery.load(Ordering::SeqCst) {
            self.0.recovery_started.notify_one();
            while !self.0.release_recovery.load(Ordering::SeqCst) {
                let released = self.0.recovery_release.notified();
                if self.0.release_recovery.load(Ordering::SeqCst) {
                    break;
                }
                released.await;
            }
        }
        if self.0.block_recovery.load(Ordering::SeqCst) {
            self.0.recovery_started.notify_one();
            self.0.recovery_continue.notified().await;
        }
        if self
            .0
            .failed_recovery_quotes
            .lock()
            .expect("test lock")
            .contains(&quote_id)
        {
            return Err(FaPaymentError::new("injected recovery failure"));
        }
        if self.0.reject_recovery.load(Ordering::SeqCst)
            || self
                .0
                .rejected_quotes
                .lock()
                .expect("test lock")
                .contains(&quote_id)
        {
            for reservation in self.0.reservations.lock().expect("test lock").values_mut() {
                if reservation.quote_ids.contains(&quote_id) {
                    reservation.terminal.insert(quote_id);
                }
            }
            return Ok(SeatPaymentRecovery::Rejected(quote_id));
        }
        if self
            .0
            .funded_quotes
            .lock()
            .expect("test lock")
            .contains(&quote_id)
        {
            let delay = *self.0.payment_signatures_delay.lock().expect("test lock");
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(SeatPaymentRecovery::Prepared(self.prepared(quote_id)))
        } else {
            Ok(SeatPaymentRecovery::NotStarted)
        }
    }

    async fn create_seat_payment(
        &self,
        reservation: &Self::PaymentReservation,
        quote: &SignatureVerified<GetQuoteResponse>,
    ) -> Result<PreparedSeatPayment<Self::RefundContext>, FaPaymentError> {
        if let Some(log) = self.0.effect_log.lock().expect("test lock").as_ref() {
            log.lock()
                .expect("test effect log")
                .push(TestEffect::PaymentOutputPolled);
        }
        let call = self.0.create_calls.fetch_add(1, Ordering::SeqCst);
        let quote_id = quote.quote_id();
        if self.0.single_note_wallet.load(Ordering::SeqCst) {
            let note_msats = self.0.single_note_balance_msats.swap(0, Ordering::SeqCst);
            if note_msats == 0 {
                return Err(FaPaymentError::new(
                    "the payer's only ecash note is reserved by another payment",
                ));
            }
            let Plan::InfiniteBestEffort { price_msats } = quote.terms.request.plan else {
                panic!("single-note test payer supports one-time prices");
            };
            let payment_msats = price_msats;
            let debit_msats = payment_msats
                .checked_add(self.0.single_note_fee_msats.load(Ordering::SeqCst))
                .expect("test payment debit fits u64");
            assert!(note_msats >= debit_msats, "test note covers the payment");
            // Make the note unavailable to sibling wallet futures until this
            // accepted transaction's change becomes spendable.
            tokio::task::yield_now().await;
            self.0
                .single_note_balance_msats
                .store(note_msats - debit_msats, Ordering::SeqCst);
        }
        {
            let mut reservations = self.0.reservations.lock().expect("test lock");
            let journal = reservations
                .get_mut(reservation.as_str())
                .ok_or_else(|| FaPaymentError::new("payment reservation is missing"))?;
            if !journal.quote_ids.contains(&quote_id) || journal.released.contains(&quote_id) {
                return Err(FaPaymentError::new(
                    "quote is not startable under this reservation",
                ));
            }
            journal.started.insert(quote_id);
        }
        let inserted = self
            .0
            .funded_quotes
            .lock()
            .expect("test lock")
            .insert(quote_id);
        if !inserted {
            return Err(FaPaymentError::new(
                "test wallet was asked to fund the same quote twice",
            ));
        }
        self.0
            .created_quotes
            .lock()
            .expect("test lock")
            .push(quote_id);
        if self
            .0
            .hang_funding_on_call
            .compare_exchange(call + 1, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.0.funding_started.notify_one();
            return pending().await;
        }
        if call == 0 {
            let delay = *self
                .0
                .first_payment_acceptance_delay
                .lock()
                .expect("test lock");
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let delay = *self.0.payment_signatures_delay.lock().expect("test lock");
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        Ok(self.prepared(quote_id))
    }

    async fn settle_seat_refund(
        &self,
        context: Self::RefundContext,
        _refund: RefundTransaction,
    ) -> Result<crate::SettledSeatRefund<Self::TerminalReleaseProof>, FaPaymentError> {
        self.0.refund_calls.fetch_add(1, Ordering::SeqCst);
        let funded = self
            .0
            .funded_quotes
            .lock()
            .expect("test lock")
            .contains(&context);
        let already_settled = self
            .0
            .settled_quotes
            .lock()
            .expect("test lock")
            .contains(&context);
        if !funded && !already_settled {
            return Err(FaPaymentError::new("refund context did not match"));
        }
        self.0
            .settled_quotes
            .lock()
            .expect("test lock")
            .insert(context);
        for reservation in self.0.reservations.lock().expect("test lock").values_mut() {
            if reservation.quote_ids.contains(&context) {
                reservation.terminal.insert(context);
            }
        }
        self.0
            .refund_contexts
            .lock()
            .expect("test lock")
            .push(context);
        if self.0.hang_first_refund.swap(false, Ordering::SeqCst) {
            self.0.refund_started.notify_one();
            return pending().await;
        }
        let delay = *self.0.refund_delay.lock().expect("test lock");
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(crate::SettledSeatRefund {
            amount_msats: PAYMENT_AMOUNT_MSATS,
            release_proof: context,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CreateBehavior {
    Accept,
    HangFirst,
    RefuseFirstQuote,
}

#[derive(Clone, Copy)]
struct MgConfig {
    /// What this MG offers its seats at. Zero is a give-away: it quotes no
    /// payment terms and expects no payment federation.
    price_msats: u64,
    accepting_seats: bool,
    federation_size: FederationSize,
    hang_availability: bool,
    create_behavior: CreateBehavior,
    reject_quote: bool,
    invalid_quote_signature: bool,
    capacity_exhausted_quote: bool,
}

impl MgConfig {
    /// The MG offers one priced plan and the FA arranges a payment for it.
    fn paid() -> Self {
        Self {
            price_msats: PAYMENT_AMOUNT_MSATS,
            accepting_seats: true,
            federation_size: FederationSize(MIN_FEDERATION_SIZE),
            hang_availability: false,
            create_behavior: CreateBehavior::Accept,
            reject_quote: false,
            invalid_quote_signature: false,
            capacity_exhausted_quote: false,
        }
    }

    /// The bootstrap offer: seats at zero, for an FA with no way to pay.
    fn given_away() -> Self {
        Self {
            price_msats: 0,
            ..Self::paid()
        }
    }
}

#[derive(Clone)]
struct QuoteRecord {
    quote_id: QuoteId,
    payment_federation_id: Option<FederationId>,
    fedimintd_version: FedimintdVersion,
    federation_size: FederationSize,
    seat_grant: Option<SeatGrantNonce>,
}

#[derive(Clone)]
struct CreateRecord {
    signed_quote: SignedResponse<GetQuoteResponse>,
    quote_id: QuoteId,
    seat_id: SeatId,
}

#[derive(Default)]
struct MgState {
    /// What the guardians report from `fedimintd_version`, when a test sets it.
    guardian_versions: Mutex<Option<Vec<String>>>,
    /// Invites through which `fedimintd_version` reaches no guardian.
    unreachable_version_invites: Mutex<HashSet<String>>,
    connect_calls: AtomicUsize,
    connect_attempts: Mutex<HashMap<usize, usize>>,
    fail_connect_on_attempt: Mutex<Option<(usize, usize)>>,
    hang_connect_on_attempt: Mutex<Option<(usize, usize)>>,
    hang_connect: AtomicBool,
    effect_log: Mutex<Option<Arc<Mutex<Vec<TestEffect>>>>>,
    connect_failures_remaining: AtomicUsize,
    /// One-based connection call to fail once; zero disables the hook.
    connect_failure_on_call: AtomicUsize,
    offline_indices: Mutex<HashSet<usize>>,
    availability_calls: AtomicUsize,
    availability_transport_failures_remaining: AtomicUsize,
    fedimintd_version_overrides: Mutex<HashMap<usize, FedimintdVersion>>,
    quote_calls: AtomicUsize,
    quote_transport_failures_remaining: AtomicUsize,
    create_calls: AtomicUsize,
    status_calls: AtomicUsize,
    dkg_code_calls: AtomicUsize,
    unavailable_dkg_code_indices: Mutex<HashSet<usize>>,
    restart_calls: AtomicUsize,
    report_dkg_already_started: AtomicBool,
    start_callbacks: Mutex<Vec<Option<DkgCompletionCallback>>>,
    invite_calls: AtomicUsize,
    quote_records: Mutex<Vec<QuoteRecord>>,
    /// Per-MG price overrides for mixed paid/free replacement-wave tests.
    price_overrides_msats: Mutex<HashMap<usize, u64>>,
    changed_quote_index: Mutex<Option<usize>>,
    blocked_quote_index: Mutex<Option<usize>>,
    quote_blocked: Notify,
    release_quotes: AtomicBool,
    quote_release: Notify,
    create_records: Mutex<Vec<CreateRecord>>,
    allocated_quotes: Mutex<HashSet<QuoteId>>,
    hung_quote: Mutex<Option<QuoteId>>,
    refused_quote: Mutex<Option<QuoteId>>,
    failed_create_quotes: Mutex<HashSet<QuoteId>>,
    failed_create_indices: Mutex<HashSet<usize>>,
    refused_create_indices: Mutex<HashSet<usize>>,
    create_started: Notify,
    block_accepts: AtomicBool,
    release_accepts: AtomicBool,
    create_release: Notify,
    disagreeing_invite: AtomicBool,

    /// Seat index -> the exact (key, value) that seat accepted.
    meta_submissions: Mutex<HashMap<usize, (String, String)>>,
    /// Seat index -> the exact guardian-fee policy that seat accepted.
    fee_submissions: Mutex<HashMap<usize, (u64, String)>>,
    /// Per-seat Guardian Verification Fee account overrides for divergence
    /// tests.
    formation_guardian_verification_fee_accounts: Mutex<HashMap<usize, Account>>,
    /// Every LNv2 gateway URL accepted by a fake guardian.
    gateway_registrations: Mutex<Vec<(usize, String)>>,
    /// Seat index -> the FA Stats that guardian reports; others refuse.
    fedimint_stats: Mutex<HashMap<usize, FedimintStats>>,
    /// Every signed merge base observed by a fake, in submission-wave order.
    meta_request_bases: Mutex<Vec<(usize, MetaConsensusBase)>>,
    /// Positive test-only submission count that completes one metadata wave.
    meta_request_wave_size: AtomicUsize,
    /// Wakes a test after a configured metadata submission wave is in flight.
    meta_request_wave_complete: Notify,
    /// The raw consensus object each fake independently compares a request to.
    meta_consensus_raw: Mutex<Option<Vec<u8>>>,
    /// The meta module's monotone consensus revision paired with
    /// `meta_consensus_raw`. The test reader bumps it on every adoption whose
    /// bytes differ from the live object, as `change_consensus` would; tests
    /// may also bump it directly to model an adoption elsewhere — including a
    /// revert that reproduces old bytes under a fresh occurrence.
    meta_consensus_revision: AtomicU64,
    /// Opt into the stateful base contract for tests that exercise rebasing.
    enforce_meta_bases: AtomicBool,
    /// Seat indices that report a stale merge base instead of submitting.
    stale_meta_indices: Mutex<HashSet<usize>>,
    /// Seat indices whose metadata RPC never returns within the request bound.
    hang_meta_indices: Mutex<HashSet<usize>>,
    /// Seat indices whose metadata RPC waits until the test releases it.
    block_meta_indices: Mutex<HashSet<usize>>,
    meta_call_blocked: Notify,
    release_meta_calls: AtomicBool,
    meta_call_release: Notify,
    /// Deterministic terminal metadata refusal returned by selected seats.
    meta_terminal_errors: Mutex<HashMap<usize, ManifoldGuardianError>>,
    /// Every seat refuses the value on this base.
    meta_value_refused_on: Mutex<Option<MetaConsensusBase>>,
    /// The minimum Fedi fee each seat knows, `None` for an MG that predates it.
    /// A seat that is not listed knows that none is published.
    seat_fee_minimums: Mutex<HashMap<usize, Option<u64>>>,
    /// The recorded minimum in the metadata each seat voted for with a rate.
    voted_fee_minimums: Mutex<HashMap<usize, Option<String>>>,
    /// Wakes cancellation tests after a fake accepts a metadata proposal.
    meta_submission_changed: Notify,
    attestation_calls: AtomicUsize,
    /// MG index -> attestation requests left that answer `SeatUnavailable`,
    /// as while the seat's guardian process restarts.
    unavailable_attestations: Mutex<HashMap<usize, usize>>,
    /// MG index -> StartDkg requests left that answer `SeatUnavailable`, as
    /// while the seat's guardian process restarts after a failed ceremony.
    unavailable_starts: Mutex<HashMap<usize, usize>>,
    /// Replacement MG index -> original federation peer id it operates.
    attested_peer_overrides: Mutex<HashMap<usize, usize>>,
    /// MG index -> federation peer id, the position of its guardian code in
    /// the StartDkg request, as fedimintd numbers peers.
    dkg_peers: Mutex<HashMap<usize, usize>>,
    /// Seat 0 attests a peer id outside the federation's config.
    attest_foreign_peer: AtomicBool,
    /// Seat 0 signs an account different from its earlier signed acceptance.
    attest_wrong_fee_account: AtomicBool,
    /// Sign every attestation with a new `issued_at`, as real MGs do.
    attest_with_fresh_timestamps: AtomicBool,
    /// The federation stops answering once a transfer binding has votes.
    consensus_down_after_binding_votes: AtomicBool,
    /// One entry per public trust-material request, preserving the MG queried.
    trust_material_requests: Mutex<Vec<usize>>,
    /// Per-MG transient read failures remaining before evidence can be fetched.
    trust_transport_failures: Mutex<HashMap<usize, usize>>,
    /// Corrupt the first MG trust-material response signature.
    corrupt_trust_material_signature: AtomicBool,
    /// Per-MG seat status; absent reports `Running`.
    seat_statuses: Mutex<HashMap<usize, ServiceStatus>>,
    /// Every accepted `PullSeat`, by destination MG.
    pull_requests: Mutex<Vec<(usize, PullSeatRequest)>>,
    /// Seat index -> the moved-peer attestation that seat voted for.
    binding_votes: Mutex<HashMap<usize, fedi_decentralized_domain::MgPeerAttestation>>,
    /// Every accepted `RemoveSeat`, by MG.
    removed_seats: Mutex<Vec<(usize, SeatId)>>,
    /// Per-MG `GetVersion` answer; absent answers `Current`.
    versions: Mutex<HashMap<usize, TestMgVersion>>,
    /// MG index -> the MG index whose Nostr identity its trust material
    /// claims, as an MG replaying another MG's trust material would.
    trust_material_identity_overrides: Mutex<HashMap<usize, usize>>,
    /// Grants the fake MGs refuse as used, revoked or another install's, at
    /// `GetQuote` and `CreateSeat` alike.
    unusable_seat_grants: Mutex<HashSet<SeatGrantNonce>>,
    /// MGs answering as a release that predates grants: their signed terms
    /// drop the request's grant.
    seat_grant_dropping_mgs: Mutex<HashSet<usize>>,
    /// Every `GetVersion` call, by MG.
    version_calls: Mutex<Vec<usize>>,
}

/// What a test MG answers to `GetVersion`.
#[derive(Clone, Copy, Debug, Default)]
enum TestMgVersion {
    /// At this build's API version.
    #[default]
    Current,
    /// At the API version with guardian transfer v2, before stats.
    WithoutStats,
    /// Answers, but below guardian transfer v2.
    WithoutTransfer,
    /// From before `GetVersion`.
    BeforeGetVersion,
    /// Answers `GetVersion` with another service error.
    Failing,
}

#[derive(Clone)]
struct TestConnector {
    state: Arc<MgState>,
    config: MgConfig,
}

impl ManifoldGuardianConnector for TestConnector {
    type Client = TestMg;

    async fn get_mg_trust_material(
        &self,
        client: &Self::Client,
        request: GetMgTrustMaterialRequest,
    ) -> Result<FmResult<GetMgTrustMaterialResponse>, ManifoldGuardianCallError> {
        let fail = {
            let mut failures = self
                .state
                .trust_transport_failures
                .lock()
                .expect("test lock");
            let remaining = failures.entry(client.index).or_default();
            let fail = *remaining > 0;
            *remaining = remaining.saturating_sub(1);
            fail
        };
        if fail {
            return Err(ManifoldGuardianCallError::new("injected trust stream loss"));
        }
        Ok(client.get_fman_trust_material(request).await)
    }

    async fn connect(
        &self,
        locator: &Locator,
    ) -> Result<Self::Client, ManifoldGuardianConnectorError> {
        let call = self.state.connect_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.state.hang_connect.load(Ordering::SeqCst) {
            return pending().await;
        }
        if self
            .state
            .connect_failure_on_call
            .compare_exchange(call, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Err(ManifoldGuardianConnectorError::new(
                "injected one-shot connection failure",
            ));
        }
        if self
            .state
            .connect_failures_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(ManifoldGuardianConnectorError::new(
                "injected connection failure",
            ));
        }
        let index = (0..=usize::from(MAX_FEDERATION_SIZE))
            .find(|index| manager_key(*index).x_only_public_key().0 == locator.service_pubkey)
            .ok_or_else(|| ManifoldGuardianConnectorError::new("unknown test locator"))?;
        let attempt = {
            let mut attempts = self.state.connect_attempts.lock().expect("test lock");
            let attempt = attempts.entry(index).or_default();
            *attempt += 1;
            *attempt
        };
        if *self
            .state
            .fail_connect_on_attempt
            .lock()
            .expect("test lock")
            == Some((index, attempt))
        {
            return Err(ManifoldGuardianConnectorError::new(
                "injected pre-value connection failure",
            ));
        }
        if *self
            .state
            .hang_connect_on_attempt
            .lock()
            .expect("test lock")
            == Some((index, attempt))
        {
            return pending().await;
        }
        if let Some(log) = self.state.effect_log.lock().expect("test lock").as_ref() {
            log.lock()
                .expect("test effect log")
                .push(TestEffect::MgConnected(index));
        }
        if self
            .state
            .offline_indices
            .lock()
            .expect("test lock")
            .contains(&index)
        {
            return Err(ManifoldGuardianConnectorError::new(
                "test Manifold Guardian is offline",
            ));
        }
        Ok(TestMg {
            index,
            manager_key: manager_key(index),
            state: self.state.clone(),
            config: self.config,
        })
    }

    async fn get_availability(
        &self,
        client: &Self::Client,
        request: GetAvailabilityRequest,
    ) -> Result<FmResult<GetAvailabilityResponse>, ManifoldGuardianCallError> {
        if self
            .state
            .availability_transport_failures_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            self.state.availability_calls.fetch_add(1, Ordering::SeqCst);
            return Err(ManifoldGuardianCallError::new(
                "injected availability stream loss",
            ));
        }
        Ok(client.get_availability(request).await)
    }

    async fn get_quote(
        &self,
        client: &Self::Client,
        request: GetQuoteRequest,
    ) -> Result<FmResult<SignedResponse<GetQuoteResponse>>, ManifoldGuardianCallError> {
        if self
            .state
            .quote_transport_failures_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            self.state.quote_calls.fetch_add(1, Ordering::SeqCst);
            return Err(ManifoldGuardianCallError::new("injected quote stream loss"));
        }
        Ok(client.get_quote(request).await)
    }
}

fn unsupported_test_verb<T>(verb: &str) -> FmResult<T> {
    Err(ManifoldGuardianError::UnsupportedVerb {
        verb: verb.to_owned(),
    })
}

struct TestMg {
    index: usize,
    manager_key: Keypair,
    state: Arc<MgState>,
    config: MgConfig,
}

impl TestMg {
    fn grant_is_unusable(&self, grant: &SeatGrant) -> bool {
        self.state
            .unusable_seat_grants
            .lock()
            .expect("test lock")
            .contains(&grant.grant_nonce)
    }

    fn price_msats(&self) -> u64 {
        self.state
            .price_overrides_msats
            .lock()
            .expect("test lock")
            .get(&self.index)
            .copied()
            .unwrap_or(self.config.price_msats)
    }

    fn refused_response(
        &self,
        quote_id: QuoteId,
        paid: bool,
    ) -> FmResult<SignedResponse<CreateSeatResponse>> {
        SignedResponse::create(
            &CreateSeatResponse {
                quote_id,
                outcome: CreateSeatOutcome::Refused {
                    reason: RefusalReason::OfferChanged,
                    refund_transaction: paid.then(|| RefundTransaction(vec![self.index as u8, 42])),
                },
            },
            &self.manager_key,
        )
        .map_err(Into::into)
    }
}

impl ManifoldGuardianService for TestMg {
    async fn get_version(&self, _request: GetVersionRequest) -> FmResult<GetVersionResponse> {
        self.state
            .version_calls
            .lock()
            .expect("test lock")
            .push(self.index);
        match self
            .state
            .versions
            .lock()
            .expect("test lock")
            .get(&self.index)
            .copied()
            .unwrap_or_default()
        {
            TestMgVersion::Current => Ok(GetVersionResponse {
                mg_version: "0.2.0".parse().expect("test version parses"),
                // A current MG serves stats, which this build may already read
                // before its own MG annotates the verb.
                api_version: MG_API_VERSION.max(FEDIMINT_STATS_API_VERSION),
            }),
            TestMgVersion::WithoutStats => Ok(GetVersionResponse {
                mg_version: "0.2.0".parse().expect("test version parses"),
                api_version: GUARDIAN_TRANSFER_V2_API_VERSION,
            }),
            TestMgVersion::WithoutTransfer => Ok(GetVersionResponse {
                mg_version: "0.2.0".parse().expect("test version parses"),
                api_version: MgApiVersion(0),
            }),
            // What the generated client turns an "unknown RPC method" answer
            // into.
            TestMgVersion::BeforeGetVersion => unsupported_test_verb("get_version"),
            TestMgVersion::Failing => Err(ManifoldGuardianError::SeatUnavailable),
        }
    }

    async fn get_availability(
        &self,
        _request: GetAvailabilityRequest,
    ) -> FmResult<GetAvailabilityResponse> {
        self.state.availability_calls.fetch_add(1, Ordering::SeqCst);
        if self.config.hang_availability {
            return pending().await;
        }
        let plans = vec![Plan::InfiniteBestEffort {
            price_msats: self.price_msats(),
        }];
        let fedimintd_version = self
            .state
            .fedimintd_version_overrides
            .lock()
            .expect("test lock")
            .get(&self.index)
            .cloned()
            .unwrap_or_else(fedimintd_version);
        Ok(GetAvailabilityResponse {
            accepting_seats: self.config.accepting_seats,
            fedimintd_version,
            federation_sizes: vec![self.config.federation_size],
            plans,
            additional_info: Vec::new(),
        })
    }

    async fn get_quote(
        &self,
        request: GetQuoteRequest,
    ) -> FmResult<SignedResponse<GetQuoteResponse>> {
        let call = self.state.quote_calls.fetch_add(1, Ordering::SeqCst);
        if *self.state.blocked_quote_index.lock().expect("test lock") == Some(self.index) {
            self.state.quote_blocked.notify_one();
            while !self.state.release_quotes.load(Ordering::SeqCst) {
                let released = self.state.quote_release.notified();
                if self.state.release_quotes.load(Ordering::SeqCst) {
                    break;
                }
                released.await;
            }
        }
        let payment_federation_id = request.payment_federation_id.clone();
        let fedimintd_version = request.fedimintd_version.clone();
        let federation_size = request.federation_size;
        // Like the real MG, a grant is quoted free whatever this MG charges,
        // for 4 through 20 guardians, past its advertised sizes.
        let seat_grant = match &request.seat_grant {
            Some(grant) => {
                let grant = grant
                    .verify(&self.manager_key.x_only_public_key().0)
                    .map_err(|_| ManifoldGuardianError::Unauthorized)?
                    .into_inner();
                if !SEAT_GRANT_FEDERATION_SIZES.contains(&request.federation_size.0) {
                    return Err(ManifoldGuardianError::UnsupportedFederationSize);
                }
                if request.plan != (Plan::InfiniteBestEffort { price_msats: 0 })
                    || request.payment_federation_id.is_some()
                    || request.refund_issuance.is_some()
                {
                    return Err(ManifoldGuardianError::PlanNotOffered);
                }
                if self.grant_is_unusable(&grant) {
                    return Err(ManifoldGuardianError::SeatGrantUnusable);
                }
                Some(grant.grant_nonce)
            }
            None => None,
        };
        if self.config.reject_quote {
            return Err(ManifoldGuardianError::Other(
                "test daemon rejects the selected payment federation".to_owned(),
            ));
        }
        if self.config.capacity_exhausted_quote {
            return Err(ManifoldGuardianError::CapacityExhausted);
        }
        let mut quote_nonce = [0; 32];
        quote_nonce[..8].copy_from_slice(&(call as u64).to_be_bytes());
        quote_nonce[8..16].copy_from_slice(&(self.index as u64).to_be_bytes());
        let configured_price_msats = if seat_grant.is_some() {
            0
        } else {
            self.price_msats()
        };
        let (price_msats, payment) = if configured_price_msats == 0 {
            assert!(
                request.payment_federation_id.is_none(),
                "a give-away quote is not asked for against a payment federation"
            );
            (0, None)
        } else {
            let price_msats =
                if *self.state.changed_quote_index.lock().expect("test lock") == Some(self.index) {
                    configured_price_msats + 1
                } else {
                    configured_price_msats
                };
            let federation_id = request
                .payment_federation_id
                .clone()
                .expect("paid test request");
            (
                price_msats,
                Some(PaymentTerms::MintV1 {
                    federation_id,
                    issuance: vec![LockedIssuanceRequest {
                        amount_msats: price_msats,
                        blind_nonce: vec![self.index as u8, call as u8, 42],
                    }],
                }),
            )
        };
        let signing_key = if self.config.invalid_quote_signature {
            manager_key(30)
        } else {
            self.manager_key
        };
        let mut request = request;
        if self
            .state
            .seat_grant_dropping_mgs
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            request.seat_grant = None;
        }
        let signed_quote = SignedResponse::create(
            &GetQuoteResponse {
                terms: QuoteTerms {
                    quote_nonce,
                    offer_epoch: OfferEpoch::from_bytes([0; 32]),
                    request,
                    price_msats,
                    payment,
                },
            },
            &signing_key,
        )?;
        let quote_id = signed_quote
            .verify(&signing_key.x_only_public_key().0)?
            .quote_id();
        self.state
            .quote_records
            .lock()
            .expect("test lock")
            .push(QuoteRecord {
                quote_id,
                payment_federation_id,
                fedimintd_version,
                federation_size,
                seat_grant,
            });
        Ok(signed_quote)
    }

    async fn create_seat(
        &self,
        request: SignedRequest<CreateSeatRequest>,
    ) -> FmResult<SignedResponse<CreateSeatResponse>> {
        let request = request.verify(Timestamp(test_now_secs()))?.into_inner();
        let quote = request
            .quote
            .verify(&self.manager_key.x_only_public_key().0)?;
        let quote_id = quote.quote_id();
        let seat_id = SeatId::from(quote_id);
        self.state.create_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(grant) = &quote.terms.request.seat_grant {
            let grant = grant
                .verify(&self.manager_key.x_only_public_key().0)
                .map_err(|_| ManifoldGuardianError::InvalidPayment)?
                .into_inner();
            if self.grant_is_unusable(&grant) {
                return Err(ManifoldGuardianError::SeatGrantUnusable);
            }
        }
        self.state
            .allocated_quotes
            .lock()
            .expect("test lock")
            .insert(quote_id);
        self.state
            .create_records
            .lock()
            .expect("test lock")
            .push(CreateRecord {
                signed_quote: request.quote.clone(),
                quote_id,
                seat_id: seat_id.clone(),
            });
        if self
            .state
            .failed_create_quotes
            .lock()
            .expect("test lock")
            .contains(&quote_id)
        {
            return Err(ManifoldGuardianError::Other(
                "injected CreateSeat failure".to_owned(),
            ));
        }
        if self
            .state
            .failed_create_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            return Err(ManifoldGuardianError::Other(
                "injected indexed CreateSeat failure".to_owned(),
            ));
        }
        if self
            .state
            .refused_create_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            return self.refused_response(quote_id, quote.terms.payment.is_some());
        }

        match self.config.create_behavior {
            CreateBehavior::HangFirst => {
                let should_hang = {
                    let mut hung = self.state.hung_quote.lock().expect("test lock");
                    if hung.is_none() {
                        *hung = Some(quote_id);
                        true
                    } else {
                        false
                    }
                };
                if should_hang {
                    self.state.create_started.notify_one();
                    return pending().await;
                }
            }
            CreateBehavior::RefuseFirstQuote => {
                let mut refused = self.state.refused_quote.lock().expect("test lock");
                let should_refuse = match *refused {
                    Some(refused_quote) => refused_quote == quote_id,
                    None => {
                        *refused = Some(quote_id);
                        true
                    }
                };
                if should_refuse {
                    return self.refused_response(quote_id, quote.terms.payment.is_some());
                }
            }
            CreateBehavior::Accept => {}
        }
        if self.state.block_accepts.load(Ordering::SeqCst) {
            while !self.state.release_accepts.load(Ordering::SeqCst) {
                let released = self.state.create_release.notified();
                if self.state.release_accepts.load(Ordering::SeqCst) {
                    break;
                }
                released.await;
            }
        }

        SignedResponse::create(
            &CreateSeatResponse {
                quote_id,
                outcome: CreateSeatOutcome::Accepted {
                    seat_id,
                    guardian_fee_account: guardian_fee_account(
                        32 + u8::try_from(self.index).expect("test index fits in u8"),
                    )
                    .try_into()
                    .expect("test guardian fee account is valid"),
                },
            },
            &self.manager_key,
        )
        .map_err(Into::into)
    }

    async fn get_dkg_code(
        &self,
        _request: SignedRequest<GetDkgCodeRequest>,
    ) -> FmResult<GetDkgCodeResponse> {
        self.state.dkg_code_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .state
            .unavailable_dkg_code_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            return Err(ManifoldGuardianError::SeatUnavailable);
        }
        Ok(GetDkgCodeResponse {
            guardian_code: GuardianCode(format!("guardiancode{}", self.index)),
        })
    }

    async fn start_dkg(
        &self,
        request: SignedRequest<StartDkgRequest>,
    ) -> FmResult<StartDkgResponse> {
        if let Some(left) = self
            .state
            .unavailable_starts
            .lock()
            .expect("test lock")
            .get_mut(&self.index)
            && *left > 0
        {
            *left -= 1;
            return Err(ManifoldGuardianError::SeatUnavailable);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("test clock follows Unix epoch")
            .as_secs();
        let request = request
            .verify(Timestamp(now))
            .expect("test FA request verifies")
            .into_inner();
        let own_code = GuardianCode(format!("guardiancode{}", self.index));
        if let Some(peer) = request
            .guardian_codes
            .iter()
            .position(|code| *code == own_code)
        {
            self.state
                .dkg_peers
                .lock()
                .expect("test lock")
                .insert(self.index, peer);
        }
        self.state
            .start_callbacks
            .lock()
            .expect("test lock")
            .push(request.completion_callback);
        if self.state.report_dkg_already_started.load(Ordering::SeqCst) {
            Err(ManifoldGuardianError::WrongState {
                status: ServiceStatus::DkgInProcess,
            })
        } else {
            Ok(StartDkgResponse)
        }
    }

    async fn decommission_seat(
        &self,
        _request: SignedRequest<
            fedi_decentralized_service_manifold_guardian::DecommissionSeatRequest,
        >,
    ) -> FmResult<fedi_decentralized_service_manifold_guardian::DecommissionSeatResponse> {
        Ok(
            fedi_decentralized_service_manifold_guardian::DecommissionSeatResponse {
                already_decommissioned: false,
            },
        )
    }

    async fn pull_seat(
        &self,
        request: SignedRequest<PullSeatRequest>,
    ) -> FmResult<PullSeatResponse> {
        let request = request.verify(Timestamp(test_now_secs()))?.into_inner();
        // Like the real MG, the first pull binds the seat to its move and
        // completion callback. A later pull must carry a grant for the same
        // move, signed at any time, and the same callback.
        let grant_move = |pull: &PullSeatRequest| {
            let mut grant = pull
                .grant
                .clone()
                .verify(Timestamp(test_now_secs()))
                .map(|grant| grant.into_inner());
            if let Ok(grant) = &mut grant {
                grant.ts = Timestamp(0);
            }
            grant.ok()
        };
        let another_move = self
            .state
            .pull_requests
            .lock()
            .expect("test lock")
            .iter()
            .any(|(index, earlier)| {
                *index == self.index
                    && earlier.seat_id == request.seat_id
                    && (earlier.completion_callback != request.completion_callback
                        || grant_move(earlier) != grant_move(&request))
            });
        if another_move {
            return Err(ManifoldGuardianError::SeatTransferGrantMismatch);
        }
        self.state
            .seat_statuses
            .lock()
            .expect("test lock")
            .insert(self.index, ServiceStatus::AwaitingTransfer);
        self.state
            .pull_requests
            .lock()
            .expect("test lock")
            .push((self.index, request));
        Ok(PullSeatResponse)
    }

    async fn transfer_seat(
        &self,
        _request: fedi_decentralized_service_manifold_guardian::TransferSeatCall,
    ) -> FmResult<fedi_decentralized_service_manifold_guardian::TransferSeatResponse> {
        unsupported_test_verb("TransferSeat")
    }

    async fn replace_seat_binding(
        &self,
        request: SignedRequest<ReplaceSeatBindingRequest>,
    ) -> FmResult<ReplaceSeatBindingResponse> {
        let request = request.verify(Timestamp(test_now_secs()))?.into_inner();
        if let Some(error) = self
            .state
            .meta_terminal_errors
            .lock()
            .expect("test lock")
            .get(&self.index)
            .cloned()
        {
            return Err(error);
        }
        let current = self
            .state
            .meta_consensus_raw
            .lock()
            .expect("test lock")
            .clone();
        let actual_base = MetaConsensusBase::from_consensus(current.as_deref().map(|value| {
            (
                self.state.meta_consensus_revision.load(Ordering::SeqCst),
                value,
            )
        }));
        if request.expected_base != actual_base {
            return Err(ManifoldGuardianError::MetaConsensusChanged);
        }
        self.state
            .binding_votes
            .lock()
            .expect("test lock")
            .insert(self.index, request.seat_binding.attestation);
        Ok(ReplaceSeatBindingResponse)
    }

    async fn remove_seat(
        &self,
        request: SignedRequest<RemoveSeatRequest>,
    ) -> FmResult<RemoveSeatResponse> {
        let request = request.verify(Timestamp(test_now_secs()))?.into_inner();
        self.state
            .removed_seats
            .lock()
            .expect("test lock")
            .push((self.index, request.seat_id));
        Ok(RemoveSeatResponse {
            already_removed: false,
        })
    }

    async fn restart_dkg(
        &self,
        _request: SignedRequest<RestartDkgRequest>,
    ) -> FmResult<RestartDkgResponse> {
        self.state.restart_calls.fetch_add(1, Ordering::SeqCst);
        Ok(RestartDkgResponse {
            status: ServiceStatus::DkgInProcess,
        })
    }

    async fn get_status(
        &self,
        _request: SignedRequest<GetStatusRequest>,
    ) -> FmResult<GetStatusResponse> {
        self.state.status_calls.fetch_add(1, Ordering::SeqCst);
        Ok(GetStatusResponse {
            status: self
                .state
                .seat_statuses
                .lock()
                .expect("test lock")
                .get(&self.index)
                .cloned()
                .unwrap_or(ServiceStatus::Running),
            detail: StatusDetail::None,
            seat_health: Some(SeatHealth::Healthy),
            min_fedi_fee_ppm: self.state.seat_fee_minimum(self.index),
        })
    }

    async fn get_invite_code(
        &self,
        _request: SignedRequest<GetInviteCodeRequest>,
    ) -> FmResult<GetInviteCodeResponse> {
        self.state.invite_calls.fetch_add(1, Ordering::SeqCst);
        let peer = self
            .state
            .dkg_peers
            .lock()
            .expect("test lock")
            .get(&self.index)
            .copied()
            .unwrap_or(self.index);
        let federation = u8::from(
            self.state.disagreeing_invite.load(Ordering::SeqCst)
                && self.index + 1 == usize::from(MIN_FEDERATION_SIZE),
        );
        Ok(GetInviteCodeResponse {
            invite_code: test_invite_for_peer(self.index, peer, federation),
        })
    }

    async fn get_peer_attestation(
        &self,
        _request: SignedRequest<GetPeerAttestationRequest>,
    ) -> FmResult<GetPeerAttestationResponse> {
        self.state.attestation_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(left) = self
            .state
            .unavailable_attestations
            .lock()
            .expect("test lock")
            .get_mut(&self.index)
            && *left > 0
        {
            *left -= 1;
            return Err(ManifoldGuardianError::SeatUnavailable);
        }
        let foreign = self.index == 0 && self.state.attest_foreign_peer.load(Ordering::SeqCst);
        let wrong_fee_account =
            self.index == 0 && self.state.attest_wrong_fee_account.load(Ordering::SeqCst);
        let call = self.state.attestation_calls.load(Ordering::SeqCst) as u64;
        let mut attestation = if foreign {
            foreign_peer_attestation()
        } else if let Some(peer) = self
            .state
            .attested_peer_overrides
            .lock()
            .expect("test lock")
            .get(&self.index)
            .copied()
        {
            test_attestation_for_peer(self.index, peer)
        } else if self.index < usize::from(MIN_FEDERATION_SIZE) {
            test_attestation(self.index)
        } else {
            test_attestation_for_peer(self.index, 0)
        };
        let fresh_timestamp = self
            .state
            .attest_with_fresh_timestamps
            .load(Ordering::SeqCst);
        if fresh_timestamp {
            attestation.attestation.issued_at = Timestamp(1_700_000_000 + call);
        }
        if wrong_fee_account {
            attestation.attestation.guardian_fee_account = guardian_fee_account(60);
        }
        if wrong_fee_account || fresh_timestamp {
            let message = nostr_sdk::secp256k1::Message::from_digest(
                attestation
                    .attestation
                    .digest()
                    .expect("statement canonicalizes"),
            );
            attestation.proof.signature = mg_keys(self.index).sign_schnorr(&message);
        }
        Ok(GetPeerAttestationResponse {
            mg_peer_attestation: attestation,
            seat_endpoint_proof: fedi_decentralized_domain::SeatEndpointProof {
                signature: vec![0; 64],
            },
        })
    }

    async fn get_fman_trust_material(
        &self,
        _request: GetMgTrustMaterialRequest,
    ) -> FmResult<GetMgTrustMaterialResponse> {
        self.state
            .trust_material_requests
            .lock()
            .expect("test lock")
            .push(self.index);
        let now = test_now_secs();
        let keys = mg_keys(
            self.state
                .trust_material_identity_overrides
                .lock()
                .expect("test lock")
                .get(&self.index)
                .copied()
                .unwrap_or(self.index),
        );
        let material = fedi_decentralized_domain::MgTrustMaterial {
            mg_pubkey: fedi_decentralized_domain::Pubkey(keys.public_key().to_string()),
            issued_at: Timestamp(now),
            expires_at: Some(Timestamp(now + 3600)),
            public_api_urls: vec![fedi_decentralized_domain::Url(format!(
                "iroh://{}",
                locator(self.index).endpoint_addr.id
            ))],
            holder_authorizations: vec![discovery::envelope(
                &discovery::holder_keys(),
                keys.public_key(),
            )],
        };
        let digest = material
            .digest()
            .expect("test trust material canonicalizes");
        let signing_keys = if self
            .state
            .corrupt_trust_material_signature
            .swap(false, Ordering::SeqCst)
        {
            mg_keys(self.index + 1)
        } else {
            keys
        };
        Ok(GetMgTrustMaterialResponse {
            version: fedi_decentralized_domain::ProtocolV1,
            proof: fedi_decentralized_domain::SchnorrSignatureProof {
                signature: signing_keys
                    .sign_schnorr(&nostr_sdk::secp256k1::Message::from_digest(digest)),
            },
            material,
        })
    }

    async fn set_meta_field(
        &self,
        request: SignedRequest<SetMetaFieldRequest>,
    ) -> FmResult<SetMetaFieldResponse> {
        let request = request.verify(Timestamp(test_now_secs()))?.into_inner();
        let request_count = {
            let mut bases = self.state.meta_request_bases.lock().expect("test lock");
            bases.push((self.index, request.expected_base));
            bases.len()
        };
        if request_count == self.state.meta_request_wave_size.load(Ordering::SeqCst) {
            self.state.meta_request_wave_complete.notify_waiters();
        }
        if self
            .state
            .hang_meta_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            return pending().await;
        }
        if self
            .state
            .block_meta_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            self.state.meta_call_blocked.notify_one();
            while !self.state.release_meta_calls.load(Ordering::SeqCst) {
                let released = self.state.meta_call_release.notified();
                if self.state.release_meta_calls.load(Ordering::SeqCst) {
                    break;
                }
                released.await;
            }
        }
        if let Some(error) = self
            .state
            .meta_terminal_errors
            .lock()
            .expect("test lock")
            .get(&self.index)
            .cloned()
        {
            return Err(error);
        }
        if *self.state.meta_value_refused_on.lock().expect("test lock")
            == Some(request.expected_base)
        {
            return Err(ManifoldGuardianError::MetaValueInvalid);
        }
        if self
            .state
            .stale_meta_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            return Err(ManifoldGuardianError::MetaConsensusChanged);
        }
        if self.state.enforce_meta_bases.load(Ordering::SeqCst) {
            let actual_base = MetaConsensusBase::from_consensus(
                self.state
                    .meta_consensus_raw
                    .lock()
                    .expect("test lock")
                    .as_deref()
                    .map(|value| {
                        (
                            self.state.meta_consensus_revision.load(Ordering::SeqCst),
                            value,
                        )
                    }),
            );
            if request.expected_base != actual_base {
                return Err(ManifoldGuardianError::MetaConsensusChanged);
            }
        }
        if request.key.0 == GUARDIAN_FEE_SEND_PPM_META_FIELD_KEY {
            let known = self.state.seat_fee_minimum(self.index);
            if known.is_some() && known != request.min_fedi_fee_ppm {
                return Err(ManifoldGuardianError::MetaValueInvalid);
            }
            self.state
                .voted_fee_minimums
                .lock()
                .expect("test lock")
                .insert(
                    self.index,
                    self.state.recorded_minimum_after(&request.value.0, known),
                );
        }
        self.state
            .meta_submissions
            .lock()
            .expect("test lock")
            .insert(self.index, (request.key.0, request.value.0));
        self.state.meta_submission_changed.notify_one();
        Ok(SetMetaFieldResponse)
    }

    async fn propose_formation_meta(
        &self,
        request: SignedRequest<ProposeFormationMetaRequest>,
    ) -> FmResult<ProposeFormationMetaResponse> {
        let request = request.verify(Timestamp(test_now_secs()))?.into_inner();
        self.state
            .meta_request_bases
            .lock()
            .expect("test lock")
            .push((self.index, request.expected_base));
        if self
            .state
            .hang_meta_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            return pending().await;
        }
        if self
            .state
            .block_meta_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            self.state.meta_call_blocked.notify_one();
            while !self.state.release_meta_calls.load(Ordering::SeqCst) {
                self.state.meta_call_release.notified().await;
            }
        }
        if let Some(error) = self
            .state
            .meta_terminal_errors
            .lock()
            .expect("test lock")
            .get(&self.index)
            .cloned()
        {
            return Err(error);
        }
        if self
            .state
            .stale_meta_indices
            .lock()
            .expect("test lock")
            .contains(&self.index)
        {
            return Err(ManifoldGuardianError::MetaConsensusChanged);
        }
        if self.state.enforce_meta_bases.load(Ordering::SeqCst) {
            let actual_base = MetaConsensusBase::from_consensus(
                self.state
                    .meta_consensus_raw
                    .lock()
                    .expect("test lock")
                    .as_deref()
                    .map(|value| {
                        (
                            self.state.meta_consensus_revision.load(Ordering::SeqCst),
                            value,
                        )
                    }),
            );
            if request.expected_base != actual_base {
                return Err(ManifoldGuardianError::MetaConsensusChanged);
            }
        }
        let guardian_verification_fee_account = self
            .state
            .formation_guardian_verification_fee_accounts
            .lock()
            .expect("test lock")
            .get(&self.index)
            .cloned()
            .unwrap_or_else(|| guardian_fee_account(31));
        let guardian_verification_fee_account =
            fedi_decentralized_service_manifold_guardian::GuardianFeeAccount::try_from(
                guardian_verification_fee_account,
            )
            .unwrap();
        if request.guardian_verification_fee_account != guardian_verification_fee_account {
            return Err(ManifoldGuardianError::GuardianVerificationFeeAccountMismatch);
        }
        let bindings = fedi_decentralized_domain::MgSeatBindings::new(
            request
                .seat_bindings
                .iter()
                .map(|binding| binding.attestation.clone()),
        )
        .map_err(|error| ManifoldGuardianError::Other(error.to_string()))?;
        let canonical_bindings = bindings
            .canonical_string()
            .map_err(|error| ManifoldGuardianError::Other(error.to_string()))?;
        let mut recipients = bindings
            .seat_bindings()
            .iter()
            .map(|binding| {
                GuardianFeeRecipient::new(
                    fedi_decentralized_service_manifold_guardian::GuardianFeeAccount::try_from(
                        binding.attestation.guardian_fee_account.clone(),
                    )
                    .expect("test attestation account is valid"),
                    GUARDIAN_GUARDIAN_FEE_WEIGHT,
                )
            })
            .collect::<Vec<_>>();
        recipients.push(GuardianFeeRecipient::new(
            request.fa_fee_account,
            FA_GUARDIAN_FEE_WEIGHT,
        ));
        recipients.push(GuardianFeeRecipient::new(
            guardian_verification_fee_account.clone(),
            GUARDIAN_VERIFICATION_FEE_WEIGHT,
        ));
        recipients.sort_by_key(|recipient| recipient.account.as_account().id());
        let recipients = canonical_guardian_fee_recipient_list(&recipients)
            .map_err(|error| ManifoldGuardianError::Other(error.to_string()))?;
        self.state
            .meta_submissions
            .lock()
            .expect("test lock")
            .insert(
                self.index,
                (
                    fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY.to_owned(),
                    canonical_bindings,
                ),
            );
        self.state
            .fee_submissions
            .lock()
            .expect("test lock")
            .insert(self.index, (request.send_ppm, recipients));
        self.state.meta_submission_changed.notify_one();
        Ok(ProposeFormationMetaResponse)
    }

    async fn register_gateway(
        &self,
        request: SignedRequest<RegisterGatewayRequest>,
    ) -> FmResult<RegisterGatewayResponse> {
        let request = request.verify(Timestamp(test_now_secs()))?.into_inner();
        self.state
            .gateway_registrations
            .lock()
            .expect("test lock")
            .push((self.index, request.gateway_api.to_string()));
        Ok(RegisterGatewayResponse { was_added: true })
    }

    async fn get_fedimint_stats(
        &self,
        request: SignedRequest<GetFedimintStatsRequest>,
    ) -> FmResult<GetFedimintStatsResponse> {
        request.verify(Timestamp(test_now_secs()))?;
        let stats = self
            .state
            .fedimint_stats
            .lock()
            .expect("test lock")
            .get(&self.index)
            .cloned()
            .ok_or_else(unsupported)?;
        Ok(GetFedimintStatsResponse { stats })
    }
}

fn unsupported() -> ManifoldGuardianError {
    ManifoldGuardianError::Other("test operation unavailable".to_owned())
}

/// The final config the test federation converges on.
///
/// Shared with the MG fake's attestations, so the peer set `fa-client`
/// derives from this config is exactly the one the attestations bind to.
fn test_federation_config() -> fedimint_core::config::ClientConfig {
    let mut config =
        fedi_decentralized_domain::test_support::test_config(usize::from(MIN_FEDERATION_SIZE));
    config.global.meta.insert(
        FEDERATION_NAME_META_FIELD_KEY.to_owned(),
        "Test Federation".to_owned(),
    );
    for (peer, endpoint) in &mut config.global.api_endpoints {
        let byte = u8::try_from(peer.to_usize() + 1).expect("small test peer");
        let api_pk = iroh_base_035::SecretKey::from_bytes(&[byte; 32]).public();
        endpoint.url = fedimint_core::util::SafeUrl::parse(&format!("iroh://{api_pk}"))
            .expect("test Iroh endpoint parses");
    }
    config
}

fn test_federation_seats() -> fedi_decentralized_domain::FederationSeats {
    fedi_decentralized_domain::federation_seats(&test_federation_config())
        .expect("fixture config derives seats")
}

/// The MG operating keys for one seat.
///
/// Signing goes through nostr's `secp256k1`, not this crate's: they are
/// different major versions, and `MgPeerAttestation::verify` uses nostr's.
fn mg_keys(index: usize) -> Keys {
    // Production derives the Nostr/attestation identity and the RPC
    // commitment key from distinct HKDF labels. Keep the fixture domains
    // distinct so identity/locator conflation cannot pass tests.
    let byte = u8::try_from(index + 80).expect("small test index");
    Keys::new(nostr_sdk::SecretKey::from_slice(&[byte; 32]).expect("valid test secret"))
}

/// A genuinely signed attestation binding seat `index` to its MG.
fn test_attestation(index: usize) -> fedi_decentralized_domain::MgPeerAttestation {
    test_attestation_for_peer(index, index)
}

/// A fresh replacement MG identity binding the peer row it takes over.
fn test_attestation_for_peer(
    operator_index: usize,
    peer_index: usize,
) -> fedi_decentralized_domain::MgPeerAttestation {
    let seats = test_federation_seats();
    let seat = &seats.seats()[peer_index];
    let keys = mg_keys(operator_index);
    let attestation = fedi_decentralized_domain::MgPeerAttestationStatement {
        mg_pubkey: fedi_decentralized_domain::Pubkey(keys.public_key().to_string()),
        federation_id: seats.federation_id().clone(),
        federation_config_hash: seats.federation_config_hash().clone(),
        peer_id: seat.peer_id.clone(),
        guardian_identity: seat.guardian_identity.clone(),
        guardian_fee_account: guardian_fee_account(
            u8::try_from(operator_index + 32).expect("test operator account fits"),
        ),
        issued_at: Timestamp(1_700_000_000),
    };
    let message = nostr_sdk::secp256k1::Message::from_digest(
        attestation.digest().expect("statement canonicalizes"),
    );

    fedi_decentralized_domain::MgPeerAttestation {
        version: fedi_decentralized_domain::ProtocolV1,
        attestation,
        proof: fedi_decentralized_domain::SchnorrSignatureProof {
            signature: keys.sign_schnorr(&message),
        },
    }
}

/// A validly signed attestation for a peer id outside the federation.
///
/// Structurally fine — distinct, canonical peer id — so it survives
/// `MgSeatBindings::new` and only fails when checked against the config.
fn foreign_peer_attestation() -> fedi_decentralized_domain::MgPeerAttestation {
    let seats = test_federation_seats();
    let keys = mg_keys(0);
    let attestation = fedi_decentralized_domain::MgPeerAttestationStatement {
        mg_pubkey: fedi_decentralized_domain::Pubkey(keys.public_key().to_string()),
        federation_id: seats.federation_id().clone(),
        federation_config_hash: seats.federation_config_hash().clone(),
        peer_id: fedi_decentralized_domain::PeerId("9".to_owned()),
        guardian_identity: seats.seats()[0].guardian_identity.clone(),
        guardian_fee_account: guardian_fee_account(32),
        issued_at: Timestamp(1_700_000_000),
    };
    let message = nostr_sdk::secp256k1::Message::from_digest(
        attestation.digest().expect("statement canonicalizes"),
    );

    fedi_decentralized_domain::MgPeerAttestation {
        version: fedi_decentralized_domain::ProtocolV1,
        attestation,
        proof: fedi_decentralized_domain::SchnorrSignatureProof {
            signature: keys.sign_schnorr(&message),
        },
    }
}

/// Consensus reader backed by what the MG fakes actually accepted.
///
/// It reports a directory only once a consensus threshold of seats hold
/// byte-identical bytes, mirroring the real rule that a meta value becomes
/// consensus only when threshold guardians submit the same value. A fake that
/// echoed back whatever was written would make the readback vacuous — the
/// exact failure the port's contract warns about.
#[derive(Clone)]
struct TestConsensusReader {
    guardian_reports: Arc<Mutex<Option<fedi_decentralized_domain::GuardianReports>>>,
    state: Arc<MgState>,
    config: fedimint_core::config::ClientConfig,
    failures: Arc<AtomicUsize>,
    /// Reads that still show the old metadata after enough votes were submitted.
    delayed_meta_reads: Arc<AtomicUsize>,
    /// Reads that still lack the formation directory after enough votes were
    /// submitted, as before the federation adopts them.
    delayed_formation_reads: Arc<AtomicUsize>,
    offline_peers: Arc<Mutex<BTreeSet<PeerId>>>,
    forced_value: Arc<Mutex<Option<String>>>,
    advance_meta_after_next_read: Arc<Mutex<Option<Vec<u8>>>>,
    reads_before_meta_advance: Arc<AtomicUsize>,
    revision_bump_after_next_read: Arc<AtomicU64>,
    /// Reads that never complete, consumed before any other behavior.
    stalled_reads: Arc<AtomicUsize>,
    /// How long every completing read takes.
    read_delay: Arc<Mutex<Duration>>,
    /// Every started consensus read.
    started_reads: Arc<AtomicUsize>,
    /// Report the config of a federation formed from BYO guardians.
    byo_guardians: Arc<AtomicBool>,
}

impl TestConsensusReader {
    fn new(state: Arc<MgState>) -> Self {
        Self {
            state,
            config: test_federation_config(),
            guardian_reports: Arc::new(Mutex::new(None)),
            failures: Arc::new(AtomicUsize::new(0)),
            delayed_meta_reads: Arc::new(AtomicUsize::new(0)),
            delayed_formation_reads: Arc::new(AtomicUsize::new(0)),
            offline_peers: Arc::new(Mutex::new(BTreeSet::new())),
            forced_value: Arc::new(Mutex::new(None)),
            advance_meta_after_next_read: Arc::new(Mutex::new(None)),
            reads_before_meta_advance: Arc::new(AtomicUsize::new(0)),
            revision_bump_after_next_read: Arc::new(AtomicU64::new(0)),
            stalled_reads: Arc::new(AtomicUsize::new(0)),
            read_delay: Arc::new(Mutex::new(Duration::ZERO)),
            started_reads: Arc::new(AtomicUsize::new(0)),
            byo_guardians: Arc::new(AtomicBool::new(false)),
        }
    }

    fn stall_next(&self, count: usize) {
        self.stalled_reads.store(count, Ordering::SeqCst);
    }

    fn delay_reads(&self, delay: Duration) {
        *self.read_delay.lock().expect("test lock") = delay;
    }

    fn check_invite(&self, invite: &InviteCode) -> Result<(), FederationConsensusError> {
        let peers = invite.0.parse::<FedimintInviteCode>().unwrap().peers();
        let offline = self.offline_peers.lock().expect("test lock");
        if peers.keys().all(|peer| offline.contains(peer)) {
            return Err(FederationConsensusError::new(
                "invite guardians are unreachable",
            ));
        }
        Ok(())
    }

    /// Report `value` as consensus regardless of what any seat accepted.
    fn force_value(&self, value: &str) {
        *self.forced_value.lock().expect("test lock") = Some(value.to_owned());
    }

    /// Fail the next `count` reads, as an unreachable federation would.
    fn fail_next(&self, count: usize) {
        self.failures.store(count, Ordering::SeqCst);
    }

    /// Return `initial` once, while atomically advancing what every fake
    /// guardian observes to `next` before the first submission wave arrives.
    fn change_base_after_next_read(&self, initial: Vec<u8>, next: Vec<u8>) {
        self.change_base_after_reads(initial, next, 1);
    }

    /// Return `initial` for `reads` reads, then advance what subsequent reads
    /// and every fake guardian observe to `next`.
    fn change_base_after_reads(&self, initial: Vec<u8>, next: Vec<u8>, reads: usize) {
        assert!(reads > 0);
        *self.state.meta_consensus_raw.lock().expect("test lock") = Some(initial);
        *self.advance_meta_after_next_read.lock().expect("test lock") = Some(next);
        self.reads_before_meta_advance
            .store(reads, Ordering::SeqCst);
        self.state.enforce_meta_bases.store(true, Ordering::SeqCst);
    }

    /// Return the current occurrence once, while advancing the revision every
    /// fake guardian observes by `bump` with the bytes unchanged — the state a
    /// concurrent do/undo pair adopted elsewhere leaves behind.
    fn bump_revision_after_next_read(&self, initial: Vec<u8>, bump: u64) {
        *self.state.meta_consensus_raw.lock().expect("test lock") = Some(initial);
        self.revision_bump_after_next_read
            .store(bump, Ordering::SeqCst);
        self.state.enforce_meta_bases.store(true, Ordering::SeqCst);
    }

    /// Adopt `next` as live consensus, bumping the revision exactly when the
    /// bytes change, as one real `change_consensus` promotion would (a value
    /// equal to current consensus is ignored upstream, not re-promoted).
    fn adopt(&self, next: Vec<u8>) {
        let mut raw = self.state.meta_consensus_raw.lock().expect("test lock");
        if raw.as_deref() == Some(next.as_slice()) {
            return;
        }
        if raw.is_some() {
            self.state
                .meta_consensus_revision
                .fetch_add(1, Ordering::SeqCst);
        }
        *raw = Some(next);
    }

    fn agreed_value(&self) -> Option<String> {
        if let Some(forced) = self.forced_value.lock().expect("test lock").clone() {
            return Some(forced);
        }
        let submissions = self.state.meta_submissions.lock().expect("test lock");
        let threshold = test_federation_seats().consensus_threshold() as usize;
        let mut counts: HashMap<(String, String), usize> = HashMap::new();
        for entry in submissions.values() {
            *counts.entry(entry.clone()).or_default() += 1;
        }
        counts
            .into_iter()
            .find(|((key, _), count)| {
                *count >= threshold
                    && key == fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY
            })
            .map(|((_, value), _)| value)
    }

    /// The field a threshold voted for, with the minimum Fedi fee those votes
    /// carry: guardians agree only on identical metadata.
    fn agreed_maintenance_field(&self) -> Option<(String, String, Option<String>)> {
        let submissions = self.state.meta_submissions.lock().expect("test lock");
        let threshold = test_federation_seats().consensus_threshold() as usize;
        let minimums = self.state.voted_fee_minimums.lock().expect("test lock");
        let mut counts: HashMap<(String, String, Option<String>), usize> = HashMap::new();
        for (index, (key, value)) in submissions.iter() {
            if key != fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY {
                let minimum = (key == GUARDIAN_FEE_SEND_PPM_META_FIELD_KEY)
                    .then(|| minimums.get(index).cloned().flatten())
                    .flatten();
                *counts
                    .entry((key.clone(), value.clone(), minimum))
                    .or_default() += 1;
            }
        }
        counts
            .into_iter()
            .find(|(_, count)| *count >= threshold)
            .map(|(field, _)| field)
    }

    fn agreed_binding_replacement(&self) -> Option<fedi_decentralized_domain::MgPeerAttestation> {
        let votes = self.state.binding_votes.lock().expect("test lock");
        let threshold = test_federation_seats().consensus_threshold() as usize;
        votes
            .values()
            .find(|vote| votes.values().filter(|other| other == vote).count() >= threshold)
            .cloned()
    }

    fn agreed_fee_policy(&self) -> Option<(u64, String)> {
        let submissions = self.state.fee_submissions.lock().expect("test lock");
        let threshold = test_federation_seats().consensus_threshold() as usize;
        let mut counts: HashMap<(u64, String), usize> = HashMap::new();
        for entry in submissions.values() {
            *counts.entry(entry.clone()).or_default() += 1;
        }
        counts
            .into_iter()
            .find(|(_, count)| *count >= threshold)
            .map(|(policy, _)| policy)
    }
}

impl FederationConsensusReader for TestConsensusReader {
    async fn read_guardian_reports(
        &self,
        invite: &InviteCode,
    ) -> Result<fedi_decentralized_domain::GuardianReports, FederationConsensusError> {
        self.check_invite(invite)?;
        self.guardian_reports
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| FederationConsensusError::new("no test reports"))
    }

    async fn read_consensus(
        &self,
        invite_code: &InviteCode,
    ) -> Result<FederationConsensusSnapshot, FederationConsensusError> {
        self.started_reads.fetch_add(1, Ordering::SeqCst);
        if self
            .stalled_reads
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            std::future::pending::<()>().await;
        }
        let delay = *self.read_delay.lock().expect("test lock");
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.check_invite(invite_code)?;
        if self
            .state
            .consensus_down_after_binding_votes
            .load(Ordering::SeqCst)
            && !self
                .state
                .binding_votes
                .lock()
                .expect("test lock")
                .is_empty()
        {
            return Err(FederationConsensusError::new("test federation unreachable"));
        }
        if self
            .failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(FederationConsensusError::new("test federation unreachable"));
        }
        let current = self
            .state
            .meta_consensus_raw
            .lock()
            .expect("test lock")
            .clone();
        let forced = self.forced_value.lock().expect("test lock").clone();
        let has_forced = forced.is_some();
        let mut meta_value = current.clone();
        if current.is_none()
            && let Some(value) = forced
        {
            let value = serde_json::to_vec(&serde_json::json!({
                fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY: value,
            }))
            .expect("test meta object serializes");
            self.adopt(value.clone());
            meta_value = Some(value);
        }
        if !has_forced
            && let Ok(fields) = current
                .as_deref()
                .map(serde_json::from_slice::<BTreeMap<String, serde_json::Value>>)
                .transpose()
        {
            let mut fields = fields.unwrap_or_default();
            let mut changed = false;
            if !fields.contains_key(fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY)
                && let (Some(value), Some((send_ppm, recipients))) =
                    (self.agreed_value(), self.agreed_fee_policy())
                && self
                    .delayed_formation_reads
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |reads| {
                        reads.checked_sub(1)
                    })
                    .is_err()
            {
                fields.insert(
                    fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY.to_owned(),
                    serde_json::Value::String(value),
                );
                fields.insert(
                    "fedi:guardian_fee_send_ppm".to_owned(),
                    serde_json::Value::String(send_ppm.to_string()),
                );
                fields.insert(
                    "fedi:guardian_fee_remittance_account".to_owned(),
                    serde_json::Value::String(recipients),
                );
                changed = true;
            }
            if changed {
                let value = serde_json::to_vec(&fields).expect("test metadata serializes");
                self.adopt(value.clone());
                meta_value = Some(value);
            }
        }
        if let Some((key, value, voted_minimum)) = self.agreed_maintenance_field()
            && self
                .delayed_meta_reads
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |reads| {
                    reads.checked_sub(1)
                })
                .is_err()
        {
            let mut fields = meta_value
                .as_deref()
                .map(serde_json::from_slice::<BTreeMap<String, serde_json::Value>>)
                .transpose()
                .expect("test metadata is valid JSON")
                .unwrap_or_default();
            if let Some(minimum) = voted_minimum {
                fields.insert(FEDI_MIN_FEE_META_FIELD_KEY.to_owned(), minimum.into());
            }
            fields.insert(key, serde_json::Value::String(value));
            let next = serde_json::to_vec(&fields).expect("test metadata serializes");
            self.adopt(next.clone());
            meta_value = Some(next);
        }
        if let Some(attestation) = self.agreed_binding_replacement()
            && let Some(current) = meta_value.clone()
        {
            let mut fields: BTreeMap<String, serde_json::Value> =
                serde_json::from_slice(&current).expect("test metadata is valid JSON");
            let field = |key: &str| match &fields[key] {
                serde_json::Value::String(value) => value.clone(),
                _ => panic!("test metadata field is a string"),
            };
            let fedi_decentralized_service_manifold_guardian::ReboundSeat {
                seat_bindings: directory,
                recipients,
            } = rebind_transferred_seat(
                &field(fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY),
                &field(GUARDIAN_FEE_RECIPIENTS_META_FIELD_KEY),
                &attestation,
            )
            .expect("test rebind applies");
            fields.insert(
                fedi_decentralized_domain::MG_SEAT_BINDINGS_META_FIELD_KEY.to_owned(),
                serde_json::Value::String(directory),
            );
            fields.insert(
                GUARDIAN_FEE_RECIPIENTS_META_FIELD_KEY.to_owned(),
                serde_json::Value::String(recipients),
            );
            let next = serde_json::to_vec(&fields).expect("test metadata serializes");
            self.adopt(next.clone());
            meta_value = Some(next);
        }
        // The returned occurrence pairs the bytes above with the revision as
        // of this read; the deferred advances below only affect what later
        // reads and enforcing guardians observe.
        let meta_revision = meta_value
            .is_some()
            .then(|| self.state.meta_consensus_revision.load(Ordering::SeqCst));
        if self.reads_before_meta_advance.fetch_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |reads| reads.checked_sub(1),
        ) == Ok(1)
        {
            if let Some(next) = self
                .advance_meta_after_next_read
                .lock()
                .expect("test lock")
                .take()
            {
                self.adopt(next);
            }
        }
        let bump = self.revision_bump_after_next_read.swap(0, Ordering::SeqCst);
        if bump > 0 {
            self.state
                .meta_consensus_revision
                .fetch_add(bump, Ordering::SeqCst);
        }

        let mut config = self.config.clone();
        if self.byo_guardians.load(Ordering::SeqCst) {
            let mut social = config.modules[&0].clone();
            social.kind = fedimint_core::core::ModuleKind::from_static_str("fedi-social");
            config.modules.insert(1, social);
        }
        Ok(FederationConsensusSnapshot {
            config,
            meta_value,
            meta_revision,
            network: fedi_decentralized_domain::BitcoinNetwork::Regtest,
        })
    }

    async fn read_lnv2_gateways(
        &self,
        invite_code: &InviteCode,
    ) -> Result<Vec<GatewayApiUrl>, FederationConsensusError> {
        self.check_invite(invite_code)?;
        self.state
            .gateway_registrations
            .lock()
            .expect("test lock")
            .iter()
            .map(|(_, url)| {
                GatewayApiUrl::try_from(url.as_str())
                    .map_err(|error| FederationConsensusError::new(error.to_string()))
            })
            .collect::<Result<BTreeSet<_>, _>>()
            .map(|urls| urls.into_iter().collect())
    }

    async fn read_fedimintd_versions(
        &self,
        invite_code: &InviteCode,
    ) -> Result<Vec<String>, FederationConsensusError> {
        self.check_invite(invite_code)?;
        if self
            .state
            .unreachable_version_invites
            .lock()
            .expect("test lock")
            .contains(&invite_code.0)
        {
            return Err(FederationConsensusError::new("test guardian unreachable"));
        }
        Ok(self
            .state
            .guardian_versions
            .lock()
            .expect("test lock")
            .clone()
            .unwrap_or_else(|| vec![fedimintd_version().to_string(); MIN_FEDERATION_SIZE.into()]))
    }
}

fn fedimintd_version() -> FedimintdVersion {
    FEDIMINTD_VERSION_0_1
        .parse()
        .expect("release version is valid")
}

fn fedimintd_version_range() -> FedimintdVersionRange {
    FedimintdVersionRange::one_core(fedimintd_version().core())
        .expect("test release can form a range")
}

fn version_range(version: &str) -> FedimintdVersionRange {
    FedimintdVersionRange::one_core(
        version
            .parse::<FedimintdVersion>()
            .expect("test version parses")
            .core(),
    )
    .expect("test release can form a range")
}

fn set_mg_version(state: &MgState, index: usize, version: &str) {
    state
        .fedimintd_version_overrides
        .lock()
        .expect("test lock")
        .insert(index, version.parse().expect("test version parses"));
}

fn test_guardian_url(index: usize) -> SafeUrl {
    SafeUrl::parse(&format!("https://guardian-{index}.example/")).expect("valid test URL")
}

/// A formed default federation delivers the f+1 = 3 lowest of its seven
/// peers, written out rather than computed so a wrong peer choice fails.
#[track_caller]
fn assert_formed_test_invite(invite: &InviteCode) {
    assert_eq!(MIN_FEDERATION_SIZE, 7);
    let invite = invite
        .0
        .parse::<FedimintInviteCode>()
        .expect("delivered invite parses");
    assert_eq!(
        invite.peers(),
        [0, 1, 2]
            .into_iter()
            .map(|peer: u16| (PeerId::from(peer), test_guardian_url(usize::from(peer))))
            .collect()
    );
    assert_eq!(
        invite.federation_id(),
        test_federation_config().calculate_federation_id()
    );
    assert_eq!(invite.api_secret(), None);
}

fn test_invite(index: usize) -> InviteCode {
    test_invite_for_federation(index, 0)
}

fn test_invite_for_federation(index: usize, federation: u8) -> InviteCode {
    test_invite_for_peer(index, index, federation)
}

/// The invite MG `index` serves for the federation peer it runs.
fn test_invite_for_peer(index: usize, peer: usize, federation: u8) -> InviteCode {
    InviteCode(
        FedimintInviteCode::new(
            test_guardian_url(index),
            PeerId::from(u16::try_from(peer).expect("test peer fits peer id")),
            if federation == 0 {
                test_federation_config().calculate_federation_id()
            } else {
                format!("{federation:064x}")
                    .parse()
                    .expect("valid test federation id")
            },
            None,
        )
        .to_string(),
    )
}

fn payment_federation_id() -> FederationId {
    let invite = PAYMENT_INVITE
        .parse::<fedimint_core::invite_code::InviteCode>()
        .expect("valid test payment invite");
    FederationId(invite.federation_id().to_string())
}

fn setup_payment_keys() -> Keys {
    Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
        .expect("fixed test setup-payment key is valid")
}

/// A setup-payment policy over `invites` that lets MGs start guardian
/// transfers.
fn setup_payment_event(created_at: u64, invites: &[&str]) -> Event {
    setup_payment_raw_event(
        created_at,
        serde_json::json!({
            "version": 1,
            "fman_version": "0.1.0",
            "federations": invites,
            "telemetry_registration_url":
                "https://push.fedi.example/v1/telemetry/registrations",
            "guardian_transfer_v2": true,
        })
        .to_string(),
    )
}

fn setup_payment_event_with_min_fee_ppm(
    created_at: u64,
    invites: &[&str],
    min_fee_ppm: u64,
) -> Event {
    setup_payment_raw_event(
        created_at,
        serde_json::json!({
            "version": 1,
            "fman_version": "0.1.0",
            "federations": invites,
            "telemetry_registration_url":
                "https://push.fedi.example/v1/telemetry/registrations",
            "min_fee_ppm": min_fee_ppm,
        })
        .to_string(),
    )
}

fn setup_payment_raw_event(created_at: u64, content: impl Into<String>) -> Event {
    EventBuilder::new(Kind::Custom(SETUP_PAYMENT_FEDERATIONS_EVENT_KIND), content)
        .tag(Tag::identifier(SETUP_PAYMENT_FEDERATIONS_D_TAG))
        .custom_created_at(nostr_sdk::Timestamp::from_secs(created_at))
        .sign_with_keys(&setup_payment_keys())
        .expect("test setup-payment event signs")
}

fn second_payment_invite() -> String {
    FedimintInviteCode::new(
        SafeUrl::parse("https://second-payment.example/").expect("test URL is valid"),
        PeerId::from(0),
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            .parse()
            .expect("test federation ID is valid"),
        None,
    )
    .to_string()
}

fn manager_key(index: usize) -> Keypair {
    let byte = u8::try_from(index + 20).expect("small test index");
    Keypair::from_secret_key(
        SECP256K1,
        &SecretKey::from_byte_array(&[byte; 32]).expect("valid test secret"),
    )
}

fn locator(index: usize) -> Locator {
    let byte = u8::try_from(index + 40).expect("small test index");
    Locator::new(
        EndpointAddr::new(IrohSecretKey::from_bytes(&[byte; 32]).public()),
        manager_key(index).x_only_public_key().0,
    )
}

fn locators() -> Vec<Locator> {
    (0..usize::from(MIN_FEDERATION_SIZE)).map(locator).collect()
}

fn selection_approval(max_total_msats: u64) -> MgSelectionApproval {
    MgSelectionApproval {
        request: MgSelectionRequest::new(
            FederationSize(MIN_FEDERATION_SIZE),
            fedimintd_version_range(),
            PlanPreference::InfiniteBestEffort,
        )
        .expect("valid test selection request"),
        fedimintd_dkg_version: fedimintd_version().dkg_version(),
        verifier_provenance: test_peer_badge_verifier().provenance(),
        seats: locators()
            .into_iter()
            .enumerate()
            .map(|(index, locator)| crate::selection::ApprovedMgSeat {
                mg_id: test_mg_id(index),
                holder: test_mg_id(index),
                locator,
            })
            .collect(),
        advertised_total_msats: 1,
        max_total_msats,
        valid_until: Timestamp(test_now_secs() + 120),
    }
}

fn compatible_selection_approval(max_total_msats: u64) -> MgSelectionApproval {
    let mut approval = selection_approval(max_total_msats);
    approval.request = MgSelectionRequest::new(
        FederationSize(MIN_FEDERATION_SIZE),
        FedimintdVersionRange::new(
            "0.12.0".parse().expect("range minimum parses"),
            "0.12.3".parse().expect("range maximum parses"),
        )
        .expect("test range is ordered"),
        PlanPreference::InfiniteBestEffort,
    )
    .expect("valid test selection request");
    approval
}

impl TestClient {
    /// Create through one seat at each locator, as if a fresh preview had
    /// selected them. A priced MG is paid from the test payment federation
    /// when this FA can pay.
    async fn create_at(
        &self,
        intent: FormationIntent,
        locators: Vec<Locator>,
        options: FormationRunOptions,
    ) -> FaResult<()> {
        self.create_at_with(intent, locators, None, options).await
    }

    async fn create_at_with_callback(
        &self,
        intent: FormationIntent,
        locators: Vec<Locator>,
        completion_callback: DkgCompletionCallback,
        options: FormationRunOptions,
    ) -> FaResult<()> {
        self.create_at_with(intent, locators, Some(completion_callback), options)
            .await
    }

    async fn create_at_with(
        &self,
        intent: FormationIntent,
        locators: Vec<Locator>,
        completion_callback: Option<DkgCompletionCallback>,
        options: FormationRunOptions,
    ) -> FaResult<()> {
        let payer = (self.inner.ports.mg_connector.config.price_msats > 0
            && self.inner.setup_payment_publisher.is_some())
        .then(payment_federation_id);
        let approval = approval_at(&intent, locators);
        self.create_from_selection(intent, approval, payer, completion_callback, options)
            .await
    }
}

/// An approval for one seat at each locator. Each MG id is the test MG id of
/// the locator's index, and a missing cap approves any total.
fn approval_at(intent: &FormationIntent, locators: Vec<Locator>) -> MgSelectionApproval {
    let minimum = intent.fedimintd_versions().minimum();
    MgSelectionApproval {
        request: MgSelectionRequest::new(
            intent.federation_size(),
            intent.fedimintd_versions().clone(),
            intent.plan(),
        )
        .expect("valid test selection request"),
        fedimintd_dkg_version: format!("{minimum}+fedi")
            .parse::<FedimintdVersion>()
            .expect("a release with the Fedi vendor is valid SemVer")
            .dkg_version(),
        verifier_provenance: test_peer_badge_verifier().provenance(),
        seats: locators
            .into_iter()
            .map(|seat_locator| {
                let index = (0..64)
                    .find(|index| locator(*index) == seat_locator)
                    .expect("test locators come from locator()");
                crate::selection::ApprovedMgSeat {
                    mg_id: test_mg_id(index),
                    holder: test_mg_id(index),
                    locator: seat_locator,
                }
            })
            .collect(),
        advertised_total_msats: 1,
        max_total_msats: intent.max_total_msats().unwrap_or(u64::MAX),
        valid_until: Timestamp(test_now_secs() + 120),
    }
}

fn intent() -> FormationIntent {
    FormationIntent::new(
        Some(FederationName("Test Federation".to_owned())),
        FederationSize(MIN_FEDERATION_SIZE),
        PlanPreference::InfiniteBestEffort,
        fedimintd_version_range(),
    )
    .unwrap()
}

#[test]
fn serialized_intent_rejects_unknown_fields() {
    let error = serde_json::from_value::<FormationIntent>(serde_json::json!({
        "federation_name": null,
        "federation_size": 7,
        "plan": "infinite_best_effort",
        "fedimintd_versions": {"minimum":{"major":0,"minor":11,"patch":1},"maximum_exclusive":{"major":0,"minor":11,"patch":2}},
        "unknown_field": 100,
    }))
    .unwrap_err();

    assert!(error.to_string().contains("unknown field `unknown_field`"));
}

#[test]
fn serialized_intent_rejects_the_retired_formation_time_fee_field() {
    // The rate is compiled at formation rather than consumer intent: a payload still carrying
    // the retired formation-time rate is refused by the strict schema rather
    // than silently ignored.
    let error = serde_json::from_value::<FormationIntent>(serde_json::json!({
        "federation_name": null,
        "federation_size": 7,
        "guardian_fee_ppm": 0,
        "plan": "infinite_best_effort",
        "fedimintd_versions": {"minimum":{"major":0,"minor":11,"patch":1},"maximum_exclusive":{"major":0,"minor":11,"patch":2}},
    }))
    .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("unknown field `guardian_fee_ppm`")
    );
}

#[test]
fn serialized_intent_rejects_invalid_product_values() {
    let valid = intent();
    assert_eq!(
        serde_json::from_value::<FormationIntent>(serde_json::to_value(&valid).unwrap()).unwrap(),
        valid
    );

    for invalid_fields in [
        serde_json::json!({"federation_name": null, "federation_size": 6}),
        serde_json::json!({"federation_name": "   ", "federation_size": 7}),
    ] {
        let mut value = invalid_fields;
        let object = value.as_object_mut().unwrap();
        object.insert(
            "plan".to_owned(),
            serde_json::json!("friends_with_benefits"),
        );
        object.insert(
            "fedimintd_versions".to_owned(),
            serde_json::json!({"minimum":{"major":0,"minor":11,"patch":1},"maximum_exclusive":{"major":0,"minor":11,"patch":2}}),
        );
        assert!(serde_json::from_value::<FormationIntent>(value).is_err());
    }
}

#[test]
fn exact_payment_preflight_rejects_duplicate_semantic_quote_ids() {
    let resolved = resolved_intent();
    let signed = signed_quote(0, &resolved, [33; 32]);
    let manager = manager_key(0).x_only_public_key().0;
    let first = signed.verify(&manager).unwrap();
    let second = signed.verify(&manager).unwrap();
    let quote_id = first.quote_id();
    let payer = payment_federation_id();
    let requirements = PaymentRequirements {
        authorization_id: PaymentAuthorizationId::from_digest([44; 32]),
        total_msats: PAYMENT_AMOUNT_MSATS * 2,
        max_total_msats: Some(1_000),
        seats: vec![
            SeatPaymentRequirement {
                index: 0,
                mg_id: test_mg_id(0),
                quote_id,
                payment_federation_id: payer.clone(),
                amount_msats: PAYMENT_AMOUNT_MSATS,
            },
            SeatPaymentRequirement {
                index: 1,
                mg_id: test_mg_id(1),
                quote_id,
                payment_federation_id: payer,
                amount_msats: PAYMENT_AMOUNT_MSATS,
            },
        ],
    };
    let quotes = vec![first, second];

    let error = match crate::ExactPaymentPreflight::new(&requirements, &quotes) {
        Err(error) => error,
        Ok(_) => panic!("duplicate semantic quote ids were accepted"),
    };
    assert!(matches!(
        error,
        FaError::Storage(message) if message.contains("duplicate semantic quote ids")
    ));
}

#[test]
fn opaque_payment_bindings_reject_noncanonical_deserialization() {
    let authorization = PaymentAuthorizationId::from_digest([1; 32]);
    let reservation = PaymentReservationId::from_digest([2; 32]);
    let replacement = GuardianReplacementId::from_digest([3; 32]);
    assert_eq!(
        serde_json::from_value::<PaymentAuthorizationId>(
            serde_json::to_value(&authorization).unwrap()
        )
        .unwrap(),
        authorization,
    );
    assert_eq!(
        serde_json::from_value::<PaymentReservationId>(serde_json::to_value(&reservation).unwrap())
            .unwrap(),
        reservation,
    );
    assert_eq!(
        serde_json::from_value::<GuardianReplacementId>(
            serde_json::to_value(&replacement).unwrap()
        )
        .unwrap(),
        replacement,
    );
    for invalid in ["arbitrary".to_owned(), "AA".repeat(32), "0".repeat(63)] {
        assert!(
            serde_json::from_value::<PaymentAuthorizationId>(serde_json::json!(&invalid)).is_err()
        );
        assert!(
            serde_json::from_value::<PaymentReservationId>(serde_json::json!(&invalid)).is_err()
        );
        assert!(
            serde_json::from_value::<GuardianReplacementId>(serde_json::json!(&invalid)).is_err()
        );
    }
}

#[test]
fn formation_intent_accepts_product_size_boundaries_only() {
    for size in [MIN_FEDERATION_SIZE, MAX_FEDERATION_SIZE_EXCLUSIVE - 1] {
        assert!(
            FormationIntent::new(
                None,
                FederationSize(size),
                PlanPreference::InfiniteBestEffort,
                fedimintd_version_range(),
            )
            .is_ok()
        );
    }
    for size in [MIN_FEDERATION_SIZE - 1, MAX_FEDERATION_SIZE_EXCLUSIVE] {
        assert!(
            FormationIntent::new(
                None,
                FederationSize(size),
                PlanPreference::InfiniteBestEffort,
                fedimintd_version_range(),
            )
            .is_err()
        );
    }
}

fn resolved_intent() -> ResolvedFormationIntent {
    intent()
        .resolve_for_dkg(
            FederationName("Fallback Name".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .expect("valid test intent")
}

fn resolved_intent_with_size(federation_size: FederationSize) -> ResolvedFormationIntent {
    let mut intent = resolved_intent();
    intent.federation_size = federation_size;
    intent
}

fn test_mg_id(index: usize) -> nostr_sdk::PublicKey {
    mg_keys(index).public_key()
}

fn selected_initial_seat(index: u16, valid_until: u64) -> crate::db::InitialSeat {
    crate::db::InitialSeat::new(
        usize::from(index),
        locator(usize::from(index)),
        crate::db::MgAdmission::fresh_peer_badge(
            test_mg_id(usize::from(index)),
            test_mg_id(usize::from(index)),
            test_peer_badge_verifier().provenance().into(),
            Timestamp(valid_until),
        ),
    )
}

fn signed_quote(
    manager_index: usize,
    intent: &ResolvedFormationIntent,
    quote_nonce: [u8; 32],
) -> SignedResponse<GetQuoteResponse> {
    signed_quote_at_price(manager_index, intent, quote_nonce, PAYMENT_AMOUNT_MSATS)
}

fn signed_quote_at_price(
    manager_index: usize,
    intent: &ResolvedFormationIntent,
    quote_nonce: [u8; 32],
    payment_amount_msats: u64,
) -> SignedResponse<GetQuoteResponse> {
    let (plan, price_msats, payment_federation_id, payment) = {
        let federation_id = payment_federation_id();
        (
            Plan::InfiniteBestEffort {
                price_msats: payment_amount_msats,
            },
            payment_amount_msats,
            Some(federation_id.clone()),
            Some(PaymentTerms::MintV1 {
                federation_id,
                issuance: vec![LockedIssuanceRequest {
                    amount_msats: payment_amount_msats,
                    blind_nonce: vec![manager_index as u8, 31, 32],
                }],
            }),
        )
    };
    SignedResponse::create(
        &GetQuoteResponse {
            terms: QuoteTerms {
                quote_nonce,
                offer_epoch: OfferEpoch::from_bytes([0; 32]),
                request: GetQuoteRequest {
                    fa_id: TestIdentity::fa_id(),
                    fedimintd_version: fedimintd_version(),
                    federation_size: intent.federation_size,
                    plan,
                    payment_federation_id,
                    refund_issuance: payment.as_ref().map(|_| RefundIssuance::MintV1 {
                        refund_nonce: [9; 32],
                        issuance: vec![LockedIssuanceRequest {
                            amount_msats: payment_amount_msats,
                            blind_nonce: vec![4, 5, 6],
                        }],
                    }),
                    seat_grant: None,
                },
                price_msats,
                payment,
            },
        },
        &manager_key(manager_index),
    )
    .expect("valid signed test quote")
}

fn signed_free_quote(
    manager_index: usize,
    intent: &ResolvedFormationIntent,
    quote_nonce: [u8; 32],
) -> SignedResponse<GetQuoteResponse> {
    SignedResponse::create(
        &GetQuoteResponse {
            terms: QuoteTerms {
                quote_nonce,
                offer_epoch: OfferEpoch::from_bytes([0; 32]),
                request: GetQuoteRequest {
                    fa_id: TestIdentity::fa_id(),
                    fedimintd_version: fedimintd_version(),
                    federation_size: intent.federation_size,
                    plan: Plan::InfiniteBestEffort { price_msats: 0 },
                    payment_federation_id: None,
                    refund_issuance: None,
                    seat_grant: None,
                },
                price_msats: 0,
                payment: None,
            },
        },
        &manager_key(manager_index),
    )
    .expect("valid signed free test quote")
}

fn test_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("test clock after Unix epoch")
        .as_secs()
}

fn stored_liquidity_operation(marker: u64) -> crate::liquidity::StoredLiquidityOperation {
    use fedi_decentralized_domain::{
        BitcoinNetwork, FederationId as DomainFederationId, FederationName, HashBytes,
        InviteCode as DomainInviteCode,
    };
    use fedi_decentralized_service_liquidity_manager::{
        FederationLiquidityDetails, LiquidityAmountBounds, Pubkey, Sats,
        Timestamp as FlipTimestamp, Url, request_liquidity_details_hash,
    };

    let commitment =
        fedi_decentralized_service_liquidity_manager::RequestLiquidityDetailsCommitmentV1 {
            version:
                fedi_decentralized_service_liquidity_manager::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
            requester_pubkey: Pubkey(format!("requester-{marker}")),
            provider_pubkey: Pubkey("provider".to_owned()),
            network: BitcoinNetwork::Regtest,
            amounts: LiquidityAmountBounds {
                gateway_min_amount: Sats(marker),
                gateway_max_amount: None,
                stability_min_amount: Sats(0),
                stability_max_amount: None,
            },
            federation_details: FederationLiquidityDetails {
                invite_code: DomainInviteCode(format!("invite-{marker}")),
                federation_id: DomainFederationId(format!("federation-{marker}")),
                federation_name: FederationName(format!("Federation {marker}")),
                federation_config_hash: HashBytes(vec![marker as u8; 32]),
                fleet_seat_hints: Vec::new(),
                revocation_locations: Vec::new(),
            },
            expires_at: FlipTimestamp(test_now_secs() + 3_600),
        };
    let details_payload_hash = request_liquidity_details_hash(&commitment).expect("hash intent");
    crate::liquidity::StoredLiquidityOperation {
        schema_version: 3,
        operation_id: LiquidityOperationId(hex::encode(details_payload_hash.0)),
        formation_id: FormationId(format!("formation-{marker}")),
        commitment,
        endpoint_hint: Some(Url("iroh://provider".to_owned())),
        details_payload_hash,
        response: None,
        status: None,
        verified_gateway_api: None,
        expired_without_acceptance: false,
    }
}

#[derive(Clone, Copy)]
struct TestLiquidityVerifier;

/// Models a fresh issuer revocation after evidence was cached.
struct RevokedLiquidityMg;

impl TestLiquidityBadgeVerifier for RevokedLiquidityMg {
    async fn verify_subject_for_test(
        &self,
        envelope: &fedi_decentralized_domain::HolderAuthorizationEnvelope,
    ) -> Result<PublicKey, fedi_decentralized_peer_badge_verifier::PeerBadgeVerificationError> {
        let subject = envelope.holder_authorization.authorization.subject_pubkey.0;
        if subject == test_mg_id(0) {
            Err(fedi_decentralized_peer_badge_verifier::PeerBadgeVerificationError::CredentialRevoked)
        } else {
            Ok(subject)
        }
    }
}

impl TestLiquidityBadgeVerifier for TestLiquidityVerifier {
    async fn verify_subject_for_test(
        &self,
        envelope: &fedi_decentralized_domain::HolderAuthorizationEnvelope,
    ) -> Result<PublicKey, fedi_decentralized_peer_badge_verifier::PeerBadgeVerificationError> {
        Ok(envelope.holder_authorization.authorization.subject_pubkey.0)
    }
}

fn liquidity_provider_keys() -> Keys {
    Keys::parse("0000000000000000000000000000000000000000000000000000000000000032")
        .expect("fixed provider key")
}

fn other_liquidity_provider_keys() -> Keys {
    Keys::parse("0000000000000000000000000000000000000000000000000000000000000033")
        .expect("fixed alternate provider key")
}

fn liquidity_provider_endpoint() -> EndpointAddr {
    EndpointAddr::new(IrohSecretKey::from_bytes(&[77; 32]).public())
}

fn sign_liquidity_payload<T: serde::Serialize>(
    domain: liquidity_api::PublicRpcPayloadDomain,
    payload: T,
    keys: &Keys,
) -> liquidity_api::Signed<T> {
    let hash = liquidity_api::public_rpc_payload_hash(domain, &payload)
        .expect("test provider payload hashes");
    liquidity_api::Signed {
        payload,
        proof: liquidity_api::PayloadProof {
            signature: liquidity_api::Signature(
                keys.sign_schnorr(&nostr_sdk::secp256k1::Message::from_digest(hash.0))
                    .serialize()
                    .to_vec(),
            ),
        },
    }
}

fn liquidity_provider_event() -> Event {
    use fedi_decentralized_nostr::flip::{
        FLIP_PROVIDER_ADVERTISEMENT_D_TAG, FLIP_PROVIDER_ADVERTISEMENT_EVENT_KIND,
        FLIP_PROVIDER_ADVERTISEMENT_HASHTAG,
    };

    let keys = liquidity_provider_keys();
    let now = test_now_secs();
    let endpoint = liquidity_provider_endpoint();
    let alpn =
        String::from_utf8_lossy(liquidity_api::PUBLIC_LIQUIDITY_API_ALPN).replace('/', "%2F");
    let payload = liquidity_api::LiquidityProviderAdvertisement {
        version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
        provider_pubkey: liquidity_api::Pubkey(keys.public_key().to_string()),
        issued_at: liquidity_api::Timestamp(now - 60),
        expires_at: liquidity_api::Timestamp(now + 3_600),
        supported_sources: vec![
            liquidity_api::SourceType::Gateway,
            liquidity_api::SourceType::StabilityPool,
        ],
        holder_authorizations: vec![discovery::envelope(
            &discovery::holder_keys(),
            keys.public_key(),
        )],
        policy: liquidity_api::ProviderPolicy {
            accepted_attester_policies: Vec::new(),
            supported_networks: vec![fedi_decentralized_domain::BitcoinNetwork::Regtest],
        },
        display: None,
        api_endpoints: vec![liquidity_api::Url(format!(
            "iroh://{}?alpn={alpn}",
            endpoint.id
        ))],
        api_versions: vec![liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION],
        relay_hints: Vec::new(),
    };
    let hash = liquidity_api::advertisement_hash(&payload).expect("advertisement hashes");
    let signed = liquidity_api::Signed {
        payload,
        proof: liquidity_api::PayloadProof {
            signature: liquidity_api::Signature(
                keys.sign_schnorr(&nostr_sdk::secp256k1::Message::from_digest(hash.0))
                    .serialize()
                    .to_vec(),
            ),
        },
    };
    EventBuilder::new(
        Kind::Custom(FLIP_PROVIDER_ADVERTISEMENT_EVENT_KIND),
        serde_json::to_string(&signed).expect("advertisement serializes"),
    )
    .tag(Tag::identifier(FLIP_PROVIDER_ADVERTISEMENT_D_TAG))
    .tag(Tag::hashtag(FLIP_PROVIDER_ADVERTISEMENT_HASHTAG))
    .custom_created_at(nostr_sdk::Timestamp::from_secs(now - 30))
    .sign_with_keys(&keys)
    .expect("advertisement event signs")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LiquidityResponseFault {
    InvalidSignature,
    WrongHash,
    WrongItemSet,
    BelowMinimum,
    AboveMaximum,
    Rejected(liquidity_api::PublicRejectionCode),
}

struct TestLiquidityProviderState {
    store: db::FaStore,
    calls: Mutex<Vec<&'static str>>,
    requests: Mutex<Vec<liquidity_api::Signed<liquidity_api::RequestLiquidityRequest>>>,
    allocations: Mutex<HashMap<liquidity_api::Sha256Digest, liquidity_api::AllocationStatus>>,
    lose_first_ack: AtomicBool,
    fail_first_before_allocation: AtomicBool,
    fail_next_connect: AtomicBool,
    response_fault: Mutex<Option<LiquidityResponseFault>>,
    status_error: Mutex<Option<liquidity_api::ServiceErrorCode>>,
}

impl TestLiquidityProviderState {
    fn new(store: db::FaStore) -> Arc<Self> {
        Arc::new(Self {
            store,
            calls: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            allocations: Mutex::new(HashMap::new()),
            lose_first_ack: AtomicBool::new(false),
            fail_first_before_allocation: AtomicBool::new(false),
            fail_next_connect: AtomicBool::new(false),
            response_fault: Mutex::new(None),
            status_error: Mutex::new(None),
        })
    }
}

#[derive(Clone)]
struct TestLiquidityProvider(Arc<TestLiquidityProviderState>);

fn allocation_items(
    amounts: &liquidity_api::LiquidityAmountBounds,
) -> Vec<liquidity_api::AllocationItemStatus> {
    let now = liquidity_api::Timestamp(test_now_secs());
    let mut items = Vec::new();
    if amounts.gateway_min_amount.0 > 0 {
        items.push(liquidity_api::AllocationItemStatus {
            target: liquidity_api::AllocationItemTarget::Gateway {
                item_id: liquidity_api::ItemId("gateway-item".to_owned()),
                gateway_id: liquidity_api::GatewayId("gateway".to_owned()),
                gateway_name: liquidity_api::GatewayName("Fedi Gateway".to_owned()),
                amount: amounts.gateway_min_amount,
            },
            status: liquidity_api::ItemAllocationStatus::Pending,
            fulfilled_amount: None,
            completion_evidence: None,
            failure: None,
            updated_at: now,
        });
    }
    if amounts.stability_min_amount.0 > 0 {
        items.push(liquidity_api::AllocationItemStatus {
            target: liquidity_api::AllocationItemTarget::StabilityPool {
                item_id: liquidity_api::ItemId("stability-item".to_owned()),
                amount: amounts.stability_min_amount,
            },
            status: liquidity_api::ItemAllocationStatus::Pending,
            fulfilled_amount: None,
            completion_evidence: None,
            failure: None,
            updated_at: now,
        });
    }
    items
}

fn complete_gateway_allocation(
    allocation: &mut liquidity_api::AllocationStatus,
    gateway_api: GatewayApiUrl,
) {
    let item = allocation
        .item_statuses
        .iter_mut()
        .find(|item| {
            matches!(
                &item.target,
                liquidity_api::AllocationItemTarget::Gateway { .. }
            )
        })
        .expect("gateway item");
    let (gateway_id, amount) = match &item.target {
        liquidity_api::AllocationItemTarget::Gateway {
            gateway_id, amount, ..
        } => (gateway_id.clone(), *amount),
        _ => unreachable!("selected a gateway item"),
    };
    item.status = liquidity_api::ItemAllocationStatus::Completed;
    item.fulfilled_amount = Some(amount);
    item.completion_evidence = Some(liquidity_api::CompletionEvidence::Gateway(
        liquidity_api::GatewayCompletionEvidence {
            gateway_id,
            gateway_api,
            fulfilled_amount: amount,
            observed_gateway_balance: amount,
            observed_at: liquidity_api::Timestamp(test_now_secs()),
            withdrawal_txid: Some("txid".to_owned()),
            wallet_operation_id: None,
        },
    ));
}

impl liquidity_api::PublicLiquidityApi for TestLiquidityProvider {
    async fn get_provider_info(
        &self,
        _request: liquidity_api::Signed<liquidity_api::GetProviderInfoRequest>,
    ) -> liquidity_api::ServiceResult<liquidity_api::Signed<liquidity_api::GetProviderInfoResponse>>
    {
        Err(liquidity_api::ServiceError::with_code(
            liquidity_api::ServiceErrorCode::NotFound,
            "test provider info unavailable",
        ))
    }

    async fn request_liquidity(
        &self,
        request: liquidity_api::Signed<liquidity_api::RequestLiquidityRequest>,
    ) -> liquidity_api::ServiceResult<liquidity_api::Signed<liquidity_api::RequestLiquidityResponse>>
    {
        self.0.calls.lock().expect("test lock").push("request");
        let operation_id =
            LiquidityOperationId(hex::encode(request.payload.details_payload_hash.0));
        self.0
            .store
            .load_liquidity_operation(&operation_id)
            .await
            .expect("FA persisted the exact operation before provider mutation");
        self.0
            .requests
            .lock()
            .expect("test lock")
            .push(request.clone());
        if self
            .0
            .fail_first_before_allocation
            .swap(false, Ordering::SeqCst)
        {
            return Err(liquidity_api::ServiceError::with_code(
                liquidity_api::ServiceErrorCode::Unavailable,
                "injected pre-accept failure",
            ));
        }

        let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
        let fault = self.0.response_fault.lock().expect("test lock").take();
        if let Some(LiquidityResponseFault::Rejected(code)) = fault {
            // A signed rejection is terminal: no allocation is created.
            let payload = liquidity_api::RequestLiquidityResponse {
                version: request.payload.version,
                details_payload_hash: request.payload.details_payload_hash,
                provider_pubkey: provider,
                issued_at: liquidity_api::Timestamp(test_now_secs()),
                outcome: liquidity_api::RequestLiquidityOutcome::Rejected(
                    liquidity_api::PublicRejection {
                        code,
                        reason: Some("injected rejection".to_owned()),
                    },
                ),
            };
            return Ok(sign_liquidity_payload(
                liquidity_api::PublicRpcPayloadDomain::RequestLiquidityResponse,
                payload,
                &liquidity_provider_keys(),
            ));
        }
        let mut status = liquidity_api::AllocationStatus {
            details_payload_hash: request.payload.details_payload_hash,
            provider_pubkey: provider.clone(),
            item_statuses: allocation_items(&request.payload.amounts),
        };
        if fault == Some(LiquidityResponseFault::WrongItemSet) {
            status.item_statuses = allocation_items(&liquidity_api::LiquidityAmountBounds {
                gateway_min_amount: liquidity_api::Sats(0),
                gateway_max_amount: None,
                stability_min_amount: liquidity_api::Sats(1),
                stability_max_amount: None,
            });
        }
        if matches!(
            fault,
            Some(LiquidityResponseFault::BelowMinimum | LiquidityResponseFault::AboveMaximum)
        ) {
            let liquidity_api::AllocationItemTarget::Gateway { amount, .. } =
                &mut status.item_statuses[0].target
            else {
                panic!("fault fixture requires a gateway item");
            };
            *amount = match fault {
                Some(LiquidityResponseFault::BelowMinimum) => {
                    liquidity_api::Sats(request.payload.amounts.gateway_min_amount.0 - 1)
                }
                Some(LiquidityResponseFault::AboveMaximum) => liquidity_api::Sats(
                    request
                        .payload
                        .amounts
                        .gateway_max_amount
                        .expect("above-maximum fixture supplies a maximum")
                        .0
                        + 1,
                ),
                _ => unreachable!(),
            };
        }
        self.0
            .allocations
            .lock()
            .expect("test lock")
            .insert(request.payload.details_payload_hash, status.clone());
        if self.0.lose_first_ack.swap(false, Ordering::SeqCst) {
            return Err(liquidity_api::ServiceError::with_code(
                liquidity_api::ServiceErrorCode::Unavailable,
                "injected lost acknowledgement",
            ));
        }

        let payload = liquidity_api::RequestLiquidityResponse {
            version: request.payload.version,
            details_payload_hash: if fault == Some(LiquidityResponseFault::WrongHash) {
                liquidity_api::Sha256Digest([99; 32])
            } else {
                request.payload.details_payload_hash
            },
            provider_pubkey: provider,
            issued_at: liquidity_api::Timestamp(test_now_secs()),
            outcome: liquidity_api::RequestLiquidityOutcome::Accepted(status),
        };
        let keys = if fault == Some(LiquidityResponseFault::InvalidSignature) {
            other_liquidity_provider_keys()
        } else {
            liquidity_provider_keys()
        };
        Ok(sign_liquidity_payload(
            liquidity_api::PublicRpcPayloadDomain::RequestLiquidityResponse,
            payload,
            &keys,
        ))
    }

    async fn get_allocation_status(
        &self,
        request: liquidity_api::Signed<liquidity_api::GetAllocationStatusRequest>,
    ) -> liquidity_api::ServiceResult<
        liquidity_api::Signed<liquidity_api::GetAllocationStatusResponse>,
    > {
        self.0.calls.lock().expect("test lock").push("status");
        if let Some(code) = self.0.status_error.lock().expect("test lock").take() {
            return Err(liquidity_api::ServiceError::with_code(
                code,
                "injected status failure",
            ));
        }
        let status = self
            .0
            .allocations
            .lock()
            .expect("test lock")
            .get(&request.payload.details_payload_hash)
            .cloned()
            .ok_or_else(|| {
                liquidity_api::ServiceError::with_code(
                    liquidity_api::ServiceErrorCode::NotFound,
                    "allocation not found",
                )
            })?;
        let payload = liquidity_api::GetAllocationStatusResponse {
            version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
            provider_pubkey: liquidity_api::Pubkey(
                liquidity_provider_keys().public_key().to_string(),
            ),
            issued_at: liquidity_api::Timestamp(test_now_secs()),
            status,
        };
        Ok(sign_liquidity_payload(
            liquidity_api::PublicRpcPayloadDomain::GetAllocationStatusResponse,
            payload,
            &liquidity_provider_keys(),
        ))
    }
}

#[derive(Clone)]
struct TestLiquidityConnector(Arc<TestLiquidityProviderState>);

impl LiquidityProviderConnector for TestLiquidityConnector {
    type Client = TestLiquidityProvider;

    async fn connect(
        &self,
        endpoint: &EndpointAddr,
    ) -> Result<Self::Client, LiquidityProviderConnectorError> {
        if self.0.fail_next_connect.swap(false, Ordering::SeqCst) {
            return Err(LiquidityProviderConnectorError::new(
                "injected connect failure",
            ));
        }
        if endpoint != &liquidity_provider_endpoint() {
            return Err(LiquidityProviderConnectorError::new(
                "unexpected provider endpoint",
            ));
        }
        Ok(TestLiquidityProvider(self.0.clone()))
    }
}

async fn formed_client_for_liquidity() -> (
    TestClient,
    FormationId,
    Arc<MgState>,
    TestLiquidityConnector,
) {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    registry
        .advertisements
        .lock()
        .expect("test lock")
        .push(liquidity_provider_event());
    let client = open_client_with_registry(
        database,
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        registry,
    )
    .await;
    client
        .pay_and_create(
            intent(),
            selection_approval(1),
            payment_federation_id(),
            options(),
        )
        .await
        .expect("form selected test federation");
    let formation_id = formed(&client.status()).formation_id.clone();
    // The production worker is opportunistic; wait for its evidence before
    // exercising liquidity so cache and outage assertions are deterministic.
    let mut writes = client.inner.store.watch_mg_trust_writes_for_test();
    tokio::time::timeout(
        Duration::from_secs(5),
        writes.wait_for(|count| *count >= usize::from(MIN_FEDERATION_SIZE)),
    )
    .await
    .expect("formation proactively caches every MG")
    .expect("prefetch completion watch remains live");
    mg_state
        .trust_material_requests
        .lock()
        .expect("test lock")
        .clear();
    let provider = TestLiquidityProviderState::new(client.inner.store.clone());
    (
        client,
        formation_id,
        mg_state,
        TestLiquidityConnector(provider),
    )
}

#[tokio::test]
async fn backup_payload_is_lean_stable_and_requires_confirmed_formed_metadata() {
    let (client, _, _, _) = formed_client_for_liquidity().await;
    let first = client.inner.store.backup_payload().await.unwrap();
    let second = client.inner.store.backup_payload().await.unwrap();
    assert_eq!(first.payload.snapshot_generation, 1);
    assert_eq!(second.payload.snapshot_generation, 1);
    assert_eq!(first.created_at, second.created_at);
    assert_formed_test_invite(&first.payload.federation_invite);
    assert_eq!(first.payload.seats.len(), usize::from(MIN_FEDERATION_SIZE));
    assert!(first.payload.seats.iter().all(|seat| {
        seat.seat_id.to_string().len() == 64 && seat.locator.service_pubkey.serialize().len() == 32
    }));
    assert!(first.payload.liquidity.is_none());

    // The purpose-built type cannot carry internal rows: its serialized field
    // set pins the inclusion/exclusion boundary directly.
    let value = serde_json::to_value(&first.payload).unwrap();
    let fields = value
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        fields,
        BTreeSet::from([
            "federation_invite".to_owned(),
            "schema_version".to_owned(),
            "seats".to_owned(),
            "snapshot_generation".to_owned(),
        ])
    );
    let seat_fields = value["seats"][0]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>();
    assert_eq!(
        seat_fields,
        BTreeSet::from([
            "fman_identity".to_owned(),
            "locator".to_owned(),
            "seat_id".to_owned(),
        ])
    );

    // A formation that is not formed has no backup.
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state.disagreeing_invite.store(true, Ordering::SeqCst);
    let unformed = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state,
        MgConfig::given_away(),
    )
    .await;
    unformed
        .create_at(intent(), locators(), options())
        .await
        .expect_err("guardians that disagree on the federation do not form it");
    assert!(unformed.inner.store.backup_payload().await.is_err());
}

async fn open_with_backup_recovery_hint(
    database: fedimint_core::db::Database,
    hint: BackupRecoveryHint,
) -> TestClient {
    let (payments, _) = TestPayments::new();
    let state = Arc::new(MgState::default());
    FaClient::open_with_manifold_profile_and_recovery(
        database,
        TestIdentity,
        payments,
        TestRegistry::default(),
        TestConnector {
            state: state.clone(),
            config: MgConfig::given_away(),
        },
        test_peer_badge_verifier(),
        TestConsensusReader::new(state),
        TestFaFeeAccountProvider::default(),
        ManifoldEnvironment::Staging.profile().unwrap(),
        hint,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn shutdown_returns_once_the_backup_workers_have_stopped() {
    let metrics = tokio::runtime::Handle::current().metrics();
    let client = open_with_backup_recovery_hint(
        MemDatabase::new().into_database(),
        BackupRecoveryHint::Skip,
    )
    .await;
    assert!(
        metrics.num_alive_tasks() > 0,
        "the staging profile starts backup workers"
    );
    client.shutdown().await.unwrap();
    assert_eq!(metrics.num_alive_tasks(), 0);
}

#[tokio::test]
async fn automatic_backup_recovery_claims_mutations_before_open_returns() {
    let database = MemDatabase::new().into_database();
    let fresh = open_with_backup_recovery_hint(database.clone(), BackupRecoveryHint::Skip).await;
    assert_eq!(fresh.status(), FaStatus::Idle);
    drop(fresh);

    let restored =
        open_with_backup_recovery_hint(database.clone(), BackupRecoveryHint::RestoredMnemonic)
            .await;
    assert_eq!(restored.status(), FaStatus::Recovery { last_error: None });
    assert!(
        restored.inner.run_guard.try_lock().is_err(),
        "lookup holds the FA mutation guard before open returns"
    );
    drop(restored);

    let store = crate::db::FaStore::new(database.clone());
    store
        .complete_empty_recovery(&crate::db::RecoveryCompletedKey::new(
            ManifoldEnvironment::Staging,
        ))
        .await
        .unwrap();
    let checked =
        open_with_backup_recovery_hint(database, BackupRecoveryHint::RestoredMnemonic).await;
    assert_eq!(checked.status(), FaStatus::Idle);
    assert!(checked.inner.run_guard.try_lock().is_ok());
}

#[tokio::test]
async fn backup_recovery_publishes_ready_only_after_releasing_the_guard() {
    let database = MemDatabase::new().into_database();
    let store = crate::db::FaStore::new(database.clone());
    store
        .complete_empty_recovery(&crate::db::RecoveryCompletedKey::new(
            ManifoldEnvironment::Staging,
        ))
        .await
        .unwrap();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;
    let guard = client.inner.run_guard.clone().try_lock_owned().unwrap();
    client
        .inner
        .progress
        .send_replace(FaStatus::Recovery { last_error: None });
    let mut status = client.observe();
    crate::backup_worker::spawn_recovery(
        &client.inner.backup_tasks,
        crate::backup_worker::RecoveryWorker {
            store: client.inner.store.clone(),
            root: client.inner.ports.identity.scoped_root(),
            fa_id: TestIdentity::fa_id(),
            profile: ManifoldEnvironment::Staging.profile().unwrap(),
            progress: client.inner.progress.clone(),
        },
        guard,
    );
    tokio::time::timeout(EVENTUALLY, status.changed())
        .await
        .expect("completed check publishes a ready status")
        .unwrap();
    assert_eq!(client.status(), FaStatus::Idle);
    assert!(
        client.inner.run_guard.try_lock().is_ok(),
        "ready status never precedes release of the mutation guard"
    );
}

#[tokio::test]
async fn empty_backup_recovery_completion_survives_reopen_and_is_environment_scoped() {
    let database = MemDatabase::new().into_database();
    let store = crate::db::FaStore::new(database.clone());
    let completed = crate::db::RecoveryCompletedKey::new(ManifoldEnvironment::Production);
    let different_environment = crate::db::RecoveryCompletedKey::new(ManifoldEnvironment::Staging);
    assert!(!store.recovery_completed(&completed).await);
    store.complete_empty_recovery(&completed).await.unwrap();
    let reopened = crate::db::FaStore::new(database.clone());
    assert!(reopened.recovery_completed(&completed).await);
    assert!(!reopened.recovery_completed(&different_environment).await);
    assert!(matches!(
        reopened.load_status(TestIdentity::fa_id()).await.unwrap(),
        FaStatus::Idle
    ));
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;
    let profile = ManifoldEnvironment::Production.profile().unwrap();
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(
        crate::backup_worker::restore_from_relays(
            &client.inner.store,
            &client.inner.ports.identity.scoped_root(),
            TestIdentity::fa_id(),
            profile.nostr_relays().as_urls(),
            profile.empty_read_quorum(),
            &completed,
        )
        .await
        .unwrap(),
        crate::backup_worker::BackupRestoreOutcome::NoBackup,
        "a completed empty check returns without contacting relays"
    );
}

#[tokio::test]
async fn encrypted_backup_restore_imports_unsynced_lean_state_and_blocks_create() {
    let (source, _, _, _) = formed_client_for_liquidity().await;
    let keys = crate::backup::FaBackupKeys::derive(&source.inner.ports.identity.scoped_root());
    let encrypted = keys
        .seal(&source.inner.store.backup_payload().await.unwrap().payload)
        .unwrap();
    let mut newer_payload = source.inner.store.backup_payload().await.unwrap().payload;
    newer_payload.snapshot_generation = 4;
    let newer = keys.seal(&newer_payload).unwrap();
    let invalid = crate::backup::EncryptedFaBackup::from_bytes(b"not base64".to_vec()).err();
    assert!(invalid.is_some());
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let restored = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;
    let payload = [&encrypted, &newer]
        .into_iter()
        .filter_map(|candidate| keys.open(candidate).ok())
        .max_by_key(|payload| payload.snapshot_generation)
        .unwrap();
    let fa_id = restored.inner.ports.identity.public_key().unwrap();
    let status = restored
        .inner
        .store
        .restore_backup_payload_with_completion(
            fa_id,
            payload,
            Some(&crate::db::RecoveryCompletedKey::new(
                ManifoldEnvironment::Production,
            )),
        )
        .await
        .unwrap();
    restored.inner.progress.send_replace(status);
    assert!(
        restored
            .inner
            .store
            .recovery_completed(&crate::db::RecoveryCompletedKey::new(
                ManifoldEnvironment::Production
            ))
            .await,
        "the authenticated import and completion record commit together"
    );
    let FaStatus::Formed(snapshot) = restored.status() else {
        panic!("restored status");
    };
    assert_eq!(snapshot.freshness, FormationFreshness::Unsynced);
    assert_eq!(
        restored
            .inner
            .store
            .formed_federation_payload(restored.inner.ports.identity.public_key().unwrap())
            .await
            .unwrap()
            .snapshot_generation,
        4
    );
    let profile = ManifoldEnvironment::Production.profile().unwrap();
    assert_eq!(
        crate::backup_worker::restore_from_relays(
            &restored.inner.store,
            &restored.inner.ports.identity.scoped_root(),
            fa_id,
            profile.nostr_relays().as_urls(),
            profile.empty_read_quorum(),
            &crate::db::RecoveryCompletedKey::new(ManifoldEnvironment::Production),
        )
        .await
        .unwrap(),
        crate::backup_worker::BackupRestoreOutcome::Restored,
        "the committed import completes recovery without a second relay read"
    );
    assert_eq!(snapshot.seats.len(), usize::from(MIN_FEDERATION_SIZE));
    assert!(
        restored
            .create_at(intent(), locators(), options())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn backup_import_keeps_cached_policy_and_waits_only_for_live_lease() {
    let (source, _, _, _) = formed_client_for_liquidity().await;
    let payload = source.inner.store.backup_payload().await.unwrap().payload;
    let database = MemDatabase::new().into_database();
    let clock = Arc::new(AtomicU64::new(100));
    let store = db::FaStore::new_with_lease_clock(database.clone(), {
        let clock = clock.clone();
        Arc::new(move || clock.load(Ordering::SeqCst))
    });
    let cached = setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]);
    store
        .store_setup_payment_federations_event(cached.clone())
        .await
        .unwrap();
    let lease = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    let key = db::RecoveryCompletedKey::new(ManifoldEnvironment::Staging);
    assert!(matches!(
        store
            .restore_backup_payload_with_completion(
                TestIdentity::fa_id(),
                payload.clone(),
                Some(&key)
            )
            .await,
        Err(FaError::Storage(_))
    ));
    assert!(!store.recovery_completed(&key).await);
    clock.store(106, Ordering::SeqCst);
    let status = store
        .restore_backup_payload_with_completion(TestIdentity::fa_id(), payload, Some(&key))
        .await
        .unwrap();
    assert!(matches!(status, FaStatus::Formed(_)));
    assert!(store.recovery_completed(&key).await);
    assert_eq!(
        store
            .load_setup_payment_federations_event()
            .await
            .unwrap()
            .id,
        cached.id
    );
    drop(lease);
}

#[tokio::test]
async fn restored_snapshot_reports_backup_eligible_after_reconcile() {
    let (source, _, _, _) = formed_client_for_liquidity().await;
    let keys = crate::backup::FaBackupKeys::derive(&source.inner.ports.identity.scoped_root());
    let encrypted = keys
        .seal(&source.inner.store.backup_payload().await.unwrap().payload)
        .unwrap();
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let restored = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;
    let payload = keys.open(&encrypted).unwrap();
    let fa_id = restored.inner.ports.identity.public_key().unwrap();
    let status = restored
        .inner
        .store
        .restore_backup_payload(fa_id, payload)
        .await
        .unwrap();
    restored.inner.progress.send_replace(status);

    let FaRecovery::Formed(snapshot) = restored.inner.store.load_recovery(fa_id).await.unwrap()
    else {
        panic!("expected restored recovery");
    };
    assert!(!snapshot.backup_eligible);
    assert_eq!(snapshot.origin, crate::FormedOrigin::Backup);
    assert_eq!(
        formed(&source.status()).origin,
        crate::FormedOrigin::ThisDevice
    );
    assert_eq!(
        formed(&source.status()).guardian_source,
        crate::GuardianSource::VerifiedSelection
    );
    assert_eq!(
        snapshot.guardian_source,
        crate::GuardianSource::VerifiedSelection
    );

    restored
        .inner
        .store
        .reconcile_formed_federation(fa_id, None, snapshot.federation_invite.clone())
        .await
        .unwrap();

    let FaRecovery::Formed(snapshot) = restored.inner.store.load_recovery(fa_id).await.unwrap()
    else {
        panic!("expected restored recovery");
    };
    assert!(snapshot.backup_eligible);
    // Reconciliation proves the seats, not where the record came from.
    assert_eq!(snapshot.origin, crate::FormedOrigin::Backup);
}

#[tokio::test]
async fn restored_federation_name_uses_consensus_without_a_liquidity_backup() {
    let (source, _, state, _) = formed_client_for_liquidity().await;
    let payload = source.inner.store.backup_payload().await.unwrap().payload;
    assert!(payload.liquidity.is_none());
    for name in ["Test Federation", "Renamed Federation"] {
        if name == "Renamed Federation" {
            source
                .update_federation_metadata(
                    FederationMetadataUpdate::name(name).unwrap(),
                    MaintenanceRunOptions::default(),
                )
                .await
                .unwrap();
        }
        let (payments, _) = TestPayments::new();
        let restored = open_client(
            MemDatabase::new().into_database(),
            payments,
            state.clone(),
            MgConfig::given_away(),
        )
        .await;
        let fa_id = restored.inner.ports.identity.public_key().unwrap();
        let status = restored
            .inner
            .store
            .restore_backup_payload(fa_id, payload.clone())
            .await
            .unwrap();
        restored.inner.progress.send_replace(status);
        restored.resume().await.unwrap();
        let FaStatus::Formed(snapshot) = restored.status() else {
            panic!("restored status");
        };
        assert_eq!(
            snapshot.federation_name,
            Some(FederationName(name.to_owned()))
        );
    }
}

#[test]
fn federation_name_uses_config_only_when_metadata_name_is_absent() {
    for (meta, expected) in [
        (None, "Test Federation"),
        (Some("{}"), "Test Federation"),
        (Some(r#"{"federation_name":"Renamed"}"#), "Renamed"),
    ] {
        let snapshot = FederationConsensusSnapshot {
            config: test_federation_config(),
            meta_value: meta.map(|value| value.as_bytes().to_vec()),
            meta_revision: meta.map(|_| 0),
            network: fedi_decentralized_domain::BitcoinNetwork::Regtest,
        };
        assert_eq!(
            crate::formation::federation_name(&snapshot).unwrap(),
            Some(FederationName(expected.to_owned()))
        );
        let mut missing = snapshot;
        missing.config.global.meta.clear();
        missing.meta_value = None;
        assert_eq!(crate::formation::federation_name(&missing).unwrap(), None);
        for invalid in [
            "{",
            r#"{"federation_name":42}"#,
            r#"{"federation_name":null}"#,
        ] {
            missing.config = test_federation_config();
            missing.meta_value = Some(invalid.as_bytes().to_vec());
            assert!(crate::formation::federation_name(&missing).is_err());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn restored_backup_reconciles_to_usable_authority_and_hydrates_liquidity() {
    let (source, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    source
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(250_000, Some(260_000)),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("provider accepts an allocation that is still pending");
    let source_operation = source
        .list_liquidity_operations(None, 10)
        .await
        .unwrap()
        .operations
        .pop()
        .expect("source accepted operation");
    let keys = crate::backup::FaBackupKeys::derive(&source.inner.ports.identity.scoped_root());
    let encrypted = keys
        .seal(&source.inner.store.backup_payload().await.unwrap().payload)
        .unwrap();

    let registry = TestRegistry::default();
    registry
        .advertisements
        .lock()
        .expect("test lock")
        .push(liquidity_provider_event());
    let (payments, _) = TestPayments::new();
    let database = MemDatabase::new().into_database();
    let restored = open_client_with_registry(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
        registry.clone(),
    )
    .await;
    let payload = keys.open(&encrypted).unwrap();
    let fa_id = restored.inner.ports.identity.public_key().unwrap();
    let status = restored
        .inner
        .store
        .restore_backup_payload(fa_id, payload)
        .await
        .unwrap();
    restored.inner.progress.send_replace(status);
    let FaStatus::Formed(imported) = restored.status() else {
        panic!("restored status");
    };
    assert_eq!(imported.freshness, FormationFreshness::Unsynced);
    let restored_formation_id = imported.formation_id.clone();
    let restored_generation = restored
        .inner
        .store
        .formed_federation_payload(fa_id)
        .await
        .unwrap()
        .snapshot_generation;
    let restored_invite = imported.federation_invite.clone();
    assert!(
        !imported.backup_eligible,
        "restored snapshot is not backup-eligible before reconciliation"
    );
    assert!(
        restored.inner.store.backup_payload().await.is_err(),
        "an imported snapshot is not backup-eligible before authority reconciliation",
    );

    let connect_calls = mg_state.connect_calls.load(Ordering::SeqCst);
    mg_state
        .connect_failures_remaining
        .store(usize::MAX, Ordering::SeqCst);
    restored
        .resume()
        .await
        .expect("verify restored seats through consensus while managers are unreachable");
    let FaStatus::Formed(reconciled) = restored.status() else {
        panic!("reconciled restored status");
    };
    assert_eq!(reconciled.freshness, FormationFreshness::Fresh);
    assert!(
        reconciled.backup_eligible,
        "reconciliation must publish backup_eligible on the live status"
    );
    assert_eq!(reconciled.formation_id, restored_formation_id);
    assert_eq!(mg_state.connect_calls.load(Ordering::SeqCst), connect_calls);
    let republished = restored.inner.store.backup_payload().await.unwrap();
    // Recovery saved the config's endpoints instead of the MGs' addresses, so
    // the republished backup must win over the restored one.
    assert_ne!(republished.payload.federation_invite, restored_invite);
    assert_eq!(
        republished.payload.snapshot_generation,
        restored_generation + 1
    );
    assert_eq!(
        republished.payload.liquidity.as_ref().map(|commitment| {
            liquidity_api::request_liquidity_details_hash(commitment).unwrap()
        }),
        Some(source_operation.details_payload_hash),
        "the restored writer can publish its current lean authority",
    );

    drop(restored);
    let restored = open_client_with_registry(
        database,
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        registry,
    )
    .await;
    restored
        .inner
        .ports
        .consensus_reader
        .offline_peers
        .lock()
        .unwrap()
        .insert(PeerId::from(0));
    mg_state
        .connect_failures_remaining
        .store(0, Ordering::SeqCst);
    // One hanging manager must not delay another manager's working invite.
    let next = mg_state
        .connect_attempts
        .lock()
        .unwrap()
        .get(&0)
        .copied()
        .unwrap_or(0)
        + 1;
    *mg_state.hang_connect_on_attempt.lock().unwrap() = Some((0, next));
    tokio::time::timeout(Duration::from_secs(2), restored.resume())
        .await
        .unwrap()
        .unwrap();
    let hydrated = restored
        .current_liquidity_operation()
        .await
        .unwrap()
        .expect("pending commitment is hydrated");
    assert_eq!(hydrated.operation_id, source_operation.operation_id);
    assert_eq!(
        hydrated.details_payload_hash,
        source_operation.details_payload_hash
    );
    assert_eq!(hydrated.endpoint_hint, None);
    {
        let mut allocations = connector.0.allocations.lock().unwrap();
        complete_gateway_allocation(
            allocations.get_mut(&hydrated.details_payload_hash).unwrap(),
            GatewayApiUrl::try_from("https://gateway.example/").unwrap(),
        );
    }
    let resumed = restored
        .resume_liquidity_for_test(&hydrated.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("restored authority resumes and verifies the same request through other guardians");
    assert_eq!(resumed.phase, LiquidityOperationPhase::Accepted);
    assert!(resumed.gateway_view_verified);
    assert_eq!(connector.0.requests.lock().unwrap().len(), 1);
    mg_state
        .connect_failures_remaining
        .store(usize::MAX, Ordering::SeqCst);
    restored.inner.ports.consensus_reader.fail_next(1);
    restored
        .resume()
        .await
        .expect_err("a failed fresh reconciliation invalidates prior authority");
    let FaStatus::Formed(invalidated) = restored.status() else {
        panic!("invalidated restored status");
    };
    assert_eq!(invalidated.freshness, FormationFreshness::Unsynced);
    assert!(
        restored
            .current_liquidity_operation()
            .await
            .unwrap()
            .is_none(),
        "post-formed mutations remain gated after failed reconciliation",
    );
}

#[tokio::test]
async fn reconciliation_saves_the_endpoints_of_the_verified_config() {
    let (client, _, state, _) = formed_client_for_liquidity().await;
    // Formation saved the seat MGs' own addresses; consensus names others.
    client.resume().await.unwrap();
    let authority = client
        .post_formed_authority(TestIdentity::fa_id())
        .await
        .unwrap();
    let saved = authority
        .invite_code
        .0
        .parse::<FedimintInviteCode>()
        .unwrap();
    let config = test_federation_config();
    assert_eq!(saved.federation_id(), config.calculate_federation_id());
    let expected = config
        .global
        .api_endpoints
        .iter()
        .map(|(peer, endpoint)| (*peer, endpoint.url.clone()))
        .take(3)
        .collect::<BTreeMap<_, _>>();
    // f+1 of 7 guardians, the lowest peer ids, at the config's endpoints.
    assert_eq!(saved.peers(), expected);

    // A recovery with the saved f+1 invite asks no MG.
    let invite_calls = state.invite_calls.load(Ordering::SeqCst);
    client.resume().await.unwrap();
    assert_eq!(state.invite_calls.load(Ordering::SeqCst), invite_calls);
}

/// A restored FA whose backup, from a formation before f+1 invites, names
/// only `peer`.
async fn restored_with_one_guardian_invite(peer: usize) -> (TestClient, Arc<MgState>) {
    let (source, _, mg_state, _) = formed_client_for_liquidity().await;
    let mut payload = source.inner.store.backup_payload().await.unwrap().payload;
    payload.federation_invite = test_invite_for_peer(peer, peer, 0);
    let (payments, _) = TestPayments::new();
    let restored = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    let fa_id = restored.inner.ports.identity.public_key().unwrap();
    let status = restored
        .inner
        .store
        .restore_backup_payload(fa_id, payload)
        .await
        .unwrap();
    restored.inner.progress.send_replace(status);
    (restored, mg_state)
}

fn config_invite_peers() -> BTreeMap<PeerId, fedimint_core::util::SafeUrl> {
    // f+1 of 7 guardians, the lowest peer ids, at the config's endpoints.
    test_federation_config()
        .global
        .api_endpoints
        .iter()
        .map(|(peer, endpoint)| (*peer, endpoint.url.clone()))
        .take(3)
        .collect()
}

fn saved_invite_peers(client: &TestClient) -> BTreeMap<PeerId, fedimint_core::util::SafeUrl> {
    let FaStatus::Formed(snapshot) = client.status() else {
        panic!("formed status");
    };
    snapshot
        .federation_invite
        .0
        .parse::<FedimintInviteCode>()
        .unwrap()
        .peers()
}

#[tokio::test]
async fn the_first_recovery_moves_a_one_guardian_invite_to_the_verified_config() {
    let (restored, mg_state) = restored_with_one_guardian_invite(5).await;
    restored.resume().await.unwrap();
    assert_eq!(saved_invite_peers(&restored), config_invite_peers());

    // Later recoveries dial the saved f+1 invite and ask no MG.
    let invite_calls = mg_state.invite_calls.load(Ordering::SeqCst);
    restored.resume().await.unwrap();
    assert_eq!(mg_state.invite_calls.load(Ordering::SeqCst), invite_calls);
}

#[tokio::test]
async fn restored_recovery_rejects_unverified_consensus_and_changed_seats() {
    for fault in [
        "identity",
        "directory",
        "seat",
        "unreachable",
        "alternate_identity",
    ] {
        let (source, _, state, _) = formed_client_for_liquidity().await;
        let mut payload = source.inner.store.backup_payload().await.unwrap().payload;
        let mut reader = TestConsensusReader::new(state.clone());
        match fault {
            "identity" => {
                reader
                    .config
                    .global
                    .api_endpoints
                    .remove(&fedimint_core::PeerId::from(0));
            }
            "directory" => {
                reader.adopt(b"{}".to_vec());
                reader.force_value("{}");
            }
            "seat" => payload.seats[0].mg_identity = mg_keys(20).public_key(),
            "unreachable" => reader.fail_next(usize::MAX),
            "alternate_identity" => {
                reader
                    .offline_peers
                    .lock()
                    .unwrap()
                    .extend((0..MIN_FEDERATION_SIZE - 1).map(PeerId::from));
                state.disagreeing_invite.store(true, Ordering::SeqCst);
            }
            _ => unreachable!(),
        }
        let (payments, _) = TestPayments::new();
        let restored = open_client_with_reader(
            MemDatabase::new().into_database(),
            payments,
            state.clone(),
            MgConfig::given_away(),
            reader,
        )
        .await;
        let status = restored
            .inner
            .store
            .restore_backup_payload(TestIdentity::fa_id(), payload)
            .await
            .unwrap();
        restored.inner.progress.send_replace(status);
        let calls = state.connect_calls.load(Ordering::SeqCst);
        let error = restored.resume().await.expect_err(fault);
        if fault == "identity" {
            assert!(
                error
                    .to_string()
                    .contains("identity differs from the saved invite")
            );
        }
        let FaStatus::Formed(snapshot) = restored.status() else {
            panic!("expected restored status");
        };
        assert_eq!(snapshot.freshness, FormationFreshness::Unsynced);
        assert!(!snapshot.backup_eligible);
        assert!(
            restored
                .current_liquidity_operation()
                .await
                .unwrap()
                .is_none()
        );
        if !matches!(fault, "unreachable" | "alternate_identity") {
            assert_eq!(state.connect_calls.load(Ordering::SeqCst), calls);
        }
    }
}

#[tokio::test]
async fn backup_relay_progress_is_independent_and_workers_do_not_block_fa_operations() {
    let (client, _, _, _) = formed_client_for_liquidity().await;
    let hash = sha256::Hash::from_byte_array([9; 32]);
    client
        .inner
        .store
        .record_backup_confirmation(
            "wss://first.example",
            db::BackupRelayConfirmation {
                document_hash: hash,
                generation: 3,
                event_id: "event-a".to_owned(),
                confirmed_at_secs: 7,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        client
            .inner
            .store
            .backup_confirmation("wss://first.example")
            .await
            .unwrap()
            .generation,
        3
    );
    assert!(
        client
            .inner
            .store
            .backup_confirmation("wss://second.example")
            .await
            .is_none()
    );

    client
        .inner
        .store
        .record_backup_confirmation(
            "wss://first.example",
            db::BackupRelayConfirmation {
                document_hash: sha256::Hash::from_byte_array([1; 32]),
                generation: 2,
                event_id: "stale-event".to_owned(),
                confirmed_at_secs: 8,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        client
            .inner
            .store
            .backup_confirmation("wss://first.example")
            .await
            .unwrap()
            .event_id,
        "event-a"
    );
    crate::backup_worker::spawn_workers(
        &client.inner.backup_tasks,
        client.inner.store.clone(),
        client.inner.ports.identity.scoped_root(),
        vec![nostr_sdk::RelayUrl::parse("ws://127.0.0.1:1").unwrap()],
    );
    // The unreachable relay is owned solely by background delivery; it does
    // not take the FA operation guard or extend local backup reads with network I/O.
    tokio::time::timeout(Duration::from_secs(5), client.inner.store.backup_payload())
        .await
        .expect("ordinary FA operation did not wait for relay")
        .unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_joins_workers_across_clones_and_cancelled_waiters() {
    let (client, _, _, _) = formed_client_for_liquidity().await;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
    let (finished_tx, mut finished_rx) = tokio::sync::oneshot::channel();
    client
        .inner
        .backup_tasks
        .spawn("shutdown barrier", |handle| async move {
            started_tx.send(()).unwrap();
            handle.make_shutdown_rx().await;
            finish_rx.await.unwrap();
            finished_tx.send(()).unwrap();
        });
    started_rx.await.unwrap();

    let mut first = Box::pin(client.shutdown());
    assert!(futures::poll!(&mut first).is_pending());
    let clone = client.clone();
    let mut second = Box::pin(clone.shutdown());
    assert!(futures::poll!(&mut second).is_pending());
    assert!(finished_rx.try_recv().is_err());
    drop(first);
    drop(second);

    let mut resumed = Box::pin(client.shutdown());
    assert!(futures::poll!(&mut resumed).is_pending());
    finish_tx.send(()).unwrap();
    resumed.await.unwrap();
    finished_rx
        .try_recv()
        .expect("shutdown returned before the worker finished");
    client.shutdown().await.unwrap();
}

fn options() -> FormationRunOptions {
    FormationRunOptions::new(crate::FormationRunOptionsConfig {
        // Often enough for a real clock, and few polls in all for a paused one.
        poll_interval: Duration::from_millis(10),
        run_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_millis(200),
    })
    .unwrap()
}

fn long_request_options() -> FormationRunOptions {
    FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_millis(1),
        run_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_secs(30),
    })
    .unwrap()
}

#[test]
fn formation_run_options_enforce_boundaries_and_lease_horizon() {
    let valid = Duration::from_millis(1);
    for (config, expected) in [
        (
            crate::FormationRunOptionsConfig {
                poll_interval: Duration::ZERO,
                run_timeout: valid,
                request_timeout: valid,
            },
            crate::InvalidFormationRunOptions::BelowMinimum {
                field: crate::FormationTimingField::PollInterval,
            },
        ),
        (
            crate::FormationRunOptionsConfig {
                poll_interval: valid,
                run_timeout: Duration::from_micros(1_999),
                request_timeout: valid,
            },
            crate::InvalidFormationRunOptions::NonIntegral {
                field: crate::FormationTimingField::RunTimeout,
            },
        ),
        (
            crate::FormationRunOptionsConfig {
                poll_interval: valid,
                run_timeout: valid,
                request_timeout: Duration::from_millis(i32::MAX as u64 + 1),
            },
            crate::InvalidFormationRunOptions::AboveMaximum {
                field: crate::FormationTimingField::RequestTimeout,
            },
        ),
    ] {
        assert_eq!(FormationRunOptions::new(config).unwrap_err(), expected);
    }
    for duration in [valid, Duration::from_millis(i32::MAX as u64)] {
        FormationRunOptions::new(crate::FormationRunOptionsConfig {
            poll_interval: duration,
            run_timeout: duration,
            request_timeout: duration,
        })
        .unwrap();
    }
    let bounded = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: valid,
        run_timeout: valid,
        request_timeout: Duration::from_millis(i32::MAX as u64),
    })
    .unwrap();
    assert_eq!(bounded.lease_duration(), Duration::from_secs(60) + valid);
    assert_eq!(
        bounded.lease_renewal_duration(),
        Duration::from_secs(60) + valid
    );
}

type TestClient =
    FaClient<TestIdentity, TestPayments, TestRegistry, TestConnector, TestConsensusReader>;

trait TestSetupPaymentSelection {
    async fn select_setup_payment_federation_for_test(
        &self,
        request_timeout: Duration,
    ) -> FaResult<FederationId>;
}

impl TestSetupPaymentSelection for TestClient {
    async fn select_setup_payment_federation_for_test(
        &self,
        request_timeout: Duration,
    ) -> FaResult<FederationId> {
        let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
            poll_interval: Duration::from_millis(1),
            run_timeout: Duration::from_secs(2),
            request_timeout,
        })?;
        let (deadline, lease) =
            crate::formation::start_driver_run(&self.inner.store, options).await?;
        let run = crate::formation::DriverRun::new(options, deadline, &lease);
        let result =
            self.payable_setup_payment_federations(run)
                .await
                .and_then(|(policy_ids, payable)| {
                    policy_ids
                        .into_iter()
                        .find(|federation_id| payable.contains(federation_id))
                        .ok_or_else(|| FaError::Payment("no payable policy member".to_owned()))
                });
        crate::formation::finish_driver_run(
            result,
            self.inner.store.release_driver_lease(lease).await,
        )
    }
}

async fn open_client(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
) -> TestClient {
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    open_client_with_registry(database, payments, state, config, registry).await
}

/// An FA with no deployment-pinned setup-payment publisher: it has no
/// authenticated set of federations to fund from, so it can only take seats an
/// MG gives away.
async fn open_client_that_cannot_pay(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
) -> TestClient {
    FaClient::open_inner(
        database,
        FaClientPorts {
            identity: TestIdentity,
            payments,
            registry: TestRegistry::default(),
            mg_connector: Arc::new(TestConnector {
                state: state.clone(),
                config,
            }),
            consensus_reader: TestConsensusReader::new(state),
            fa_fee_account_provider: Arc::new(TestFaFeeAccountProvider::default()),
        },
        test_peer_badge_verifier(),
        None,
        None,
        Some(guardian_fee_account(31)),
        fedi_decentralized_manifold_environment::ManifoldEnvironment::Production,
    )
    .await
    .expect("open test FA client")
}

async fn open_client_with_reader(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    consensus_reader: TestConsensusReader,
) -> TestClient {
    open_client_with_registry_and_reader(
        database,
        payments,
        state,
        config,
        TestRegistry::default(),
        consensus_reader,
    )
    .await
}

async fn open_client_with_registry(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    registry: TestRegistry,
) -> TestClient {
    let consensus_reader = TestConsensusReader::new(state.clone());
    open_client_with_registry_and_reader(
        database,
        payments,
        state,
        config,
        registry,
        consensus_reader,
    )
    .await
}

async fn open_client_with_registry_and_reader(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    registry: TestRegistry,
    consensus_reader: TestConsensusReader,
) -> TestClient {
    open_client_with_registry_reader_and_fee_account(
        database,
        payments,
        state,
        config,
        registry,
        consensus_reader,
        TestFaFeeAccountProvider::default(),
    )
    .await
}

async fn open_client_with_fee_account(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    fa_fee_account_provider: TestFaFeeAccountProvider,
) -> TestClient {
    open_client_with_registry_reader_and_fee_account(
        database,
        payments,
        state.clone(),
        config,
        TestRegistry::default(),
        TestConsensusReader::new(state),
        fa_fee_account_provider,
    )
    .await
}

async fn open_client_with_registry_reader_and_fee_account(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    registry: TestRegistry,
    consensus_reader: TestConsensusReader,
    fa_fee_account_provider: TestFaFeeAccountProvider,
) -> TestClient {
    let feature_pin = registry.feature_pin;
    FaClient::open_inner(
        database,
        FaClientPorts {
            identity: TestIdentity,
            payments,
            registry,
            mg_connector: Arc::new(TestConnector { state, config }),
            consensus_reader,
            fa_fee_account_provider: Arc::new(fa_fee_account_provider),
        },
        test_peer_badge_verifier(),
        Some(setup_payment_keys().public_key()),
        feature_pin,
        Some(guardian_fee_account(31)),
        fedi_decentralized_manifold_environment::ManifoldEnvironment::Production,
    )
    .await
    .expect("open test FA client")
}

async fn open_client_with_verifier(
    database: fedimint_core::db::Database,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    verifier: PeerBadgeVerifier,
) -> TestClient {
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    FaClient::open_inner(
        database,
        FaClientPorts {
            identity: TestIdentity,
            payments,
            registry,
            mg_connector: Arc::new(TestConnector {
                state: state.clone(),
                config,
            }),
            consensus_reader: TestConsensusReader::new(state),
            fa_fee_account_provider: Arc::new(TestFaFeeAccountProvider::default()),
        },
        verifier,
        Some(setup_payment_keys().public_key()),
        None,
        Some(guardian_fee_account(31)),
        fedi_decentralized_manifold_environment::ManifoldEnvironment::Production,
    )
    .await
    .expect("open test FA client with explicit verifier")
}

async fn open_client_with_store(
    store: db::FaStore,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
) -> TestClient {
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    open_client_with_store_and_registry(store, payments, state, config, registry).await
}

async fn open_client_with_store_and_registry(
    store: db::FaStore,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    registry: TestRegistry,
) -> TestClient {
    open_client_with_store_registry_and_fee_account(
        store,
        payments,
        state,
        config,
        registry,
        TestFaFeeAccountProvider::default(),
    )
    .await
}

async fn open_client_with_store_registry_and_fee_account(
    store: db::FaStore,
    payments: TestPayments,
    state: Arc<MgState>,
    config: MgConfig,
    registry: TestRegistry,
    fa_fee_account_provider: TestFaFeeAccountProvider,
) -> TestClient {
    let status = store.load_status(TestIdentity::fa_id()).await.unwrap();
    store.load_guardian_transfer_watch().await;
    let (progress, _) = tokio::sync::watch::channel(status);
    FaClient {
        inner: Arc::new(FaClientInner {
            store,
            ports: FaClientPorts {
                identity: TestIdentity,
                payments,
                registry,
                mg_connector: Arc::new(TestConnector {
                    state: state.clone(),
                    config,
                }),
                consensus_reader: TestConsensusReader::new(state),
                fa_fee_account_provider: Arc::new(fa_fee_account_provider),
            },
            progress,
            run_guard: Arc::new(tokio::sync::Mutex::new(())),
            peer_badge_verifier: test_peer_badge_verifier(),
            setup_payment_publisher: Some(setup_payment_keys().public_key()),
            feature_config_publisher: None,
            guardian_verification_fee_account: Some(guardian_fee_account(31)),
            manifold_environment:
                fedi_decentralized_manifold_environment::ManifoldEnvironment::Production,
            backup_tasks: fedimint_core::task::TaskGroup::new(),
            replacement_checks: replacement_checks::ReplacementChecks::default(),
            backup_shutdown: std::sync::OnceLock::new(),
        }),
    }
}

fn formation(status: &FaStatus) -> &FormationSnapshot {
    match status {
        FaStatus::Formation(snapshot) => snapshot,
        FaStatus::Idle | FaStatus::Recovery { .. } | FaStatus::Formed(_) => {
            panic!("expected active formation")
        }
    }
}

fn formed(status: &FaStatus) -> &crate::FormedFederationSnapshot {
    match status {
        FaStatus::Formed(snapshot) => snapshot,
        FaStatus::Idle | FaStatus::Recovery { .. } | FaStatus::Formation(_) => {
            panic!("expected a formed federation")
        }
    }
}

fn payment_requirements(status: &FaStatus) -> &PaymentRequirements {
    match formation(status).action_required.as_ref() {
        Some(FormationActionRequired::AuthorizePayments(requirements)) => requirements,
        Some(FormationActionRequired::ReplaceGuardians(_)) => {
            panic!("expected payment authorization, found guardian replacement")
        }
        None => panic!("expected aggregate payment authorization"),
    }
}

fn active_recovery(recovery: FaRecovery) -> crate::db::ActiveFormationRecovery {
    match recovery {
        FaRecovery::Formation(recovery) => *recovery,
        FaRecovery::Idle | FaRecovery::Formed(_) => panic!("expected active formation"),
    }
}

fn guardian_replacements(status: &FaStatus) -> &GuardianReplacementRequirements {
    match formation(status).action_required.as_ref() {
        Some(FormationActionRequired::ReplaceGuardians(requirements)) => requirements,
        other => panic!("expected guardian replacement, found {other:?}"),
    }
}

const SEEDED_PURCHASE_ID: &str = "seeded-selected-purchase";

/// Seed a pre-output selected paid purchase whose exact quotes are stored but
/// not yet authorized, as a crash between quoting and self-authorization
/// leaves it.
async fn seed_quoted_selected_purchase(client: &TestClient) -> PaymentRequirements {
    let store = &client.inner.store;
    let formation_id = FormationId(SEEDED_PURCHASE_ID.to_owned());
    let resolved = intent()
        .with_max_total_msats(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE))
        .unwrap()
        .resolve_for_dkg(
            FederationName("Fallback Name".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs() + 120))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    for index in 0..MIN_FEDERATION_SIZE {
        store
            .store_quote(
                &formation_id,
                index,
                signed_quote(
                    usize::from(index),
                    &resolved,
                    [200 + u8::try_from(index).unwrap(); 32],
                ),
            )
            .await
            .unwrap();
    }
    active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap())
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("exact paid aggregate")
}

/// Seed the same purchase after its capped run self-authorized the exact
/// aggregate and before its first wallet call. Resuming reserves and funds
/// exactly these quotes.
async fn seed_authorized_selected_purchase(client: &TestClient) -> PaymentRequirements {
    let requirements = seed_quoted_selected_purchase(client).await;
    authorize_requirements(
        &client.inner.store,
        &FormationId(SEEDED_PURCHASE_ID.to_owned()),
        &requirements,
    )
    .await;
    requirements
}

/// Seed the same purchase after its run reserved the exact aggregate and
/// armed wallet outputs, before polling any output. A test wallet told that a
/// quote is funded or rejected then models an output the crashed run started.
async fn seed_armed_selected_purchase(
    client: &TestClient,
    payment_state: &PaymentState,
) -> PaymentRequirements {
    let requirements = seed_quoted_selected_purchase(client).await;
    let formation_id = FormationId(SEEDED_PURCHASE_ID.to_owned());
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .insert(
            crate::db::payment_reservation_id(&formation_id, &requirements)
                .as_str()
                .to_owned(),
            TestReservation {
                quote_ids: requirements
                    .seats
                    .iter()
                    .map(|seat| seat.quote_id)
                    .collect(),
                started: HashSet::new(),
                terminal: HashSet::new(),
                released: HashSet::new(),
            },
        );
    arm_payment_outputs_for_test(&client.inner.store, &formation_id, &requirements).await;
    requirements
}

/// Record the exact aggregate authorization a capped run writes before its
/// first wallet call.
async fn authorize_requirements(
    store: &db::FaStore,
    formation_id: &FormationId,
    requirements: &PaymentRequirements,
) {
    store
        .authorize_payments(
            formation_id,
            &requirements.authorization_id,
            &requirements
                .seats
                .iter()
                .map(|requirement| QuoteAuthorization {
                    index: requirement.index,
                    quote_id: requirement.quote_id,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
}

/// Mark one post-output row terminal and durably assign it the fresh guardian
/// at `locator(replacement)`, as an applied replacement approval does.
async fn replace_guardian_for_test(
    store: &db::FaStore,
    formation_id: &FormationId,
    index: u16,
    terminal_quote: &SignedResponse<GetQuoteResponse>,
    replacement: usize,
) {
    store
        .mark_replacement_required(formation_id, index, terminal_quote)
        .await
        .unwrap();
    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    let requirements = crate::db::replacement_requirements(formation_id, &recovery.seats)
        .expect("the terminal row requires replacement");
    store
        .replace_guardians(
            formation_id,
            &requirements,
            &[(
                locator(replacement),
                crate::db::MgAdmission::fresh_peer_badge(
                    test_mg_id(replacement),
                    test_mg_id(replacement),
                    test_peer_badge_verifier().provenance().into(),
                    Timestamp(test_now_secs() + 120),
                ),
            )],
            1,
        )
        .await
        .unwrap();
}

/// Authorize, reserve, and arm the wallet-output boundary for an exact
/// aggregate without polling any output, as a crash right after arming
/// leaves it.
async fn arm_payment_outputs_for_test(
    store: &db::FaStore,
    formation_id: &FormationId,
    requirements: &PaymentRequirements,
) {
    authorize_requirements(store, formation_id, requirements).await;
    store
        .record_payment_reservation(
            formation_id,
            &crate::db::payment_reservation_id(formation_id, requirements),
        )
        .await
        .unwrap();
    let lease = store
        .acquire_driver_lease(
            options().lease_duration(),
            options().lease_renewal_duration(),
        )
        .await
        .unwrap();
    lease
        .arm_payment_outputs_started(formation_id, test_peer_badge_verifier().provenance().into())
        .await
        .unwrap();
    store.release_driver_lease(lease).await.unwrap();
}

fn quote_ids(records: &[QuoteRecord]) -> HashSet<QuoteId> {
    records.iter().map(|record| record.quote_id).collect()
}

#[tokio::test]
async fn canonical_policy_order_overrides_wallet_output_order() {
    let second_invite = second_payment_invite();
    let mut expected_members = [
        (
            payment_federation_id(),
            InviteCode(PAYMENT_INVITE.to_owned()),
        ),
        (
            FederationId(
                second_invite
                    .parse::<FedimintInviteCode>()
                    .expect("second invite parses")
                    .federation_id()
                    .to_string(),
            ),
            InviteCode(second_invite.clone()),
        ),
    ];
    expected_members.sort_by(|left, right| left.0.cmp(&right.0));
    let expected_ids = expected_members
        .iter()
        .map(|(federation_id, _)| federation_id.clone())
        .collect::<Vec<_>>();
    let (payments, payment_state) = TestPayments::new();
    payment_state.reverse_payable.store(true, Ordering::SeqCst);
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(
            test_now_secs(),
            &[PAYMENT_INVITE, &second_invite],
        ));
    let client = open_client_with_registry(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry,
    )
    .await;

    let admitted = client
        .admitted_setup_payment_federations(options())
        .await
        .unwrap();
    assert_eq!(
        admitted
            .iter()
            .map(|member| (member.federation_id(), member.invite_code()))
            .collect::<Vec<_>>(),
        expected_members
            .iter()
            .map(|(federation_id, invite_code)| (federation_id, invite_code))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        client
            .select_setup_payment_federation_for_test(options().request_timeout())
            .await
            .unwrap(),
        expected_ids[0]
    );
}

#[tokio::test]
async fn paid_selection_requires_a_nonempty_authenticated_common_set() {
    for candidates in [Vec::new(), vec![setup_payment_event(test_now_secs(), &[])]] {
        let database = MemDatabase::new().into_database();
        let (payments, payment_state) = TestPayments::new();
        let registry = TestRegistry::default();
        *registry.candidates.lock().expect("test lock") = candidates;
        let client = open_client_with_registry(
            database,
            payments,
            Arc::new(MgState::default()),
            MgConfig::paid(),
            registry,
        )
        .await;

        let error = client
            .select_setup_payment_federation_for_test(options().request_timeout())
            .await
            .expect_err("missing or empty policy stops paid selection");
        assert!(matches!(error, FaError::Payment(_)));
        assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn paid_selection_requires_a_wallet_member_of_authenticated_policy() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    payment_state.pay_none.store(true, Ordering::SeqCst);
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    let client = open_client_with_registry(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry,
    )
    .await;

    let error = client
        .select_setup_payment_federation_for_test(options().request_timeout())
        .await
        .expect_err("wallet holdings only filter authenticated policy");
    assert!(matches!(error, FaError::Payment(_)));
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn admitted_payer_listing_includes_a_zero_balance_policy_member() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    payment_state.pay_none.store(true, Ordering::SeqCst);
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;

    let admitted = client
        .admitted_setup_payment_federations(options())
        .await
        .unwrap();
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].federation_id(), &payment_federation_id());
    assert_eq!(
        admitted[0].invite_code(),
        &InviteCode(PAYMENT_INVITE.to_owned())
    );
    assert_eq!(
        payment_state.payable_calls.load(Ordering::SeqCst),
        0,
        "admitted policy listing must not filter on wallet balance"
    );
}

#[tokio::test]
async fn admitted_payer_listing_represents_an_authenticated_empty_stop_set() {
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[]));
    let (payments, payment_state) = TestPayments::new();
    let client = open_client_with_registry(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry,
    )
    .await;

    assert!(
        client
            .admitted_setup_payment_federations(options())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn common_set_high_water_survives_restart_and_rejects_rollback() {
    let database = MemDatabase::new().into_database();
    let now = test_now_secs();
    let current = setup_payment_event(now, &[PAYMENT_INVITE]);
    let registry = TestRegistry::default();
    registry.candidates.lock().expect("test lock").push(current);
    let (payments, _) = TestPayments::new();
    let client = open_client_with_registry(
        database.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry,
    )
    .await;
    assert_eq!(
        client
            .select_setup_payment_federation_for_test(options().request_timeout())
            .await
            .expect("current authenticated set selects"),
        payment_federation_id()
    );
    drop(client);

    let rollback_registry = TestRegistry::default();
    rollback_registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(now - 1, &[]));
    let (payments, _) = TestPayments::new();
    let reopened = open_client_with_registry(
        database.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        rollback_registry.clone(),
    )
    .await;
    assert_eq!(
        reopened
            .select_setup_payment_federation_for_test(options().request_timeout())
            .await
            .expect("rollback cannot replace last-known-good policy"),
        payment_federation_id()
    );

    rollback_registry.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        reopened
            .select_setup_payment_federation_for_test(options().request_timeout())
            .await
            .expect("publisher or relay outage retains non-expiring policy"),
        payment_federation_id()
    );
}

#[tokio::test]
async fn malformed_newer_common_set_preserves_durable_last_known_good() {
    let database = MemDatabase::new().into_database();
    let now = test_now_secs();
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(now, &[PAYMENT_INVITE]));
    let (payments, _) = TestPayments::new();
    let client = open_client_with_registry(
        database.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry,
    )
    .await;
    client
        .select_setup_payment_federation_for_test(options().request_timeout())
        .await
        .expect("initial policy selects");
    drop(client);

    let malformed_registry = TestRegistry::default();
    malformed_registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_raw_event(now + 1, "not-json"));
    let (payments, _) = TestPayments::new();
    let reopened = open_client_with_registry(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        malformed_registry,
    )
    .await;

    assert_eq!(
        reopened
            .select_setup_payment_federation_for_test(options().request_timeout())
            .await
            .expect("malformed update cannot replace last-known-good"),
        payment_federation_id()
    );
}

#[tokio::test]
async fn newer_empty_common_set_replaces_older_nonempty_set() {
    let database = MemDatabase::new().into_database();
    let now = test_now_secs();
    let registry = TestRegistry::default();
    *registry.candidates.lock().expect("test lock") = vec![
        setup_payment_event(now + 1, &[]),
        setup_payment_event(now, &[PAYMENT_INVITE]),
    ];
    let (payments, _) = TestPayments::new();
    let client = open_client_with_registry(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry,
    )
    .await;

    assert!(matches!(
        client
            .select_setup_payment_federation_for_test(options().request_timeout())
            .await,
        Err(FaError::Payment(_))
    ));
}

#[tokio::test]
async fn daemon_rejection_of_selected_common_set_member_is_quote_failure() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let state = Arc::new(MgState::default());
    let client = open_client(
        database,
        payments,
        state.clone(),
        MgConfig {
            reject_quote: true,
            ..MgConfig::paid()
        },
    )
    .await;

    let error = client
        .create_at(intent(), locators(), options())
        .await
        .expect_err("daemon-local policy rejection is actionable quote failure");
    assert!(matches!(
        &error,
        FaError::Mg(MgFailure {
            operation: MgOperation::GetQuote,
            cause: MgCause::Other,
            ..
        })
    ));
    assert_eq!(
        state.quote_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test]
async fn authenticated_common_set_selection_is_sent_in_paid_quotes() {
    let (payments, _) = TestPayments::new();
    let state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        state.clone(),
        MgConfig::paid(),
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .expect("authenticated common-set member funds paid quote");
    let records = state.quote_records.lock().expect("test lock");
    assert_eq!(records.len(), usize::from(MIN_FEDERATION_SIZE));
    assert!(
        records.iter().all(|record| {
            record.payment_federation_id.as_ref() == Some(&payment_federation_id())
        })
    );
}

#[tokio::test]
async fn intent_and_locator_validation_precede_external_calls() {
    for size in [MIN_FEDERATION_SIZE - 1, MAX_FEDERATION_SIZE_EXCLUSIVE] {
        assert!(matches!(
            FormationIntent::new(
                None,
                FederationSize(size),
                PlanPreference::InfiniteBestEffort,
                fedimintd_version_range(),
            ),
            Err(FaError::InvalidIntent(_))
        ));
    }
    assert!(
        FormationIntent::new(
            None,
            FederationSize(MAX_FEDERATION_SIZE_EXCLUSIVE - 1),
            PlanPreference::InfiniteBestEffort,
            fedimintd_version_range(),
        )
        .is_ok()
    );

    for name in [
        String::new(),
        "   ".to_owned(),
        "has\ncontrol".to_owned(),
        "x".repeat(129),
    ] {
        assert!(matches!(
            FormationIntent::new(
                Some(FederationName(name)),
                FederationSize(MIN_FEDERATION_SIZE),
                PlanPreference::InfiniteBestEffort,
                fedimintd_version_range(),
            ),
            Err(FaError::InvalidIntent(_))
        ));
    }

    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let acquisition_started = Arc::new(Notify::new());
    let acquisition_proceed = Arc::new(Notify::new());
    client
        .inner
        .store
        .set_lease_acquisition_hook(acquisition_started.clone(), acquisition_proceed.clone());
    acquisition_proceed.notify_one();

    let too_few = locators().into_iter().take(6).collect();
    assert!(matches!(
        client.create_at(intent(), too_few, options()).await,
        Err(FaError::InvalidManifoldGuardians(_))
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert!(matches!(
        client
            .inner
            .store
            .load_recovery(TestIdentity.public_key().unwrap())
            .await
            .unwrap(),
        FaRecovery::Idle
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), acquisition_started.notified())
            .await
            .is_err(),
        "pure validation must not attempt lease acquisition"
    );
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);

    let mut outside_request = approval_at(&intent(), locators());
    outside_request.fedimintd_dkg_version = "0.11.0+fedi"
        .parse::<FedimintdVersion>()
        .expect("version parses")
        .dkg_version();
    assert!(matches!(
        client
            .pay_and_create(
                intent(),
                outside_request,
                payment_federation_id(),
                options()
            )
            .await,
        Err(FaError::InvalidIntent(_))
    ));
    assert_eq!(mg_state.availability_calls.load(Ordering::SeqCst), 0);
}

/// The deployment bootstrap: the first federation forms before any ecash to
/// pay for it exists, so an FA with no setup-payment publisher forms against
/// MGs offering their seats at zero, and never asks its wallet for anything.
#[tokio::test]
async fn an_fa_that_cannot_pay_forms_against_seats_offered_at_zero() {
    let (payments, payment_state) = TestPayments::new();
    let client = open_client_that_cannot_pay(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    let status = client.status();
    assert_formed_test_invite(&formed(&status).federation_invite);
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

/// The wallet states the protocol it settled under, and the FA compares it
/// against the quote's signed terms: funds locked under a generation the quote
/// did not name never reach a `CreateSeat`.
#[tokio::test]
async fn a_payment_settled_under_the_wrong_generation_is_never_presented() {
    let (payments, payment_state) = TestPayments::new();
    payment_state
        .settle_wrong_generation
        .store(true, Ordering::SeqCst);
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;

    let error = client
        .create_at(intent(), locators(), options())
        .await
        .expect_err("a payment that disagrees with the quote is not presented");
    assert!(
        matches!(&error, FaError::ManifoldGuardian { message, .. }
            if message.contains("payment generation did not match")),
        "unexpected error: {error:?}"
    );
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn default_name_final_status_and_formed_reconciliation_are_typed() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    let unnamed = FormationIntent::new(
        None,
        FederationSize(MIN_FEDERATION_SIZE),
        PlanPreference::InfiniteBestEffort,
        fedimintd_version_range(),
    )
    .unwrap();
    client
        .create_at(unnamed, locators(), options())
        .await
        .unwrap();

    let formed_status = client.status();
    let snapshot = formed(&formed_status);
    assert_eq!(snapshot.freshness, FormationFreshness::Fresh);
    assert!(snapshot.backup_eligible);
    assert_formed_test_invite(&snapshot.federation_invite);
    let generated_name = snapshot
        .federation_name
        .clone()
        .expect("a formation names its federation");
    assert_eq!(generated_name.0.split_whitespace().count(), 2);

    let json = serde_json::to_value(&formed_status).unwrap();
    assert_eq!(json["formed"]["federation_name"], generated_name.0);
    assert!(json["formed"].get("phase").is_none());
    assert_eq!(
        serde_json::from_value::<FaStatus>(json).unwrap(),
        formed_status
    );

    let quote_calls = mg_state.quote_calls.load(Ordering::SeqCst);
    let create_calls = mg_state.create_calls.load(Ordering::SeqCst);
    let status_calls = mg_state.status_calls.load(Ordering::SeqCst);
    let invite_calls = mg_state.invite_calls.load(Ordering::SeqCst);
    let connect_calls = mg_state.connect_calls.load(Ordering::SeqCst);
    mg_state
        .connect_failures_remaining
        .store(usize::MAX, Ordering::SeqCst);
    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;
    let reloaded_status = reopened.status();
    let reloaded = formed(&reloaded_status);
    assert_eq!(reloaded.freshness, FormationFreshness::Unsynced);
    assert_eq!(reloaded.federation_name.as_ref(), Some(&generated_name));

    reopened.resume().await.unwrap();
    let reconciled_status = reopened.status();
    let reconciled = formed(&reconciled_status);
    assert_eq!(reconciled.freshness, FormationFreshness::Fresh);
    // Reconciliation takes the name from consensus, which the test reader
    // fixes.
    assert_eq!(
        reconciled.federation_name.as_ref(),
        Some(&crate::FederationName("Test Federation".to_owned()))
    );
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), quote_calls);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), create_calls);
    assert_eq!(mg_state.status_calls.load(Ordering::SeqCst), status_calls);
    assert_eq!(mg_state.invite_calls.load(Ordering::SeqCst), invite_calls);
    assert_eq!(mg_state.connect_calls.load(Ordering::SeqCst), connect_calls);
}

#[tokio::test]
async fn an_already_started_reply_resumes_through_status_instead_of_stranding_formation() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .report_dkg_already_started
        .store(true, Ordering::SeqCst);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    formed(&client.status());
    assert_eq!(
        mg_state.start_callbacks.lock().expect("test lock").len(),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

/// Stop a formation after it published its metadata, and mark it formed
/// in place as builds before the formed record did.
async fn legacy_formed_formation(
    database: Database,
    payments: TestPayments,
    mg_state: Arc<MgState>,
) -> crate::FormationSnapshot {
    let reader = TestConsensusReader::new(mg_state.clone());
    reader.force_value("{}");
    let client =
        open_client_with_reader(database, payments, mg_state, MgConfig::given_away(), reader).await;
    assert!(matches!(
        client.create_at(intent(), locators(), options()).await,
        Err(FaError::Timeout(_))
    ));
    assert_eq!(
        formation(&client.status()).phase,
        FormationPhase::PublishingSeatBindings
    );
    assert_eq!(
        formation(&client.status()).guardian_source,
        crate::GuardianSource::VerifiedSelection
    );
    let snapshot = formation(&client.status()).clone();
    client.inner.store.mark_formation_formed_for_test().await;
    snapshot
}

#[tokio::test]
async fn formed_formation_record_from_an_older_build_converts_on_load() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let legacy =
        legacy_formed_formation(database.clone(), payments.clone(), mg_state.clone()).await;
    let create_calls = mg_state.create_calls.load(Ordering::SeqCst);

    let reopened = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    let status = reopened.status();
    let snapshot = formed(&status);
    assert_eq!(snapshot.freshness, FormationFreshness::Unsynced);
    assert_eq!(snapshot.seats.len(), usize::from(MIN_FEDERATION_SIZE));
    assert_eq!(snapshot.formation_id, legacy.formation_id);
    assert_eq!(
        Some(&snapshot.federation_invite),
        legacy.invite_code.as_ref()
    );
    assert!(snapshot.federation_name.is_some());
    assert!(!reopened.inner.store.has_formation_record_for_test().await);
    // The converted record was never published, so its first backup is
    // generation 1.
    assert_eq!(
        reopened
            .inner
            .store
            .backup_payload()
            .await
            .unwrap()
            .payload
            .snapshot_generation,
        1
    );
    let formation_id = snapshot.formation_id.clone();
    drop(reopened);

    // The conversion is durable: a second load reads the formed record.
    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;
    assert_eq!(formed(&reopened.status()).formation_id, formation_id);

    *mg_state.meta_consensus_raw.lock().unwrap() = None;
    reopened.resume().await.unwrap();
    assert_eq!(
        formed(&reopened.status()).freshness,
        FormationFreshness::Fresh
    );
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), create_calls);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn inconsistent_formed_storage_is_rejected_before_status_publication() {
    use crate::db::FormedFact;

    for missing_fact in [
        FormedFact::SeatCount,
        FormedFact::InviteCode,
        FormedFact::SignedQuote,
        FormedFact::SeatId,
        FormedFact::GuardianFeeAccount,
        FormedFact::GuardianCode,
    ] {
        let database = MemDatabase::new().into_database();
        let (payments, _) = TestPayments::new();
        let mg_state = Arc::new(MgState::default());
        legacy_formed_formation(database.clone(), payments.clone(), mg_state.clone()).await;
        let store = FaStore::new(database.clone());
        store.remove_formed_fact_for_test(missing_fact).await;
        drop(store);

        let reopened = FaClient::open(
            database.clone(),
            TestIdentity,
            payments,
            TestRegistry::default(),
            TestConnector {
                state: mg_state.clone(),
                config: MgConfig::given_away(),
            },
            test_peer_badge_verifier(),
            TestConsensusReader::new(mg_state),
            TestFaFeeAccountProvider::default(),
        )
        .await;
        assert!(
            matches!(reopened, Err(FaError::Storage(_))),
            "corrupted terminal fact {missing_fact:?} was accepted"
        );
        // A failed conversion leaves the old record for a fixed build.
        assert!(FaStore::new(database).has_formation_record_for_test().await);
    }
}

#[tokio::test]
async fn record_dkg_complete_rejects_incomplete_seats_without_changing_recovery_state() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    // Guardians that disagree on the federation stop the formation before
    // its DKG completes.
    mg_state.disagreeing_invite.store(true, Ordering::SeqCst);
    let client = open_client(database, payments, mg_state, MgConfig::given_away()).await;
    client
        .create_at(intent(), locators(), options())
        .await
        .expect_err("guardians that disagree on the federation do not form it");
    let formation_id = formation(&client.status()).formation_id.clone();
    client
        .inner
        .store
        .remove_first_guardian_code_for_test()
        .await;

    assert!(matches!(
        client
            .inner
            .store
            .record_dkg_complete(&formation_id, test_invite(0))
            .await,
        Err(FaError::Storage(_))
    ));
    let status = client
        .inner
        .store
        .load_status(TestIdentity::fa_id())
        .await
        .unwrap();
    assert_eq!(formation(&status).phase, FormationPhase::PreparingDkg);
    assert!(formation(&status).invite_code.is_none());
}

#[tokio::test]
async fn formation_rejects_disagreeing_final_federation_identities() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state.disagreeing_invite.store(true, Ordering::SeqCst);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;

    assert!(matches!(
        client
            .create_at(intent(), locators(), options())
            .await,
        Err(FaError::InvalidManifoldGuardians(message))
            if message.contains("different federation identities")
    ));
    assert_eq!(
        formation(&client.status()).phase,
        FormationPhase::PreparingDkg
    );
    assert!(formation(&client.status()).invite_code.is_none());
}

#[tokio::test]
async fn concurrent_driver_is_rejected() {
    let (payments, _) = TestPayments::new();
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let _guard = client.inner.run_guard.lock().await;
    assert!(matches!(client.resume().await, Err(FaError::Busy)));
}

#[tokio::test]
async fn separately_opened_clients_share_one_database_driver_lease() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let first = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let second = open_client(database, payments, mg_state, MgConfig::paid()).await;
    payment_state.block_recovery.store(true, Ordering::SeqCst);
    let recovery_started = payment_state.recovery_started.notified();
    let operation = tokio::spawn(async move {
        first
            .create_at(intent(), locators(), long_request_options())
            .await
    });
    recovery_started.await;

    assert!(matches!(second.resume().await, Err(FaError::Busy)));
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
}

fn test_driver_run<'a>(
    lease: &'a db::DriverLease,
    deadline: fedimint_core::runtime::Instant,
    request_timeout: Duration,
) -> crate::formation::DriverRun<'a> {
    crate::formation::DriverRun::new(
        FormationRunOptions::new(crate::FormationRunOptionsConfig {
            poll_interval: Duration::from_millis(1),
            run_timeout: Duration::from_secs(2),
            request_timeout,
        })
        .unwrap(),
        deadline,
        lease,
    )
}

/// The lease of a killed client, with the durations of a real run: 15 seconds
/// of run timeout and the default grace of 60.
#[tokio::test]
async fn a_killed_clients_lease_keeps_a_second_client_out_until_it_ends() {
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(MemDatabase::new().into_database(), clock);
    let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        run_timeout: Duration::from_secs(15),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(options.lease_duration(), Duration::from_secs(75));
    assert_eq!(options.lease_renewal_duration(), Duration::from_secs(75));
    let acquire =
        || store.acquire_driver_lease(options.lease_duration(), options.lease_renewal_duration());

    // A killed process never runs the destructor that releases its lease.
    std::mem::forget(acquire().await.unwrap());

    now.store(1_074, Ordering::SeqCst);
    assert!(matches!(acquire().await, Err(FaError::Busy)));
    now.store(1_075, Ordering::SeqCst);
    let second = acquire().await.unwrap();
    second.renew().await.unwrap();
}

#[test]
fn a_test_lease_grace_changes_both_lease_durations() {
    let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        run_timeout: Duration::from_secs(40),
        request_timeout: Duration::from_secs(10),
        ..Default::default()
    })
    .unwrap()
    .with_test_lease_grace(Duration::from_secs(5))
    .unwrap();
    assert_eq!(options.lease_duration(), Duration::from_secs(45));
    assert_eq!(options.lease_renewal_duration(), Duration::from_secs(15));
}

#[tokio::test]
async fn stalled_driver_is_fenced_after_lease_takeover() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let old = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();

    // Model a suspended future: its monotonic deadline can be recreated by
    // buggy caller code, but its database lease expires while it is not running.
    now.store(1_006, Ordering::SeqCst);
    let _replacement = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    let factories = AtomicUsize::new(0);
    let effects = AtomicUsize::new(0);
    let result = test_driver_run(
        &old,
        fedimint_core::runtime::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(5),
    )
    .call("test external effect", || {
        factories.fetch_add(1, Ordering::SeqCst);
        Ok(async {
            effects.fetch_add(1, Ordering::SeqCst);
        })
    })
    .await;

    assert!(matches!(result, Err(FaError::Busy)));
    assert_eq!(factories.load(Ordering::SeqCst), 0);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn takeover_after_factory_is_fenced_before_future_polling() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(7_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let old = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    let factory_started = Arc::new(Notify::new());
    let (takeover_done_tx, takeover_done_rx) = std::sync::mpsc::channel();
    let takeover = {
        let factory_started = factory_started.clone();
        let now = now.clone();
        let store = store.clone();
        tokio::spawn(async move {
            factory_started.notified().await;
            now.store(7_006, Ordering::SeqCst);
            let replacement = store
                .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
                .await
                .unwrap();
            takeover_done_tx.send(()).unwrap();
            replacement
        })
    };
    let factories = AtomicUsize::new(0);
    let effects = AtomicUsize::new(0);
    let run = test_driver_run(
        &old,
        fedimint_core::runtime::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(5),
    );

    let result = run
        .call("test construction-to-poll fence", || {
            factories.fetch_add(1, Ordering::SeqCst);
            factory_started.notify_one();
            takeover_done_rx.recv().unwrap();
            Ok(async {
                effects.fetch_add(1, Ordering::SeqCst);
            })
        })
        .await;

    assert!(matches!(result, Err(FaError::Busy)));
    assert_eq!(factories.load(Ordering::SeqCst), 1);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    takeover.await.unwrap().renew().await.unwrap();
}

#[tokio::test]
async fn forward_clock_jump_fences_old_driver_before_external_effect() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(2_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let old = store
        .acquire_driver_lease(Duration::from_secs(600), Duration::from_secs(90))
        .await
        .unwrap();

    // Cross the current 2,090 expiry without crossing the 2,600 maximum.
    now.store(2_200, Ordering::SeqCst);
    let factories = AtomicUsize::new(0);
    let effects = AtomicUsize::new(0);
    let result = test_driver_run(
        &old,
        fedimint_core::runtime::Instant::now() + Duration::from_secs(600),
        Duration::from_secs(30),
    )
    .call("test value-moving effect", || {
        factories.fetch_add(1, Ordering::SeqCst);
        Ok(async {
            effects.fetch_add(1, Ordering::SeqCst);
        })
    })
    .await;

    assert!(matches!(result, Err(FaError::Busy)));
    assert_eq!(factories.load(Ordering::SeqCst), 0);
    assert_eq!(effects.load(Ordering::SeqCst), 0);

    let replacement = store
        .acquire_driver_lease(Duration::from_secs(600), Duration::from_secs(90))
        .await
        .unwrap();
    store.release_driver_lease(old).await.unwrap();
    replacement.renew().await.unwrap();
}

#[tokio::test]
async fn takeover_during_lease_renewal_returns_busy_without_polling_effect() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(4_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let old = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(4))
        .await
        .unwrap();
    now.store(4_003, Ordering::SeqCst);
    let renewal_read = Arc::new(Notify::new());
    let allow_commit = Arc::new(Notify::new());
    store.set_lease_renewal_commit_hook(renewal_read.clone(), allow_commit.clone());
    let factories = Arc::new(AtomicUsize::new(0));
    let effects = Arc::new(AtomicUsize::new(0));
    let operation = {
        let factories = factories.clone();
        let effects = effects.clone();
        tokio::spawn(async move {
            test_driver_run(
                &old,
                fedimint_core::runtime::Instant::now() + Duration::from_secs(30),
                Duration::from_secs(5),
            )
            .call("test conflicting takeover", || {
                factories.fetch_add(1, Ordering::SeqCst);
                Ok(async move {
                    effects.fetch_add(1, Ordering::SeqCst);
                })
            })
            .await
        })
    };
    renewal_read.notified().await;

    now.store(4_005, Ordering::SeqCst);
    let replacement = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(4))
        .await
        .unwrap();
    allow_commit.notify_one();

    assert!(matches!(operation.await.unwrap(), Err(FaError::Busy)));
    assert_eq!(factories.load(Ordering::SeqCst), 0);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    tokio::task::yield_now().await;
    replacement.renew().await.unwrap();
}

#[tokio::test]
async fn takeover_during_lease_release_returns_busy_without_removing_replacement() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(5_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let old = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(4))
        .await
        .unwrap();
    let release_read = Arc::new(Notify::new());
    let allow_release = Arc::new(Notify::new());
    store.set_lease_release_commit_hook(release_read.clone(), allow_release.clone());
    let release = {
        let store = store.clone();
        tokio::spawn(async move { store.release_driver_lease(old).await })
    };
    release_read.notified().await;

    now.store(5_005, Ordering::SeqCst);
    let replacement = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(4))
        .await
        .unwrap();
    allow_release.notify_one();

    assert!(matches!(release.await.unwrap(), Err(FaError::Busy)));
    replacement.renew().await.unwrap();
}

#[test]
fn lease_commit_errors_are_mapped_by_retryability() {
    assert!(matches!(
        db::map_lease_commit_error(fedimint_core::db::DatabaseError::SnapshotTooOld(Box::new(
            std::io::Error::other("test snapshot")
        ))),
        FaError::Busy
    ));
    assert!(matches!(
        db::map_lease_commit_error(fedimint_core::db::DatabaseError::TransactionConsumed),
        FaError::Storage(message) if message == "FA driver lease database commit failed"
    ));
}

#[test]
fn formation_autocommit_errors_are_mapped_by_failure_kind() {
    assert!(matches!(
        db::map_formation_tx_error(fedimint_core::db::AutocommitError::CommitFailed {
            attempts: 10,
            last_error: fedimint_core::db::DatabaseError::TransactionConsumed,
        }),
        FaError::Storage(message) if message == "updating FA formation transaction failed"
    ));
    assert!(matches!(
        db::map_formation_tx_error(fedimint_core::db::AutocommitError::CommitFailed {
            attempts: 10,
            last_error: fedimint_core::db::DatabaseError::WriteConflict,
        }),
        FaError::Storage(message) if message == "updating FA formation transaction failed"
    ));
    assert!(matches!(
        db::map_formation_tx_error(fedimint_core::db::AutocommitError::ClosureError {
            attempts: 1,
            error: FaError::Busy,
        }),
        FaError::Busy
    ));
}

#[tokio::test]
async fn setup_policy_takeover_between_registry_and_wallet_fences_wallet_call() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(6_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let (payments, payment_state) = TestPayments::new();
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    registry.block_fetch.store(true, Ordering::SeqCst);
    let fetch_started = registry.fetch_started.clone();
    let fetch_continue = registry.fetch_continue.clone();
    let client = open_client_with_store_and_registry(
        store.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry,
    )
    .await;
    let old = store
        .acquire_driver_lease(Duration::from_secs(600), Duration::from_secs(90))
        .await
        .unwrap();
    let operation = tokio::spawn(async move {
        let run = crate::formation::DriverRun::new(
            options(),
            fedimint_core::runtime::Instant::now() + Duration::from_secs(600),
            &old,
        );
        client
            .payable_setup_payment_federations(run)
            .await
            .map(|_| ())
    });
    fetch_started.notified().await;

    now.store(6_100, Ordering::SeqCst);
    let replacement = store
        .acquire_driver_lease(Duration::from_secs(600), Duration::from_secs(90))
        .await
        .unwrap();
    let newer_event = setup_payment_event(test_now_secs() + 1, &[]);
    store
        .store_setup_payment_federations_event(newer_event.clone())
        .await
        .unwrap();
    fetch_continue.notify_one();

    assert!(matches!(operation.await.unwrap(), Err(FaError::Busy)));
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        store
            .load_setup_payment_federations_event()
            .await
            .expect("durable setup-payment high-water")
            .id,
        newer_event.id
    );
    replacement.renew().await.unwrap();
}

#[tokio::test]
async fn taken_over_client_cannot_continue_from_a_stalled_wallet_call() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(10_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let (payments, payment_state) = TestPayments::new();
    let client = open_client_with_store(
        store.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    payment_state.block_recovery.store(true, Ordering::SeqCst);
    let recovery_started = payment_state.recovery_started.notified();
    let operation =
        tokio::spawn(async move { client.create_at(intent(), locators(), options()).await });
    recovery_started.await;

    now.store(10_100, Ordering::SeqCst);
    let replacement = store
        .acquire_driver_lease(
            options().lease_duration(),
            options().lease_renewal_duration(),
        )
        .await
        .unwrap();
    payment_state.block_recovery.store(false, Ordering::SeqCst);
    payment_state.recovery_continue.notify_waiters();

    assert!(matches!(operation.await.unwrap(), Err(FaError::Busy)));
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    tokio::task::yield_now().await;
    replacement.renew().await.unwrap();
}

#[tokio::test]
async fn lease_acquisition_delay_consumes_the_existing_run_deadline() {
    let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_millis(1),
        run_timeout: Duration::from_millis(1),
        request_timeout: Duration::from_secs(1),
    })
    .unwrap();
    let store = db::FaStore::new(MemDatabase::new().into_database());
    let acquisition_started = Arc::new(Notify::new());
    let allow_acquisition = Arc::new(Notify::new());
    store.set_lease_acquisition_hook(acquisition_started.clone(), allow_acquisition.clone());
    let operation = {
        let store = store.clone();
        tokio::spawn(async move { crate::formation::start_driver_run(&store, options).await })
    };
    acquisition_started.notified().await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    allow_acquisition.notify_one();
    let (deadline, lease) = operation.await.unwrap().unwrap();
    let factories = AtomicUsize::new(0);

    let result = test_driver_run(&lease, deadline, options.request_timeout())
        .call("test delayed acquisition", || {
            factories.fetch_add(1, Ordering::SeqCst);
            Ok(async {})
        })
        .await;

    assert!(matches!(result, Err(FaError::Timeout(_))));
    assert_eq!(factories.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn initialized_formation_reloads_as_unsynced_typed_status() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("formation1".to_owned()),
            resolved_intent_with_size(FederationSize(1)),
            vec![selected_initial_seat(0, test_now_secs() + 120)],
            None,
            None,
        )
        .await
        .unwrap();

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let status = reopened.status();
    let snapshot = formation(&status);
    assert_eq!(snapshot.formation_id, FormationId("formation1".to_owned()));
    assert_eq!(snapshot.phase, FormationPhase::Preparing);
    assert_eq!(snapshot.freshness, FormationFreshness::Unsynced);
    assert_eq!(snapshot.seats[0].freshness, FormationFreshness::Unsynced);
    assert_eq!(snapshot.seats[0].phase, SeatPhase::Selected);
}

#[tokio::test]
async fn persisted_formation_rejects_a_different_identity_before_observation() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("ownedformation".to_owned()),
            resolved_intent_with_size(FederationSize(1)),
            vec![selected_initial_seat(0, test_now_secs() + 120)],
            None,
            None,
        )
        .await
        .unwrap();

    let reopened = FaClient::open(
        database,
        OtherIdentity,
        payments,
        TestRegistry::default(),
        TestConnector {
            state: mg_state.clone(),
            config: MgConfig::paid(),
        },
        test_peer_badge_verifier(),
        TestConsensusReader::new(mg_state),
        TestFaFeeAccountProvider::default(),
    )
    .await;
    assert!(
        matches!(reopened, Err(FaError::Storage(message)) if message.contains("different identity"))
    );
}

#[tokio::test]
async fn current_storage_requires_selected_mode_and_output_tombstone_fields() {
    let (payments, _) = TestPayments::new();
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("required-schema-fields".to_owned()),
            resolved_intent_with_size(FederationSize(1)),
            vec![selected_initial_seat(0, test_now_secs() + 120)],
            None,
            None,
        )
        .await
        .unwrap();

    for field in [
        "creation_mode",
        "payment_authorization_recorded",
        "payment_reservation_id",
        "payment_outputs_started",
    ] {
        assert!(
            client
                .inner
                .store
                .rejects_missing_recovery_field_for_test(field)
                .await,
            "schema 11 must reject a missing {field}"
        );
    }
}

#[tokio::test]
async fn schema_12_rows_keep_their_tagged_shape_and_pinned_rows_require_reset() {
    let (payments, _) = TestPayments::new();
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let store = &client.inner.store;
    store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("tagged-schema-11".to_owned()),
            ResolvedFormationIntent {
                max_total_msats: Some(1_000),
                ..resolved_intent_with_size(FederationSize(1))
            },
            vec![selected_initial_seat(0, test_now_secs() + 120)],
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();

    // Schema 11 releases also wrote the payer under the selected creation
    // mode and the admission under its peer-badge tag.
    let (formation, seat) = store.raw_formation_rows_for_test().await;
    assert_eq!(formation["schema_version"], 12);
    assert_eq!(
        formation["creation_mode"],
        serde_json::json!({"selected": {"payment_federation_id": payment_federation_id().0}})
    );
    assert_eq!(
        seat["admission"]["peer_badge"]["fman_id"],
        test_mg_id(0).to_hex()
    );
    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    assert_eq!(
        recovery.payment_federation_id,
        Some(payment_federation_id())
    );
    assert_eq!(recovery.seats[0].admission.mg_id(), test_mg_id(0));

    store.mark_formation_pinned_for_test().await;
    let Err(FaError::Storage(message)) = store.load_recovery(TestIdentity::fa_id()).await else {
        panic!("a pinned formation must not load");
    };
    assert!(
        message.contains("pinned") && message.contains("reset"),
        "{message}"
    );
}

#[tokio::test]
async fn a_schema_11_formation_migrates_to_environment_only_provenance() {
    let (payments, _) = TestPayments::new();
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let store = &client.inner.store;
    store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("schema-11-provenance".to_owned()),
            ResolvedFormationIntent {
                max_total_msats: Some(1_000),
                ..resolved_intent_with_size(FederationSize(1))
            },
            vec![selected_initial_seat(0, test_now_secs() + 120)],
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    // Schema 11 stored the removed profile revision inside the provenance.
    let (mut formation, mut seat) = store.raw_formation_rows_for_test().await;
    formation["schema_version"] = 11.into();
    seat["admission"]["peer_badge"]["verifier_provenance"] =
        serde_json::json!({"staging": {"profile_revision": 9}});
    store
        .replace_raw_formation_rows_for_test(&formation, &seat)
        .await;

    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    assert_eq!(recovery.seats[0].admission.mg_id(), test_mg_id(0));
    let (migrated_formation, migrated_seat) = store.raw_formation_rows_for_test().await;
    assert_eq!(migrated_formation["schema_version"], 12);
    assert_eq!(
        migrated_seat["admission"]["peer_badge"]["verifier_provenance"],
        serde_json::json!("staging")
    );
    let mut expected_seat = seat.clone();
    expected_seat["admission"]["peer_badge"]["verifier_provenance"] = "staging".into();
    assert_eq!(migrated_seat, expected_seat, "only the provenance changes");

    // A second load finds schema 12 and changes nothing.
    store.load_recovery(TestIdentity::fa_id()).await.unwrap();
    assert_eq!(
        store.raw_formation_rows_for_test().await,
        (migrated_formation, migrated_seat)
    );
}

#[test]
fn older_saved_admissions_without_badge_holders_still_decode() {
    let admission = crate::db::MgAdmission::fresh_peer_badge(
        test_mg_id(0),
        test_mg_id(1),
        test_peer_badge_verifier().provenance().into(),
        Timestamp(123),
    );
    let mut stored = crate::db::admission_row_for_test(&admission);
    stored["peer_badge"]
        .as_object_mut()
        .unwrap()
        .remove("holder");
    let legacy = crate::db::admission_from_row_for_test(stored).unwrap();
    assert_eq!(legacy.holder(), None);
    assert_eq!(legacy.mg_id(), admission.mg_id());
    assert_eq!(
        legacy.requires_effect_authorization(),
        admission.requires_effect_authorization()
    );
}

#[tokio::test]
async fn accepting_one_seat_preserves_a_sibling_journaled_quote() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("twoseatinterleaving".to_owned());
    let intent = ResolvedFormationIntent {
        max_total_msats: Some(1_000),
        ..resolved_intent_with_size(FederationSize(2))
    };
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            intent.clone(),
            vec![
                selected_initial_seat(0, test_now_secs() + 120),
                selected_initial_seat(1, test_now_secs() + 120),
            ],
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    let first_quote = signed_quote(0, &intent, [21; 32]);
    let second_quote = signed_quote(1, &intent, [22; 32]);
    client
        .inner
        .store
        .store_quote(&formation_id, 0, first_quote.clone())
        .await
        .unwrap();
    client
        .inner
        .store
        .store_quote(&formation_id, 1, second_quote.clone())
        .await
        .unwrap();
    let requirements = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    )
    .payment_requirements(TestIdentity::fa_id())
    .unwrap()
    .expect("exact paid aggregate");
    arm_payment_outputs_for_test(&client.inner.store, &formation_id, &requirements).await;
    client
        .inner
        .store
        .record_seat_accepted(
            &formation_id,
            0,
            SeatId::from(QuoteId([0x01; 32])),
            guardian_fee_account(32),
        )
        .await
        .unwrap();

    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(recovery.seats[0].signed_quote, Some(first_quote));
    assert_eq!(recovery.seats[1].signed_quote, Some(second_quote));
    assert_eq!(
        recovery.snapshot.seats[0].seat_id,
        Some(SeatId::from(QuoteId([0x01; 32])))
    );
    assert!(recovery.snapshot.seats[1].seat_id.is_none());
}

#[tokio::test]
async fn concurrent_two_seat_acceptance_retries_and_derives_completion_from_durable_siblings() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let store = &client.inner.store;
    let formation_id = FormationId("concurrentseatacceptance".to_owned());
    let intent = ResolvedFormationIntent {
        max_total_msats: Some(1_000),
        ..resolved_intent_with_size(FederationSize(2))
    };
    store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            intent.clone(),
            vec![
                selected_initial_seat(0, test_now_secs() + 120),
                selected_initial_seat(1, test_now_secs() + 120),
            ],
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    for index in 0..2 {
        store
            .store_quote(
                &formation_id,
                index,
                signed_quote(
                    usize::from(index),
                    &intent,
                    [40 + u8::try_from(index).unwrap(); 32],
                ),
            )
            .await
            .unwrap();
    }

    let requirements = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap())
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("exact paid aggregate");
    arm_payment_outputs_for_test(store, &formation_id, &requirements).await;
    store.set_next_formation_commit_barrier(2);
    let (first, second) = tokio::time::timeout(EVENTUALLY, async {
        tokio::join!(
            store.record_seat_accepted(
                &formation_id,
                0,
                SeatId::from(QuoteId([0x02; 32])),
                guardian_fee_account(32),
            ),
            store.record_seat_accepted(
                &formation_id,
                1,
                SeatId::from(QuoteId([0x03; 32])),
                guardian_fee_account(33),
            ),
        )
    })
    .await
    .expect("forced seat-acceptance conflict completed");
    first.unwrap();
    second.unwrap();

    let reloaded = store.load_status(TestIdentity::fa_id()).await.unwrap();
    let formation = formation(&reloaded);
    assert_eq!(formation.phase, FormationPhase::PreparingDkg);
    assert_eq!(
        formation.seats[0].seat_id,
        Some(SeatId::from(QuoteId([0x02; 32])))
    );
    assert_eq!(
        formation.seats[1].seat_id,
        Some(SeatId::from(QuoteId([0x03; 32])))
    );
}

#[tokio::test]
async fn concurrent_two_seat_clear_and_changed_term_store_retry_without_losing_sibling_facts() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let store = &client.inner.store;
    let formation_id = FormationId("concurrentquotereplacement".to_owned());
    let intent = ResolvedFormationIntent {
        max_total_msats: Some(1_000),
        ..resolved_intent_with_size(FederationSize(2))
    };
    store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            intent.clone(),
            vec![
                selected_initial_seat(0, test_now_secs() + 120),
                selected_initial_seat(1, test_now_secs() + 120),
            ],
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    let old_quotes = [
        signed_quote(0, &intent, [31; 32]),
        signed_quote(1, &intent, [32; 32]),
    ];
    store
        .store_quote(&formation_id, 0, old_quotes[0].clone())
        .await
        .unwrap();
    store
        .store_quote(&formation_id, 1, old_quotes[1].clone())
        .await
        .unwrap();
    let requirements = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap())
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("exact paid aggregate");
    let authorizations = requirements
        .seats
        .iter()
        .map(|requirement| QuoteAuthorization {
            index: requirement.index,
            quote_id: requirement.quote_id,
        })
        .collect::<Vec<_>>();
    store
        .authorize_payments(
            &formation_id,
            &requirements.authorization_id,
            &authorizations,
        )
        .await
        .unwrap();

    store.set_next_formation_commit_barrier(2);
    let (first_clear, second_clear) = tokio::time::timeout(EVENTUALLY, async {
        tokio::join!(
            store.clear_quote(&formation_id, 0, &old_quotes[0]),
            store.clear_quote(&formation_id, 1, &old_quotes[1]),
        )
    })
    .await
    .expect("forced quote-clear conflict completed");
    first_clear.unwrap();
    second_clear.unwrap();
    let cleared = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    assert!(cleared.seats.iter().all(|seat| seat.signed_quote.is_none()));
    assert!(
        cleared
            .seats
            .iter()
            .all(|seat| seat.replacement_for.is_none()),
        "a generic quote refresh must not manufacture replacement authority",
    );
    assert!(authorizations.iter().all(|authorization| {
        !cleared.quote_is_authorized(authorization.index, authorization.quote_id)
    }));

    let fresh_quotes = [
        signed_quote_at_price(0, &intent, [33; 32], 200),
        signed_quote_at_price(1, &intent, [34; 32], 300),
    ];
    store.set_next_formation_commit_barrier(2);
    let (first_store, second_store) = tokio::time::timeout(EVENTUALLY, async {
        tokio::join!(
            store.store_quote(&formation_id, 0, fresh_quotes[0].clone()),
            store.store_quote(&formation_id, 1, fresh_quotes[1].clone()),
        )
    })
    .await
    .expect("forced quote-store conflict completed");
    first_store.unwrap();
    second_store.unwrap();
    let reloaded = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    assert_eq!(
        reloaded.seats[0].signed_quote,
        Some(fresh_quotes[0].clone())
    );
    assert_eq!(
        reloaded.seats[1].signed_quote,
        Some(fresh_quotes[1].clone())
    );
    let refreshed = reloaded
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("exact refreshed paid aggregate");
    assert_eq!(refreshed.seats.len(), 2);
    assert_eq!(refreshed.total_msats, 500);
    assert!(
        refreshed
            .seats
            .iter()
            .all(|requirement| !authorizations.contains(&QuoteAuthorization {
                index: requirement.index,
                quote_id: requirement.quote_id,
            }))
    );
}

#[tokio::test]
async fn replacement_authority_requires_selected_post_output_terminal_transition() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let store = &client.inner.store;
    let formation_id = FormationId("terminal-replacement-gate".to_owned());
    let resolved = intent()
        .with_max_total_msats(1_000)
        .unwrap()
        .resolve_for_dkg(
            FederationName("Replacement Gate".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs() + 120))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    let quote = signed_quote(0, &resolved, [71; 32]);
    for index in 0..MIN_FEDERATION_SIZE {
        store
            .store_quote(
                &formation_id,
                index,
                if index == 0 {
                    quote.clone()
                } else {
                    signed_quote(
                        usize::from(index),
                        &resolved,
                        [71 + u8::try_from(index).unwrap(); 32],
                    )
                },
            )
            .await
            .unwrap();
    }

    let error = store
        .mark_replacement_required(&formation_id, 0, &quote)
        .await
        .unwrap_err();
    assert!(matches!(error, FaError::Storage(message) if message.contains("post-output")));
    assert_eq!(
        active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap()).seats[0]
            .signed_quote,
        Some(quote.clone()),
        "a rejected transition must preserve the exact quote",
    );

    let requirements = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap())
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("complete exact paid aggregate");
    store
        .authorize_payments(
            &formation_id,
            &requirements.authorization_id,
            &requirements
                .seats
                .iter()
                .map(|requirement| QuoteAuthorization {
                    index: requirement.index,
                    quote_id: requirement.quote_id,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    let reservation_id = crate::db::payment_reservation_id(&formation_id, &requirements);
    store
        .record_payment_reservation(&formation_id, &reservation_id)
        .await
        .unwrap();
    let lease = store
        .acquire_driver_lease(
            options().lease_duration(),
            options().lease_renewal_duration(),
        )
        .await
        .unwrap();
    lease
        .arm_payment_outputs_started(
            &formation_id,
            test_peer_badge_verifier().provenance().into(),
        )
        .await
        .unwrap();
    store.release_driver_lease(lease).await.unwrap();
    store
        .mark_replacement_required(&formation_id, 0, &quote)
        .await
        .unwrap();

    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    assert!(recovery.seats[0].signed_quote.is_none());
    assert_eq!(
        recovery.seats[0].replacement_for,
        Some(requirements.seats[0].quote_id)
    );
    assert!(
        store
            .store_quote(&formation_id, 0, quote)
            .await
            .unwrap_err()
            .to_string()
            .contains("requires replacement"),
        "replacement authority cannot be silently collapsed back into a quote refresh",
    );
}

#[tokio::test]
async fn recovery_rejects_mixed_quote_and_replacement_authority() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("mixed-replacement-corruption".to_owned());
    let resolved = resolved_intent_with_size(FederationSize(1));
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            vec![selected_initial_seat(0, test_now_secs() + 120)],
            None,
            None,
        )
        .await
        .unwrap();
    client
        .inner
        .store
        .store_quote(&formation_id, 0, signed_quote(0, &resolved, [72; 32]))
        .await
        .unwrap();
    client
        .inner
        .store
        .mix_quote_with_replacement_for_test(0)
        .await;

    let error = match client
        .inner
        .store
        .load_recovery(TestIdentity::fa_id())
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("mixed replacement authority was accepted"),
    };
    assert!(
        matches!(error, FaError::Storage(message) if message.contains("mixes a quote with replacement authority"))
    );
}

#[tokio::test]
async fn aggregate_authorization_blocks_spends_and_unpaid_quotes_refresh_on_reopen() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let requirements = seed_quoted_selected_purchase(&client).await;
    let required = requirements
        .seats
        .iter()
        .map(|requirement| requirement.quote_id)
        .collect::<HashSet<_>>();
    assert_eq!(required.len(), usize::from(MIN_FEDERATION_SIZE));
    drop(client);

    // The unauthorized quotes were never covered by the cap, so reopen
    // refreshes every one of them before the run self-authorizes and spends.
    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    reopened.resume().await.unwrap();
    formed(&reopened.status());
    let refreshed = quote_ids(&mg_state.quote_records.lock().expect("test lock"));
    assert_eq!(refreshed.len(), usize::from(MIN_FEDERATION_SIZE));
    assert!(required.is_disjoint(&refreshed));
    assert_eq!(
        payment_state.recover_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
    assert_eq!(
        mg_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
    let created = payment_state
        .created_quotes
        .lock()
        .expect("test lock")
        .iter()
        .copied()
        .collect::<HashSet<_>>();
    assert!(created.is_disjoint(&required));
    assert_eq!(created, refreshed);
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn one_ecash_note_pays_every_seat_and_returns_change_sequentially() {
    const TRANSACTION_FEE_MSATS: u64 = 7;
    const RETURNED_CHANGE_MSATS: u64 = 53;

    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    payment_state
        .single_note_wallet
        .store(true, Ordering::SeqCst);
    payment_state
        .single_note_fee_msats
        .store(TRANSACTION_FEE_MSATS, Ordering::SeqCst);
    let payment_count = u64::from(MIN_FEDERATION_SIZE);
    let aggregate_payments = PAYMENT_AMOUNT_MSATS * payment_count;
    let aggregate_fees = TRANSACTION_FEE_MSATS * payment_count;
    let initial_note_msats = aggregate_payments + aggregate_fees + RETURNED_CHANGE_MSATS;
    payment_state
        .single_note_balance_msats
        .store(initial_note_msats, Ordering::SeqCst);

    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    client
        .create_at(
            intent().with_max_total_msats(aggregate_payments).unwrap(),
            locators(),
            options(),
        )
        .await
        .expect("one note is reused only after each accepted payment returns spendable change");

    formed(&client.status());
    assert_eq!(
        payment_state
            .single_note_balance_msats
            .load(Ordering::SeqCst),
        initial_note_msats - aggregate_payments - aggregate_fees,
        "final balance is the original note minus every setup payment and Fedimint fee",
    );
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE),
    );
}

#[tokio::test]
async fn stale_payment_authorization_cannot_approve_a_replaced_quote_set() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let requirements = seed_quoted_selected_purchase(&client).await;
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let purchase_id = recovery.snapshot.formation_id.clone();
    arm_payment_outputs_for_test(&client.inner.store, &purchase_id, &requirements).await;
    // Only a replacement aggregate after outputs started is displayed for
    // explicit authorization.
    let replacement = usize::from(MAX_FEDERATION_SIZE);
    let old_quote = recovery.seats[0]
        .signed_quote
        .clone()
        .expect("journaled paid quote");
    replace_guardian_for_test(
        &client.inner.store,
        &purchase_id,
        0,
        &old_quote,
        replacement,
    )
    .await;
    let displayed_quote = signed_quote(replacement, &recovery.snapshot.intent, [98; 32]);
    client
        .inner
        .store
        .store_quote(&purchase_id, 0, displayed_quote.clone())
        .await
        .unwrap();
    let observed = payment_requirements(
        &client
            .inner
            .store
            .load_status(TestIdentity::fa_id())
            .await
            .unwrap(),
    )
    .clone();
    client
        .inner
        .store
        .clear_quote(&purchase_id, 0, &displayed_quote)
        .await
        .unwrap();
    client
        .inner
        .store
        .store_quote(
            &purchase_id,
            0,
            signed_quote(replacement, &recovery.snapshot.intent, [99; 32]),
        )
        .await
        .unwrap();

    assert!(matches!(
        client
            .authorize_payments(observed.authorization_id, options())
            .await,
        Err(FaError::InvalidIntent(message)) if message.contains("changed")
    ));
    assert_eq!(payment_state.recover_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    let current = client
        .inner
        .store
        .load_status(TestIdentity::fa_id())
        .await
        .unwrap();
    assert_eq!(
        payment_requirements(&current).seats.len(),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test]
async fn partial_seat_recovery_projects_payment_readiness_after_replacement() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("partialpaymentreadiness".to_owned());
    let intent = ResolvedFormationIntent {
        max_total_msats: Some(1_000),
        ..resolved_intent_with_size(FederationSize(2))
    };
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            intent.clone(),
            vec![
                selected_initial_seat(0, test_now_secs() + 120),
                selected_initial_seat(1, test_now_secs() + 120),
            ],
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    let first_quote = signed_quote(0, &intent, [51; 32]);
    let second_quote = signed_quote(1, &intent, [52; 32]);
    client
        .inner
        .store
        .store_quote(&formation_id, 0, first_quote)
        .await
        .unwrap();
    client
        .inner
        .store
        .store_quote(&formation_id, 1, second_quote.clone())
        .await
        .unwrap();
    let requirements = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    )
    .payment_requirements(TestIdentity::fa_id())
    .unwrap()
    .expect("exact paid aggregate");
    arm_payment_outputs_for_test(&client.inner.store, &formation_id, &requirements).await;
    client
        .inner
        .store
        .record_seat_accepted(
            &formation_id,
            0,
            SeatId::from(QuoteId([0x04; 32])),
            guardian_fee_account(32),
        )
        .await
        .unwrap();
    replace_guardian_for_test(&client.inner.store, &formation_id, 1, &second_quote, 2).await;
    client
        .inner
        .store
        .store_quote(&formation_id, 1, signed_quote(2, &intent, [53; 32]))
        .await
        .unwrap();

    let recovered = client
        .inner
        .store
        .load_status(TestIdentity::fa_id())
        .await
        .unwrap();
    assert_eq!(
        formation(&recovered).phase,
        FormationPhase::AwaitingPaymentReadiness
    );
    assert_eq!(payment_requirements(&recovered).seats.len(), 1);
}

#[tokio::test]
async fn authorized_reserved_recovery_replays_exact_quotes_before_funding() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    payment_state.block_recovery.store(true, Ordering::SeqCst);
    let recovery_started = payment_state.recovery_started.notified();
    let running = client.clone();
    let operation = tokio::spawn(async move {
        running
            .create_at(intent(), locators(), long_request_options())
            .await
    });
    recovery_started.await;
    let stored_quotes = mg_state
        .quote_records
        .lock()
        .expect("test lock")
        .iter()
        .map(|record| record.quote_id)
        .collect::<HashSet<_>>();
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    payment_state.block_recovery.store(false, Ordering::SeqCst);

    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let recovered_status = reopened.status();
    assert_eq!(
        formation(&recovered_status).phase,
        FormationPhase::AcquiringSeats
    );
    assert!(formation(&recovered_status).action_required.is_none());
    reopened.resume().await.unwrap();
    formed(&reopened.status());
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
    assert_eq!(
        payment_state
            .created_quotes
            .lock()
            .expect("test lock")
            .iter()
            .copied()
            .collect::<HashSet<_>>()
            .len(),
        usize::from(MIN_FEDERATION_SIZE)
    );
    assert_eq!(
        payment_state
            .created_quotes
            .lock()
            .expect("test lock")
            .iter()
            .copied()
            .collect::<HashSet<_>>(),
        stored_quotes,
        "a durable reservation pins the exact authorized quote set across reopen",
    );
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test]
async fn a_closed_mg_stops_before_quote_or_value_moving_payment_work() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let mut config = MgConfig::paid();
    config.accepting_seats = false;
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        config,
    )
    .await;

    assert!(matches!(
        client
            .create_at(intent(), locators(), options())
            .await
            .as_ref(),
        Err(FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::GetAvailability,
                cause: MgCause::NotAcceptingSeats,
                ..
            }),
        })
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(
        mg_state.availability_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    // Only the explicit payer's readiness was checked before quoting; no
    // value-moving wallet work followed.
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 1);
    assert_eq!(payment_state.recover_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn advertised_size_capability_stops_formation_before_quotes() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let mut config = MgConfig::paid();
    config.federation_size = FederationSize(10);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        config,
    )
    .await;

    let error = client
        .create_at(intent(), locators(), options())
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::GetAvailability,
                cause: MgCause::UnsupportedFederationSize,
                ..
            }),
        }
    ));
    assert_eq!(
        mg_state.availability_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn external_capability_calls_obey_request_timeout() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let mut config = MgConfig::paid();
    config.hang_availability = true;
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        config,
    )
    .await;
    let timeout_options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_millis(1),
        run_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_millis(10),
    })
    .unwrap();

    assert!(matches!(
        client
            .create_at(intent(), locators(), timeout_options)
            .await
            .as_ref(),
        Err(FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::GetAvailability,
                cause: MgCause::Timeout,
                ..
            }),
        })
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 1);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn terminal_payment_rejection_clears_quotes_and_requires_fresh_authorization() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    payment_state.reject_recovery.store(true, Ordering::SeqCst);
    assert!(matches!(
        client.create_at(intent(), locators(), options()).await,
        Err(FaError::Payment(_))
    ));
    assert_eq!(
        formation(&client.status()).last_error.unwrap().disposition,
        crate::FailureDisposition::Retryable,
    );
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        recovery
            .seats
            .iter()
            .all(|seat| seat.signed_quote.is_none())
    );

    // The cap approved only the first aggregate. Its replacement quotes need
    // a fresh selection, so the purchase is released instead of spending.
    payment_state.reject_recovery.store(false, Ordering::SeqCst);
    let error = client.resume().await.unwrap_err();
    assert!(
        matches!(
            error,
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::QuoteTotalExceedsLimit,
                failure: None,
            }
        ),
        "{error:?}"
    );
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        2 * usize::from(MIN_FEDERATION_SIZE)
    );
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn lost_create_seat_response_replays_exact_quote_without_refunding_twice() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let mut config = MgConfig::paid();
    config.create_behavior = CreateBehavior::HangFirst;
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let create_started = mg_state.create_started.notified();
    let running = client.clone();
    let operation = tokio::spawn(async move {
        running
            .create_at(intent(), locators(), long_request_options())
            .await
    });
    create_started.await;
    let hung_quote = mg_state
        .hung_quote
        .lock()
        .expect("test lock")
        .expect("hung quote");
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    let quote_calls_after_funding = mg_state.quote_calls.load(Ordering::SeqCst);
    assert_eq!(
        quote_calls_after_funding,
        usize::from(MIN_FEDERATION_SIZE),
        "the durable reservation removes the old same-terms refresh round"
    );

    let reopened = open_client(database, payments, mg_state.clone(), config).await;
    reopened.resume().await.unwrap();
    formed(&reopened.status());
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        quote_calls_after_funding
    );
    let created_quotes = payment_state
        .created_quotes
        .lock()
        .expect("test lock")
        .clone();
    assert_eq!(created_quotes.len(), usize::from(MIN_FEDERATION_SIZE));
    assert_eq!(
        created_quotes.iter().copied().collect::<HashSet<_>>().len(),
        usize::from(MIN_FEDERATION_SIZE)
    );
    let records = mg_state.create_records.lock().expect("test lock");
    let replayed = records
        .iter()
        .filter(|record| record.quote_id == hung_quote)
        .collect::<Vec<_>>();
    assert_eq!(replayed.len(), 2);
    assert_eq!(replayed[0].signed_quote, replayed[1].signed_quote);
}

#[tokio::test(start_paused = true)]
async fn slow_refund_settlement_finishes_before_guardian_replacement() {
    let (payments, payment_state) = TestPayments::new();
    *payment_state.refund_delay.lock().expect("test lock") = Duration::from_secs(95);
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        config,
    )
    .await;
    let error = client
        .create_at(
            capped_paid_intent(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
            locators(),
            FormationRunOptions::default(),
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
    let refused_quote = mg_state.refused_quote.lock().expect("test lock").unwrap();
    assert_eq!(payment_state.refund_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        payment_state
            .refund_contexts
            .lock()
            .expect("test lock")
            .as_slice(),
        &[refused_quote],
    );
    let payments_before = payment_state.create_calls.load(Ordering::SeqCst);
    let quotes_before = mg_state.quote_calls.load(Ordering::SeqCst);
    client.resume().await.unwrap();
    let status = client.status();
    let requirements = guardian_replacements(&status);
    assert_eq!(requirements.seats.len(), 1);
    assert_eq!(requirements.seats[0].previous_quote_id, refused_quote);
    assert_eq!(payment_state.refund_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        payments_before
    );
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), quotes_before);
}

#[tokio::test]
async fn repeated_refund_settlement_replays_exact_context_before_guardian_replacement() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let mut config = MgConfig::paid();
    config.create_behavior = CreateBehavior::RefuseFirstQuote;
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    payment_state
        .hang_first_refund
        .store(true, Ordering::SeqCst);
    let refund_started = payment_state.refund_started.notified();
    let running = client.clone();
    let operation = tokio::spawn(async move {
        running
            .create_at(intent(), locators(), long_request_options())
            .await
    });
    refund_started.await;
    let refused_quote = mg_state
        .refused_quote
        .lock()
        .expect("test lock")
        .expect("refused quote");
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());

    let reopened = open_client(database, payments, mg_state.clone(), config).await;
    let replay_error = reopened.resume().await.unwrap_err();
    assert!(
        matches!(
            &replay_error,
            FaError::Mg(MgFailure {
                cause: MgCause::OfferChanged,
                ..
            })
        ),
        "{replay_error:?}"
    );
    assert_eq!(payment_state.refund_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        payment_state
            .refund_contexts
            .lock()
            .expect("test lock")
            .as_slice(),
        &[refused_quote, refused_quote]
    );
    {
        let records = mg_state.create_records.lock().expect("test lock");
        let replayed = records
            .iter()
            .filter(|record| record.quote_id == refused_quote)
            .collect::<Vec<_>>();
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed[0].signed_quote, replayed[1].signed_quote);
    }

    let payment_creates = payment_state.create_calls.load(Ordering::SeqCst);
    let seat_creates = mg_state.create_calls.load(Ordering::SeqCst);
    let quotes_before = mg_state.quote_calls.load(Ordering::SeqCst);
    reopened.resume().await.unwrap();
    let status = reopened.status();
    let requirements = guardian_replacements(&status);
    assert_eq!(requirements.seats.len(), 1);
    assert_eq!(requirements.seats[0].previous_quote_id, refused_quote);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), quotes_before);
    assert_eq!(
        formation(&status).phase,
        FormationPhase::AwaitingPaymentReadiness
    );
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        payment_creates
    );
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), seat_creates);
}

#[tokio::test]
async fn lost_free_create_seat_response_replays_exact_quote_and_allocation() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let mut config = MgConfig::given_away();
    config.create_behavior = CreateBehavior::HangFirst;
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let create_started = mg_state.create_started.notified();
    let running = client.clone();
    let operation = tokio::spawn(async move {
        running
            .create_at(intent(), locators(), long_request_options())
            .await
    });
    create_started.await;
    let hung_quote = mg_state
        .hung_quote
        .lock()
        .expect("test lock")
        .expect("hung quote");
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    let quote_calls_before_resume = mg_state.quote_calls.load(Ordering::SeqCst);

    let reopened = open_client(database, payments, mg_state.clone(), config).await;
    reopened.resume().await.unwrap();
    formed(&reopened.status());
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        quote_calls_before_resume
    );
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    let records = mg_state.create_records.lock().expect("test lock");
    let replayed = records
        .iter()
        .filter(|record| record.quote_id == hung_quote)
        .collect::<Vec<_>>();
    assert_eq!(replayed.len(), 2);
    assert_eq!(replayed[0].signed_quote, replayed[1].signed_quote);
    assert_eq!(replayed[0].seat_id, replayed[1].seat_id);
    assert_eq!(
        mg_state.allocated_quotes.lock().expect("test lock").len(),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test]
async fn formed_fa_proposes_and_confirms_the_fixed_4_1_1_policy() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let fa_account = guardian_fee_account(30);
    let fee_account_provider = TestFaFeeAccountProvider::new(fa_account.clone());
    let client = open_client_with_fee_account(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        fee_account_provider.clone(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    client
        .propose_guardian_fees(GuardianFeePpm::MANIFOLD_DEFAULT, None, options())
        .await
        .unwrap();

    let formed_status = client.status();
    let formed_invite = formed(&formed_status).federation_invite.clone();

    let formed_federation_id = formed_invite
        .0
        .parse::<FedimintInviteCode>()
        .expect("formed invite parses")
        .federation_id();
    assert_eq!(
        fee_account_provider.requested_federations(),
        vec![formed_federation_id],
        "fa-client chooses the provider lookup identity from durable formed state"
    );

    let submissions = mg_state.fee_submissions.lock().expect("test lock");
    assert_eq!(submissions.len(), usize::from(MIN_FEDERATION_SIZE));
    let distinct = submissions.values().cloned().collect::<HashSet<_>>();
    assert_eq!(
        distinct.len(),
        1,
        "every MG receives identical policy bytes"
    );
    let (send_ppm, recipients) = distinct.into_iter().next().unwrap();
    assert_eq!(send_ppm, 5_000);
    let value: serde_json::Value = serde_json::from_str(&recipients).unwrap();
    let entries = value["recipients"].as_array().unwrap();
    assert_eq!(entries.len(), usize::from(MIN_FEDERATION_SIZE) + 2);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["weight"].as_u64().unwrap())
            .sum::<u64>(),
        u64::from(MIN_FEDERATION_SIZE) + 5,
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["weight"] == serde_json::json!(4))
            .count(),
        1,
    );
    let fi = entries
        .iter()
        .find(|entry| entry["account"] == serde_json::to_value(&fa_account).unwrap())
        .expect("FA role account is present");
    assert_eq!(fi["weight"], 4);
    assert_eq!(fi["account"], serde_json::to_value(&fa_account).unwrap());
    let guardian_verification_fee_account = guardian_fee_account(31);
    let guardian_verification_fee = entries
        .iter()
        .find(|entry| {
            entry["account"] == serde_json::to_value(&guardian_verification_fee_account).unwrap()
        })
        .expect("Guardian Verification Fee account is present");
    assert_eq!(guardian_verification_fee["weight"], 1);
}

#[tokio::test]
async fn formation_names_the_mg_with_a_divergent_guardian_verification_fee_account() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let divergent_index = 2;
    let divergent_account = guardian_fee_account(29);
    mg_state
        .formation_guardian_verification_fee_accounts
        .lock()
        .expect("test lock")
        .insert(divergent_index, divergent_account.clone());
    let database = MemDatabase::new().into_database();
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;

    let error = client
        .create_at(intent(), locators(), options())
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        FaError::Mg(MgFailure { mg, operation: MgOperation::ProposeFormationMeta,
            cause: MgCause::GuardianVerificationFeeAccountMismatch })
            if *mg == manager_key(2).x_only_public_key().0
    ));
    assert!(
        !mg_state
            .fee_submissions
            .lock()
            .expect("test lock")
            .contains_key(&divergent_index),
        "the divergent MG must reject before submitting a vote"
    );
    assert_eq!(
        formation(&client.status()).last_error,
        Some(crate::FormationFailure {
            code: FaErrorCode::ManifoldGuardian,
            disposition: crate::FailureDisposition::Retryable,
        })
    );
    drop(client);
    let reopened = open_client(database, payments, mg_state, MgConfig::given_away()).await;
    assert_eq!(formation(&reopened.status()).last_error, None);
    // A single refused vote is not a terminal aggregate failure: successful
    // siblings can already have adopted the proposal, which resume must read.
    reopened.resume().await.unwrap();
    assert!(matches!(reopened.status(), FaStatus::Formed(_)));
}

#[tokio::test]
async fn unavailable_fa_fee_account_fails_before_any_guardian_vote() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client_with_fee_account(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        TestFaFeeAccountProvider::unavailable(),
    )
    .await;
    assert!(matches!(
        client.create_at(intent(), locators(), options()).await,
        Err(FaError::CapabilityUnavailable(Capability::FeeArrangement))
    ));
    assert!(
        mg_state
            .fee_submissions
            .lock()
            .expect("test lock")
            .is_empty(),
        "an unavailable consumer account must fail before any guardian vote"
    );
}

#[tokio::test]
async fn formation_waits_for_the_consumer_to_join_the_formed_federation() {
    // The consumer starts joining the formed federation at DKG completion,
    // in parallel with this run, so the first lookups can find it loading.
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let fa_account = guardian_fee_account(30);
    let provider = TestFaFeeAccountProvider::joined_after(Some(fa_account.clone()), 3);
    let client = open_client_with_fee_account(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        provider.clone(),
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    assert!(matches!(client.status(), FaStatus::Formed(_)));
    assert_eq!(provider.requested_federations().len(), 4);
    let submissions = mg_state.fee_submissions.lock().expect("test lock");
    assert_eq!(submissions.len(), usize::from(MIN_FEDERATION_SIZE));
    let fa_account = serde_json::to_value(&fa_account).unwrap();
    for (_, recipients) in submissions.values() {
        let value: serde_json::Value = serde_json::from_str(recipients).unwrap();
        assert!(
            value["recipients"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["account"] == fa_account),
            "every vote pays the account the consumer resolved once joined"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_join_of_the_formed_federation_keeps_the_driver_lease() {
    // With the default request timeout the lease must be renewed every 90
    // seconds; the join here takes about 150.
    let started = tokio::time::Instant::now();
    let clock = Arc::new(move || 10_000 + started.elapsed().as_secs());
    let store = db::FaStore::new_with_lease_clock(MemDatabase::new().into_database(), clock);
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let provider = TestFaFeeAccountProvider::joined_after(Some(guardian_fee_account(30)), 150);
    let client = open_client_with_store_registry_and_fee_account(
        store,
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        TestRegistry::default(),
        provider.clone(),
    )
    .await;
    let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_secs(1),
        run_timeout: Duration::from_secs(600),
        ..Default::default()
    })
    .unwrap();

    client
        .create_at(intent(), locators(), options)
        .await
        .unwrap();

    assert!(matches!(client.status(), FaStatus::Formed(_)));
    assert_eq!(provider.requested_federations().len(), 151);
    assert!(started.elapsed() > options.lease_renewal_duration());
}

#[tokio::test]
async fn a_formed_federation_that_never_finishes_joining_leaves_formation_retryable() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let provider = TestFaFeeAccountProvider::joined_after(None, usize::MAX);
    let client = open_client_with_fee_account(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        provider,
    )
    .await;

    let error = client
        .create_at(intent(), locators(), options())
        .await
        .unwrap_err();

    assert!(matches!(error, FaError::Timeout(_)), "{error:?}");
    assert_eq!(
        formation(&client.status()).last_error,
        Some(crate::FormationFailure {
            code: FaErrorCode::Timeout,
            disposition: crate::FailureDisposition::Retryable,
        })
    );
    assert!(
        mg_state
            .fee_submissions
            .lock()
            .expect("test lock")
            .is_empty(),
        "no guardian votes before the FA fee account resolves"
    );
}

#[tokio::test]
async fn fa_and_guardian_accounts_must_be_distinct() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let colliding_with_seat_zero = guardian_fee_account(32);
    let client = open_client_with_fee_account(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        TestFaFeeAccountProvider::new(colliding_with_seat_zero.clone()),
    )
    .await;
    assert!(matches!(
        client.create_at(intent(), locators(), options()).await,
        Err(FaError::InvalidManifoldGuardians(message))
            if message.contains("do not form a canonical recipient set")
    ));
    assert!(
        mg_state
            .fee_submissions
            .lock()
            .expect("test lock")
            .is_empty()
    );
}

#[tokio::test]
async fn guardian_verification_fee_and_fa_accounts_must_be_distinct() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let shared_account = guardian_fee_account(31);
    let client = open_client_with_fee_account(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        TestFaFeeAccountProvider::new(shared_account.clone()),
    )
    .await;

    assert!(matches!(
        client.create_at(intent(), locators(), options()).await,
        Err(FaError::InvalidManifoldGuardians(message))
            if message.contains("do not form a canonical recipient set")
    ));
    assert!(
        mg_state
            .fee_submissions
            .lock()
            .expect("test lock")
            .is_empty()
    );
}

#[tokio::test]
async fn a_guardian_fee_below_the_admitted_minimum_never_reaches_a_guardian_vote() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    let admitted = mg_state.fee_submissions.lock().expect("test lock").clone();

    // The publisher raises the floor above the 1,500-ppm default. It rides the
    // same durable setup-payment publication the payer set already comes from,
    // so the FA reads it without a fetch and without a new stored field.
    client
        .inner
        .store
        .store_setup_payment_federations_event(setup_payment_event_with_min_fee_ppm(
            test_now_secs() + 10,
            &[PAYMENT_INVITE],
            2_500,
        ))
        .await
        .unwrap();
    assert_eq!(client.min_guardian_fee_ppm().await, 2_500);

    // Every MG would vote this down. Refusing it here is what turns a
    // tolerated per-guardian rejection — which the wave retries until the run
    // deadline — into the one answer that names the reason.
    for send_ppm in [0, 1, 2_499] {
        assert!(
            matches!(
                client
                    .propose_guardian_fees(
                        send_ppm.try_into().unwrap(),
                        None,
                        options(),
                    )
                    .await,
                Err(FaError::InvalidIntent(message))
                    if message.contains("below the published minimum of 2500")
            ),
            "{send_ppm} ppm is below the admitted minimum"
        );
    }
    assert_eq!(
        *mg_state.fee_submissions.lock().expect("test lock"),
        admitted,
        "a refused rate must never reach a guardian vote"
    );

    // The floor itself is a rate an FA may propose.
    client
        .propose_guardian_fees(2_500.try_into().unwrap(), None, options())
        .await
        .unwrap();
    let raw = mg_state
        .meta_consensus_raw
        .lock()
        .expect("test lock")
        .clone()
        .expect("fee rate reached consensus");
    let fields: BTreeMap<String, serde_json::Value> = serde_json::from_slice(&raw).unwrap();
    assert_eq!(fields["fedi:guardian_fee_send_ppm"], "2500");
}

#[tokio::test]
async fn an_explicit_no_op_rate_write_must_satisfy_the_current_floor() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    let admitted = mg_state.fee_submissions.lock().expect("test lock").clone();
    client
        .inner
        .store
        .store_setup_payment_federations_event(setup_payment_event_with_min_fee_ppm(
            test_now_secs() + 10,
            &[PAYMENT_INVITE],
            6_000,
        ))
        .await
        .unwrap();

    assert!(matches!(
        client
            .propose_guardian_fees(GuardianFeePpm::MANIFOLD_DEFAULT, None, options())
            .await,
        Err(FaError::InvalidIntent(message))
            if message.contains("below the published minimum of 6000")
    ));
    assert_eq!(
        *mg_state.fee_submissions.lock().expect("test lock"),
        admitted,
        "an explicit no-op rate proposal is still gated before guardian votes"
    );
}

#[tokio::test]
async fn the_default_guardian_fee_minimum_applies_before_any_publication_is_admitted() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    let admitted = mg_state.fee_submissions.lock().expect("test lock").clone();

    // A given-away formation never needed a payer, so no publication carrying
    // a floor has been admitted. Falling back to zero here is exactly what
    // would let an FA propose 0 ppm, so the published default stands in.
    let default_minimum = fedi_decentralized_domain::DEFAULT_SETUP_PAYMENT_MIN_FEE_PPM;
    assert_eq!(client.min_guardian_fee_ppm().await, default_minimum);
    let default_minimum =
        u32::try_from(default_minimum).expect("the published default fits the ppm domain");

    assert!(matches!(
        client
            .propose_guardian_fees(
                (default_minimum - 1).try_into().unwrap(),
                None,
                options(),
            )
            .await,
        Err(FaError::InvalidIntent(message))
            if message.contains("below the published minimum of 1500")
    ));
    assert_eq!(
        *mg_state.fee_submissions.lock().expect("test lock"),
        admitted
    );

    // Anything above the floor is untouched: the 5,000-ppm Manifold default
    // proposes exactly as it did before the floor existed.
    client
        .propose_guardian_fees(GuardianFeePpm::MANIFOLD_DEFAULT, None, options())
        .await
        .unwrap();
    let raw = mg_state
        .meta_consensus_raw
        .lock()
        .expect("test lock")
        .clone()
        .expect("fee rate reached consensus");
    let fields: BTreeMap<String, serde_json::Value> = serde_json::from_slice(&raw).unwrap();
    assert_eq!(fields["fedi:guardian_fee_send_ppm"], "5000");
}

fn setup_payment_event_with_fedi_minimum(created_at: u64, min_fedi_fee_ppm: Option<u64>) -> Event {
    let mut content = serde_json::json!({
        "version": 1,
        "fman_version": "0.1.0",
        "federations": [PAYMENT_INVITE],
        "telemetry_registration_url":
            "https://push.fedi.example/v1/telemetry/registrations",
    });
    if let Some(ppm) = min_fedi_fee_ppm {
        content["min_fedi_fee_ppm"] = ppm.into();
    }
    setup_payment_raw_event(created_at, content.to_string())
}

impl MgState {
    /// Fedi's minimum fee in the metadata a guardian that knows `min_ppm`
    /// votes for at `rate`. One that knows none carries the recorded value over.
    fn recorded_minimum_after(&self, rate: &str, min_ppm: Option<u64>) -> Option<String> {
        let raw = self.meta_consensus_raw.lock().expect("test lock").clone()?;
        let fields: BTreeMap<String, serde_json::Value> =
            serde_json::from_slice(&raw).expect("test metadata is valid JSON");
        min_ppm
            .and_then(|min_ppm| {
                fedi_min_fee_for_rate(
                    &fields,
                    guardian_fee_account(31).id(),
                    rate.parse().expect("test rate is a number"),
                    min_ppm,
                )
            })
            .map(|minimum| minimum.canonical_string().unwrap())
            .or_else(|| {
                Some(
                    fields
                        .get(FEDI_MIN_FEE_META_FIELD_KEY)?
                        .as_str()?
                        .to_owned(),
                )
            })
    }

    fn seat_fee_minimum(&self, index: usize) -> Option<u64> {
        let minimums = self.seat_fee_minimums.lock().expect("test lock");
        minimums.get(&index).copied().unwrap_or(Some(0))
    }

    /// Let the seats in `indices` know `minimum`.
    fn set_fee_minimum(&self, indices: std::ops::Range<usize>, minimum: Option<u64>) {
        let mut minimums = self.seat_fee_minimums.lock().expect("test lock");
        minimums.extend(indices.map(|index| (index, minimum)));
    }
}

/// A BYO federation may go down to Fedi's minimum once Fedi publishes one, and
/// the rate and the recorded minimum arrive in one vote.
#[tokio::test]
async fn a_byo_federation_may_charge_down_to_fedis_published_minimum() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    let client = open_client_with_reader(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        reader.clone(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    let seats = usize::from(MIN_FEDERATION_SIZE);
    let requests = || {
        let mut bases = mg_state.meta_request_bases.lock().expect("test lock");
        std::mem::take(&mut *bases).len()
    };
    let fields = || -> BTreeMap<String, serde_json::Value> {
        let raw = mg_state.meta_consensus_raw.lock().expect("test lock");
        serde_json::from_slice(raw.as_deref().unwrap()).unwrap()
    };
    let recorded = |min_ppm| {
        serde_json::Value::String(
            FediMinFee::new(guardian_fee_account(31).id(), min_ppm)
                .canonical_string()
                .unwrap(),
        )
    };
    let publish = async |age, min_ppm| {
        client
            .inner
            .store
            .store_setup_payment_federations_event(setup_payment_event_with_fedi_minimum(
                test_now_secs() + age,
                min_ppm,
            ))
            .await
            .unwrap();
    };
    let propose = |ppm: u32, reviewed: Option<u64>| {
        client.propose_guardian_fees(ppm.try_into().unwrap(), reviewed, options())
    };
    let assert_floor = async |ppm, reviewed, floor: u64| {
        assert!(matches!(
            propose(ppm, reviewed).await,
            Err(FaError::InvalidIntent(message))
                if message.ends_with(&format!("below the published minimum of {floor}"))
        ));
        assert_eq!(requests(), 0);
    };
    requests();

    // Nothing published: BYO guardians change nothing.
    reader.byo_guardians.store(true, Ordering::SeqCst);
    assert_floor(1_499, None, 1_500).await;

    publish(10, Some(100)).await;
    mg_state.set_fee_minimum(0..seats, Some(100));
    reader.byo_guardians.store(false, Ordering::SeqCst);
    assert_floor(1_499, Some(100), 1_500).await;
    reader.byo_guardians.store(true, Ordering::SeqCst);
    assert_floor(99, Some(100), 100).await;

    // At seven guardians Fedi's weighted share reaches 100 ppm at 1,200 ppm,
    // so that rate needs no recorded minimum.
    propose(1_200, Some(100)).await.unwrap();
    assert_eq!(requests(), seats);
    assert!(!fields().contains_key(FEDI_MIN_FEE_META_FIELD_KEY));

    propose(100, Some(100)).await.unwrap();
    assert_eq!(requests(), seats, "rate and minimum share one vote");
    assert_eq!(fields()["fedi:guardian_fee_send_ppm"], "100");
    assert_eq!(fields()[FEDI_MIN_FEE_META_FIELD_KEY], recorded(100));

    // The ambassador must have seen the minimum that applies.
    publish(20, Some(150)).await;
    assert!(matches!(
        propose(1_600, Some(100)).await,
        Err(FaError::GuardianFeeMinimumChanged {
            reviewed_ppm: Some(100),
            published_ppm: Some(150),
        })
    ));
    assert_eq!(requests(), 0);

    // Saving the same rate again is enough to apply a changed minimum, and to
    // clear it once Fedi publishes none.
    mg_state.set_fee_minimum(0..seats, Some(150));
    propose(1_600, Some(150)).await.unwrap();
    assert_eq!(fields()[FEDI_MIN_FEE_META_FIELD_KEY], recorded(150));
    publish(30, None).await;
    mg_state.set_fee_minimum(0..seats, Some(0));
    requests();
    propose(1_600, None).await.unwrap();
    assert_eq!(requests(), seats);
    assert_eq!(fields()["fedi:guardian_fee_send_ppm"], "1600");
    assert_eq!(fields()[FEDI_MIN_FEE_META_FIELD_KEY], recorded(0));
}

/// Votes for different metadata would bind guardians to targets that can never
/// win, so nobody is asked to vote until a threshold would vote alike.
#[tokio::test]
async fn a_rate_goes_out_only_once_a_threshold_would_record_the_same_minimum() {
    enum Outcome {
        Adopted(usize),
        Outdated,
        OutOfStep,
    }
    // Seven guardians, threshold five, 100 ppm published. A rate of 100 needs
    // the minimum recorded, a rate of 5,000 does not.
    for (rate, others, count, outcome) in [
        (100, None, 2, Outcome::Adopted(5)),
        (100, None, 3, Outcome::Outdated),
        (100, Some(0), 2, Outcome::Adopted(5)),
        (100, Some(0), 3, Outcome::OutOfStep),
        (100, Some(150), 3, Outcome::OutOfStep),
        (5_000, None, 3, Outcome::Adopted(7)),
        (5_000, Some(150), 3, Outcome::OutOfStep),
    ] {
        let (payments, _) = TestPayments::new();
        let mg_state = Arc::new(MgState::default());
        let reader = TestConsensusReader::new(mg_state.clone());
        let client = open_client_with_reader(
            MemDatabase::new().into_database(),
            payments,
            mg_state.clone(),
            MgConfig::given_away(),
            reader.clone(),
        )
        .await;
        client
            .create_at(intent(), locators(), options())
            .await
            .unwrap();
        client
            .inner
            .store
            .store_setup_payment_federations_event(setup_payment_event_with_fedi_minimum(
                test_now_secs(),
                Some(100),
            ))
            .await
            .unwrap();
        reader.byo_guardians.store(true, Ordering::SeqCst);
        let seats = usize::from(MIN_FEDERATION_SIZE);
        mg_state.set_fee_minimum(0..count, others);
        mg_state.set_fee_minimum(count..seats, Some(100));
        mg_state.meta_request_bases.lock().unwrap().clear();

        // Formation already set 5,000, so start from another rate.
        if rate == 5_000 {
            let raw = mg_state.meta_consensus_raw.lock().unwrap().clone().unwrap();
            let mut fields: BTreeMap<String, serde_json::Value> =
                serde_json::from_slice(&raw).unwrap();
            fields.insert("fedi:guardian_fee_send_ppm".to_owned(), "4000".into());
            *mg_state.meta_consensus_raw.lock().unwrap() =
                Some(serde_json::to_vec(&fields).unwrap());
        }
        let result = client
            .propose_guardian_fees(rate.try_into().unwrap(), Some(100), options())
            .await;
        let votes = mg_state.meta_request_bases.lock().unwrap().len();
        match outcome {
            Outcome::Adopted(expected) => {
                result.unwrap();
                assert_eq!(votes, expected);
            }
            Outcome::Outdated => {
                assert!(matches!(
                    result,
                    Err(FaError::MaintenanceUnsupported { unsupported, required: 5 })
                        if unsupported == [0, 1, 2]
                ));
                assert_eq!(votes, 0);
            }
            Outcome::OutOfStep => {
                assert!(matches!(
                    result,
                    Err(FaError::MaintenanceConvergence { .. })
                ));
                assert_eq!(votes, 0);
            }
        }
    }
}

/// A fee screen gets the newest publication, and the retained one when the
/// relays do not answer or another operation is running.
#[tokio::test]
async fn guardian_fee_minimums_fall_back_to_the_retained_publication() {
    let (payments, _) = TestPayments::new();
    let registry = TestRegistry::default();
    let client = open_client_with_registry(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
        registry.clone(),
    )
    .await;
    let minimums = |min_fedi_fee_ppm| crate::GuardianFeeMinimums {
        min_send_ppm: 1_500,
        min_fedi_fee_ppm,
    };
    let publish = |age, min_ppm| {
        *registry.candidates.lock().unwrap() = vec![setup_payment_event_with_fedi_minimum(
            test_now_secs() - age,
            Some(min_ppm),
        )];
    };
    registry.candidates.lock().unwrap().clear();
    assert_eq!(
        client.guardian_fee_minimums(options()).await,
        minimums(None)
    );

    publish(20, 100);
    assert_eq!(
        client.guardian_fee_minimums(options()).await,
        minimums(Some(100))
    );

    publish(10, 150);
    registry.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        client.guardian_fee_minimums(options()).await,
        minimums(Some(100))
    );
    registry.fail.store(false, Ordering::SeqCst);
    {
        let _running = client.inner.run_guard.try_lock().unwrap();
        assert_eq!(
            client.guardian_fee_minimums(options()).await,
            minimums(Some(100))
        );
    }
    assert_eq!(
        client.guardian_fee_minimums(options()).await,
        minimums(Some(150))
    );
}

/// Guardians whose policy refuses a value do not stop the ones that agree.
#[tokio::test]
async fn a_minority_of_policy_refusals_does_not_stop_a_fee_change() {
    for (refusing, adopted) in [(2_usize, true), (3, false)] {
        let (payments, _) = TestPayments::new();
        let mg_state = Arc::new(MgState::default());
        let client = open_client(
            MemDatabase::new().into_database(),
            payments,
            mg_state.clone(),
            MgConfig::given_away(),
        )
        .await;
        client
            .create_at(intent(), locators(), options())
            .await
            .unwrap();
        mg_state.meta_request_bases.lock().unwrap().clear();
        mg_state
            .meta_terminal_errors
            .lock()
            .unwrap()
            .extend((0..refusing).map(|index| (index, ManifoldGuardianError::MetaValueInvalid)));

        let result = client
            .propose_guardian_fees(2_000.try_into().unwrap(), None, options())
            .await;
        if adopted {
            result.unwrap();
        } else {
            assert!(matches!(
                result,
                Err(FaError::MaintenanceRejected {
                    index: 0,
                    reason: ManifoldGuardianError::MetaValueInvalid,
                })
            ));
        }
        assert_eq!(
            mg_state.meta_request_bases.lock().unwrap().len(),
            usize::from(MIN_FEDERATION_SIZE),
            "a refusing seat is asked once"
        );
    }
}

#[tokio::test]
async fn guardian_fee_policy_rebases_after_a_stale_wave_and_preserves_other_fields() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    let client = open_client_with_reader(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        reader.clone(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    mg_state.meta_submissions.lock().expect("test lock").clear();
    mg_state
        .meta_request_bases
        .lock()
        .expect("test lock")
        .clear();
    let formed = mg_state
        .meta_consensus_raw
        .lock()
        .expect("test lock")
        .clone()
        .expect("formation metadata reached consensus");
    let mut initial_fields: BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&formed).unwrap();
    initial_fields.insert("existing".to_owned(), serde_json::json!("old"));
    let initial = serde_json::to_vec(&initial_fields).unwrap();
    initial_fields.insert("existing".to_owned(), serde_json::json!("new"));
    let concurrent = serde_json::to_vec(&initial_fields).unwrap();
    reader.change_base_after_next_read(initial.clone(), concurrent.clone());
    let revision_before = mg_state.meta_consensus_revision.load(Ordering::SeqCst);
    client
        .propose_guardian_fees(2_500.try_into().unwrap(), None, options())
        .await
        .unwrap();

    let bases = mg_state.meta_request_bases.lock().expect("test lock");
    let seats = usize::from(MIN_FEDERATION_SIZE);
    assert_eq!(bases.len(), seats * 2);
    // The advance from `initial` to `concurrent` is one adoption: the fake
    // consensus revision moves exactly once with it.
    let initial_base = MetaConsensusBase::from_consensus(Some((revision_before, &initial)));
    let concurrent_base =
        MetaConsensusBase::from_consensus(Some((revision_before + 1, &concurrent)));
    assert!(bases[..seats].iter().all(|(_, base)| *base == initial_base));
    assert!(
        bases[seats..]
            .iter()
            .all(|(_, base)| *base == concurrent_base)
    );
    let final_raw = mg_state
        .meta_consensus_raw
        .lock()
        .expect("test lock")
        .clone()
        .expect("fee policy published metadata");
    let fields: BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(&final_raw).expect("updated metadata parses");
    assert_eq!(
        fields.get("existing"),
        Some(&serde_json::Value::String("new".to_owned()))
    );
    assert_eq!(
        fields.get("fedi:guardian_fee_send_ppm"),
        Some(&serde_json::Value::String("2500".to_owned()))
    );
    assert!(fields.contains_key("fedi:guardian_fee_remittance_account"));
}

#[tokio::test]
async fn generic_open_fails_closed_for_the_deployment_guardian_verification_fee_account() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = FaClient::open(
        MemDatabase::new().into_database(),
        TestIdentity,
        payments,
        TestRegistry::default(),
        TestConnector {
            state: mg_state,
            config: MgConfig::given_away(),
        },
        test_peer_badge_verifier(),
        TestConsensusReader::new(Arc::new(MgState::default())),
        UnavailableFaFeeAccountProvider,
    )
    .await
    .unwrap();

    assert!(matches!(
        client
            .propose_guardian_fees(
                (MAX_GUARDIAN_FEE_PPM + 1).try_into().unwrap(),
                None,
                options(),
            )
            .await,
        Err(FaError::InvalidIntent(_))
    ));
    assert!(matches!(
        client
            .propose_guardian_fees(GuardianFeePpm::MANIFOLD_DEFAULT, None, options(),)
            .await,
        Err(FaError::NoActiveFormation)
    ));
}

#[tokio::test]
async fn selected_free_lost_create_seat_reopens_after_verifier_drift_with_exact_presentation() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let mut config = MgConfig::given_away();
    config.create_behavior = CreateBehavior::HangFirst;
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let create_started = mg_state.create_started.notified();
    let running = client.clone();
    let operation = tokio::spawn(async move {
        running
            .pay_and_create(
                intent(),
                selection_approval(1),
                payment_federation_id(),
                long_request_options(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), create_started)
        .await
        .expect("selected free CreateSeat reaches the injected lost response");
    let hung_quote = mg_state
        .hung_quote
        .lock()
        .expect("test lock")
        .expect("hung quote");
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let interrupted = recovery
        .seats
        .iter()
        .find(|seat| {
            seat.signed_quote.as_ref().is_some_and(|signed| {
                signed
                    .verify(&seat.progress.locator.service_pubkey)
                    .is_ok_and(|quote| quote.quote_id() == hung_quote)
            })
        })
        .expect("the interrupted selected seat remains durable");
    assert!(matches!(
        &interrupted.admission,
        crate::db::MgAdmission {
            state: crate::db::AdmissionState::EffectAuthorized {
                quote_id,
                effect: crate::db::AdmissionEffect::FreePresentation,
            },
            ..
        } if *quote_id == hung_quote
    ));
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    let quote_calls_before_resume = mg_state.quote_calls.load(Ordering::SeqCst);
    drop(client);

    let reopened = open_client_with_verifier(
        database,
        payments,
        mg_state.clone(),
        config,
        peer_badge_verifier(ManifoldEnvironment::Staging),
    )
    .await;
    reopened.resume().await.unwrap();

    formed(&reopened.status());
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        quote_calls_before_resume,
        "authorized recovery must not require a fresh preview or quote",
    );
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    let records = mg_state.create_records.lock().expect("test lock");
    let replayed = records
        .iter()
        .filter(|record| record.quote_id == hung_quote)
        .collect::<Vec<_>>();
    assert_eq!(replayed.len(), 2);
    assert_eq!(replayed[0].signed_quote, replayed[1].signed_quote);
    assert_eq!(replayed[0].seat_id, replayed[1].seat_id);
    assert_eq!(
        mg_state.allocated_quotes.lock().expect("test lock").len(),
        usize::from(MIN_FEDERATION_SIZE),
    );
}

#[tokio::test]
async fn selected_free_refusal_returns_idle_and_requires_a_fresh_preview() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::given_away()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(1),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::CreateSeat,
                cause: MgCause::OfferChanged,
                ..
            })
        }
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    let refused_quote = mg_state
        .refused_quote
        .lock()
        .expect("test lock")
        .expect("one signed free refusal was returned");
    let presentations_before_reopen = mg_state.create_calls.load(Ordering::SeqCst);
    assert_eq!(
        mg_state
            .create_records
            .lock()
            .expect("test lock")
            .iter()
            .filter(|record| record.quote_id == refused_quote)
            .count(),
        1,
        "the refused quote-bound admission was presented exactly once",
    );
    drop(client);

    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert!(matches!(
        reopened.resume().await.as_ref(),
        Err(FaError::NoActiveFormation)
    ));
    assert_eq!(
        mg_state.create_calls.load(Ordering::SeqCst),
        presentations_before_reopen,
        "reopen cannot replay or re-quote the consumed admission",
    );

    reopened
        .pay_and_create(
            intent(),
            selection_approval(1),
            payment_federation_id(),
            options(),
        )
        .await
        .expect("a newly approved selection can start a fresh formation");
    formed(&reopened.status());
    assert_eq!(
        mg_state
            .create_records
            .lock()
            .expect("test lock")
            .iter()
            .filter(|record| record.quote_id == refused_quote)
            .count(),
        1,
        "fresh formation never presents the refused quote a second time",
    );
}

#[tokio::test]
async fn consensus_carrying_a_different_directory_never_completes_formation() {
    // The readback exists to prove the exact bytes reached consensus. A
    // federation reporting some other value is not "done" — it is not done
    // yet, and the run must keep waiting rather than declare success.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    reader.force_value("{\"seat_bindings\":[],\"version\":1}");
    let client = open_client_with_reader(
        database,
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;

    let result = client.create_at(intent(), locators(), options()).await;

    assert!(
        matches!(&result, Err(FaError::Timeout(_))),
        "expected the run to keep waiting until its deadline, got {result:?}"
    );
    // It really did submit; only consensus disagreed.
    assert_eq!(
        mg_state.meta_submissions.lock().expect("test lock").len(),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test(start_paused = true)]
async fn unfinished_setup_reopens_at_its_checkpoint_without_repeating_dkg() {
    for phase in [
        FormationPhase::DkgComplete,
        FormationPhase::PublishingSeatBindings,
    ] {
        let database = MemDatabase::new().into_database();
        let (payments, payment_state) = TestPayments::new();
        let state = Arc::new(MgState::default());
        let reader = TestConsensusReader::new(state.clone());
        if phase == FormationPhase::DkgComplete {
            reader.fail_next(usize::MAX);
        } else {
            reader.force_value("{}");
        }
        let client = open_client_with_reader(
            database.clone(),
            payments.clone(),
            state.clone(),
            MgConfig::given_away(),
            reader,
        )
        .await;
        assert!(matches!(
            client.create_at(intent(), locators(), options()).await,
            Err(FaError::Timeout(_))
        ));
        assert_eq!(formation(&client.status()).phase, phase);
        drop(client);

        let reopened = open_client(database, payments, state.clone(), MgConfig::given_away()).await;
        assert_eq!(formation(&reopened.status()).phase, phase);
        assert!(matches!(
            reopened.abandon_formation(options()).await,
            Err(FaError::AbandonUnavailable(
                AbandonUnavailableReason::DkgComplete
            ))
        ));
        assert!(matches!(
            reopened.update_federation_metadata(
                FederationMetadataUpdate::name("Unfinished").unwrap(), MaintenanceRunOptions::default(),
            ).await,
            Err(FaError::MaintenanceWrongState { phase: actual }) if actual == phase
        ));
        assert!(reopened.inner.store.backup_payload().await.is_err());
        let starts = state.start_callbacks.lock().unwrap().len();
        let seats = state.create_calls.load(Ordering::SeqCst);
        // Let the fake consensus adopt the submitted directory on the next read.
        *state.meta_consensus_raw.lock().unwrap() = None;
        reopened.resume().await.unwrap();
        formed(&reopened.status());
        assert_eq!(state.start_callbacks.lock().unwrap().len(), starts);
        assert_eq!(state.create_calls.load(Ordering::SeqCst), seats);
        assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn completed_setup_stays_formed_through_failed_rechecks() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    drop(client);

    let reader = TestConsensusReader::new(state.clone());
    reader.fail_next(usize::MAX);
    let client = open_client_with_reader(
        database.clone(),
        payments.clone(),
        state.clone(),
        MgConfig::given_away(),
        reader.clone(),
    )
    .await;
    // An unreachable federation fails the recheck. The caller retries.
    assert!(matches!(
        client.resume().await,
        Err(FaError::InvalidManifoldGuardians(message)) if message.contains("unreachable")
    ));
    let status = client.status();
    assert_eq!(formed(&status).freshness, FormationFreshness::Unsynced);
    drop(client);
    // Let the cancelled driver's lease cleanup finish before reopening.
    tokio::task::yield_now().await;

    for fault in ["none", "identity", "directory"] {
        let fail = fault != "none";
        let mut reader = TestConsensusReader::new(state.clone());
        if fault == "identity" {
            reader
                .config
                .global
                .api_endpoints
                .remove(&fedimint_core::PeerId::from(0));
        }
        if fault == "directory" {
            reader.adopt(b"{}".to_vec());
            reader.force_value("{}");
        }
        let client = open_client_with_reader(
            database.clone(),
            payments.clone(),
            state.clone(),
            MgConfig::given_away(),
            reader,
        )
        .await;
        assert_eq!(
            formed(&client.status()).freshness,
            FormationFreshness::Unsynced
        );
        let mut observed = client.observe();
        let result = {
            let operation = client.resume();
            tokio::pin!(operation);
            loop {
                tokio::select! {
                    biased;
                    changed = observed.changed() => {
                        changed.unwrap();
                        formed(&observed.borrow_and_update());
                    }
                    result = &mut operation => break result,
                }
            }
        };
        assert_eq!(result.is_err(), fail);
        let status = client.status();
        let snapshot = formed(&status);
        assert_eq!(
            snapshot.freshness,
            if fail {
                FormationFreshness::Unsynced
            } else {
                FormationFreshness::Fresh
            }
        );
        let saved = client
            .inner
            .store
            .load_status(TestIdentity::fa_id())
            .await
            .unwrap();
        formed(&saved);
    }
}

#[tokio::test]
async fn a_formation_without_a_prepared_backup_records_a_publishable_generation() {
    // An older build reads the formed record as a restored backup and
    // publishes its generation unchanged when the contents match. No backup
    // may carry generation 0, so the record must not either.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let state = Arc::new(MgState::default());
    let client = open_client(database, payments, state, MgConfig::given_away()).await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    let stored = client
        .inner
        .store
        .formed_federation_payload(TestIdentity::fa_id())
        .await
        .unwrap();
    assert_eq!(stored.snapshot_generation, 1);
    let prepared = client.inner.store.backup_payload().await.unwrap();
    assert_eq!(prepared.payload.snapshot_generation, 1);
}

/// Replace one field of the live consensus metadata, or remove it with `None`.
fn edit_consensus_meta(state: &MgState, key: &str, value: Option<&str>) {
    let mut raw = state.meta_consensus_raw.lock().expect("test lock");
    let mut fields: BTreeMap<String, serde_json::Value> =
        serde_json::from_slice(raw.as_deref().expect("formed metadata")).unwrap();
    match value {
        Some(value) => fields.insert(key.to_owned(), serde_json::Value::String(value.to_owned())),
        None => fields.remove(key),
    }
    .expect("the field exists before the edit");
    *raw = Some(serde_json::to_vec(&fields).unwrap());
}

#[tokio::test]
async fn a_formed_federation_accepts_changed_fee_metadata() {
    // Guardians may vote new fee metadata. The recheck verifies the
    // federation and its seats, not the economics agreed at formation.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    drop(client);
    tokio::task::yield_now().await;
    let original = state.meta_consensus_raw.lock().unwrap().clone();

    for (key, value) in [
        ("fedi:guardian_fee_send_ppm", Some("12345")),
        (
            "fedi:guardian_fee_remittance_account",
            Some(r#"{"recipients":[]}"#),
        ),
        ("fedi:guardian_fee_remittance_account", None),
    ] {
        *state.meta_consensus_raw.lock().unwrap() = original.clone();
        edit_consensus_meta(&state, key, value);
        let client = open_client(
            database.clone(),
            payments.clone(),
            state.clone(),
            MgConfig::given_away(),
        )
        .await;
        client.resume().await.unwrap();
        assert_eq!(
            formed(&client.status()).freshness,
            FormationFreshness::Fresh,
            "{key} = {value:?}"
        );
        drop(client);
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn an_mg_claiming_a_foreign_peer_is_not_pinned_for_recovery() {
    // The FA must reject the invalid directory before persisting its target:
    // recovery replays target bytes exactly and cannot repair a foreign peer
    // once that target is durable.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state.attest_foreign_peer.store(true, Ordering::SeqCst);
    let client = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;

    let result = client.create_at(intent(), locators(), options()).await;

    assert!(
        matches!(&result, Err(FaError::InvalidManifoldGuardians(message))
            if message.contains("names peer 9") && message.contains("not a guardian seat")),
        "expected the directory to be rejected against the config, got {result:?}"
    );
    assert!(
        mg_state
            .meta_submissions
            .lock()
            .expect("test lock")
            .is_empty(),
        "an invalid directory must not reach a guardian vote"
    );

    mg_state.attest_foreign_peer.store(false, Ordering::SeqCst);
    client.resume().await.unwrap();
    formed(&client.status());
}

#[tokio::test]
async fn an_attested_fee_account_must_match_the_signed_seat_acceptance() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .attest_wrong_fee_account
        .store(true, Ordering::SeqCst);
    let client = open_client(database, payments, mg_state, MgConfig::given_away()).await;

    let result = client.create_at(intent(), locators(), options()).await;

    assert_eq!(
        result.as_ref().unwrap_err().code(),
        FaErrorCode::InvalidManifoldGuardians
    );
    assert!(
        matches!(result.as_ref(), Err(FaError::Mg(MgFailure {
                mg, operation: MgOperation::GetPeerAttestation,
                cause: MgCause::InvalidResponse,
            })) if *mg == manager_key(0).x_only_public_key().0),
        "expected the account rebind to fail before publication, got {result:?}"
    );
}

#[tokio::test]
async fn resume_replays_the_persisted_directory_without_refetching_attestations() {
    // Reassembling on resume could produce different bytes, and consensus only
    // accepts a value threshold guardians submitted byte-identically — so a
    // reassembling resume would never converge.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    let after_formation = mg_state.attestation_calls.load(Ordering::SeqCst);
    assert_eq!(after_formation, usize::from(MIN_FEDERATION_SIZE));

    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;
    reopened.resume().await.unwrap();

    assert_eq!(
        mg_state.attestation_calls.load(Ordering::SeqCst),
        after_formation,
        "resume refetched attestations instead of replaying the persisted directory"
    );
}

#[tokio::test]
async fn formed_resume_accepts_a_later_rate_without_fee_account_capabilities() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    client
        .propose_guardian_fees(2_500.try_into().unwrap(), None, options())
        .await
        .unwrap();
    drop(client);

    let reopened = open_client_with_fee_account(
        database,
        payments,
        mg_state,
        MgConfig::given_away(),
        TestFaFeeAccountProvider::unavailable(),
    )
    .await;
    reopened.resume().await.unwrap();
    formed(&reopened.status());
}

#[tokio::test]
async fn interrupted_formation_replays_its_persisted_fee_target() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .block_meta_indices
        .lock()
        .expect("test lock")
        .extend(0..usize::from(MIN_FEDERATION_SIZE));
    let original_provider = TestFaFeeAccountProvider::new(guardian_fee_account(30));
    let client = open_client_with_fee_account(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
        original_provider.clone(),
    )
    .await;
    let operation =
        tokio::spawn(async move { client.create_at(intent(), locators(), options()).await });
    mg_state.meta_call_blocked.notified().await;
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    mg_state.release_meta_calls.store(true, Ordering::SeqCst);
    mg_state.meta_call_release.notify_waiters();

    let replacement_provider = TestFaFeeAccountProvider::new(guardian_fee_account(29));
    let reopened = open_client_with_fee_account(
        database,
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        replacement_provider.clone(),
    )
    .await;
    reopened.resume().await.unwrap();

    assert_eq!(original_provider.requested_federations().len(), 1);
    assert!(replacement_provider.requested_federations().is_empty());
    let recipients = mg_state
        .fee_submissions
        .lock()
        .expect("test lock")
        .values()
        .next()
        .expect("replayed fee target")
        .1
        .clone();
    let recipients: serde_json::Value = serde_json::from_str(&recipients).unwrap();
    let recipients = recipients["recipients"].as_array().unwrap();
    assert!(recipients.iter().any(|entry| {
        entry["account"] == serde_json::to_value(guardian_fee_account(30)).unwrap()
    }));
    assert!(!recipients.iter().any(|entry| {
        entry["account"] == serde_json::to_value(guardian_fee_account(29)).unwrap()
    }));
}

#[tokio::test]
async fn exact_formation_readback_wins_over_late_already_published() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .meta_terminal_errors
        .lock()
        .expect("test lock")
        .insert(
            usize::from(MIN_FEDERATION_SIZE) - 1,
            ManifoldGuardianError::FormationMetaAlreadyPublished,
        );
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state,
        MgConfig::given_away(),
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    formed(&client.status());
}

#[tokio::test]
async fn fee_rate_uses_terminal_maintenance_rejection() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    mg_state
        .meta_terminal_errors
        .lock()
        .expect("test lock")
        .extend(
            (0..usize::from(MIN_FEDERATION_SIZE))
                .map(|index| (index, ManifoldGuardianError::MetaValueInvalid)),
        );

    assert!(matches!(
        client
            .propose_guardian_fees(2_500.try_into().unwrap(), None, options())
            .await,
        Err(FaError::MaintenanceRejected { .. })
    ));
}

#[tokio::test]
async fn a_post_dkg_consensus_read_may_outlast_the_request_timeout() {
    // A large federation's config download and threshold agreement can take
    // longer than one ordinary MG request; the read must not be cut at it.
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    let read_delay = Duration::from_millis(400);
    assert!(
        read_delay > Duration::from_millis(200),
        "longer than options() request_timeout"
    );
    reader.delay_reads(read_delay);
    let started_reads = reader.started_reads.clone();
    let (payments, _) = TestPayments::new();
    let client = open_client_with_reader(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;
    let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_millis(1),
        run_timeout: Duration::from_secs(10),
        request_timeout: Duration::from_millis(200),
    })
    .unwrap();

    client
        .create_at(intent(), locators(), options)
        .await
        .unwrap();

    formed(&client.status());
    let invite_calls = mg_state.invite_calls.load(Ordering::SeqCst);
    let reads = started_reads.load(Ordering::SeqCst);
    // No read was abandoned: the config read, the metadata base read and the
    // confirming read each ran once.
    assert_eq!(reads, 3, "consensus reads started");
    assert_eq!(invite_calls, locators().len(), "one invite fetch per seat");
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_post_dkg_consensus_read_is_retried_within_the_run() {
    // A read that hangs is cut at its own budget and retried, instead of
    // failing the run and repeating MG connection, status and invite calls.
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    reader.stall_next(1);
    let started_reads = reader.started_reads.clone();
    let (payments, _) = TestPayments::new();
    let client = open_client_with_reader(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;

    client
        .create_at(intent(), locators(), FormationRunOptions::default())
        .await
        .unwrap();

    formed(&client.status());
    assert_eq!(
        started_reads.load(Ordering::SeqCst),
        4,
        "one stalled read, then three"
    );
    assert_eq!(
        mg_state.invite_calls.load(Ordering::SeqCst),
        locators().len(),
        "the run did not restart"
    );
}

/// A formation stopped in `PublishingSeatBindings`, as when its run timed
/// out before the metadata vote reached consensus, reopened on a new client.
/// The earlier votes are gone, so the reopened run has to vote again.
async fn reopened_while_publishing_seat_bindings(mg_state: Arc<MgState>) -> TestClient {
    let reopened = reopened_after_unconfirmed_votes(mg_state.clone()).await;
    mg_state.meta_submissions.lock().unwrap().clear();
    mg_state.fee_submissions.lock().unwrap().clear();
    reopened
}

/// A formation stopped in `PublishingSeatBindings` after every seat voted,
/// reopened on a new client. Consensus adopts the votes on its next read.
async fn reopened_after_unconfirmed_votes(mg_state: Arc<MgState>) -> TestClient {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let reader = TestConsensusReader::new(mg_state.clone());
    reader.force_value("{}");
    let client = open_client_with_reader(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;
    assert!(matches!(
        client.create_at(intent(), locators(), options()).await,
        Err(FaError::Timeout(_))
    ));
    drop(client);
    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;
    assert_eq!(
        formation(&reopened.status()).phase,
        FormationPhase::PublishingSeatBindings
    );
    // Drop the forced value, so that the next read adopts the votes.
    *mg_state.meta_consensus_raw.lock().unwrap() = None;
    reopened
}

#[tokio::test]
async fn a_post_dkg_resume_retries_mg_connections_within_the_run() {
    // On a poor network single MG connections fail intermittently. The seats
    // exist, so a failed dial is retried in the next wave instead of ending
    // the run, even while too few seats voted for consensus.
    let mg_state = Arc::new(MgState::default());
    let reopened = reopened_while_publishing_seat_bindings(mg_state.clone()).await;
    let connects = mg_state.connect_calls.load(Ordering::SeqCst);
    mg_state
        .connect_failures_remaining
        .store(3, Ordering::SeqCst);

    reopened.resume_with_options(options()).await.unwrap();

    formed(&reopened.status());
    assert_eq!(
        mg_state.connect_calls.load(Ordering::SeqCst) - connects,
        locators().len() + 3,
        "every seat connected once, plus one retry per injected failure"
    );
}

#[tokio::test]
async fn a_post_dkg_resume_dials_mgs_concurrently_and_retries_a_timed_out_dial() {
    // A dial that hangs until the request timeout must neither hold back the
    // other seats' votes nor end the run. The other six seats are a consensus
    // threshold, so the hung seat is not needed again.
    let mg_state = Arc::new(MgState::default());
    let reopened = reopened_while_publishing_seat_bindings(mg_state.clone()).await;
    let next = mg_state
        .connect_attempts
        .lock()
        .unwrap()
        .get(&0)
        .copied()
        .unwrap_or(0)
        + 1;
    *mg_state.hang_connect_on_attempt.lock().unwrap() = Some((0, next));
    let effect_log = Arc::new(Mutex::new(Vec::new()));
    *mg_state.effect_log.lock().unwrap() = Some(effect_log.clone());

    reopened.resume_with_options(options()).await.unwrap();

    formed(&reopened.status());
    assert_eq!(
        mg_state.connect_attempts.lock().unwrap().get(&0).copied(),
        Some(next),
        "consensus adopted the vote without the hung seat"
    );
    let connected: Vec<usize> = effect_log
        .lock()
        .unwrap()
        .iter()
        .filter_map(|effect| match effect {
            TestEffect::MgConnected(index) => Some(*index),
            _ => None,
        })
        .collect();
    let mut others = connected.clone();
    others.sort_unstable();
    assert_eq!(
        others,
        (1..locators().len()).collect::<Vec<_>>(),
        "every other seat connected while seat 0's dial hung: {connected:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_saved_formation_proposal_resumes_without_every_mg() {
    // Seven guardians need five matching votes. A proposal that consensus
    // already carries needs no MG; an unpublished one needs only enough
    // reachable voters.
    for (already_adopted, offline) in [
        (true, vec![0, 1, 2, 3, 4, 5, 6]),
        (false, vec![0, 6]),
        (false, vec![0, 3, 6]),
    ] {
        let mg_state = Arc::new(MgState::default());
        let reopened = if already_adopted {
            reopened_after_unconfirmed_votes(mg_state.clone()).await
        } else {
            reopened_while_publishing_seat_bindings(mg_state.clone()).await
        };
        let connects = mg_state.connect_calls.load(Ordering::SeqCst);
        let attestations = mg_state.attestation_calls.load(Ordering::SeqCst);
        let starts = mg_state.start_callbacks.lock().unwrap().len();
        mg_state
            .offline_indices
            .lock()
            .unwrap()
            .extend(offline.iter().copied());

        let result = reopened.resume_with_options(options()).await;

        if offline.len() == 3 {
            assert!(
                matches!(
                    &result,
                    // A dial the deadline cuts off reports a timeout.
                    Err(FaError::Mg(MgFailure {
                        operation: MgOperation::Connect,
                        cause: MgCause::Transport | MgCause::Timeout,
                        ..
                    }))
                ),
                "four votes cannot confirm a seven-guardian proposal: {result:?}"
            );
            assert_eq!(
                formation(&reopened.status()).phase,
                FormationPhase::PublishingSeatBindings
            );
            assert!(reopened.inner.store.backup_payload().await.is_err());
            mg_state.offline_indices.lock().unwrap().remove(&3);
            reopened.resume_with_options(options()).await.unwrap();
        } else {
            result.expect("a saved proposal does not need every MG");
        }
        formed(&reopened.status());
        assert_eq!(
            mg_state.attestation_calls.load(Ordering::SeqCst),
            attestations,
            "the saved proposal is replayed, not rebuilt"
        );
        assert_eq!(mg_state.start_callbacks.lock().unwrap().len(), starts);
        if already_adopted {
            assert_eq!(
                mg_state.connect_calls.load(Ordering::SeqCst),
                connects,
                "consensus already carried the proposal"
            );
        }
    }
}

#[tokio::test]
async fn a_saved_formation_proposal_waits_for_adoption_after_a_threshold_voted() {
    // Consensus adopts a vote some reads after the guardians accepted it.
    // Once five of seven seats voted, one failing seat, whether offline or
    // refusing, must not end the run before the federation adopts.
    for refusing in [false, true] {
        let mg_state = Arc::new(MgState::default());
        let reopened = reopened_while_publishing_seat_bindings(mg_state.clone()).await;
        if refusing {
            mg_state
                .meta_terminal_errors
                .lock()
                .unwrap()
                .insert(0, ManifoldGuardianError::Unauthorized);
        } else {
            mg_state.offline_indices.lock().unwrap().insert(0);
        }
        reopened
            .inner
            .ports
            .consensus_reader
            .delayed_formation_reads
            .store(3, Ordering::SeqCst);

        reopened
            .resume_with_options(options())
            .await
            .expect("six votes are adopted on a later read");

        formed(&reopened.status());
        assert_eq!(
            mg_state.meta_submissions.lock().unwrap().len(),
            locators().len() - 1
        );
    }
}

#[tokio::test]
async fn a_saved_formation_proposal_stops_dialing_once_a_threshold_voted() {
    // Six of seven seats vote in the first wave while seat 0's dial fails.
    // Consensus adopts only some reads later. A later dial to seat 0 would
    // hang until the deadline, so after a threshold voted the run must only
    // read consensus.
    let mg_state = Arc::new(MgState::default());
    let reopened = reopened_while_publishing_seat_bindings(mg_state.clone()).await;
    let next = mg_state
        .connect_attempts
        .lock()
        .unwrap()
        .get(&0)
        .copied()
        .unwrap_or(0)
        + 1;
    *mg_state.fail_connect_on_attempt.lock().unwrap() = Some((0, next));
    *mg_state.hang_connect_on_attempt.lock().unwrap() = Some((0, next + 1));
    reopened
        .inner
        .ports
        .consensus_reader
        .delayed_formation_reads
        .store(3, Ordering::SeqCst);
    // A request bound longer than the run lets the hung dial reach the
    // deadline.
    let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_millis(1),
        run_timeout: Duration::from_secs(2),
        request_timeout: Duration::from_secs(10),
    })
    .unwrap();

    reopened
        .resume_with_options(options)
        .await
        .expect("six votes are adopted without another dial");

    formed(&reopened.status());
    assert_eq!(
        mg_state.connect_attempts.lock().unwrap().get(&0).copied(),
        Some(next),
        "seat 0 was dialed only in the first wave"
    );
}

#[tokio::test]
async fn dkg_start_retries_a_seat_while_its_guardian_restarts() {
    // A guardian whose ceremony failed restarts its process, and its seat
    // answers StartDkg with `SeatUnavailable` until the new process is ready
    // for parameters; that is retried, not fatal.
    let mg_state = Arc::new(MgState::default());
    mg_state.unavailable_starts.lock().unwrap().insert(3, 2);
    let client = open_client(
        MemDatabase::new().into_database(),
        TestPayments::new().0,
        mg_state.clone(),
        MgConfig::given_away(),
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    formed(&client.status());
    assert_eq!(
        mg_state.unavailable_starts.lock().unwrap()[&3],
        0,
        "both unavailable answers were retried"
    );
}

#[tokio::test]
async fn dkg_recovery_retries_an_attestation_while_a_guardian_restarts() {
    // A run that stopped at `DkgComplete` has no saved proposal yet, so it
    // needs every seat's attestation. A guardian process that restarts
    // answers `SeatUnavailable` for a while; that is retried, not fatal.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    reader.fail_next(usize::MAX);
    let client = open_client_with_reader(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;
    assert!(matches!(
        client.create_at(intent(), locators(), options()).await,
        Err(FaError::Timeout(_))
    ));
    assert_eq!(
        formation(&client.status()).phase,
        FormationPhase::DkgComplete
    );
    drop(client);
    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;
    mg_state
        .unavailable_attestations
        .lock()
        .unwrap()
        .insert(3, 2);

    reopened.resume_with_options(options()).await.unwrap();

    formed(&reopened.status());
    assert_eq!(
        mg_state.unavailable_attestations.lock().unwrap()[&3],
        0,
        "both unavailable answers were retried"
    );
    assert_eq!(
        mg_state.attestation_calls.load(Ordering::SeqCst),
        locators().len() + 2
    );
}

#[tokio::test]
async fn a_post_dkg_resume_still_ends_at_the_deadline_when_an_mg_stays_unreachable() {
    let mg_state = Arc::new(MgState::default());
    let reopened = reopened_while_publishing_seat_bindings(mg_state.clone()).await;
    mg_state
        .connect_failures_remaining
        .store(usize::MAX, Ordering::SeqCst);

    let started = std::time::Instant::now();
    let result = reopened.resume_with_options(options()).await;

    assert!(
        matches!(
            result,
            // A dial the deadline cuts off reports a timeout.
            Err(FaError::Mg(MgFailure {
                operation: MgOperation::Connect,
                cause: MgCause::Transport | MgCause::Timeout,
                ..
            }))
        ),
        "{result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "bounded by the 2 s run"
    );
    assert_eq!(
        formation(&reopened.status()).phase,
        FormationPhase::PublishingSeatBindings
    );
}

#[tokio::test]
async fn a_transient_consensus_read_failure_is_retried() {
    // An unreachable federation is a reason to wait, not to fail a formation
    // whose directory may already be in consensus.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    reader.fail_next(3);
    let client = open_client_with_reader(
        database,
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    formed(&client.status());
}

#[tokio::test]
async fn pre_payment_abandon_wipes_a_parked_paid_formation_to_idle() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    seed_quoted_selected_purchase(&client).await;
    drop(client);
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    assert!(!formation(&client.status()).payment_outputs_started);

    client.abandon_formation(options()).await.unwrap();

    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.recover_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);

    // The wipe is durable: a reopened client sees no formation to resume,
    // and a fresh creation is accepted.
    let reopened = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert!(matches!(
        reopened.resume().await,
        Err(FaError::NoActiveFormation)
    ));
    reopened
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    formed(&reopened.status());
}

#[tokio::test]
async fn pre_payment_abandon_forfeits_accepted_free_seats() {
    // A free formation can hold MG-accepted seats before any payment
    // exists. A pre-output refusal abandons the purchase, which is still
    // value-safe — no money moved — but the accepted seats are forfeited
    // server-side, not released.
    let database = MemDatabase::new().into_database();
    let (payments, _payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::given_away()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let error = client
        .create_at(intent(), locators(), options())
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::SelectedMgUnavailable,
                failure: Some(MgFailure {
                    operation: MgOperation::CreateSeat,
                    cause: MgCause::OfferChanged,
                    ..
                }),
            }
        ),
        "{error}"
    );
    assert!(
        mg_state.create_calls.load(Ordering::SeqCst) > 1,
        "sibling free seats were accepted server-side before the refusal",
    );
    assert_eq!(client.status(), FaStatus::Idle);

    let reopened = open_client(database, payments, mg_state, MgConfig::given_away()).await;
    assert_eq!(reopened.status(), FaStatus::Idle);
}

#[tokio::test]
async fn abandon_after_commercial_authorization_before_outputs_is_value_safe() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state, MgConfig::paid()).await;
    seed_authorized_selected_purchase(&client).await;

    client.abandon_formation(options()).await.unwrap();
    assert_eq!(client.status(), FaStatus::Idle);
    assert!(matches!(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
        FaRecovery::Idle
    ));
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn every_mg_connection_resolves_before_first_wallet_output_poll() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let effect_log = Arc::new(Mutex::new(Vec::new()));
    *payment_state.effect_log.lock().expect("test lock") = Some(effect_log.clone());
    *mg_state.effect_log.lock().expect("test lock") = Some(effect_log.clone());

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    let effects = effect_log.lock().expect("test effect log");
    let first_output = effects
        .iter()
        .position(|effect| *effect == TestEffect::PaymentOutputPolled)
        .expect("paid formation polls a wallet output");
    let mut connections = vec![0usize; usize::from(MIN_FEDERATION_SIZE)];
    for effect in &effects[..first_output] {
        if let TestEffect::MgConnected(index) = effect {
            connections[*index] += 1;
        }
    }
    // One connection obtained each quote; the second is the final preflight.
    assert!(
        connections.iter().all(|count| *count >= 2),
        "every MG completed the final preflight before funding: {connections:?}"
    );
}

#[tokio::test]
async fn completed_payment_is_durable_before_the_next_funding_call_starts() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let effect_log = Arc::new(Mutex::new(Vec::new()));
    *payment_state.effect_log.lock().expect("test lock") = Some(effect_log.clone());
    let checkpoint_log = effect_log.clone();
    client
        .inner
        .store
        .set_seat_checkpoint_hook(Arc::new(move |_index| {
            checkpoint_log
                .lock()
                .expect("test effect log")
                .push(TestEffect::SeatCheckpointed);
        }));

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    // Both events are appended synchronously: payment entry in the wallet
    // call, and checkpoint completion immediately after the database commit.
    // The old concurrent funding wave therefore records payment two before
    // any checkpoint and deterministically fails this assertion.
    let effects = effect_log.lock().expect("test effect log");
    let payment_entries = effects
        .iter()
        .enumerate()
        .filter_map(|(position, effect)| {
            (*effect == TestEffect::PaymentOutputPolled).then_some(position)
        })
        .collect::<Vec<_>>();
    let first_checkpoint = effects
        .iter()
        .position(|effect| *effect == TestEffect::SeatCheckpointed)
        .expect("paid formation checkpoints its first seat");
    assert!(payment_entries.len() >= 2);
    assert!(
        first_checkpoint < payment_entries[1],
        "payment two entered before payment one's durable checkpoint: {effects:?}"
    );
    drop(effects);

    // A formed federation records a seat id for every seat.
    assert_eq!(
        formed(&client.status()).seats.len(),
        usize::from(MIN_FEDERATION_SIZE),
        "every paid seat is durable after the blocked next payment resumes",
    );
}

#[tokio::test]
async fn stale_lease_cannot_arm_payment_outputs_after_takeover() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(12_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let (payments, payment_state) = TestPayments::new();
    let client = open_client_with_store(
        store.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let requirements = seed_authorized_selected_purchase(&client).await;
    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    // Everything but the lease fence would let this arm succeed.
    store
        .record_payment_reservation(
            &recovery.snapshot.formation_id,
            &crate::db::payment_reservation_id(&recovery.snapshot.formation_id, &requirements),
        )
        .await
        .unwrap();

    let stale = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    stale.renew().await.unwrap();
    now.store(12_006, Ordering::SeqCst);
    let replacement = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();

    let error = stale
        .arm_payment_outputs_started(
            &recovery.snapshot.formation_id,
            test_peer_badge_verifier().provenance().into(),
        )
        .await
        .expect_err("a replaced driver cannot arm wallet output generation");
    assert!(matches!(error, FaError::Busy), "{error}");
    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());
    assert!(!recovery.payment_outputs_started);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    replacement.renew().await.unwrap();
}

#[tokio::test]
async fn stale_lease_cannot_abandon_formation_after_takeover() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(13_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let (payments, _) = TestPayments::new();
    let client = open_client_with_store(
        store.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    seed_quoted_selected_purchase(&client).await;
    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());

    let stale = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    now.store(13_006, Ordering::SeqCst);
    let replacement = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();

    let error = stale
        .abandon_formation(&recovery.snapshot.formation_id)
        .await
        .expect_err("a replaced driver cannot wipe formation state");
    assert!(matches!(error, FaError::Busy), "{error}");
    assert!(matches!(
        store.load_recovery(TestIdentity::fa_id()).await.unwrap(),
        db::FaRecovery::Formation(_)
    ));
    replacement.renew().await.unwrap();
}

#[tokio::test]
async fn expired_lease_cannot_abandon_formation_after_forward_clock_jump() {
    let database = MemDatabase::new().into_database();
    let now = Arc::new(AtomicU64::new(14_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(database, clock);
    let (payments, _) = TestPayments::new();
    let client = open_client_with_store(
        store.clone(),
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    seed_quoted_selected_purchase(&client).await;
    let recovery = active_recovery(store.load_recovery(TestIdentity::fa_id()).await.unwrap());

    let stale = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    now.store(14_006, Ordering::SeqCst);

    let error = stale
        .abandon_formation(&recovery.snapshot.formation_id)
        .await
        .expect_err("an expired driver cannot wipe formation state");
    assert!(matches!(error, FaError::Busy), "{error}");
    assert!(matches!(
        store.load_recovery(TestIdentity::fa_id()).await.unwrap(),
        db::FaRecovery::Formation(_)
    ));
    let replacement = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    replacement.renew().await.unwrap();
}

#[tokio::test]
async fn pre_output_cleanup_retains_formation_when_wallet_release_fails() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::paid(),
    )
    .await;
    let requirements = seed_authorized_selected_purchase(&client).await;
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let reservation_id =
        crate::db::payment_reservation_id(&recovery.snapshot.formation_id, &requirements);
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .insert(
            reservation_id.as_str().to_owned(),
            TestReservation {
                quote_ids: requirements
                    .seats
                    .iter()
                    .map(|seat| seat.quote_id)
                    .collect(),
                started: HashSet::new(),
                terminal: HashSet::new(),
                released: HashSet::new(),
            },
        );
    payment_state
        .fail_whole_release
        .store(true, Ordering::SeqCst);

    assert!(matches!(
        client.abandon_formation(options()).await,
        Err(FaError::Payment(message)) if message.contains("release failure")
    ));
    assert!(matches!(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
        FaRecovery::Formation(_)
    ));
    assert_eq!(
        payment_state.reservations.lock().expect("test lock").len(),
        1,
        "a failed release keeps the reconstructable wallet hold",
    );

    payment_state
        .fail_whole_release
        .store(false, Ordering::SeqCst);
    client.abandon_formation(options()).await.unwrap();
    assert_eq!(client.status(), FaStatus::Idle);
    assert!(
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .is_empty()
    );
}

#[tokio::test]
async fn abandon_survives_authorization_invalidation() {
    // Clearing a terminal quote invalidates the aggregate commercial authorization,
    // but the independent output-generation tombstone must keep gating
    // abandon after the authorization itself is gone.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let requirements = seed_quoted_selected_purchase(&client).await;
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    arm_payment_outputs_for_test(
        &client.inner.store,
        &recovery.snapshot.formation_id,
        &requirements,
    )
    .await;
    let old_quote = recovery.seats[0]
        .signed_quote
        .clone()
        .expect("journaled paid quote");
    client
        .inner
        .store
        .mark_replacement_required(&recovery.snapshot.formation_id, 0, &old_quote)
        .await
        .unwrap();
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        recovery.test_payment_authorization().is_none(),
        "clearing a quote invalidated the aggregate authorization",
    );

    let error = client.abandon_formation(options()).await.unwrap_err();
    assert!(
        matches!(
            error,
            FaError::AbandonUnavailable(AbandonUnavailableReason::PaymentOutputsStarted)
        ),
        "{error}"
    );
}

#[tokio::test]
async fn commercial_authorization_does_not_imply_the_output_tombstone() {
    // Schema 9 deliberately separates commercial quote authorization from
    // the irreversible output-generation boundary. Reconstructing the former
    // must never synthesize the latter.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state, MgConfig::paid()).await;
    seed_authorized_selected_purchase(&client).await;
    client
        .inner
        .store
        .clear_authorization_tombstone_for_test()
        .await;

    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        recovery.payment_authorization_recorded,
        "the loader derives the tombstone from a present authorization",
    );
    assert!(!recovery.payment_outputs_started);
    client.abandon_formation(options()).await.unwrap();
    assert_eq!(client.status(), FaStatus::Idle);
}

#[tokio::test]
async fn abandon_after_formed_is_a_typed_error() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state, MgConfig::given_away()).await;
    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();
    formed(&client.status());

    let error = client.abandon_formation(options()).await.unwrap_err();
    assert!(
        matches!(
            error,
            FaError::AbandonUnavailable(AbandonUnavailableReason::DkgComplete)
        ),
        "{error}"
    );
    assert!(matches!(client.status(), FaStatus::Formed(_)));
}

#[tokio::test]
async fn abandon_without_an_active_formation_is_a_typed_error() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;
    assert!(matches!(
        client.abandon_formation(options()).await,
        Err(FaError::NoActiveFormation)
    ));
}

fn capped_paid_intent(max_total_msats: u64) -> FormationIntent {
    intent()
        .with_max_total_msats(max_total_msats)
        .expect("valid test spending cap")
}

fn compatible_intent() -> FormationIntent {
    FormationIntent::new(
        Some(FederationName("Test Federation".to_owned())),
        FederationSize(MIN_FEDERATION_SIZE),
        PlanPreference::InfiniteBestEffort,
        FedimintdVersionRange::new(
            "0.12.0".parse().expect("range minimum parses"),
            "0.12.3".parse().expect("range maximum parses"),
        )
        .expect("test range is ordered"),
    )
    .expect("compatible test intent is valid")
}

#[test]
fn fedimintd_range_and_dkg_identity_enforce_separate_boundaries() {
    let range = FedimintdVersionRange::new(
        "0.11.1-fedi17+fedi".parse().expect("minimum parses"),
        "0.11.3".parse().expect("maximum parses"),
    )
    .expect("ordered release range");

    assert!(range.contains(&"0.11.1-fedi99+fedi".parse().expect("version parses")));
    assert!(range.contains(&"0.11.2+fedi".parse().expect("version parses")));
    assert!(!range.contains(&"0.11.3+fedi".parse().expect("version parses")));
    assert!(
        range.overlaps_dkg(
            &"0.11.9+fedi"
                .parse::<FedimintdVersion>()
                .expect("version parses")
                .dkg_version()
        )
    );
    assert!(
        !range.overlaps_dkg(
            &"0.12.0+fedi"
                .parse::<FedimintdVersion>()
                .expect("version parses")
                .dkg_version()
        )
    );
    assert!(
        FedimintdVersionRange::new(
            "0.11.2".parse().expect("minimum parses"),
            "0.11.2".parse().expect("maximum parses"),
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<FedimintdVersionRange>(serde_json::json!({
            "minimum": {"major": 0, "minor": 11, "patch": 2},
            "maximum_exclusive": {"major": 0, "minor": 11, "patch": 1}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<FedimintdVersionRange>(serde_json::json!({
            "minimum": {"major": 0, "minor": 11, "patch": 1},
            "maximum_exclusive": {"major": 0, "minor": 12, "patch": 0},
            "include_prereleases": false
        }))
        .is_err()
    );
}

#[test]
fn resolved_intent_requires_an_allowed_fedi_dkg_identity() {
    for version in ["0.12.2", "0.12.2+acme", "0.13.0+fedi"] {
        assert!(
            compatible_intent()
                .resolve_for_dkg(
                    FederationName("Rejected DKG".to_owned()),
                    version
                        .parse::<FedimintdVersion>()
                        .expect("version parses")
                        .dkg_version(),
                )
                .is_err(),
            "{version} must not produce durable formation intent"
        );
    }
}

#[test]
fn spending_cap_rejects_zero_and_roundtrips_through_the_strict_schema() {
    assert!(matches!(
        intent().with_max_total_msats(0),
        Err(FaError::InvalidIntent(_))
    ));
    assert!(
        serde_json::from_value::<FormationIntent>(serde_json::json!({
            "federation_name": null,
            "federation_size": 7,
            "plan": "infinite_best_effort",
            "fedimintd_versions": {"minimum":{"major":0,"minor":11,"patch":1},"maximum_exclusive":{"major":0,"minor":11,"patch":2}},
            "max_total_msats": 0,
        }))
        .is_err()
    );

    // A capped intent roundtrips, and a capless intent serializes without
    // the field so pre-cap consumers keep decoding it.
    let capped = capped_paid_intent(1_234);
    let value = serde_json::to_value(&capped).unwrap();
    assert_eq!(value["max_total_msats"], serde_json::json!(1_234));
    assert_eq!(
        serde_json::from_value::<FormationIntent>(value).unwrap(),
        capped
    );
    let capless = serde_json::to_value(intent()).unwrap();
    assert!(
        capless
            .as_object()
            .unwrap()
            .get("max_total_msats")
            .is_none()
    );
    assert_eq!(
        serde_json::from_value::<FormationIntent>(capless)
            .unwrap()
            .max_total_msats(),
        None
    );
    // Unknown fields stay rejected alongside the evolved optional field.
    assert!(
        serde_json::from_value::<FormationIntent>(serde_json::json!({
            "federation_name": null,
            "federation_size": 7,
            "plan": "infinite_best_effort",
            "fedimintd_versions": {"minimum":{"major":0,"minor":11,"patch":1},"maximum_exclusive":{"major":0,"minor":11,"patch":2}},
            "max_total_msat": 5,
        }))
        .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn slow_payment_preparation_and_recovery_keep_the_exact_payment() {
    for interrupt in [false, true] {
        let database = MemDatabase::new().into_database();
        let (payments, payment_state) = TestPayments::new();
        // Acceptance fits the ordinary 30-second request cap, but collecting
        // signatures afterward does not. Recovery itself also exceeds that cap.
        *payment_state
            .first_payment_acceptance_delay
            .lock()
            .expect("test lock") = Duration::from_millis(29_600);
        *payment_state
            .payment_signatures_delay
            .lock()
            .expect("test lock") = Duration::from_secs(95);
        let mg_state = Arc::new(MgState::default());
        let started = tokio::time::Instant::now();
        let clock = Arc::new(move || 10_000 + started.elapsed().as_secs());
        let store = db::FaStore::new_with_lease_clock(database, clock);
        let client = open_client_with_store(
            store.clone(),
            payments.clone(),
            mg_state.clone(),
            MgConfig::paid(),
        )
        .await;
        let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
            run_timeout: Duration::from_secs(if interrupt { 40 } else { 600 }),
            ..Default::default()
        })
        .unwrap();
        let result = client
            .create_at(
                capped_paid_intent(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
                locators(),
                options,
            )
            .await;
        if interrupt {
            assert!(matches!(result, Err(FaError::Timeout(_))), "{result:?}");
            assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 1);
            let paid_quote = payment_state.created_quotes.lock().expect("test lock")[0];
            drop(client);
            let reopened =
                open_client_with_store(store, payments, mg_state, MgConfig::paid()).await;
            reopened
                .resume()
                .await
                .expect("recover signatures without another payment");
            formed(&reopened.status());
            assert_eq!(
                payment_state
                    .created_quotes
                    .lock()
                    .expect("test lock")
                    .iter()
                    .filter(|quote| **quote == paid_quote)
                    .count(),
                1,
            );
        } else {
            result.expect("payment preparation can outlast a network request");
            formed(&client.status());
        }
        assert_eq!(
            payment_state.create_calls.load(Ordering::SeqCst),
            usize::from(MIN_FEDERATION_SIZE),
            "fund each seat once, including after an interrupted payment",
        );
    }
}

#[tokio::test]
async fn under_cap_paid_formation_self_authorizes_and_forms() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;

    client
        .create_at(
            capped_paid_intent(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
            locators(),
            options(),
        )
        .await
        .unwrap();

    let status = client.status();
    formed(&status);

    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE),
        "the self-authorized run funded every paid seat without an explicit call",
    );
}

#[tokio::test]
async fn pay_and_create_uses_the_explicit_ready_payer_and_arms_outputs() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap();

    formed(&client.status());
    assert!(
        mg_state
            .quote_records
            .lock()
            .expect("test lock")
            .iter()
            .all(|record| record.payment_federation_id.as_ref() == Some(&payment_federation_id())),
        "every paid quote must name the explicitly selected payer",
    );
    assert!(payment_state.readiness_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test]
async fn selected_formation_persists_and_enforces_its_compatible_release() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    set_mg_version(&mg_state, 0, "0.12.1+fedi");
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    client
        .pay_and_create(
            compatible_intent(),
            compatible_selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .expect("every live MG offers a build in the sealed cohort");

    formed(&client.status());
    assert!(
        mg_state
            .quote_records
            .lock()
            .expect("test lock")
            .iter()
            .any(|record| record.fedimintd_version.to_string() == "0.12.1+fedi"),
        "same-minor patch drift is used for the exact quote",
    );
}

#[tokio::test]
async fn selected_mg_minor_drift_requires_fresh_selection_before_payment() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    set_mg_version(&mg_state, 0, "0.13.0+fedi");
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;

    let error = client
        .pay_and_create(
            compatible_intent(),
            compatible_selection_approval(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
            payment_federation_id(),
            options(),
        )
        .await
        .expect_err("a different live minor invalidates the selected set");

    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::GetAvailability,
                cause: MgCause::UnsupportedVersion,
                ..
            })
        }
    ));
    assert!(matches!(client.status(), FaStatus::Idle));
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert!(
        mg_state
            .quote_records
            .lock()
            .expect("test lock")
            .iter()
            .all(|record| record.fedimintd_version.dkg_version()
                == fedimintd_version().dkg_version())
    );
}

#[tokio::test]
async fn reopen_preserves_the_selected_dkg_identity_and_accepts_patch_skew() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let resolved = compatible_intent()
        .with_max_total_msats(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE))
        .unwrap()
        .resolve_for_dkg(
            FederationName("Restart Range".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("restart-range".to_owned()),
            resolved,
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs() + 120))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    drop(client);
    set_mg_version(&mg_state, 0, "0.12.2+fedi");

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let persisted = formation(&reopened.status()).clone();
    assert_eq!(
        persisted.intent.fedimintd_dkg_version,
        fedimintd_version().dkg_version()
    );
    assert_eq!(
        persisted
            .intent
            .fedimintd_versions
            .maximum_exclusive()
            .to_string(),
        "0.12.3"
    );
    reopened
        .resume()
        .await
        .expect("reopen accepts patch skew inside the persisted DKG identity");
    formed(&reopened.status());
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE)
    );
}

#[tokio::test]
async fn persisted_formation_rejects_a_cross_minor_replacement() {
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    registry.advertisements.lock().expect("test lock").push(
        selection::issuer_ad_for_version_and_service_key_at(
            &mg_keys(20),
            &discovery::issuer_keys(0),
            PAYMENT_AMOUNT_MSATS,
            "0.13.0+fedi",
            manager_key(20).x_only_public_key().0,
            test_now_secs(),
        ),
    );
    let (payments, _) = TestPayments::new();
    let client = open_client_with_registry(
        MemDatabase::new().into_database(),
        payments,
        Arc::new(MgState::default()),
        MgConfig {
            create_behavior: CreateBehavior::RefuseFirstQuote,
            ..MgConfig::paid()
        },
        registry,
    )
    .await;

    let error = client
        .pay_and_create(
            compatible_intent(),
            compatible_selection_approval(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
            payment_federation_id(),
            options(),
        )
        .await
        .expect_err("the original selected guardian refuses its paid presentation");
    assert!(matches!(
        &error,
        FaError::Mg(MgFailure {
            cause: MgCause::OfferChanged,
            ..
        })
    ));
    let persisted = formation(&client.status()).clone();
    assert_eq!(
        persisted.intent.fedimintd_dkg_version,
        fedimintd_version().dkg_version()
    );
    assert!(matches!(
        persisted.action_required,
        Some(FormationActionRequired::ReplaceGuardians(_))
    ));

    let error = client
        .preview_mg_replacements(crate::MgDiscoveryOptions::default())
        .await
        .expect_err("replacement discovery keeps the persisted DKG identity");
    assert!(matches!(
        &error,
        FaError::InsufficientMgSeats {
            selected: 0,
            eligible: 0,
            ..
        }
    ));
}

#[tokio::test]
async fn selected_connection_failure_retries_before_requesting_replacement() {
    let database = MemDatabase::new().into_database();
    let (payments, _payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .connect_failures_remaining
        .store(1, Ordering::SeqCst);
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap();

    formed(&client.status());
    assert!(mg_state.connect_calls.load(Ordering::SeqCst) > usize::from(MIN_FEDERATION_SIZE));
}

#[tokio::test]
async fn selected_availability_transport_failure_reconnects_before_payment() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .availability_transport_failures_remaining
        .store(1, Ordering::SeqCst);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap();

    formed(&client.status());
    assert!(mg_state.availability_calls.load(Ordering::SeqCst) > usize::from(MIN_FEDERATION_SIZE));
}

#[tokio::test]
async fn selected_quote_transport_failure_reconnects_before_payment() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .quote_transport_failures_remaining
        .store(1, Ordering::SeqCst);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap();

    formed(&client.status());
    assert!(mg_state.quote_calls.load(Ordering::SeqCst) > usize::from(MIN_FEDERATION_SIZE));
}

#[tokio::test]
async fn selected_remote_quote_error_cannot_impersonate_local_transport_failure() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig {
            reject_quote: true,
            ..MgConfig::paid()
        },
    )
    .await;

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
            payment_federation_id(),
            options(),
        )
        .await
        .expect_err("remote service error must return without transport retries");

    assert!(
        matches!(
            &error,
            FaError::Mg(MgFailure {
                operation: MgOperation::GetQuote,
                cause: MgCause::Other,
                ..
            })
        ),
        "{error}"
    );
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE),
        "remote errors must not enter the local transport retry path",
    );
}

#[tokio::test]
async fn selected_acquisition_connection_failure_retries_before_output_generation() {
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    // The first seven connections obtain initial quotes. Fail the first
    // acquisition-barrier connection, while the selected flow is still
    // value-safe and must retry instead of returning a generic transport error.
    mg_state
        .connect_failure_on_call
        .store(usize::from(MIN_FEDERATION_SIZE) + 1, Ordering::SeqCst);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap();

    formed(&client.status());
    assert!(mg_state.connect_calls.load(Ordering::SeqCst) > 2 * usize::from(MIN_FEDERATION_SIZE));
}

#[tokio::test]
async fn selected_connection_timeouts_retry_in_quote_and_acquisition_phases() {
    use tracing::instrument::WithSubscriber as _;

    // Attempt one obtains the quote; attempt two opens the acquisition barrier.
    for attempt in [1, 2] {
        let (payments, payment_state) = TestPayments::new();
        let state = Arc::new(MgState::default());
        *state.hang_connect_on_attempt.lock().unwrap() = Some((3, attempt));
        let client = open_client(
            MemDatabase::new().into_database(),
            payments,
            state.clone(),
            MgConfig::paid(),
        )
        .await;
        let capture = FormationLogCapture::default();
        client
            .pay_and_create(
                intent(),
                selection_approval(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
                payment_federation_id(),
                formation_log_options(Duration::from_millis(50)),
            )
            .with_subscriber(capture.subscriber())
            .await
            .unwrap();

        formed(&client.status());
        assert!(state.connect_attempts.lock().unwrap()[&3] > attempt);
        assert_eq!(
            payment_state.create_calls.load(Ordering::SeqCst),
            usize::from(MIN_FEDERATION_SIZE),
            "a retried connection must not duplicate payment outputs",
        );
        let logs = capture.text();
        assert!(
            logs.lines().any(|line| {
                line.contains("formation request failed")
                    && line.contains(&format!(
                        "mg_pubkey={}",
                        manager_key(3).x_only_public_key().0
                    ))
                    && line.contains("operation=connect")
                    && line.contains("cause=timeout")
                    && line.contains("outcome=\"retried\"")
            }),
            "attempt {attempt}: {logs}",
        );
    }
}

#[tokio::test]
async fn exhausted_selected_connection_retry_is_typed_and_returns_idle() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .connect_failures_remaining
        .store(usize::MAX, Ordering::SeqCst);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state,
        MgConfig::paid(),
    )
    .await;

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(1_000),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();

    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::Connect,
                cause: MgCause::Transport,
                ..
            })
        }
    ));
    let FaError::SelectionReauthorizationRequired {
        failure: Some(failure),
        ..
    } = &error
    else {
        panic!("reauthorization retains the MG failure: {error:?}");
    };
    assert_eq!(failure.operation, MgOperation::Connect);
    assert_eq!(failure.cause, MgCause::Transport);
    assert_eq!(error.code(), FaErrorCode::SelectionReauthorizationRequired);
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn post_output_connection_failure_requires_exact_replay_not_replacement() {
    let database = MemDatabase::new().into_database();
    let (payments, _payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .insert(0);
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .expect_err("one authenticated CreateSeat failure interrupts the run");
    assert!(formation(&client.status()).payment_outputs_started);

    mg_state
        .failed_create_indices
        .lock()
        .expect("test lock")
        .clear();
    mg_state
        .connect_failures_remaining
        .store(1, Ordering::SeqCst);
    let error = client.resume().await.unwrap_err();

    assert!(
        matches!(
            &error,
            FaError::Mg(MgFailure {
                operation: MgOperation::Connect,
                cause: MgCause::Transport,
                ..
            })
        ),
        "{error}"
    );
    assert!(formation(&client.status()).payment_outputs_started);
}

#[derive(Clone, Copy)]
enum ProvisionalReplacementQuote {
    None,
    Paid,
    Free,
}

async fn persist_provisional_replacement_for_test(
    client: &TestClient,
    valid_until: Timestamp,
    quote: ProvisionalReplacementQuote,
) -> (GuardianReplacementRequirements, u16) {
    let error = client
        .pay_and_create(
            intent(),
            selection_approval(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
            payment_federation_id(),
            options(),
        )
        .await
        .expect_err("the original selected guardian refuses its paid presentation");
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
    let formation = formation(&status).clone();
    let FormationActionRequired::ReplaceGuardians(requirements) = formation
        .action_required
        .clone()
        .expect("terminal refusal requires one replacement")
    else {
        panic!("terminal refusal exposed the wrong recovery action")
    };
    let index = requirements.seats[0].index;
    let replacement_index = usize::from(MAX_FEDERATION_SIZE);
    client
        .inner
        .store
        .replace_guardians(
            &formation.formation_id,
            &requirements,
            &[(
                locator(replacement_index),
                crate::db::MgAdmission::fresh_peer_badge(
                    test_mg_id(replacement_index),
                    test_mg_id(replacement_index),
                    test_peer_badge_verifier().provenance().into(),
                    valid_until,
                ),
            )],
            PAYMENT_AMOUNT_MSATS,
        )
        .await
        .expect("fresh replacement approval is persisted provisionally");

    let signed_quote = match quote {
        ProvisionalReplacementQuote::None => None,
        ProvisionalReplacementQuote::Paid => {
            Some(signed_quote(replacement_index, &formation.intent, [91; 32]))
        }
        ProvisionalReplacementQuote::Free => Some(signed_free_quote(
            replacement_index,
            &formation.intent,
            [92; 32],
        )),
    };
    if let Some(signed_quote) = signed_quote {
        client
            .inner
            .store
            .store_quote(&formation.formation_id, index, signed_quote)
            .await
            .expect("provisional replacement quote is durable before its effect");
    }
    (requirements, index)
}

async fn assert_replacement_preview_still_reachable(
    client: &TestClient,
    requirements: &GuardianReplacementRequirements,
) {
    assert_eq!(
        formation(&client.status()).action_required,
        Some(FormationActionRequired::ReplaceGuardians(
            requirements.clone()
        ))
    );
    match client
        .preview_mg_replacements(crate::MgDiscoveryOptions::default())
        .await
    {
        Err(FaError::InsufficientMgSeats { .. }) => {}
        Err(error) => panic!("fresh replacement preview was not reachable: {error:?}"),
        Ok(_) => panic!("empty test registry unexpectedly filled a replacement preview"),
    }
}

#[tokio::test]
async fn unavailable_provisional_replacement_reopens_with_fresh_preview_before_quote() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let (requirements, _) = persist_provisional_replacement_for_test(
        &client,
        Timestamp(test_now_secs() + 120),
        ProvisionalReplacementQuote::None,
    )
    .await;
    let payment_calls = payment_state.create_calls.load(Ordering::SeqCst);
    let presentation_calls = mg_state.create_calls.load(Ordering::SeqCst);
    drop(client);

    let reopened = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig {
            accepting_seats: false,
            ..config
        },
    )
    .await;
    let error = reopened
        .resume()
        .await
        .expect_err("replacement is unavailable");
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::GetAvailability,
                cause: MgCause::NotAcceptingSeats,
                ..
            })
        }
    ));
    drop(reopened);

    let reopened = open_client(database, payments, mg_state.clone(), config).await;
    assert_replacement_preview_still_reachable(&reopened, &requirements).await;
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        payment_calls
    );
    assert_eq!(
        mg_state.create_calls.load(Ordering::SeqCst),
        presentation_calls
    );
}

#[tokio::test]
async fn expired_paid_replacement_releases_exact_hold_and_reopens_with_fresh_preview() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let (replacement_requirements, _) = persist_provisional_replacement_for_test(
        &client,
        Timestamp(test_now_secs().saturating_sub(1)),
        ProvisionalReplacementQuote::Paid,
    )
    .await;
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let requirements = recovery
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("the provisional paid quote has exact requirements");
    let authorizations = requirements
        .seats
        .iter()
        .map(|seat| QuoteAuthorization {
            index: seat.index,
            quote_id: seat.quote_id,
        })
        .collect::<Vec<_>>();
    client
        .inner
        .store
        .authorize_payments(
            &recovery.snapshot.formation_id,
            &requirements.authorization_id,
            &authorizations,
        )
        .await
        .unwrap();
    let verified_quotes = requirements
        .seats
        .iter()
        .map(|requirement| {
            let seat = recovery
                .seats
                .iter()
                .find(|seat| seat.progress.index == requirement.index)
                .expect("payment requirement names its seat");
            seat.signed_quote
                .as_ref()
                .expect("paid replacement quote is durable")
                .verify(&seat.progress.locator.service_pubkey)
                .expect("paid replacement quote verifies")
        })
        .collect::<Vec<_>>();
    let preflight = crate::ExactPaymentPreflight::new(&requirements, &verified_quotes).unwrap();
    let reservation_id =
        crate::db::payment_reservation_id(&recovery.snapshot.formation_id, &requirements);
    payments
        .reserve_payment_requirements(&reservation_id, &preflight)
        .await
        .unwrap();
    client
        .inner
        .store
        .record_payment_reservation(&recovery.snapshot.formation_id, &reservation_id)
        .await
        .unwrap();
    let payment_calls = payment_state.create_calls.load(Ordering::SeqCst);
    let presentation_calls = mg_state.create_calls.load(Ordering::SeqCst);

    let error = client
        .resume()
        .await
        .expect_err("replacement approval expired");
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    assert!(
        !payment_state
            .reservations
            .lock()
            .expect("test lock")
            .contains_key(reservation_id.as_str()),
        "fresh preview is exposed only after the exact unstarted hold is released"
    );
    drop(client);

    let reopened = open_client(database, payments, mg_state.clone(), config).await;
    assert_replacement_preview_still_reachable(&reopened, &replacement_requirements).await;
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        payment_calls
    );
    assert_eq!(
        mg_state.create_calls.load(Ordering::SeqCst),
        presentation_calls
    );
}

#[tokio::test]
async fn verifier_drifted_free_replacement_reopens_with_fresh_preview_before_presentation() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let (requirements, _) = persist_provisional_replacement_for_test(
        &client,
        Timestamp(test_now_secs() + 120),
        ProvisionalReplacementQuote::Free,
    )
    .await;
    let payment_calls = payment_state.create_calls.load(Ordering::SeqCst);
    let presentation_calls = mg_state.create_calls.load(Ordering::SeqCst);
    drop(client);

    let staging = peer_badge_verifier(ManifoldEnvironment::Staging);
    let reopened = open_client_with_verifier(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        config,
        staging.clone(),
    )
    .await;
    let error = reopened
        .resume()
        .await
        .expect_err("verifier provenance drifted");
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::VerifierEnvironmentChanged,
            failure: None
        }
    ));
    drop(reopened);

    let reopened =
        open_client_with_verifier(database, payments, mg_state.clone(), config, staging).await;
    assert_replacement_preview_still_reachable(&reopened, &requirements).await;
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        payment_calls
    );
    assert_eq!(
        mg_state.create_calls.load(Ordering::SeqCst),
        presentation_calls
    );
}

#[tokio::test]
async fn selected_free_refusal_survives_failed_abandon_and_replays_before_cleanup() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::given_away()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    client.inner.store.fail_abandon_once();

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(1),
            payment_federation_id(),
            options(),
        )
        .await
        .expect_err("injected abandon failure retains exact refusal recovery");
    assert!(matches!(&error, FaError::Storage(message) if message.contains("abandon failure")));
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let refused = recovery
        .seats
        .iter()
        .find(|seat| seat.progress.seat_id.is_none())
        .expect("one refused free seat remains unaccepted");
    let refused_quote = refused
        .signed_quote
        .as_ref()
        .expect("failed abandon retains the exact refused quote")
        .verify(&refused.progress.locator.service_pubkey)
        .expect("retained free quote verifies");
    assert!(refused_quote.terms.payment.is_none());
    assert!(matches!(
        &refused.admission,
        crate::db::MgAdmission {
            state: crate::db::AdmissionState::EffectAuthorized {
                effect: crate::db::AdmissionEffect::FreePresentation,
                ..
            },
            ..
        }
    ));
    assert!(!recovery.payment_outputs_started);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    drop(client);

    let reopened = open_client(database, payments, mg_state, config).await;
    let error = reopened
        .resume()
        .await
        .expect_err("replayed refusal returns fresh-selection guidance");
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::CreateSeat,
                cause: MgCause::OfferChanged,
                ..
            })
        }
    ));
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn selected_refusal_changes_only_the_proven_unsecured_guardian() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let original_cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(original_cap),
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
    let interrupted = formation(&client.status()).clone();
    let FormationActionRequired::ReplaceGuardians(requirements) = interrupted
        .action_required
        .clone()
        .expect("a verified refusal requires subset replacement")
    else {
        panic!("selected refusal exposed the wrong recovery action")
    };
    assert_eq!(requirements.seats.len(), 1);
    let replaced_index = requirements.seats[0].index;
    for seat in &interrupted.seats {
        assert_eq!(
            seat.mg_name(),
            MgName::from_mg_id(test_mg_id(usize::from(seat.index))),
            "snapshot row {} lost its badge-vouched MG identity",
            seat.index,
        );
    }
    assert_eq!(
        requirements.seats[0].previous_mg_id,
        test_mg_id(usize::from(replaced_index)),
        "the replacement row names the outgoing MG",
    );
    let accepted_before = interrupted
        .seats
        .iter()
        .filter_map(|seat| seat.seat_id.clone().map(|seat_id| (seat.index, seat_id)))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        accepted_before.len(),
        usize::from(MIN_FEDERATION_SIZE) - 1,
        "every paid and accepted sibling is pinned"
    );

    drop(client);
    let client = open_client(database, payments, mg_state.clone(), config).await;
    let reopened_status = client.status();
    let reopened = formation(&reopened_status);
    assert_eq!(
        reopened.action_required,
        Some(FormationActionRequired::ReplaceGuardians(
            requirements.clone()
        )),
        "the exact subset-replacement requirement survives process restart",
    );
    for (index, seat_id) in &accepted_before {
        assert_eq!(
            reopened.seats[usize::from(*index)].seat_id.as_ref(),
            Some(seat_id),
            "restart lost accepted sibling {index}",
        );
    }

    let retained_index = *accepted_before
        .keys()
        .next()
        .expect("one accepted sibling remains");
    let mut colliding_approval = MgReplacementApproval {
        requirements: requirements.clone(),
        verifier_provenance: test_peer_badge_verifier().provenance(),
        seats: vec![crate::selection::ApprovedMgSeat {
            mg_id: test_mg_id(usize::from(MAX_FEDERATION_SIZE)),
            holder: test_mg_id(usize::from(MAX_FEDERATION_SIZE)),
            locator: reopened.seats[usize::from(retained_index)].locator.clone(),
        }],
        max_total_msats: PAYMENT_AMOUNT_MSATS,
        valid_until: Timestamp(test_now_secs() + 120),
    };
    let error = client
        .apply_mg_replacements(colliding_approval.clone(), options())
        .await
        .expect_err("a distinct author cannot reuse a retained signing authority");
    assert!(
        matches!(&error, FaError::InvalidManifoldGuardians(message)
            if message.contains("service signing key")),
        "unexpected collision error: {error:?}",
    );
    colliding_approval.seats[0].locator = locator(usize::from(MAX_FEDERATION_SIZE));
    colliding_approval.seats[0].holder = test_mg_id(usize::from(retained_index));
    let error = client
        .apply_mg_replacements(colliding_approval, options())
        .await
        .expect_err("a new service key cannot reuse a retained badge holder after restart");
    assert!(
        matches!(&error, FaError::InvalidManifoldGuardians(message) if message.contains("badge holder"))
    );
    assert_eq!(
        formation(&client.status()).action_required,
        Some(FormationActionRequired::ReplaceGuardians(
            requirements.clone()
        )),
        "rejected apply must leave the exact replacement requirement intact",
    );

    let approval = MgReplacementApproval {
        requirements,
        verifier_provenance: test_peer_badge_verifier().provenance(),
        seats: vec![crate::selection::ApprovedMgSeat {
            mg_id: test_mg_id(usize::from(MAX_FEDERATION_SIZE)),
            holder: test_mg_id(usize::from(MAX_FEDERATION_SIZE)),
            locator: locator(usize::from(MAX_FEDERATION_SIZE)),
        }],
        // Model an advertisement below the eventual real quote so the test
        // also exercises the exact post-replacement authorization action.
        max_total_msats: 1,
        valid_until: Timestamp(test_now_secs() + 120),
    };
    client
        .apply_mg_replacements(approval, options())
        .await
        .unwrap();

    let replaced_status = client.status();
    let replaced = formation(&replaced_status);
    assert_eq!(replaced.phase, FormationPhase::AwaitingPaymentReadiness);
    let Some(FormationActionRequired::AuthorizePayments(parked_payment)) =
        replaced.action_required.clone()
    else {
        panic!("over-cap replacement quote must park an authorization action")
    };
    assert_eq!(
        parked_payment
            .seats
            .iter()
            .map(|seat| seat.mg_id)
            .collect::<Vec<_>>(),
        vec![test_mg_id(usize::from(MAX_FEDERATION_SIZE))],
        "the parked payment names the incoming MG",
    );
    assert_eq!(
        replaced.seats[usize::from(replaced_index)].locator,
        locator(usize::from(MAX_FEDERATION_SIZE))
    );
    assert_eq!(
        replaced.seats[usize::from(replaced_index)].mg_id,
        test_mg_id(usize::from(MAX_FEDERATION_SIZE)),
        "the replaced row exposes the incoming MG's identity",
    );
    for (index, seat_id) in accepted_before {
        assert_eq!(
            replaced.seats[usize::from(index)].seat_id.as_ref(),
            Some(&seat_id),
            "an accepted sibling changed while replacing row {replaced_index}"
        );
    }
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE),
        "the exact over-cap replacement quote moves no additional value"
    );

    let authorization_id = payment_requirements(&replaced_status)
        .authorization_id
        .clone();
    client
        .authorize_payments(authorization_id, options())
        .await
        .unwrap();
    formed(&client.status());
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE) + 1,
        "only the renewed replacement quote may generate another payment output",
    );
    let calls_after_completion = mg_state.create_calls.load(Ordering::SeqCst);
    client.resume().await.unwrap();
    assert_eq!(
        mg_state.create_calls.load(Ordering::SeqCst),
        calls_after_completion,
        "formed replay must not repeat any accepted or replacement CreateSeat",
    );
}

#[tokio::test]
async fn selected_paid_replacement_reopens_after_authorized_output_without_new_spend() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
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
    let FormationActionRequired::ReplaceGuardians(requirements) = formation(&client.status())
        .action_required
        .clone()
        .expect("the refused selected seat requires replacement")
    else {
        panic!("selected refusal exposed the wrong recovery action")
    };
    assert_eq!(requirements.seats.len(), 1);
    let replaced_index = requirements.seats[0].index;

    let next_funding_call = payment_state.create_calls.load(Ordering::SeqCst) + 1;
    payment_state
        .hang_funding_on_call
        .store(next_funding_call, Ordering::SeqCst);
    let funding_started = payment_state.funding_started.notified();
    let approval = MgReplacementApproval {
        requirements,
        verifier_provenance: test_peer_badge_verifier().provenance(),
        seats: vec![crate::selection::ApprovedMgSeat {
            mg_id: test_mg_id(usize::from(MAX_FEDERATION_SIZE)),
            holder: test_mg_id(usize::from(MAX_FEDERATION_SIZE)),
            locator: locator(usize::from(MAX_FEDERATION_SIZE)),
        }],
        max_total_msats: PAYMENT_AMOUNT_MSATS,
        valid_until: Timestamp(test_now_secs() + 120),
    };
    let running = client.clone();
    let operation = tokio::spawn(async move {
        running
            .apply_mg_replacements(approval, long_request_options())
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), funding_started)
        .await
        .expect("selected replacement reaches the injected lost wallet result");

    let replacement_quote = *payment_state
        .created_quotes
        .lock()
        .expect("test lock")
        .last()
        .expect("the replacement wallet output is journaled");
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let interrupted = &recovery.seats[usize::from(replaced_index)];
    assert!(interrupted.progress.seat_id.is_none());
    assert!(matches!(
        &interrupted.admission,
        crate::db::MgAdmission {
            state: crate::db::AdmissionState::EffectAuthorized {
                quote_id,
                effect: crate::db::AdmissionEffect::PaidOutput,
            },
            ..
        } if *quote_id == replacement_quote
    ));
    let replacement_signed_quote = interrupted
        .signed_quote
        .clone()
        .expect("the exact replacement quote remains durable");
    assert!(
        mg_state
            .create_records
            .lock()
            .expect("test lock")
            .iter()
            .all(|record| record.quote_id != replacement_quote),
        "the crash point precedes replacement-seat presentation",
    );

    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    let spends_before_resume = payment_state.create_calls.load(Ordering::SeqCst);
    assert_eq!(spends_before_resume, next_funding_call);
    let quote_calls_before_resume = mg_state.quote_calls.load(Ordering::SeqCst);
    drop(client);

    let reopened = open_client_with_verifier(
        database,
        payments,
        mg_state.clone(),
        config,
        peer_badge_verifier(ManifoldEnvironment::Staging),
    )
    .await;
    reopened.resume().await.unwrap();

    formed(&reopened.status());
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        spends_before_resume,
        "recovering a journaled replacement output must not spend again",
    );
    assert_eq!(
        mg_state.quote_calls.load(Ordering::SeqCst),
        quote_calls_before_resume,
        "authorized recovery must not obtain a fresh replacement quote",
    );
    let records = mg_state.create_records.lock().expect("test lock");
    let replacement_presentations = records
        .iter()
        .filter(|record| record.quote_id == replacement_quote)
        .collect::<Vec<_>>();
    assert_eq!(replacement_presentations.len(), 1);
    assert_eq!(
        replacement_presentations[0].signed_quote,
        replacement_signed_quote,
    );
}

#[tokio::test]
async fn selected_payer_failure_returns_to_idle_and_live_approval_can_retry() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    payment_state
        .insufficient_funds
        .store(true, Ordering::SeqCst);
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);
    let approval = selection_approval(cap);

    let error = client
        .pay_and_create(
            intent(),
            approval.clone(),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedPayerInsufficientFunds,
            failure: None
        }
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);

    payment_state
        .insufficient_funds
        .store(false, Ordering::SeqCst);
    client
        .pay_and_create(intent(), approval, payment_federation_id(), options())
        .await
        .unwrap();
    formed(&client.status());
}

#[tokio::test]
async fn selected_lost_reservation_result_reconstructs_the_same_wallet_journal() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    payment_state
        .lose_reservation_result_on_call
        .store(1, Ordering::SeqCst);
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, FaError::Payment(message)
            if message.contains("lost after journaling")),
        "{error:?}"
    );
    let interrupted_status = client.status();
    let interrupted = formation(&interrupted_status);
    assert!(!interrupted.payment_outputs_started);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        payment_state.reservations.lock().expect("test lock").len(),
        1,
        "the ambiguous result retains the wallet's durable same-id journal",
    );
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        recovery.payment_reservation_id.is_none(),
        "the injected response loss precedes the FA reservation checkpoint",
    );
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    reopened
        .resume()
        .await
        .expect("resume reconstructs the wallet capability under the same id");
    formed(&reopened.status());
    assert_eq!(
        payment_state.reservations.lock().expect("test lock").len(),
        1,
        "recovery reuses the journal instead of creating another reservation",
    );
    assert_eq!(
        payment_state.readiness_calls.load(Ordering::SeqCst),
        1,
        "normal resume adopts the existing journal instead of reserving again",
    );
    assert!(
        payment_state
            .reservation_recover_calls
            .load(Ordering::SeqCst)
            >= 2,
        "normal resume probes the deterministic id before continuing",
    );
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        usize::from(MIN_FEDERATION_SIZE),
    );
}

#[tokio::test]
async fn selected_same_id_reservation_binding_mismatch_never_returns_idle() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    payment_state
        .lose_reservation_result_on_call
        .store(1, Ordering::SeqCst);
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);
    assert!(matches!(
        client
            .pay_and_create(
                intent(),
                selection_approval(cap),
                payment_federation_id(),
                options(),
            )
            .await,
        Err(FaError::Payment(_))
    ));
    {
        let mut reservations = payment_state.reservations.lock().expect("test lock");
        let journal = reservations
            .values_mut()
            .next()
            .expect("the response-loss hook persisted one journal");
        journal.quote_ids[0] = QuoteId([0xff; 32]);
    }
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(
        matches!(&error, FaError::Payment(message)
            if message.contains("different exact plan")),
        "{error:?}"
    );
    assert!(
        matches!(reopened.status(), FaStatus::Formation(_)),
        "a binding failure has no proof that the durable journal is absent",
    );
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        payment_state.reservations.lock().expect("test lock").len(),
        1,
    );
}

#[tokio::test]
async fn post_refresh_funding_failure_precedes_the_output_tombstone() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    // Reservation is the final exact aggregate barrier after same-terms quote
    // refresh and immediately before output generation.
    payment_state
        .fail_readiness_on_call
        .store(1, Ordering::SeqCst);
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(cap),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedPayerInsufficientFunds,
            failure: None
        }
    ));
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 1);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(client.status(), FaStatus::Idle);
}

#[tokio::test]
async fn selected_quote_over_cap_returns_durable_idle_before_outputs() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let exact_total = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);
    let mut observed = client.observe();
    let operation = client.pay_and_create(
        intent(),
        selection_approval(exact_total - 1),
        payment_federation_id(),
        options(),
    );
    tokio::pin!(operation);
    let mut exposed_legacy_authorization = false;

    let error = loop {
        tokio::select! {
            result = &mut operation => break result.unwrap_err(),
            changed = observed.changed() => {
                changed.expect("FA watch remains open");
                exposed_legacy_authorization |= matches!(
                    &*observed.borrow_and_update(),
                    FaStatus::Formation(snapshot)
                        if matches!(
                            snapshot.action_required.as_ref(),
                            Some(FormationActionRequired::AuthorizePayments(_))
                        )
                );
            }
        }
    };

    assert!(
        matches!(
            error,
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::QuoteTotalExceedsLimit,
                failure: None
            }
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(client.status(), FaStatus::Idle);
    assert!(
        !exposed_legacy_authorization,
        "selected Pay-and-create must never publish the legacy second authorization action"
    );
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn crashed_selected_over_cap_record_reopens_without_legacy_action_and_cleans_on_resume() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let exact_total = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);
    let resolved = intent()
        .with_max_total_msats(exact_total - 1)
        .unwrap()
        .resolve_for_dkg(
            FederationName("Crash Recovery".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    let formation_id = FormationId("selected-over-cap-crash".to_owned());
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs() + 120))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    for index in 0..MIN_FEDERATION_SIZE {
        client
            .inner
            .store
            .store_quote(
                &formation_id,
                index,
                signed_quote(
                    usize::from(index),
                    &resolved,
                    [u8::try_from(index).unwrap() + 1; 32],
                ),
            )
            .await
            .unwrap();
    }
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let status = reopened.status();
    let snapshot = formation(&status);
    assert!(snapshot.action_required.is_none());
    let error = reopened.resume().await.unwrap_err();
    assert!(
        matches!(
            error,
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::QuoteTotalExceedsLimit,
                failure: None
            }
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(reopened.status(), FaStatus::Idle);
}

#[tokio::test]
async fn crashed_selected_record_cannot_resume_after_its_preview_expires() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let resolved = intent()
        .with_max_total_msats(1_000)
        .unwrap()
        .resolve_for_dkg(
            FederationName("Expired Crash".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            FormationId("selected-expired-crash".to_owned()),
            resolved,
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs().saturating_sub(1)))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    assert!(formation(&reopened.status()).action_required.is_none());
    let error = reopened.resume().await.unwrap_err();
    assert!(
        matches!(
            error,
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::PreviewExpired,
                failure: None
            }
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(reopened.status(), FaStatus::Idle);
}

#[tokio::test]
async fn selected_reopen_under_changed_verifier_requires_fresh_pre_output_authority() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("selected-verifier-drift-pre-output".to_owned());
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id,
            intent()
                .with_max_total_msats(1_000)
                .unwrap()
                .resolve_for_dkg(
                    FederationName("Verifier Drift".to_owned()),
                    fedimintd_version().dkg_version(),
                )
                .unwrap(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs() + 120))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    drop(client);

    let reopened = open_client_with_verifier(
        database,
        payments,
        mg_state,
        MgConfig::paid(),
        peer_badge_verifier(ManifoldEnvironment::Staging),
    )
    .await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::VerifierEnvironmentChanged,
            failure: None
        }
    ));
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn selected_reopen_after_output_tombstone_uses_durable_admission_provenance() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("selected-verifier-drift-post-output".to_owned());
    let resolved = intent()
        .with_max_total_msats(1_000)
        .unwrap()
        .resolve_for_dkg(
            FederationName("Verifier Drift Recovery".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs() + 120))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    for index in 0..MIN_FEDERATION_SIZE {
        client
            .inner
            .store
            .store_quote(
                &formation_id,
                index,
                signed_quote(
                    usize::from(index),
                    &resolved,
                    [120 + u8::try_from(index).unwrap(); 32],
                ),
            )
            .await
            .unwrap();
    }
    let requirements = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    )
    .payment_requirements(TestIdentity::fa_id())
    .unwrap()
    .expect("complete selected aggregate");
    client
        .inner
        .store
        .authorize_payments(
            &formation_id,
            &requirements.authorization_id,
            &requirements
                .seats
                .iter()
                .map(|requirement| QuoteAuthorization {
                    index: requirement.index,
                    quote_id: requirement.quote_id,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    let reservation_id = crate::db::payment_reservation_id(&formation_id, &requirements);
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .insert(
            reservation_id.as_str().to_owned(),
            TestReservation {
                quote_ids: requirements
                    .seats
                    .iter()
                    .map(|seat| seat.quote_id)
                    .collect(),
                started: HashSet::new(),
                terminal: HashSet::new(),
                released: HashSet::new(),
            },
        );
    client
        .inner
        .store
        .record_payment_reservation(&formation_id, &reservation_id)
        .await
        .unwrap();
    let lease = client
        .inner
        .store
        .acquire_driver_lease(
            options().lease_duration(),
            options().lease_renewal_duration(),
        )
        .await
        .unwrap();
    lease
        .arm_payment_outputs_started(
            &formation_id,
            test_peer_badge_verifier().provenance().into(),
        )
        .await
        .unwrap();
    client
        .inner
        .store
        .release_driver_lease(lease)
        .await
        .unwrap();
    drop(client);

    let reopened = open_client_with_verifier(
        database,
        payments,
        mg_state,
        MgConfig::paid(),
        peer_badge_verifier(ManifoldEnvironment::Staging),
    )
    .await;
    reopened
        .resume()
        .await
        .expect("post-output recovery uses persisted admission facts");
    formed(&reopened.status());
    assert!(payment_state.create_calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn expired_selected_cleanup_reconstructs_and_releases_wallet_reservation_before_idle() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let resolved = intent()
        .with_max_total_msats(1_000)
        .unwrap()
        .resolve_for_dkg(
            FederationName("Expired Reserved Crash".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    let formation_id = FormationId("selected-expired-reserved-crash".to_owned());
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, test_now_secs().saturating_sub(1)))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    for index in 0..MIN_FEDERATION_SIZE {
        client
            .inner
            .store
            .store_quote(
                &formation_id,
                index,
                signed_quote(
                    usize::from(index),
                    &resolved,
                    [90 + u8::try_from(index).unwrap(); 32],
                ),
            )
            .await
            .unwrap();
    }
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let requirements = recovery
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("exact aggregate");
    let authorizations = requirements
        .seats
        .iter()
        .map(|seat| QuoteAuthorization {
            index: seat.index,
            quote_id: seat.quote_id,
        })
        .collect::<Vec<_>>();
    client
        .inner
        .store
        .authorize_payments(
            &formation_id,
            &requirements.authorization_id,
            &authorizations,
        )
        .await
        .unwrap();
    let reservation_id = crate::db::payment_reservation_id(&formation_id, &requirements);
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .insert(
            reservation_id.as_str().to_owned(),
            TestReservation {
                quote_ids: requirements
                    .seats
                    .iter()
                    .map(|seat| seat.quote_id)
                    .collect(),
                started: HashSet::new(),
                terminal: HashSet::new(),
                released: HashSet::new(),
            },
        );
    client
        .inner
        .store
        .record_payment_reservation(&formation_id, &reservation_id)
        .await
        .unwrap();
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert!(
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .is_empty(),
        "FA state reached Idle only after the wallet hold was removed",
    );
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 0);
}

async fn seed_lost_selected_reservation_result(
    client: &TestClient,
    payment_state: &Arc<PaymentState>,
    formation_id: FormationId,
    valid_until: u64,
) {
    let resolved = intent()
        .with_max_total_msats(
            PAYMENT_AMOUNT_MSATS
                .checked_mul(u64::from(MIN_FEDERATION_SIZE))
                .expect("test aggregate fits"),
        )
        .unwrap()
        .resolve_for_dkg(
            FederationName("Lost Reservation Result".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, valid_until))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    for index in 0..MIN_FEDERATION_SIZE {
        client
            .inner
            .store
            .store_quote(
                &formation_id,
                index,
                signed_quote(
                    usize::from(index),
                    &resolved,
                    [110 + u8::try_from(index).unwrap(); 32],
                ),
            )
            .await
            .unwrap();
    }
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let requirements = recovery
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("exact aggregate");
    client
        .inner
        .store
        .authorize_payments(
            &formation_id,
            &requirements.authorization_id,
            &requirements
                .seats
                .iter()
                .map(|seat| QuoteAuthorization {
                    index: seat.index,
                    quote_id: seat.quote_id,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    let reservation_id = crate::db::payment_reservation_id(&formation_id, &requirements);
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .insert(
            reservation_id.as_str().to_owned(),
            TestReservation {
                quote_ids: requirements
                    .seats
                    .iter()
                    .map(|seat| seat.quote_id)
                    .collect(),
                started: HashSet::new(),
                terminal: HashSet::new(),
                released: HashSet::new(),
            },
        );
    let persisted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        persisted.payment_reservation_id.is_none(),
        "the wallet commit is lost before the FA reservation-id checkpoint",
    );
}

async fn seed_lost_post_output_replacement_reservation_result(
    client: &TestClient,
    payment_state: &Arc<PaymentState>,
    valid_until: Timestamp,
    wallet_journal_present: bool,
) -> (GuardianReplacementRequirements, crate::PaymentReservationId) {
    let (replacement_requirements, _) = persist_provisional_replacement_for_test(
        client,
        valid_until,
        ProvisionalReplacementQuote::Paid,
    )
    .await;
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(recovery.payment_outputs_started);
    let requirements = recovery
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("the provisional paid replacement has exact requirements");
    client
        .inner
        .store
        .authorize_payments(
            &recovery.snapshot.formation_id,
            &requirements.authorization_id,
            &requirements
                .seats
                .iter()
                .map(|seat| QuoteAuthorization {
                    index: seat.index,
                    quote_id: seat.quote_id,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    let reservation_id =
        crate::db::payment_reservation_id(&recovery.snapshot.formation_id, &requirements);
    if wallet_journal_present {
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .insert(
                reservation_id.as_str().to_owned(),
                TestReservation {
                    quote_ids: requirements
                        .seats
                        .iter()
                        .map(|seat| seat.quote_id)
                        .collect(),
                    started: HashSet::new(),
                    terminal: HashSet::new(),
                    released: HashSet::new(),
                },
            );
    }
    let persisted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        persisted.payment_reservation_id.is_none(),
        "the replacement wallet commit is lost before the FA reservation-id checkpoint",
    );
    (replacement_requirements, reservation_id)
}

#[tokio::test]
async fn lost_reserve_result_releases_after_preview_expiry_without_creating_a_journal() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    seed_lost_selected_reservation_result(
        &client,
        &payment_state,
        FormationId("lost-reserve-expired-preview".to_owned()),
        test_now_secs().saturating_sub(1),
    )
    .await;
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 1);
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 0);
    assert!(
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .is_empty(),
        "the exact existing journal is released before FA state reaches Idle",
    );
}

#[tokio::test]
async fn lost_reserve_result_releases_after_verifier_drift_without_creating_a_journal() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    seed_lost_selected_reservation_result(
        &client,
        &payment_state,
        FormationId("lost-reserve-verifier-drift".to_owned()),
        test_now_secs() + 120,
    )
    .await;
    drop(client);

    let reopened = open_client_with_verifier(
        database,
        payments,
        mg_state,
        MgConfig::paid(),
        peer_badge_verifier(ManifoldEnvironment::Staging),
    )
    .await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::VerifierEnvironmentChanged,
            failure: None
        }
    ));
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 1);
    assert_eq!(payment_state.readiness_calls.load(Ordering::SeqCst), 0);
    assert!(
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .is_empty(),
        "verifier drift cannot strand an ambiguously committed wallet journal",
    );
}

#[tokio::test]
async fn lost_replacement_reserve_result_releases_after_preview_expiry() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let (requirements, replacement_reservation_id) =
        seed_lost_post_output_replacement_reservation_result(
            &client,
            &payment_state,
            Timestamp(test_now_secs().saturating_sub(1)),
            true,
        )
        .await;
    let readiness_calls = payment_state.readiness_calls.load(Ordering::SeqCst);
    drop(client);

    let reopened = open_client(database, payments, mg_state, config).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    assert_replacement_preview_still_reachable(&reopened, &requirements).await;
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        payment_state.readiness_calls.load(Ordering::SeqCst),
        readiness_calls,
        "recovery probes but never recreates the replacement wallet journal",
    );
    assert!(
        !payment_state
            .reservations
            .lock()
            .expect("test lock")
            .contains_key(replacement_reservation_id.as_str()),
        "the exact replacement hold is released before fresh preview",
    );
}

#[tokio::test]
async fn lost_replacement_reserve_result_releases_after_verifier_drift() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let (requirements, replacement_reservation_id) =
        seed_lost_post_output_replacement_reservation_result(
            &client,
            &payment_state,
            Timestamp(test_now_secs() + 120),
            true,
        )
        .await;
    let readiness_calls = payment_state.readiness_calls.load(Ordering::SeqCst);
    drop(client);

    let reopened = open_client_with_verifier(
        database,
        payments,
        mg_state,
        config,
        peer_badge_verifier(ManifoldEnvironment::Staging),
    )
    .await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::VerifierEnvironmentChanged,
            failure: None
        }
    ));
    assert_replacement_preview_still_reachable(&reopened, &requirements).await;
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        payment_state.readiness_calls.load(Ordering::SeqCst),
        readiness_calls,
    );
    assert!(
        !payment_state
            .reservations
            .lock()
            .expect("test lock")
            .contains_key(replacement_reservation_id.as_str()),
    );
}

#[tokio::test]
async fn absent_replacement_reservation_restores_without_wallet_release() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let (requirements, replacement_reservation_id) =
        seed_lost_post_output_replacement_reservation_result(
            &client,
            &payment_state,
            Timestamp(test_now_secs().saturating_sub(1)),
            false,
        )
        .await;
    let readiness_calls = payment_state.readiness_calls.load(Ordering::SeqCst);
    drop(client);

    let reopened = open_client(database, payments, mg_state, config).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    assert_replacement_preview_still_reachable(&reopened, &requirements).await;
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        payment_state.readiness_calls.load(Ordering::SeqCst),
        readiness_calls,
    );
    assert!(
        !payment_state
            .reservations
            .lock()
            .expect("test lock")
            .contains_key(replacement_reservation_id.as_str()),
        "an absent replacement reservation remains absent",
    );
}

/// Seed a pre-output selected paid formation whose exact aggregate is
/// authorized, journaled by the wallet, and durably checkpointed as the FA
/// reservation, with no release commitment recorded yet.
async fn seed_selected_recorded_reservation(
    client: &TestClient,
    payment_state: &Arc<PaymentState>,
    formation_id: FormationId,
    valid_until: u64,
) -> crate::PaymentReservationId {
    let resolved = intent()
        .with_max_total_msats(
            PAYMENT_AMOUNT_MSATS
                .checked_mul(u64::from(MIN_FEDERATION_SIZE))
                .expect("test aggregate fits"),
        )
        .unwrap()
        .resolve_for_dkg(
            FederationName("Recorded Reservation".to_owned()),
            fedimintd_version().dkg_version(),
        )
        .unwrap();
    client
        .inner
        .store
        .initialize(
            TestIdentity::fa_id(),
            formation_id.clone(),
            resolved.clone(),
            (0..MIN_FEDERATION_SIZE)
                .map(|index| selected_initial_seat(index, valid_until))
                .collect(),
            Some(payment_federation_id()),
            None,
        )
        .await
        .unwrap();
    for index in 0..MIN_FEDERATION_SIZE {
        client
            .inner
            .store
            .store_quote(
                &formation_id,
                index,
                signed_quote(
                    usize::from(index),
                    &resolved,
                    [130 + u8::try_from(index).unwrap(); 32],
                ),
            )
            .await
            .unwrap();
    }
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let requirements = recovery
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("exact aggregate");
    client
        .inner
        .store
        .authorize_payments(
            &formation_id,
            &requirements.authorization_id,
            &requirements
                .seats
                .iter()
                .map(|seat| QuoteAuthorization {
                    index: seat.index,
                    quote_id: seat.quote_id,
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    let reservation_id = crate::db::payment_reservation_id(&formation_id, &requirements);
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .insert(
            reservation_id.as_str().to_owned(),
            TestReservation {
                quote_ids: requirements
                    .seats
                    .iter()
                    .map(|seat| seat.quote_id)
                    .collect(),
                started: HashSet::new(),
                terminal: HashSet::new(),
                released: HashSet::new(),
            },
        );
    client
        .inner
        .store
        .record_payment_reservation(&formation_id, &reservation_id)
        .await
        .unwrap();
    let persisted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        persisted.payment_reservation_id.as_ref(),
        Some(&reservation_id),
        "the seeded reservation checkpoint is durable",
    );
    assert!(
        !persisted.payment_reservation_release_intended,
        "no release commitment exists before the interrupted cleanup",
    );
    reservation_id
}

#[tokio::test]
async fn interrupted_pre_output_abandon_completes_after_wallet_release() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("interrupted-abandon-retry".to_owned());
    let reservation_id = seed_selected_recorded_reservation(
        &client,
        &payment_state,
        formation_id.clone(),
        test_now_secs() + 120,
    )
    .await;
    // The injected wipe failure returns after the wallet release committed,
    // which is exactly the state a crash between the two would leave behind.
    client.inner.store.fail_abandon_once();

    let error = client
        .abandon_formation(options())
        .await
        .expect_err("the wipe is interrupted after the wallet release");
    assert!(
        matches!(&error, FaError::Storage(message) if message.contains("abandon failure")),
        "{error:?}"
    );
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 1);
    assert!(
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .is_empty(),
        "the wallet half of the abandon completed before the interruption",
    );
    let interrupted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        interrupted.payment_reservation_id.as_ref(),
        Some(&reservation_id),
        "the interrupted wipe retains the durable reservation id",
    );
    assert!(
        interrupted.payment_reservation_release_intended,
        "the release commitment was durably recorded before the wallet call",
    );
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    reopened
        .abandon_formation(options())
        .await
        .expect("the abandon retry completes the interrupted wipe under the commitment");
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert!(matches!(
        reopened
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
        FaRecovery::Idle
    ));
    assert_eq!(
        payment_state.whole_release_calls.load(Ordering::SeqCst),
        1,
        "expected wallet absence completes the wipe without a second release",
    );
    assert_eq!(
        payment_state
            .reservation_recover_calls
            .load(Ordering::SeqCst),
        2,
        "each abandon attempt probes the deterministic id exactly once",
    );
    assert_eq!(
        payment_state.readiness_calls.load(Ordering::SeqCst),
        0,
        "no cleanup path may recreate the released wallet journal",
    );
    assert!(
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .is_empty()
    );
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn interrupted_pre_output_abandon_completes_on_resume() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let reservation_id = seed_selected_recorded_reservation(
        &client,
        &payment_state,
        FormationId("interrupted-abandon-resume".to_owned()),
        test_now_secs() + 120,
    )
    .await;
    client.inner.store.fail_abandon_once();
    let error = client
        .abandon_formation(options())
        .await
        .expect_err("the wipe is interrupted after the wallet release");
    assert!(
        matches!(&error, FaError::Storage(message) if message.contains("abandon failure")),
        "{error:?}"
    );
    let interrupted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        interrupted.payment_reservation_id.as_ref(),
        Some(&reservation_id)
    );
    assert!(interrupted.payment_reservation_release_intended);
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    reopened
        .resume()
        .await
        .expect("resume completes the interrupted abandon under the commitment");
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert!(matches!(
        reopened
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
        FaRecovery::Idle
    ));
    assert_eq!(
        payment_state.whole_release_calls.load(Ordering::SeqCst),
        1,
        "resume must not release the already-released reservation again",
    );
    assert_eq!(
        payment_state
            .reservation_recover_calls
            .load(Ordering::SeqCst),
        2,
        "the abandon attempt and the resume each probe the deterministic id once",
    );
    assert_eq!(
        payment_state.readiness_calls.load(Ordering::SeqCst),
        0,
        "resume must not recreate the released wallet journal",
    );
    assert!(
        payment_state
            .reservations
            .lock()
            .expect("test lock")
            .is_empty()
    );
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn interrupted_replacement_restore_completes_on_resume() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::RefuseFirstQuote,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let (replacement_requirements, _) = persist_provisional_replacement_for_test(
        &client,
        Timestamp(test_now_secs().saturating_sub(1)),
        ProvisionalReplacementQuote::Paid,
    )
    .await;
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    let requirements = recovery
        .payment_requirements(TestIdentity::fa_id())
        .unwrap()
        .expect("the provisional paid quote has exact requirements");
    let authorizations = requirements
        .seats
        .iter()
        .map(|seat| QuoteAuthorization {
            index: seat.index,
            quote_id: seat.quote_id,
        })
        .collect::<Vec<_>>();
    client
        .inner
        .store
        .authorize_payments(
            &recovery.snapshot.formation_id,
            &requirements.authorization_id,
            &authorizations,
        )
        .await
        .unwrap();
    let verified_quotes = requirements
        .seats
        .iter()
        .map(|requirement| {
            let seat = recovery
                .seats
                .iter()
                .find(|seat| seat.progress.index == requirement.index)
                .expect("payment requirement names its seat");
            seat.signed_quote
                .as_ref()
                .expect("paid replacement quote is durable")
                .verify(&seat.progress.locator.service_pubkey)
                .expect("paid replacement quote verifies")
        })
        .collect::<Vec<_>>();
    let preflight = crate::ExactPaymentPreflight::new(&requirements, &verified_quotes).unwrap();
    let reservation_id =
        crate::db::payment_reservation_id(&recovery.snapshot.formation_id, &requirements);
    payments
        .reserve_payment_requirements(&reservation_id, &preflight)
        .await
        .unwrap();
    client
        .inner
        .store
        .record_payment_reservation(&recovery.snapshot.formation_id, &reservation_id)
        .await
        .unwrap();
    let releases_before = payment_state.whole_release_calls.load(Ordering::SeqCst);
    let readiness_before = payment_state.readiness_calls.load(Ordering::SeqCst);
    let spends_before = payment_state.create_calls.load(Ordering::SeqCst);
    // The injected restore failure returns after the wallet release committed,
    // which is exactly the state a crash between the two would leave behind.
    client.inner.store.fail_restore_once();

    let error = client
        .resume()
        .await
        .expect_err("the atomic restore is interrupted after the wallet release");
    assert!(
        matches!(&error, FaError::Storage(message) if message.contains("restore failure")),
        "{error:?}"
    );
    assert_eq!(
        payment_state.whole_release_calls.load(Ordering::SeqCst),
        releases_before + 1,
    );
    assert!(
        !payment_state
            .reservations
            .lock()
            .expect("test lock")
            .contains_key(reservation_id.as_str()),
        "the wallet half of the restore completed before the interruption",
    );
    let interrupted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        interrupted.payment_reservation_id.as_ref(),
        Some(&reservation_id),
        "the interrupted restore retains the durable reservation id",
    );
    assert!(
        interrupted.payment_reservation_release_intended,
        "the release commitment was durably recorded before the wallet call",
    );
    drop(client);

    let reopened = open_client(database, payments, mg_state, config).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    assert_replacement_preview_still_reachable(&reopened, &replacement_requirements).await;
    let restored = active_recovery(
        reopened
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        restored.payment_reservation_id.is_none(),
        "the completed restore clears the released reservation id",
    );
    assert!(
        !restored.payment_reservation_release_intended,
        "the completed restore clears the consumed release commitment",
    );
    assert_eq!(
        payment_state.whole_release_calls.load(Ordering::SeqCst),
        releases_before + 1,
        "expected wallet absence completes the restore without a second release",
    );
    assert_eq!(
        payment_state.readiness_calls.load(Ordering::SeqCst),
        readiness_before,
        "no restore path may recreate the released replacement journal",
    );
    assert_eq!(
        payment_state.create_calls.load(Ordering::SeqCst),
        spends_before,
        "completing the interrupted restore moves no additional value",
    );
}

#[tokio::test]
async fn absence_without_release_intent_still_never_returns_idle() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let reservation_id = seed_selected_recorded_reservation(
        &client,
        &payment_state,
        FormationId("absent-without-intent".to_owned()),
        test_now_secs() + 120,
    )
    .await;
    // The wallet loses its journal without any durable release commitment:
    // absence proves corruption, not a completed cleanup.
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .remove(reservation_id.as_str())
        .expect("the seeded journal is present before the loss");
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(
        matches!(&error, FaError::StorageInvariant(message)
            if message.contains("durable FA reservation is absent from the payment wallet")),
        "{error:?}"
    );
    assert_eq!(
        formation(&reopened.status()).last_error,
        Some(crate::FormationFailure {
            code: FaErrorCode::Storage,
            disposition: crate::FailureDisposition::Terminal,
        }),
    );
    assert!(
        matches!(reopened.status(), FaStatus::Formation(_)),
        "uncommitted wallet absence must retain the formation",
    );

    let error = reopened.abandon_formation(options()).await.unwrap_err();
    assert!(
        matches!(&error, FaError::StorageInvariant(message)
            if message.contains("durable FA reservation is absent from the payment wallet")),
        "{error:?}"
    );
    assert_eq!(
        formation(&reopened.status()).last_error,
        Some(crate::FormationFailure {
            code: FaErrorCode::Storage,
            disposition: crate::FailureDisposition::Terminal,
        }),
    );
    let retained = active_recovery(
        reopened
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        retained.payment_reservation_id.as_ref(),
        Some(&reservation_id),
        "the fail-closed path keeps the durable reservation id",
    );
    assert!(!retained.payment_reservation_release_intended);
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn release_intent_is_superseded_by_reservation_adoption() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let reservation_id = seed_selected_recorded_reservation(
        &client,
        &payment_state,
        FormationId("intent-superseded-by-adoption".to_owned()),
        test_now_secs() + 120,
    )
    .await;
    payment_state
        .fail_whole_release
        .store(true, Ordering::SeqCst);

    // The commitment becomes durable, but the wallet release itself fails:
    // the journal provably still exists.
    let error = client
        .abandon_formation(options())
        .await
        .expect_err("the wallet refuses the committed release");
    assert!(
        matches!(&error, FaError::Payment(message) if message.contains("release failure")),
        "{error:?}"
    );
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        payment_state.reservations.lock().expect("test lock").len(),
        1,
        "the failed release keeps the wallet journal",
    );
    let interrupted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        interrupted.payment_reservation_id.as_ref(),
        Some(&reservation_id)
    );
    assert!(
        interrupted.payment_reservation_release_intended,
        "the unconsumed release commitment stays durable after the failed release",
    );

    // Resume finds the journal alive and adopts it, which must durably
    // supersede the stale commitment before the run continues into funding.
    payment_state
        .fail_whole_release
        .store(false, Ordering::SeqCst);
    payment_state
        .hang_funding_on_call
        .store(1, Ordering::SeqCst);
    let funding_started = payment_state.funding_started.notified();
    let running = client.clone();
    let operation = tokio::spawn(async move { running.resume().await });
    tokio::time::timeout(Duration::from_secs(5), funding_started)
        .await
        .expect("resume adopts the live reservation and continues into funding");
    let adopted = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        adopted.payment_reservation_id.as_ref(),
        Some(&reservation_id),
        "adoption keeps the same deterministic reservation",
    );
    assert!(
        !adopted.payment_reservation_release_intended,
        "adopting the live reservation durably clears the stale release commitment",
    );
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    let releases_before = payment_state.whole_release_calls.load(Ordering::SeqCst);
    drop(client);

    // A later wallet loss without a fresh commitment must fail closed: the
    // superseded commitment cannot linger and silently authorize a wipe.
    payment_state
        .reservations
        .lock()
        .expect("test lock")
        .remove(reservation_id.as_str())
        .expect("the adopted journal is present before the loss");
    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    let error = reopened.resume().await.unwrap_err();
    assert!(
        matches!(&error, FaError::StorageInvariant(message)
            if message.contains("durable FA reservation is absent from the payment wallet")),
        "{error:?}"
    );
    assert_eq!(
        formation(&reopened.status()).last_error,
        Some(crate::FormationFailure {
            code: FaErrorCode::Storage,
            disposition: crate::FailureDisposition::Terminal,
        }),
    );
    let retained = active_recovery(
        reopened
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert_eq!(
        retained.payment_reservation_id.as_ref(),
        Some(&reservation_id)
    );
    assert!(!retained.payment_reservation_release_intended);
    assert_eq!(
        payment_state.whole_release_calls.load(Ordering::SeqCst),
        releases_before,
        "the fail-closed path performs no wallet release",
    );
}

#[tokio::test]
async fn unavailable_explicit_payer_stops_before_quotes_and_persistence() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    payment_state.pay_none.store(true, Ordering::SeqCst);
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE)),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedPayerUnavailable,
            failure: None
        }
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn expired_selection_approval_stops_before_payer_or_quote_work() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(database, payments, mg_state.clone(), MgConfig::paid()).await;
    let mut approval = selection_approval(1_000);
    approval.valid_until = Timestamp(test_now_secs().saturating_sub(1));

    let error = client
        .pay_and_create(intent(), approval, payment_federation_id(), options())
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::PreviewExpired,
            failure: None
        }
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn selection_approval_rejects_request_context_drift_before_external_work() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let drifted = FormationIntent::new(
        None,
        FederationSize(MIN_FEDERATION_SIZE),
        PlanPreference::InfiniteBestEffort,
        version_range("0.11.3"),
    )
    .unwrap();

    let error = client
        .pay_and_create(
            drifted,
            selection_approval(1_000),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();

    assert!(matches!(error, FaError::InvalidIntent(_)));
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn selection_approval_rejects_verifier_environment_drift_before_external_work() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let mut approval = selection_approval(1_000);
    approval.verifier_provenance = PeerBadgeVerifier::try_from_profile(
        &ManifoldEnvironment::Staging
            .profile()
            .expect("staging profile resolves"),
    )
    .expect("staging verifier resolves")
    .provenance();

    let error = client
        .pay_and_create(intent(), approval, payment_federation_id(), options())
        .await
        .unwrap_err();

    assert!(matches!(error, FaError::InvalidIntent(_)));
    assert_eq!(payment_state.payable_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn selected_mg_unavailability_requires_a_fresh_set_and_returns_idle() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database,
        payments,
        mg_state.clone(),
        MgConfig {
            accepting_seats: false,
            ..MgConfig::paid()
        },
    )
    .await;

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(1_000),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();

    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::GetAvailability,
                cause: MgCause::NotAcceptingSeats,
                ..
            })
        }
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn selected_quote_capacity_race_requires_a_fresh_set_and_returns_idle() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig {
            capacity_exhausted_quote: true,
            ..MgConfig::paid()
        },
    )
    .await;

    let error = client
        .pay_and_create(
            intent(),
            selection_approval(1_000),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();

    assert!(matches!(
        &error,
        FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(MgFailure {
                operation: MgOperation::GetQuote,
                cause: MgCause::CapacityExhausted,
                ..
            })
        }
    ));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.quote_calls.load(Ordering::SeqCst), 7);
}

#[tokio::test]
async fn under_cap_self_authorization_survives_reopen_and_resume() {
    // Park the capped formation by interrupting before payment: hang the
    // first CreateSeat so the initial run times out after the durable
    // self-authorization, then prove a reopened resume carries the cap and
    // recorded authorization forward to completion.
    let database = MemDatabase::new().into_database();
    let (payments, _payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let config = MgConfig {
        create_behavior: CreateBehavior::HangFirst,
        ..MgConfig::paid()
    };
    let client = open_client(database.clone(), payments.clone(), mg_state.clone(), config).await;
    let cap = PAYMENT_AMOUNT_MSATS * u64::from(MIN_FEDERATION_SIZE);
    let short = FormationRunOptions::new(FormationRunOptionsConfig {
        poll_interval: Duration::from_millis(10),
        run_timeout: Duration::from_millis(1500),
        request_timeout: Duration::from_millis(500),
    })
    .unwrap();
    let error = client
        .create_at(capped_paid_intent(cap), locators(), short)
        .await
        .unwrap_err();
    assert!(
        matches!(
            &error,
            FaError::Mg(MgFailure {
                operation: MgOperation::CreateSeat,
                cause: MgCause::Timeout,
                ..
            })
        ),
        "{error}"
    );
    let recovery = active_recovery(
        client
            .inner
            .store
            .load_recovery(TestIdentity::fa_id())
            .await
            .unwrap(),
    );
    assert!(
        recovery.test_payment_authorization().is_some(),
        "the self-authorization was durably recorded before the interruption",
    );
    drop(client);

    let reopened = open_client(database, payments, mg_state, MgConfig::paid()).await;
    reopened.resume().await.unwrap();
    let status = reopened.status();
    formed(&status);
}

#[tokio::test]
async fn liquidity_operation_listing_is_bounded_paginated_and_fail_closed() {
    let database = MemDatabase::new().into_database();
    let store = db::FaStore::new(database.clone());
    let mut expected_ids = Vec::new();
    for marker in 1..=3 {
        let operation = stored_liquidity_operation(marker);
        expected_ids.push(operation.operation_id.clone());
        store
            .insert_liquidity_operation(operation)
            .await
            .expect("persist operation");
    }
    expected_ids.sort_by(|left, right| left.0.cmp(&right.0));

    let (payments, _) = TestPayments::new();
    let client = open_client(
        database,
        payments,
        Arc::new(MgState::default()),
        MgConfig::given_away(),
    )
    .await;

    let first = client
        .list_liquidity_operations(None, 2)
        .await
        .expect("first page");
    assert_eq!(
        first
            .operations
            .iter()
            .map(|snapshot| snapshot.operation_id.clone())
            .collect::<Vec<_>>(),
        expected_ids[..2]
    );
    assert_eq!(first.next_after.as_ref(), expected_ids.get(1));

    let second = client
        .list_liquidity_operations(first.next_after.as_ref(), 2)
        .await
        .expect("second page");
    assert_eq!(
        second
            .operations
            .iter()
            .map(|snapshot| snapshot.operation_id.clone())
            .collect::<Vec<_>>(),
        expected_ids[2..]
    );
    assert!(second.next_after.is_none());
    assert!(client.list_liquidity_operations(None, 0).await.is_err());
    assert!(
        client
            .list_liquidity_operations(None, FA_LIQUIDITY_OPERATION_PAGE_MAX + 1)
            .await
            .is_err()
    );
    assert!(
        client
            .list_liquidity_operations(Some(&LiquidityOperationId("not-a-hash".to_owned())), 1,)
            .await
            .is_err()
    );

    let mut corrupt = stored_liquidity_operation(4);
    corrupt.details_payload_hash =
        fedi_decentralized_service_liquidity_manager::Sha256Digest([0; 32]);
    client
        .inner
        .store
        .insert_liquidity_operation(corrupt)
        .await
        .expect("persist corrupt fixture");
    assert!(
        client
            .list_liquidity_operations(None, FA_LIQUIDITY_OPERATION_PAGE_MAX)
            .await
            .is_err(),
        "listing must not project a commitment/id mismatch"
    );
}
#[tokio::test(start_paused = true)]
async fn post_formation_liquidity_supports_gateway_stability_and_combined_intents() {
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    let intents = [
        LiquidityRequestIntent::gateway(10_000, Some(20_000)),
        LiquidityRequestIntent {
            amounts: liquidity_api::LiquidityAmountBounds {
                gateway_min_amount: liquidity_api::Sats(0),
                gateway_max_amount: None,
                stability_min_amount: liquidity_api::Sats(30_000),
                stability_max_amount: Some(liquidity_api::Sats(40_000)),
            },
        },
        LiquidityRequestIntent {
            amounts: liquidity_api::LiquidityAmountBounds {
                gateway_min_amount: liquidity_api::Sats(50_000),
                gateway_max_amount: Some(liquidity_api::Sats(60_000)),
                stability_min_amount: liquidity_api::Sats(70_000),
                stability_max_amount: Some(liquidity_api::Sats(80_000)),
            },
        },
    ];

    for (index, intent) in intents.into_iter().enumerate() {
        // One live operation per federation: every intent exercises its own
        // freshly formed federation.
        let (mut client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
        if index == 1 {
            // One MG exhausts the call budget, then succeeds in the next
            // acquisition operation. Virtual time keeps routine CI cost flat.
            mg_state
                .trust_transport_failures
                .lock()
                .unwrap()
                .insert(0, 4);
            for mg in 0..usize::from(MIN_FEDERATION_SIZE) {
                mg_state
                    .versions
                    .lock()
                    .expect("test lock")
                    .insert(mg, TestMgVersion::BeforeGetVersion);
                let id = test_mg_id(mg).to_string();
                let mut response = client.inner.store.mg_trust_material(&id).await.unwrap();
                // Reuse this existing intent's MGs for the invalidation matrix.
                // Each bad cache entry must be replaced, never carried to FLIP.
                match mg {
                    0 => {
                        response.material.issued_at.0 = test_now_secs()
                            - fedi_decentralized_domain::MG_TRUST_MATERIAL_MAX_AGE_SECS
                            - 1;
                    }
                    1 => response.material.issued_at.0 = test_now_secs() + 7200,
                    2 => response.material.public_api_urls.clear(),
                    3 => response.material.mg_pubkey.0 = test_mg_id(mg + 1).to_string(),
                    _ => {}
                }
                let signing_mg = if mg == 4 { mg + 1 } else { mg };
                response.proof.signature =
                    mg_keys(signing_mg).sign_schnorr(&nostr_sdk::secp256k1::Message::from_digest(
                        response.material.digest().unwrap(),
                    ));
                let bytes = if mg >= 5 {
                    b"not JSON".to_vec()
                } else {
                    serde_json::to_vec(&response).unwrap()
                };
                client
                    .inner
                    .store
                    .set_mg_trust_material_for_test(id, bytes)
                    .await;
            }
        } else if index == 2 {
            // A new client/store must reuse the on-disk evidence even when
            // every MG is unreachable. Consensus and issuer checks remain live.
            client.shutdown().await.unwrap();
            let store = client.inner.store.reopen_for_test();
            let registry = client.inner.ports.registry.clone();
            drop(client);
            let (payments, _) = TestPayments::new();
            client = open_client_with_store_and_registry(
                store,
                payments,
                mg_state.clone(),
                MgConfig::given_away(),
                registry,
            )
            .await;
            mg_state
                .offline_indices
                .lock()
                .expect("test lock")
                .extend(0..usize::from(MIN_FEDERATION_SIZE));
            client
                .resume()
                .await
                .expect("reconcile through federation consensus");
        }
        let started = tokio::time::Instant::now();
        let snapshot = client
            .start_liquidity_for_test(
                &formation_id,
                &provider,
                intent,
                &connector,
                &TestLiquidityVerifier,
            )
            .await
            .unwrap_or_else(|error| panic!("intent {index} failed: {error}"));
        assert_eq!(snapshot.phase, LiquidityOperationPhase::Accepted);
        if index == 1 {
            assert_eq!(mg_state.trust_transport_failures.lock().unwrap()[&0], 0);
            assert!(
                started.elapsed() >= Duration::from_secs(10),
                "cold acquisition waits through the operation retry backoff",
            );
        }
        assert_eq!(snapshot.item_statuses.len(), if index == 2 { 2 } else { 1 });

        let requests = connector.0.requests.lock().expect("test lock");
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request.payload.version,
            liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION
        );
        let endorsement = request
            .payload
            .mg_endorsement
            .as_ref()
            .expect("request carries one admission endorsement");
        assert!(
            (0..usize::from(MIN_FEDERATION_SIZE))
                .map(test_attestation)
                .any(|attestation| {
                    attestation.attestation == endorsement.attestation.attestation
                }),
            "the endorsement attestation statement comes from the verified consensus directory",
        );
        assert_eq!(
            endorsement
                .trust
                .holder_authorization
                .authorization
                .subject_pubkey
                .0
                .to_string(),
            endorsement.attestation.attestation.mg_pubkey.0,
            "the live holder authorization is for the directory attestation's MG",
        );
        let trust = request
            .payload
            .mg_trust_material
            .as_ref()
            .expect("all MG trust material is carried");
        assert_eq!(trust.len(), usize::from(MIN_FEDERATION_SIZE));
        assert!(trust.iter().all(|response| {
            response.material.expires_at.unwrap().0 - response.material.issued_at.0 == 3600
        }));
        assert_eq!(
            trust
                .iter()
                .map(|response| response.material.mg_pubkey.clone())
                .collect::<BTreeSet<_>>()
                .len(),
            usize::from(MIN_FEDERATION_SIZE),
            "one signed response is carried for every distinct MG",
        );
        drop(requests);

        let trust_requests = mg_state.trust_material_requests.lock().expect("test lock");
        let expected_fetches = if index == 1 {
            usize::from(MIN_FEDERATION_SIZE)
        } else {
            0
        };
        assert_eq!(trust_requests.len(), expected_fetches);
        assert_eq!(
            trust_requests.iter().copied().collect::<HashSet<_>>().len(),
            expected_fetches,
            "only missing or unusable evidence requires an MG request",
        );
    }
}

#[tokio::test(start_paused = true)]
async fn due_cached_liquidity_evidence_falls_back_without_retry_delay() {
    let (client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    for mg in 0..usize::from(MIN_FEDERATION_SIZE) {
        let id = test_mg_id(mg).to_string();
        let mut response = client.inner.store.mg_trust_material(&id).await.unwrap();
        // Seven hours remain: still usable, but inside the refresh window.
        response.material.issued_at.0 = test_now_secs()
            - fedi_decentralized_domain::MG_TRUST_MATERIAL_MAX_AGE_SECS
            + 7 * 60 * 60;
        response.proof.signature = mg_keys(mg).sign_schnorr(
            &nostr_sdk::secp256k1::Message::from_digest(response.material.digest().unwrap()),
        );
        client
            .inner
            .store
            .set_mg_trust_material_for_test(id, serde_json::to_vec(&response).unwrap())
            .await;
        mg_state
            .trust_transport_failures
            .lock()
            .unwrap()
            .insert(mg, 100);
    }

    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    let started = tokio::time::Instant::now();
    let snapshot = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(10_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("usable retained evidence survives a failed refresh");
    assert_eq!(snapshot.phase, LiquidityOperationPhase::Accepted);
    assert_eq!(started.elapsed(), Duration::ZERO);
    let failures = mg_state.trust_transport_failures.lock().unwrap();
    for mg in 0..usize::from(MIN_FEDERATION_SIZE) {
        assert_eq!(failures[&mg], 99, "one refresh attempt per MG");
    }
}

#[test]
fn liquidity_intent_rejects_a_maximum_for_an_unrequested_source() {
    for intent in [
        LiquidityRequestIntent {
            amounts: liquidity_api::LiquidityAmountBounds {
                gateway_min_amount: liquidity_api::Sats(10_000),
                gateway_max_amount: None,
                stability_min_amount: liquidity_api::Sats(0),
                stability_max_amount: Some(liquidity_api::Sats(20_000)),
            },
        },
        LiquidityRequestIntent {
            amounts: liquidity_api::LiquidityAmountBounds {
                gateway_min_amount: liquidity_api::Sats(0),
                gateway_max_amount: Some(liquidity_api::Sats(20_000)),
                stability_min_amount: liquidity_api::Sats(10_000),
                stability_max_amount: None,
            },
        },
    ] {
        assert!(intent.validate().is_err());
    }
}

#[test]
fn liquidity_endpoint_admission_allows_untrusted_query_hints_around_exact_alpn() {
    let endpoint = liquidity_provider_endpoint();
    let alpn =
        String::from_utf8_lossy(liquidity_api::PUBLIC_LIQUIDITY_API_ALPN).replace('/', "%2F");
    let url = liquidity_api::Url(format!(
        "iroh://{}?region=west&alpn={alpn}&transport=relay",
        endpoint.id
    ));

    let (admitted_url, admitted_endpoint) =
        crate::liquidity::admit_endpoint(std::slice::from_ref(&url))
            .expect("exact ALPN is authoritative");
    assert_eq!(admitted_url, url);
    assert_eq!(admitted_endpoint, endpoint);
}

#[tokio::test]
async fn liquidity_recovery_adopts_a_lost_ack_before_any_replay() {
    let (client, formation_id, _mg_state, connector) = formed_client_for_liquidity().await;
    connector.0.lose_first_ack.store(true, Ordering::SeqCst);
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());

    let error = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(90_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("the first acknowledgement is lost");
    assert!(matches!(error, FaError::Liquidity(_)));
    let prepared = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("durable operation is discoverable");
    assert_eq!(prepared.operations.len(), 1);
    assert_eq!(
        prepared.operations[0].phase,
        LiquidityOperationPhase::Prepared
    );

    let recovered = client
        .resume_liquidity_for_test(
            &prepared.operations[0].operation_id,
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("status-first recovery adopts the accepted allocation");
    assert_eq!(recovered.phase, LiquidityOperationPhase::Accepted);
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["request", "status"],
        "a found status forbids replaying RequestLiquidity",
    );
    assert_eq!(connector.0.requests.lock().expect("test lock").len(), 1);
}

#[tokio::test]
async fn completed_gateway_is_registered_with_a_threshold_and_durably_verified() {
    let (client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    let operation = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(90_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .unwrap();
    let gateway_api = GatewayApiUrl::try_from(
        "iroh://8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
    )
    .unwrap();
    {
        let mut allocations = connector.0.allocations.lock().expect("test lock");
        let allocation = allocations
            .get_mut(&operation.details_payload_hash)
            .expect("provider allocation exists");
        complete_gateway_allocation(allocation, gateway_api.clone());
    }

    let completed = client
        .resume_liquidity_for_test(&operation.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .unwrap();
    assert!(completed.gateway_view_verified);
    let registrations = mg_state.gateway_registrations.lock().expect("test lock");
    assert_eq!(registrations.len(), usize::from(MIN_FEDERATION_SIZE));
    assert!(
        registrations
            .iter()
            .all(|(_, url)| url == gateway_api.as_str())
    );
}

#[tokio::test]
async fn completed_gateway_recovery_uses_durable_evidence_before_provider_connection() {
    let (client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    let operation = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(95_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("start liquidity");
    let gateway_api = GatewayApiUrl::try_from(
        "iroh://d5611c6297fe6fdb1a6875d17f81ea5968436fdf899e70a6a30d8f9b6f37c181",
    )
    .expect("gateway API");
    let allocation = {
        let mut allocations = connector.0.allocations.lock().expect("test lock");
        let allocation = allocations
            .get_mut(&operation.details_payload_hash)
            .expect("provider allocation exists");
        complete_gateway_allocation(allocation, gateway_api.clone());
        allocation.clone()
    };
    let durable_status = sign_liquidity_payload(
        liquidity_api::PublicRpcPayloadDomain::GetAllocationStatusResponse,
        liquidity_api::GetAllocationStatusResponse {
            version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
            provider_pubkey: provider,
            issued_at: liquidity_api::Timestamp(test_now_secs()),
            status: allocation,
        },
        &liquidity_provider_keys(),
    );
    client
        .inner
        .store
        .store_liquidity_status(&operation.operation_id, durable_status)
        .await
        .expect("persist verified provider completion before the simulated crash");
    client
        .inner
        .ports
        .registry
        .advertisements
        .lock()
        .expect("test lock")
        .clear();
    connector.0.fail_next_connect.store(true, Ordering::SeqCst);

    let recovered = client
        .resume_liquidity_for_test(&operation.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("durable completion attaches without the provider");

    assert!(recovered.gateway_view_verified);
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["request"],
        "resume performs no provider status call",
    );
    assert!(
        client
            .inner
            .ports
            .registry
            .advertisements
            .lock()
            .expect("test lock")
            .is_empty(),
        "the completed provider is no longer advertised",
    );
    assert!(
        connector.0.fail_next_connect.load(Ordering::SeqCst),
        "the injected provider connection failure was never consumed",
    );
    assert_eq!(
        mg_state
            .gateway_registrations
            .lock()
            .expect("test lock")
            .len(),
        usize::from(MIN_FEDERATION_SIZE),
    );
}

/// A prepared operation whose request never reached the provider, with its
/// expiry moved `expired_for_secs` into the past.
async fn expired_prepared_liquidity(
    expired_for_secs: u64,
) -> (
    TestClient,
    FormationId,
    Arc<MgState>,
    TestLiquidityConnector,
    LiquidityOperationId,
) {
    let (client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    connector
        .0
        .fail_first_before_allocation
        .store(true, Ordering::SeqCst);
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(100_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("the request fails before the provider accepts it");
    let prepared = client
        .current_liquidity_operation()
        .await
        .expect("current operation")
        .expect("one prepared operation");
    let operation_id = client
        .inner
        .store
        .backdate_liquidity_operation_for_test(
            &prepared.operation_id,
            test_now_secs() - expired_for_secs,
        )
        .await;
    connector.0.calls.lock().expect("test lock").clear();
    mg_state
        .trust_material_requests
        .lock()
        .expect("test lock")
        .clear();
    (client, formation_id, mg_state, connector, operation_id)
}

#[tokio::test]
async fn liquidity_recovery_ends_an_expired_request_the_provider_never_saw() {
    let expired_for = crate::liquidity::FA_LIQUIDITY_EXPIRY_GRACE.as_secs() + 60;
    let (client, formation_id, mg_state, connector, operation_id) =
        expired_prepared_liquidity(expired_for).await;

    let ended = client
        .resume_liquidity_for_test(&operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("NotFound past expiry is final");
    assert_eq!(ended.phase, LiquidityOperationPhase::Rejected);
    assert_eq!(ended.rejection_code.as_deref(), Some("request_expired"));
    // No replay, and so no MG proof is needed to end it.
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["status"]
    );
    assert!(
        mg_state
            .trust_material_requests
            .lock()
            .expect("test lock")
            .is_empty()
    );
    // Durable: a later status read and resume agree, and the federation is
    // free for a new explicit start.
    assert_eq!(
        client
            .liquidity_status(&operation_id)
            .await
            .expect("status")
            .phase,
        LiquidityOperationPhase::Rejected
    );
    assert!(
        client
            .current_liquidity_operation()
            .await
            .expect("current operation")
            .is_none()
    );
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    let started = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(100_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("an expired operation does not block a new start");
    assert_eq!(started.phase, LiquidityOperationPhase::Accepted);
    assert_ne!(started.operation_id, operation_id);
}

#[tokio::test]
async fn liquidity_recovery_keeps_an_expired_request_live_within_the_grace() {
    // Expired by the local clock, but a provider clock running behind could
    // still accept it, so it must stay live and replay.
    let expired_for = crate::liquidity::FA_LIQUIDITY_EXPIRY_GRACE.as_secs() - 60;
    let (client, _formation_id, mg_state, connector, operation_id) =
        expired_prepared_liquidity(expired_for).await;
    client
        .resume_liquidity_for_test(&operation_id, &connector, &RevokedLiquidityMg)
        .await
        .expect_err("cached evidence does not bypass fresh revocation checks");
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["status"]
    );
    assert!(
        mg_state
            .trust_material_requests
            .lock()
            .expect("test lock")
            .is_empty(),
        "valid signed evidence needs no MG connection during replay",
    );
    assert!(
        client
            .inner
            .store
            .mg_trust_material(&test_mg_id(0).to_string())
            .await
            .is_none(),
        "revoked evidence is invalidated for the next attempt"
    );
    let operation = client
        .liquidity_status(&operation_id)
        .await
        .expect("status");
    assert_eq!(operation.phase, LiquidityOperationPhase::Prepared);
    assert_eq!(operation.rejection_code, None);
}

#[tokio::test]
async fn liquidity_recovery_keeps_an_expired_request_live_without_not_found() {
    let expired_for = crate::liquidity::FA_LIQUIDITY_EXPIRY_GRACE.as_secs() + 60;
    let (client, _formation_id, _mg_state, connector, operation_id) =
        expired_prepared_liquidity(expired_for).await;
    // An unanswered status query does not rule out an acceptance.
    *connector.0.status_error.lock().expect("test lock") =
        Some(liquidity_api::ServiceErrorCode::Unavailable);

    client
        .resume_liquidity_for_test(&operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect_err("only NotFound may end the request");
    assert_eq!(
        client
            .liquidity_status(&operation_id)
            .await
            .expect("status")
            .phase,
        LiquidityOperationPhase::Prepared
    );
}

#[tokio::test]
async fn liquidity_recovery_replays_the_exact_commitment_only_after_not_found() {
    let (client, formation_id, _mg_state, connector) = formed_client_for_liquidity().await;
    client
        .update_federation_metadata(
            FederationMetadataUpdate::name("First rename").unwrap(),
            MaintenanceRunOptions::default(),
        )
        .await
        .unwrap();
    connector
        .0
        .fail_first_before_allocation
        .store(true, Ordering::SeqCst);
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());

    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(100_000, Some(110_000)),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("first request fails before provider acceptance");
    let prepared = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("durable operation is discoverable")
        .operations
        .pop()
        .expect("one prepared operation");
    client
        .update_federation_metadata(
            FederationMetadataUpdate::name("Second rename").unwrap(),
            MaintenanceRunOptions::default(),
        )
        .await
        .unwrap();
    let recovered = client
        .resume_liquidity_for_test(&prepared.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("NotFound permits exact replay");
    assert_eq!(recovered.phase, LiquidityOperationPhase::Accepted);
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["request", "status", "request"]
    );
    let requests = connector.0.requests.lock().expect("test lock");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].payload.federation_details.federation_name.0,
        "First rename"
    );
    assert_eq!(
        liquidity_api::request_liquidity_details_hash_for_request(&requests[0].payload)
            .expect("first request hashes"),
        liquidity_api::request_liquidity_details_hash_for_request(&requests[1].payload)
            .expect("replay hashes"),
    );
    assert_eq!(
        requests[0].payload.details_payload_hash,
        requests[1].payload.details_payload_hash,
    );
    assert_eq!(
        requests[0].payload.federation_details,
        requests[1].payload.federation_details,
    );
}

#[tokio::test]
async fn liquidity_recovery_does_not_replay_on_ambiguous_status_failure() {
    let (client, formation_id, _mg_state, connector) = formed_client_for_liquidity().await;
    connector
        .0
        .fail_first_before_allocation
        .store(true, Ordering::SeqCst);
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(120_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("first request fails before acceptance");
    let operation = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("list operation")
        .operations
        .pop()
        .expect("prepared operation");
    *connector.0.status_error.lock().expect("test lock") =
        Some(liquidity_api::ServiceErrorCode::Unavailable);
    client
        .resume_liquidity_for_test(&operation.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect_err("ambiguous status failure must remain retryable");
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["request", "status"]
    );
    assert_eq!(connector.0.requests.lock().expect("test lock").len(), 1);
}

#[tokio::test]
async fn liquidity_rejects_invalid_mg_and_provider_proofs_without_accepting() {
    let (client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());

    mg_state
        .corrupt_trust_material_signature
        .store(true, Ordering::SeqCst);
    client
        .inner
        .store
        .set_mg_trust_material_for_test(test_mg_id(0).to_string(), b"invalid cache".to_vec())
        .await;
    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(130_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("invalid MG trust signature fails closed");
    assert!(connector.0.requests.lock().expect("test lock").is_empty());
    // Nothing reached the provider, so nothing is persisted that could block
    // the next start.
    let operations = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("operations list");
    assert!(operations.operations.is_empty());
    assert!(
        client
            .current_liquidity_operation()
            .await
            .expect("current operation")
            .is_none()
    );
    let started = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(130_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("a start after the MG proof recovers is not blocked");
    assert_eq!(started.phase, LiquidityOperationPhase::Accepted);

    for (index, fault) in [
        LiquidityResponseFault::InvalidSignature,
        LiquidityResponseFault::WrongHash,
        LiquidityResponseFault::WrongItemSet,
        LiquidityResponseFault::BelowMinimum,
        LiquidityResponseFault::AboveMaximum,
    ]
    .into_iter()
    .enumerate()
    {
        // One live operation per federation: every fault exercises its own
        // freshly formed federation.
        let (client, formation_id, _mg_state, connector) = formed_client_for_liquidity().await;
        *connector.0.response_fault.lock().expect("test lock") = Some(fault);
        let minimum = 140_000 + index as u64;
        client
            .start_liquidity_for_test(
                &formation_id,
                &provider,
                LiquidityRequestIntent::gateway(
                    minimum,
                    (fault == LiquidityResponseFault::AboveMaximum).then_some(minimum),
                ),
                &connector,
                &TestLiquidityVerifier,
            )
            .await
            .unwrap_err();
        assert_eq!(connector.0.requests.lock().expect("test lock").len(), 1);
        let operations = client
            .list_liquidity_operations(None, 10)
            .await
            .expect("the rejected acknowledgement remains recoverable");
        assert_eq!(operations.operations.len(), 1);
        assert_eq!(
            operations.operations[0].phase,
            LiquidityOperationPhase::Prepared
        );
    }
}

#[tokio::test]
async fn liquidity_status_rejects_a_signed_amount_outside_persisted_bounds() {
    let (client, formation_id, _mg_state, connector) = formed_client_for_liquidity().await;
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    connector.0.lose_first_ack.store(true, Ordering::SeqCst);
    *connector.0.response_fault.lock().expect("test lock") =
        Some(LiquidityResponseFault::BelowMinimum);

    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(200_000, Some(210_000)),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("the provider allocation exists but its acknowledgement is lost");
    let operation = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("prepared operation is durable")
        .operations
        .pop()
        .expect("one prepared operation");
    client
        .resume_liquidity_for_test(&operation.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect_err("signed status below the persisted minimum fails closed");
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["request", "status"]
    );
}

#[tokio::test]
async fn second_live_liquidity_request_for_a_federation_is_refused_until_resumed() {
    let (client, formation_id, _mg_state, connector) = formed_client_for_liquidity().await;
    connector
        .0
        .fail_first_before_allocation
        .store(true, Ordering::SeqCst);
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(300_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("the first request fails ambiguously after the commitment is durable");
    let prepared = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("durable operation is discoverable")
        .operations
        .pop()
        .expect("one prepared operation");

    let error = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(300_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("a live operation forbids minting a second request identity");
    let operation_id = match error {
        FaError::LiquidityOperationExists { operation_id } => operation_id,
        other => panic!("expected the live-operation error, got {other}"),
    };
    assert_eq!(operation_id, prepared.operation_id);
    assert_eq!(
        connector.0.requests.lock().expect("test lock").len(),
        1,
        "the refused retry never reached the provider",
    );
    let current = client
        .current_liquidity_operation()
        .await
        .expect("the canonical live operation is readable")
        .expect("the live operation the error named is the current one");
    assert_eq!(current.operation_id, operation_id);
    assert_eq!(current.phase, LiquidityOperationPhase::Prepared);

    let resumed = client
        .resume_liquidity_for_test(&prepared.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("the named operation resumes to completion");
    assert_eq!(resumed.phase, LiquidityOperationPhase::Accepted);

    // The accepted allocation still owns the federation's provider capacity.
    let error = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(310_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("an accepted operation is still the federation's one allocation");
    assert!(
        matches!(error, FaError::LiquidityOperationExists { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn provider_not_found_cannot_overturn_durable_acceptance_evidence() {
    let (client, formation_id, _mg_state, connector) = formed_client_for_liquidity().await;
    connector.0.lose_first_ack.store(true, Ordering::SeqCst);
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(220_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("the first acknowledgement is lost");
    let operation = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("durable operation is discoverable")
        .operations
        .pop()
        .expect("one prepared operation");
    let recovered = client
        .resume_liquidity_for_test(&operation.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("status-first recovery adopts the accepted allocation");
    assert_eq!(recovered.phase, LiquidityOperationPhase::Accepted);

    // The provider then durably loses (or disclaims) the allocation.
    connector.0.allocations.lock().expect("test lock").clear();
    let error = client
        .resume_liquidity_for_test(&operation.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect_err("journal evidence outranks the provider's NotFound");
    assert!(matches!(error, FaError::Liquidity(_)), "{error}");
    assert!(error.to_string().contains("disclaims"), "{error}");
    assert_eq!(
        client
            .liquidity_status(&operation.operation_id)
            .await
            .expect("durable projection remains readable")
            .phase,
        LiquidityOperationPhase::Accepted,
        "the durable acceptance is retained unchanged",
    );
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["request", "status", "status"],
        "a disclaimed evidenced allocation is never replayed",
    );
    assert_eq!(connector.0.requests.lock().expect("test lock").len(), 1);
}

#[tokio::test]
async fn provider_rejection_is_terminal_and_frees_the_federation() {
    let (client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    *connector.0.response_fault.lock().expect("test lock") = Some(
        LiquidityResponseFault::Rejected(liquidity_api::PublicRejectionCode::PolicyMismatch),
    );
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    let rejected = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(230_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("a signed rejection is a durable terminal outcome");
    assert_eq!(rejected.phase, LiquidityOperationPhase::Rejected);
    assert_eq!(rejected.rejection_code.as_deref(), Some("policy_mismatch"));

    let resumed = client
        .resume_liquidity_for_test(&rejected.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("a rejected operation resumes as its terminal snapshot");
    assert_eq!(resumed.phase, LiquidityOperationPhase::Rejected);
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["request"],
        "a terminal rejection performs no provider work on resume",
    );
    assert_eq!(
        client
            .current_liquidity_operation()
            .await
            .expect("the canonical live operation is readable"),
        None,
        "a terminal rejection leaves no current operation",
    );

    // The terminal rejection frees the federation for a fresh request.
    mg_state.trust_material_requests.lock().unwrap().clear();
    let fresh = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(240_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("a rejected federation may start fresh");
    assert_eq!(fresh.phase, LiquidityOperationPhase::Accepted);
    assert_eq!(
        mg_state.trust_material_requests.lock().unwrap().len(),
        usize::from(MIN_FEDERATION_SIZE),
        "a new explicit start refreshes even still-young refused evidence",
    );
    assert_eq!(
        client
            .current_liquidity_operation()
            .await
            .expect("the canonical live operation is readable"),
        Some(fresh),
        "the fresh accepted operation is the federation's current one",
    );
}

#[tokio::test]
async fn expired_credentials_rejection_refreshes_trust_material_on_next_start() {
    let (client, formation_id, mg_state, connector) = formed_client_for_liquidity().await;
    *connector.0.response_fault.lock().expect("test lock") = Some(
        LiquidityResponseFault::Rejected(liquidity_api::PublicRejectionCode::ExpiredCredentials),
    );
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    let rejected = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(230_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("a signed rejection is a durable terminal outcome");
    assert_eq!(rejected.phase, LiquidityOperationPhase::Rejected);
    assert_eq!(
        rejected.rejection_code.as_deref(),
        Some("expired_credentials")
    );

    mg_state.trust_material_requests.lock().unwrap().clear();
    let fresh = client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(240_000, None),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect("a rejected federation may start fresh");
    assert_eq!(fresh.phase, LiquidityOperationPhase::Accepted);
    assert_eq!(
        mg_state.trust_material_requests.lock().unwrap().len(),
        usize::from(MIN_FEDERATION_SIZE),
        "a new explicit start refreshes the evidence refused as expired",
    );
}

#[tokio::test]
async fn liquidity_store_refuses_conflicting_or_regressing_provider_evidence() {
    fn unsigned<T>(payload: T) -> liquidity_api::Signed<T> {
        liquidity_api::Signed {
            payload,
            proof: liquidity_api::PayloadProof {
                signature: liquidity_api::Signature(vec![0; 64]),
            },
        }
    }

    let store = db::FaStore::new(MemDatabase::new().into_database());
    let operation = stored_liquidity_operation(1);
    let operation_id = operation.operation_id.clone();
    let provider = operation.commitment.provider_pubkey.clone();
    let hash = operation.details_payload_hash;
    store
        .insert_liquidity_operation(operation)
        .await
        .expect("persist operation");

    let accepted_status = liquidity_api::GetAllocationStatusResponse {
        version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
        provider_pubkey: provider.clone(),
        issued_at: liquidity_api::Timestamp(1_000),
        status: liquidity_api::AllocationStatus {
            details_payload_hash: hash,
            provider_pubkey: provider.clone(),
            item_statuses: Vec::new(),
        },
    };
    store
        .store_liquidity_status(&operation_id, unsigned(accepted_status.clone()))
        .await
        .expect("first durable status stores");
    store
        .store_liquidity_status(&operation_id, unsigned(accepted_status.clone()))
        .await
        .expect("an identical status is idempotent");

    let mut older = accepted_status.clone();
    older.issued_at = liquidity_api::Timestamp(999);
    store
        .store_liquidity_status(&operation_id, unsigned(older))
        .await
        .expect_err("an older status is a rollback");

    let mut contradiction = accepted_status.clone();
    contradiction.status.item_statuses = allocation_items(&liquidity_api::LiquidityAmountBounds {
        gateway_min_amount: liquidity_api::Sats(1),
        gateway_max_amount: None,
        stability_min_amount: liquidity_api::Sats(0),
        stability_max_amount: None,
    });
    store
        .store_liquidity_status(&operation_id, unsigned(contradiction))
        .await
        .expect_err("a same-timestamp different payload is contradictory");

    // A rejection cannot overwrite durable accepted-status evidence.
    let rejection = liquidity_api::RequestLiquidityResponse {
        version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
        details_payload_hash: hash,
        provider_pubkey: provider.clone(),
        issued_at: liquidity_api::Timestamp(1_001),
        outcome: liquidity_api::RequestLiquidityOutcome::Rejected(liquidity_api::PublicRejection {
            code: liquidity_api::PublicRejectionCode::RequestExpired,
            reason: None,
        }),
    };
    let error = store
        .store_liquidity_response(&operation_id, unsigned(rejection))
        .await
        .expect_err("a rejection conflicts with durable acceptance evidence");
    assert!(
        error
            .to_string()
            .contains("conflicting with durable acceptance evidence"),
        "{error}"
    );

    let accepted_response = liquidity_api::RequestLiquidityResponse {
        version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
        details_payload_hash: hash,
        provider_pubkey: provider.clone(),
        issued_at: liquidity_api::Timestamp(1_002),
        outcome: liquidity_api::RequestLiquidityOutcome::Accepted(
            liquidity_api::AllocationStatus {
                details_payload_hash: hash,
                provider_pubkey: provider,
                item_statuses: Vec::new(),
            },
        ),
    };
    store
        .store_liquidity_response(&operation_id, unsigned(accepted_response.clone()))
        .await
        .expect("the first response stores");
    store
        .store_liquidity_response(&operation_id, unsigned(accepted_response.clone()))
        .await
        .expect("an identical response is idempotent");
    let mut differing = accepted_response;
    differing.issued_at = liquidity_api::Timestamp(1_003);
    store
        .store_liquidity_response(&operation_id, unsigned(differing))
        .await
        .expect_err("a second differing response conflicts");
}

#[tokio::test]
async fn gateway_view_verification_is_bound_to_the_current_durable_url() {
    fn unsigned<T>(payload: T) -> liquidity_api::Signed<T> {
        liquidity_api::Signed {
            payload,
            proof: liquidity_api::PayloadProof {
                signature: liquidity_api::Signature(vec![0; 64]),
            },
        }
    }

    let store = db::FaStore::new(MemDatabase::new().into_database());
    let operation = stored_liquidity_operation(2);
    let operation_id = operation.operation_id.clone();
    let provider = operation.commitment.provider_pubkey.clone();
    let hash = operation.details_payload_hash;
    store
        .insert_liquidity_operation(operation)
        .await
        .expect("persist operation");
    let gateway_a = GatewayApiUrl::try_from(
        "iroh://059457bb866519cb35f68e344862c1caee22fc75b6e0c13fc855563efc80089a",
    )
    .expect("gateway A");
    let gateway_b = GatewayApiUrl::try_from(
        "iroh://fa13e542abac58f369ca4c3ec48a6b33b23d5bc694bf8ad53f107caf4f6e17b1",
    )
    .expect("gateway B");
    let mut allocation = liquidity_api::AllocationStatus {
        details_payload_hash: hash,
        provider_pubkey: provider.clone(),
        item_statuses: allocation_items(&liquidity_api::LiquidityAmountBounds {
            gateway_min_amount: liquidity_api::Sats(2),
            gateway_max_amount: None,
            stability_min_amount: liquidity_api::Sats(0),
            stability_max_amount: None,
        }),
    };
    complete_gateway_allocation(&mut allocation, gateway_a.clone());
    let status_a = liquidity_api::GetAllocationStatusResponse {
        version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
        provider_pubkey: provider.clone(),
        issued_at: liquidity_api::Timestamp(1_000),
        status: allocation.clone(),
    };
    store
        .store_liquidity_status(&operation_id, unsigned(status_a))
        .await
        .expect("store completion A");
    store
        .mark_liquidity_gateway_view_verified(&operation_id, &gateway_a)
        .await
        .expect("bind readback to A");
    assert!(
        store
            .load_liquidity_operation(&operation_id)
            .await
            .expect("load A")
            .snapshot()
            .expect("snapshot A")
            .gateway_view_verified
    );

    complete_gateway_allocation(&mut allocation, gateway_b.clone());
    let status_b = liquidity_api::GetAllocationStatusResponse {
        version: liquidity_api::PUBLIC_LIQUIDITY_PROTOCOL_VERSION,
        provider_pubkey: provider,
        issued_at: liquidity_api::Timestamp(1_001),
        status: allocation,
    };
    store
        .store_liquidity_status(&operation_id, unsigned(status_b))
        .await
        .expect("new signed URL clears A's proof");
    assert!(
        !store
            .load_liquidity_operation(&operation_id)
            .await
            .expect("load B")
            .snapshot()
            .expect("snapshot B")
            .gateway_view_verified
    );
    store
        .mark_liquidity_gateway_view_verified(&operation_id, &gateway_a)
        .await
        .expect_err("A cannot inherit B's readback");
    store
        .mark_liquidity_gateway_view_verified(&operation_id, &gateway_b)
        .await
        .expect("B can be marked only after B's exact readback");
}

#[tokio::test]
async fn liquidity_reopen_resumes_the_exact_persisted_commitment() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    registry
        .advertisements
        .lock()
        .expect("test lock")
        .push(liquidity_provider_event());
    let client = open_client_with_registry(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::given_away(),
        registry,
    )
    .await;
    client
        .pay_and_create(
            intent(),
            selection_approval(1),
            payment_federation_id(),
            options(),
        )
        .await
        .expect("form selected test federation");
    let formation_id = formed(&client.status()).formation_id.clone();
    let connector =
        TestLiquidityConnector(TestLiquidityProviderState::new(client.inner.store.clone()));
    connector.0.fail_next_connect.store(true, Ordering::SeqCst);
    let provider = liquidity_api::Pubkey(liquidity_provider_keys().public_key().to_string());
    client
        .start_liquidity_for_test(
            &formation_id,
            &provider,
            LiquidityRequestIntent::gateway(250_000, Some(260_000)),
            &connector,
            &TestLiquidityVerifier,
        )
        .await
        .expect_err("the connection fails after the commitment is durable");
    assert!(
        connector.0.calls.lock().expect("test lock").is_empty(),
        "no provider call was ever sent",
    );
    let persisted = client
        .list_liquidity_operations(None, 10)
        .await
        .expect("durable operation is discoverable")
        .operations
        .pop()
        .expect("one prepared operation");
    assert_eq!(persisted.phase, LiquidityOperationPhase::Prepared);
    drop(client);

    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    registry
        .advertisements
        .lock()
        .expect("test lock")
        .push(liquidity_provider_event());
    let reopened = open_client_with_registry(
        database,
        payments,
        mg_state,
        MgConfig::given_away(),
        registry,
    )
    .await;
    reopened
        .resume()
        .await
        .expect("reconcile the formed federation after reopen");
    assert_eq!(
        reopened
            .current_liquidity_operation()
            .await
            .expect("the canonical live operation is readable after reopen")
            .as_ref(),
        Some(&persisted),
        "reopen recovery finds the prepared operation without paging",
    );
    let recovered = reopened
        .resume_liquidity_for_test(&persisted.operation_id, &connector, &TestLiquidityVerifier)
        .await
        .expect("recovery replays the exact persisted commitment");
    assert_eq!(recovered.phase, LiquidityOperationPhase::Accepted);
    assert_eq!(
        *connector.0.calls.lock().expect("test lock"),
        vec!["status", "request"],
        "recovery is status-first and replays exactly once",
    );
    let stored = reopened
        .inner
        .store
        .load_liquidity_operation(&persisted.operation_id)
        .await
        .expect("stored operation loads after reopen");
    let requests = connector.0.requests.lock().expect("test lock");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].payload.details_payload_hash,
        persisted.details_payload_hash,
    );
    assert_eq!(
        liquidity_api::request_liquidity_details_hash_for_request(&requests[0].payload)
            .expect("replayed request hashes"),
        persisted.details_payload_hash,
        "the replay carries the exact persisted semantic identity",
    );
    assert_eq!(
        requests[0].payload.federation_details,
        stored.commitment.federation_details,
    );
    assert_eq!(requests[0].payload.expires_at, stored.commitment.expires_at);
}

#[tokio::test]
async fn late_stale_base_responses_do_not_fail_an_adopted_directory() {
    // A threshold can adopt the target while slower guardians in the same
    // concurrent wave are still checking the old base. Those late guardians
    // correctly report staleness; the FA must read consensus before deciding
    // whether the operation failed.
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let threshold = test_federation_seats().consensus_threshold() as usize;
    mg_state
        .stale_meta_indices
        .lock()
        .expect("test lock")
        .extend(threshold..usize::from(MIN_FEDERATION_SIZE));
    let client = open_client(database, payments, mg_state.clone(), MgConfig::given_away()).await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    formed(&client.status());
    assert_eq!(
        mg_state.meta_submissions.lock().expect("test lock").len(),
        threshold,
        "the threshold target should be accepted despite late stale responses"
    );
}

#[tokio::test]
async fn an_all_stale_wave_rereads_rebases_and_replays_one_identical_base() {
    let database = MemDatabase::new().into_database();
    let (payments, _) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let reader = TestConsensusReader::new(mg_state.clone());
    let initial = serde_json::to_vec(&serde_json::json!({ "external": "first" })).unwrap();
    let changed = serde_json::to_vec(&serde_json::json!({ "external": "second" })).unwrap();
    // The final config read validates the directory before the durable target
    // is pinned. Advance after the following metadata-base read so the first
    // proposal wave is stale rather than consuming the fixture on validation.
    reader.change_base_after_reads(initial.clone(), changed.clone(), 2);
    let client = open_client_with_reader(
        database,
        payments,
        mg_state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;

    client
        .create_at(intent(), locators(), options())
        .await
        .unwrap();

    formed(&client.status());
    let bases = mg_state.meta_request_bases.lock().expect("test lock");
    let seats = usize::from(MIN_FEDERATION_SIZE);
    assert_eq!(bases.len(), seats * 2, "one all-stale wave and one retry");
    // The advance from `initial` to `changed` is one adoption: the fake
    // consensus revision moves 0 -> 1 with it.
    let initial_base = MetaConsensusBase::from_consensus(Some((0, &initial)));
    let changed_base = MetaConsensusBase::from_consensus(Some((1, &changed)));
    assert!(bases[..seats].iter().all(|(_, base)| *base == initial_base));
    assert!(bases[seats..].iter().all(|(_, base)| *base == changed_base));
    assert_eq!(
        mg_state.meta_submissions.lock().expect("test lock").len(),
        seats,
        "the rebased retry sends an identical accepted request to every seat"
    );
}

#[test]
fn failure_disposition_distinguishes_causes_with_identical_progress_codes() {
    use crate::FailureDisposition::{Retryable, Terminal};
    let failure = |cause| MgFailure {
        mg: manager_key(3).x_only_public_key().0,
        operation: MgOperation::GetStatus,
        cause,
    };
    let cases = [
        (
            FaError::Storage("I/O interrupted".into()),
            FaErrorCode::Storage,
            Retryable,
        ),
        (
            FaError::StorageInvariant("missing authorized quote".into()),
            FaErrorCode::Storage,
            Terminal,
        ),
        (
            FaError::Mg(failure(MgCause::Transport)),
            FaErrorCode::ManifoldGuardian,
            Retryable,
        ),
        (
            FaError::Mg(failure(MgCause::TerminalStatus(
                ServiceStatus::Decommissioned,
            ))),
            FaErrorCode::ManifoldGuardian,
            Terminal,
        ),
        (
            FaError::Mg(failure(MgCause::OfferChanged)),
            FaErrorCode::ManifoldGuardian,
            Terminal,
        ),
        (
            FaError::Mg(failure(MgCause::GuardianVerificationFeeAccountMismatch)),
            FaErrorCode::ManifoldGuardian,
            Retryable,
        ),
        (
            FaError::Mg(failure(MgCause::InvalidResponse)),
            FaErrorCode::InvalidManifoldGuardians,
            Terminal,
        ),
        (
            FaError::Mg(failure(MgCause::FormationMetaAlreadyPublished)),
            FaErrorCode::InvalidManifoldGuardians,
            Terminal,
        ),
        (
            FaError::Mg(failure(MgCause::Timeout)),
            FaErrorCode::Timeout,
            Retryable,
        ),
        (
            FaError::SelectionPreviewTimeout,
            FaErrorCode::Timeout,
            Terminal,
        ),
        (
            FaError::Payment("wallet temporarily unavailable".into()),
            FaErrorCode::Payment,
            Retryable,
        ),
        (
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::SelectedPayerInsufficientFunds,
                failure: None,
            },
            FaErrorCode::SelectionReauthorizationRequired,
            Terminal,
        ),
        (
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::SelectedMgUnavailable,
                failure: Some(failure(MgCause::Timeout)),
            },
            FaErrorCode::SelectionReauthorizationRequired,
            Terminal,
        ),
    ];
    for (error, code, disposition) in cases {
        assert_eq!(error.code(), code);
        assert_eq!(error.disposition(), disposition, "{error:?}");
        assert_eq!(
            crate::FormationFailure::from(&error),
            crate::FormationFailure { code, disposition }
        );
    }
}

#[tokio::test]
async fn terminal_guardian_status_pauses_formation_without_discarding_recovery() {
    for status in [ServiceStatus::DataLoss, ServiceStatus::Decommissioned] {
        let database = MemDatabase::new().into_database();
        let (payments, _) = TestPayments::new();
        let state = Arc::new(MgState::default());
        state
            .seat_statuses
            .lock()
            .unwrap()
            .insert(4, status.clone());
        let client = open_client(
            database.clone(),
            payments.clone(),
            state.clone(),
            MgConfig::given_away(),
        )
        .await;
        assert!(matches!(
            client.create_at(intent(), locators(), options()).await.as_ref(),
            Err(FaError::Mg(MgFailure { mg, operation: MgOperation::GetStatus, cause: MgCause::TerminalStatus(actual) }))
                if *actual == status && *mg == manager_key(4).x_only_public_key().0
        ));
        let before = formation(&client.status()).clone();
        assert_eq!(
            before.last_error,
            Some(crate::FormationFailure {
                code: FaErrorCode::ManifoldGuardian,
                disposition: crate::FailureDisposition::Terminal,
            })
        );
        assert!(before.seats.iter().all(|seat| seat.seat_id.is_some()));
        drop(client);
        let reopened = open_client(database, payments, state, MgConfig::given_away()).await;
        assert_eq!(
            formation(&reopened.status()).formation_id,
            before.formation_id
        );
        assert_eq!(formation(&reopened.status()).last_error, None);
        assert!(reopened.resume().await.is_err());
        assert_eq!(formation(&reopened.status()).last_error, before.last_error);
    }
}

#[tokio::test]
async fn wallet_lookup_failure_retains_selected_formation_and_exact_reservation() {
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("retry-wallet-query".to_owned());
    let reservation_id = seed_selected_recorded_reservation(
        &client,
        &payment_state,
        formation_id.clone(),
        test_now_secs() + 300,
    )
    .await;
    payment_state.fail_payable.store(true, Ordering::SeqCst);
    let error = client.resume().await.unwrap_err();
    assert!(matches!(error, FaError::Payment(_)), "{error:?}");
    assert_eq!(formation(&client.status()).formation_id, formation_id);
    assert_eq!(
        formation(&client.status()).last_error,
        Some(crate::FormationFailure {
            code: FaErrorCode::Payment,
            disposition: crate::FailureDisposition::Retryable,
        })
    );
    assert!(
        payment_state
            .reservations
            .lock()
            .unwrap()
            .contains_key(reservation_id.as_str())
    );
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 0);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
    payment_state.fail_payable.store(false, Ordering::SeqCst);
    client.resume().await.unwrap();
    assert!(matches!(client.status(), FaStatus::Formed(_)));
}

#[tokio::test]
async fn policy_removed_payer_requires_reauthorization_while_wallet_is_unavailable() {
    let database = MemDatabase::new().into_database();
    let (payments, payment_state) = TestPayments::new();
    let mg_state = Arc::new(MgState::default());
    let client = open_client(
        database.clone(),
        payments.clone(),
        mg_state.clone(),
        MgConfig::paid(),
    )
    .await;
    let formation_id = FormationId("retry-removed-payer".to_owned());
    seed_selected_recorded_reservation(
        &client,
        &payment_state,
        formation_id.clone(),
        test_now_secs() + 300,
    )
    .await;
    drop(client);

    // The policy replaces the selected payer [A] with [B] while the wallet
    // cannot answer: the removal must win over the wallet failure.
    let second_invite = second_payment_invite();
    let registry = TestRegistry::default();
    *registry.candidates.lock().expect("test lock") =
        vec![setup_payment_event(test_now_secs() + 1, &[&second_invite])];
    payment_state.fail_payable.store(true, Ordering::SeqCst);
    let payable_calls = payment_state.payable_calls.load(Ordering::SeqCst);
    let reopened = open_client_with_registry(
        database,
        payments,
        mg_state.clone(),
        MgConfig::paid(),
        registry,
    )
    .await;
    let error = reopened.resume().await.unwrap_err();
    assert!(
        matches!(
            error,
            FaError::SelectionReauthorizationRequired {
                reason: SelectionReauthorizationReason::SelectedPayerUnavailable,
                failure: None,
            }
        ),
        "{error:?}"
    );
    // Before outputs start, a removed payer ends the selected formation and
    // releases its exact reservation, as it does with a healthy wallet.
    assert_eq!(reopened.status(), FaStatus::Idle);
    assert_eq!(payment_state.whole_release_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        payment_state.payable_calls.load(Ordering::SeqCst),
        payable_calls,
        "a payer outside the policy needs no wallet capability query",
    );
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mg_state.create_calls.load(Ordering::SeqCst), 0);
}

// Keep the subscriber attached to the future, not a process-global default:
// formation tests run concurrently and each seat's diagnostics must stay isolated.
#[derive(Clone, Default)]
struct FormationLogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for FormationLogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("test log lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl FormationLogCapture {
    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + 'static {
        // A callsite first registered by a parallel test without a scoped
        // subscriber must not cache Interest::never for our capture.
        static TRACING: std::sync::Once = std::sync::Once::new();
        TRACING.call_once(|| {
            tracing::subscriber::set_global_default(tracing_subscriber::registry())
                .expect("test tracing registry is installed once");
        });
        let capture = self.clone();
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || capture.clone())
            .finish()
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().expect("test log lock").clone()).unwrap()
    }
}

fn formation_log_options(request_timeout: Duration) -> FormationRunOptions {
    FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_millis(1),
        // Leave room for parallel-suite scheduling; only the request bound is under test.
        run_timeout: Duration::from_secs(30),
        request_timeout,
    })
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn formation_request_logs_bind_concurrent_seats_and_exclude_remote_secrets() {
    use tracing::instrument::WithSubscriber as _;

    const SECRET: &str = "SENTINEL-private-remote-payload-refund-secret";
    let state = Arc::new(MgState::default());
    state
        .meta_terminal_errors
        .lock()
        .unwrap()
        .insert(2, ManifoldGuardianError::Other(SECRET.to_owned()));
    state.hang_meta_indices.lock().unwrap().insert(5);
    let (payments, _) = TestPayments::new();
    let reader = TestConsensusReader::new(state.clone());
    reader.force_value("test-consensus-does-not-adopt-proposals");
    let client = open_client_with_reader(
        MemDatabase::new().into_database(),
        payments,
        state.clone(),
        MgConfig::given_away(),
        reader,
    )
    .await;
    let capture = FormationLogCapture::default();
    assert!(
        client
            .create_at(intent(), locators(), options())
            .with_subscriber(capture.subscriber())
            .await
            .is_err()
    );
    let FaStatus::Formation(snapshot) = client.status() else {
        panic!("failed formation remains recoverable");
    };
    let logs = capture.text();
    let failures = logs
        .lines()
        .filter(|line| {
            line.contains("safe_to_share=true") && line.contains("formation request failed")
        })
        .collect::<Vec<_>>();
    for (index, cause) in [(2, "other"), (5, "timeout")] {
        let expected_key = manager_key(index).x_only_public_key().0.to_string();
        assert!(
            failures.iter().any(|line| {
                line.contains(&format!("mg_pubkey={expected_key}"))
                    && line.contains(&format!("formation_id={}", snapshot.formation_id.0))
                    && line.contains("operation=propose_formation_meta")
                    && line.contains(&format!("cause={cause}"))
            }),
            "{logs}"
        );
    }
    // Closed causes exclude remote text from both public events and final errors.
    assert!(!logs.contains(SECRET), "{logs}");
    for index in [0, 1, 3, 4, 6] {
        assert!(
            !failures.iter().any(|line| line.contains(&format!(
                "mg_pubkey={}",
                manager_key(index).x_only_public_key().0
            ))),
            "successful sibling was blamed: {logs}"
        );
    }
    assert!(
        failures.iter().all(|line| !line.contains("guardiancode")),
        "{logs}"
    );
    assert!(
        failures.iter().all(|line| !line.contains("endpoint_addr")),
        "{logs}"
    );
}

#[tokio::test]
async fn formation_connect_timeout_logs_identity_without_unassigned_seat_id() {
    use tracing::instrument::WithSubscriber as _;

    let state = Arc::new(MgState::default());
    *state.hang_connect_on_attempt.lock().unwrap() = Some((3, 1));
    let (payments, _) = TestPayments::new();
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        state,
        MgConfig::given_away(),
    )
    .await;
    let capture = FormationLogCapture::default();
    let options = formation_log_options(Duration::from_millis(20));
    // The selected seat is still value-safe, so the timed-out connection is
    // logged and retried.
    client
        .create_at(intent(), locators(), options)
        .with_subscriber(capture.subscriber())
        .await
        .unwrap();
    let logs = capture.text();
    let line = logs
        .lines()
        .find(|line| line.contains("formation request failed"))
        .unwrap_or_else(|| panic!("missing request event: {logs}"));
    assert!(
        line.contains(&format!(
            "mg_pubkey={}",
            manager_key(3).x_only_public_key().0
        )),
        "{logs}"
    );
    assert!(line.contains("operation=connect"), "{logs}");
    assert!(line.contains("cause=timeout"), "{logs}");
    assert!(!line.contains("seat_id="), "{logs}");
    assert!(!line.contains("endpoint_addr"), "{logs}");
}

#[tokio::test]
async fn formation_quote_logs_both_nested_transport_and_service_errors() {
    use tracing::instrument::WithSubscriber as _;

    for transport in [true, false] {
        let state = Arc::new(MgState::default());
        let mut config = MgConfig::given_away();
        let payload = if transport {
            state
                .quote_transport_failures_remaining
                .store(1, Ordering::SeqCst);
            "injected quote stream loss"
        } else {
            config.reject_quote = true;
            "test daemon rejects the selected payment federation"
        };
        let (payments, _) = TestPayments::new();
        let client = open_client(MemDatabase::new().into_database(), payments, state, config).await;
        let capture = FormationLogCapture::default();
        let options = formation_log_options(Duration::from_millis(200));
        // A selected seat retries a transport loss before outputs, while a
        // service refusal returns.
        let result = client
            .create_at(intent(), locators(), options)
            .with_subscriber(capture.subscriber())
            .await;
        assert_eq!(result.is_ok(), transport, "{result:?}");
        let logs = capture.text();
        assert!(
            logs.lines().any(|line| {
                line.contains("formation request failed")
                    && line.contains(&format!(
                        "mg_pubkey={}",
                        manager_key(0).x_only_public_key().0
                    ))
                    && line.contains("operation=get_quote")
                    && line.contains(if transport {
                        "cause=transport"
                    } else {
                        "cause=other"
                    })
                    && line.contains(if transport {
                        "outcome=\"retried\""
                    } else {
                        "outcome=\"returned\""
                    })
                    && !line.contains("seat_id=")
            }),
            "{logs}"
        );
        assert!(
            logs.lines()
                .filter(|line| {
                    line.contains("safe_to_share=true") && line.contains("formation request failed")
                })
                .all(|line| !line.contains(payload)),
            "{logs}"
        );
        assert!(!logs.contains(payload), "remote text leaked: {logs}");
    }
}

#[tokio::test]
async fn formation_acquisition_reconnect_logs_mg_identity() {
    use tracing::instrument::WithSubscriber as _;

    let state = Arc::new(MgState::default());
    state.failed_create_indices.lock().unwrap().insert(3);
    let (payments, _) = TestPayments::new();
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        state.clone(),
        MgConfig::given_away(),
    )
    .await;
    assert!(
        client
            .create_at(intent(), locators(), options())
            .await
            .is_err()
    );
    let next_attempt = state.connect_attempts.lock().unwrap()[&2] + 1;
    *state.hang_connect_on_attempt.lock().unwrap() = Some((2, next_attempt));
    let capture = FormationLogCapture::default();
    let options = formation_log_options(Duration::from_millis(20));
    assert!(matches!(
        client
            .resume_with_options(options)
            .with_subscriber(capture.subscriber())
            .await
            .as_ref(),
        Err(FaError::Mg(MgFailure {
            operation: MgOperation::Connect,
            cause: MgCause::Timeout,
            ..
        }))
    ));
    let logs = capture.text();
    assert!(
        logs.lines().any(|line| {
            line.contains("formation request failed")
                && line.contains(&format!(
                    "mg_pubkey={}",
                    manager_key(2).x_only_public_key().0
                ))
                && line.contains("operation=connect")
                && line.contains("cause=timeout")
        }),
        "{logs}"
    );
}

#[tokio::test]
async fn formation_guardian_code_deadline_logs_only_the_never_ready_seat() {
    use tracing::instrument::WithSubscriber as _;

    let state = Arc::new(MgState::default());
    state.unavailable_dkg_code_indices.lock().unwrap().insert(5);
    let (payments, _) = TestPayments::new();
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        state,
        MgConfig::given_away(),
    )
    .await;
    // The interval consumes the remaining run budget after SeatUnavailable,
    // so the actual exit must be sleep_for_retry, not the next loop's preflight.
    let options = FormationRunOptions::new(crate::FormationRunOptionsConfig {
        poll_interval: Duration::from_secs(5),
        run_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(1),
    })
    .unwrap();
    let capture = FormationLogCapture::default();
    let error = client
        .create_at(intent(), locators(), options)
        .with_subscriber(capture.subscriber())
        .await
        .unwrap_err();
    assert!(
        matches!(&error, FaError::Mg(MgFailure { mg, operation: MgOperation::GetDkgCode, cause: MgCause::Timeout })
        if *mg == manager_key(5).x_only_public_key().0),
        "{error:?}"
    );
    let FaStatus::Formation(snapshot) = client.status() else {
        panic!("active formation");
    };
    for (index, seat) in snapshot.seats.iter().enumerate() {
        assert_eq!(
            seat.guardian_code.is_some(),
            index != 5,
            "only the never-ready child should lack its code"
        );
    }
    let logs = capture.text();
    let deadline_events = logs
        .lines()
        .filter(|line| {
            line.contains("safe_to_share=true")
                && line.contains("formation request failed")
                && line.contains("operation=get_dkg_code")
                && line.contains("cause=timeout")
        })
        .collect::<Vec<_>>();
    assert_eq!(deadline_events.len(), 1, "{logs}");
    let line = deadline_events[0];
    assert!(
        line.contains(&format!(
            "mg_pubkey={}",
            manager_key(5).x_only_public_key().0
        )),
        "{logs}"
    );
    assert!(
        line.contains(&format!("formation_id={}", snapshot.formation_id.0)),
        "{logs}"
    );
}

#[test]
fn flat_mg_failure_preserves_cause_and_separate_reauthorization_policy() {
    let mg = manager_key(4).x_only_public_key().0;
    for (cause, code) in [
        (MgCause::Timeout, FaErrorCode::Timeout),
        (MgCause::Transport, FaErrorCode::ManifoldGuardian),
        (
            MgCause::InvalidResponse,
            FaErrorCode::InvalidManifoldGuardians,
        ),
        (
            MgCause::FormationMetaAlreadyPublished,
            FaErrorCode::InvalidManifoldGuardians,
        ),
    ] {
        let failure = MgFailure {
            mg,
            operation: MgOperation::GetQuote,
            cause,
        };
        let error = FaError::Mg(failure.clone());
        assert_eq!(error.code(), code);
        let policy = FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(failure.clone()),
        };
        assert_eq!(policy.code(), FaErrorCode::SelectionReauthorizationRequired);
        assert!(matches!(policy, FaError::SelectionReauthorizationRequired {
            reason: SelectionReauthorizationReason::SelectedMgUnavailable,
            failure: Some(actual),
        } if actual == failure));
    }
}

#[tokio::test(start_paused = true)]
async fn selected_connect_timeout_exhaustion_retains_blame_and_returns_idle() {
    let (payments, payment_state) = TestPayments::new();
    let state = Arc::new(MgState::default());
    state.hang_connect.store(true, Ordering::SeqCst);
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        state.clone(),
        MgConfig::paid(),
    )
    .await;
    let error = client
        .pay_and_create(
            intent(),
            selection_approval(1_000),
            payment_federation_id(),
            formation_log_options(Duration::from_millis(10)),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, FaError::SelectionReauthorizationRequired {
        reason: SelectionReauthorizationReason::SelectedMgUnavailable,
        failure: Some(MgFailure { mg, operation: MgOperation::Connect, cause: MgCause::Timeout }),
    } if mg == manager_key(0).x_only_public_key().0));
    assert!(state.connect_calls.load(Ordering::SeqCst) > usize::from(MIN_FEDERATION_SIZE));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn mg_connect_lease_loss_is_busy_not_remote_failure() {
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst)) as Arc<dyn Fn() -> u64 + Send + Sync>
    };
    let store = db::FaStore::new_with_lease_clock(MemDatabase::new().into_database(), clock);
    let old = store
        .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
        .await
        .unwrap();
    let state = Arc::new(MgState::default());
    state.hang_connect.store(true, Ordering::SeqCst);
    let connector = TestConnector {
        state: state.clone(),
        config: MgConfig::given_away(),
    };
    let locator = locators().remove(0);
    let run = test_driver_run(
        &old,
        fedimint_core::runtime::Instant::now() + Duration::from_secs(30),
        Duration::from_secs(25),
    );
    let call = crate::mg::MgClient::connect(&connector, &locator, run);
    let takeover = async {
        while state.connect_calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        now.store(1_006, Ordering::SeqCst);
        store
            .acquire_driver_lease(Duration::from_secs(30), Duration::from_secs(5))
            .await
            .unwrap()
    };
    let (result, _replacement) = tokio::join!(call, takeover);
    assert!(matches!(result, Err(FaError::Busy)));
}

#[tokio::test]
async fn malformed_selected_quote_returns_to_selection_with_blame() {
    let (payments, payment_state) = TestPayments::new();
    let state = Arc::new(MgState::default());
    let client = open_client(
        MemDatabase::new().into_database(),
        payments,
        state.clone(),
        MgConfig {
            invalid_quote_signature: true,
            ..MgConfig::paid()
        },
    )
    .await;
    let error = client
        .pay_and_create(
            intent(),
            selection_approval(1_000),
            payment_federation_id(),
            options(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, FaError::SelectionReauthorizationRequired {
        reason: SelectionReauthorizationReason::SelectedMgUnavailable,
        failure: Some(MgFailure { mg, operation: MgOperation::GetQuote, cause: MgCause::InvalidResponse }),
    } if mg == manager_key(0).x_only_public_key().0));
    assert_eq!(client.status(), FaStatus::Idle);
    assert_eq!(payment_state.create_calls.load(Ordering::SeqCst), 0);
    assert_eq!(state.create_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn eligibility_missing_reports_and_unverified_holder_do_not_create_candidates() {
    let (client, _, _, _) = formed_client_for_liquidity().await;
    let result = client.check_replacement_candidates().await.unwrap();
    assert!(result.candidates.is_empty());
    assert_eq!(
        result.federation_id.0,
        formation::invite_federation_id(&formed(&client.status()).federation_invite)
            .unwrap()
            .to_string()
    );
}

#[tokio::test]
async fn eligibility_uses_formed_seats_and_rejects_another_federations_reports() {
    let (client, _, _, _) = formed_client_for_liquidity().await;
    let authority = client
        .post_formed_authority(client.fa_id().unwrap())
        .await
        .unwrap();
    let target = &authority.seats[0];
    let federation_id = FederationId(
        formation::invite_federation_id(&authority.invite_code)
            .unwrap()
            .to_string(),
    );
    let mut reports = fedi_decentralized_domain::GuardianReports {
        federation_id,
        peers: authority
            .seats
            .iter()
            .map(|seat| PeerId::from(seat.index))
            .collect(),
        disconnected: BTreeMap::new(),
        availability: BTreeMap::new(),
    };
    for seat in &authority.seats[1..] {
        reports.disconnected.insert(
            PeerId::from(seat.index),
            BTreeSet::from([PeerId::from(target.index)]),
        );
    }
    *client
        .inner
        .ports
        .consensus_reader
        .guardian_reports
        .lock()
        .unwrap() = Some(reports.clone());
    let check = client.check_replacement_candidates().await.unwrap();
    assert_eq!(check.candidates.len(), 1);
    assert_eq!(check.candidates[0].seat_id, target.seat_id);
    assert!(matches!(
        check.candidates[0].reasons.as_slice(),
        [ReplacementReason::Disconnected]
    ));
    reports.federation_id = FederationId("another federation".into());
    *client
        .inner
        .ports
        .consensus_reader
        .guardian_reports
        .lock()
        .unwrap() = Some(reports);
    assert!(
        client
            .check_replacement_candidates()
            .await
            .unwrap()
            .candidates
            .is_empty()
    );
}

#[tokio::test]
async fn eligibility_finds_a_seat_by_the_peer_its_guardian_is_bound_to() {
    let mg_state = Arc::new(MgState::default());
    // Seats 0 and 1 hold Fedimint peers 1 and 0.
    mg_state
        .attested_peer_overrides
        .lock()
        .expect("test lock")
        .extend([(0, 1), (1, 0)]);
    let registry = TestRegistry::default();
    registry
        .candidates
        .lock()
        .expect("test lock")
        .push(setup_payment_event(test_now_secs(), &[PAYMENT_INVITE]));
    let (payments, _) = TestPayments::new();
    let client = open_client_with_registry(
        MemDatabase::new().into_database(),
        payments,
        mg_state,
        MgConfig::given_away(),
        registry,
    )
    .await;
    client
        .pay_and_create(
            intent(),
            selection_approval(1),
            payment_federation_id(),
            options(),
        )
        .await
        .expect("form selected test federation");
    let authority = client
        .post_formed_authority(client.fa_id().unwrap())
        .await
        .unwrap();
    assert_eq!(authority.seats[0].mg_id, test_mg_id(0));
    let down = PeerId::from(1);
    let peers = (0..MIN_FEDERATION_SIZE)
        .map(PeerId::from)
        .collect::<BTreeSet<_>>();
    let disconnected = peers
        .iter()
        .filter(|peer| **peer != down)
        .map(|peer| (*peer, BTreeSet::from([down])))
        .collect();
    *client
        .inner
        .ports
        .consensus_reader
        .guardian_reports
        .lock()
        .unwrap() = Some(fedi_decentralized_domain::GuardianReports {
        federation_id: FederationId(
            formation::invite_federation_id(&authority.invite_code)
                .unwrap()
                .to_string(),
        ),
        peers,
        disconnected,
        availability: BTreeMap::new(),
    });

    let check = client.check_replacement_candidates().await.unwrap();

    assert_eq!(check.candidates.len(), 1);
    assert_eq!(check.candidates[0].seat_index, 0);
    assert_eq!(check.candidates[0].mg_id, test_mg_id(0));
}

#[path = "tests/replacement_receipts.rs"]
mod replacement_receipts;

#[tokio::test]
async fn feature_replacements_survive_reopen_without_payment_authority() {
    use fedi_decentralized_nostr::feature_config::{FEATURE_CONFIG_D_TAG, FEATURE_CONFIG_KIND};
    let feature_keys = Keys::generate();
    let now = test_now_secs();
    let registry = TestRegistry {
        feature_pin: Some(feature_keys.public_key()),
        ..Default::default()
    };
    let feature = |version: &str, ts| {
        EventBuilder::new(Kind::Custom(FEATURE_CONFIG_KIND),serde_json::json!({"version":1,"fman_version":version,"min_fee_ppm":0,"federations":[],"telemetry_registration_url":"https://ignored.example","guardian_transfer_v2":true}).to_string()).tag(Tag::identifier(FEATURE_CONFIG_D_TAG)).custom_created_at(nostr_sdk::Timestamp::from_secs(ts)).sign_with_keys(&feature_keys).unwrap()
    };
    registry
        .feature_candidates
        .lock()
        .unwrap()
        .push(feature("2.0.0", now));
    let db = MemDatabase::new().into_database();
    let open = || {
        open_client_with_registry(
            db.clone(),
            TestPayments::new().0,
            Arc::new(MgState::default()),
            MgConfig::paid(),
            registry.clone(),
        )
    };
    let client = open().await;
    client.refresh_maintenance_policy(options()).await.unwrap();
    assert_eq!(
        client
            .replacement_policy()
            .await
            .unwrap()
            .mg_version()
            .to_string(),
        "2.0.0"
    );
    assert!(
        client
            .admitted_setup_payment_federations(options())
            .await
            .is_err()
    );
    registry
        .candidates
        .lock()
        .unwrap()
        .push(setup_payment_raw_event(now + 5, serde_json::json!({"version":1,"fman_version":"0.1.0","federations":[PAYMENT_INVITE],"telemetry_registration_url":"https://example.com/enroll","min_fee_ppm":3210,"guardian_link":true}).to_string()));
    client.refresh_maintenance_policy(options()).await.unwrap();
    assert_eq!(client.min_guardian_fee_ppm().await, 3210);
    assert_eq!(
        client.replacement_policy().await.unwrap().guardian_link(),
        None
    );
    drop(client);
    *registry.feature_candidates.lock().unwrap() = vec![feature("1.1.0", now - 1)];
    let reopened = open().await;
    reopened
        .refresh_maintenance_policy(options())
        .await
        .unwrap();
    assert_eq!(
        reopened
            .replacement_policy()
            .await
            .unwrap()
            .mg_version()
            .to_string(),
        "2.0.0"
    );
    assert_eq!(reopened.min_guardian_fee_ppm().await, 3210);
    // A payment record this release cannot interpret still blocks payment,
    // not the independently authenticated feature policy.
    reopened
        .inner
        .store
        .store_setup_payment_federations_event(setup_payment_raw_event(now + 6, r#"{"version":2}"#))
        .await
        .unwrap();
    reopened
        .refresh_maintenance_policy(options())
        .await
        .unwrap();
    assert_eq!(
        reopened
            .replacement_policy()
            .await
            .unwrap()
            .guardian_transfer_v2(),
        Some(true)
    );
    assert!(
        reopened
            .admitted_setup_payment_federations(options())
            .await
            .is_err()
    );

    let stored = EventBuilder::new(
        Kind::Custom(FEATURE_CONFIG_KIND),
        r#"{"version":1,"fman_version":"1.0.0","seat_memory_budget_mib_v2":0}"#,
    )
    .tag(Tag::identifier(FEATURE_CONFIG_D_TAG))
    .custom_created_at(nostr_sdk::Timestamp::from_secs(now + 10))
    .sign_with_keys(&feature_keys)
    .unwrap();
    reopened
        .inner
        .store
        .store_feature_config_event(stored.clone())
        .await
        .unwrap();
    drop(reopened);
    let recovered = open().await;
    *registry.feature_candidates.lock().unwrap() = vec![feature("2.1.0", now + 9)];
    // This fixture's payment record is also unsupported; the refresh cannot
    // supply policy, but must not replace the authentic feature floor.
    assert!(
        recovered
            .refresh_maintenance_policy(options())
            .await
            .is_err()
    );
    assert_eq!(
        recovered
            .inner
            .store
            .load_feature_config_event(feature_keys.public_key())
            .await
            .unwrap()
            .id,
        stored.id
    );
    *registry.feature_candidates.lock().unwrap() = vec![feature("2.2.0", now + 11)];
    recovered
        .refresh_maintenance_policy(options())
        .await
        .unwrap();
    assert_eq!(
        recovered
            .replacement_policy()
            .await
            .unwrap()
            .mg_version()
            .to_string(),
        "2.2.0"
    );
}
