# Guardian metrics privacy inventory

Status: exact implemented collector policy baseline, 2026-09-01. The pinned
source can still emit raw JSON-RPC and Iroh method labels, but both telemetry
boundaries retain only the compiled canonical core-method set or `unknown`.

## Release boundary

MG and the collector compile one default-deny source policy, so release review
must inventory the actual `fedimintd` source before changing that policy. This baseline was
read from Manifold's pinned `fedibtc/fedimint` source at
`86d01162c0863243f4b20cfcaec9deb05fa78d9f` (branch `fedi-release/v0.13.1-fedi7`,
release label `0.13.1-fedi7.4`). The machine-checked
[`fedimint-metrics-v0.13.1-fedi7.4.tsv`](./fedimint-metrics-v0.13.1-fedi7.4.tsv)
enumerates every registration in the complete pinned Fedimint Rust source and
its admission disposition. It fails the Nix check when either the lock pin or
that source registration set drifts. Compared with fedi13, the fedi15 source
adds test-aware config-download retry delays and retains the fedi14 iOS portmapper
fix. fedi16 bounds Iroh API handlers by the shared endpoint deadline, wakes
transaction submissions from watch channels, and caches the latest session
outcomes and count. fedi17 adds the `shutdown_after_current_session` admin
endpoint and a session-boundary exit code. fedi18 bounds each P2P send, so a
stalled peer link redials. fedi20 keeps stored meta when the meta module
is unreachable, quotes mintv2 fees without creating change notes, and checks
LNv2 invoice expiry with the wasm clock. fedi22 adds the
`reset_peer_availability` admin endpoint. fedi23 makes the mint client wait
for transaction acceptance before polling output outcomes, and fedi24 moves
Iroh 1.x to 1.4.1. fedi25 stores each AlephBFT backup unit once and adds
shareable session-timeout and outcome-download events. None of these changes affects metric
registrations or their labels, except fedi26: it registers the five
`peer_transport_*` families below, read from the QUIC statistics of each
peer connection. fedi27 counts congestion events on every path of a
connection, so a path migration no longer undercounts them. fedi28 registers
four consensus health families below: messages dropped on a full peer queue,
the duration of each peer send, completed sessions by how the signed outcome
was obtained, and the database commit time of each consensus item. fedi29 adds
per-guardian settled-volume counters to LNv2 and Walletv2, kept in the module
database and read through an admin API endpoint; it registers no metrics. fedi30 stores
AlephBFT backup units in batches and tunes the RocksDB WAL; it registers no metrics either. fedi33
reports deposit progress from the wallet and walletv2 modules and guards the connector pool with
a std mutex, and fedi34 adds client APIs that start a payout under a caller-named operation id;
neither registers metrics.
fedi30-idle lets an idle guardian create AlephBFT units at a slower pace, switched at
runtime over the driven control channel, and adds the
`consensus_transaction_ordering_latency_seconds` histogram: the ordering latency of
batches that carry a transaction, without labels. 0.13.1-fedi2 reads consensus P2P
frames from a peer concurrently, behind a runtime kill switch; it registers no metrics.
0.13.1-fedi3 registers `iroh_endpoint_bytes_total`: the UDP payload bytes each guardian
Iroh endpoint (`p2p`, `api`, `api_v0`) moved on its relay and on direct IPv4 and IPv6
paths, read from Iroh's own endpoint counters, and makes client-only Iroh endpoints
refuse incoming connections. 0.13.1-fedi3.1 gives the guardian P2P Iroh endpoint
0.12's QUIC timeouts again; it registers no metrics. 0.13.1-fedi3.2 applies the
Iroh timeouts kill switch to new API and client connections at runtime; it
registers no metrics. 0.13.1-fedi3.3 reads Iroh API requests up to the
websocket API's 10 MiB; it registers no metrics. 0.13.1-fedi3.4 homes the Iroh 1.x endpoints on
Fedimint-run relays instead of n0's; it registers no metrics. 0.13.1-fedi3.5 lists
each of those relays under one name; it registers no metrics. 0.13.1-fedi3.6 adds the
gateway's spendable on-chain balance and lets the gateway report refused on-chain sends;
it registers no metrics. 0.13.1-fedi3.7 updates the gateway's LDK Node and has the four
changes that were patch files here; it registers no metrics. 0.13.1-fedi7 moves Iroh 1.x to 1.7.0
and the Iroh endpoint counters into the client library, so `iroh_endpoint_bytes_total` also
counts the process's API client endpoints (`client`, `client_v0`). It registers four more
families per kind of endpoint: `iroh_relay_tasks_replaced_total`, which is admitted, and
`iroh_endpoint_datagrams_total`, `iroh_endpoint_qad_bytes_total` and
`iroh_endpoint_dns_lookups_total`, which are denied. 0.13.1-fedi7.1 stops
disconnect watchers when the last connection pool handle drops, and 0.13.1-fedi7.2 changes
client code only: how a failed transaction is undone and tried again, how the mint and wallet
clients spend notes and claim deposits, and the block explorer client. 0.13.1-fedi7.3 adds a
switch to the wallet client. 0.13.1-fedi7.4 makes a guardian ask its Bitcoin node again when
consensus is ahead of the last answer, takes a newer iroh 0.35 commit, and computes deposit
addresses faster with the same result; the rest is client code. None of them registers new metrics. The existing
`iroh_api_request_response_code_total` registration (`method`, `code`, `type`
labels) remains outside the current minimum telemetry surface. This
telemetry stack includes the Fedi SPv2 server source at
`fedibtc/stability-pool@054f89101ec6d75360e1b6cc82a1e9fd83617c8f` and the
fedi-social server source at
`fedixyz/fedi@59e406974ccf7d0cd1d719a78e6cc46fd51870e6`. Re-run the inventory
against the exact combined integration tip whenever any pin or the attached
module set changes.

The Fedi SPv2, legacy stability-pool and fedi-social server modules currently
register no Prometheus metric families of their own. "Including SPv2" and
"including fedi-social" therefore mean this absence is checked from the exact
Cargo-selected `fedibtc/stability-pool` and `fedixyz/fedi` server sources, not
that they can be omitted from future review.

The bundled Fedimint release label is `0.13.1-fedi7.4`, while `fedimintd` emits its
Cargo package version `0.13.1` in `app_start_ts{version=...}`. That
reviewed baseline selects the current safe shapes; it is not a collector
target-version requirement. The collector accepts bounded release metadata from
older and newer sources when the marker is otherwise valid, and still admits
other independently valid families when it is absent or invalid.

## Current explicit families

All names below receive the registry's `fm_` prefix.

| Area | Metric families | Type | Exact source labels / privacy notes |
| --- | --- | --- | --- |
| process | `app_start_ts` | gauge | `version`, `version_hash`, each 1–128 ASCII alphanumeric or `.`, `_`, `-`, `+`, `:` bytes; bounded release metadata, no user id |
| backups | `stored_backups_count`, `total_backup_size` | gauge | none; aggregate count/size, no backup key |
| backups / active-wallet proxy | `backup_counts` | gauge | `timeframe`, restricted to `1d`, `1w`, `1m`, `3m`, `all_time` |
| backups | `backup_write_size_bytes` | histogram | none; aggregate size distribution |
| consensus | `consensus_session_count` | gauge | none |
| consensus | `consensus_tx_processed_inputs`, `consensus_tx_processed_outputs`, `consensus_ordering_latency_seconds`, `consensus_transaction_ordering_latency_seconds` | histogram | none; transaction shape and timing |
| consensus | `consensus_items_processed_total` | counter | `peer_id`, an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimension, not collector-verified config membership |
| consensus | `consensus_item_processing_duration_seconds` | histogram | `peer_id`, an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimension, not collector-verified config membership |
| consensus | `consensus_item_processing_module_audit_duration_seconds` | histogram | `module_id` is exactly `65535`; `module_kind` is exactly one of `lnv2`, `meta`, `mintv2`, `walletv2`, `multi_sig_stability_pool`, `fedi-social` |
| consensus | `consensus_item_commit_duration_seconds` | histogram | none; database commit time of one consensus item, buckets 10 µs to 1 s |
| consensus | `consensus_sessions_completed_total` | counter | `path` is exactly `own_signatures`, `peer_outcome_after_signing` or `peer_outcome_while_ordering`: whether this guardian completed the session with its own threshold of signatures or adopted a peer's signed outcome, after or before it finished ordering |
| consensus | `consensus_peer_contribution_session_idx` | gauge | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership |
| peer transport | `peer_connect_total`, `peer_messages_total` | counter | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership; `direction` is exactly `incoming` or `outgoing` |
| peer transport | `peer_disconnect_total` | counter | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership |
| peer transport | `peer_messages_dropped_total` | counter | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership; `direction` is exactly `incoming` or `outgoing`. Messages dropped because the outgoing queue to the peer, or the incoming queue from it, was full; a count, not payload |
| peer transport | `peer_send_duration_seconds` | histogram | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership. Time one message to the peer took to send, buckets 1 ms to 60 s (the send timeout) |
| peer transport | `peer_transport_bytes_total` | counter | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership; `direction` is exactly `incoming` or `outgoing`. UDP bytes of the peer connection: a traffic volume between guardians that already know each other, not payload |
| iroh endpoints | `iroh_endpoint_bytes_total` | counter | `endpoint` is exactly `p2p`, `api`, `api_v0`, `client` or `client_v0`; `path` exactly `relay`, `ipv4` or `ipv6`; `direction` exactly `incoming` or `outgoing`. UDP payload bytes of each kind of Iroh endpoint in the guardian process, all connections together: a traffic volume, no peer, client or address |
| iroh endpoints | `iroh_relay_tasks_replaced_total` | counter | `endpoint` is exactly `p2p`, `api` or `client`. How often an Iroh 1.x endpoint replaced a relay connection task that stopped answering: a health count, no relay, peer or address |
| iroh endpoints | `iroh_endpoint_datagrams_total`, `iroh_endpoint_qad_bytes_total`, `iroh_endpoint_dns_lookups_total` | counter | denied: datagram, address discovery and DNS lookup counts remain outside the current minimum telemetry surface |
| peer transport | `peer_transport_lost_packets_total`, `peer_transport_congestion_events_total` | counter | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership. Transport health counts of the peer connection |
| peer transport | `peer_transport_congestion_window_bytes`, `peer_transport_rtt_seconds` | gauge | `self_id`, `peer_id`, each an at-most-five-byte value parseable as `u16`; bounded producer-owned operational dimensions, not collector-verified config membership. Current congestion window and round-trip estimate of a connected peer; the series disappears on disconnect. RTT reflects network distance between guardians, which the guardians already observe |
| APIs | `iroh_api_connections_active` | gauge | none |
| APIs | `iroh_api_connection_duration_seconds` | histogram | none |
| APIs | `iroh_api_connection_idle_timeout_total` | counter | denied: aggregate idle-timeout count remains outside the current minimum telemetry surface |
| APIs | `iroh_api_request_duration_seconds` | histogram | `method` is exactly `unknown` or a source-coded core API method; an unrecognized value discards the family |
| APIs | `jsonrpc_api_request_duration_seconds` | histogram | `method` is exactly `unknown` or a source-coded core API method; an unrecognized value discards the family |
| APIs | `jsonrpc_api_request_response_code_total` | counter | `method` is exactly `unknown` or a source-coded core API method; `code` is `0`, `400`, `401`, `404`, `500`, or `-32700` through `-32603`; `type` is `subscription`, `batch`, or `default` |
| API client | `client_api_request_duration_seconds`, `client_api_requests_total` | histogram, counter | denied intentionally: MG's API-announcement and guardian-metadata tasks instantiate `DynGlobalApi`, which records raw request `method` labels |
| connectors | `connector_connection_duration_seconds`, `connector_connection_attempts_total` | histogram, counter | denied intentionally: routine client/connector output remains outside this minimum telemetry surface |
| non-MG Fedimint components | `bitcoind_rpc_request_duration_seconds`, `bitcoind_rpc_requests_total`, `gateway_htlc_handling_duration_seconds`, `gateway_htlc_lnv1_attempt_duration_seconds`, `gateway_htlc_lnv2_attempt_duration_seconds`, `ln_rpc_request_duration_seconds`, `ln_rpc_requests_total` | histogram, counter | denied: the exhaustive pinned-source scan includes these registrations, but the bundled MG does not expose them |
| Bitcoin RPC | `server_bitcoin_rpc_request_duration_seconds` | histogram | `method` is exactly one of `get_block_count`, `get_block_count_and_initial_block_download`, `get_block_hash`, `get_block`, `get_feerate`, `submit_transaction`, `get_sync_progress`, `get_chain_id`, `get_mempool_txids`, `get_mempool_tx`; `name` is exactly `server`. Fedimint 0.13 records the IBD variant and both mempool methods. An unrecognized method drops its entire family. `get_mempool_tx` counts can reveal walletv2 pending-receive scans. Esplora still counts `get_mempool_txids` but returns no list, so the scan skips `get_mempool_tx`. Hosted seats share process-wide Bitcoin RPC metrics |
| Bitcoin RPC | `server_bitcoin_rpc_requests_total` | counter | the same exact `method`/`name`; `result` is exactly `success` or `error` |
| mint | `mint_inout_sats`, `mint_inout_fees_sats` | histogram | `direction`, exactly `incoming` or `outgoing`; aggregate amount distribution |
| mint | deprecated `mint_redeemed_ecash_sats`, `mint_redeemed_ecash_fees_sats`, `mint_issued_ecash_sats`, `mint_issued_ecash_fees_sats` | histogram | none; aggregate amount distribution |
| mint v2 | `mintv2_inout_sats`, `mintv2_inout_fees_sats` | histogram | `direction`, exactly `incoming` or `outgoing`; aggregate amount distribution |
| mint v2 | deprecated `mintv2_redeemed_ecash_sats`, `mintv2_redeemed_ecash_fees_sats`, `mintv2_issued_ecash_sats`, `mintv2_issued_ecash_fees_sats` | histogram | none; aggregate amount distribution |
| Lightning | `ln_incoming_offer_total`, `ln_canceled_outgoing_contract_total` | counter | none |
| Lightning | `ln_funded_contract_sats` | histogram | `direction`, exactly `incoming` or `outgoing`; aggregate amount distribution |
| Lightning v2 | `lnv2_outgoing_contract_settled_total` | counter | `outcome`, exactly `claim`, `refund`, or `cancel` |
| Lightning v2 | `lnv2_funded_contract_sats` | histogram | `direction`, exactly `incoming` or `outgoing`; aggregate amount distribution |
| wallet | `wallet_block_count` | gauge | none |
| wallet | `wallet_inout_sats`, `wallet_inout_fees_sats` | histogram | `direction`, exactly `incoming` or `outgoing`; aggregate amount distribution |
| wallet | deprecated `wallet_pegin_sats`, `wallet_pegin_fees_sats`, `wallet_pegout_sats`, `wallet_pegout_fees_sats` | histogram | none; aggregate amount distribution |
| wallet v2 | `walletv2_block_count` | gauge | none; registration is eager so the height gauge is present even before a block-count update |
| wallet v2 | `walletv2_inout_sats`, `walletv2_inout_fees_sats` | histogram | `direction`, exactly `incoming` or `outgoing`; aggregate amount distribution |
| wallet v2 | deprecated `walletv2_pegin_sats`, `walletv2_pegin_fees_sats`, `walletv2_pegout_sats`, `walletv2_pegout_fees_sats` | histogram | none; aggregate amount distribution |

This table and the checked source-registration manifest are the complete
reviewed base-family inventory; rows marked denied
are reviewed source families whose complete sample families are discarded before
admission. Unknown or unclassified families are also discarded. Every
admitted histogram has
exactly `_bucket`, `_sum`, and `_count` series. `_bucket` adds only `le`, from
the family's bucket set below plus `+Inf`; `_sum` and `_count` add no label.
There are no admitted summaries or `quantile` labels. Counters use the table's
exact `_total` name. `_created`, process/runtime, generated-suffix variants not
belonging to a classified histogram, and every other unlisted family are
discarded until named and reviewed here.

The checked bucket sets are:

- amount histograms:
  `0`, `0.1`, `1`, `10`, `100`, `1000`, `10000`, `100000`, `1000000`,
  `10000000`, `100000000`;
- `consensus_tx_processed_inputs` and `consensus_tx_processed_outputs`:
  `1`, `2`, `5`, `10`, `20`, `50`, `100`, `200`, `500`, `1000`, `2000`,
  `5000`;
- `backup_write_size_bytes`:
  `1`, `10`, `100`, `1000`, `5000`, `10000`, `50000`, `100000`,
  `1000000`; and
- all admitted duration histograms:
  `0.005`, `0.01`, `0.025`, `0.05`, `0.1`, `0.25`, `0.5`, `1`, `2.5`,
   `5`, `10`.

`app_start_ts` is optional release metadata rather than a compatibility gate.
Within each admitted family the collector rejects duplicate series and requires
each present histogram labelset to contain exactly one `_sum`, one `_count`, and
every reviewed bucket. A missing, duplicate, or invalid marker discards that
family only; it cannot reject another independently valid family or prevent
safe-journal collection.

A real release-binary scrape must confirm these families, types, labels, values,
and buckets before production use.

The collector uses an exact checked policy derived from the reviewed Fedimint
pin and Manifold module set. It validates each family's type, exact labels,
bounded label values, and generated suffixes; it does not accept a future family
or label through a wildcard. Pin or module changes require re-inventory before
expanding or changing that policy, not before contacting targets on other
releases: the collector keeps every independently valid family in the current
intersection.
The four routine API-client/connector families are deliberately reviewed-deny,
so the collector discards each complete family without inspecting, retaining,
forwarding, or exposing its labels or values. The same rule applies to every
row marked denied, including the raw-method families. Exact family and generated
histogram suffix matching prevents a lookalike or unknown suffix from entering
this path; an unknown family is discarded without suppressing an unrelated
valid family. Operators
must not interpret this inventory as a promise that every producer registration
is exposed.

## MVP disposition

The admitted labels contain no wallet/client public keys, full invite codes,
transaction ids, account ids, IP addresses, hostnames, or free-form errors. Peer
ids, release hashes, activity counts, timing, and value histograms are still
federation operational data and must remain behind the Fedi operator boundary.
`backup_counts{timeframe="1d"}` is the intended new/active-wallet proxy;
`stored_backups_count`/`all_time` are total-backup proxies and must not be
described as unique humans.

`peer_id` and `self_id` are producer-owned operational dimensions. The collector
bounds each to an at-most-five-byte value parseable as `u16`, but does not attest
that it belongs to the seat's current federation configuration. Consumers must
use `fman_id`, `guardian_seat_id`, and the asserted `federation_id` for
operational source identity and must not interpret
these producer labels as configuration or federation membership proofs.

The API families are admitted independently of MG or Fedimint release only
when `method` is `unknown` or one of the compiled `CORE_API_METHODS`. The MG
and collector both apply that exact allowlist, so raw caller-controlled
`ApiMethod::Core(String)` or `ApiMethod::Module(_, String)` values cannot create
new label values or series: an unrecognized method taints and discards that
family. This keeps the cardinality and privacy boundary closed even when a
producer emits a raw method label. The fixed `code` and `type` projections
remain required for `jsonrpc_api_request_response_code_total`.

Every admitted guardian series receives exactly these collector labels:

- `fman_id`: lowercase hexadecimal canonical MG Nostr public key verified by
  registration; this is the series identity;
- `fman_name`: the deterministic bounded `MgName` derived from `fman_id`, for
  display only; collisions must never merge series; and
- `guardian_seat_id`: the canonical seat id returned by that authenticated
  MG, stable within its MG identity; and
- `federation_id`: the lowercase 64-hex id derived from the formed invite that
  the authenticated MG asserted for that exact seat.

The federation id has one value per asserted federation and is intentionally
groupable across seats. It is authenticated MG-asserted attribution, not an
independent guardian-membership or child-config proof, and is insufficient for
authorization, billing, or dispute resolution.
These labels are operational identifiers in the private backend. The collector
must not add capabilities, endpoints, invites, journal identifiers, source
incarnations or cursors, caller-provided names, raw unverified identifiers, or
other caller-controlled or unbounded values.

Do not add user/account/transaction identifiers, URLs, free-form method/error
strings, or unbounded labels to a source metric without a new privacy review.
If a future source metric is unacceptable, change or disable it at the producer
or discard it through the compiled source policy. MG enforces the projection
before transport; the collector repeats it so old raw-response MGs remain
compatible during rollout and a faulty MG cannot bypass collector admission.

## Collector resource and lifecycle bounds

One seat response may contain at most 20,000 samples, including discarded
reviewed-deny samples, and produces at most 2 MiB of admitted canonical text.
The collector stages each admitted family until its exact labels, values,
duplicates, suffixes, and histogram completeness have been checked. It discards
only the affected family when that local validation fails. Invalid UTF-8 or an
unisolatable family boundary, and global line, sample, family, output, or
deadline exhaustion reject the complete response because a safe bounded
projection cannot be established. A release-marker failure remains family-local.
Durable state across all active targets is capped at 128 MiB and
400,000 samples, and the private listener admits one aggregate scrape at a time.
Changing the inventory revision atomically clears incompatible latest snapshots
and durable attempt deadlines. Quarantine and expiry suppress and delete
snapshots; renewal after expiry cannot resurrect them.
