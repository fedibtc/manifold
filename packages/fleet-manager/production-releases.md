# Production MG releases

Production releases are prepared manually in the packaging repositories,
[getumbrel/umbrel-apps](https://github.com/getumbrel/umbrel-apps) for Umbrel and
[Start9-Community/manifold-fedimint-guardian-startos](https://github.com/Start9-Community/manifold-fedimint-guardian-startos)
for StartOS. Manifold images are published
[for a chosen commit](../../README.md#image-publishing); a push to `master`
publishes nothing, and publishing does not trigger platform releases.

1. Choose a `fedibtc/manifold` commit with published images, not a commit from
   another repository. The pin is `<full commit>@sha256:<index digest>`, with the
   digest from the successful build, because GHCR lets a tag be moved.
2. Run the release checks in [`docs/mg-release-checks.md`](../../docs/mg-release-checks.md)
   on that image against the previous release's image, and continue only if
   they pass. They pull by tag, so check that the tag still resolves to the pinned
   digest. They do not replace the stored-data qualification below.
3. In the Umbrel repository, update the production image pin, bump the app
   version, and write release notes. Publish the reviewed store update.
4. In the StartOS repository, update the production image pin to the same
   commit and digest, bump the package version, and write release notes. Build and publish
   the signed packages through that repository's release process.

Record the exact image commit in both packages' release notes. Never replace a
released version with a different image. Keep staging apps and their data
separate. Production requires local platform-managed Bitcoin Core on mainnet.
Push notifications are optional; telemetry still registers with the collector
in the authenticated production setup-payment policy.

## Stored-data baseline

Project-wide API and persisted-format compatibility is governed immediately by
[`GATE-production-compatibility`](../../specs/GATE-production-compatibility.md).
The first production release's source commit, recorded in each package's image
pin and release notes, identifies the exact supported persisted formats shipped
in that release.

The baseline includes the complete SQLite migration set (`0001_initial.sql`
and `0002_wallet_origin.sql` at this writing), serialized values within SQLite,
Nostr backup document version 1, wallet and guardian databases from the pinned
Fedimint release, and their data-directory layout. Git at that source commit
preserves the exact schemas, readers, serializers, and dependency pins.

Later SQLite changes add migrations; never edit an applied migration. Changes
to serialized records or backup formats need versioned readers or a migration
that preserves the baseline data. Upgrades must be tested with a populated
previous-release data root, including identity, formed seats, wallet balances,
and unfinished payouts. Test backup restoration when its format changes.
Do not publish a release requiring uninstall, reset, or re-onboarding to update.

In-place downgrades are not promised. Before an update, preserve one stopped,
complete data root containing SQLite, wallets, and guardian state. Restoring
only part of it is unsupported; Nostr recovery alone does not preserve wallet
balances. Clear restored safe-event journals before restarting a whole-volume
restore, as required by the secure-deployment contract.

The first platform update/restore qualification is release work, not proof
provided by the packaging build. Any required migration or change to platform
backup behavior needs its own reviewed scope before shipping production.
