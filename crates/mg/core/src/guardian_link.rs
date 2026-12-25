//! Guardian link: the operator's Fedi app, linked to this MG so the daemon
//! can tell it when something needs attention
//! ([`SPEC-guardian-link`](../../specs/SPEC-guardian-link.md)).
//!
//! Three pieces, all over one durable row (`db::guardian_link`):
//!
//! - **Linking.** The dashboard asks for a link offer: a one-time secret the
//!   fleet keeps in memory for ten minutes and shows as a QR code. The app
//!   dials the [`GUARDIAN_LINK_ALPN`] service with that secret;
//!   [`GuardianLinkRpc`] consumes the secret and stores the link with the
//!   Iroh endpoint the phone dialed from, its device key. An app that
//!   predates pulling also hands over a push-gateway hook.
//! - **Social recovery.** Over a connection from that endpoint, the phone
//!   fetches a member's recovery video and approves the recovery; the fleet
//!   finds the seat holding it and calls its `fedimintd` with the seat's own
//!   API password, which never leaves the MG.
//! - **Host web UIs.** That endpoint alone may also open web UIs on the host
//!   ([`crate::guardian_link_forward`]).
//! - **Attention.** [`Fleet::attention_reasons`] derives the coarse set of
//!   reasons the operator should look from what the daemon already holds:
//!   the latest readiness report (the Health page's checks), the
//!   setup-payment policy's recommended and security releases, and unread
//!   support messages.
//! - **Telling.** [`spawn_notifier`] wakes when one of those sources
//!   changes, or the link does, and runs the edge detector: when a reason
//!   appears that the device has not been told about, it mints a fresh onset
//!   id, which the device reads with `get_attention` and alerts on once. A
//!   pushed link instead invokes the hook once, through the same
//!   origin-pinned capability the FI completion callbacks use, until its
//!   device first asks, which ends the pushes for good. Nothing runs on a
//!   timer except the retry of a failed send. Neither carries data. A device
//!   that words the reasons asks with `get_attention_reasons` instead, which
//!   answers a code and an onset for each; the app holds the text.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fedi_decentralized_domain::{AdmittedFeaturePolicy, ProtocolV1};
use fedi_decentralized_service_manifold_guardian::{
    ApproveSocialRecoveryRequest, ApproveSocialRecoveryResponse, AttentionCode, AttentionOnsetId,
    AttentionReasonOnset, DEVICE_LABEL_MAX_CHARS, DkgCompletionCallback,
    DkgCompletionCallbackInput, ForwardRefusal, GetAttentionReasonsRequest,
    GetAttentionReasonsResponse, GetAttentionRequest, GetAttentionResponse,
    GetSocialRecoveryVideoRequest, GetSocialRecoveryVideoResponse, GuardianLinkError,
    GuardianLinkInvite, GuardianLinkResult, GuardianLinkService, GuardianLinkServiceServer,
    LinkDeviceRequest, LinkDeviceResponse, LinkDeviceWithoutHookRequest,
    LinkDeviceWithoutHookResponse, LinkSecret, SocialRecoveryId,
};
use fedi_iroh_rpc::iroh::EndpointId;
use fedi_iroh_rpc::{RpcConnectionContext, RpcError, RpcResult, RpcServiceHandler};
use fedi_social_server::common::common::RecoveryId;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::db::{GuardianLinkDelivery, GuardianLinkRecord};
use crate::facts::CompletionCallbackReason;
use crate::fleet::Fleet;
use crate::push_callback::{CallbackAttemptOutcome, retry_delay};
use crate::seat_readiness::{ReadinessOutcome, ReadinessReport, this_mg_version, version_outcome};

/// Why the MG wants the host to look. Coarse on purpose; the dashboard has the
/// detail. Persisted (as snake_case codes) so a restart does not repeat a
/// notification for a reason already told.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    /// The Health page's relay check fails.
    RelayCheckFailed,
    /// The Health page's discovery check fails.
    DiscoveryCheckFailed,
    /// The Health page's bitcoin check fails.
    BitcoinCheckFailed,
    /// The Health page's version check fails: this release is below the
    /// policy's minimum, so the host sells no new seats.
    VersionCheckFailed,
    /// The Health page's uptime check fails.
    UptimeCheckFailed,
    /// This release is below the one the setup-payment policy recommends.
    UpdateRecommended,
    /// Support wrote to the host.
    SupportMessage,
    /// This release is below the setup-payment policy's security release. It
    /// stands for [`Self::VersionCheckFailed`] and [`Self::UpdateRecommended`]
    /// too: the same update clears them.
    SecurityUpdate,
}

impl AttentionReason {
    /// The code the linked device words this reason by.
    fn code(self) -> AttentionCode {
        match self {
            Self::RelayCheckFailed | Self::DiscoveryCheckFailed => AttentionCode::Connection,
            Self::BitcoinCheckFailed => AttentionCode::Bitcoin,
            Self::VersionCheckFailed => AttentionCode::UpdateRequired,
            Self::UptimeCheckFailed => AttentionCode::Uptime,
            Self::UpdateRecommended => AttentionCode::UpdateRecommended,
            Self::SupportMessage => AttentionCode::SupportMessage,
            Self::SecurityUpdate => AttentionCode::SecurityUpdate,
        }
    }
}

fn security_update_due(policy: Option<&AdmittedFeaturePolicy>) -> bool {
    policy
        .and_then(|policy| policy.security_min_mg_version())
        .is_some_and(|security| this_mg_version().is_older_than(security))
}

/// How long after the device first read that a security update is due it is
/// reminded, once, while the update still is.
const SECURITY_REMINDER_AFTER_MS: i64 = 24 * 60 * 60 * 1000;

/// One reason a pulling device is answered with, from its onset until it
/// clears.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AttentionEntry {
    #[serde(with = "attention_code")]
    code: AttentionCode,
    onset: AttentionOnsetId,
    /// The security release a security entry is about: a later one is a new
    /// onset, with its own reminder.
    release: Option<String>,
    /// When the device first read this entry.
    read_at_ms: Option<i64>,
}

mod attention_code {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        code: &AttentionCode,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(code.name())
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<AttentionCode, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Whether `entry` is of one of `reasons`.
fn is_of(entry: &AttentionEntry, reasons: &BTreeSet<AttentionReason>) -> bool {
    let code = match entry.code {
        AttentionCode::SecurityUpdateReminder => AttentionCode::SecurityUpdate,
        code => code,
    };
    reasons.iter().any(|reason| reason.code() == code)
}

/// `entries` brought up to the `current` reasons: one without an entry gets
/// one with a fresh onset, and an entry whose reason cleared goes. An entry
/// of a reason that was told and is not known to hold or to have cleared
/// (`still_told`) stays as it is. `release` is the policy's security release.
fn advance_entries(
    entries: &[AttentionEntry],
    current: &BTreeSet<AttentionReason>,
    still_told: &BTreeSet<AttentionReason>,
    release: Option<&str>,
    now_ms: i64,
) -> Vec<AttentionEntry> {
    let codes: BTreeSet<_> = current.iter().map(|reason| reason.code()).collect();
    let unconfirmed = entries
        .iter()
        .filter(|entry| !is_of(entry, current) && is_of(entry, still_told))
        .cloned();
    let fresh = |code, release: Option<String>| AttentionEntry {
        code,
        onset: AttentionOnsetId::from_bytes(rand::random()),
        release,
        read_at_ms: None,
    };
    codes
        .into_iter()
        .map(|code| {
            if code != AttentionCode::SecurityUpdate {
                return entries
                    .iter()
                    .find(|entry| entry.code == code)
                    .cloned()
                    .unwrap_or_else(|| fresh(code, None));
            }
            let held = entries.iter().find(|entry| {
                matches!(
                    entry.code,
                    AttentionCode::SecurityUpdate | AttentionCode::SecurityUpdateReminder
                ) && entry.release.as_deref() == release
            });
            match held {
                Some(entry)
                    if entry.code == AttentionCode::SecurityUpdate
                        && entry
                            .read_at_ms
                            .is_some_and(|at| SECURITY_REMINDER_AFTER_MS <= now_ms - at) =>
                {
                    fresh(AttentionCode::SecurityUpdateReminder, entry.release.clone())
                }
                Some(entry) => entry.clone(),
                None => fresh(code, release.map(str::to_owned)),
            }
        })
        .chain(unconfirmed)
        .collect()
}

/// How long a link offer stays scannable.
pub const LINK_OFFER_VALIDITY: Duration = Duration::from_secs(10 * 60);

/// A link offer the dashboard handed out and nobody has used yet.
pub(crate) struct LinkOffer {
    secret: LinkSecret,
    expires_at_ms: i64,
}

/// Per-fleet guardian-link runtime state: the open offer and the notifier's
/// wake. The policy that switches the feature on is the fleet's
/// ([`Fleet::bind_feature_policy`]).
#[derive(Default)]
pub(crate) struct GuardianLinkState {
    offer: Mutex<Option<LinkOffer>>,
    /// Serializes the edge detector between the notifier and the device's
    /// asks, so one appearance of a reason mints one onset.
    told: tokio::sync::Mutex<()>,
    /// Wakes the notifier after a link, a revoke, or a new readiness report.
    pub(crate) changed: tokio::sync::Notify,
    /// Ticks on every link, revoke and terminal delivery, so an open forward
    /// connection checks whether its device is still the linked one.
    pub(crate) linked_device: watch::Sender<()>,
}

/// Whether the guardian link can be used on this MG.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardianLinkAvailability {
    /// The setup-payment policy's `guardian_link` flag, or the Manifold
    /// environment's default without one, turns the feature off: the
    /// dashboard hides it, and nothing links or notifies.
    Disabled,
    Ready,
}

impl GuardianLinkAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Ready => "ready",
        }
    }
}

/// The operator-facing projection of the link (admin `GuardianLink`).
#[derive(Clone, Debug)]
pub struct GuardianLinkStatus {
    pub availability: GuardianLinkAvailability,
    pub link: Option<GuardianLinkRecord>,
    pub offer: Option<LinkOfferStatus>,
}

#[derive(Clone, Debug)]
pub struct LinkOfferStatus {
    pub uri: String,
    pub expires_at: u64,
}

impl Fleet {
    /// The `guardian_link` flag of the setup-payment policy this MG holds,
    /// or, without one, its Manifold environment's default
    /// ([`SPEC-guardian-link`](../../specs/SPEC-guardian-link.md)).
    pub(crate) fn guardian_link_enabled(&self) -> bool {
        self.guardian_link_enabled_by(self.feature_policy().as_ref())
    }

    fn guardian_link_enabled_by(&self, policy: Option<&AdmittedFeaturePolicy>) -> bool {
        self.config()
            .manifold_environment
            .guardian_link(policy.and_then(|policy| policy.guardian_link()))
    }

    pub fn guardian_link_availability(&self) -> GuardianLinkAvailability {
        if self.guardian_link_enabled() {
            GuardianLinkAvailability::Ready
        } else {
            GuardianLinkAvailability::Disabled
        }
    }

    /// Hand out a fresh link offer, replacing any open one. Needs the Iroh
    /// endpoint id the daemon binds once its router is up.
    pub fn create_guardian_link_offer(&self) -> anyhow::Result<GuardianLinkInvite> {
        anyhow::ensure!(
            self.guardian_link_availability() == GuardianLinkAvailability::Ready,
            "mobile notifications are not enabled on this network"
        );
        let iroh_endpoint_id = self
            .iroh_endpoint_id()
            .ok_or_else(|| anyhow::anyhow!("the daemon is still starting"))?;
        let secret = LinkSecret::from_bytes(rand::random());
        let expires_at_ms = crate::db::now_ms()
            .saturating_add(i64::try_from(LINK_OFFER_VALIDITY.as_millis()).unwrap_or(i64::MAX));
        *self.guardian_link.offer.lock().expect("offer lock") = Some(LinkOffer {
            secret: secret.clone(),
            expires_at_ms,
        });
        Ok(self.guardian_link_invite(iroh_endpoint_id, secret))
    }

    fn guardian_link_invite(
        &self,
        iroh_endpoint_id: String,
        secret: LinkSecret,
    ) -> GuardianLinkInvite {
        let pubkey = self.identity().derive_service_nostr_pubkey();
        GuardianLinkInvite {
            fman_nostr_pubkey: nostr_sdk::PublicKey::from_slice(&pubkey.serialize())
                .expect("an x-only key is a Nostr public key"),
            iroh_endpoint_id,
            environment: self.config().manifold_environment.to_string(),
            secret,
        }
    }

    /// Consume the open offer if `supplied` is it and it has not expired.
    fn consume_guardian_link_offer(&self, supplied: &LinkSecret) -> bool {
        let mut offer = self.guardian_link.offer.lock().expect("offer lock");
        let Some(open) = offer.as_ref() else {
            return false;
        };
        if crate::db::now_ms() > open.expires_at_ms {
            *offer = None;
            return false;
        }
        if !constant_time_eq::constant_time_eq(open.secret.as_bytes(), supplied.as_bytes()) {
            return false;
        }
        *offer = None;
        true
    }

    /// The link, the open offer, and whether linking is possible here.
    pub async fn guardian_link_status(&self) -> anyhow::Result<GuardianLinkStatus> {
        let link = self.db().guardian_link().await?;
        let offer = {
            let offer = self.guardian_link.offer.lock().expect("offer lock");
            offer
                .as_ref()
                .filter(|open| crate::db::now_ms() <= open.expires_at_ms)
                .and_then(|open| {
                    let id = self.iroh_endpoint_id()?;
                    Some(LinkOfferStatus {
                        uri: self.guardian_link_invite(id, open.secret.clone()).to_uri(),
                        expires_at: u64::try_from(open.expires_at_ms / 1000).unwrap_or(0),
                    })
                })
        };
        Ok(GuardianLinkStatus {
            availability: self.guardian_link_availability(),
            link,
            offer,
        })
    }

    /// The operator's revoke: forget the device and close any open offer.
    pub async fn revoke_guardian_link(&self) -> anyhow::Result<bool> {
        *self.guardian_link.offer.lock().expect("offer lock") = None;
        let removed = self.db().delete_guardian_link().await?;
        self.guardian_link.changed.notify_one();
        self.guardian_link.linked_device.send_replace(());
        Ok(removed)
    }

    /// Whether `caller` may use the forward now: it is the endpoint the
    /// linked device linked from, and both the guardian link and its forward
    /// are on. The device is
    /// checked first, so anyone else gets [`ForwardRefusal::NotLinked`]
    /// whatever the policy says.
    pub(crate) async fn forward_refusal(
        &self,
        caller: &iroh::EndpointId,
    ) -> Option<ForwardRefusal> {
        let linked = match self.db().guardian_link().await {
            Ok(link) => link.and_then(|link| link.device_endpoint_id),
            Err(error) => {
                tracing::warn!(%error, "guardian link forward could not read the link");
                None
            }
        };
        if linked.as_ref() != Some(caller) {
            return Some(ForwardRefusal::NotLinked);
        }
        if !self.guardian_link_enabled() || !self.guardian_link_forward_enabled() {
            return Some(ForwardRefusal::Disabled);
        }
        None
    }

    /// The `guardian_link_forward` flag of the setup-payment policy this MG
    /// holds, or, without one, its Manifold environment's default: the
    /// forward's own switch, on top of [`Self::guardian_link_enabled`].
    fn guardian_link_forward_enabled(&self) -> bool {
        let policy = self.feature_policy();
        self.config().manifold_environment.guardian_link_forward(
            policy
                .as_ref()
                .and_then(|policy| policy.guardian_link_forward()),
        )
    }

    /// Changes that can revoke an open forward connection: a link or revoke,
    /// and the feature policy.
    pub(crate) fn forward_gate_changes(
        &self,
    ) -> (
        watch::Receiver<()>,
        Option<watch::Receiver<Option<AdmittedFeaturePolicy>>>,
    ) {
        (
            self.guardian_link.linked_device.subscribe(),
            self.feature_policy_changes(),
        )
    }

    /// Validate a pushed link's hook against the deployment's gateway origin.
    fn validate_guardian_link_callback(
        &self,
        callback: &DkgCompletionCallback,
    ) -> GuardianLinkResult<()> {
        let origin = self.config().push_gateway_origin.as_ref().ok_or_else(|| {
            GuardianLinkError::PushGatewayUnusable(
                "no push gateway origin is configured".to_owned(),
            )
        })?;
        origin.validate(callback).map(drop).map_err(|_| {
            GuardianLinkError::PushGatewayUnusable(
                "the hook is not under this host's push gateway origin".to_owned(),
            )
        })
    }

    /// Whether this release is below the security release of the feature
    /// policy this MG holds now.
    pub(crate) fn security_update_due(&self) -> bool {
        security_update_due(self.feature_policy().as_ref())
    }

    /// What the operator should look at right now, derived from what the
    /// daemon already holds. Coarse by design: see [`AttentionReason`].
    pub async fn attention_reasons(
        &self,
        policy: Option<&AdmittedFeaturePolicy>,
    ) -> anyhow::Result<BTreeSet<AttentionReason>> {
        self.attention_reasons_given(self.seat_readiness(), policy)
            .await
    }

    /// [`Fleet::attention_reasons`] over one readiness snapshot, so a caller
    /// that also asks whether readiness is known reads the same report: a
    /// report landing between two reads would otherwise look like failures
    /// that cleared.
    async fn attention_reasons_given(
        &self,
        readiness: Option<ReadinessReport>,
        policy: Option<&AdmittedFeaturePolicy>,
    ) -> anyhow::Result<BTreeSet<AttentionReason>> {
        let mut reasons = BTreeSet::new();
        // Before the first readiness run nothing is known, so nothing fails.
        if let Some(report) = readiness {
            let checks: [(ReadinessOutcome, AttentionReason); 5] = [
                (report.relay, AttentionReason::RelayCheckFailed),
                (report.discovery, AttentionReason::DiscoveryCheckFailed),
                (report.bitcoin, AttentionReason::BitcoinCheckFailed),
                (report.version, AttentionReason::VersionCheckFailed),
                (report.uptime, AttentionReason::UptimeCheckFailed),
            ];
            reasons.extend(
                checks
                    .into_iter()
                    .filter(|(outcome, _)| outcome.needs_attention())
                    .map(|(_, reason)| reason),
            );
        }
        if security_update_due(policy) {
            reasons.remove(&AttentionReason::VersionCheckFailed);
            reasons.insert(AttentionReason::SecurityUpdate);
        } else if policy
            .and_then(|policy| policy.recommended_min_mg_version())
            .is_some_and(|recommended| this_mg_version().is_older_than(recommended))
        {
            reasons.insert(AttentionReason::UpdateRecommended);
        }
        if 0 < self.db().support_unread().await? {
            reasons.insert(AttentionReason::SupportMessage);
        }
        Ok(reasons)
    }

    /// Invoke the linked device's hook once. The idempotency key is minted
    /// from the durable notification sequence, so a retry after a transient
    /// failure deduplicates at the gateway.
    async fn send_guardian_link_notification(
        &self,
        link: &GuardianLinkRecord,
    ) -> CallbackAttemptOutcome {
        let Some(callback) = link.callback.as_ref() else {
            return CallbackAttemptOutcome::Terminal(
                CompletionCallbackReason::HookExpiredOrRevoked,
            );
        };
        let Some(origin) = self.config().push_gateway_origin.as_ref() else {
            return CallbackAttemptOutcome::Retryable(
                CompletionCallbackReason::GatewayOriginMissing,
            );
        };
        let keyed = DkgCompletionCallback::new(DkgCompletionCallbackInput {
            callback_url: callback.callback_url().to_owned(),
            idempotency_key: format!(
                "guardian-link:{}:{}",
                link.linked_at_ms, link.notification_seq
            ),
        })
        .expect("a stored callback URL is bounded and the key is short");
        let Ok(validated) = origin.validate(&keyed) else {
            return CallbackAttemptOutcome::Retryable(
                CompletionCallbackReason::GatewayOriginMismatch,
            );
        };
        let invoker = &self.config().completion_callback_invoker;
        if !invoker.is_available() {
            return CallbackAttemptOutcome::Retryable(
                CompletionCallbackReason::HttpClientUnavailable,
            );
        }
        invoker.invoke(&validated).await
    }

    /// The host's test from a dashboard that predates asking: notify a pushed
    /// phone now. Consumes one of the gateway's hourly invocations and tells
    /// it nothing new. A phone that asks has no hook to invoke, so the test
    /// fails for it without reaching the gateway.
    pub async fn test_guardian_link_notification(&self) -> anyhow::Result<CallbackAttemptOutcome> {
        // Serialized with the handoff, so a test never invokes a hook that an
        // ask has just dropped.
        let _told = self.guardian_link.told.lock().await;
        anyhow::ensure!(
            self.guardian_link_enabled(),
            "mobile notifications are not enabled on this network"
        );
        let link = self
            .db()
            .guardian_link()
            .await?
            .ok_or_else(|| anyhow::anyhow!("no phone is linked"))?;
        match link.delivery {
            GuardianLinkDelivery::Active | GuardianLinkDelivery::Inactive => {}
            GuardianLinkDelivery::Terminal(_) => anyhow::bail!(
                "the linked phone's hook was rejected by the gateway; link the phone again"
            ),
            GuardianLinkDelivery::Pull => anyhow::bail!(
                "the linked phone checks for alerts itself; there is no notification to test"
            ),
        }
        let outcome = self.send_guardian_link_notification(&link).await;
        self.record_guardian_link_outcome(
            &link,
            outcome,
            &link.notified_reasons.iter().copied().collect(),
        )
        .await?;
        Ok(outcome)
    }

    async fn record_guardian_link_outcome(
        &self,
        link: &GuardianLinkRecord,
        outcome: CallbackAttemptOutcome,
        told: &BTreeSet<AttentionReason>,
    ) -> anyhow::Result<()> {
        match outcome {
            CallbackAttemptOutcome::Delivered => {
                let told: Vec<_> = told.iter().copied().collect();
                self.db()
                    .record_guardian_link_notified(link.linked_at_ms, link.notification_seq, &told)
                    .await?;
            }
            CallbackAttemptOutcome::Terminal(reason) => {
                self.db()
                    .record_guardian_link_terminal(link.linked_at_ms, reason)
                    .await?;
                // The terminal link holds no device key any more: an open
                // forward connection from it must fail the gate now.
                self.guardian_link.linked_device.send_replace(());
                tracing::warn!(
                    reason = reason.as_str(),
                    "guardian link hook rejected for good; the phone must relink"
                );
            }
            CallbackAttemptOutcome::Retryable(reason) => {
                if reason == CompletionCallbackReason::TargetInactive {
                    self.db()
                        .record_guardian_link_inactive(link.linked_at_ms)
                        .await?;
                }
                tracing::info!(
                    reason = reason.as_str(),
                    "guardian link notification deferred"
                );
            }
        }
        Ok(())
    }
}

/// The notifier: a periodic scan plus wakes, each running one edge-detecting
/// tick. Drop or `shutdown` stops it.
pub struct GuardianLinkNotifier {
    shutdown: watch::Sender<bool>,
    handle: Option<JoinHandle<()>>,
}

impl GuardianLinkNotifier {
    pub async fn shutdown(mut self) {
        self.shutdown.send_replace(true);
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for GuardianLinkNotifier {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
    }
}

/// When the notifier tries again after a send or a tick failed: its attempt
/// count and the earliest time.
type Backoff = Option<(u32, tokio::time::Instant)>;

/// Start the notifier for this fleet. It wakes on a link change or a new
/// readiness report (`changed`), a new setup-payment `policy`, or a support
/// thread write, and on its own only to retry a failed send.
pub fn spawn_notifier(
    fleet: Arc<Fleet>,
    mut policy: watch::Receiver<Option<AdmittedFeaturePolicy>>,
) -> GuardianLinkNotifier {
    let (shutdown, mut shutdown_rx) = watch::channel(false);
    let mut support = fleet.db().subscribe_support();
    let handle = tokio::spawn(async move {
        let mut backoff: Backoff = None;
        let mut policy_open = true;
        loop {
            let snapshot = policy.borrow_and_update().clone();
            support.borrow_and_update();
            if let Err(error) = tick(&fleet, snapshot.as_ref(), &mut backoff).await {
                tracing::warn!(
                    error = format_args!("{error:#}"),
                    "guardian link tick failed"
                );
                backoff = next_backoff(&fleet, backoff, b"guardian-link-tick");
            }
            let retry_at = backoff.map(|(_, at)| at);
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                () = fleet.guardian_link.changed.notified() => {}
                changed = policy.changed(), if policy_open => policy_open = changed.is_ok(),
                // The database holds the sender for as long as the fleet.
                Ok(()) = support.changed() => {}
                () = tokio::time::sleep_until(retry_at.unwrap_or_else(tokio::time::Instant::now)),
                    if retry_at.is_some() => {}
            }
        }
    });
    GuardianLinkNotifier {
        shutdown,
        handle: Some(handle),
    }
}

fn next_backoff(fleet: &Fleet, backoff: Backoff, entropy: &[u8]) -> Backoff {
    let attempt = backoff.map_or(1, |(attempt, _)| attempt.saturating_add(1));
    Some((
        attempt,
        tokio::time::Instant::now()
            + retry_delay(
                fleet.config().push_callback_retry_interval,
                attempt,
                entropy,
            ),
    ))
}

/// One edge-detecting pass. Returns whether a notification was sent.
async fn tick(
    fleet: &Fleet,
    policy: Option<&AdmittedFeaturePolicy>,
    backoff: &mut Backoff,
) -> anyhow::Result<bool> {
    let _told = fleet.guardian_link.told.lock().await;
    // Off, nothing is told and nothing is recorded as told: when the policy
    // turns it on, the next tick tells what is current then.
    if !fleet.guardian_link_enabled_by(policy) {
        *backoff = None;
        return Ok(false);
    }
    let Some(link) = fleet.db().guardian_link().await? else {
        *backoff = None;
        return Ok(false);
    };
    match link.delivery {
        GuardianLinkDelivery::Terminal(_) => {
            *backoff = None;
            return Ok(false);
        }
        GuardianLinkDelivery::Pull => {
            *backoff = None;
            fleet.tell_pulling_device(&link, policy).await?;
            return Ok(false);
        }
        GuardianLinkDelivery::Active | GuardianLinkDelivery::Inactive => {}
    }
    let (current, still_told) = fleet.narrow_told(&link, policy).await?;
    if current.difference(&still_told).next().is_none() {
        *backoff = None;
        return Ok(false);
    }
    if let Some((_, not_before)) = backoff
        && tokio::time::Instant::now() < *not_before
    {
        return Ok(false);
    }
    let outcome = fleet.send_guardian_link_notification(&link).await;
    let now_told: BTreeSet<_> = current.union(&still_told).copied().collect();
    fleet
        .record_guardian_link_outcome(&link, outcome, &now_told)
        .await?;
    *backoff = match outcome {
        CallbackAttemptOutcome::Retryable(_) => {
            next_backoff(fleet, *backoff, &link.linked_at_ms.to_be_bytes())
        }
        _ => None,
    };
    Ok(outcome == CallbackAttemptOutcome::Delivered)
}

impl Fleet {
    /// The reasons that hold now, and the link's told reasons narrowed to
    /// those that still hold, so a reason that returns is told again. The
    /// narrowing is stored. A source not read yet since start (no readiness
    /// report, no policy) is unknown, not cleared: its told reasons stay
    /// told, so a restart does not tell them again. The policy alone can show
    /// that the version check no longer fails, as after an update.
    async fn narrow_told(
        &self,
        link: &GuardianLinkRecord,
        policy: Option<&AdmittedFeaturePolicy>,
    ) -> anyhow::Result<(BTreeSet<AttentionReason>, BTreeSet<AttentionReason>)> {
        let readiness = self.seat_readiness();
        let current = self.attention_reasons_given(readiness, policy).await?;
        let readiness_known = readiness.is_some();
        let unread = |reason: &AttentionReason| match reason {
            AttentionReason::RelayCheckFailed
            | AttentionReason::DiscoveryCheckFailed
            | AttentionReason::BitcoinCheckFailed
            | AttentionReason::UptimeCheckFailed => !readiness_known,
            AttentionReason::VersionCheckFailed => {
                !readiness_known
                    && policy.is_none_or(|policy| {
                        !security_update_due(Some(policy))
                            && version_outcome(&this_mg_version(), policy.min_mg_version())
                                .needs_attention()
                    })
            }
            AttentionReason::UpdateRecommended | AttentionReason::SecurityUpdate => {
                policy.is_none()
            }
            AttentionReason::SupportMessage => false,
        };
        let told: BTreeSet<_> = link.notified_reasons.iter().copied().collect();
        let still_told: BTreeSet<_> = told
            .iter()
            .copied()
            .filter(|reason| current.contains(reason) || unread(reason))
            .collect();
        if still_told != told {
            let narrowed: Vec<_> = still_told.iter().copied().collect();
            self.db()
                .set_guardian_link_notified_reasons(link.linked_at_ms, &narrowed)
                .await?;
        }
        Ok((current, still_told))
    }

    /// The edge detector of a pulling link: a reason that appears untold
    /// mints a fresh onset. Answers the onset the device should alert on:
    /// the latest, while any told reason still holds.
    async fn tell_pulling_device(
        &self,
        link: &GuardianLinkRecord,
        policy: Option<&AdmittedFeaturePolicy>,
    ) -> anyhow::Result<Option<AttentionOnsetId>> {
        let (current, still_told) = self.narrow_told(link, policy).await?;
        let holding: BTreeSet<_> = current.union(&still_told).copied().collect();
        let release = policy
            .and_then(|policy| policy.security_min_mg_version())
            .map(ToString::to_string);
        let entries = advance_entries(
            &link.attention_entries,
            &current,
            &still_told,
            release.as_deref(),
            crate::db::now_ms(),
        );
        if entries != link.attention_entries {
            self.db()
                .set_guardian_link_attention_entries(link.linked_at_ms, &entries)
                .await?;
        }
        if current.difference(&still_told).next().is_none() {
            // Told reasons a push told before the device first asked have no
            // onset: that device was alerted already.
            return Ok(link.attention_onset.filter(|_| !still_told.is_empty()));
        }
        let onset = AttentionOnsetId::from_bytes(rand::random());
        let told: Vec<_> = holding.into_iter().collect();
        self.db()
            .record_guardian_link_onset(link.linked_at_ms, onset, &told)
            .await?;
        tracing::info!("guardian link attention onset");
        Ok(Some(onset))
    }

    /// The linked device asks for attention. Its first ask over a pushed link
    /// turns the link to pull for good; every ask is recorded for the
    /// dashboard, and runs the edge detector so the answer is current.
    async fn answer_attention(
        &self,
        caller: &EndpointId,
    ) -> anyhow::Result<Result<Option<AttentionOnsetId>, GuardianLinkError>> {
        let _told = self.guardian_link.told.lock().await;
        self.answer_attention_told(caller).await
    }

    /// [`Self::answer_attention`] with the `told` lock held.
    async fn answer_attention_told(
        &self,
        caller: &EndpointId,
    ) -> anyhow::Result<Result<Option<AttentionOnsetId>, GuardianLinkError>> {
        let policy = self.feature_policy();
        if !self.guardian_link_enabled_by(policy.as_ref()) {
            return Ok(Err(GuardianLinkError::NotLinked));
        }
        let Some(link) = self.db().guardian_link().await? else {
            return Ok(Err(GuardianLinkError::NotLinked));
        };
        if link.device_endpoint_id.as_ref() != Some(caller) {
            return Ok(Err(GuardianLinkError::NotLinked));
        }
        if matches!(
            link.delivery,
            GuardianLinkDelivery::Active | GuardianLinkDelivery::Inactive
        ) && self
            .db()
            .record_guardian_link_pull(link.linked_at_ms)
            .await?
        {
            tracing::info!("guardian link device now asks; pushes to it end");
        }
        self.db()
            .record_guardian_link_checked(link.linked_at_ms)
            .await?;
        let link = self
            .db()
            .guardian_link()
            .await?
            .filter(|now| now.linked_at_ms == link.linked_at_ms)
            .ok_or_else(|| anyhow::anyhow!("the link changed while it was read"))?;
        self.tell_pulling_device(&link, policy.as_ref())
            .await
            .map(Ok)
    }

    /// [`Self::answer_attention`] by reason: what holds now, each with its
    /// own onset. An entry the device reads for the first time is marked
    /// read, which starts the clock of a security update's reminder. One it
    /// has not read is left out while its reason is unconfirmed, as after a
    /// restart: the device would alert on what may have cleared.
    async fn answer_attention_reasons(
        &self,
        caller: &EndpointId,
    ) -> anyhow::Result<Result<Vec<AttentionEntry>, GuardianLinkError>> {
        let _told = self.guardian_link.told.lock().await;
        if let Err(error) = self.answer_attention_told(caller).await? {
            return Ok(Err(error));
        }
        let link = self
            .db()
            .guardian_link()
            .await?
            .filter(|link| link.device_endpoint_id.as_ref() == Some(caller))
            .ok_or_else(|| anyhow::anyhow!("the link changed while it was read"))?;
        let current = self
            .attention_reasons(self.feature_policy().as_ref())
            .await?;
        let mut entries = link.attention_entries.clone();
        let now_ms = crate::db::now_ms();
        for entry in entries.iter_mut().filter(|entry| is_of(entry, &current)) {
            entry.read_at_ms.get_or_insert(now_ms);
        }
        if entries != link.attention_entries {
            self.db()
                .set_guardian_link_attention_entries(link.linked_at_ms, &entries)
                .await?;
        }
        entries.retain(|entry| entry.read_at_ms.is_some());
        Ok(Ok(entries))
    }
}

/// The Iroh service the operator's app talks to, for one call: it knows the
/// endpoint the call came over, which Iroh authenticated.
#[derive(Clone)]
pub struct GuardianLinkRpc {
    fleet: Arc<Fleet>,
    caller: EndpointId,
}

impl GuardianLinkRpc {
    pub fn new(fleet: Arc<Fleet>, caller: EndpointId) -> Self {
        Self { fleet, caller }
    }

    /// Admit a call from the linked device only: the endpoint it linked from,
    /// while the guardian link is on.
    async fn authorize_device(&self, verb: &'static str) -> GuardianLinkResult<()> {
        if !self.fleet.guardian_link_enabled() {
            return Err(GuardianLinkError::NotLinked);
        }
        let link = self
            .fleet
            .db()
            .guardian_link()
            .await
            .map_err(|error| internal(verb, &error))?;
        match link.and_then(|link| link.device_endpoint_id) {
            Some(device) if device == self.caller => Ok(()),
            _ => Err(GuardianLinkError::NotLinked),
        }
    }
}

/// The [`GUARDIAN_LINK_ALPN`] handler: serves each call as a
/// [`GuardianLinkRpc`] for the endpoint of its connection.
pub struct GuardianLinkHandler {
    fleet: Arc<Fleet>,
}

impl GuardianLinkHandler {
    pub fn new(fleet: Arc<Fleet>) -> Self {
        Self { fleet }
    }
}

#[async_trait::async_trait]
impl RpcServiceHandler for GuardianLinkHandler {
    async fn handle_rpc(&self, method: &str, body: &[u8]) -> RpcResult<Vec<u8>> {
        self.handle_rpc_with_context(RpcConnectionContext::default(), method, body)
            .await
    }

    async fn handle_rpc_with_context(
        &self,
        context: RpcConnectionContext,
        method: &str,
        body: &[u8],
    ) -> RpcResult<Vec<u8>> {
        let caller = context
            .remote_node_id
            .as_deref()
            .and_then(|id| id.parse::<EndpointId>().ok())
            .ok_or_else(|| RpcError::Iroh("the connection names no remote endpoint".to_owned()))?;
        GuardianLinkServiceServer::new(GuardianLinkRpc::new(self.fleet.clone(), caller))
            .handle_rpc(method, body)
            .await
    }
}

fn internal(verb: &'static str, error: &dyn std::fmt::Display) -> GuardianLinkError {
    tracing::error!(verb, error = %error, "guardian link internal error");
    GuardianLinkError::Internal
}

fn validate_device_label(label: &str) -> GuardianLinkResult<()> {
    let trimmed = label.trim();
    if trimmed.is_empty()
        || DEVICE_LABEL_MAX_CHARS < trimmed.chars().count()
        || trimmed.chars().any(char::is_control)
    {
        return Err(GuardianLinkError::InvalidArgument(format!(
            "device label must be 1 to {DEVICE_LABEL_MAX_CHARS} printable characters"
        )));
    }
    Ok(())
}

/// The member's recovery id in the `fedi-social` module's own type.
fn recovery_id(id: SocialRecoveryId) -> RecoveryId {
    RecoveryId(
        fedimint_core::secp256k1::PublicKey::from_slice(&id.0.serialize())
            .expect("a valid compressed public key parses in every secp256k1 release"),
    )
}

impl GuardianLinkRpc {
    /// Link the caller with the offer's `secret`: pushed to through
    /// `callback`, or pulling without one.
    async fn link(
        &self,
        verb: &'static str,
        secret: &LinkSecret,
        device_label: &str,
        callback: Option<&DkgCompletionCallback>,
    ) -> GuardianLinkResult<()> {
        if !self.fleet.guardian_link_enabled() {
            return Err(GuardianLinkError::InvalidInvite);
        }
        validate_device_label(device_label)?;
        if let Some(callback) = callback {
            self.fleet.validate_guardian_link_callback(callback)?;
        }
        if !self.fleet.consume_guardian_link_offer(secret) {
            return Err(GuardianLinkError::InvalidInvite);
        }
        self.fleet
            .db()
            .replace_guardian_link(device_label.trim(), self.caller, callback)
            .await
            .map_err(|error| internal(verb, &error))?;
        self.fleet.guardian_link.changed.notify_one();
        self.fleet.guardian_link.linked_device.send_replace(());
        tracing::info!(pushed = callback.is_some(), "guardian link established");
        Ok(())
    }
}

impl GuardianLinkService for GuardianLinkRpc {
    async fn link_device(
        &self,
        request: LinkDeviceRequest,
    ) -> GuardianLinkResult<LinkDeviceResponse> {
        self.link(
            "link_device",
            &request.secret,
            &request.device_label,
            Some(&request.callback),
        )
        .await?;
        Ok(LinkDeviceResponse {
            version: ProtocolV1,
        })
    }

    async fn link_device_without_hook(
        &self,
        request: LinkDeviceWithoutHookRequest,
    ) -> GuardianLinkResult<LinkDeviceWithoutHookResponse> {
        self.link(
            "link_device_without_hook",
            &request.secret,
            &request.device_label,
            None,
        )
        .await?;
        Ok(LinkDeviceWithoutHookResponse {
            version: ProtocolV1,
        })
    }

    async fn get_attention(
        &self,
        _request: GetAttentionRequest,
    ) -> GuardianLinkResult<GetAttentionResponse> {
        let onset = self
            .fleet
            .answer_attention(&self.caller)
            .await
            .map_err(|error| internal("get_attention", &error))??;
        Ok(GetAttentionResponse {
            version: ProtocolV1,
            onset,
        })
    }

    async fn get_attention_reasons(
        &self,
        _request: GetAttentionReasonsRequest,
    ) -> GuardianLinkResult<GetAttentionReasonsResponse> {
        let entries = self
            .fleet
            .answer_attention_reasons(&self.caller)
            .await
            .map_err(|error| internal("get_attention_reasons", &error))??;
        Ok(GetAttentionReasonsResponse {
            version: ProtocolV1,
            reasons: entries
                .into_iter()
                .map(|entry| AttentionReasonOnset {
                    code: entry.code.name().to_owned(),
                    onset: entry.onset,
                })
                .collect(),
        })
    }

    async fn get_social_recovery_video(
        &self,
        request: GetSocialRecoveryVideoRequest,
    ) -> GuardianLinkResult<GetSocialRecoveryVideoResponse> {
        self.authorize_device("get_social_recovery_video").await?;
        let video = self
            .fleet
            .social_recovery_video(recovery_id(request.recovery_id))
            .await?;
        Ok(GetSocialRecoveryVideoResponse {
            version: ProtocolV1,
            video,
        })
    }

    async fn approve_social_recovery(
        &self,
        request: ApproveSocialRecoveryRequest,
    ) -> GuardianLinkResult<ApproveSocialRecoveryResponse> {
        self.authorize_device("approve_social_recovery").await?;
        self.fleet
            .approve_social_recovery(recovery_id(request.recovery_id))
            .await?;
        Ok(ApproveSocialRecoveryResponse {
            version: ProtocolV1,
        })
    }
}

#[cfg(test)]
#[path = "../tests/guardian_link.rs"]
mod tests;
