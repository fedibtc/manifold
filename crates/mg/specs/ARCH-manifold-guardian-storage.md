# ARCH-manifold-guardian-storage: Durable state ownership

The daemon's SQLite database is the linearization owner for admission and
offer settings (see [ARCH-manifold-guardian](./ARCH-manifold-guardian.md)
*Concurrency model*). Per-seat runtime state is rebuilt from its durable rows
when needed. Operator settings and their epoch are read in one transaction
with capacity for quoting. Capacity is not separate state: database snapshots
count non-decommissioned seats except transfer-retired sources, and derive the
remaining monotonic lifetime port grid.
Retirement never reuses a seat number or its port block. Admission first resolves immutable replay or an already-stale epoch from
one read snapshot; a potentially accepting request checks the same facts again
after acquiring SQLite's writer reservation. Write methods return the
committed fact directly (or no value); they never reread a just-written row to
reconstruct or let SQLite choose the live result.

Refusals have no database row. They are permanent because they compare only a
durable random offer epoch. Every quote-invalidating transaction replaces that
32-byte epoch with fresh randomness before it commits: the acceptance that uses
the last slot replaces it with its seat insert, a changed `QuoteSettings`
value replaces it with its write, and a seat limit or readiness change replaces
it with its write when SPEC-quote-settlement requires. Thus a refused quote's signed epoch cannot
equal a later epoch except with the negligible collision probability of a
256-bit random value; a restored installation with a fresh epoch likewise
refuses every quote from its former incarnation. `CreateSeat` writes only on
acceptance.

The epoch is a fixed 32-byte SQLite BLOB: it is an opaque equality token, not
a number or a text identifier.

Consequences the database transaction and schema enforce:

- **Set-once facts fail loudly.** A seat's creation columns are one fact
  set together or not at all; a schema trigger rejects every later update to
  any creation column and every
  seat-row deletion. The
  connection enables recursive triggers so implicit `REPLACE` deletes are
  covered too (closing rename, delete-and-reinsert, and replacement), and
  rewriting the immutable formed invite with a different value is an error,
  never an upsert. The first optional completion callback is retained for the
  whole formation, so later ceremony sessions cannot add, remove, or redirect its
  bearer destination. Callback attempt scheduling, sanitized outcome, and bearer clearing are committed
  before/after network I/O at their respective ownership boundaries. Decommission
  idempotency is decided from the ceremony-protected runtime mirror; its
  guarded insert into the decommission table must affect exactly one row.
- **Uniqueness is structural.** The seat primary key is the quote id's 32
  bytes, so accepted quote idempotency is enforced by the schema;
  refused quote idempotency follows from epoch equality and fresh randomness;
  a conflicting insert re-signs the same acceptance. `seat_no UNIQUE` and
  SQL `MAX + 1` allocation make local ordinals monotone and never reused;
  deriving four-port blocks from them prevents overlap.
- **Commitments are not stored at all.** An accepted `CreateSeatResponse` is
  `{quote_id, Accepted{seat_id}}` and `seat_id` *is* the quote id, so the
  envelope carries no fact the seat row does not already hold: it is a
  signature over "this quote was accepted", recomputed from the row and the
  manager key whenever a retry asks. What is durable is the acceptance, not the
  bytes announcing it. Idempotency is therefore semantic — a replay returns the
  same payload under a fresh signature, since Schnorr signing takes new aux
  randomness each time — and an FA must verify a commitment rather than compare
  it byte for byte.
- **Terminal facts are set-once.** The offer epoch is replaced only with a
  fresh random value in a quote-invalidating transaction. Formation and
  decommission are immutable once recorded; the seat row survives as dispute
  material.

Guardian transfer intent and acceptance are database-owned recovery facts, not
a live RPC's state. A seat stays bound to one move, so a late reply of that
move installs the same guardian. The guardian
itself lives only in the seat data directory and the backup: acceptance is
committed after the files are durably installed, together with the formed row,
and records only the guardian's two Iroh secrets; the directory is the archive,
as for a natively formed seat. A grant has no expiry. The outgoing
fence is recorded once the child's exit is proved, and removal after it is
monotone and survives guardian-data deletion.
The per-seat owner serializes child and filesystem effects with these facts;
exact backup confirmation precedes export, while an accepted import and a
removal publish afterwards like any other seat change
([SPEC-guardian-transfer](./SPEC-guardian-transfer.md)).

## Representation: columns are for constraints, not for queries

A fact's stored shape follows what the schema must enforce and how its owner
reads it, never relational habit:

- A field is a **column** only for a constraint — identity (PRIMARY KEY),
  uniqueness (`seat_no`), presence coupling (CHECK), reference (FOREIGN KEY)
  — for a startup key into an in-memory owner, or for the disk-owned payment
  hand-off ledger's point lookup.
- Everything else is an **opaque payload** stored whole: a fact that is
  one value in memory is one value in the database (a DKG code set or semantic
  completion callback as one serialized field), so a torn or partial update is
  unrepresentable. The callback's lifecycle columns are the deliberate
  exception: they enforce resumable/terminal presence coupling, expose only a
  sanitized operator projection, retain the first callback choice across DKG
  attempts, and clear the live plaintext bearer on a terminal outcome. A value
  that is a pure function of columns already present is not stored at all; see
  signed seat commitments above.
- Storage may be **more opinionated than the wire**. Where a wire type is
  general so its vocabulary can grow, the database stores what this daemon
  can actually serve, and the two directions of the correspondence live
  together as inverses with a round-trip test. The offer is the case in
  point: the wire carries a list of `Plan`s, the `offer_state` row carries
  the one price, and an offer the daemon cannot serve is refused where it
  enters rather than stored and rediscovered as a `CorruptRow` later.
- Serialized payloads deliberately reuse the owning wire/domain type's
  serde format rather than parallel "storage types" that can drift; the
  cost — a serde rename is a data migration — is accepted knowingly. A
  payload that fails to parse when loaded is a loud `CorruptRow` error, never
  a silent default.

Migrations are embedded in the binary and run at open. The earlier callback
change intentionally retains the repository's earlier in-place rewrite of
`0001_initial.sql`; SQLx checksum validation therefore refuses any data root
that applied the old checksum before running later migrations. There is no
supported in-place upgrade for such a database from before the production
compatibility baseline. An operator must
stop the old binary and preserve the complete data root, withdraw/export any
value using that old binary, then start with a new data root and re-onboard or
restore through the supported backup flow. Never delete only the SQLite file
beside live seat directories, and never reset a paid database before funds are
withdrawn. That historical reset exception is closed; subsequent changes are
governed by
[`GATE-production-compatibility`](../../../specs/GATE-production-compatibility.md).

The feature cache (`nostr_feature_config_v1`, migration 0017) retains the
complete signed event per publisher. Its layout is fixed: future incompatible
layouts must coexist under a new name and preserve each authenticated
replacement floor across upgrade and rollback before activation.

## Seat database stores

A seat's `fedimintd` database lives in one of two stores. The per-seat store
is the seat's own RocksDB at `seats/<n>/data/database`. The shared store is a
partition of the MG's one shared RocksDB, under the fixed-width key prefix
`0xF0 ‖ seat_no as u32 big-endian`; no seat's prefix is a prefix of
another's, and seat numbers are never reused. The marker file
`seats/<n>/store` holds one token, `per-seat`, `copying-to-shared`, `shared`
or `copying-to-per-seat`, and is the only authority on which store holds the
seat's data. A seat without a marker is per-seat, as is every seat written by a release
before the shared store.

Moving a seat (`mg_core::seat_store`) copies every key/value of the
authoritative store into the cleared destination and compares the entry
count and a digest of every pair on both sides. Only then does it flip the
marker, and only after the flip does it delete the source. A crash during
the copy leaves the source authoritative; the next start clears the
destination and copies again. A seat therefore never runs from two stores
or from a partial copy. The daemon moves every stopped seat at startup,
before any seat runs: to the shared store when the feature policy's
`seat_runtime` is `single_process_shared_db`, and to its per-seat store
under any other runtime. Only the seats host can serve the shared store,
because one process holds the shared RocksDB. Once no seat uses the shared
store, the daemon renames `seats/shared` away and deletes it, so an
interrupted deletion never leaves a half-deleted store at its path.

A seat that cannot move stays where its data is, and the other seats still
move and start. Before its first marker write, a move checks that the
destination's filesystem has room for twice the data plus 256 MiB, and that
it supports the atomic renames the fence needs (NFS, most FUSE filesystems
and ZFS before 2.2 do not). A copy that fails partway is abandoned: the
startup puts the seat back on the store that holds its data and clears the
partial copy. Asking for that store again, for example by reverting the
policy, does the same. A read error in a store that opened (RocksDB's scan
panics on it) fails only that seat's move. A seat left in the shared store
under a runtime without it still runs: the daemon then runs every seat in
the seats host and has it open the shared store, and the next start tries
the move again. If even putting the seat back fails, for example because
its directory cannot be written, its marker still says it was moving: the
seat then does not start, its launch fails with that error, and the other
seats run. Before a fence makes a seat depend on the shared store, the
directories leading to it are synced, so that a power loss cannot lose them.

A seat that has left its per-seat store keeps `data/database` as a regular
file, the fence. RocksDB refuses to open it, so a release from before the
shared store fails to start the seat instead of running it from an empty
database. This downgrade refusal is deliberate: such a release cannot read
the shared store. Before a downgrade, a runtime other than
`single_process_shared_db` must have moved every seat back. One placement,
at a startup or a switch, may not be enough, because a seat whose move fails stays shared. An
operator checks that `seats/shared` is gone: the daemon deletes it only
once no seat names it. A forward move deletes the per-seat store's
`db_checkpoints` with it, since checkpoints hard-link its files.

Until the fence stands, a directory at `data/database` always wins over the
marker, since an older release may have run the seat from it: the startup
makes that store authoritative again and moves the seat from it, never
deletes it. A seat created under the shared runtime has no marker until its
first database open, which requires an empty partition and writes the
`shared` marker and then the fence; while it forms, a rollback runs it from
an ordinary per-seat store.

## Durability policy

`synchronous = FULL`: every commit is
fsynced before it returns, so a committed row survives power loss.
`NORMAL` was rejected because two kinds of rows are promises to external
parties — a signed commitment sent to an FA and the accepted-payment recovery
evidence from which the wallet deterministically resumes Fedimint work
([SPEC-locked-payment](./SPEC-locked-payment.md)) — and forgetting an
acted-on promise is worse than the small per-commit fsync cost at this
write rate.
