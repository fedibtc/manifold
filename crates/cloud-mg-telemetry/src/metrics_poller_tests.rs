//! Production authenticated Iroh metrics wire test.

use fedi_decentralized_service_manifold_guardian::{
    FetchSafeEventJournalRequest, FetchSafeEventJournalResponse, GuardianMetricsResponse,
    GuardianTelemetryApi, GuardianTelemetryApiServer, GuardianTelemetrySeat,
    GuardianTelemetrySeatState, InviteCode, ListGuardianTelemetrySeatsRequest,
    ListGuardianTelemetrySeatsResponse, ListSafeEventJournalsRequest,
    ListSafeEventJournalsResponse, ScrapeGuardianMetricsRequest, SeatId, TelemetryResult,
};
use fedi_iroh_rpc::{
    IrohProtocol,
    iroh::{Endpoint, RelayMode, endpoint::presets, protocol::Router},
};

use super::*;

const VALID_INVITE: &str = "fed11qgqpu8rhwden5te0vejkg6tdd9h8gepwd4cxcumxv4jzuen0duhsqqfqh6nl7sgk72caxfx8khtfnn8y436q3nhyrkev3qp8ugdhdllnh86qmp42pm";

#[test]
fn federation_attribution_requires_a_parseable_invite() {
    assert!(
        seat_federation(&fedi_decentralized_service_manifold_guardian::InviteCode(
            "not-an-invite".to_owned()
        ))
        .is_none()
    );
    let (federation_id, invite_code) = seat_federation(
        &fedi_decentralized_service_manifold_guardian::InviteCode(VALID_INVITE.to_owned()),
    )
    .unwrap();
    let invite_code = invite_code.unwrap();
    assert_eq!(federation_id.len(), 64);
    assert!(
        federation_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    let reparsed = fedimint_core::invite_code::InviteCode::from_str(&invite_code).unwrap();
    assert_eq!(reparsed.federation_id().to_string(), federation_id);
}

/// A valid invite in the prefixed base32 form, with an API secret long enough
/// that its bech32m form would exceed bech32's length limit.
fn invite_without_canonical_form() -> (String, String) {
    let invite = fedimint_core::invite_code::InviteCode::new(
        "wss://guardian.example".parse().unwrap(),
        fedimint_core::PeerId::from(0),
        fedimint_core::config::FederationId::dummy(),
        Some("s".repeat(1024)),
    );
    (
        fedimint_core::base32::encode_prefixed(fedimint_core::base32::FEDIMINT_PREFIX, &invite),
        invite.federation_id().to_string(),
    )
}

#[test]
fn an_invite_without_a_canonical_form_keeps_its_federation() {
    let (encoded, expected_federation) = invite_without_canonical_form();
    let (federation_id, invite_code) = seat_federation(
        &fedi_decentralized_service_manifold_guardian::InviteCode(encoded),
    )
    .unwrap();
    assert_eq!(federation_id, expected_federation);
    assert!(invite_code.is_none());
}

fn secure_state_path(directory: &tempfile::TempDir) -> std::path::PathBuf {
    let data_dir = directory.path().join("collector");
    drop(crate::data_root_lock::DataRootLock::acquire(&data_dir).unwrap());
    data_dir.join("state.sqlite")
}

#[derive(Clone)]
enum BadSeatFailure {
    Delayed,
    /// Listed in a state other than running, so it must not be scraped.
    NotRunning(GuardianTelemetrySeatState),
    InvalidInvite,
    HttpFailure,
    RejectedMetrics,
}

impl BadSeatFailure {
    /// The `state` label the failing seat must be exported with.
    fn expected_state_label(&self) -> &'static str {
        match self {
            Self::NotRunning(GuardianTelemetrySeatState::Forming) => "forming",
            Self::NotRunning(GuardianTelemetrySeatState::TransferringIn) => "transferring_in",
            Self::NotRunning(GuardianTelemetrySeatState::DataLoss { .. }) => "data_loss",
            Self::NotRunning(GuardianTelemetrySeatState::Transferred) => "transferred",
            Self::NotRunning(GuardianTelemetrySeatState::Removed) => "removed",
            Self::NotRunning(GuardianTelemetrySeatState::Decommissioned) => "decommissioned",
            Self::NotRunning(GuardianTelemetrySeatState::Unknown) => "unknown",
            Self::NotRunning(GuardianTelemetrySeatState::Running { .. }) => {
                unreachable!("a running seat is not a non-running failure")
            }
            Self::Delayed | Self::InvalidInvite | Self::HttpFailure | Self::RejectedMetrics => {
                "running"
            }
        }
    }
}

#[derive(Clone)]
struct TestService {
    /// Seat whose samples must survive a sibling failure.
    good_seat: SeatId,
    /// Invite the healthy seat asserts.
    good_invite: String,
    /// Seat with the configured collection failure.
    bad_seat: SeatId,
    /// Failure injected for the bad seat.
    bad_failure: BadSeatFailure,
    /// Whether the failed seat precedes the healthy seat in the listing.
    bad_first: bool,
    /// Seats the collector asked to scrape, in order.
    scraped: std::sync::Arc<std::sync::Mutex<Vec<SeatId>>>,
}

impl GuardianTelemetryApi for TestService {
    async fn list_guardian_telemetry_seats(
        &self,
        request: ListGuardianTelemetrySeatsRequest,
    ) -> TelemetryResult<ListGuardianTelemetrySeatsResponse> {
        assert_eq!(request.capability.as_bytes(), &[7; 32]);
        let running = |invite: &str| GuardianTelemetrySeatState::Running {
            invite_code: InviteCode(invite.to_owned()),
        };
        let bad_state = match &self.bad_failure {
            BadSeatFailure::NotRunning(state) => state.clone(),
            BadSeatFailure::InvalidInvite => running("not-an-invite"),
            _ => running(VALID_INVITE),
        };
        let mut seats = vec![
            GuardianTelemetrySeat {
                seat_id: self.good_seat.clone(),
                state: running(&self.good_invite),
            },
            GuardianTelemetrySeat {
                seat_id: self.bad_seat.clone(),
                state: bad_state,
            },
        ];
        if self.bad_first {
            seats.reverse();
        }
        Ok(ListGuardianTelemetrySeatsResponse { seats })
    }

    async fn scrape_guardian_metrics(
        &self,
        request: ScrapeGuardianMetricsRequest,
    ) -> TelemetryResult<GuardianMetricsResponse> {
        assert_eq!(request.capability.as_bytes(), &[7; 32]);
        self.scraped.lock().unwrap().push(request.seat_id.clone());
        let good = request.seat_id == self.good_seat;
        if !good && matches!(self.bad_failure, BadSeatFailure::Delayed) {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(GuardianMetricsResponse {
            status_code: if !good && matches!(self.bad_failure, BadSeatFailure::HttpFailure) {
                503
            } else {
                200
            },
            content_type: Some("text/plain; version=0.0.4".to_owned()),
            content_encoding: None,
            body: if !good && matches!(self.bad_failure, BadSeatFailure::RejectedMetrics) {
                vec![0xff]
            } else {
                b"fm_app_start_ts{version=\"test\",version_hash=\"hash\"} 1\nfm_consensus_session_count 2\n".to_vec()
            },
        })
    }

    async fn list_safe_event_journals(
        &self,
        _: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse> {
        unreachable!()
    }

    async fn list_safe_event_journals_v2(
        &self,
        _: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse> {
        unreachable!()
    }

    async fn fetch_safe_event_journal(
        &self,
        _: FetchSafeEventJournalRequest,
    ) -> TelemetryResult<FetchSafeEventJournalResponse> {
        unreachable!()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn authenticated_production_client_discovers_and_scrapes_a_seat() {
    let exported = assert_healthy_seat_survives(
        VALID_INVITE,
        BadSeatFailure::Delayed,
        false,
        Duration::from_secs(1),
        Some("deadline"),
    )
    .await;
    assert_eq!(exported.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seat_invite_without_a_canonical_form_is_scraped_and_not_exported() {
    let (encoded, _) = invite_without_canonical_form();
    let exported = assert_healthy_seat_survives(
        &encoded,
        BadSeatFailure::Delayed,
        false,
        Duration::from_secs(1),
        Some("deadline"),
    )
    .await;
    assert!(exported.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_seat_does_not_suppress_a_later_healthy_snapshot() {
    // Invite and policy failures have their own admission events, so only an
    // unusable scrape response is a collection failure.
    for (failure, stage) in [
        (BadSeatFailure::InvalidInvite, None),
        (BadSeatFailure::HttpFailure, Some("scrape")),
        (BadSeatFailure::RejectedMetrics, None),
    ] {
        assert_healthy_seat_survives(VALID_INVITE, failure, true, Duration::from_secs(5), stage)
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seat_that_is_not_running_is_listed_but_never_scraped() {
    // A seat whose guardian moved away in a transfer keeps its formed invite,
    // and an MG released before seat states lists a seat it cannot serve
    // without one, which reads as unknown. None of them is scraped or keeps
    // the poll from completing.
    for state in [
        GuardianTelemetrySeatState::Transferred,
        GuardianTelemetrySeatState::Removed,
        GuardianTelemetrySeatState::DataLoss {
            invite_code: InviteCode(VALID_INVITE.to_owned()),
        },
        GuardianTelemetrySeatState::Forming,
        GuardianTelemetrySeatState::TransferringIn,
        GuardianTelemetrySeatState::Decommissioned,
        GuardianTelemetrySeatState::Unknown,
    ] {
        for bad_first in [true, false] {
            assert_healthy_seat_survives(
                VALID_INVITE,
                BadSeatFailure::NotRunning(state.clone()),
                bad_first,
                Duration::from_secs(5),
                None,
            )
            .await;
        }
    }
}

/// Polls a target with one healthy and one failing seat, commits the result,
/// and returns the federation export that follows.
async fn assert_healthy_seat_survives(
    good_invite: &str,
    bad_failure: BadSeatFailure,
    bad_first: bool,
    budget: Duration,
    failed_stage: Option<&str>,
) -> Vec<crate::store::ExportedFederation> {
    let good_seat = SeatId::new("22".repeat(32)).unwrap();
    let bad_seat = SeatId::new("33".repeat(32)).unwrap();
    let server_endpoint = Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let scraped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let router = Router::builder(server_endpoint)
        .accept(
            GUARDIAN_TELEMETRY_ALPN,
            IrohProtocol::new(GuardianTelemetryApiServer::new(TestService {
                good_seat: good_seat.clone(),
                good_invite: good_invite.to_owned(),
                bad_seat: bad_seat.clone(),
                bad_failure: bad_failure.clone(),
                bad_first,
                scraped: scraped.clone(),
            })),
        )
        .spawn();
    let client_endpoint = Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(
        &secure_state_path(&directory),
        "test-profile",
        crate::cipher::SecretCipher::new(&[3; 32]),
        "test-key".to_owned(),
        3600,
        32,
    )
    .await
    .unwrap();
    let signer = "11".repeat(32);
    let auth = crate::auth::VerifiedHttpAuth {
        signer: signer.clone(),
        event_id: "metrics-deadline".into(),
        created_at: 100,
    };
    store.reserve_auth(&auth, 100).await.unwrap();
    let endpoint_id = router.endpoint().id().to_string();
    store
        .admit(
            &auth,
            crate::store::TargetMaterial {
                mg_pubkey: &signer,
                mg_name: "calm-tern",
                endpoint_id: &endpoint_id,
                capability: &[7; 32],
                generation: 1,
            },
            100,
        )
        .await
        .unwrap();
    let scheduled = store.due_metric_targets(100).await.unwrap().remove(0);
    assert!(
        store
            .reserve_metric_attempt(&scheduled, 100, 1800)
            .await
            .unwrap()
    );
    let target = store
        .begin_collection_work(&scheduled, 100)
        .await
        .unwrap()
        .unwrap();
    let mut poller = MetricsPoller::new(
        store.clone(),
        client_endpoint,
        std::num::NonZeroUsize::new(1).unwrap(),
        Duration::from_secs(1800),
    );
    poller.connect_address = Some(router.endpoint().addr());
    let started = tokio::time::Instant::now();
    // A seat that is not running has nothing to collect, so only a running
    // seat's failure leaves the poll incomplete.
    let not_running = matches!(bad_failure, BadSeatFailure::NotRunning(_));
    let commit = poller.collect_target(&target, started + budget).await;
    assert!(started.elapsed() < budget + Duration::from_secs(1));
    assert_collection_failures(&poller, failed_stage);
    assert_eq!(commit.complete, not_running);
    let scraped = scraped.lock().unwrap().clone();
    assert!(scraped.contains(&good_seat));
    // An unparseable invite fails before the scrape.
    let bad_scraped = !not_running && !matches!(bad_failure, BadSeatFailure::InvalidInvite);
    assert_eq!(scraped.contains(&bad_seat), bad_scraped, "{scraped:?}");
    assert_eq!(commit.snapshots.len(), 1);
    assert_eq!(commit.snapshots[0].guardian_seat_id, good_seat.to_string());
    assert!(!commit.snapshots[0].samples.is_empty());
    assert_eq!(
        commit
            .listed_seats
            .as_ref()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        [&good_seat.to_string(), &bad_seat.to_string()]
    );
    let expected_federation = fedimint_core::invite_code::InviteCode::from_str(good_invite)
        .unwrap()
        .federation_id()
        .to_string();
    assert_eq!(
        commit.snapshots[0].federation_id, expected_federation,
        "the invite-derived binding stays with the exact scraped seat"
    );
    assert!(
        commit
            .listed_seats
            .as_ref()
            .unwrap()
            .contains_key(&commit.snapshots[0].guardian_seat_id)
    );
    store.commit_metrics(&target, commit, 101).await.unwrap();
    let policy = MetricsPolicy;
    // Each listed seat is exported with the state its MG stated, and only
    // the scraped running seat is fresh.
    let now_ms = unix_millis().unwrap() + 1_000;
    let view = store
        .metric_exposition(&policy, 101, now_ms, 3_600)
        .await
        .unwrap();
    let exposition = crate::metrics_snapshot::render_metrics(
        view.snapshots.snapshots,
        view.targets,
        view.snapshots.rejected,
        now_ms,
        3_600_000,
        false,
        &poller.observability(),
        crate::metrics_snapshot::MgVerification::Badged,
    )
    .unwrap();
    let seat_fresh = |seat: &SeatId, state: &str, fresh: u8| {
        format!(
            "cloud_fman_telemetry_seat_fresh{{fman_id=\"{signer}\",fman_name=\"calm-tern\",guardian_seat_id=\"{seat}\",state=\"{state}\"}} {fresh} {now_ms}\n"
        )
    };
    for line in [
        seat_fresh(&good_seat, "running", 1),
        seat_fresh(&bad_seat, bad_failure.expected_state_label(), 0),
    ] {
        assert!(
            exposition.contains(&line),
            "{line} missing from\n{exposition}"
        );
    }
    assert_eq!(
        store
            .metric_snapshots(&policy, 101, i64::MAX)
            .await
            .unwrap()
            .snapshots
            .len(),
        1
    );
    let exported = store.exported_federations(101).await.unwrap();
    router.shutdown().await.unwrap();
    exported
}

/// Asserts that exactly `stage` counted one collection failure.
fn assert_collection_failures(poller: &MetricsPoller, stage: Option<&str>) {
    let mut rendered = String::new();
    poller.observability().render(&mut rendered, 0).unwrap();
    for label in ["connect", "list", "scrape", "deadline", "saturated"] {
        let count = u64::from(stage == Some(label));
        let line = format!(
            "cloud_fman_telemetry_metrics_collection_failures_total{{stage=\"{label}\"}} {count} 0"
        );
        assert!(rendered.contains(&line), "{line} missing from\n{rendered}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn admission_expiry_counts_one_deadline_failure_and_no_rejection() {
    // The policy fails with the same opaque error when its cooperative
    // deadline expires. A real end-to-end race between the scrape and the
    // admission deadline would be timing-dependent, so this exercises the
    // admission-error branch with a budget that has and has not run out.
    let directory = tempfile::tempdir().unwrap();
    let (store, _, _) = registered_test_store(&directory).await;
    let poller = test_poller(store).await;
    let rendered = |poller: &MetricsPoller| {
        let mut output = String::new();
        poller.observability().render(&mut output, 0).unwrap();
        output
    };

    let expired = tokio::time::Instant::now();
    let mut failures = FailureRecorder::new(&poller.observability, expired);
    assert_eq!(
        poller.admission_failed(&mut failures, expired),
        AdmissionFailure::BudgetExhausted
    );
    assert_collection_failures(&poller, Some("deadline"));
    assert!(
        rendered(&poller)
            .contains("cloud_fman_telemetry_metrics_admission_total{event=\"rejected\"} 0 0")
    );

    let open = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut failures = FailureRecorder::new(&poller.observability, open);
    assert_eq!(
        poller.admission_failed(&mut failures, open),
        AdmissionFailure::Rejected
    );
    assert_collection_failures(&poller, Some("deadline"));
    assert!(
        rendered(&poller)
            .contains("cloud_fman_telemetry_metrics_admission_total{event=\"rejected\"} 1 0")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_target_counts_one_connect_failure() {
    let directory = tempfile::tempdir().unwrap();
    // The registered target's endpoint id does not parse, so no dial starts.
    let (store, _, now) = registered_test_store(&directory).await;
    let poller = test_poller(store.clone()).await;
    let scheduled = store.due_metric_targets(now).await.unwrap().remove(0);
    assert!(
        store
            .reserve_metric_attempt(&scheduled, now, 1800)
            .await
            .unwrap()
    );
    let target = store
        .begin_collection_work(&scheduled, now)
        .await
        .unwrap()
        .unwrap();
    let commit = poller
        .collect_target(
            &target,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await;
    assert!(commit.snapshots.is_empty());
    assert_collection_failures(&poller, Some("connect"));
}

#[test]
fn hostile_target_deadlines_leave_every_due_target_a_slot_within_cadence() {
    for targets in [1_usize, 4, 5, 100, 4096] {
        let concurrency = 4_usize;
        let cadence = Duration::from_secs(900);
        let waves = targets.div_ceil(concurrency);
        let budget = fair_target_budget(cadence, concurrency, targets);
        assert!(budget <= MAX_TARGET_BUDGET);
        assert!(budget * u32::try_from(waves).unwrap() <= cadence);
    }
}

#[test]
fn wake_uses_the_durable_deadline_after_a_long_cycle() {
    let cadence = Duration::from_secs(900);
    assert_eq!(wake_delay(1_000, Some(1_000), cadence), Duration::ZERO);
    assert_eq!(
        wake_delay(1_000, Some(1_450), cadence),
        Duration::from_secs(450)
    );
    assert_eq!(wake_delay(1_000, None, cadence), cadence);
}

fn durability_hook() -> std::sync::Arc<crate::store::TestCommitHook> {
    std::sync::Arc::new(crate::store::TestCommitHook {
        entered_once: std::sync::atomic::AtomicBool::new(false),
        entered: std::sync::Barrier::new(2),
        release: std::sync::Barrier::new(2),
    })
}

async fn registered_test_store(
    directory: &tempfile::TempDir,
) -> (Store, crate::auth::VerifiedHttpAuth, i64) {
    let store = Store::open(
        &secure_state_path(directory),
        "test-profile",
        crate::cipher::SecretCipher::new(&[3; 32]),
        "test-key".to_owned(),
        3600,
        32,
    )
    .await
    .unwrap();
    let now = unix_seconds().unwrap();
    let auth = crate::auth::VerifiedHttpAuth {
        signer: "11".repeat(32),
        event_id: "metrics-drain".into(),
        created_at: now,
    };
    store.reserve_auth(&auth, now).await.unwrap();
    store
        .admit(
            &auth,
            crate::store::TargetMaterial {
                mg_pubkey: &auth.signer,
                mg_name: "calm-tern",
                endpoint_id: "not-an-endpoint",
                capability: &[7; 32],
                generation: 1,
            },
            now,
        )
        .await
        .unwrap();
    (store, auth, now)
}

async fn test_poller(store: Store) -> MetricsPoller {
    let endpoint = Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    MetricsPoller::new(
        store,
        endpoint,
        std::num::NonZeroUsize::new(1).unwrap(),
        Duration::from_secs(1800),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_drains_reservation_commit_before_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _, now) = registered_test_store(&directory).await;
    let hook = durability_hook();
    let poller = test_poller(store.with_metric_reservation_hook(hook.clone())).await;
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(poller.run(receiver));
    let entered = hook.clone();
    tokio::task::spawn_blocking(move || entered.entered.wait())
        .await
        .unwrap();
    shutdown.send_replace(true);
    assert!(!task.is_finished());
    let release = hook.clone();
    tokio::task::spawn_blocking(move || release.release.wait())
        .await
        .unwrap();
    task.await.unwrap().unwrap();

    let reopened = Store::open(
        &secure_state_path(&directory),
        "test-profile",
        crate::cipher::SecretCipher::new(&[3; 32]),
        "test-key".to_owned(),
        3600,
        32,
    )
    .await
    .unwrap();
    let next_due = reopened.next_metric_due_at(now).await.unwrap().unwrap();
    assert!((now + 1800..=now + 1802).contains(&next_due));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_drains_snapshot_commit_before_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _, now) = registered_test_store(&directory).await;
    let hook = durability_hook();
    let initial_revision = store.metric_exposition_version(now).await.unwrap().revision;
    let poller = test_poller(store.with_metric_commit_hook(hook.clone())).await;
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(poller.run(receiver));
    let entered = hook.clone();
    tokio::task::spawn_blocking(move || entered.entered.wait())
        .await
        .unwrap();
    shutdown.send_replace(true);
    assert!(!task.is_finished());
    let release = hook.clone();
    tokio::task::spawn_blocking(move || release.release.wait())
        .await
        .unwrap();
    task.await.unwrap().unwrap();

    let reopened = Store::open(
        &secure_state_path(&directory),
        "test-profile",
        crate::cipher::SecretCipher::new(&[3; 32]),
        "test-key".to_owned(),
        3600,
        32,
    )
    .await
    .unwrap();
    assert!(
        reopened
            .metric_exposition_version(now)
            .await
            .unwrap()
            .revision
            > initial_revision
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fatal_sibling_does_not_cancel_snapshot_commit() {
    let directory = tempfile::tempdir().unwrap();
    let (store, auth, now) = registered_test_store(&directory).await;
    let second_auth = crate::auth::VerifiedHttpAuth {
        event_id: "metrics-drain-second".into(),
        ..auth
    };
    store.reserve_auth(&second_auth, now).await.unwrap();
    store
        .admit(
            &second_auth,
            crate::store::TargetMaterial {
                mg_pubkey: "22",
                mg_name: "other-display",
                endpoint_id: "also-not-an-endpoint",
                capability: &[8; 32],
                generation: 1,
            },
            now,
        )
        .await
        .unwrap();
    let initial_revision = store.metric_exposition_version(now).await.unwrap().revision;
    let hook = durability_hook();
    let store = store
        .with_metric_commit_hook(hook.clone())
        .with_metric_reservation_failure_after(1);
    let endpoint = Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let poller = MetricsPoller::new(
        store,
        endpoint,
        std::num::NonZeroUsize::new(2).unwrap(),
        Duration::from_secs(1800),
    );
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(poller.run(receiver));
    let entered = hook.clone();
    tokio::task::spawn_blocking(move || entered.entered.wait())
        .await
        .unwrap();
    shutdown.send_replace(true);
    assert!(
        !task.is_finished(),
        "fatal sibling must join the active commit"
    );
    let release = hook.clone();
    tokio::task::spawn_blocking(move || release.release.wait())
        .await
        .unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(MetricsPollError::ReserveAttempt)
    ));

    let reopened = Store::open(
        &secure_state_path(&directory),
        "test-profile",
        crate::cipher::SecretCipher::new(&[3; 32]),
        "test-key".to_owned(),
        3600,
        32,
    )
    .await
    .unwrap();
    assert!(
        reopened
            .metric_exposition_version(now)
            .await
            .unwrap()
            .revision
            > initial_revision
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fatal_sibling_does_not_cancel_attempt_reservation() {
    let directory = tempfile::tempdir().unwrap();
    let (store, auth, now) = registered_test_store(&directory).await;
    let second_auth = crate::auth::VerifiedHttpAuth {
        event_id: "metrics-reservation-second".into(),
        ..auth
    };
    store.reserve_auth(&second_auth, now).await.unwrap();
    store
        .admit(
            &second_auth,
            crate::store::TargetMaterial {
                mg_pubkey: "22",
                mg_name: "other-display",
                endpoint_id: "also-not-an-endpoint",
                capability: &[8; 32],
                generation: 1,
            },
            now,
        )
        .await
        .unwrap();
    let hook = durability_hook();
    let store = store
        .with_metric_reservation_hook(hook.clone())
        .with_metric_reservation_failure_after(1);
    let endpoint = Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let poller = MetricsPoller::new(
        store,
        endpoint,
        std::num::NonZeroUsize::new(2).unwrap(),
        Duration::from_secs(1800),
    );
    let (shutdown, receiver) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(poller.run(receiver));
    let entered = hook.clone();
    tokio::task::spawn_blocking(move || entered.entered.wait())
        .await
        .unwrap();
    shutdown.send_replace(true);
    assert!(
        !task.is_finished(),
        "fatal sibling must join the active reservation"
    );
    let release = hook.clone();
    tokio::task::spawn_blocking(move || release.release.wait())
        .await
        .unwrap();
    assert!(matches!(
        task.await.unwrap(),
        Err(MetricsPollError::ReserveAttempt)
    ));

    let reopened = Store::open(
        &secure_state_path(&directory),
        "test-profile",
        crate::cipher::SecretCipher::new(&[3; 32]),
        "test-key".to_owned(),
        3600,
        32,
    )
    .await
    .unwrap();
    assert_eq!(reopened.due_metric_targets(now).await.unwrap().len(), 1);
    assert_eq!(
        reopened
            .due_metric_targets(crate::journal_types::unix_seconds().unwrap() + 1802)
            .await
            .unwrap()
            .len(),
        2
    );
}
