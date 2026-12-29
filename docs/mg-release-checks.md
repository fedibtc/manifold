# Manifold Guardian release checks

`scripts/test-mg-release.py` qualifies a published Manifold Guardian image
before it goes anywhere else. Run it on the image you will pin, after the
image is published and before any store PR (Start9, Umbrel) is opened.

```bash
pin=$(nix-instantiate --eval --raw -E '(import ./npins).nixpkgs')
nix-shell --pure -I "nixpkgs=$pin" --run 'unset NIX_SSL_CERT_FILE; TMPDIR=/tmp scripts/test-mg-release.py NEW_SHA PREVIOUS_SHA'
```

Run it from a `fedibtc/manifold` checkout of the new image's commit. Replace
`NEW_SHA` and `PREVIOUS_SHA` with the full commit hashes of the published
`ghcr.io/fedibtc/manifold-fman` images: the release candidate and the release
it replaces. The script copies
`fleet-manager` and `fman-cli` out of both images through the registry API
(Docker is not needed) and builds `fa-cli`, which the image does not ship,
from the checkout.

## What it runs

First, always:

- `image-amd64` and `image-arm64`: compares the published image with the
  previous one, for each architecture. The version label must be the
  checkout's version; environment, volumes, working directory, user and
  exposed ports must not change; and neither the compressed size nor the
  number of layers may grow by more than 25%, because a sudden jump means that
  build inputs, such as the crate sources, ended up in the image. If one of
  these changed on purpose, say so in the release's record.
- `in-place`: on the data directory of an MG that is not set up yet, against
  staging, starts the previous image's `fleet-manager`, then the new one, then
  the previous one again. The new one must accept the right dashboard password
  and refuse a wrong one, apply its migrations and log no warnings. The row
  lists the new `migrations`, and `can_go_back` says whether the previous
  release still starts afterwards. The release notes must agree with it.

Staging, with the real Iroh relays and no funds:

- `--rounds` (default 5) federations of `--guardians` (default 10) fresh MGs
  from the new image form against the staging Manifold environment, with
  `fa-cli create-from-codes`, one after another. Forming a federation is the
  check.

Local regtest (defe bitcoind, local Iroh, coins mined locally).

First `stored-data`: guardians of the previous image with formed seats, a wallet
and an unfinished payout go on with the same data on the new image. Restoring a
backup is not covered. If the release changes the backup format, test that
separately.

Then the `release_upgrade_mixed_restart_and_payments_under_defe` E2E test, with
three federations of `--guardians` MGs, one after another:

- `upgrade`: formed on the previous image; every MG is stopped and started on
  the new image with the same data.
- `restart`: then one MG of that federation restarts.
- `partial-upgrade`: formed on the previous image; half the MGs move to the
  new image.
- `mixed`: half the MGs on each image form the federation.

After each change the federation must keep finishing sessions, and
`upgrade`, `partial-upgrade` and `mixed` must take payments: an on-chain
deposit into one client, e-cash sent to a second client that redeems it, and
an on-chain withdrawal by the second client. Lightning is not covered.

## Pass rule

The script prints one table and exits non-zero unless every row passes:

- a staging formation forms within `--formation-timeout` (default 300 s,
  normally well under a minute, retries included) with no DKG restart and no
  Iroh idle timeout in any MG log. If an MG that just started is not yet
  reachable when `fa-cli` grants seats, before any DKG starts, the script asks
  again up to 3 times, 15 s apart, and reports `grant_retries`;
- after each regtest change, a quorum of guardians including every guardian
  on the new image finishes a new session within 300 s (guardians still on
  the previous image that lag are listed, not failed), and every payment
  step completes, with exactly the 100,000 sat withdrawn reaching bitcoind;
- both regtest tests exit 0 and the second one reports all four rows.

The new and previous commits must differ.

`--skip-staging` and `--skip-regtest` leave out one half. With both, only the
image and `in-place` checks run, which takes about two minutes and builds
nothing. `--only-stored-data` runs that one regtest test and nothing else, for
images of any two releases.

The script prints the image as `<commit>@<index digest>`. That digest must be
the one the image build reported, and the one the stores pin.

Guardians skip releases, so repeat the run with `--skip-staging` for each older
release that many of them still run.

## One federation at a time

The script and the test run one federation at a time and stop every MG and
its fedimintd children before the next one starts. Each fedimintd opens Iroh
endpoints with many UDP sockets, so a 10-guardian federation holds thousands
of them. Several federations at once can use up the file descriptors of a
user-mode network proxy, such as the one in a container or sandbox, and take
down that host's networking. Keep it sequential unless the host has no such
limit.

## Runtime

About 15 minutes on a 96-core host with warm build caches: each
staging formation takes about a minute including MG start-up and teardown,
the two regtest tests about 7 minutes, plus image download and builds. A
formation that hangs uses its full `--formation-timeout`, so a failing
image takes longer (5 hung rounds took 23 minutes).
Logs and downloaded binaries stay in the work directory the script prints.
If `/tmp` disallows execution, set `TMPDIR` in the command to a private
directory that permits it. Remove the work directory after reviewing the logs.
