# SPEC-guardian-link: the operator's Fedi app linked to an MG

## Record justification

The link is a contract between three code bases: the MG daemon
(`mg-core::guardian_link`, wire types in
`crates/service-manifold-guardian/src/guardian_link.rs`), the Fedi app
(repository `fedibtc/fedi`), which parses the link URI, asks the MG for
attention, and shows web UIs on the host, and the platform packages, which set
the forward targets. Links made by an app that predates asking also involve
the Fedi push gateway
([SPEC-hook-invocation](../../push-gateway/specs/SPEC-hook-invocation.md)),
whose hook the app created. No local artifact can own what the app and the daemon
must agree on.

## Contract

An MG operator links one Fedi app installation to their MG so the phone
can tell the operator when the fleet needs their attention, and so the
operator can approve members' social recoveries and open web UIs on the host
from the phone. The daemon never calls the phone and uses no push service: the
phone asks (`get_attention_reasons`, or `get_attention` from an older app)
every six hours or so and whenever the app opens, and shows a notification of its own when the answer is new. The daemon only
answers the phone's calls. A link made by an app that predates asking is the
exception until that phone first asks: the daemon invokes a push-gateway hook
the app created, exactly as it invokes an FI's DKG completion hook
([Legacy push](#legacy-push)).

- **Link offer.** The dashboard (`CreateGuardianLinkOffer`) mints a 32-byte
  secret the daemon keeps in memory for ten minutes and shows as the URI
  `manifold:guardian-link?v=1&fman=<nostr hex>&node=<iroh endpoint id>&env=<manifold environment>&secret=<hex>`,
  rendered as a QR code. The scheme is Manifold's own, so the code names no
  particular app. A new offer replaces the open one. The secret is
  consumed by the first successful link call, `link_device_without_hook` or
  the legacy `link_device`; a wrong, used, or expired secret is one coarse
  `InvalidInvite`. The operator may link only through
  the dashboard; nothing on the FI RPC surface creates an offer.
- **Transport.** The app dials the MG's Iroh endpoint with ALPN
  `fedi/fman/guardian-link/1`, the `node` of the URI; Iroh authenticates that
  endpoint. The app takes the `fman` key from the URI as given, to name the
  guardian: nothing binds it to `node`, because the URI comes from the host's
  own dashboard and a wrong name can only mislabel the link, which then
  carries only alerts in the app's own words.
- **Device key.** Iroh authenticates the phone's endpoint too: the link call
  stores the endpoint id the call came over as the link's device key. Every
  later call is admitted only over a connection from that endpoint, else
  `NotLinked`, and only that endpoint may open
  [web UIs on the host](#web-uis-on-the-host). The app dials from an endpoint
  whose secret key it generates
  at random for that link and keeps with it, so linking another MG discards
  the old key. The request itself names no key, so an app that predates device
  keys links unchanged but cannot use the later calls, and a link stored
  before this release has no device key: that phone links again. One device
  is linked at a time: a link call replaces the previous device and its key.
- **Asking.** `link_device_without_hook` names no hook: the link is `pull`
  from the start. `get_attention`, admitted only from the device key, answers
  `onset`: the id of the latest attention onset while any reason it covers
  still holds, else none. An onset is 16 random bytes, hex on the wire, minted
  when a reason appears that the device has not been told about (see Edge
  triggering below); it names nothing about the host's
  seats, federations, amounts, messages, or reasons, and the answer carries no
  more. The app keeps the onsets it has shown and posts one fixed, generic
  notification ("look at your dashboard") for an id it has not shown, so it
  alerts once per onset however often it asks, and an answer read twice, or by
  both the app's foreground and background checks, alerts once. The
  dashboard is where the host sees why.
  Every ask is recorded as the link's `last_checked_at`, which the dashboard
  shows; a phone that never asks is visible there, not alerted. A reason that
  appears and clears between two asks is not shown: the phone learns only of
  what still holds when it asks. An MG that predates asking answers either verb
  `UnknownMethod`, which the app reports as an MG to update.
- **Asking by reason.** `get_attention_reasons`, admitted like
  `get_attention`, answers every reason that holds now as a code and an onset
  of its own, at most one of each code. The code is one of a fixed list:
  `security_update`, `security_update_reminder`, `update_required`,
  `update_recommended`, `bitcoin`, `uptime`, `support_message`, and
  `connection` (the relay or the discovery check). The app holds the text of
  each, so nothing the MG sends is shown as it came: a hacked MG can raise a
  false alert but cannot word it or add a link. A code the app does not know
  gets the generic text. The answer names no seat, federation, amount, or
  message. The app alerts once per onset, so a reason that appears beside
  another hides neither. The reasons go only over the phone's own Iroh
  connection to the MG, never through a push service. Both verbs run the same
  detector and may be mixed: a phone that starts to ask by reason is alerted
  once for each reason that already held. An MG that predates the verb answers
  `UnknownMethod`, and the app then asks with `get_attention`.
  After a restart, a reason whose source is not read yet is answered only if
  the phone already read it, and a security update gets no reminder: the
  restart may be the update that cleared it.
- **Security updates.** An MG below the feature policy's
  `security_min_mg_version` has the reason `security_update`, which stands
  for `version_check_failed` and `update_recommended` too, since the same
  update clears all three. A day after the phone first read it by reason,
  `security_update_reminder` with a new onset takes its place, once, and stays
  until the update is installed. A later security release starts over, with a
  new onset and a reminder of its own. The clock starts at the phone's read
  and not at the onset, so a phone that was off does not get the reminder
  first. The dashboard's update notice says that the update is a security
  update. It stops no seat.
- **Social recovery.** The linked phone acts as the host's guardians in a
  member's social recovery, as the app's guardian mode does with a typed
  guardian password, without that password leaving the MG.
  `get_social_recovery_video` takes the recovery id from the member's
  recovery QR code. The daemon asks each live seat whose federation has the
  `fedi-social` module, through the seat's local `fedimintd` and its own API
  password (`get_verification`), and answers with the video of the first
  seat that holds the recovery; a recovery id derives from the member's secret
  for one federation, so no second seat holds it. `approve_social_recovery`
  finds the seat the same way and calls `approve_recovery` there, which
  releases that guardian's decryption share to the member. Neither names a
  seat or federation, and the answer names none. When no seat holds the
  recovery, `RecoveryNotFound`; when a seat that could hold it did not answer,
  `RecoveryUnavailable`, which a retry can clear. A response is at most
  6 MiB: the member's own request to `fedimintd` carries the video
  hex-encoded in a JSON body of at most 10 MiB.
- **Reasons.** One per failing check of the latest readiness report, the
  checks the dashboard's Health page shows: `relay_check_failed`,
  `discovery_check_failed`, `bitcoin_check_failed`, `version_check_failed`
  (below the policy's `min_mg_version`), and `uptime_check_failed`. An MG
  that only waits for a required uptime history (`uptime_history_short`)
  has no failing check, as nothing needs the operator. Then
  `update_recommended`, when this release is below the feature
  policy's `recommended_min_mg_version`
  ([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)),
  `security_update` ([Security updates](#contract)), and `support_message`, an
  unread Fedi support message. Before the first
  readiness run no check counts as failing.

- **Edge triggering.** The daemon tells the device when a reason is present
  that it has not been told about, once for all current reasons: a pull link
  gets a new onset, a pushed link one invocation. It remembers the reasons it
  told; a reason that clears is forgotten so its return is told again, as a new
  onset. A reason that stays set is not repeated, so a recommended update is
  told once until this MG reaches it. An onset is answered while any reason it
  told still holds, and no longer once they have all cleared.
  A source not read yet since the daemon started (no readiness report or no
  policy yet) is unknown, not cleared, so a restart neither tells its reasons
  again nor mints a new onset for them.
  Each push invocation's idempotency key is
  `guardian-link:<linked_at_ms>:<sequence>`, so a retry after a transient
  failure deduplicates at the gateway.
- **Wakes.** The notifier runs when a source of a reason changes: a new
  readiness report, a new feature policy, or a write to the support
  thread; and when the link is made or revoked. Every `get_attention` runs the
  same detector first, so its answer is current. The notifier and an ask are
  serialized, so a reason both see mints one onset. It has no scan timer; the
  only timed wake is the retry of a failed send.
- **Delivery states.** A link is `pull`, or, while pushed, `active`,
  `inactive`, or `terminal`. A pull link has no hook and so no delivery to fail:
  it stays `pull` until the host unlinks or the app links again. The rest of
  this item is about pushed links. A transient failure is retried with the completion
  callback backoff. A definitive rejection (hook not found, expired or
  revoked, policy rejected) parks the link as `terminal` with the reason and
  clears the hook and the device key, so a terminal link admits no later
  call; the dashboard shows that the phone must be linked again,
  and the daemon sends nothing until it is. Max-uses and rate limiting are
  transient: the next tick after the window sends again. A send the gateway
  holds because the phone is inactive (`503 hook_target_inactive`: the provider
  rejected its token and the app has not re-registered) marks the link
  `inactive`; it is retried like any transient failure, the dashboard asks the
  host to open the Fedi app on the phone, and the next delivered notification
  makes the link `active` again. An outcome for a
  replaced phone's hook never touches the new link: every update is guarded
  on the link's `linked_at_ms`.
- **Lifetime.** A link has no end date. A pull link ends only when the host
  unlinks or the app links to another MG. For a pushed link, a gateway registration does not expire
  by age, only when the provider rejects its token
  ([SPEC-hook-invocation](../../push-gateway/specs/SPEC-hook-invocation.md)).
  The app re-registers whenever FCM issues a new token, and on start when its
  token differs from the one it last registered, so a rotation the provider made
  while the app was not running is caught when it next opens. A rejected
  registration is held for 30 days (the link is `inactive` meanwhile);
  re-registering in that time resumes delivery with no relink. The link ends
  when the host unlinks, when the app links to another MG, or 30 days after the
  provider rejected the phone's token without the app coming back, as after a
  reinstall. The gateway then answers the next invocation for good, the link
  parks as `terminal`, and the dashboard offers to reconnect the phone with a
  new code.
- **Unlink.** Only the host ends the link, with `RevokeGuardianLink` on the
  dashboard; the daemon then holds no device and no hook. The app has no
  unlink of its own; when it links to another MG it deletes the previous
  link's device key as soon as the new link commits, and revokes the previous
  hook at the gateway if that link was pushed. A pull MG never learns of the
  switch: its dashboard keeps showing the old phone, whose last check stops
  advancing, and no phone holds a key for its endpoint. A pushed MG learns at
  its next invocation of the revoked hook, which parks the link as `terminal`.

### Legacy push

`link_device`, from an app that predates asking, carries a hook URL under the
Manifold environment's push-gateway origin, else `PushGatewayUnusable`. The
app created the hook with its own fixed title and body, workflow
`guardian_link`, and no TTL, so it never expires. The daemon's invocation
carries no `data`: nothing about the host's seats, federations, amounts,
messages, or reasons leaves it. The delivered push still holds the gateway's
own `pg.*` fields, taken from the hook the app created; the app recognizes the
push by `pg.workflow`, not by an empty payload. The gateway's production cap is
six accepted invocations per hook per hour
([SPEC-abuse-limits](../../push-gateway/specs/SPEC-abuse-limits.md)).

The first `get_attention` over a pushed link, from an app updated since,
turns it to `pull` for good and in one write: the daemon drops the hook and
never invokes it again, and a push result that arrives afterwards changes
nothing. Reasons a push already told stay told and carry no onset, so the
phone is not alerted twice for them; a reason whose push was not delivered is
still untold, so that ask mints an onset for it. A link stored before device
keys has none, so it cannot ask and stays pushed until the phone links again.
New links never use a hook, so the gateway sees an MG's link only while an
old app's link lasts.

## Web UIs on the host

The linked device may open web UIs on the host the MG runs on, from anywhere,
over the same Iroh endpoint: the host's own dashboard (the umbrelOS or StartOS
web UI), to update the MG app or anything else the host offers there, and the
MG's own dashboard through the host's app proxy.

- **Targets.** The daemon holds a map from target to address, given by the
  platform package (`--forward-target NAME=ADDRESS`, repeated, or
  `FLEET_MANAGER_FORWARD_TARGETS` with commas) as seen from the MG's
  container. The caller names a target and never an address or a port.
  Without any target there is nothing to forward. The targets, in the order
  they are announced:

  | Target | What it is | umbrelOS | StartOS |
  | --- | --- | --- | --- |
  | `host-ui` | The host's dashboard | `10.21.0.1:80`, the app network's gateway | `10.0.3.1:80`, the container bridge |
  | `host-app-login` | The page where the host signs a browser in to one app | `10.21.0.1:2000` (umbrelOS 2.x) | none |
  | `mg-dashboard` | The MG's dashboard through the host's app proxy, behind the host's login | `10.21.0.1:<port>`, the MG app's `port` in its `umbrel-app.yml`: `8483` for `manifold-fedimint-guardian` | none |

  The MG dashboard is reached only through the host's app proxy, never on the
  MG's own listener, so the host's login guards it. umbrelOS sends a browser
  without a session for the app to `host-app-login`, which takes the umbrelOS
  password and hands the session back to the app's port; the app follows
  that round trip by the ports the MG announces. StartOS has no equivalent: it
  publishes a package's UI without a login of its own, and the MG guards that
  listener with its own generated password. A StartOS package therefore sets
  only `host-ui`. Adding a target is a new name here and in
  `ForwardTarget`.
- **Wire.** ALPN `fedi/fman/guardian-link-forward/1`. Once a connection passes
  the gate, the MG opens one unidirectional stream with its targets as JSON,
  `{"targets":[{"name":"host-ui","port":80},...]}`, at most 4 KiB, and
  finishes it. `port` is the target's port on the host, so the app can tell
  which target a page's link to another port of the host means; a caller
  skips names it does not know. Each bidirectional stream the caller opens
  starts with a header: the target name's length as one byte (1 to 32), then
  the name. After it the stream is one new TCP connection to that target, and
  bytes pass through unchanged both ways until each side finishes. The MG
  parses nothing past the header: the app speaks HTTP/1.1 on the stream, and a
  WebSocket upgrade continues on it. The host's own logins are the only
  authentication of what is said there; the MG adds and strips nothing.
- **Gate.** The MG serves a connection only from the endpoint id recorded at
  the current link, and only while both the guardian link is
  [on](#enabling-mobile-notifications) and the policy's
  `guardian_link_forward` flag is on. That flag is the forward's own switch:
  absent, it follows the Manifold environment's default, on in development and
  staging and off in production; off, it closes the forward and leaves
  notifications and recovery approval working. It closes any other connection
  with an application code before serving a stream: `1` not linked (also when
  nothing is linked, or the link predates recorded endpoints, so a stranger
  learns nothing else, whatever either flag says), `2` the guardian link or
  its forward is off, `3` no target. A connection
  already open is closed the same way when a relink, a revoke, a hook the
  gateway rejects for good (which ends the device key), or the policy makes it
  fail the gate.
- **Bounds.** At most 32 streams are open at once across all connections,
  which covers a browser's connections to a few origins plus its WebSockets;
  a stream beyond that is reset with code `2`. A stream whose header is
  malformed, names a target the MG does not serve, or does not arrive within
  five seconds is reset with code `3`. A stream whose TCP connection fails, or
  is not accepted within five seconds, is reset with code `1`. The MG does not
  bound bytes per stream: it does not parse requests, the only caller is the
  operator's own linked device, and the host's UIs are the operator's anyway.

## Enabling mobile notifications

The feature policy
([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md))
carries an optional `guardian_link` flag. The guardian link is on only while the
latest policy the MG admitted sets it to `true`, or, without an admitted
policy or a flag in it, its Manifold environment's default is on.
Development and staging default to on and production to off
([SPEC-manifold-environment](../../manifold-environment/specs/SPEC-manifold-environment.md)),
so test deployments need no publication and production needs Fedi to
publish `true`. A published `false` turns it off in any environment.

While it is off, `GuardianLink` reports `availability: "disabled"` and the
dashboard shows neither the Mobile notifications page nor its navigation item, so a
host does not learn the feature exists. `CreateGuardianLinkOffer` and
`TestGuardianLinkNotification` fail,
`link_device` and `link_device_without_hook` answer `InvalidInvite` even for
an offer made while it was on, `get_attention`, `get_attention_reasons` and
the social-recovery calls answer `NotLinked`, the forward refuses the linked device, and the notifier sends
nothing, mints no onset, and records nothing as told. A link stored while it was on is kept; when the flag
turns it on again, the next notifier pass tells the reasons current then.
`RevokeGuardianLink` works either way. When on, `availability` is `ready`,
with or without a push-gateway origin: linking needs none.

The link is one row (`guardian_link`) in the daemon's database, with the
linked device's endpoint id, its delivery state, the reasons told, the latest
onset, the reasons answered with their onsets, and when the phone last asked;
the open offer is memory only and does not survive a restart. The admin verbs `GuardianLink`,
`CreateGuardianLinkOffer`, and `RevokeGuardianLink` are the dashboard's whole
surface ([SPEC-admin-socket](./SPEC-admin-socket.md)). The dashboard has no
test notification: the MG cannot reach a phone that asks, so the dashboard
shows when it last asked instead, and claims no more than that, since the MG
cannot tell whether that phone still asks. `TestGuardianLinkNotification`
stays on the admin surface for dashboards that predate asking: it invokes a
pushed link's hook once, serialized with the handoff, and fails for a link
that asks without reaching the gateway.
