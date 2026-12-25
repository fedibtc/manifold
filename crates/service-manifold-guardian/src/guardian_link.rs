//! Guardian link: the operator's Fedi app linked to this MG, which asks the
//! MG now and then whether something needs the operator's attention
//! ([`SPEC-guardian-link`](../../mg/specs/SPEC-guardian-link.md)).
//!
//! This is its own Iroh ALPN beside the FI-facing service and the telemetry
//! service: the caller is the operator's phone, not an FI. The phone links
//! with `link_device_without_hook`, authorized by the one-time secret the
//! dashboard shows as a QR code; the MG then holds the Iroh endpoint id the
//! phone dialed from as its device key. Every later call must come over a
//! connection from that endpoint: `get_attention`, which the phone calls on
//! its own schedule; the social-recovery verbs, through which the operator
//! reviews and approves a member's recovery on the seat that holds it; and the
//! web UIs on its host that it opens over [`GUARDIAN_LINK_FORWARD_ALPN`].
//!
//! `link_device` is the older link, which hands the MG a push-gateway hook to
//! invoke instead. An app that predates the pull link still uses it, and a
//! link made with it is pushed to until that phone's first `get_attention`.

use fedi_decentralized_services::domain::ProtocolV1;
use fedi_iroh_rpc::service;
use serde::{Deserialize, Serialize};

use crate::DkgCompletionCallback;

/// Dedicated Iroh ALPN for the operator's app to reach its own MG.
pub const GUARDIAN_LINK_ALPN: &[u8] = b"fedi/fman/guardian-link/1";

/// Largest encoded response of the guardian-link service, which both the MG
/// and the app's client allow: a social-recovery verification video and its
/// framing. A member's request to `fedimintd` carries the video hex-encoded
/// in a JSON body of at most 10 MiB, so the raw video is below 5 MiB.
pub const GUARDIAN_LINK_MAX_RESPONSE_BYTES: usize = 6 * 1024 * 1024;

/// Iroh ALPN on which the linked device reaches web UIs on the host the MG
/// runs on, such as the umbrelOS or StartOS dashboard. The MG holds a map from
/// [`ForwardTarget`] to an address, configured by the platform package; the
/// caller names a target and never an address or a port.
///
/// A connection from anything but the linked device is closed with a
/// [`ForwardRefusal`] code before any stream is served, and an open one is
/// closed the same way once the link is revoked or replaced or the policy
/// turns the feature off. Otherwise the MG first opens one unidirectional
/// stream carrying its [`ForwardTargets`] as JSON, then finishes it.
///
/// Each bidirectional stream the caller opens starts with a
/// [`ForwardTarget::encode_header`] header naming its target. After it, the
/// stream is one TCP connection to that target: bytes pass through unchanged
/// both ways, so HTTP/1.1 requests and WebSocket upgrades work as they would
/// over TCP. A stream the MG cannot serve is reset with a
/// [`ForwardStreamError`] code.
pub const GUARDIAN_LINK_FORWARD_ALPN: &[u8] = b"fedi/fman/guardian-link-forward/1";

/// Streams open at once across every forward connection. A browser keeps
/// about six HTTP connections and a few WebSockets to one origin; a caller
/// keeps under this to avoid [`ForwardStreamError::TooManyStreams`].
pub const MAX_FORWARD_STREAMS: usize = 32;

/// Largest [`ForwardTargets`] announcement, in bytes.
pub const MAX_FORWARD_TARGETS_BYTES: usize = 4096;

/// A web UI on the MG's host the linked device may open. The platform package
/// gives each the address it has as seen from the MG; a target without one is
/// not offered. Adding a target is a new variant here and a line in
/// SPEC-guardian-link.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ForwardTarget {
    /// The host's own dashboard: umbrelOS's or StartOS's web UI.
    HostUi,
    /// The page where the host signs a browser in to one of its apps. umbrelOS
    /// sends an app's visitor here (its port 2000) and back to the app with a
    /// session for it.
    HostAppLogin,
    /// This MG's own dashboard, through the host's app proxy, so the host's
    /// login guards it.
    MgDashboard,
}

/// A target name that is not one of [`ForwardTarget`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("unknown forward target")]
pub struct UnknownForwardTarget;

impl ForwardTarget {
    /// Every target, in the order the MG announces them.
    pub const ALL: [Self; 3] = [Self::HostUi, Self::HostAppLogin, Self::MgDashboard];

    /// Longest target name on the wire, in bytes.
    pub const MAX_NAME_BYTES: usize = 32;

    /// The target's wire name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::HostUi => "host-ui",
            Self::HostAppLogin => "host-app-login",
            Self::MgDashboard => "mg-dashboard",
        }
    }

    /// The header that starts a stream to this target: the name's length as
    /// one byte, then the name.
    #[must_use]
    pub fn encode_header(self) -> Vec<u8> {
        let name = self.name().as_bytes();
        let mut header = Vec::with_capacity(1 + name.len());
        header.push(u8::try_from(name.len()).expect("names are short"));
        header.extend_from_slice(name);
        header
    }
}

impl core::fmt::Display for ForwardTarget {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl core::str::FromStr for ForwardTarget {
    type Err = UnknownForwardTarget;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|target| target.name() == name)
            .ok_or(UnknownForwardTarget)
    }
}

/// The targets an MG serves, as it announces them on each forward connection.
/// Names stay strings, so a caller skips a target it does not know rather
/// than failing to read the list.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub struct ForwardTargets {
    pub targets: Vec<AnnouncedForwardTarget>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AnnouncedForwardTarget {
    /// A [`ForwardTarget`] name.
    pub name: String,
    /// The host port the target's web UI is on, so a caller can tell which
    /// target a page's link to that port on the host means.
    pub port: u16,
}

/// Why the MG closed a [`GUARDIAN_LINK_FORWARD_ALPN`] connection, as its QUIC
/// application close code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForwardRefusal {
    /// The caller is not the endpoint that linked to this MG, or no device
    /// is linked. The same answer for both, so it tells a stranger nothing.
    NotLinked,
    /// The feature policy has the guardian link switched off.
    Disabled,
    /// This MG was started without any target: the host has nothing it can
    /// forward.
    Unavailable,
}

impl ForwardRefusal {
    const ALL: [Self; 3] = [Self::NotLinked, Self::Disabled, Self::Unavailable];

    #[must_use]
    pub fn code(self) -> u32 {
        match self {
            Self::NotLinked => 1,
            Self::Disabled => 2,
            Self::Unavailable => 3,
        }
    }

    #[must_use]
    pub fn from_code(code: u64) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|refusal| u64::from(refusal.code()) == code)
    }

    /// The close reason sent with the code, for logs on the caller's side.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotLinked => "not_linked",
            Self::Disabled => "disabled",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Why the MG reset one [`GUARDIAN_LINK_FORWARD_ALPN`] stream, as its QUIC
/// reset code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForwardStreamError {
    /// The MG could not open a TCP connection to the target.
    TargetUnreachable,
    /// [`MAX_FORWARD_STREAMS`] streams are open already.
    TooManyStreams,
    /// The stream's header is malformed, or names a target this MG does not
    /// serve.
    UnknownTarget,
}

impl ForwardStreamError {
    const ALL: [Self; 3] = [
        Self::TargetUnreachable,
        Self::TooManyStreams,
        Self::UnknownTarget,
    ];

    #[must_use]
    pub fn code(self) -> u32 {
        match self {
            Self::TargetUnreachable => 1,
            Self::TooManyStreams => 2,
            Self::UnknownTarget => 3,
        }
    }

    #[must_use]
    pub fn from_code(code: u64) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|error| u64::from(error.code()) == code)
    }
}

/// Longest device label accepted, in characters.
pub const DEVICE_LABEL_MAX_CHARS: usize = 64;

/// Scheme and path of the link invite the dashboard shows as a QR code. The
/// scheme is Manifold's own, so the invite names no particular app.
pub const GUARDIAN_LINK_URI_SCHEME: &str = "manifold";
const GUARDIAN_LINK_URI_PATH: &str = "guardian-link";

/// One-time secret proving the caller read the dashboard's link invite.
#[derive(Clone, Eq, PartialEq)]
pub struct LinkSecret([u8; 32]);

impl LinkSecret {
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    fn from_hex(value: &str) -> Result<Self, InvalidGuardianLinkInvite> {
        let bytes = hex::decode(value).map_err(|_| InvalidGuardianLinkInvite)?;
        let bytes: [u8; 32] = bytes.try_into().map_err(|_| InvalidGuardianLinkInvite)?;
        Ok(Self(bytes))
    }
}

impl core::fmt::Debug for LinkSecret {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str("LinkSecret([REDACTED])")
    }
}

impl Serialize for LinkSecret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for LinkSecret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::from_hex(&value).map_err(|_| serde::de::Error::custom("invalid link secret"))
    }
}

/// The dashboard's link invite: everything the app needs to find, trust, and
/// link to one MG. Carried as a `manifold:guardian-link` URI in a QR code.
/// `Debug` shows the secret redacted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianLinkInvite {
    /// The MG's public Nostr identity, which names it in the registry.
    pub fman_nostr_pubkey: nostr::PublicKey,
    /// The Iroh endpoint id the app dials on [`GUARDIAN_LINK_ALPN`].
    pub iroh_endpoint_id: String,
    /// Manifold environment of the MG, so an app refuses a cross-environment link.
    pub environment: String,
    pub secret: LinkSecret,
}

/// A link invite URI did not parse.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("invalid guardian link invite")]
pub struct InvalidGuardianLinkInvite;

impl GuardianLinkInvite {
    /// Encode as the `manifold:guardian-link?v=1&...` URI the QR code carries.
    #[must_use]
    pub fn to_uri(&self) -> String {
        let mut url = url::Url::parse(&format!(
            "{GUARDIAN_LINK_URI_SCHEME}:{GUARDIAN_LINK_URI_PATH}"
        ))
        .expect("constant prefix parses");
        url.query_pairs_mut()
            .append_pair("v", "1")
            .append_pair("fman", &self.fman_nostr_pubkey.to_hex())
            .append_pair("node", &self.iroh_endpoint_id)
            .append_pair("env", &self.environment)
            .append_pair("secret", &self.secret.to_hex());
        url.to_string()
    }

    /// Parse a scanned URI. Only version 1 is accepted.
    pub fn parse(uri: &str) -> Result<Self, InvalidGuardianLinkInvite> {
        let url = url::Url::parse(uri).map_err(|_| InvalidGuardianLinkInvite)?;
        if url.scheme() != GUARDIAN_LINK_URI_SCHEME
            || url.host().is_some()
            || url.path() != GUARDIAN_LINK_URI_PATH
        {
            return Err(InvalidGuardianLinkInvite);
        }
        let mut version = None;
        let mut fman = None;
        let mut node = None;
        let mut environment = None;
        let mut secret = None;
        for (key, value) in url.query_pairs() {
            let slot = match key.as_ref() {
                "v" => &mut version,
                "fman" => &mut fman,
                "node" => &mut node,
                "env" => &mut environment,
                "secret" => &mut secret,
                _ => return Err(InvalidGuardianLinkInvite),
            };
            if slot.replace(value.into_owned()).is_some() {
                return Err(InvalidGuardianLinkInvite);
            }
        }
        if version.as_deref() != Some("1") {
            return Err(InvalidGuardianLinkInvite);
        }
        let fman_nostr_pubkey = nostr::PublicKey::from_hex(&fman.ok_or(InvalidGuardianLinkInvite)?)
            .map_err(|_| InvalidGuardianLinkInvite)?;
        let iroh_endpoint_id = node.ok_or(InvalidGuardianLinkInvite)?;
        let environment = environment.ok_or(InvalidGuardianLinkInvite)?;
        if iroh_endpoint_id.is_empty() || environment.is_empty() {
            return Err(InvalidGuardianLinkInvite);
        }
        Ok(Self {
            fman_nostr_pubkey,
            iroh_endpoint_id,
            environment,
            secret: LinkSecret::from_hex(&secret.ok_or(InvalidGuardianLinkInvite)?)?,
        })
    }
}

/// Link the calling device with a push-gateway hook the MG invokes: the link
/// of apps that predate [`LinkDeviceWithoutHookRequest`]. Unsigned: the
/// one-time secret authorizes it.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkDeviceRequest {
    pub version: ProtocolV1,
    pub secret: LinkSecret,
    /// Operator-facing name of the phone, at most [`DEVICE_LABEL_MAX_CHARS`].
    pub device_label: String,
    /// The push-gateway hook the MG invokes, under its configured origin.
    pub callback: DkgCompletionCallback,
}

impl core::fmt::Debug for LinkDeviceRequest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("LinkDeviceRequest")
            .field("device_label", &self.device_label)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkDeviceResponse {
    pub version: ProtocolV1,
}

/// Link the calling device, which then asks for attention itself with
/// [`GetAttentionRequest`]: the MG holds no hook and calls nothing. Unsigned:
/// the one-time secret authorizes it.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkDeviceWithoutHookRequest {
    pub version: ProtocolV1,
    pub secret: LinkSecret,
    /// Operator-facing name of the phone, at most [`DEVICE_LABEL_MAX_CHARS`].
    pub device_label: String,
}

impl core::fmt::Debug for LinkDeviceWithoutHookRequest {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("LinkDeviceWithoutHookRequest")
            .field("device_label", &self.device_label)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkDeviceWithoutHookResponse {
    pub version: ProtocolV1,
}

/// One onset of attention: the MG mints a fresh random id each time a reason
/// appears that the linked device has not been told about. The device alerts
/// the operator once per id it has not seen, so the id carries nothing but
/// its own identity.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub struct AttentionOnsetId([u8; 16]);

/// An onset id that is not 32 hex characters.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("invalid attention onset id")]
pub struct InvalidAttentionOnsetId;

impl AttentionOnsetId {
    #[must_use]
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl core::fmt::Display for AttentionOnsetId {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(&hex::encode(self.0))
    }
}

impl core::fmt::Debug for AttentionOnsetId {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "AttentionOnsetId({self})")
    }
}

impl core::str::FromStr for AttentionOnsetId {
    type Err = InvalidAttentionOnsetId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let bytes = hex::decode(value).map_err(|_| InvalidAttentionOnsetId)?;
        bytes
            .try_into()
            .map(Self)
            .map_err(|_| InvalidAttentionOnsetId)
    }
}

impl Serialize for AttentionOnsetId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for AttentionOnsetId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        value
            .parse()
            .map_err(|_| serde::de::Error::custom("invalid attention onset id"))
    }
}

/// Ask whether the MG wants the operator to look at its dashboard. The first
/// call over a link made with [`LinkDeviceRequest`] also ends the MG's pushes
/// to it for good: the MG forgets its hook and leaves the asking to the device.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GetAttentionRequest {
    pub version: ProtocolV1,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GetAttentionResponse {
    pub version: ProtocolV1,
    /// The latest onset while any reason it was minted for, or a later one,
    /// still holds; `None` when nothing needs attention. No reason, seat,
    /// federation, or amount is named: the dashboard shows why.
    pub onset: Option<AttentionOnsetId>,
}

/// Why the operator should look, as the linked device words it. The device
/// holds the wording; the MG sends only the code.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum AttentionCode {
    /// Fedi's policy names a security release this MG is below.
    SecurityUpdate,
    /// [`Self::SecurityUpdate`] was read a day ago and still holds.
    SecurityUpdateReminder,
    /// This MG is below the release that may sell new seats.
    UpdateRequired,
    /// This MG is below the release Fedi recommends.
    UpdateRecommended,
    /// The Health page's bitcoin check fails.
    Bitcoin,
    /// The Health page's uptime check fails.
    Uptime,
    /// Support wrote to the operator.
    SupportMessage,
    /// The Health page's relay or discovery check fails.
    Connection,
}

/// A code that is not one of [`AttentionCode`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("unknown attention code")]
pub struct UnknownAttentionCode;

impl AttentionCode {
    pub const ALL: [Self; 8] = [
        Self::SecurityUpdate,
        Self::SecurityUpdateReminder,
        Self::UpdateRequired,
        Self::UpdateRecommended,
        Self::Bitcoin,
        Self::Uptime,
        Self::SupportMessage,
        Self::Connection,
    ];

    /// The code's wire name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::SecurityUpdate => "security_update",
            Self::SecurityUpdateReminder => "security_update_reminder",
            Self::UpdateRequired => "update_required",
            Self::UpdateRecommended => "update_recommended",
            Self::Bitcoin => "bitcoin",
            Self::Uptime => "uptime",
            Self::SupportMessage => "support_message",
            Self::Connection => "connection",
        }
    }
}

impl core::str::FromStr for AttentionCode {
    type Err = UnknownAttentionCode;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|code| code.name() == name)
            .ok_or(UnknownAttentionCode)
    }
}

/// Ask what the operator should look at, by reason. Otherwise as
/// [`GetAttentionRequest`], which it replaces for devices that word the
/// reasons.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GetAttentionReasonsRequest {
    pub version: ProtocolV1,
}

/// Every reason that holds now, at most one of each code. Later releases may
/// add codes and fields, so a device ignores fields it does not know.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct GetAttentionReasonsResponse {
    pub version: ProtocolV1,
    pub reasons: Vec<AttentionReasonOnset>,
}

/// One reason that holds, since the onset the device alerts on once.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct AttentionReasonOnset {
    /// An [`AttentionCode`] name. It stays a string, so a device that does
    /// not know it still alerts, without naming a reason.
    pub code: String,
    pub onset: AttentionOnsetId,
}

/// A member's social-recovery id, as their recovery QR code carries it: the
/// public key of their recovery signing key. It names one recovery in one
/// federation, since the key derives from the member's secret for that
/// federation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct SocialRecoveryId(pub secp256k1::PublicKey);

impl core::fmt::Display for SocialRecoveryId {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&self.0, formatter)
    }
}

impl core::str::FromStr for SocialRecoveryId {
    type Err = secp256k1::Error;

    /// The hex form the member's recovery QR code carries.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

/// Fetch the verification video of a member's social recovery from the seat
/// whose federation holds it.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GetSocialRecoveryVideoRequest {
    pub version: ProtocolV1,
    pub recovery_id: SocialRecoveryId,
}

#[derive(Clone, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GetSocialRecoveryVideoResponse {
    pub version: ProtocolV1,
    /// The video the member recorded at backup, as they uploaded it. The
    /// guardian's `fedimintd` checked it against the backup's commitment.
    #[serde(with = "serde_bytes")]
    pub video: Vec<u8>,
}

impl core::fmt::Debug for GetSocialRecoveryVideoResponse {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("GetSocialRecoveryVideoResponse")
            .field("video_bytes", &self.video.len())
            .finish_non_exhaustive()
    }
}

/// Approve a member's social recovery: the seat whose federation holds it
/// releases its decryption share to the member.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveSocialRecoveryRequest {
    pub version: ProtocolV1,
    pub recovery_id: SocialRecoveryId,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApproveSocialRecoveryResponse {
    pub version: ProtocolV1,
}

/// Service failures as the app sees them; transport failures fold in through
/// [`From<fedi_iroh_rpc::RpcError>`].
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case", tag = "kind", content = "detail")]
pub enum GuardianLinkError {
    /// The secret is unknown, used, or expired: scan a fresh code.
    #[error("link invite is not valid")]
    InvalidInvite,
    /// The daemon cannot invoke the hook of a [`LinkDeviceRequest`]: no push
    /// gateway origin is configured, or the hook is not under it.
    #[error("push gateway not usable: {0}")]
    PushGatewayUnusable(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The caller is not the linked device: no phone is linked, another one
    /// is, this one linked before links held a device key, or the guardian
    /// link is switched off. Link again from the dashboard.
    #[error("this device is not linked")]
    NotLinked,
    /// No federation this MG guards holds a recovery with this id.
    #[error("no social recovery with this id")]
    RecoveryNotFound,
    /// A seat that may hold the recovery could not answer; try again later.
    #[error("the guardian could not be reached")]
    RecoveryUnavailable,
    #[error("transport: {0}")]
    Transport(String),
    #[error("internal error")]
    Internal,
}

impl From<fedi_iroh_rpc::RpcError> for GuardianLinkError {
    fn from(error: fedi_iroh_rpc::RpcError) -> Self {
        Self::Transport(error.to_string())
    }
}

pub type GuardianLinkResult<T> = Result<T, GuardianLinkError>;

/// The operator's app ↔ MG service on [`GUARDIAN_LINK_ALPN`].
#[service]
pub trait GuardianLinkService {
    /// Link the calling device with the dashboard's one-time secret and a
    /// push-gateway hook the MG invokes. Kept for apps that predate
    /// [`Self::link_device_without_hook`]; otherwise the same.
    async fn link_device(
        &self,
        request: LinkDeviceRequest,
    ) -> GuardianLinkResult<LinkDeviceResponse>;

    /// Link the calling device with the dashboard's one-time secret. A new
    /// link replaces the previous device. The MG keeps the caller's endpoint
    /// id as the device key, which alone may then make the later calls and
    /// use [`GUARDIAN_LINK_FORWARD_ALPN`]. An MG that predates this verb
    /// answers that it has no such method.
    async fn link_device_without_hook(
        &self,
        request: LinkDeviceWithoutHookRequest,
    ) -> GuardianLinkResult<LinkDeviceWithoutHookResponse>;

    /// The linked device asks whether the operator should look at the
    /// dashboard. An MG that predates this verb answers that it has no such
    /// method; it pushes instead.
    async fn get_attention(
        &self,
        request: GetAttentionRequest,
    ) -> GuardianLinkResult<GetAttentionResponse>;

    /// The linked device asks for the reasons the operator should look at the
    /// dashboard. An MG that predates this verb answers that it has no such
    /// method; the device then asks with [`Self::get_attention`].
    async fn get_attention_reasons(
        &self,
        request: GetAttentionReasonsRequest,
    ) -> GuardianLinkResult<GetAttentionReasonsResponse>;

    /// The linked device fetches a member's recovery video to review it.
    async fn get_social_recovery_video(
        &self,
        request: GetSocialRecoveryVideoRequest,
    ) -> GuardianLinkResult<GetSocialRecoveryVideoResponse>;

    /// The linked device approves a member's recovery after reviewing it.
    async fn approve_social_recovery(
        &self,
        request: ApproveSocialRecoveryRequest,
    ) -> GuardianLinkResult<ApproveSocialRecoveryResponse>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invite() -> GuardianLinkInvite {
        GuardianLinkInvite {
            fman_nostr_pubkey: nostr::Keys::generate().public_key(),
            iroh_endpoint_id: "3b7d8e".repeat(8),
            environment: "staging".to_owned(),
            secret: LinkSecret::from_bytes([7; 32]),
        }
    }

    #[test]
    fn invite_uri_round_trips() {
        let invite = invite();
        let uri = invite.to_uri();
        assert!(uri.starts_with("manifold:guardian-link?v=1&fman="), "{uri}");
        assert_eq!(GuardianLinkInvite::parse(&uri).unwrap(), invite);
    }

    #[test]
    fn invite_uri_rejects_other_versions_and_duplicate_or_unknown_keys() {
        let uri = invite().to_uri();
        assert!(GuardianLinkInvite::parse(&uri.replacen("v=1", "v=2", 1)).is_err());
        assert!(GuardianLinkInvite::parse(&format!("{uri}&extra=1")).is_err());
        assert!(GuardianLinkInvite::parse(&format!("{uri}&env=production")).is_err());
        assert!(GuardianLinkInvite::parse(&uri.replace("guardian-link", "guardian")).is_err());
        // The earlier app-specific form and a host-style form are not invites.
        let query = uri.split_once('?').unwrap().1;
        assert!(GuardianLinkInvite::parse(&format!("fedi://guardian-link?{query}")).is_err());
        assert!(GuardianLinkInvite::parse(&format!("manifold://guardian-link?{query}")).is_err());
        assert!(GuardianLinkInvite::parse(&uri.replace("&secret=", "&secret=00")).is_err());
    }

    #[test]
    fn forward_codes_are_distinct_and_round_trip() {
        assert_eq!(ForwardRefusal::ALL.map(ForwardRefusal::code), [1, 2, 3]);
        for refusal in ForwardRefusal::ALL {
            assert_eq!(
                ForwardRefusal::from_code(refusal.code().into()),
                Some(refusal)
            );
        }
        assert_eq!(ForwardRefusal::from_code(0), None);
        assert_eq!(ForwardRefusal::from_code(4), None);
        assert_eq!(
            ForwardStreamError::ALL.map(ForwardStreamError::code),
            [1, 2, 3]
        );
        for error in ForwardStreamError::ALL {
            assert_eq!(
                ForwardStreamError::from_code(error.code().into()),
                Some(error)
            );
        }
        assert_eq!(ForwardStreamError::from_code(0), None);
        assert_eq!(ForwardStreamError::from_code(4), None);
    }

    #[test]
    fn forward_target_names_are_the_wire_contract() {
        assert_eq!(
            ForwardTarget::ALL.map(ForwardTarget::name),
            ["host-ui", "host-app-login", "mg-dashboard"]
        );
        for target in ForwardTarget::ALL {
            assert_eq!(target.name().parse::<ForwardTarget>(), Ok(target));
            assert!(target.name().len() <= ForwardTarget::MAX_NAME_BYTES);
        }
        assert_eq!(
            "Host-UI".parse::<ForwardTarget>(),
            Err(UnknownForwardTarget)
        );
        assert_eq!(ForwardTarget::HostUi.encode_header(), b"\x07host-ui");
        let announced: ForwardTargets =
            serde_json::from_str(r#"{"targets":[{"name":"later","port":9}]}"#).unwrap();
        assert_eq!(announced.targets[0].name, "later");
    }

    #[test]
    fn attention_codes_are_the_wire_contract() {
        assert_eq!(
            AttentionCode::ALL.map(AttentionCode::name),
            [
                "security_update",
                "security_update_reminder",
                "update_required",
                "update_recommended",
                "bitcoin",
                "uptime",
                "support_message",
                "connection",
            ]
        );
        for code in AttentionCode::ALL {
            assert_eq!(code.name().parse::<AttentionCode>(), Ok(code));
        }
        let onset = "5a".repeat(16);
        // A later MG's codes and fields do not fail the answer.
        let later: GetAttentionReasonsResponse = serde_json::from_value(serde_json::json!({
            "version": 1,
            "reasons": [{ "code": "later", "onset": onset, "more": 1 }],
            "more": 1,
        }))
        .unwrap();
        assert_eq!(later.reasons[0].code, "later");
        assert_eq!(
            later.reasons[0].code.parse::<AttentionCode>(),
            Err(UnknownAttentionCode)
        );
        assert_eq!(later.reasons[0].onset.to_string(), onset);
    }

    #[test]
    fn onset_ids_are_hex_on_the_wire_and_requests_reject_unknown_fields() {
        let onset = AttentionOnsetId::from_bytes([0x5a; 16]);
        let json = serde_json::to_string(&onset).unwrap();
        assert_eq!(json, format!("\"{}\"", "5a".repeat(16)));
        assert_eq!(
            serde_json::from_str::<AttentionOnsetId>(&json).unwrap(),
            onset
        );
        assert!(serde_json::from_str::<AttentionOnsetId>("\"5a5a\"").is_err());
        assert!(
            serde_json::from_str::<AttentionOnsetId>(&format!("\"{}\"", "zz".repeat(16))).is_err()
        );
        let response = GetAttentionResponse {
            version: ProtocolV1,
            onset: Some(onset),
        };
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            serde_json::json!({ "version": 1, "onset": "5a".repeat(16) })
        );
        // A link request that carries a hook is the older verb's, not this one.
        let with_hook = serde_json::json!({
            "version": 1,
            "secret": "ab".repeat(32),
            "device_label": "Pixel",
            "callback": { "callback_url": "https://push.example.com/hooks/a/b", "idempotency_key": "k" },
        });
        assert!(serde_json::from_value::<LinkDeviceWithoutHookRequest>(with_hook.clone()).is_err());
        let mut without = with_hook;
        without.as_object_mut().unwrap().remove("callback");
        assert!(serde_json::from_value::<LinkDeviceWithoutHookRequest>(without.clone()).is_ok());
        // And the older verb's request cannot be read without its hook, which
        // is why an app does not send this one to an MG that predates it.
        assert!(serde_json::from_value::<LinkDeviceRequest>(without).is_err());
    }

    #[test]
    fn secret_is_hex_on_the_wire_and_redacted_in_debug() {
        let secret = LinkSecret::from_bytes([0xab; 32]);
        let json = serde_json::to_string(&secret).unwrap();
        assert_eq!(json, format!("\"{}\"", "ab".repeat(32)));
        assert_eq!(serde_json::from_str::<LinkSecret>(&json).unwrap(), secret);
        assert!(serde_json::from_str::<LinkSecret>("\"abcd\"").is_err());
        assert!(!format!("{secret:?}").contains("abab"));
    }
}
