# ARCH-manifold-guardian-seat-processes: Seat hosting

## Subprocess model

By default (`seat_runtime` = `per_process`, [Seats host](#seats-host) for
the alternative) each seat's `fedimintd` runs as a separate OS process
spawned directly by the daemon — never inside the daemon's own process, not containerized,
not delegated to an init system. Target hosts (Start9/Umbrel, bare VPS)
cannot be assumed to have a container runtime; a process boundary
isolates crashes; and destroying a seat's state is a directory delete.
There is no kernel-level sandboxing between seats. The bundled, pinned
`fedimintd` is consequently a trusted MG TCB component; the process boundary
isolates lifetime and crashes but does not contain a malicious child. This is an
accepted defense-in-depth residual under the single-tenant host model
([ARCH-manifold-guardian](./ARCH-manifold-guardian.md) *Trust boundaries*), not a reason
to weaken the separate host, operator, storage, or network boundaries.

The program spawned is the daemon's own binary: fedimintd is linked into
it and entered through a `fedimintd` argv[0], so a deployment cannot
pair the MG with a fedimintd build it was not tested against. Its pinned
implementation integrity remains a TCB premise.

The current release hosts exactly one bundled fedimintd version
([SPEC-fa-rpc](./SPEC-fa-rpc.md) release policy).

## Seats host

With the feature policy's `seat_runtime` = `single_process`
([SPEC-setup-payment-federations](../../../specs/SPEC-setup-payment-federations.md)),
the daemon spawns one **seats host** instead: the same binary under the
`mg-seats-host` argv[0], under the same containment as a seat child
(scrubbed environment, kill-on-drop, parent-death signal from the
child-spawner thread, pumped output). Every seat's guardian runs inside it,
each in its own task group with its own RocksDB in its own data directory,
its own ports, and its own metrics port. Per-process overhead (allocator
arenas, runtime workers, thread stacks, binary pages) is paid once instead
of once per seat: in a local measurement of 12 seats under load, 593 MB PSS
and 30 threads against 828 MB and 359 threads.

The daemon places its seats for the runtime when its fleet opens, before
any seat starts, and switches them when it admits a policy with another
runtime, without restarting itself (`mg_core::seat_runtime`). A switch
first holds back every child start, then stops every seat's child. Next
it stops the seats host, which releases the shared store, and moves the
seats' stores ([ARCH-manifold-guardian-storage](ARCH-manifold-guardian-storage.md)).
Last it publishes the new spawner, and each seat starts its child again
at once. Each guardian thus restarts once, as at a daemon restart. A
seat whose DKG runs refuses to stop, because stopping would fail the
ceremony. So does a destination seat waiting for a transferred guardian,
because the transfer starts its child. A source seat whose guardian moved
away has no child and stops at once, like a stopped seat; one still asking
its guardian to stop at a session boundary stops like any other, and the
restarted guardian is asked again. On a refusal, every seat runs on as before and
the daemon tries again a minute later. A seat that receives a verb
needing a new child while a switch runs answers with an error, and its
caller retries. The MG retains the raw policy events and parses them again
at start, so a policy an MG retained before upgrading already applies at
the upgrade's own restart. Each seat's data directory is the same in every
runtime.

The seat loop does not know which runtime it runs. A hosted seat is a
`SeatProcess` variant: it still gets its own driven-DKG control socket
(carried as frames over the host's control socket), an exit to wait for,
and a consuming stop. A session-boundary stop maps to fedimintd's
session-boundary exit code, so guardian transfer is unchanged.

Each start of a seat in the host is a run with its own id, numbered by
the daemon. The host keeps a run until every task of its guardian has
finished, then reports that run ended, once, so its database and ports are
free before the seat loop restarts the seat in the same host. Stops,
control bytes and exit reports name the run, so a late or repeated report
about an earlier run never ends a later run of the seat. Failures larger
than one seat end the whole host, never one seat beside a stale instance of
it:

- a run whose task-group tasks do not all finish within the shutdown bound
  makes the host exit; tasks a library spawns directly on the runtime are
  outside the task group, and the host cannot wait for them;
- a stop the host does not confirm in time makes the daemon kill the host;
- a host that loses its control channel, crashes, panics outside a seat's
  task group, or is OOM-killed ends every seat in it. The daemon kills and
  reaps it before reporting its seats ended, and the next seat start spawns
  a new host.

A seat's panic inside its task group ends only that seat. An abort, an OOM
kill or a host-wide fault ends every seat on the host at once, like a daemon
restart; the respawn policy then restarts them all.

Each seat's guardian keeps its server, Iroh endpoint and module metrics in
a Prometheus registry of its own, and the seat's metrics port serves that
registry together with the host's process registry. The process registry
holds what the seats share, the bitcoind RPC and API-client metrics, so
every seat's port reports the host's totals for those.

Process-wide state is shared by the seats in a host: the feature switches
(MG-wide policy anyway; the daemon sends each run the switches in force
when it starts, and the host applies the ones a guardian reads only when it
builds its endpoints, such as `iroh_legacy_timeouts`, so a seat restarted
in a running host takes a changed value as a new `fedimintd` would), the
process Prometheus registry, one
safe-event journal under `safe-events/seats-host` (the telemetry
collector lists it through `list_safe_event_journals_v2`,
[SPEC-guardian-telemetry-proxy](SPEC-guardian-telemetry-proxy.md)), and one
stream of child output. Each seat's guardian runs in a task group whose
tasks log under a `seat` span carrying the seat id, so their lines name the
seat; lines from tasks a library spawns directly on the runtime do not.
Safe events never carry span fields, so the host's journal does not
attribute its events to seats.

## Child environment

Children run under a scrubbed environment the daemon builds, never an
inherited shell ([ARCH-manifold-guardian](./ARCH-manifold-guardian.md) *Trust
boundaries*). The bundled `fedimintd` composition root is the module-set
availability point: it registers the upstream modules, the fixed Manifold
SPv2 initializer, and Fedi's `fedi-social` module. `fedi-social` is available
but outside fedimintd's default module set, so a federation commits it only
when its leader's setup code names it. The formation leader makes the policy decision by sending
`mintv2`, `walletv2`, `lnv2`, `meta`, and SPv2 in
the leader-carried module set encoded in its setup code, so every newly formed
Fedi-verified federation commits exactly those five modules. A seat redeemed
from a SeatGrant sends `fedi-social` as well, so a code-based federation
commits those five and `fedi-social`
([SPEC-seat-grant](./SPEC-seat-grant.md#modules)). Mintv2 is also the generation advertised
and accepted by the key-locked seat-payment protocol
([SPEC-locked-payment](./SPEC-locked-payment.md)). The composition-root test
pins the SPv2 configuration, and the live seven-guardian formation gate checks every committed
`consensus.json` for the exact set rather than merely checking initializer
availability; the code-based formation gate checks the code-based set the
same way. (un
implementation-driven spec change surfaced by the paid E2E — awaiting
owner read-through.)

## Lifetime coupling

A child never outlives the daemon. Children are lifecycle-bound (kill-on-drop
plus Linux parent-death signal — even SIGKILL of the daemon takes them
down), supervision is a direct parent-child wait, and daemon startup spawns a
child for every non-decommissioned seat. A fedimintd running without its manager would
squat the fixed seat port grid and answer the next daemon instance's
clients with stale credentials; coupling makes daemon restart semantics
trivial (no orphan discovery, no PID-reuse hazards).

Linux scopes a parent-death signal to the particular thread that creates the
child. The daemon therefore creates every child from one dedicated OS thread
that lives for the process lifetime; async-runtime workers may retire without
being mistaken for daemon death. The seat task still owns the returned process
handle, direct wait, graceful stop, and respawn policy.

The seat loop owns the process handle, driven client, and acknowledged-ceremony
phase as one runtime enum, so an ending child cannot leave a separately stored
client or acknowledgement behind. Its one watch-state projection says only
whether the current child has acknowledged DKG; the set-once formed record has
a deliberately independent durable lifetime. This reverses
the recent purposeful-process decision: every non-decommissioned seat keeps a
child, including the interval before the first `StartDkg`. A replacement after
an accepted ceremony replays its retained inputs automatically. A parked `NeedsParams` child holds no keys, ports, or network,
so conditional spawning saved little while branching every lifecycle path.
`StartDkg` delivers `RunDkg` to that idle child; after a committed ceremony,
replacement children receive the same validated code set. Every child failure
gets the same capped-backoff replacement policy. A failed consuming stop leaves the
process slot permanently unreplaceable until daemon exit.
As an accepted tradeoff, a verb awaiting a bounded Fedimint API timeout can
delay a formed seat's respawn until it completes.

Because a ceremony child binds its iroh endpoint only when `RunDkg` delivers
its keys, first peer contact still has a discovery-publication ramp. Resolution
now races an uncached HTTP GET to the official n0 pkarr relay against default n0
DNS discovery, shrinking that ramp to pkarr publish latency while retaining DNS
as a concurrent fallback. This expected convergence under the unlimited p2p
dial retries is not a hang; it is not a reason to add a ceremony timeout.

The accepted cost of lifetime coupling is that restarting the daemon
(upgrade, crash, config change) briefly
takes down every guardian seat on the host at once. Fedimint guardians
tolerate a member blinking (consensus needs a threshold, not constant
full attendance), and the restart window is seconds; the rejected
alternative bought its uptime with re-adoption machinery whose failure
modes (adopting a stale child, losing one, PID confusion) are worse
than the blip.

## Consequences accepted with coupling

- Formed-seat supervision has no give-up: respawn forever with capped backoff
  (no `Failed` terminal health).
- A daemon crash-restart cycle is also a full fleet restart.

## Ordinary seat logging: per-child pipes, pumped into the daemon's stream



- **Line integrity is structural.** The daemon's reader does the
  framing, so no cross-child interleaving is possible — regardless of
  write sizes, panic output, or writer discipline in the child.
- **The MG is out of ordinary log management.** It emits one
  stream; rotation and retention belong to whatever runs it (journald,
  a container platform's log capture).
- **The pump is the future policy point**: teeing to files, level
  filtering, rate limits, or an exit-time tail in the seat process's
  crash report can all be added in the daemon without touching
  fedimintd or any protocol surface.
- Accepted: pump tasks are per-child moving parts, and if the daemon's
  own output stalls, pipes fill and a child eventually blocks on
  logging — the same failure mode as any stdout logger.

## Explicitly shareable event journals

The bundled binary attaches the same Manifold-owned structured tracing layer
in MG and fedimintd process modes. Only an event with the event-local typed
field `safe_to_share = true` enters this channel; span fields are excluded.
`fa-client` is outside this channel and does not emit shareable events.
Ordinary child output continues through the pipes above and is never parsed to
infer shareability.

Each process exclusively owns a `bounded-rolling-file` size-segmented JSONL
journal: MG under
`safe-events/fman`, and a child under `seats/<seat-no>/safe-events`, outside the
fedimintd `data/` directory. A journal retains at most two 2.5 MiB segments
(5 MiB total record data) and rejects an event over 64 KiB. Segments roll only
by size: a process start continues the newest segment, so a restart loop keeps
as much history as its bytes allow. Segments use
readable numeric names such as `events-42.jsonl`. After formatting and
validation, the event emitter performs a nonblocking send into a fixed
128-record queue. A dedicated OS thread owns the appender, all filesystem I/O,
and the nonblocking advisory writer lock for the layer's lifetime. A full or
disconnected queue drops the event. Rotation removes the oldest complete
segment before creating its replacement; a write failure disables the
non-critical sink while its worker continues draining the bounded queue and
retaining the lock. Startup removes segments over the current configured limit.
It never truncates: an incomplete crash tail gets a newline, and the telemetry
reader passes over the resulting malformed line (`ARCH-cloud-mg-telemetry`).
Stopping a child loses the events still in its queue, so the MG also journals
the DKG failure that makes it stop one. The seat journal is retained across DKG restart and terminal
decommission with the other on-disk seat data. The standard
`tracing_subscriber` JSON formatter writes the event fields and its normal
timestamp, level, and target metadata with current span and span-list output
disabled.

Formation diagnostics use paired events at failure boundaries. The ordinary
daemon or child stream receives the complete error chain and other local-only
detail. Its `safe_to_share = true` companion never formats that error; it names
only a fixed operation, stage, and failure category plus audited opaque ids,
numeric attempt/module/peer positions, counts, and booleans. Success milestones
use the same safe vocabulary. Consequently an exported journal shows the last
completed MG seat, child process, setup-API, peer-connectivity, checksum,
module-DKG, persistence, consensus, and invite step, while potentially secret
configuration, DKG messages and shares, endpoint codes, bearer values, paths,
names, and dependency/free-form errors remain only in the ordinary local log.

The capability-scoped telemetry service reads these files without joining the
writer path. One MG-wide bearer lists the global journal and all per-seat
journals. Each journal advances independently with a `(segment, byte offset)`
cursor. Reads seek and scan only for newline boundaries; they do not parse or
reserialize the already validated JSON. The active partial tail remains
unconsumed, and a cursor outside retained canonical segments reports a
continuity gap before restarting from the oldest segment.
