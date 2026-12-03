# SPEC-guardian-link: the operator's Fedi app linked to an MG

## Record justification

The link is a contract between three code bases: the MG daemon
(`mg-core::guardian_link`, wire types in
`crates/service-manifold-guardian/src/guardian_link.rs`), the Fedi push gateway
([SPEC-hook-invocation](../../push-gateway/specs/SPEC-hook-invocation.md)),
and the Fedi app (repository `fedibtc/fedi`), which creates the hook and
parses the link URI. No local artifact can own what the app and the daemon
must agree on.

## Contract

An MG operator links one Fedi app installation to their MG so the daemon
can push a notification when the fleet needs the operator's attention, and so
the operator can approve members' social recoveries from the phone. The
daemon never calls the phone: it invokes a push-gateway hook the app created,
exactly as it invokes an FI's DKG completion hook, and answers the phone's
calls.

- **Link offer.** The dashboard (`CreateGuardianLinkOffer`) mints a 32-byte
  secret the daemon keeps in memory for ten minutes and shows as the URI
  `manifold:guardian-link?v=1&fman=<nostr hex>&node=<iroh endpoint id>&env=<manifold environment>&secret=<hex>`,
  rendered as a QR code. The scheme is Manifold's own, so the code names no
  particular app. A new offer replaces the open one. The secret is
  consumed by the first successful `link_device`; a wrong, used, or expired
  secret is one coarse `InvalidInvite`. The operator may link only through
  the dashboard; nothing on the FI RPC surface creates an offer.
- **Transport.** The app dials the MG's Iroh endpoint with ALPN
  `fedi/fman/guardian-link/1`, the `node` of the URI; Iroh authenticates that
  endpoint. The app takes the `fman` key from the URI as given, to name the
  guardian: nothing binds it to `node`, because the URI comes from the host's
  own dashboard and a wrong name can only mislabel the link, which then
  carries only the fixed alert.
- **Device key.** Iroh authenticates the phone's endpoint too: `link_device`
  stores the endpoint id the call came over as the link's device key, and
  every later call is admitted only over a connection from that endpoint, else
  `NotLinked`. The app dials from an endpoint whose secret key it generates
  at random for that link and keeps with it, so linking another MG discards
  the old key. The request itself names no key, so an app that predates device
  keys links unchanged but cannot use the later calls, and a link stored
  before this release has no device key: that phone links again. One device
  is linked at a time: `link_device` replaces the previous device and its key.
- **Hook.** `link_device` carries a hook URL under the Manifold
  environment's push-gateway origin, else `PushGatewayUnusable`. The app creates
  the hook with its own fixed title and body, workflow `guardian_link`, and
  no TTL, so it never expires. The daemon's invocation carries no
  `data`: nothing about the host's seats, federations, amounts, messages, or
  reasons leaves it. The delivered push still holds the gateway's own `pg.*`
  fields, taken from the hook the app created; the app recognizes the push by
  `pg.workflow`, not by an empty payload. The gateway's production cap is six
  accepted invocations per hook per hour
  ([SPEC-abuse-limits](../../push-gateway/specs/SPEC-abuse-limits.md)), and
  that is the cadence this design accepts: every notification is one generic "look at your dashboard". The
  app shows no guardian status of its own; the dashboard is where the host
  sees why.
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
  (below the policy's `min_mg_version`), and `uptime_check_failed`. Then
  `update_recommended`, when this release is below the feature
  policy's `recommended_min_mg_version`
  ([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)),
  and `support_message`, an unread Fedi support message. Before the first
  readiness run no check counts as failing. The operator's test notification
  carries no reason.

- **Edge triggering.** The daemon notifies when a reason is present that the
  device has not been told about, sending one invocation for all current
  reasons. It remembers the reasons it told; a reason that clears is
  forgotten so its return is notified again. A reason that stays set is not
  repeated, so a recommended update is told once until this MG reaches it.
  A source not read yet since the daemon started (no readiness report or no
  policy yet) is unknown, not cleared, so a restart does not tell its reasons
  again.
  Each invocation's idempotency key is
  `guardian-link:<linked_at_ms>:<sequence>`, so a retry after a transient
  failure deduplicates at the gateway.
- **Wakes.** The notifier runs when a source of a reason changes: a new
  readiness report, a new feature policy, or a write to the support
  thread; and when the link is made or revoked. It has no scan timer; the
  only timed wake is the retry of a failed send.
- **Delivery states.** A transient failure is retried with the completion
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
- **Lifetime.** A link has no end date. A gateway registration does not expire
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
  unlink of its own; when it links to another MG it revokes its previous
  hook at the gateway and deletes the previous link's device key as soon as
  the new link commits. The previous MG learns of the switch only at its next
  invocation of the revoked hook, which parks the link as `terminal`; until
  then it still lists the old endpoint, which no phone holds a key for.

## Enabling mobile notifications

The feature policy
([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md))
carries an optional `guardian_link` flag. The guardian link is on only while the
latest policy the MG admitted sets it to `true`, or, without an admitted
policy or a flag in it, its Manifold environment's default is on.
Development and staging default to on and production to off
([SPEC-manifold-environment](../../manifold-environment/specs/SPEC-manifold-environment.md)),
so test deployments need no publication and production waits for Fedi to
publish `true`. A published `false` turns it off in any environment.

While it is off, `GuardianLink` reports `availability: "disabled"` and the
dashboard shows neither the Mobile notifications page nor its navigation item, so a
host does not learn the feature exists. `CreateGuardianLinkOffer` and
`TestGuardianLinkNotification` fail, `link_device` answers `InvalidInvite`
even for an offer made while it was on, the social-recovery calls answer
`NotLinked`, and the notifier sends nothing and records nothing as told. A link stored while it was on is kept; when the flag
turns it on again, the next notifier pass tells the reasons current then.
`RevokeGuardianLink` works either way. When on, `availability` is
`no_push_gateway` in an environment without a push-gateway origin
(development, unless a local gateway is named), else
`ready`.

The link is one row (`guardian_link`) in the daemon's database; the open offer
is memory only and does not survive a restart. The admin verbs `GuardianLink`,
`CreateGuardianLinkOffer`, `RevokeGuardianLink`, and
`TestGuardianLinkNotification` are the dashboard's whole surface
([SPEC-admin-socket](./SPEC-admin-socket.md)).
