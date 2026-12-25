//! Operator admin surface: JSON-lines over a unix socket in the data root.
//!
//! One request object per connection, one `Result<Value, AdminError>` response
//! line back. Local-only by construction: the socket lives in the fleet data
//! root with owner-only permissions, and the daemon's exclusive data-root
//! flock already guarantees a single server. No additional authentication —
//! whoever can read the data root owns the fleet anyway (it holds the root
//! mnemonic's database).
//!
//! `ShowMnemonic` returns the root mnemonic phrase in the response line;
//! `OnboardFromBackup` carries a phrase the other way. Both are written to,
//! or read from, the connected operator only, and never logged.
//!
//! The socket is bound once and samples the shared operator phase for each
//! connection. Before there is a fleet, onboarding answers the two setup verbs;
//! once the fleet opens, the same listener uses the complete dispatcher.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use fedi_decentralized_domain::MgVersion;
use fedi_decentralized_service_manifold_guardian::{
    FederationId, FederationName, MgName, MonthlyDataBudget, Plan, SeatHealth, SeatId,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::directory::{DirectoryPresence, GoingSeatPrice, OnboardingStatus};
use crate::facts::CompletionCallbackStatus;
use crate::fleet::{Fleet, PaymentFederationStatus};
use crate::guardian_fee::{
    Collected, CollectionFailurePhase, FederationFeeStatus, FeePolicy, Remittance,
};
use crate::seat::{PaymentClaimStatus, SeatPhase, SeatReport, SeatSummary};
use crate::seat_readiness::ReadinessReport;
use crate::wallet::Msats;

/// The admin socket lives beside the database, under the same directory
/// permissions that protect the root mnemonic.
pub fn socket_path(data_root: &Path) -> PathBuf {
    data_root.join("admin.sock")
}

/// Operator verbs. The CLI (`fman-cli --data-dir ...`) is a thin mapping
/// onto these.
#[derive(serde::Serialize, serde::Deserialize, ts_rs::TS)]
pub enum AdminRequest {
    /// The current offer.
    ShowPlans,
    /// Replace the offer: the price seats are sold at, or none to stop
    /// selling. There is one plan to offer, so the price is the whole offer.
    SetPrice {
        #[ts(type = "number | null")]
        price_msats: Option<u64>,
    },
    /// Current durable admission ceiling.
    ShowCapacity,
    /// The latest new-seat readiness report, absent before the first run.
    ShowSeatReadiness,
    /// What other guardians currently ask for a seat, read only while this
    /// host has no badge.
    ShowGoingSeatPrice,
    /// Replace the operator's admission ceiling without moving it below
    /// active seats. `null` is automatic: the memory and policy limits decide.
    SetCapacity {
        #[ts(type = "number | null")]
        max_seats: Option<u32>,
    },
    /// Record the operator's answer about monthly data: `"unlimited"` when
    /// the host's internet has no monthly data cap, or the GB this guardian
    /// may use a month as a decimal string, such as `"500"`. Only a GB budget
    /// limits seats, and only new sales. `"not_set"` is refused: it is the
    /// state of an MG whose operator has not answered.
    SetDataBudget {
        #[ts(type = "\"not_set\" | \"unlimited\" | `${number}`")]
        monthly_data_budget: MonthlyDataBudget,
    },
    /// Payment federations with wallet health and balance: the accepted
    /// common setup-payment set plus wallet-only leftovers of removed
    /// members. Read-only — acceptance is the authenticated common set,
    /// not an operator choice.
    ListPaymentFederations,
    /// The one Lightning destination used by every revenue sweep.
    PayoutDestination,
    /// Replace or clear the global Lightning destination.
    SetPayoutDestination { destination: Option<String> },
    /// Pay one setup-payment wallet out: over Lightning through an
    /// automatically selected gateway, or as one bearer ecash token of the
    /// whole balance.
    SweepPaymentFees {
        #[ts(type = "FederationId")]
        federation_id: FederationId,
        /// Caller-generated idempotency identity.
        #[ts(type = "string")]
        request_id: crate::wallet::PayoutRequestId,
        /// Absent means Lightning.
        #[serde(default)]
        #[ts(optional, type = "\"lightning\" | \"ecash\"")]
        method: crate::wallet::PayoutRail,
    },
    /// Read one durable payout request and its exact native operation.
    PayoutStatus {
        #[ts(type = "string")]
        request_id: crate::wallet::PayoutRequestId,
    },
    /// Await one durable payout request's exact native operation.
    AwaitPayout {
        #[ts(type = "string")]
        request_id: crate::wallet::PayoutRequestId,
    },
    /// Payouts of both methods, newest first: the 20 newest, plus every older
    /// ecash payout still in progress. List items never carry an ecash token;
    /// `PayoutStatus` returns it.
    ListPayouts,
    /// Mark an ecash payout redeemed: sets `confirmed_at_ms` on its job. The
    /// daemon takes the operator's word for it; a cancel stays possible.
    ConfirmEcashPayout {
        #[ts(type = "string")]
        request_id: crate::wallet::PayoutRequestId,
    },
    /// Take an issued ecash payout back into the wallet it left. Answers
    /// `already_spent` when the token was redeemed first. Accepted after
    /// `ConfirmEcashPayout` too, for a token that never arrived.
    CancelEcashPayout {
        #[ts(type = "string")]
        request_id: crate::wallet::PayoutRequestId,
    },
    /// Every seat the fleet knows, including decommissioned ones.
    ListSeats,
    /// One seat's durable facts plus its live report.
    SeatStatus {
        #[ts(type = "SeatId")]
        seat_id: SeatId,
    },
    /// Terminal, idempotent operator decommission: stops the child and frees
    /// capacity while retaining the lifetime port allocation.
    DecommissionSeat {
        #[ts(type = "SeatId")]
        seat_id: SeatId,
    },
    /// The SeatGrants this MG issued (SPEC-seat-grant), oldest first, each
    /// with its state and, while unused, its shareable code. The list grants
    /// nothing; it starts empty after a restore.
    ListSeatGrants,
    /// Issue a SeatGrant: one free seat for whichever FA redeems its code.
    /// `label` is the operator's own, 1 to 32 characters or `null`, and is
    /// shown to the FA that redeems it.
    CreateSeatGrant {
        #[ts(type = "string | null")]
        label: Option<String>,
    },
    /// Revoke one unused SeatGrant, so its code is refused. Repeating it
    /// succeeds; a used grant is refused.
    RevokeSeatGrant {
        /// The grant's nonce, 64 lowercase hex characters.
        #[ts(type = "string")]
        grant_nonce: fedi_decentralized_service_manifold_guardian::SeatGrantNonce,
    },
    /// Rotate the MG-wide telemetry capability and immediately schedule a
    /// fresh verified registration without returning the bearer.
    ReenrollTelemetry,
    /// The operator's chat with Fedi support (SPEC-mg-support-chat).
    SupportChat,
    /// Send the operator's message to Fedi support.
    SendSupportMessage { body: String },
    /// Mark read the Fedi messages with these rumor ids.
    MarkSupportRead { ids: Vec<String> },
    /// Guardian-fee revenue for one seat's federation: the account payers
    /// remit to, current balances, and recent remittances with their
    /// breakdown.
    GuardianFees {
        #[ts(type = "SeatId")]
        seat_id: SeatId,
        #[ts(type = "number | null")]
        limit: Option<u64>,
    },
    /// Move everything remitted into one seat's guardian-fee account out of
    /// the pool. Locked deposits leave at the next cycle turnover, so this
    /// reports what it could take rather than promising an empty account.
    CollectGuardianFees {
        #[ts(type = "SeatId")]
        seat_id: SeatId,
    },
    /// Pay one seat's collected guardian-fee ecash out, by the same methods
    /// as `SweepPaymentFees`.
    SweepGuardianFees {
        #[ts(type = "SeatId")]
        seat_id: SeatId,
        /// Caller-generated idempotency identity.
        #[ts(type = "string")]
        request_id: crate::wallet::PayoutRequestId,
        /// Absent means Lightning.
        #[serde(default)]
        #[ts(optional, type = "\"lightning\" | \"ecash\"")]
        method: crate::wallet::PayoutRail,
    },
    /// The operator's linked Fedi app, the open link offer, and whether the
    /// guardian link is on here (SPEC-guardian-link).
    GuardianLink,
    /// Open a fresh ten-minute link offer for the dashboard's QR code,
    /// replacing any open one.
    CreateGuardianLinkOffer,
    /// Forget the linked phone and close any open offer.
    RevokeGuardianLink,
    /// Send a phone linked by an app that predates asking a notification now.
    /// Spends one of the gateway's hourly invocations. Fails for a phone that
    /// asks; kept for dashboards that predate asking.
    TestGuardianLinkNotification,
    /// Identity material the operator needs for onboarding (registry
    /// listing, holder authorization).
    Onboarding,
    /// Schedule one bounded relay fetch that verifies and durably retains any
    /// Holder authorizations addressed to this MG.
    RefreshHolderAuthorizations,
    /// Leave the Holder-authorization onboarding stage without an
    /// authorization, to run this MG without a badge. Its fleet opens but
    /// publishes no advertisement until a later `RefreshHolderAuthorizations`
    /// enrolls one.
    SkipHolderAuthorization,
    /// Finish first-run setup with the admission limit and initial price. This
    /// is accepted only after the Holder-authorization stage has been settled,
    /// by a retained authorization or an explicit skip.
    /// `max_seats` `null` is automatic. `monthly_data_budget` is the answer
    /// [`AdminRequest::SetDataBudget`] takes; setup does not finish without
    /// one.
    ConfigureInitialOffer {
        #[ts(type = "number | null")]
        max_seats: Option<u32>,
        #[ts(type = "number | null")]
        price_msats: Option<u64>,
        #[ts(type = "\"not_set\" | \"unlimited\" | `${number}`")]
        monthly_data_budget: MonthlyDataBudget,
    },
    /// The root mnemonic phrase, for the operator's backup. Returned to
    /// the connected operator only — never logged, never persisted
    /// anywhere but the identity database it came from.
    ShowMnemonic,
    /// Onboard this host as a Manifold Guardian that has never existed before:
    /// generate the root mnemonic and start with no seats.
    ///
    /// Answered by a daemon that has not been onboarded
    /// ([`crate::onboarding`]); a running fleet refuses it unless the caller
    /// said an already-onboarded host is an acceptable answer.
    OnboardAsNew {
        /// Whether "this host is already onboarded" is success rather than a
        /// refusal. Set by orchestrators whose want is *ensure onboarded* —
        /// they restart a daemon on a data root that may already have an
        /// identity, and the alternative is reading the refusal message,
        /// which makes a log line into a protocol.
        if_needed: bool,
    },
    /// Onboard this host as the recovery of an existing Manifold Guardian, from
    /// its root mnemonic (SPEC-nostr-backup-restore, *Restore is onboarding*).
    ///
    /// The other half of the same choice, and answered under the same
    /// condition: a Manifold Guardian is set up once.
    OnboardFromBackup {
        /// The phrase, read from the operator's own backup by the CLI. Never
        /// logged, and never written anywhere but the identity table.
        mnemonic: String,
        /// The operator's assertion that the guardians being restored are
        /// permanently offline. Two hosts running one guardian identity
        /// equivocate, and no state the daemon can observe answers this.
        acknowledge_original_host_is_gone: bool,
    },
}

/// The operator's chat with Fedi support, which the Nostr boundary owns
/// (SPEC-mg-support-chat). Dispatch forwards the support verbs to it
/// unchanged.
#[async_trait::async_trait]
pub trait SupportChat: Send + Sync {
    async fn answer(&self, request: AdminRequest) -> anyhow::Result<Value>;
}

/// Which operator vocabulary both listeners answer from right now.
#[derive(Clone)]
pub(crate) enum Phase {
    /// No identity yet: the two onboarding verbs, and `not_onboarded` for
    /// everything else.
    Onboarding(Arc<crate::onboarding::Onboarding>),
    /// The fleet is open, so the complete surface is served.
    Fleet {
        fleet: Arc<Fleet>,
        directory: tokio::sync::watch::Receiver<DirectoryPresence>,
        authorizations: Arc<dyn crate::directory::HolderAuthorizationRefresher>,
        support: Arc<dyn SupportChat>,
    },
}

/// The phase both operator transports answer from, switchable while they
/// serve. Nothing waits for the switch, so this is a plain shared cell, not a
/// channel.
#[derive(Clone)]
pub struct OperatorPhase(Arc<std::sync::Mutex<Phase>>);

impl OperatorPhase {
    /// Operator surfaces for a host with no identity yet.
    pub fn onboarding(onboarding: Arc<crate::onboarding::Onboarding>) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Phase::Onboarding(
            onboarding,
        ))))
    }

    /// Operator surfaces for a host whose fleet was already open at binding.
    pub fn fleet(
        fleet: Arc<Fleet>,
        directory: tokio::sync::watch::Receiver<DirectoryPresence>,
        authorizations: Arc<dyn crate::directory::HolderAuthorizationRefresher>,
        support: Arc<dyn SupportChat>,
    ) -> Self {
        Self(Arc::new(std::sync::Mutex::new(Phase::Fleet {
            fleet,
            directory,
            authorizations,
            support,
        })))
    }

    /// Switch every serving operator transport to the newly opened fleet.
    pub fn open_fleet(
        &self,
        fleet: Arc<Fleet>,
        directory: tokio::sync::watch::Receiver<DirectoryPresence>,
        authorizations: Arc<dyn crate::directory::HolderAuthorizationRefresher>,
        support: Arc<dyn SupportChat>,
    ) {
        *self.0.lock().expect("a phase writer panicked") = Phase::Fleet {
            fleet,
            directory,
            authorizations,
            support,
        };
    }

    /// Answer one operator request from the phase current when it arrived.
    /// This is the one dispatcher; both transports are adapters onto it.
    pub(crate) async fn answer(&self, request: AdminRequest) -> anyhow::Result<Value> {
        match self.sample() {
            Phase::Onboarding(onboarding) => onboarding.answer(request).await,
            Phase::Fleet {
                fleet,
                directory,
                authorizations,
                support,
            } => {
                dispatch(
                    &fleet,
                    &directory,
                    authorizations.as_ref(),
                    support.as_ref(),
                    request,
                )
                .await
            }
        }
    }

    /// Clone the cheap `Arc`-built phase out; the lock is never held across
    /// an await.
    fn sample(&self) -> Phase {
        self.0.lock().expect("a phase writer panicked").clone()
    }
}

/// Serve the admin socket until the daemon exits. Replaces a stale socket
/// file from a previous run — the data-root flock already proved no other
/// daemon is alive.
pub fn serve(phase: &OperatorPhase, path: &Path) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let listener = bind(path)?;
    let phase = phase.clone();
    Ok(tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let phase = phase.clone();
                    tokio::spawn(async move {
                        // Transport errors surface in the local CLI.
                        let _ = answer_one(stream, |request| async move {
                            Ok((phase.answer(request).await?, ()))
                        })
                        .await;
                    });
                }
                Err(err) => {
                    tracing::warn!(?err, "admin socket accept failed");
                    tracing::warn!(
                        safe_to_share = true,
                        stage = "admin_socket",
                        failure_kind = "accept_failed",
                        "admin socket accept failed"
                    );
                }
            }
        }
    }))
}

/// Bind the admin socket, owner-only.
///
/// The daemon's exclusive data-root flock is what guarantees a single server,
/// so a stale socket file from a previous run is removed rather than treated as
/// a conflict.
fn bind(path: &Path) -> anyhow::Result<UnixListener> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)
        .with_context(|| format!("bind admin socket {}", path.display()))?;
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .context("restrict admin socket to owner")?;
    Ok(listener)
}

/// Why a request failed: the operator's sentence, plus the discriminant a
/// program branches on.
///
/// `message` is unchanged and still the only thing the CLI prints. `kind`
/// exists because the browser setup wizard has to *choose* a recovery action —
/// retype the phrase, remove a seat directory, upgrade the build — and matching
/// prose to do it made rewording an error a breaking change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdminError {
    pub kind: AdminErrorKind,
    pub message: String,
}

/// The closed set of refusals a consumer may branch on.
///
/// `Other` is the honest default: a failure that has no distinct operator
/// action gets no discriminant, rather than a new one nobody handles. Adding a
/// variant here is a contract change — mirror it in
/// `operator-ui/packages/types/src/fleet.ts` and regenerate the fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminErrorKind {
    /// The request line did not deserialize as an `AdminRequest`.
    UnparsableRequest,
    /// This host has no identity yet, so the verb has no fleet to run
    /// against. The browser setup wizard opens on exactly this: it is how a
    /// consumer tells "not set up" from "not answering".
    NotOnboarded,
    /// A host is set up once, and this one already is.
    AlreadyOnboarded,
    /// The phrase offered to `OnboardFromBackup` is not a mnemonic.
    InvalidMnemonic,
    /// `OnboardFromBackup` was called without the operator's assertion that
    /// the original guardians are permanently offline.
    RestoreNotAcknowledged,
    /// The mnemonic published a backup document this build cannot read.
    UnreadableBackupDocument,
    /// A seat directory left by an interrupted restore blocks this one.
    SeatDirectoryExists,
    /// A formed seat's guardian archive is not on the relays.
    MissingGuardianArchive,
    /// Everything else.
    Other,
}

impl AdminError {
    /// Classify a failure on its way to the wire.
    ///
    /// The downcast reads the whole `anyhow` chain, so a `RestoreError` keeps
    /// its discriminant through the `?` that boxed it and through any context
    /// added above it.
    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        let kind = if error.is::<crate::onboarding::NotOnboarded>() {
            AdminErrorKind::NotOnboarded
        } else {
            error
                .downcast_ref::<crate::restore::RestoreError>()
                .map_or(AdminErrorKind::Other, crate::restore::RestoreError::kind)
        };
        Self {
            kind,
            message: format!("{error:#}"),
        }
    }

    fn unparsable(error: &serde_json::Error) -> Self {
        Self {
            kind: AdminErrorKind::UnparsableRequest,
            message: format!("unparsable admin request: {error}"),
        }
    }
}

/// The socket protocol, in one place: read one request object, answer one
/// `Result<Value, AdminError>` line, close.
///
/// `handle` returns the response value together with whatever the caller wants
/// out of a successful request — `()` for the running daemon, the chosen
/// identity for onboarding. It is returned only after the response line has
/// been written, so an operator always sees the answer before the daemon acts
/// on it. `Ok(None)` is a connection that closed without asking anything, and a
/// refused or unparsable request, both of which the caller may ignore.
pub(crate) async fn answer_one<T, F, Fut>(
    stream: UnixStream,
    handle: F,
) -> anyhow::Result<Option<T>>
where
    F: FnOnce(AdminRequest) -> Fut,
    Fut: Future<Output = anyhow::Result<(Value, T)>>,
{
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut request = None;
    while let Some(line) = lines.next_line().await? {
        if !line.trim().is_empty() {
            request = Some(line);
            break;
        }
    }
    let Some(line) = request else {
        return Ok(None);
    };
    let (response, answered): (Result<Value, AdminError>, Option<T>) =
        match serde_json::from_str(&line) {
            Ok(request) => match handle(request).await {
                Ok((value, answered)) => (Ok(value), Some(answered)),
                Err(err) => (Err(AdminError::from_error(&err)), None),
            },
            Err(err) => (Err(AdminError::unparsable(&err)), None),
        };
    let mut line = serde_json::to_string(&response)?;
    line.push('\n');
    write.write_all(line.as_bytes()).await?;
    Ok(answered)
}

/// Read what a verb asks for off the fleet, then hand the values to the
/// matching response shaper below.
///
/// The split is deliberate: every response body is produced by a named, pure
/// `*_json` function, so the committed contract fixtures
/// (`tests/support/contract_fixtures.rs`) are encoded by the same code the
/// daemon answers with rather than by a second description of it.
pub(crate) async fn dispatch(
    fleet: &Fleet,
    directory: &tokio::sync::watch::Receiver<DirectoryPresence>,
    authorizations: &dyn crate::directory::HolderAuthorizationRefresher,
    support: &dyn SupportChat,
    request: AdminRequest,
) -> anyhow::Result<Value> {
    match request {
        AdminRequest::ShowPlans => Ok(plans_json(fleet.offered_plans().await)),
        AdminRequest::SetPrice { price_msats } => {
            fleet.set_offered_price(price_msats.map(Msats)).await?;
            Ok(plans_json(fleet.offered_plans().await))
        }
        AdminRequest::ShowCapacity => Ok(capacity_json(&fleet.availability_snapshot().await)),
        AdminRequest::ShowSeatReadiness => Ok(seat_readiness_json(
            fleet.ready_for_new_seats().await,
            fleet.seat_readiness(),
        )),
        AdminRequest::ShowGoingSeatPrice => Ok(going_seat_price_json(
            directory.borrow().reported_going_seat_price(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs()),
        )),
        AdminRequest::SetCapacity { max_seats } => {
            fleet.set_max_seats(max_seats).await?;
            Ok(capacity_json(&fleet.availability_snapshot().await))
        }
        AdminRequest::SetDataBudget {
            monthly_data_budget,
        } => {
            fleet
                .set_monthly_data_budget(answered_data_budget(monthly_data_budget)?)
                .await?;
            Ok(capacity_json(&fleet.availability_snapshot().await))
        }
        AdminRequest::ListPaymentFederations => Ok(payment_federations_json(
            fleet.payment_federation_statuses().await,
        )),
        AdminRequest::PayoutDestination => {
            Ok(payout_destination_json(fleet.payout_destination().await?))
        }
        AdminRequest::SetPayoutDestination { destination } => {
            fleet.set_payout_destination(destination.as_deref()).await?;
            Ok(payout_destination_json(fleet.payout_destination().await?))
        }
        AdminRequest::SweepPaymentFees {
            federation_id,
            request_id,
            method,
        } => Ok(serde_json::to_value(
            fleet
                .payout_payment_fees(&federation_id, &request_id, method)
                .await?,
        )?),
        AdminRequest::PayoutStatus { request_id } => Ok(serde_json::to_value(
            fleet.payout_job_status(&request_id).await?,
        )?),
        AdminRequest::AwaitPayout { request_id } => Ok(serde_json::to_value(
            fleet.await_payout_job(&request_id).await?,
        )?),
        AdminRequest::ListPayouts => Ok(serde_json::to_value(fleet.list_payouts().await?)?),
        AdminRequest::ConfirmEcashPayout { request_id } => Ok(serde_json::to_value(
            fleet.confirm_ecash_payout(&request_id).await?,
        )?),
        AdminRequest::CancelEcashPayout { request_id } => Ok(serde_json::to_value(
            fleet.cancel_ecash_payout(&request_id).await?,
        )?),
        AdminRequest::ListSeats => Ok(seats_json(
            fleet.seat_summaries().await?,
            fleet.backup_scan(),
        )),
        AdminRequest::SeatStatus { seat_id } => {
            let Some((summary, report)) = fleet.admin_seat_status(&seat_id).await? else {
                anyhow::bail!("unknown seat");
            };
            Ok(seat_status_json(
                summary,
                report,
                read_seat_guardian_fee(fleet, &seat_id).await,
            ))
        }
        AdminRequest::DecommissionSeat { seat_id } => Ok(decommission_seat_json(
            fleet.decommission_seat(&seat_id).await?,
        )),
        AdminRequest::ListSeatGrants => Ok(seat_grants_json(fleet.seat_grants().await?)),
        AdminRequest::CreateSeatGrant { label } => {
            let label = label
                .map(fedi_decentralized_service_manifold_guardian::SeatGrantLabel::new)
                .transpose()?;
            Ok(seat_grant_json(fleet.create_seat_grant(label).await?))
        }
        AdminRequest::RevokeSeatGrant { grant_nonce } => Ok(seat_grant_json(
            fleet.revoke_seat_grant(&grant_nonce).await?,
        )),
        AdminRequest::ReenrollTelemetry => {
            fleet.reenroll_telemetry().await?;
            Ok(reenroll_telemetry_json())
        }
        request @ (AdminRequest::SupportChat
        | AdminRequest::SendSupportMessage { .. }
        | AdminRequest::MarkSupportRead { .. }) => support.answer(request).await,
        AdminRequest::GuardianFees { seat_id, limit } => {
            let status = fleet.guardian_fee_status(&seat_id).await?;
            // An unreadable metadata read is the policy's error to report; the
            // name is then unknown, which the dashboard shows as the id.
            let (federation_name, policy) = match fleet.guardian_fee_meta(&seat_id).await {
                Ok(meta) => (meta.federation_name, meta.policy),
                Err(error) => (None, Err(error)),
            };
            let remittances = fleet
                .guardian_fee_remittances(&seat_id, limit.unwrap_or(20))
                .await?;
            let wallet = fleet.guardian_fee_drain_status(&seat_id).await?;
            Ok(guardian_fees_json(
                &seat_id,
                &status,
                federation_name.as_ref(),
                fleet.guardian_fee_account(&seat_id)?,
                wallet,
                fleet.guardian_fee_total_remitted(&seat_id).await?.msats,
                policy,
                remittances,
            ))
        }
        AdminRequest::CollectGuardianFees { seat_id } => Ok(collect_guardian_fees_json(
            fleet.guardian_fee_collect(&seat_id).await?,
        )),
        AdminRequest::SweepGuardianFees {
            seat_id,
            request_id,
            method,
        } => Ok(serde_json::to_value(
            fleet
                .payout_guardian_fees(&seat_id, &request_id, method)
                .await?,
        )?),
        AdminRequest::GuardianLink => Ok(guardian_link_json(fleet.guardian_link_status().await?)),
        AdminRequest::CreateGuardianLinkOffer => {
            fleet.create_guardian_link_offer()?;
            Ok(guardian_link_json(fleet.guardian_link_status().await?))
        }
        AdminRequest::RevokeGuardianLink => {
            fleet.revoke_guardian_link().await?;
            Ok(guardian_link_json(fleet.guardian_link_status().await?))
        }
        AdminRequest::TestGuardianLinkNotification => Ok(guardian_link_test_json(
            fleet.test_guardian_link_notification().await?,
        )),
        AdminRequest::Onboarding => Ok(fleet_status_json(fleet, &directory.borrow())),
        AdminRequest::RefreshHolderAuthorizations => {
            authorizations.refresh().await?;
            Ok(fleet_status_json(fleet, &directory.borrow()))
        }
        AdminRequest::SkipHolderAuthorization | AdminRequest::ConfigureInitialOffer { .. } => {
            Err(crate::restore::RestoreError::AlreadyOnboarded.into())
        }
        AdminRequest::ShowMnemonic => Ok(mnemonic_json(&fleet.identity().phrase())),
        // Onboarding happened before this fleet existed, and happens once.
        AdminRequest::OnboardAsNew { if_needed: true } => Ok(onboarded_already_json()),
        // The same refusal the identity stage raises, so it reaches a
        // consumer as the same discriminant. Which phase answered is not an
        // operator action.
        AdminRequest::OnboardAsNew { .. } | AdminRequest::OnboardFromBackup { .. } => {
            Err(crate::restore::RestoreError::AlreadyOnboarded.into())
        }
    }
}

// The legacy Onboarding wire response also carries a running fleet's status;
// projecting it does not perform or resume the setup workflow.
fn fleet_status_json(fleet: &Fleet, directory: &DirectoryPresence) -> Value {
    onboarding_json(
        &fleet.identity().derive_service_pubkey().to_string(),
        directory,
        &env!("CARGO_PKG_VERSION")
            .parse::<MgVersion>()
            .expect("workspace package version is valid SemVer"),
        fleet.badgeless_mg(),
        fleet.security_update_due(),
    )
}

/// `ShowPlans` and `SetPrice` answer the same view, so a write needs no
/// follow-up read.
pub fn plans_json(plans: Vec<Plan>) -> Value {
    json!({ "plans": plans })
}

/// `max_seats` is the operator's limit, `null` when automatic. Admission
/// sells up to the lowest of it, the runtime limits, and `data_max_seats`:
/// the operator's `monthly_data_budget` in GB divided by the publication's
/// `seat_monthly_data_gb` (or its default), `null` without a GB budget.
/// `monthly_data_budget` is `"not_set"`, `"unlimited"` or the GB as a decimal
/// string. `cpu_max_seats` is `null` while the publication sets no per-seat
/// CPU budget, and `cpu_benchmark`, the measured CPU capacity, before the
/// first measurement. `disk_max_seats` is `null` while the data filesystem is
/// not measured. `unlock_max_seats` is the seats unlocked so far.
pub(crate) fn capacity_json(snapshot: &crate::fleet::AvailabilitySnapshot) -> Value {
    let limits = &snapshot.limits;
    json!({
        "max_seats": limits.max_seats,
        "memory_max_seats": limits.memory_max_seats,
        "policy_max_seats": limits.policy_max_seats,
        "cpu_max_seats": limits.cpu_max_seats,
        "cpu_benchmark": snapshot.cpu_capacity.as_ref().map(|cpu| json!({
            "cpu_count": cpu.cpu_count,
            "iterations_per_sec": cpu.iterations_per_sec,
            "single_core_iterations_per_sec": cpu.single_core_iterations_per_sec,
        })),
        "disk_max_seats": limits.disk_max_seats,
        "unlock_max_seats": limits.unlock_max_seats,
        "monthly_data_budget": limits.monthly_data_budget,
        "seat_monthly_data_gb": limits.policy_seat_monthly_data_gb,
        "data_max_seats": limits.data_max_seats(),
        "available_slots": snapshot.available_seats,
    })
}

/// The operator's answer to the monthly data question. `not_set` is not an
/// answer, so an operator cannot move back to it.
pub(crate) fn answered_data_budget(budget: MonthlyDataBudget) -> anyhow::Result<MonthlyDataBudget> {
    if budget == MonthlyDataBudget::NotSet {
        anyhow::bail!(
            "say whether this host's internet has a monthly data cap: `unlimited`, or the GB this guardian may use a month"
        );
    }
    Ok(budget)
}

pub fn seat_readiness_json(ready_for_new_seats: bool, report: Option<ReadinessReport>) -> Value {
    json!({ "ready_for_new_seats": ready_for_new_seats, "report": report })
}

/// The going seat price while its read stands, else `null`: none read yet,
/// fewer than three guardians, or a read too old to stand.
pub fn going_seat_price_json(price: Option<GoingSeatPrice>, now: u64) -> Value {
    let price = price.and_then(|price| price.current(now)).map(|price| {
        json!({
            "price_msats": price.price_msats,
            "guardians": price.guardians,
            "checked_at": price.checked_at,
        })
    });
    json!({ "going_seat_price": price })
}

pub fn payment_federations_json(statuses: Vec<PaymentFederationStatus>) -> Value {
    let federations: Vec<Value> = statuses.into_iter().map(payment_federation_json).collect();
    json!({ "federations": federations })
}

/// Wallet amounts retain their distinct economic meanings; in particular,
/// encumbered outgoing value is never added to available ecash.
fn payment_federation_json(status: PaymentFederationStatus) -> Value {
    json!({
        "federation_id": status.federation_id,
        "accepted": status.accepted,
        "receivable": status.receivable,
        "wallet": status.wallet,
    })
}

/// `GuardianLink`, `CreateGuardianLinkOffer`, and `RevokeGuardianLink` all
/// answer with the whole link status. Timestamps are Unix seconds; the offer
/// URI is the QR payload and carries the one-time secret, so the dashboard
/// shows it and never logs it.
pub fn guardian_link_json(status: crate::guardian_link::GuardianLinkStatus) -> Value {
    let link = status.link.map(|link| {
        let (state, reason) = match link.delivery {
            crate::db::GuardianLinkDelivery::Active => ("active", None),
            crate::db::GuardianLinkDelivery::Inactive => ("inactive", None),
            crate::db::GuardianLinkDelivery::Terminal(reason) => {
                ("terminal", Some(reason.as_str()))
            }
            crate::db::GuardianLinkDelivery::Pull => ("pull", None),
        };
        json!({
            "device_label": link.device_label,
            "linked_at": link.linked_at_ms / 1000,
            "last_notified_at": link.last_notified_at_ms.map(|at| at / 1000),
            "last_checked_at": link.last_checked_at_ms.map(|at| at / 1000),
            "notified_reasons": link.notified_reasons,
            "delivery": { "state": state, "reason": reason },
        })
    });
    let offer = status
        .offer
        .map(|offer| json!({ "uri": offer.uri, "expires_at": offer.expires_at }));
    json!({ "availability": status.availability.as_str(), "link": link, "offer": offer })
}

/// `TestGuardianLinkNotification` reports the one attempt it made.
pub fn guardian_link_test_json(outcome: crate::push_callback::CallbackAttemptOutcome) -> Value {
    let (outcome, reason) = match outcome {
        crate::push_callback::CallbackAttemptOutcome::Delivered => ("delivered", None),
        crate::push_callback::CallbackAttemptOutcome::Retryable(reason) => {
            ("retryable", Some(reason.as_str()))
        }
        crate::push_callback::CallbackAttemptOutcome::Terminal(reason) => {
            ("terminal", Some(reason.as_str()))
        }
    };
    json!({ "outcome": outcome, "reason": reason })
}

/// Both `PayoutDestination` and `SetPayoutDestination` answer with the stored
/// destination, or null for "no destination configured".
pub fn payout_destination_json(destination: Option<String>) -> Value {
    json!({ "destination": destination })
}

pub fn seats_json(
    summaries: Vec<SeatSummary>,
    backup_scan: Option<crate::backup_worker::BackupScanOutcome>,
) -> Value {
    let seats: Vec<Value> = summaries.into_iter().map(summary_json).collect();
    let backup_scan = backup_scan.map(|scan| {
        json!({
            "completed_at_ms": scan.completed_at_ms,
            "pending_seats": scan.pending_seats,
        })
    });
    json!({ "seats": seats, "backup_scan": backup_scan })
}

/// One seat's list entry, widened with the live report and the fee summary the
/// list deliberately omits.
pub fn seat_status_json(summary: SeatSummary, report: SeatReport, guardian_fee: Value) -> Value {
    let mut value = summary_json(summary);
    value["report"] = report_json(report);
    value["guardian_fee"] = guardian_fee;
    value
}

/// Decommissioning is idempotent, so the answer states both that the seat is
/// decommissioned and whether this call is what did it.
pub fn decommission_seat_json(newly_decommissioned: bool) -> Value {
    json!({ "decommissioned": true, "already_decommissioned": !newly_decommissioned })
}

/// `ListSeatGrants`: every issued grant, as [`seat_grant_json`] states it.
pub fn seat_grants_json(grants: Vec<crate::fleet::IssuedSeatGrant>) -> Value {
    json!({ "grants": grants.into_iter().map(seat_grant_json).collect::<Vec<_>>() })
}

/// One issued grant, the answer of `CreateSeatGrant` and `RevokeSeatGrant`
/// too. `issued_at` is the signed grant's, in Unix seconds. Only an unused
/// grant carries its code (`uri`): a used or revoked one has nothing left to
/// share.
pub fn seat_grant_json(grant: crate::fleet::IssuedSeatGrant) -> Value {
    use crate::fleet::IssuedSeatGrantStatus;
    let status = match grant.status {
        IssuedSeatGrantStatus::Unused { code } => {
            json!({ "state": "unused", "uri": code.to_uri() })
        }
        IssuedSeatGrantStatus::Used { seat_id } => json!({ "state": "used", "seat_id": seat_id }),
        IssuedSeatGrantStatus::Revoked => json!({ "state": "revoked" }),
    };
    json!({
        "grant_nonce": grant.grant.grant_nonce,
        "label": grant.grant.label,
        "issued_at": grant.grant.issued_at.0,
        "status": status,
    })
}

/// The rotated bearer is deliberately absent from the operator response.
pub fn reenroll_telemetry_json() -> Value {
    json!({ "telemetry_reenrollment": "scheduled" })
}

#[allow(clippy::too_many_arguments)] // one argument per response field group
pub fn guardian_fees_json(
    seat_id: &SeatId,
    status: &FederationFeeStatus,
    federation_name: Option<&FederationName>,
    remittance_account: String,
    wallet: crate::payout_wire::WalletDrainStatusWire,
    lifetime_remitted_msat: u64,
    policy: anyhow::Result<FeePolicy>,
    remittances: Vec<Remittance>,
) -> Value {
    let policy = match policy {
        Ok(policy) => {
            let (configured, send_ppm, recipients, our_share, fedi_min_fee_ppm) = match &policy {
                FeePolicy::Unset => (false, None, None, None, None),
                FeePolicy::Configured {
                    send_ppm,
                    recipients,
                    our_share,
                    fedi_min_fee_ppm,
                    ..
                } => (
                    true,
                    Some(*send_ppm),
                    Some(recipients),
                    *our_share,
                    *fedi_min_fee_ppm,
                ),
            };
            json!({
                "configured": configured,
                "send_ppm": send_ppm,
                "recipients": recipients,
                "share_matches_policy": policy.share_matches_policy(),
                "our_weight": our_share.map(|(ours, _)| ours),
                "total_weight": our_share.map(|(_, total)| total),
                "fedi_min_fee_ppm": fedi_min_fee_ppm,
            })
        }
        Err(error) => json!({ "policy_error": format!("{error:#}") }),
    };
    json!({
        "seat_id": seat_id,
        "federation_id": status.federation_id.to_string(),
        "federation_name": federation_name,
        "remittance_account": remittance_account,
        "collectable_msat": status.collectable().msats,
        "staged_msat": status.staged.msats,
        "locked_msat": status.locked.msats,
        "idle_msat": status.idle.msats,
        "wallet": wallet,
        "lifetime_remitted_msat": lifetime_remitted_msat,
        "policy": policy,
        "remittances": remittances.into_iter().map(remittance_json).collect::<Vec<_>>(),
    })
}

/// Locked deposits leave at the next cycle turnover, so a collection reports
/// what it could take rather than promising an empty account.
pub fn collect_guardian_fees_json(collected: Collected) -> Value {
    match collected {
        Collected::Complete {
            claimed,
            awaiting_cycle,
        } => json!({
            "claimed_msat": claimed.msats,
            "awaiting_cycle_msat": awaiting_cycle.msats,
        }),
        Collected::Incomplete {
            confirmed_claimed,
            observed_awaiting_cycle,
            failure,
        } => {
            let (phase, action) = match failure.phase {
                CollectionFailurePhase::IdleClaim => ("idle_claim", "idle-balance claim"),
                CollectionFailurePhase::Unlock => ("unlock", "unlock"),
                CollectionFailurePhase::BalanceRefresh => ("balance_refresh", "balance refresh"),
            };
            let message = if failure.operation_submitted {
                format!(
                    "guardian-fee {action} was submitted but did not complete; refresh status \
                     before retrying"
                )
            } else if failure.phase == CollectionFailurePhase::BalanceRefresh {
                "guardian-fee operations completed but the updated balance could not be read; \
                 refresh status before retrying"
                    .to_owned()
            } else {
                format!("guardian-fee {action} could not be submitted; collection stopped")
            };
            json!({
                "claimed_msat": confirmed_claimed.msats,
                "awaiting_cycle_msat": observed_awaiting_cycle.map(|amount| amount.msats),
                "incomplete": {
                    "phase": phase,
                    "operation_submitted": failure.operation_submitted,
                    "error": message,
                },
            })
        }
    }
}

/// The two identities an operator needs for onboarding, plus what the
/// directory last observed about who may authorize this MG.
pub fn onboarding_json(
    service_pubkey: &str,
    directory: &DirectoryPresence,
    current_mg_version: &MgVersion,
    badgeless_mg: bool,
    security_update: bool,
) -> Value {
    let update_required = directory
        .latest_mg_version
        .as_ref()
        .is_some_and(|latest| current_mg_version.is_older_than(latest));
    // `checked_at` is present on every state that has one, and absent on the
    // two that do not: a dashboard must be able to say "not checked yet"
    // without reading a zero as a timestamp.
    let status = match &directory.onboarding {
        OnboardingStatus::Checking => json!({ "state": "checking" }),
        OnboardingStatus::NotObserved { checked_at } => json!({
            "state": "not_observed",
            "checked_at": checked_at,
        }),
        OnboardingStatus::AuthorizationObserved {
            authorizations,
            holders,
            checked_at,
        } => json!({
            "state": "authorization_observed",
            "authorizations": authorizations,
            "holders": holders.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "checked_at": checked_at,
        }),
        OnboardingStatus::RelayError { error } => json!({
            "state": "relay_error",
            "error": error,
        }),
    };
    json!({
        "stage": "complete",
        "runtime": "ready",
        "fman_name": MgName::from_mg_id(directory.service_nostr_pubkey).to_string(),
        "service_pubkey": service_pubkey,
        "service_nostr_pubkey": directory.service_nostr_pubkey.to_string(),
        "nostr": status,
        // Whether this network offers bring-your-own guardians: the published
        // feature-policy flag, or the environment default
        // (`ManifoldEnvironment::badgeless_mg`). The dashboard offers the skip
        // and, to a host with a badge, guardian codes only when it does.
        "badgeless_mg": badgeless_mg,
        "fman_version": {
            "current": current_mg_version.to_string(),
            "latest": directory.latest_mg_version.as_ref().map(ToString::to_string),
            "update_required": update_required,
            // Below the feature policy's security release. The dashboard then
            // asks for the update today instead of whenever it suits.
            "security_update": security_update,
        },
    })
}

pub fn mnemonic_json(phrase: &str) -> Value {
    json!({ "mnemonic": phrase })
}

/// What a running fleet answers `OnboardAsNew { if_needed: true }` with.
pub fn onboarded_already_json() -> Value {
    json!({ "onboarded": "already" })
}

/// Whether a seat is still being paid, reported with the seat rather than
/// only behind `GuardianFees`.
///
/// The daemon does not withdraw service when a federation stops paying — that
/// is the operator's decision
/// ([REQ-guardian-fee-remittance](../../../../specs/REQ-guardian-fee-remittance.md))
/// — and an operator who has to remember a second verb to notice being cut out
/// will not notice. Reading it is best-effort: a seat with no federation yet,
/// or one whose metadata cannot be read, reports why instead of failing the
/// whole status.
pub(crate) async fn read_seat_guardian_fee(fleet: &Fleet, seat_id: &SeatId) -> Value {
    match fleet.guardian_fee_account(seat_id) {
        // Without an account there is nothing to report a policy against, so
        // the policy is not read at all.
        Err(err) => seat_guardian_fee_error_json(&format!("{err:#}")),
        Ok(account) => seat_guardian_fee_json(account, fleet.guardian_fee_policy(seat_id).await),
    }
}

/// No account could be derived — a strictly different fact from an account
/// whose policy could not be read, and a different JSON shape.
pub fn seat_guardian_fee_error_json(error: &str) -> Value {
    json!({ "error": error })
}

/// The account exists; the policy read behind it may still have failed.
pub fn seat_guardian_fee_json(
    remittance_account: String,
    policy: anyhow::Result<FeePolicy>,
) -> Value {
    let mut value = json!({ "remittance_account": remittance_account });
    match policy {
        Ok(policy) => {
            let (send_ppm, our_share, fedi_min_fee_ppm) = match &policy {
                FeePolicy::Unset => (None, None, None),
                FeePolicy::Configured {
                    send_ppm,
                    our_share,
                    fedi_min_fee_ppm,
                    ..
                } => (Some(*send_ppm), *our_share, *fedi_min_fee_ppm),
            };
            value["share_matches_policy"] = json!(policy.share_matches_policy());
            value["send_ppm"] = json!(send_ppm);
            value["our_weight"] = json!(our_share.map(|(ours, _)| ours));
            value["total_weight"] = json!(our_share.map(|(_, total)| total));
            value["fedi_min_fee_ppm"] = json!(fedi_min_fee_ppm);
        }
        // Before DKG there is no federation to carry metadata, and an
        // unreadable value is not the same fact as an exclusion.
        Err(err) => value["policy_error"] = json!(format!("{err:#}")),
    }
    value
}

/// A remittance whose breakdown does not open is still money we were paid,
/// so the amount is reported either way and the failure is shown rather than
/// swallowed.
pub fn remittance_json(remittance: Remittance) -> Value {
    let mut value = json!({
        "amount_msat": remittance.amount.msats,
        "txid": remittance.txid,
    });
    match remittance.metadata {
        Ok(metadata) => {
            value["remitted_at_unix"] = json!(metadata.remitted_at_unix);
            value["total_msat"] = json!(metadata.total_msats);
            value["breakdown"] = json!(
                metadata
                    .breakdown
                    .into_iter()
                    .map(|item| json!({
                        "module": item.module,
                        "direction": item.direction,
                        "amount_msat": item.amount_msats,
                    }))
                    .collect::<Vec<_>>()
            );
        }
        Err(err) => value["breakdown_error"] = json!(err),
    }
    value
}

pub fn summary_json(summary: SeatSummary) -> Value {
    let payment_claim = match summary.payment_claim {
        PaymentClaimStatus::NotPaid => json!({ "state": "not_paid" }),
        PaymentClaimStatus::Pending => json!({ "state": "pending" }),
        PaymentClaimStatus::Success { at_ms } => json!({ "state": "success", "at_ms": at_ms }),
        PaymentClaimStatus::AlreadySpent { at_ms } => {
            json!({ "state": "already_spent", "at_ms": at_ms })
        }
    };
    let backup = summary.backup.map(|backup| {
        json!({
            "published_at_ms": backup.published_at_ms,
            "archive_confirmed": backup.archive_confirmed,
        })
    });
    json!({
        "seat_id": summary.seat_id.to_string(),
        "fi_id": summary.fa_id,
        "plan": summary.plan,
        "created_at_ms": summary.created_at_ms,
        "payment_claim": payment_claim,
        "decommissioned": summary.decommissioned,
        "completion_callback": completion_callback_json(summary.completion_callback),
        "backup": backup,
        // A seat given away by a SeatGrant rather than sold.
        "seat_grant": summary.seat_grant.map(|grant| json!({
            "grant_nonce": grant.grant_nonce,
            "label": grant.label,
        })),
    })
}

pub fn completion_callback_json(status: CompletionCallbackStatus) -> Value {
    match status {
        CompletionCallbackStatus::NotConfigured => json!({ "state": "not_configured" }),
        CompletionCallbackStatus::Pending {
            attempts,
            next_attempt_at_ms,
            last_reason,
        } => json!({
            "state": "pending",
            "attempts": attempts,
            "next_attempt_at_ms": next_attempt_at_ms,
            "last_reason": last_reason.map(|reason| reason.as_str()),
        }),
        CompletionCallbackStatus::OperatorBlocked { attempts, reason } => json!({
            "state": "operator_blocked",
            "attempts": attempts,
            "reason": reason.as_str(),
        }),
        CompletionCallbackStatus::Delivered { attempts, at_ms } => json!({
            "state": "delivered",
            "attempts": attempts,
            "at_ms": at_ms,
        }),
        CompletionCallbackStatus::Terminal {
            attempts,
            at_ms,
            reason,
        } => json!({
            "state": "terminal",
            "attempts": attempts,
            "at_ms": at_ms,
            "reason": reason.as_str(),
        }),
    }
}

pub fn report_json(report: SeatReport) -> Value {
    match report {
        SeatReport::Decommissioned { at_ms } => {
            json!({ "state": "decommissioned", "at_ms": at_ms })
        }
        SeatReport::Active { phase, health } => {
            let health = match health {
                SeatHealth::Healthy => "healthy",
                SeatHealth::Unavailable => "unavailable",
                SeatHealth::Failed => "failed",
            };
            let phase = match phase {
                SeatPhase::Transfer { status } => json!({ "phase": status.service_status() }),
                SeatPhase::Created => json!({ "phase": "created" }),
                SeatPhase::DkgInProgress => json!({ "phase": "dkg_in_progress" }),
                SeatPhase::DataLoss { invite_code } => json!({
                    "phase": "data_loss",
                    "invite_code": invite_code,
                }),
                SeatPhase::Running { invite_code } => json!({
                    "phase": "running",
                    "invite_code": invite_code,
                }),
            };
            let mut value = phase;
            value["state"] = json!("active");
            value["health"] = json!(health);
            value
        }
    }
}

/// One request/response round trip from the CLI side.
pub async fn request(
    path: &Path,
    request: &AdminRequest,
) -> anyhow::Result<Result<Value, AdminError>> {
    let stream = UnixStream::connect(path).await.with_context(|| {
        format!(
            "connect to admin socket {} (is the daemon running?)",
            path.display()
        )
    })?;
    let (read, mut write) = stream.into_split();
    let mut line = serde_json::to_string(request)?;
    line.push('\n');
    write.write_all(line.as_bytes()).await?;
    let mut lines = BufReader::new(read).lines();
    let line = lines
        .next_line()
        .await?
        .ok_or_else(|| anyhow::anyhow!("admin socket closed without a response"))?;
    serde_json::from_str(&line).context("unparsable admin response")
}

#[cfg(test)]
#[path = "../tests/admin.rs"]
pub(crate) mod tests;
