//! Bounded authenticated Iroh sessions for typed safe-journal RPCs.

use std::{str::FromStr as _, time::Duration};

use async_trait::async_trait;
use fedi_decentralized_service_manifold_guardian::{
    FetchSafeEventJournalRequest, FetchSafeEventJournalResponse, GUARDIAN_TELEMETRY_ALPN,
    GuardianTelemetryApi as _, GuardianTelemetryApiClient, ListSafeEventJournalsRequest,
    ListSafeEventJournalsResponse, MAX_SAFE_EVENT_BATCH_BYTES, SafeEventJournal,
    SafeEventJournalIncarnation, SafeEventJournalInfo, TelemetryCapability, TelemetryResult,
};
use fedi_iroh_rpc::{
    RpcClient, RpcError,
    iroh::{Endpoint, EndpointAddr, EndpointId},
};

use serde::Deserialize;

use crate::{journal_poller::PollError, journal_target::WorkTarget, store::JournalStreamState};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RPC_REQUEST_BYTES: usize = 8 * 1024;
const MAX_RPC_OVERHEAD_BYTES: usize = 64 * 1024;
/// The verb an MG released before it answers as unknown.
const LIST_SAFE_EVENT_JOURNALS_V2: &str = "list_safe_event_journals_v2";

#[async_trait]
pub(crate) trait JournalSource: Send + Sync {
    async fn connect(&self, target: &WorkTarget) -> Result<Box<dyn JournalSession>, PollError>;
}

#[async_trait]
pub(crate) trait JournalSession: Send {
    async fn list(&mut self) -> Result<ListSafeEventJournalsResponse, PollError>;
    async fn fetch(
        &mut self,
        stream: &JournalStreamState,
    ) -> Result<FetchSafeEventJournalResponse, PollError>;
}

pub(crate) struct IrohJournalSource {
    endpoint: Endpoint,
    address_override: Option<EndpointAddr>,
}

impl IrohJournalSource {
    pub(crate) fn with_optional_address(
        endpoint: Endpoint,
        address_override: Option<EndpointAddr>,
    ) -> Self {
        Self {
            endpoint,
            address_override,
        }
    }

    #[cfg(test)]
    fn with_address(endpoint: Endpoint, address: EndpointAddr) -> Self {
        Self {
            endpoint,
            address_override: Some(address),
        }
    }
}

struct IrohJournalSession {
    client: GuardianTelemetryApiClient,
    /// Lists with v2 by hand, to decode each journal kind on its own.
    rpc: RpcClient,
    capability: TelemetryCapability,
}

/// A `list_safe_event_journals_v2` answer, decoded so that an entry whose
/// journal this collector cannot decode, such as a kind added later, is left
/// out instead of failing the whole listing. Only a known kind that fails to
/// decode is logged.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListedJournals {
    journals: Vec<ListedJournal>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListedJournal {
    journal: ListedJournalKind,
    incarnation: SafeEventJournalIncarnation,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ListedJournalKind {
    Known(SafeEventJournal),
    /// A kind this collector knows whose fields do not decode: a bug on one
    /// side, not a later kind.
    Malformed(KnownJournalKind),
    Unknown(serde::de::IgnoredAny),
}

/// The kind tags of [`SafeEventJournal`], whatever the entry's other fields.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum KnownJournalKind {
    #[serde(rename = "fman")]
    Mg {},
    Seat {},
    SeatsHost {},
}

impl From<ListedJournals> for ListSafeEventJournalsResponse {
    fn from(listed: ListedJournals) -> Self {
        Self {
            journals: listed
                .journals
                .into_iter()
                .filter_map(|listed| match listed.journal {
                    ListedJournalKind::Known(journal) => Some(SafeEventJournalInfo {
                        journal,
                        incarnation: listed.incarnation,
                    }),
                    ListedJournalKind::Malformed(_) => {
                        tracing::warn!("safe-journal listing has a malformed entry of a known kind; leaving it out");
                        None
                    }
                    ListedJournalKind::Unknown(_) => None,
                })
                .collect(),
        }
    }
}

#[async_trait]
impl JournalSource for IrohJournalSource {
    async fn connect(&self, target: &WorkTarget) -> Result<Box<dyn JournalSession>, PollError> {
        let endpoint_id =
            EndpointId::from_str(target.endpoint_id()).map_err(|_| PollError::Transient)?;
        let address = self
            .address_override
            .clone()
            .filter(|address| address.id == endpoint_id)
            .unwrap_or_else(|| EndpointAddr::new(endpoint_id));
        let connection = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.endpoint.connect(address, GUARDIAN_TELEMETRY_ALPN),
        )
        .await
        .map_err(|_| PollError::Transient)?
        .map_err(|_| PollError::Transient)?;
        let rpc = RpcClient::with_limits(
            connection,
            MAX_RPC_REQUEST_BYTES,
            MAX_SAFE_EVENT_BATCH_BYTES + MAX_RPC_OVERHEAD_BYTES,
        );
        Ok(Box::new(IrohJournalSession {
            client: GuardianTelemetryApiClient::from_rpc_client(rpc.clone()),
            rpc,
            capability: target.capability().clone(),
        }))
    }
}

#[async_trait]
impl JournalSession for IrohJournalSession {
    async fn list(&mut self) -> Result<ListSafeEventJournalsResponse, PollError> {
        let request = ListSafeEventJournalsRequest {
            capability: self.capability.clone(),
        };
        let listed = tokio::time::timeout(
            RPC_TIMEOUT,
            self.rpc.call::<_, TelemetryResult<ListedJournals>>(
                LIST_SAFE_EVENT_JOURNALS_V2,
                request.clone(),
            ),
        )
        .await
        .map_err(|_| PollError::Transient)?;
        match listed {
            Ok(listing) => listing
                .map(ListSafeEventJournalsResponse::from)
                .map_err(|_| PollError::Transient),
            // An MG released before v2 lists every journal it has with v1.
            Err(RpcError::UnknownMethod(method)) if method == LIST_SAFE_EVENT_JOURNALS_V2 => {
                tokio::time::timeout(RPC_TIMEOUT, self.client.list_safe_event_journals(request))
                    .await
                    .map_err(|_| PollError::Transient)?
                    .map_err(|_| PollError::Transient)
            }
            Err(_) => Err(PollError::Transient),
        }
    }

    async fn fetch(
        &mut self,
        stream: &JournalStreamState,
    ) -> Result<FetchSafeEventJournalResponse, PollError> {
        tokio::time::timeout(
            RPC_TIMEOUT,
            self.client
                .fetch_safe_event_journal(FetchSafeEventJournalRequest {
                    capability: self.capability.clone(),
                    journal: stream.journal.clone(),
                    incarnation: stream.incarnation.clone(),
                    cursor: stream.cursor.clone(),
                }),
        )
        .await
        .map_err(|_| PollError::Transient)?
        .map_err(|_| PollError::Transient)
    }
}

#[cfg(test)]
#[path = "iroh_journal_source_tests.rs"]
mod tests;
