//! Production Iroh safe-journal wire tests.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use fedi_decentralized_service_manifold_guardian::{
    FetchSafeEventJournalRequest, FetchSafeEventJournalResponse, GuardianMetricsResponse,
    GuardianTelemetryApi, GuardianTelemetryApiServer, ListGuardianTelemetrySeatsRequest,
    ListGuardianTelemetrySeatsResponse, ListSafeEventJournalsRequest,
    ListSafeEventJournalsResponse, SafeEventCursor, SafeEventJournal, SafeEventJournalIncarnation,
    SafeEventJournalInfo, ScrapeGuardianMetricsRequest, TelemetryCapability, TelemetryResult,
};
use fedi_iroh_rpc::{
    IrohProtocol,
    iroh::{Endpoint, RelayMode, endpoint::presets, protocol::Router},
};

use super::*;
use crate::{
    journal_target::WorkTarget, journal_types::JournalStreamId, store::JournalStreamState,
};

#[derive(Clone)]
struct TestService {
    incarnation: SafeEventJournalIncarnation,
    requests: Arc<Mutex<Vec<FetchSafeEventJournalRequest>>>,
    oversized: Arc<AtomicBool>,
}

impl GuardianTelemetryApi for TestService {
    async fn list_guardian_telemetry_seats(
        &self,
        _: ListGuardianTelemetrySeatsRequest,
    ) -> TelemetryResult<ListGuardianTelemetrySeatsResponse> {
        Ok(ListGuardianTelemetrySeatsResponse { seats: Vec::new() })
    }

    async fn scrape_guardian_metrics(
        &self,
        _: ScrapeGuardianMetricsRequest,
    ) -> TelemetryResult<GuardianMetricsResponse> {
        Ok(GuardianMetricsResponse {
            status_code: 200,
            content_type: None,
            content_encoding: None,
            body: Vec::new(),
        })
    }

    async fn list_safe_event_journals(
        &self,
        request: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse> {
        assert_eq!(request.capability.as_bytes(), &[7; 32]);
        Ok(ListSafeEventJournalsResponse {
            journals: vec![SafeEventJournalInfo {
                journal: SafeEventJournal::Mg,
                incarnation: self.incarnation.clone(),
            }],
        })
    }

    async fn list_safe_event_journals_v2(
        &self,
        request: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse> {
        let mut listing = self.list_safe_event_journals(request).await?;
        listing.journals.push(SafeEventJournalInfo {
            journal: SafeEventJournal::SeatsHost,
            incarnation: self.incarnation.clone(),
        });
        Ok(listing)
    }

    async fn fetch_safe_event_journal(
        &self,
        request: FetchSafeEventJournalRequest,
    ) -> TelemetryResult<FetchSafeEventJournalResponse> {
        assert_eq!(request.capability.as_bytes(), &[7; 32]);
        self.requests.lock().unwrap().push(request.clone());
        Ok(FetchSafeEventJournalResponse::Current {
            incarnation: self.incarnation.clone(),
            jsonl: if self.oversized.load(Ordering::SeqCst) {
                vec![b'x'; 2 * 1024 * 1024]
            } else {
                b"{\"fields\":{\"safe_to_share\":true}}\n".to_vec()
            },
            next_cursor: Some(SafeEventCursor {
                incarnation: self.incarnation.clone(),
                segment: 4,
                offset: 9,
            }),
            continuity_gap: false,
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn production_alpn_client_sends_expected_incarnation_cursor_and_capability() {
    let incarnation: SafeEventJournalIncarnation =
        "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let oversized = Arc::new(AtomicBool::new(false));
    let server_endpoint = Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let router = Router::builder(server_endpoint)
        .accept(
            GUARDIAN_TELEMETRY_ALPN,
            IrohProtocol::new(GuardianTelemetryApiServer::new(TestService {
                incarnation: incarnation.clone(),
                requests: requests.clone(),
                oversized: oversized.clone(),
            })),
        )
        .spawn();
    let client_endpoint = Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let source = IrohJournalSource::with_address(client_endpoint, router.endpoint().addr());
    let target = WorkTarget::new(
        "aa".repeat(16),
        1,
        router.endpoint().id().to_string(),
        TelemetryCapability::from_bytes([7; 32]),
        "11".repeat(32),
        "calm-tern".into(),
    );
    let cursor = SafeEventCursor {
        incarnation: incarnation.clone(),
        segment: 3,
        offset: 8,
    };
    let state = JournalStreamState {
        stream_id: JournalStreamId::parse("bb".repeat(16)).unwrap(),
        journal: SafeEventJournal::Mg,
        incarnation: incarnation.clone(),
        cursor: Some(cursor.clone()),
        observed_generation: 0,
    };

    let mut session = source.connect(&target).await.unwrap();
    let listed: Vec<_> = session
        .list()
        .await
        .unwrap()
        .journals
        .into_iter()
        .map(|info| info.journal)
        .collect();
    assert_eq!(
        listed,
        [SafeEventJournal::Mg, SafeEventJournal::SeatsHost],
        "a current MG lists every journal with v2"
    );
    assert!(matches!(
        session.fetch(&state).await.unwrap(),
        FetchSafeEventJournalResponse::Current { .. }
    ));
    let request = requests.lock().unwrap().pop().unwrap();
    assert_eq!(request.incarnation, incarnation);
    assert_eq!(request.cursor, Some(cursor));
    assert_eq!(request.journal, SafeEventJournal::Mg);
    oversized.store(true, Ordering::SeqCst);
    assert!(matches!(
        session.fetch(&state).await,
        Err(PollError::Transient)
    ));
    router.shutdown().await.unwrap();
}

/// The telemetry service as released before `list_safe_event_journals_v2`.
#[fedi_iroh_rpc::service]
trait ReleasedGuardianTelemetryApi {
    async fn list_safe_event_journals(
        &self,
        request: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse>;
}

#[derive(Clone)]
struct ReleasedTelemetry(SafeEventJournalIncarnation);

impl ReleasedGuardianTelemetryApi for ReleasedTelemetry {
    async fn list_safe_event_journals(
        &self,
        _: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<ListSafeEventJournalsResponse> {
        Ok(ListSafeEventJournalsResponse {
            journals: vec![SafeEventJournalInfo {
                journal: SafeEventJournal::Mg,
                incarnation: self.0.clone(),
            }],
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_a_released_mg_with_v1() {
    let incarnation: SafeEventJournalIncarnation =
        "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap();
    let bind = || async {
        Endpoint::builder(presets::N0)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap()
    };
    let router = Router::builder(bind().await)
        .accept(
            GUARDIAN_TELEMETRY_ALPN,
            IrohProtocol::new(ReleasedGuardianTelemetryApiServer::new(ReleasedTelemetry(
                incarnation,
            ))),
        )
        .spawn();
    let source = IrohJournalSource::with_address(bind().await, router.endpoint().addr());
    let target = WorkTarget::new(
        "aa".repeat(16),
        1,
        router.endpoint().id().to_string(),
        TelemetryCapability::from_bytes([7; 32]),
        "11".repeat(32),
        "calm-tern".into(),
    );

    let mut session = source.connect(&target).await.unwrap();
    let listing = session.list().await.unwrap();
    assert_eq!(listing.journals.len(), 1);
    assert_eq!(listing.journals[0].journal, SafeEventJournal::Mg);
    router.shutdown().await.unwrap();
}

/// A journal list from a later MG that lists a kind this collector does not
/// know between two it does.
#[derive(serde::Deserialize, serde::Serialize)]
struct FutureListing {
    journals: Vec<FutureJournalInfo>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct FutureJournalInfo {
    journal: FutureJournal,
    incarnation: SafeEventJournalIncarnation,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FutureJournal {
    #[serde(rename = "fman")]
    Mg,
    LaterKind {
        shard: u32,
    },
    SeatsHost,
}

#[fedi_iroh_rpc::service]
trait FutureGuardianTelemetryApi {
    async fn list_safe_event_journals_v2(
        &self,
        request: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<FutureListing>;
}

#[derive(Clone)]
struct FutureTelemetry(SafeEventJournalIncarnation);

impl FutureGuardianTelemetryApi for FutureTelemetry {
    async fn list_safe_event_journals_v2(
        &self,
        _: ListSafeEventJournalsRequest,
    ) -> TelemetryResult<FutureListing> {
        let info = |journal| FutureJournalInfo {
            journal,
            incarnation: self.0.clone(),
        };
        Ok(FutureListing {
            journals: vec![
                info(FutureJournal::Mg),
                info(FutureJournal::LaterKind { shard: 2 }),
                info(FutureJournal::SeatsHost),
            ],
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn leaves_out_a_journal_kind_it_does_not_know() {
    let incarnation: SafeEventJournalIncarnation =
        "018f22d0-4e5f-7abc-8def-0123456789ab".parse().unwrap();
    let bind = || async {
        Endpoint::builder(presets::N0)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap()
    };
    let router = Router::builder(bind().await)
        .accept(
            GUARDIAN_TELEMETRY_ALPN,
            IrohProtocol::new(FutureGuardianTelemetryApiServer::new(FutureTelemetry(
                incarnation,
            ))),
        )
        .spawn();
    let source = IrohJournalSource::with_address(bind().await, router.endpoint().addr());
    let target = WorkTarget::new(
        "aa".repeat(16),
        1,
        router.endpoint().id().to_string(),
        TelemetryCapability::from_bytes([7; 32]),
        "11".repeat(32),
        "calm-tern".into(),
    );

    let mut session = source.connect(&target).await.unwrap();
    let listed: Vec<_> = session
        .list()
        .await
        .unwrap()
        .journals
        .into_iter()
        .map(|info| info.journal)
        .collect();
    assert_eq!(listed, [SafeEventJournal::Mg, SafeEventJournal::SeatsHost]);
    router.shutdown().await.unwrap();
}

#[test]
fn tells_a_malformed_known_journal_from_a_later_kind() {
    let kind = |value| serde_json::from_value::<ListedJournalKind>(value).unwrap();
    assert!(matches!(
        kind(serde_json::json!({ "kind": "seats_host" })),
        ListedJournalKind::Known(SafeEventJournal::SeatsHost)
    ));
    assert!(matches!(
        kind(serde_json::json!({ "kind": "seat", "seat_id": 5 })),
        ListedJournalKind::Malformed(KnownJournalKind::Seat {})
    ));
    // A field added to a known kind does not make it malformed.
    assert!(matches!(
        kind(serde_json::json!({ "kind": "fman", "extra": true })),
        ListedJournalKind::Known(SafeEventJournal::Mg)
    ));
    assert!(matches!(
        kind(serde_json::json!({ "kind": "later_kind", "shard": 2 })),
        ListedJournalKind::Unknown(_)
    ));
}
