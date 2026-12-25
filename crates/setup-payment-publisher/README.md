# Setup-payment publisher

This production-only tool signs and publishes the complete kind-37707 policy
defined by [`SPEC-setup-payment-federations`](../../specs/SPEC-setup-payment-federations.md).
Copy `example-policy.json` and replace every placeholder; the committed template
is deliberately invalid so it cannot be published unchanged.

Obtain `--expected-publisher` independently, out of band from the secret-key
source. Build the reproducible tool with `nix build .#setup-payment-publisher`.
The secret is never accepted through argv or an environment variable.

For the first publication, after confirming out of band that no earlier receipt
or publication exists:

```console
password-manager read tsp-publisher-key | \
  nix run .#setup-payment-publisher -- publish \
    --content policy.json \
    --expected-publisher <hex-or-npub> \
    --first-publication \
    --receipt signed-event.json
```

For every update, supply the current published event as the previous receipt.
Fetch the kind-37707 event with the publisher's key as author and `d` tag
`setup-payment-federations` from `wss://relay.dev.fedibtc.com`, the
Fedi-operated canonical relay, save its JSON, and check that its content is the
policy you expect:

```console
password-manager read tsp-publisher-key | \
  nix run .#setup-payment-publisher -- publish \
    --content policy.json \
    --expected-publisher <hex-or-npub> \
    --previous-receipt previous-signed-event.json \
    --receipt new-signed-event.json
```

The previous receipt is the publisher high-water mark. The tool checks it
against every Production relay before loading the secret, and refuses it if any
relay holds a newer event. Keep the new receipt until every relay has verified
it. Publishing an empty stop-set additionally requires `--allow-empty-stop-set`.
Exactly one publish or republish operation for this key may run at a time across
all custodians and hosts; custodians agree with each other before each run.
Relay preflight is not a distributed lock.

If one relay fails after the receipt is saved, retry the same signed event
without the secret:

```console
nix run .#setup-payment-publisher -- republish \
  --receipt signed-event.json \
  --expected-publisher <hex-or-npub>
```

The following flags in this payment publication affect legacy readers and
readers without an admitted feature snapshot. Once a reader admits kind 37710,
publish feature changes at that independent address instead. Changes to these
fields in kind 37707 no longer affect that reader's feature policy.

To let MGs start direct-proof guardian transfers, set
`"guardian_transfer_v2": true` in the policy file; set `false` to stop new
transfers. If you omit the flag, each environment's default applies: on in
development and staging, off in production. MGs continue transfers they
already stored regardless of the flag.

To turn on the MG's mobile notifications (guardian link), set `"guardian_link": true` in the policy
file; set `false` to hide it again. If you omit the flag, each environment's
default applies: on in development and staging, off in production.

To turn on the guardian link's forward to web UIs on the host, set
`"guardian_link_forward": true` as well; set `false` to close the forward while
notifications and recovery approval keep working. If you omit it, each
environment's default applies: on in development and staging, off in
production.

To turn on bring-your-own guardians on MGs (setup without a badge, and creating
guardian codes), set `"badgeless_mg": true` in the policy file; set
`false` to stop offering them. If you omit the flag, each environment's
default applies: on in development and staging, off in production. With it
off, codes already issued and unused stay listed so the operator can revoke
them.

The bundled fedimintd's switches are optional and off when omitted
([SPEC-setup-payment-federations](../../specs/SPEC-setup-payment-federations.md)):
`"aleph_idle_round_delay_ms"` (1 to 900) slows idle consensus rounds,
the kill switches `"iroh_legacy_timeouts": true` and
`"walletv2_legacy_vote_delay": true` restore fedimint 0.12 behaviour, and
`"p2p_sequential_frame_reads": true` makes seats read one p2p message from a
peer at a time again. A running MG applies a change of any of them to its
running seats at its next policy poll, without restarting them.

`"seat_runtime"` chooses how MGs run their seats: `"per_process"` (the default
when omitted) runs each seat's fedimintd as its own process, and
`"single_process"` runs every seat in one seats-host process, and
`"single_process_shared_db"` also keeps every seat's database in one shared
RocksDB. An MG applies a change at its next policy poll, without a restart:
it stops its seats' guardians, moves each seat's database between its own
RocksDB and the shared one as needed, and starts them again. An MG release
that does not know the value runs its seats per process; one before
`"single_process_shared_db"` cannot start a seat whose database it moved, so
set another value and let the MGs switch before downgrading. A switch can
leave a seat in the shared store, when its move back fails (for example on a
full disk); the MG then runs it from there and tries again at its next start.
If putting it back fails too, for example because its directory cannot be
written, that seat does not start until a later start moves it.
Downgrade an MG only once `<data dir>/seats/shared` no longer exists: the MG
deletes it, and logs `Deleted the shared seat store: no seat uses it`, when
every seat is back on its own database.

To run the seat runtime on a share of MGs, give it a schedule under
`"rollout"`, for example
`"rollout": {"seat_runtime": [[1795000000, 0], [1795086400, 10]]}`: each point
is a Unix time in seconds and the percentage of MGs (0 to 100) that run the
published `"seat_runtime"` then; the others run per process. Between points
the percentage moves linearly, before the first point it is the first
point's and after the last point the last point's. Each MG selects itself
with a private random draw, so a higher percentage adds MGs and a lower one
removes them; a publication cannot pick MGs. Without a schedule, every MG
runs the published runtime.

Every change of a schedule must start from the percentage the previous
publication gives the feature at the new event's timestamp, which the tool
checks to within one point. A new schedule starts at 0, except
`seat_runtime`'s, which starts at 100 when the previous publication named a
runtime other than `"per_process"`. Naming such a runtime without a schedule
is a jump to 100. To pause, publish one point at the current percentage; to
speed up, slow down or roll back, start a new ramp from it, for example
`[[now, 40], [now + 1800, 0]]` to bring it back to no MG over half an hour.
MGs that lose their relays keep following the last schedule they hold, so
publish ramps of at most about a day and extend them with later
publications. `--allow-rollout-jump` acknowledges a larger step, which
switches that share of MGs at once.

To stop MGs from starting new ecash payouts, set `"ecash_payouts_disabled": true`
in the policy file; set `false` or omit the field to allow them again. A running
MG applies the change at its next policy poll, without a restart. Lightning
payouts keep working, and operators can still see and reclaim ecash payouts
already issued. MG releases before ecash payouts ignore the field.

The retired `guardian_transfer` field must never be set to `true` in production.
MG 0.1.9 and older FA transfer readers use it to enable the incompatible old
`TransferSeat` shape; they ignore the new flag and stay off in production
when the retired field is absent. This publisher no longer accepts the
retired field.

Before enabling the new flag in production, upgrade both source and destination
MGs and set `min_mg_version` to the first release with the new shape. MGs
that understand this minimum stop advertising new seats when below it;
older readers may still advertise, so endpoint upgrades remain required.
The minimum version is not a protocol
handshake and does not recover existing mixed-version transfers. To recover
those transfers, upgrade both endpoints. See
[Enabling transfer](../mg/specs/SPEC-guardian-transfer.md#enabling-transfer).

To stop MGs below a release from advertising new seats, for versions that
understand the minimum, set
`"min_mg_version": "0.1.9"` (a SemVer release no newer than `fman_version`).
Those MGs keep running their seats and show that an update is needed; their
uptime is not affected. Omitted, there is no minimum.

To make a new MG prove its own uptime before it sells new seats, set
`"min_uptime_history_days": 7` (0 to 30). MGs from 0.1.26 on then judge the
slots they have recorded, without the 95% head start new uptime histories
otherwise get, and sell no new seat until their history is that many days
long. An MG that was at least that old when it upgraded to 0.1.26 counts as
proven and only has to meet `min_uptime_percent`. Guardian codes are not
affected. Omitted or 0, there is no wait.

MGs from 0.1.16 on stop taking new seats while their seats keep waiting for
CPU, disk or memory. Omitted, `max_pressure_percent` means
`{"cpu": {"6h": 15, "3.5d": 10}, "io": {"6h": 25, "3.5d": 15}, "memory": {"6h": 70, "3.5d": 70}}`: each value is
the highest percent of wall time (1 to 100) during which a task of the MG's
cgroup may have stalled on that resource (Linux PSI `some`), as a moving
average with a 6-hour or a 3.5-day time constant. Set only the windows to
change; the rest keep these values. An MG over any maximum, or that cannot
read its pressure, stops advertising and quoting new seats. It keeps running
its seats, and its uptime is not affected. MGs journal their averages and
maximums, so tune the values from the seat readiness telemetry.

MGs from 0.1.16 on measure their CPU capacity once, as a score of the MG's
CPU benchmark in iterations per second summed over all CPUs, and journal it
as `cpu_iterations_per_sec` (with `cpu_count` and
`cpu_single_core_iterations_per_sec`) in the `seat capacity` telemetry. To
limit seats by CPU, set `"seat_cpu_iterations_per_sec": 40` (from 1 to
100,000): each MG then sells no more than its score divided by that budget,
rounded down. Omitted, there is no CPU limit, and nothing defaults it; set it
from the telemetry.

To ask operators below a release to update without stopping their sales, set
`"recommended_min_mg_version": "0.2.0"` (also no newer than `fman_version`).
An MG below it sends its linked phone one notification. Omitted, nothing is
recommended.

When a release fixes a security problem operators must act on, also set
`"security_min_mg_version": "0.2.0"` (no newer than `fman_version`). An MG
below it tells its linked phone that a security update is due, reminds it once
a day later, and says so on its dashboard. MGs that predate the field ignore
it, so raise `recommended_min_mg_version` with it.

MGs whose operators set a monthly data budget sell only the seats that
budget covers, at the network data one seat uses. To change that figure from
its default of 65, set for example `"seat_monthly_data_gb": 60`, in GB (10^9
bytes) per 30 days, from 1 to 10,000. Derive it from the fleet's
`fm_peer_transport_bytes_total`, transmitted plus received.

MGs from 0.1.17 on also sell no more than their data filesystem's size
divided by the disk one seat needs, which stands in for drive wear. To change
that figure from its default of 80, set for example `"seat_disk_gb": 100`, in
GB (10^9 bytes), from 1 to 100,000. Tune it from the fleet's
`cgroup_block_write_bytes` and `data_filesystem_bytes` in the `cgroup
resource sample`.

MGs from 0.1.20 on reserve `"seat_memory_budget_mib_v3"` MiB of available
memory per seat, from 256 to 16,384, default 1,024. They ignore
`"seat_memory_budget_mib_v2"`, which MGs from 0.1.16 to 0.1.19 read, and
`"seat_memory_budget_mib"`, which older MGs read; those default to 1,229.
Set each field for the releases it should reach.

MGs from 0.1.20 on whose data filesystem is btrfs divide by a figure of its
own, `"seat_disk_gb_btrfs"`, default 160, with the same bounds. Older MGs
apply `seat_disk_gb` on btrfs too. Compare the fleet's writes per seat within
one `data_filesystem` kind when tuning either figure.

MGs from 0.1.23 on unlock seats gradually: an MG sells no more than the
seats it ran when it first started 0.1.23, plus `"seat_unlock_start_seats"`
(default 3), plus `"seat_unlock_per_week"` (default 3) for each whole week
since. Both are from 0 to 256. A rate of 0 holds every MG at
its start; a start of 256 turns the ramp off. MGs journal the limit as
`unlock_max_seats` in the `seat capacity` telemetry.

The JSON file is the shared wire object, not a tool-specific schema. Rebuild
after protocol changes; the golden serialization test forces additions or
serialized defaults to be reflected in operator policy files. Older consumers
that admit unknown fields ignore the new flag; only the initial release
rejects fields it does not know.

## Testing

Pure tests use fake relay operations and never contact Production. The ignored
real-relay test uses an exclusive local `defe` lease; see [`testing.md`](./testing.md).
