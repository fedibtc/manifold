# SPEC-manifold-environment: canonical deployment profiles

`fedi-decentralized-manifold-environment` owns the environment names and the
public, immutable configuration that independently released Manifold
components resolve from them. It is a synchronous, network-free,
storage-free, browser/WASM-safe leaf crate.

## Record justification

The profile definition and its coordinated use by FA, MG, FLIP, and telemetry
consumers form one distributed deployment contract that no consumer owns alone.

`ManifoldEnvironment` accepts `development`/`dev`, `staging`, and
`production`/`prod`. It has no `Default`; production-capable programs require
an explicit value, while development-only `fa-cli` explicitly supplies its own
development default.

Each value resolves to a `ManifoldEnvironmentProfile` containing:

- its environment identity;
- a non-empty ordered, deduplicated set of typed canonical Nostr relay URLs;
- one or more typed PeerBadge issuer identity public keys;
- a PeerBadge minimum trust level;
- separate optional publisher pins for setup payments (37707) and feature policy
  (37710);
- at most one complete single-sig `BtcDepositor` Guardian Verification Fee
  account;
- at most one typed Fedi support public key, the identity MG operators chat
  with over NIP-17 private messages
  ([SPEC-mg-support-chat](../../mg/specs/SPEC-mg-support-chat.md));
  development and staging use known-secret placeholders and production has
  none yet;
- the Bitcoin network on which the environment forms federations;
- an optional typed public default Esplora URL;
- an optional push-gateway origin, where that environment's Fedi app creates
  hooks and so the only origin MGs invoke callbacks under: the staging and
  production gateways, and none in development unless
  `MANIFOLD_DEV_PUSH_GATEWAY_ORIGIN` names a local one (loopback HTTP
  allowed); and
- for development and staging only, the committed complete `IssuerSecretKeys`
  JSON of the environment's placeholder issuer (`test_issuer_secret_keys()`;
  `None` for production); and
- one identity-signed public `IssuerAuthority` document per configured issuer
  (`pinned_issuer_authorities()`); and
- whether MGs start guardian transfers when the effective feature policy omits
  the flag (`ManifoldEnvironment::guardian_transfer_v2`): on in development and
  staging, off in production. A published `guardian_transfer_v2` flag always
  wins ([SPEC-guardian-transfer](../../mg/specs/SPEC-guardian-transfer.md#enabling-transfer)).
  Current readers ignore the retired `guardian_transfer` field. Publishers
  must never set it to `true` in production: older readers use it to enable
  the incompatible old `TransferSeat` shape; and
- whether MGs offer the guardian link (mobile notifications and the forward
  to web UIs on the host) when the effective feature policy omits the flag
  (`ManifoldEnvironment::guardian_link`): on in development and staging, off
  in production. A published `guardian_link` flag always wins
  ([SPEC-guardian-link](../../mg/specs/SPEC-guardian-link.md#enabling-mobile-notifications)); and
- whether MGs serve the guardian link's forward to web UIs on the host when
  the effective feature policy omits the `guardian_link_forward` flag
  (`ManifoldEnvironment::guardian_link_forward`): on in development and
  staging, off in production. A published flag always wins, and the forward
  also needs the guardian link on
  ([SPEC-guardian-link](../../mg/specs/SPEC-guardian-link.md#web-uis-on-the-host)); and
- whether MGs offer bring-your-own guardians (setup without a badge, and
  creating guardian codes) when the effective feature policy omits the
  flag (`ManifoldEnvironment::badgeless_mg`): on in development and staging,
  off in production. A published `badgeless_mg` flag always wins, so
  production turns it on without a release
  ([SPEC-admin-socket](../../mg/specs/SPEC-admin-socket.md#onboarding-is-the-first-thing-this-socket-serves)).

The profile derives the FA empty-backup read quorum as a strict majority of
its canonical relay URLs (one of one in staging, two of three in production);
development relay overrides follow the same rule.

A change to an environment's relay, issuer identity or authority, committed
issuer secret, PeerBadge minimum trust level, setup-payment publisher, Guardian
Verification Fee account, Bitcoin network, default Esplora, or default
guardian-transfer mapping is a change to the release itself: components that
read the changed value must be rolled out together, because a mixed rollout
can make them disagree while they show the same environment name. Each
component's release version identifies the mappings it carries; there is no
separate profile version. MG and FLIP log the selected environment at normal
startup, and the opaque verifier passed into FA and FLIP and the concrete
verifier constructed by push-gateway and the cloud MG telemetry collector
expose it to embedding diagnostics.

Development and staging use `wss://relay-staging.dev.fedibtc.com`.
Production uses, in order, `wss://relay.dev.fedibtc.com`,
`wss://relay.primal.net`, and `wss://relay.nostr.net`.
Development and staging have distinct unsafe test issuer identities despite
sharing relay routing. Each commits its issuer's complete secret — identity
and PBRSA issuance key — and the authority document signed with it as
repository fixtures, so every repository-built issuer signs under one
canonical authority and PeerBadge verifiers pin the committed document
instead of trusting the newest replaceable kind-37703 event
([SPEC-peer-badge-verifier](../../peer-badge-verifier/specs/SPEC-peer-badge-verifier.md)).
The staging secret fixture must be the
deployment's previously canonical key file — copied, never regenerated — or
credentials issued before the fixture landed stop verifying; no in-repo test
can enforce that against the deployment, so fixture replacement is a
review-time obligation. Production commits no issuer secret. It pins one
issuer-supplied signed public authority per configured identity, so relying
components do not accept a relay event as an issuance-key or revocation-route
replacement.

Development forms regtest federations and has no public default chain backend.
Staging forms Mutinynet federations: Fedimint receives the generic `signet`
network value and uses `https://mutinynet.com/api/` as the public default
Esplora backend. Production forms Bitcoin-mainnet federations and has no public
default backend; deployments must supply their operator-owned Bitcoin Core
connection. A consumer may replace a default Esplora route with Bitcoin Core,
but it must not replace the environment-owned network. Moving an environment
to a different chain is a data-incompatible environment change, not an
operator override.

Production carries personal PeerBadge issuer keys, each secret held
individually by its owner rather than by the deployment. They are listed in
trust-roster order and stored as x-only hex alongside the `npub` encoding of
each key. The matching public authority documents are stored in the same order
and fix each issuer's issuance key and revocation locations for the release.
Production must never receive a generated or known-secret placeholder.
`PeerBadgeVerifier` construction still fails closed when an environment's
issuer list is empty, so removing the last production issuer disables
production verification rather than widening trust. Changing the production
roster or an authority ships in a coordinated component release, never a runtime or operator-supplied value. Replacing an
authority changes the issuance key accepted for that issuer and makes badges
signed by the previous issuance key unverifiable in the new release.

Every environment requires an authenticated `fedi-trust-score-v1.0`
PeerBadge trust level of at least `9`, admitting the schema range `9..=12` as
Trusted-or-higher. The external credential app's exact-9 tier label is display
metadata; Manifold treats the numeric schema value as an ordered relying-party
minimum, as recorded in
[REQ-mg-trusted-peer-badge](../../../specs/REQ-mg-trusted-peer-badge.md).
This is relying-party policy rather than credential-schema validation: lower
schema-valid levels are authentic credentials but are not admitted by FA,
FLIP, push-gateway guardian telemetry, or the cloud MG telemetry collector.
Keeping the minimum in the
environment profile makes policy changes explicit coordinated profile
revisions rather than consumer-local thresholds.

`setup_payment_publisher()` returns the identity that authenticates
kind-37707 setup-payment federation publications
([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)).
This section is the canonical statement of the single-publisher rule and the
publisher resolution precedence; other documents summarize and link here.
Each deployment deliberately trusts exactly one publisher at a time, never a
list: the publication is one authoritative federation list, and multiple
concurrently trusted publisher keys would create list-merge ambiguity
between differing signed lists.

The profile value is the only resolution source outside development.
`profile()` resolves development-only overrides inside this crate: in the
Development profile, `MANIFOLD_DEV_NOSTR_RELAYS` (whitespace- or
comma-separated relay URLs), `MANIFOLD_DEV_SETUP_PAYMENT_PUBLISHER` (a
Nostr public key), and `MANIFOLD_DEV_PUSH_GATEWAY_ORIGIN` (a local gateway's
origin) replace the built-in defaults, letting local harnesses point
components at leased test relays and test publisher keys without any
per-binary CLI surface. In Staging and Production, `profile()` fails when
any of them is set rather than silently ignoring or honoring it — no
deployed binary can have its relay routing, trust root or push gateway redirected through
the environment. The Fedi app likewise consumes the profile default only —
end-user devices carry no trust-root override surface, the same rule that
keeps the issuer channel shrink-only. Rotation, routine or emergency, ships a
new profile default in a component release.

Development and staging carry distinct unsafe test publisher identities,
also distinct from the issuer identities. Production pins its
deployment-owned publisher.

`guardian_verification_fee_account()` returns the one-weight Guardian
Verification Fee account in the fixed Manifold recipient policy. Development
and staging carry distinct unsafe known-test accounts. Production pins its
deployment-owned account.

The canonical relay list does not itself define consumer policy. PeerBadge
verification uses it only when resolving an unpinned authority; canonical
profiles pin every authority and take revocation routing from those signed
documents. MG uses the canonical relays for advertisement,
HolderAuthorization discovery, and setup-payment publication refresh
(currently through the first listed relay).

Tests pin parsing/display aliases, exact relay ordering, development/staging
sharing, the minimum PeerBadge trust level, distinct test issuer identities,
distinct test publisher identities
disjoint from the union of the development and staging issuer identities,
distinct full development/staging Guardian Verification Fee accounts, the
exact production identities and their disjointness from every known-secret
placeholder, the
exact environment-to-Bitcoin-network mapping, the
Mutinynet staging Esplora default, and the production publisher, Guardian
Verification Fee account, and intentionally absent production chain-backend
default.

The feature-config author is independent of the setup-payment author. With no
pin, readers continue to use the legacy publication. Only Development accepts
`MANIFOLD_DEV_FEATURE_CONFIG_PUBLISHER`; it must differ from the resolved
payment publisher. Neither Staging nor Production accepts a runtime feature
key. See [SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)
for activation and precedence.
