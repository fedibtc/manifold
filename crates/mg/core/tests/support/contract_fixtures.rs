//! Fixed representative values for the MG contract-fixture JSON committed
//! under `operator-ui/packages/types/fixtures/`.
//!
//! This module is shared, via `#[path]`, by the generator binary
//! (`src/bin/gen_mg_contract_fixtures.rs`) and the drift test
//! (`tests/contract_fixtures.rs`), so both sides build the exact same values
//! from one definition. It lives under `tests/support/` (not a top-level
//! `tests/*.rs` file) so cargo does not treat it as its own test binary.
//!
//! Two things separate this from the liquidity-manager module it mirrors
//! (`crates/service-liquidity-manager/tests/support/fixtures.rs`):
//!
//! - Almost nothing on the MG admin surface is a serde-derived response
//!   struct. `admin.rs` hand-encodes the JSON, so every response fixture here
//!   is produced by calling that module's own `*_json` shaper. A fixture that
//!   rebuilt the shapes locally would be a second copy of the contract, which
//!   is the drift this wave exists to remove.
//! - The request side is covered exhaustively rather than sampled. The walk in
//!   [`request_fixtures`] is driven by a `match` over `AdminRequest`, so adding
//!   a verb stops this crate compiling until the verb is in the fixture set.

#![allow(dead_code)]

use bitcoin::secp256k1::{PublicKey, SECP256K1, SecretKey};
use fedi_decentralized_domain::MgVersion;
use fedi_decentralized_manifold_environment::ManifoldEnvironment;
use fedi_decentralized_service_manifold_guardian::{
    DkgCompletionCallback, DkgCompletionCallbackInput, FaId, FederationId, FederationName,
    GuardianLinkInvite, InviteCode, LinkSecret, Plan, QuoteId, SeatHealth, SeatId,
};
use fedi_decentralized_service_manifold_guardian::{
    SeatGrant, SeatGrantCode, SeatGrantInstallation, SeatGrantLabel, SeatGrantNonce, Timestamp,
};
use fedimint_core::Amount;
use mg_core::admin::{self, AdminError, AdminErrorKind, AdminRequest};
use mg_core::backup_worker::BackupScanOutcome;
use mg_core::db::{GuardianLinkDelivery, GuardianLinkRecord};
use mg_core::directory::{DirectoryPresence, GoingSeatPrice, OnboardingStatus};
use mg_core::facts::SeatGrantRedemption;
use mg_core::facts::{CompletionCallbackReason, CompletionCallbackStatus};
use mg_core::fleet::PaymentFederationStatus;
use mg_core::fleet::{IssuedSeatGrant, IssuedSeatGrantStatus};
use mg_core::guardian_fee::{
    Collected, CollectionFailure, CollectionFailurePhase, FederationFeeStatus, FeePolicy,
    Remittance,
};
use mg_core::guardian_link::{
    AttentionReason, GuardianLinkAvailability, GuardianLinkStatus, LinkOfferStatus,
};
use mg_core::host_pressure::{HostPressure, PressurePermille};
use mg_core::onboarding;
use mg_core::payout_wire::{
    DestinationCapWire, DrainStateWire, EcashPayoutStateWire, EcashPayoutsWire, EcashTokenWire,
    OutgoingOperationWire, OutgoingRailWire, OutgoingStateWire, PayoutJobOperationWire,
    PayoutJobStatusWire, PayoutJobWire, PayoutMethodWire, PayoutNativeStatusWire, PayoutScopeWire,
    PayoutsWire, WalletDrainStatusWire,
};
use mg_core::push_callback::CallbackAttemptOutcome;
use mg_core::remittance_metadata::{RemittanceBreakdownItem, RemittanceMetadata};
use mg_core::seat::{PaymentClaimStatus, SeatBackupStatus, SeatPhase, SeatReport, SeatSummary};
use mg_core::seat_readiness::{
    ReadinessOutcome, ReadinessReport, UptimeComparison, UptimePermille, UptimeWaitSecs,
};
use mg_core::transfer_state::TransferStatus;
use mg_core::wallet::{PayoutRail, PayoutRequestId};
use serde_json::Value;
use stability_pool_client::common::{Account, AccountType};

/// File stem of the request-inventory fixture. It is the one fixture the
/// TypeScript mock catalogue is checked against, so it is named separately.
pub const REQUESTS_FIXTURE: &str = "mg_admin_requests";

/// File stem of the error-kind inventory. Covered exhaustively for the same
/// reason the requests are: a consumer branches on these, so one appearing
/// without the TypeScript union hearing about it is a silent lie.
pub const ERROR_KINDS_FIXTURE: &str = "mg_admin_error_kinds";

/// The fixture names this module produces, in generation order.
pub const FIXTURE_NAMES: &[&str] = &[
    REQUESTS_FIXTURE,
    ERROR_KINDS_FIXTURE,
    "mg_admin_error",
    "mg_plans",
    "mg_seat_readiness",
    "mg_going_seat_price",
    "mg_payment_federations",
    "mg_payout_destination",
    "mg_payout_job",
    "mg_payout_job_capped",
    "mg_payout_job_status",
    "mg_payouts",
    "mg_ecash_payout_issued",
    "mg_ecash_payout_job_confirmed",
    "mg_ecash_payout_reclaimed",
    "mg_ecash_payout_already_spent",
    "mg_seats",
    "mg_seat_grants",
    "mg_seat_reports",
    "mg_seat_guardian_fees",
    "mg_seat_status",
    "mg_decommission_seat",
    "mg_reenroll_telemetry",
    "mg_guardian_fees",
    "mg_guardian_fees_policy_error",
    "mg_collect_guardian_fees",
    "mg_collect_guardian_fees_incomplete_idle",
    "mg_collect_guardian_fees_incomplete",
    "mg_collect_guardian_fees_incomplete_refresh",
    "mg_guardian_link",
    "mg_guardian_link_unlinked",
    "mg_guardian_link_test",
    "mg_guardian_link_pull",
    "mg_onboarding",
    "mg_holder_authorization_refresh",
    "mg_mnemonic",
    "mg_onboard_as_new",
    "mg_onboard_as_new_already",
    "mg_onboard_from_backup",
];

/// Pretty-printed JSON for every fixture, paired with its file stem. Every
/// value comes back through `crate::admin`'s own shapers, so the committed
/// files are what the daemon writes on the wire, not a description of it.
pub fn fixture_json() -> Vec<(&'static str, String)> {
    let pairs: Vec<(&'static str, Value)> = vec![
        (REQUESTS_FIXTURE, requests_fixture()),
        (ERROR_KINDS_FIXTURE, error_kinds_fixture()),
        ("mg_admin_error", admin_error_fixture()),
        ("mg_plans", plans_fixture()),
        (
            "mg_going_seat_price",
            admin::going_seat_price_json(
                GoingSeatPrice::from_prices(
                    vec![40_000_000, 50_000_000, 75_000_000],
                    1_760_000_000,
                ),
                1_760_000_600,
            ),
        ),
        (
            "mg_seat_readiness",
            admin::seat_readiness_json(
                false,
                Some(ReadinessReport {
                    checked_at_ms: 1_700_000_000_000,
                    relay: ReadinessOutcome::Pass,
                    discovery: ReadinessOutcome::DiscoveryRecordMissing,
                    bitcoin: ReadinessOutcome::BitcoinSyncing,
                    version: ReadinessOutcome::MgVersionTooOld,
                    pressure: ReadinessOutcome::SixHourPressureHigh,
                    host_pressure: Some(HostPressure {
                        // Per-mille: 21.3%, above the 15% maximum below.
                        cpu: PressurePermille {
                            six_hours: 213,
                            three_and_a_half_days: 87,
                        },
                        io: PressurePermille {
                            six_hours: 41,
                            three_and_a_half_days: 30,
                        },
                        memory: PressurePermille {
                            six_hours: 62,
                            three_and_a_half_days: 18,
                        },
                    }),
                    max_host_pressure: Some(HostPressure {
                        cpu: PressurePermille {
                            six_hours: 150,
                            three_and_a_half_days: 100,
                        },
                        io: PressurePermille {
                            six_hours: 100,
                            three_and_a_half_days: 50,
                        },
                        memory: PressurePermille {
                            six_hours: 700,
                            three_and_a_half_days: 650,
                        },
                    }),
                    // 6.2 s, above the 5 s maximum.
                    ordering_latency: ReadinessOutcome::OrderingLatencyHigh,
                    ordering_latency_6h_ms: Some(6_200),
                    max_ordering_latency_6h_ms: Some(5_000),
                    uptime: ReadinessOutcome::WeekUptimeLow,
                    uptime_comparison: Some(UptimeComparison {
                        scores: UptimePermille {
                            day: 887,
                            week: 899,
                            month: 935,
                        },
                        minimums: UptimePermille {
                            day: 700,
                            week: 900,
                            month: 930,
                        },
                        wait_secs: UptimeWaitSecs {
                            day: 0,
                            week: 3000,
                            month: 0,
                        },
                    }),
                    uptime_history_wait_secs: 0,
                }),
            ),
        ),
        ("mg_payment_federations", payment_federations_fixture()),
        ("mg_payout_destination", payout_destination_fixture()),
        ("mg_payout_job", payout_job_fixture()),
        ("mg_payout_job_capped", payout_job_capped_fixture()),
        ("mg_payout_job_status", payout_job_status_fixture()),
        ("mg_payouts", payouts_fixture()),
        (
            "mg_ecash_payout_issued",
            ecash_payout_fixture(EcashPayoutStateWire::Issued {
                token: Some(EcashTokenWire(
                    "fedimint1fixtureecashtokenplaceholder".into(),
                )),
            }),
        ),
        (
            "mg_ecash_payout_job_confirmed",
            ecash_payout_job_confirmed_fixture(),
        ),
        (
            "mg_ecash_payout_reclaimed",
            ecash_payout_fixture(EcashPayoutStateWire::Reclaimed),
        ),
        (
            "mg_ecash_payout_already_spent",
            ecash_payout_fixture(EcashPayoutStateWire::AlreadySpent {
                token: Some(EcashTokenWire(
                    "fedimint1fixtureecashtokenplaceholder".into(),
                )),
            }),
        ),
        ("mg_seats", seats_fixture()),
        ("mg_seat_grants", seat_grants_fixture()),
        ("mg_seat_reports", seat_reports_fixture()),
        ("mg_seat_guardian_fees", seat_guardian_fees_fixture()),
        ("mg_seat_status", seat_status_fixture()),
        ("mg_decommission_seat", decommission_seat_fixture()),
        ("mg_reenroll_telemetry", reenroll_telemetry_fixture()),
        ("mg_guardian_fees", guardian_fees_fixture()),
        (
            "mg_guardian_fees_policy_error",
            guardian_fees_policy_error_fixture(),
        ),
        ("mg_collect_guardian_fees", collect_guardian_fees_fixture()),
        (
            "mg_collect_guardian_fees_incomplete_idle",
            collect_guardian_fees_incomplete_idle_fixture(),
        ),
        (
            "mg_collect_guardian_fees_incomplete",
            collect_guardian_fees_incomplete_fixture(),
        ),
        (
            "mg_collect_guardian_fees_incomplete_refresh",
            collect_guardian_fees_incomplete_refresh_fixture(),
        ),
        ("mg_guardian_link", guardian_link_fixture()),
        ("mg_guardian_link_pull", guardian_link_pull_fixture()),
        (
            "mg_guardian_link_test",
            admin::guardian_link_test_json(CallbackAttemptOutcome::Retryable(
                CompletionCallbackReason::MaxUsesExceeded,
            )),
        ),
        (
            "mg_guardian_link_unlinked",
            guardian_link_unlinked_fixture(),
        ),
        ("mg_onboarding", onboarding_fixture()),
        ("mg_holder_authorization_refresh", onboarding_fixture()),
        ("mg_mnemonic", mnemonic_fixture()),
        ("mg_onboard_as_new", onboarding::onboarded_new_json()),
        ("mg_onboard_as_new_already", admin::onboarded_already_json()),
        (
            "mg_onboard_from_backup",
            onboarding::onboarded_restored_json(2, 1),
        ),
    ];
    pairs
        .into_iter()
        .map(|(name, value)| (name, serde_json::to_string_pretty(&value).unwrap()))
        .collect()
}

// --- fixed identities and amounts -------------------------------------------
//
// Every value below is a constant: no clocks, no randomness, so regenerating
// the fixtures produces a byte-identical file until a shape actually changes.

/// A seat id is 32 fixed bytes rendered as 64 hex characters.
pub fn seat_id() -> SeatId {
    SeatId::from(QuoteId([7; 32]))
}

fn other_seat_id() -> SeatId {
    SeatId::from(QuoteId([8; 32]))
}

/// secp256k1's generator x-coordinate — a known-valid x-only key that needs no
/// key generation.
fn fa_id() -> FaId {
    FaId(
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
            .parse()
            .expect("fixed x-only key is valid"),
    )
}

fn nostr_pubkey(hex: &str) -> nostr_sdk::PublicKey {
    hex.parse().expect("fixed nostr key is valid")
}

fn service_nostr_pubkey() -> nostr_sdk::PublicKey {
    nostr_pubkey("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
}

fn holder_nostr_pubkey() -> nostr_sdk::PublicKey {
    nostr_pubkey("c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5")
}

/// The remittance account exactly as `Fleet::guardian_fee_account` reports it:
/// a stability-pool `Account` serialized to a JSON *string*, so the wire value
/// is JSON nested inside a JSON string.
fn remittance_account() -> String {
    let key = PublicKey::from_secret_key(
        SECP256K1,
        &SecretKey::from_slice(&[0x11; 32]).expect("fixed scalar is valid"),
    );
    serde_json::to_string(&Account::single(key, AccountType::BtcDepositor))
        .expect("account serializes")
}

fn plan() -> Plan {
    Plan::InfiniteBestEffort {
        price_msats: 50_000_000,
    }
}

fn fee_policy() -> FeePolicy {
    FeePolicy::Configured {
        send_ppm: 1_000,
        recipients: format!(
            r#"{{"version":1,"recipients":[{{"account":{},"weight":1}}]}}"#,
            remittance_account()
        ),
        our_share: Some((1, 1)),
        fedi_min_fee_ppm: Some(100),
        live_policy_matches: true,
    }
}

// --- requests ---------------------------------------------------------------

/// Every `AdminRequest` variant, keyed by its externally-tagged name.
///
/// The TypeScript mirror asserts one entry per declared request variant, and
/// the MSW verb catalogue is checked against these keys, so a verb the daemon
/// dropped cannot keep being answered by the mock.
pub fn requests_fixture() -> Value {
    let mut map = serde_json::Map::new();
    for request in request_fixtures() {
        map.insert(
            request_name(&request).to_owned(),
            serde_json::to_value(&request).expect("AdminRequest serializes"),
        );
    }
    Value::Object(map)
}

/// Every `AdminErrorKind`, as the token it serializes to, in declaration
/// order.
///
/// Walked the same way the requests are, and for the same reason: the walk is
/// driven by a `match`, so adding a kind stops this module compiling until the
/// kind is in the fixture, and the TypeScript union is checked against the
/// file.
pub fn error_kinds_fixture() -> Value {
    Value::Array(
        error_kinds()
            .into_iter()
            .map(|kind| serde_json::to_value(kind).expect("AdminErrorKind serializes"))
            .collect(),
    )
}

/// One representative error envelope, so the `{ kind, message }` shape is
/// covered and not only the token set.
pub fn admin_error_fixture() -> Value {
    serde_json::to_value(AdminError {
        kind: AdminErrorKind::SeatDirectoryExists,
        message: "seat 0707070707070707070707070707070707070707070707070707070707070707 would be \
                  restored over an existing seat directory"
            .to_owned(),
    })
    .expect("AdminError serializes")
}

pub fn error_kinds() -> Vec<AdminErrorKind> {
    let mut all = vec![AdminErrorKind::UnparsableRequest];
    while let Some(next) = kind_after(*all.last().expect("seeded with the first variant")) {
        assert!(
            all.len() < 100,
            "the AdminErrorKind walk revisits a variant; `kind_after` must form a chain"
        );
        all.push(next);
    }
    all
}

/// The next kind in the walk. Exhaustive on purpose — see [`error_kinds`].
fn kind_after(kind: AdminErrorKind) -> Option<AdminErrorKind> {
    Some(match kind {
        AdminErrorKind::UnparsableRequest => AdminErrorKind::NotOnboarded,
        AdminErrorKind::NotOnboarded => AdminErrorKind::AlreadyOnboarded,
        AdminErrorKind::AlreadyOnboarded => AdminErrorKind::InvalidMnemonic,
        AdminErrorKind::InvalidMnemonic => AdminErrorKind::RestoreNotAcknowledged,
        AdminErrorKind::RestoreNotAcknowledged => AdminErrorKind::UnreadableBackupDocument,
        AdminErrorKind::UnreadableBackupDocument => AdminErrorKind::SeatDirectoryExists,
        AdminErrorKind::SeatDirectoryExists => AdminErrorKind::MissingGuardianArchive,
        AdminErrorKind::MissingGuardianArchive => AdminErrorKind::Other,
        AdminErrorKind::Other => return None,
    })
}

/// One representative value per `AdminRequest` variant.
///
/// The list is *walked*, not written out: [`after`] is exhaustive over the
/// enum, so a new variant makes this module stop compiling until it is
/// threaded into the walk — which is what puts it in the fixture set. A
/// hand-kept list would keep passing while silently missing the new verb.
pub fn request_fixtures() -> Vec<AdminRequest> {
    let mut all = vec![AdminRequest::ShowPlans];
    while let Some(next) = after(all.last().expect("seeded with the first variant")) {
        assert!(
            all.len() < 100,
            "the AdminRequest walk revisits a variant; `after` must form a chain, not a cycle"
        );
        all.push(next);
    }
    all
}

/// The next variant in the walk, with the representative value it is covered
/// by. Exhaustive on purpose — see [`request_fixtures`].
fn after(request: &AdminRequest) -> Option<AdminRequest> {
    let seat_id = seat_id();
    Some(match request {
        AdminRequest::ShowPlans => AdminRequest::SetPrice {
            price_msats: Some(50_000_000),
        },
        AdminRequest::SetPrice { .. } => AdminRequest::ShowCapacity,
        AdminRequest::ShowCapacity => AdminRequest::ShowSeatReadiness,
        AdminRequest::ShowSeatReadiness => AdminRequest::ShowGoingSeatPrice,
        AdminRequest::ShowGoingSeatPrice => AdminRequest::SetCapacity { max_seats: Some(4) },
        AdminRequest::SetCapacity { .. } => AdminRequest::SetDataBudget {
            monthly_data_budget:
                fedi_decentralized_service_manifold_guardian::MonthlyDataBudget::Gb(
                    std::num::NonZeroU32::new(500).unwrap(),
                ),
        },
        AdminRequest::SetDataBudget { .. } => AdminRequest::ListPaymentFederations,
        AdminRequest::ListPaymentFederations => AdminRequest::PayoutDestination,
        AdminRequest::PayoutDestination => AdminRequest::SetPayoutDestination {
            destination: Some("operator@example.com".to_owned()),
        },
        AdminRequest::SetPayoutDestination { .. } => AdminRequest::SweepPaymentFees {
            federation_id: FederationId("fed1fixturepaymentfederation".to_owned()),
            request_id: "fixture-payment-payout".parse().unwrap(),
            method: PayoutRail::Ecash,
        },
        AdminRequest::SweepPaymentFees { .. } => AdminRequest::PayoutStatus {
            request_id: "fixture-payment-payout".parse().unwrap(),
        },
        AdminRequest::PayoutStatus { .. } => AdminRequest::AwaitPayout {
            request_id: "fixture-payment-payout".parse().unwrap(),
        },
        AdminRequest::AwaitPayout { .. } => AdminRequest::ListPayouts,
        AdminRequest::ListPayouts => AdminRequest::ConfirmEcashPayout {
            request_id: "fixture-ecash-payout".parse().unwrap(),
        },
        AdminRequest::ConfirmEcashPayout { .. } => AdminRequest::CancelEcashPayout {
            request_id: "fixture-ecash-payout".parse().unwrap(),
        },
        AdminRequest::CancelEcashPayout { .. } => AdminRequest::ListSeats,
        AdminRequest::ListSeats => AdminRequest::SeatStatus {
            seat_id: seat_id.clone(),
        },
        AdminRequest::SeatStatus { .. } => AdminRequest::DecommissionSeat {
            seat_id: seat_id.clone(),
        },
        AdminRequest::DecommissionSeat { .. } => AdminRequest::ListSeatGrants,
        AdminRequest::ListSeatGrants => AdminRequest::CreateSeatGrant {
            label: Some("Book club".to_owned()),
        },
        AdminRequest::CreateSeatGrant { .. } => AdminRequest::RevokeSeatGrant {
            grant_nonce: unused_grant_nonce(),
        },
        AdminRequest::RevokeSeatGrant { .. } => AdminRequest::ReenrollTelemetry,
        AdminRequest::ReenrollTelemetry => AdminRequest::SupportChat,
        AdminRequest::SupportChat => AdminRequest::SendSupportMessage {
            body: "Seat 2 stopped after the update.".to_owned(),
        },
        AdminRequest::SendSupportMessage { .. } => AdminRequest::MarkSupportRead {
            ids: vec!["c".repeat(64)],
        },
        AdminRequest::MarkSupportRead { .. } => AdminRequest::GuardianFees {
            seat_id: seat_id.clone(),
            limit: Some(20),
        },
        AdminRequest::GuardianFees { .. } => AdminRequest::CollectGuardianFees {
            seat_id: seat_id.clone(),
        },
        AdminRequest::CollectGuardianFees { .. } => AdminRequest::SweepGuardianFees {
            seat_id,
            request_id: "fixture-guardian-payout".parse().unwrap(),
            method: PayoutRail::Lightning,
        },
        AdminRequest::SweepGuardianFees { .. } => AdminRequest::GuardianLink,
        AdminRequest::GuardianLink => AdminRequest::CreateGuardianLinkOffer,
        AdminRequest::CreateGuardianLinkOffer => AdminRequest::RevokeGuardianLink,
        AdminRequest::RevokeGuardianLink => AdminRequest::TestGuardianLinkNotification,
        AdminRequest::TestGuardianLinkNotification => AdminRequest::Onboarding,
        AdminRequest::Onboarding => AdminRequest::RefreshHolderAuthorizations,
        AdminRequest::RefreshHolderAuthorizations => AdminRequest::SkipHolderAuthorization,
        AdminRequest::SkipHolderAuthorization => AdminRequest::ConfigureInitialOffer {
            max_seats: Some(4),
            price_msats: Some(50_000_000),
            monthly_data_budget:
                fedi_decentralized_service_manifold_guardian::MonthlyDataBudget::Unlimited,
        },
        AdminRequest::ConfigureInitialOffer { .. } => AdminRequest::ShowMnemonic,
        AdminRequest::ShowMnemonic => AdminRequest::OnboardAsNew { if_needed: true },
        AdminRequest::OnboardAsNew { .. } => AdminRequest::OnboardFromBackup {
            mnemonic: MNEMONIC.to_owned(),
            acknowledge_original_host_is_gone: true,
        },
        AdminRequest::OnboardFromBackup { .. } => return None,
    })
}

/// The externally-tagged name serde gives each variant. Exhaustive for the
/// same reason [`after`] is.
pub fn request_name(request: &AdminRequest) -> &'static str {
    match request {
        AdminRequest::ShowPlans => "ShowPlans",
        AdminRequest::SetPrice { .. } => "SetPrice",
        AdminRequest::ShowCapacity => "ShowCapacity",
        AdminRequest::ShowSeatReadiness => "ShowSeatReadiness",
        AdminRequest::ShowGoingSeatPrice => "ShowGoingSeatPrice",
        AdminRequest::SetCapacity { .. } => "SetCapacity",
        AdminRequest::SetDataBudget { .. } => "SetDataBudget",
        AdminRequest::ListPaymentFederations => "ListPaymentFederations",
        AdminRequest::PayoutDestination => "PayoutDestination",
        AdminRequest::SetPayoutDestination { .. } => "SetPayoutDestination",
        AdminRequest::SweepPaymentFees { .. } => "SweepPaymentFees",
        AdminRequest::PayoutStatus { .. } => "PayoutStatus",
        AdminRequest::AwaitPayout { .. } => "AwaitPayout",
        AdminRequest::ListPayouts => "ListPayouts",
        AdminRequest::ConfirmEcashPayout { .. } => "ConfirmEcashPayout",
        AdminRequest::CancelEcashPayout { .. } => "CancelEcashPayout",
        AdminRequest::ListSeats => "ListSeats",
        AdminRequest::SeatStatus { .. } => "SeatStatus",
        AdminRequest::DecommissionSeat { .. } => "DecommissionSeat",
        AdminRequest::ListSeatGrants => "ListSeatGrants",
        AdminRequest::CreateSeatGrant { .. } => "CreateSeatGrant",
        AdminRequest::RevokeSeatGrant { .. } => "RevokeSeatGrant",
        AdminRequest::ReenrollTelemetry => "ReenrollTelemetry",
        AdminRequest::SupportChat => "SupportChat",
        AdminRequest::SendSupportMessage { .. } => "SendSupportMessage",
        AdminRequest::MarkSupportRead { .. } => "MarkSupportRead",
        AdminRequest::GuardianFees { .. } => "GuardianFees",
        AdminRequest::CollectGuardianFees { .. } => "CollectGuardianFees",
        AdminRequest::SweepGuardianFees { .. } => "SweepGuardianFees",
        AdminRequest::GuardianLink => "GuardianLink",
        AdminRequest::CreateGuardianLinkOffer => "CreateGuardianLinkOffer",
        AdminRequest::RevokeGuardianLink => "RevokeGuardianLink",
        AdminRequest::TestGuardianLinkNotification => "TestGuardianLinkNotification",
        AdminRequest::Onboarding => "Onboarding",
        AdminRequest::RefreshHolderAuthorizations => "RefreshHolderAuthorizations",
        AdminRequest::SkipHolderAuthorization => "SkipHolderAuthorization",
        AdminRequest::ConfigureInitialOffer { .. } => "ConfigureInitialOffer",
        AdminRequest::ShowMnemonic => "ShowMnemonic",
        AdminRequest::OnboardAsNew { .. } => "OnboardAsNew",
        AdminRequest::OnboardFromBackup { .. } => "OnboardFromBackup",
    }
}

/// The all-`abandon` BIP-39 test vector. Not a phrase any real fleet holds.
const MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

// --- responses --------------------------------------------------------------

pub fn plans_fixture() -> Value {
    admin::plans_json(vec![plan()])
}

/// Covers the states an operator sees: an accepted federation with a balance,
/// an accepted one whose wallet cannot answer (null, never zero), one whose
/// wallet is recovering, and a wallet-only leftover of a removed member.
pub fn payment_federations_fixture() -> Value {
    admin::payment_federations_json(vec![
        PaymentFederationStatus {
            federation_id: FederationId("fed1fixtureacceptedfederation".into()),
            accepted: true,
            receivable: true,
            wallet: WalletDrainStatusWire {
                available_ecash_msat: Some(350),
                economically_sweepable_recipient_msat: Some(0),
                encumbered_outgoing_msat: None,
                outgoing: Some(vec![OutgoingOperationWire {
                    operation_id:
                        "17d55b3cb3e9cd25035f6b8cf296284d4445ba9ea8568ccf5ab198d4df27a5ce".into(),
                    rail: OutgoingRailWire::Lnv1,
                    state: OutgoingStateWire::Pending,
                    recipient_amount_msat: 3_960_152,
                    contract_amount_msat: 3_980_000,
                    encumbered_msat: None,
                    has_active_state_machines: true,
                }]),
                active_operation_count: 1,
                query_errors: vec![],
                drain_state: DrainStateWire::PendingWalletWork,
                recovering: false,
            },
        },
        PaymentFederationStatus {
            federation_id: FederationId("fed1fixtureunreadablefederation".into()),
            accepted: true,
            receivable: false,
            wallet: unavailable_wallet(),
        },
        PaymentFederationStatus {
            federation_id: FederationId("fed1fixturerecoveringfederation".into()),
            accepted: true,
            receivable: false,
            wallet: WalletDrainStatusWire::recovering(),
        },
        PaymentFederationStatus {
            federation_id: FederationId("fed1fixtureleftoverfederation".into()),
            accepted: false,
            receivable: false,
            wallet: drained_wallet(0, 0),
        },
    ])
}
fn unavailable_wallet() -> WalletDrainStatusWire {
    WalletDrainStatusWire::unavailable()
}
fn drained_wallet(available: u64, sweepable: u64) -> WalletDrainStatusWire {
    WalletDrainStatusWire {
        available_ecash_msat: Some(available),
        economically_sweepable_recipient_msat: Some(sweepable),
        encumbered_outgoing_msat: Some(0),
        outgoing: Some(vec![]),
        active_operation_count: 0,
        query_errors: vec![],
        drain_state: if sweepable > 0 {
            DrainStateWire::Sweepable
        } else {
            DrainStateWire::Drained
        },
        recovering: false,
    }
}

pub fn payout_destination_fixture() -> Value {
    admin::payout_destination_json(Some("operator@example.com".to_owned()))
}

pub fn payout_job() -> PayoutJobWire {
    PayoutJobWire {
        request_id: PayoutRequestId::parse("fixture-payout-request").unwrap(),
        scope: PayoutScopeWire::PaymentFederation {
            federation_id: FederationId("fed1fixturepayment".into()),
        },
        method: PayoutMethodWire::Lightning {
            destination: "operator@example.com".into(),
        },
        operation: Some(PayoutJobOperationWire {
            operation_id: "0f7c1b9a3e5d4c2b8a6f0e1d2c3b4a5960718293a4b5c6d7e8f90a1b2c3d4e5f".into(),
            amount_msat: 250_000,
            capped: None,
            committed_at_ms: 1_753_600_002_000,
            confirmed_at_ms: None,
        }),
        created_at_ms: 1_753_600_001_000,
    }
}
pub fn payout_job_fixture() -> Value {
    serde_json::to_value(payout_job()).unwrap()
}
pub fn payout_job_capped_fixture() -> Value {
    let mut job = payout_job();
    job.operation = job.operation.map(|operation| PayoutJobOperationWire {
        capped: Some(DestinationCapWire {
            maximum_msat: 250_000,
            remaining_msat: 12_345_000,
        }),
        ..operation
    });
    serde_json::to_value(job).unwrap()
}
pub fn payout_job_status_fixture() -> Value {
    serde_json::to_value(payout_job_status()).unwrap()
}
fn payout_job_status() -> PayoutJobStatusWire {
    PayoutJobStatusWire {
        job: payout_job(),
        native: PayoutNativeStatusWire::Lightning {
            payout: Some(OutgoingOperationWire {
                operation_id: "0f7c1b9a3e5d4c2b8a6f0e1d2c3b4a5960718293a4b5c6d7e8f90a1b2c3d4e5f"
                    .into(),
                rail: OutgoingRailWire::Lnv2,
                state: OutgoingStateWire::Succeeded,
                recipient_amount_msat: 250_000,
                contract_amount_msat: 251_000,
                encumbered_msat: Some(0),
                has_active_state_machines: false,
            }),
        },
    }
}

/// One committed ecash payout job, marked redeemed at `confirmed_at_ms`.
fn ecash_job(
    request_id: &str,
    scope: PayoutScopeWire,
    confirmed_at_ms: Option<u64>,
) -> PayoutJobWire {
    PayoutJobWire {
        request_id: PayoutRequestId::parse(request_id).unwrap(),
        scope,
        method: PayoutMethodWire::Ecash,
        operation: Some(PayoutJobOperationWire {
            operation_id: "5e1d2c3b4a5960718293a4b5c6d7e8f90a1b2c3d4e5f0f7c1b9a3e5d4c2b8a6f".into(),
            amount_msat: 1_234_000,
            capped: None,
            committed_at_ms: 1_753_600_062_000,
            confirmed_at_ms,
        }),
        created_at_ms: 1_753_600_061_000,
    }
}
fn payment_scope() -> PayoutScopeWire {
    PayoutScopeWire::PaymentFederation {
        federation_id: FederationId("fed1fixturepayment".into()),
    }
}
/// One ecash payout of a payment federation's balance, in `state`.
pub fn ecash_payout_fixture(state: EcashPayoutStateWire) -> Value {
    serde_json::to_value(PayoutJobStatusWire {
        job: ecash_job("fixture-ecash-payout", payment_scope(), None),
        native: PayoutNativeStatusWire::Ecash { ecash: Some(state) },
    })
    .unwrap()
}
/// The `ConfirmEcashPayout` answer: the job with the operator's mark.
pub fn ecash_payout_job_confirmed_fixture() -> Value {
    serde_json::to_value(ecash_job(
        "fixture-ecash-payout",
        payment_scope(),
        Some(1_753_600_090_000),
    ))
    .unwrap()
}
/// What the dashboard lists, newest first: a guardian-fee token waiting to be
/// redeemed (listed without its token), a payment-federation reclaim still
/// running, an issued ecash payout the operator marked redeemed, and a
/// Lightning payout that succeeded. The token is a made-up placeholder, not a
/// decodable note.
pub fn payouts_fixture() -> Value {
    let ecash_payout = |request_id, scope, confirmed_at_ms, state| PayoutJobStatusWire {
        job: ecash_job(request_id, scope, confirmed_at_ms),
        native: PayoutNativeStatusWire::Ecash { ecash: Some(state) },
    };
    serde_json::to_value(PayoutsWire {
        ecash_payouts: EcashPayoutsWire::Enabled,
        payouts: vec![
            ecash_payout(
                "fixture-guardian-ecash-payout",
                PayoutScopeWire::GuardianFee {
                    federation_id: FederationId(
                        "0b0dc4f1bf47d72e3fc7f62c2e6a5a1b0f3dcd8b2a0e2f9a47d4a3c0f18a2d01".into(),
                    ),
                    seat_id: seat_id(),
                    invite_code: fedi_decentralized_service_manifold_guardian::InviteCode(
                        "fed11fixtureguardianinvite".into(),
                    ),
                },
                None,
                EcashPayoutStateWire::Issued { token: None },
            ),
            ecash_payout(
                "fixture-ecash-payout",
                payment_scope(),
                None,
                EcashPayoutStateWire::Reclaiming,
            ),
            ecash_payout(
                "fixture-confirmed-ecash-payout",
                payment_scope(),
                Some(1_753_600_090_000),
                EcashPayoutStateWire::Issued { token: None },
            ),
            payout_job_status(),
        ],
    })
    .unwrap()
}

/// One seat per `PaymentClaimStatus`, per `CompletionCallbackStatus`, and per
/// backup shape (unconfirmed, document-only, document-plus-archive), so a
/// change to any hand-encoded enum shows up in the committed JSON.
pub fn seats_fixture() -> Value {
    admin::seats_json(
        vec![
            // A seat given away by a SeatGrant.
            SeatSummary {
                plan: Plan::InfiniteBestEffort { price_msats: 0 },
                seat_grant: Some(SeatGrantRedemption {
                    grant_nonce: used_grant_nonce(),
                    label: Some(SeatGrantLabel::new("Cedar family").unwrap()),
                }),
                ..seat_summary(
                    PaymentClaimStatus::NotPaid,
                    CompletionCallbackStatus::NotConfigured,
                    false,
                    None,
                )
            },
            seat_summary(
                PaymentClaimStatus::Pending,
                CompletionCallbackStatus::Pending {
                    attempts: 2,
                    next_attempt_at_ms: 1_753_600_060_000,
                    last_reason: Some(CompletionCallbackReason::Network),
                },
                false,
                Some(SeatBackupStatus {
                    published_at_ms: 1_753_600_010_000,
                    archive_confirmed: false,
                }),
            ),
            seat_summary(
                PaymentClaimStatus::Success {
                    at_ms: 1_753_600_000_000,
                },
                CompletionCallbackStatus::Delivered {
                    attempts: 1,
                    at_ms: 1_753_600_030_000,
                },
                false,
                Some(SeatBackupStatus {
                    published_at_ms: 1_753_600_020_000,
                    archive_confirmed: true,
                }),
            ),
            seat_summary(
                PaymentClaimStatus::AlreadySpent {
                    at_ms: 1_753_599_000_000,
                },
                CompletionCallbackStatus::OperatorBlocked {
                    attempts: 3,
                    reason: CompletionCallbackReason::GatewayOriginMissing,
                },
                false,
                None,
            ),
            seat_summary(
                PaymentClaimStatus::NotPaid,
                CompletionCallbackStatus::Terminal {
                    attempts: 5,
                    at_ms: 1_753_500_000_000,
                    reason: CompletionCallbackReason::Decommissioned,
                },
                true,
                Some(SeatBackupStatus {
                    published_at_ms: 1_753_600_040_000,
                    archive_confirmed: true,
                }),
            ),
        ],
        Some(BackupScanOutcome {
            completed_at_ms: 1_753_600_050_000,
            pending_seats: 1,
        }),
    )
}

fn seat_summary(
    payment_claim: PaymentClaimStatus,
    completion_callback: CompletionCallbackStatus,
    decommissioned: bool,
    backup: Option<SeatBackupStatus>,
) -> SeatSummary {
    SeatSummary {
        seat_id: if decommissioned {
            other_seat_id()
        } else {
            seat_id()
        },
        fa_id: fa_id(),
        plan: plan(),
        created_at_ms: 1_753_500_000_000,
        payment_claim,
        decommissioned,
        completion_callback,
        backup,
        seat_grant: None,
    }
}

fn unused_grant_nonce() -> SeatGrantNonce {
    SeatGrantNonce::from_bytes([0x5a; 32])
}

fn used_grant_nonce() -> SeatGrantNonce {
    SeatGrantNonce::from_bytes([0x3c; 32])
}

fn fixture_installation() -> SeatGrantInstallation {
    SeatGrantInstallation::from_bytes([0x1e; 32])
}

/// A grant in each state, oldest first as the list is: revoked, used by a
/// seat, and unused with its code. The
/// unused grant's code is a committed URI rather than a fresh signature,
/// because BIP-340 signing draws auxiliary randomness and a fixture must not.
pub fn seat_grants_fixture() -> Value {
    let code = SeatGrantCode::parse(SEAT_GRANT_FIXTURE_URI, ManifoldEnvironment::Development)
        .expect("the committed fixture code verifies");
    assert_eq!(code.grant().grant_nonce, unused_grant_nonce());
    assert_eq!(code.grant().installation, fixture_installation());
    admin::seat_grants_json(vec![
        IssuedSeatGrant {
            grant: SeatGrant {
                grant_nonce: SeatGrantNonce::from_bytes([0x77; 32]),
                installation: fixture_installation(),
                issued_at: Timestamp(1_753_300_000),
                label: None,
            },
            status: IssuedSeatGrantStatus::Revoked,
        },
        IssuedSeatGrant {
            grant: SeatGrant {
                grant_nonce: used_grant_nonce(),
                installation: fixture_installation(),
                issued_at: Timestamp(1_753_400_000),
                label: Some(SeatGrantLabel::new("Cedar family").unwrap()),
            },
            status: IssuedSeatGrantStatus::Used { seat_id: seat_id() },
        },
        IssuedSeatGrant {
            grant: code.grant().clone(),
            status: IssuedSeatGrantStatus::Unused {
                code: Box::new(code.clone()),
            },
        },
    ])
}

/// An unused grant with nonce `5a…5a`, installation `1e…1e`, label "Book
/// club", issued at 1_753_500_000, signed by the fixture MG key.
const SEAT_GRANT_FIXTURE_URI: &str = "manifold:seat-grant?v=1&env=development&node=a09aa5f47a67598\
    02ff955f8dc2d2a14a5c99d23be97f864127ff9383455a4f0&key=4f355bdcb7cc0af728ef3cceb9615d90684bb5b2ca5f859ab0f0b704075871aa&grant=eyJncmFudF9ub25jZSI6IjVhNWE1YTVhNWE1YTVhNWE1YTVhNWE1YTVhNWE1YTVhNWE1YTVhNWE1YTVhNWE1YTVhNWE1YTVhNWE1YTVhNWEiLCJpbnN0YWxsYXRpb24iOiIxZTFlMWUxZTFlMWUxZTFlMWUxZTFlMWUxZTFlMWUxZTFlMWUxZTFlMWUxZTFlMWUxZTFlMWUxZTFlMWUxZTFlIiwiaXNzdWVkX2F0IjoxNzUzNTAwMDAwLCJsYWJlbCI6IkJvb2sgY2x1YiJ9&sig=33dd2ff96722771034eb6659b0891ed820eecdccfeb9f74dfa677631682c8c7b5cba389ca3997cddd264472fc44cf624755fe1f3cd4b82f4d0c91858e1e1b02f";

/// Every `SeatReport` shape: the decommissioned terminal, each `SeatPhase`
/// an active seat passes through across the three `SeatHealth` values, and
/// each transfer status `SeatRuntimeFacts::report` emits (always unavailable).
pub fn seat_reports_fixture() -> Value {
    let reports = vec![
        SeatReport::Decommissioned {
            at_ms: 1_753_500_000_000,
        },
        SeatReport::Active {
            phase: SeatPhase::Created,
            health: SeatHealth::Healthy,
        },
        SeatReport::Active {
            phase: SeatPhase::DkgInProgress,
            health: SeatHealth::Failed,
        },
        SeatReport::Active {
            phase: SeatPhase::Running {
                invite_code: InviteCode("fed11fixtureinvitecode".to_owned()),
            },
            health: SeatHealth::Healthy,
        },
        SeatReport::Active {
            phase: SeatPhase::DataLoss {
                invite_code: InviteCode("fed11fixturelostinvite".to_owned()),
            },
            health: SeatHealth::Unavailable,
        },
        SeatReport::Active {
            phase: SeatPhase::Transfer {
                status: TransferStatus::AwaitingTransfer,
            },
            health: SeatHealth::Unavailable,
        },
        SeatReport::Active {
            phase: SeatPhase::Transfer {
                status: TransferStatus::Transferred,
            },
            health: SeatHealth::Unavailable,
        },
        SeatReport::Active {
            phase: SeatPhase::Transfer {
                status: TransferStatus::Removed,
            },
            health: SeatHealth::Unavailable,
        },
    ];
    Value::Array(reports.into_iter().map(admin::report_json).collect())
}

/// All three shapes `SeatStatus.guardian_fee` can take: no derivable account,
/// an account whose policy read failed, and a fully-read policy.
pub fn seat_guardian_fees_fixture() -> Value {
    Value::Array(vec![
        admin::seat_guardian_fee_error_json("guardian-fee collection is unavailable"),
        admin::seat_guardian_fee_json(
            remittance_account(),
            Err(anyhow::anyhow!("seat has no federation yet")),
        ),
        admin::seat_guardian_fee_json(remittance_account(), Ok(fee_policy())),
    ])
}

pub fn seat_status_fixture() -> Value {
    admin::seat_status_json(
        seat_summary(
            PaymentClaimStatus::Success {
                at_ms: 1_753_600_000_000,
            },
            CompletionCallbackStatus::Delivered {
                attempts: 1,
                at_ms: 1_753_600_030_000,
            },
            false,
            Some(SeatBackupStatus {
                published_at_ms: 1_753_600_020_000,
                archive_confirmed: true,
            }),
        ),
        SeatReport::Active {
            phase: SeatPhase::Running {
                invite_code: InviteCode("fed11fixtureinvitecode".to_owned()),
            },
            health: SeatHealth::Healthy,
        },
        admin::seat_guardian_fee_json(remittance_account(), Ok(fee_policy())),
    )
}

pub fn decommission_seat_fixture() -> Value {
    admin::decommission_seat_json(true)
}

/// A linked phone whose hook the gateway has since rejected, plus an open
/// offer the dashboard is showing. The offer URI is the shape the app
/// parses; the secret here is a fixture, not one a fleet minted.
pub fn guardian_link_fixture() -> Value {
    let callback = DkgCompletionCallback::new(DkgCompletionCallbackInput {
        callback_url: "https://push.example.com/hooks/hk_fixture/sec_fixture".to_owned(),
        idempotency_key: "fixture".to_owned(),
    })
    .unwrap();
    admin::guardian_link_json(GuardianLinkStatus {
        availability: GuardianLinkAvailability::Ready,
        link: Some(GuardianLinkRecord {
            device_label: "Pixel 8".to_owned(),
            device_endpoint_id: Some(iroh::SecretKey::from_bytes(&[9; 32]).public()),
            callback: Some(callback),
            linked_at_ms: 1_700_000_000_000,
            notification_seq: 3,
            notified_reasons: vec![
                AttentionReason::UptimeCheckFailed,
                AttentionReason::SupportMessage,
            ],
            last_notified_at_ms: Some(1_700_003_600_000),
            delivery: GuardianLinkDelivery::Terminal(
                CompletionCallbackReason::HookExpiredOrRevoked,
            ),
            attention_entries: Vec::new(),
            attention_onset: None,
            last_checked_at_ms: None,
        }),
        offer: Some(LinkOfferStatus {
            uri: GuardianLinkInvite {
                fman_nostr_pubkey: nostr_sdk::PublicKey::from_hex(&"b".repeat(64)).unwrap(),
                iroh_endpoint_id: "c".repeat(64),
                environment: "development".to_owned(),
                secret: LinkSecret::from_bytes([0xd; 32]),
            }
            .to_uri(),
            expires_at: 1_700_004_200,
        }),
    })
}

/// A phone that asks for attention itself and last asked an hour after its
/// latest onset: no hook, no offer open.
pub fn guardian_link_pull_fixture() -> Value {
    admin::guardian_link_json(GuardianLinkStatus {
        availability: GuardianLinkAvailability::Ready,
        link: Some(GuardianLinkRecord {
            device_label: "iPhone".to_owned(),
            device_endpoint_id: Some(iroh::SecretKey::from_bytes(&[8; 32]).public()),
            callback: None,
            linked_at_ms: 1_700_000_000_000,
            notification_seq: 0,
            notified_reasons: vec![AttentionReason::UpdateRecommended],
            last_notified_at_ms: None,
            delivery: GuardianLinkDelivery::Pull,
            attention_entries: Vec::new(),
            attention_onset: Some(
                fedi_decentralized_service_manifold_guardian::AttentionOnsetId::from_bytes(
                    [0xe; 16],
                ),
            ),
            last_checked_at_ms: Some(1_700_007_200_000),
        }),
        offer: None,
    })
}

/// A host with the guardian link on and nothing linked yet: the dashboard
/// mints an offer next.
pub fn guardian_link_unlinked_fixture() -> Value {
    admin::guardian_link_json(GuardianLinkStatus {
        availability: GuardianLinkAvailability::Ready,
        link: None,
        offer: None,
    })
}

pub fn reenroll_telemetry_fixture() -> Value {
    admin::reenroll_telemetry_json()
}

/// Both remittance shapes: a breakdown that opened, and one whose sealed
/// paperwork did not — the amount is reported either way.
pub fn guardian_fees_fixture() -> Value {
    guardian_fees_fixture_with_policy(
        Some(FederationName("Riverside Savings Circle".to_owned())),
        Ok(fee_policy()),
    )
}

/// An unreadable metadata read: no policy, and no name either.
pub fn guardian_fees_policy_error_fixture() -> Value {
    guardian_fees_fixture_with_policy(
        None,
        Err(anyhow::anyhow!("malformed live guardian-fee metadata")),
    )
}

fn guardian_fees_fixture_with_policy(
    federation_name: Option<FederationName>,
    policy: anyhow::Result<FeePolicy>,
) -> Value {
    admin::guardian_fees_json(
        &seat_id(),
        &FederationFeeStatus {
            federation_id: fedimint_core::config::FederationId::dummy(),
            account_id: Account::single(
                PublicKey::from_secret_key(
                    SECP256K1,
                    &SecretKey::from_slice(&[0x11; 32]).expect("fixed scalar is valid"),
                ),
                AccountType::BtcDepositor,
            )
            .id(),
            staged: Amount::from_msats(1_500_000),
            locked: Amount::from_msats(500_000),
            idle: Amount::from_msats(250_000),
            history_count: 2,
        },
        federation_name.as_ref(),
        remittance_account(),
        drained_wallet(8_000_000, 7_950_000),
        // Deliberately larger than the two remittances below add up to: the
        // lifetime total is not a sum of the window, and a fixture where the
        // two agreed would let a consumer that totals the window pass.
        41_500_000,
        policy,
        vec![
            Remittance {
                amount: Amount::from_msats(1_200_000),
                txid: "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90".to_owned(),
                metadata: Ok(RemittanceMetadata {
                    version: 1,
                    total_msats: 4_800_000,
                    breakdown: vec![
                        RemittanceBreakdownItem {
                            module: "ln".to_owned(),
                            direction: "outgoing".to_owned(),
                            amount_msats: 3_000_000,
                        },
                        RemittanceBreakdownItem {
                            module: "mint".to_owned(),
                            direction: "incoming".to_owned(),
                            amount_msats: 1_800_000,
                        },
                    ],
                    remitted_at_unix: 1_753_600_000,
                }),
            },
            Remittance {
                amount: Amount::from_msats(300_000),
                txid: "b1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90".to_owned(),
                metadata: Err("sealed breakdown could not be opened".to_owned()),
            },
        ],
    )
}

pub fn collect_guardian_fees_fixture() -> Value {
    admin::collect_guardian_fees_json(Collected::Complete {
        claimed: Amount::from_msats(1_750_000),
        awaiting_cycle: Amount::from_msats(500_000),
    })
}

pub fn collect_guardian_fees_incomplete_fixture() -> Value {
    admin::collect_guardian_fees_json(Collected::Incomplete {
        confirmed_claimed: Amount::from_msats(1_750_000),
        observed_awaiting_cycle: None,
        failure: CollectionFailure {
            phase: CollectionFailurePhase::Unlock,
            operation_submitted: false,
        },
    })
}

pub fn collect_guardian_fees_incomplete_idle_fixture() -> Value {
    admin::collect_guardian_fees_json(Collected::Incomplete {
        confirmed_claimed: Amount::ZERO,
        observed_awaiting_cycle: Some(Amount::from_msats(500_000)),
        failure: CollectionFailure {
            phase: CollectionFailurePhase::IdleClaim,
            operation_submitted: true,
        },
    })
}

pub fn collect_guardian_fees_incomplete_refresh_fixture() -> Value {
    admin::collect_guardian_fees_json(Collected::Incomplete {
        confirmed_claimed: Amount::from_msats(1_750_000),
        observed_awaiting_cycle: None,
        failure: CollectionFailure {
            phase: CollectionFailurePhase::BalanceRefresh,
            operation_submitted: false,
        },
    })
}

/// The authorized state, with an update available — the shape that carries
/// every optional field the waiting state omits.
pub fn onboarding_fixture() -> Value {
    admin::onboarding_json(
        "02a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9",
        &DirectoryPresence {
            service_nostr_pubkey: service_nostr_pubkey(),
            onboarding: OnboardingStatus::AuthorizationObserved {
                authorizations: 1,
                holders: vec![holder_nostr_pubkey()],
                checked_at: Some(1_760_000_000),
            },
            latest_mg_version: Some(mg_version("0.2.0")),
            going_seat_price: None,
        },
        &mg_version("0.1.0"),
        true,
        true,
    )
}

fn mg_version(version: &str) -> MgVersion {
    version.parse().expect("fixed version is valid SemVer")
}

pub fn mnemonic_fixture() -> Value {
    admin::mnemonic_json(MNEMONIC)
}
