# SPEC-guardian-telemetry-receiver: verified MG telemetry admission

## Status

Registration, encrypted persistence, seat discovery, and the protected raw
metrics pull adapter are implemented. Push-gateway does not expose journal HTTP
routes, perform scheduled collection, or enforce generation and authentication
time ordering when replacing a registration. The standalone
[cloud collector](../../../specs/ARCH-cloud-mg-telemetry.md) owns strict
registration admission rather than consuming this transitional adapter.

## Record justification

No single artifact can own this contract because public registration routing,
NIP-98 and Holder verification, encrypted repository state, protected operator
routing, and the independently implemented MG Iroh service must agree.

## Purpose and boundary

The Fedi-operated push-gateway deployment hosts a narrowly scoped guardian
telemetry control plane. A credentialed MG registers one Iroh endpoint and
one current telemetry capability. The receiver stores that MG-level target
encrypted. Protected operator endpoints can discover its seats, including an
optional invite code for each, and pull a selected Running guardian's live raw
Prometheus response.

This is endpoint access, not periodic metrics upload or scheduled collection.
MG does not interpret or retain guardian metrics. The standalone collector,
not this receiver or its operator adapter, owns scrape selection, cadence,
latest metric snapshots, journal cursors, and journal archives. Prometheus owns
metrics history and long-term metric retention. The receiver does not forward
invites to an Observer.

## Registration admission

Fedi's signed setup-payment policy contains one credential-free HTTPS
`telemetry_registration_url`. MG periodically sends:

- protocol version;
- stable Iroh endpoint id;
- durable MG-wide capability generation;
- the MG-wide 32-byte `TelemetryCapability`; and
- its current Holder authorization envelope.

`POST /v1/telemetry/registrations` accepts at most 64 KiB and requires NIP-98
authentication bound to the exact method, configured public URL, and body hash,
with a fresh valid signature and replay protection. Shared PeerBadge
verification checks the Holder authorization's complete authority chain,
revocation state, schema, selected environment issuer policy, and minimum trust
level. The NIP-98 signer must equal the verified Holder subject.

Holder authorization proves admission of the MG identity. NIP-98 proves that
identity submitted the exact endpoint and capability. No caller-supplied
federation, peer, or seat assertion is trusted or required; seats are discovered
later through the authenticated MG service.

The generation is a required part of the exact signed body. Adding it is a
deliberate historical wire incompatibility: this receiver rejects older MG
registrations that omit it. This transitional receiver verifies generation's
signature but does not compare it with prior registrations; the standalone
collector owns rollback-safe generation and NIP-98 `created_at` admission.
Future protocol changes are governed by
[`GATE-production-compatibility`](../../../specs/GATE-production-compatibility.md).

Malformed endpoint ids, invalid/stale/below-minimum credentials, signer-subject
mismatch, invalid NIP-98 proofs, and replays fail with sanitized errors before
persistence. Production telemetry startup fails closed when the environment
cannot supply valid issuer roots or a valid minimum-trust policy.

## Durable state and recovery

The stable target key is the canonical MG Nostr public key. AES-256-GCM
encrypts endpoint and capability with a fresh random nonce and target-specific
associated data. The deployment key is not stored in the database and must be
backed up separately. Database backups remain sensitive.

Registration is an idempotent replacement in this transitional receiver. MG
repeats it at startup, after policy changes, and every 15 minutes, so receiver
database loss or endpoint change heals without per-seat acknowledgements. An
operator-triggered global rotation forces immediate replacement registration.
Until the next valid registration, a lost target
simply remains unavailable; authorization is never bypassed.

## Collector surface

The protected operator router exposes:

- `GET /v1/telemetry/fmans/{fman_pubkey}/seats`, which calls the authenticated
  MG seat-list RPC and returns `{ seat_id, state }` for every known seat, the
  state as [SPEC-guardian-telemetry-proxy](../../mg/specs/SPEC-guardian-telemetry-proxy.md)
  defines it, including a listing from an older MG converted to that shape.
  These values are authenticated as MG assertions, not independently verified
  federation/config bindings; and
- `GET /v1/telemetry/fmans/{fman_pubkey}/seats/{seat_id}/metrics`, which calls
  the same MG endpoint with the same capability and mirrors the selected
  guardian's HTTP status, content type, content encoding, and body bytes.

Both routes inherit the operator bearer/network boundary. They validate the
canonical MG key and seat id, load and decrypt one MG target, dial
`fedi/fman/guardian-telemetry/1`, and apply connection, request, and response
bounds. Missing targets return 404, unavailable Iroh/MG/guardian dependencies
return a coarse 503, and corrupt ciphertext returns a sanitized 500.

The same target authorizes safe-event journal list/fetch RPCs at the MG Iroh
boundary. Push-gateway exposes no HTTP routes for those verbs and is not the
journal collection path.

## Secrets, logs, and observability

The capability, Holder authorization, encryption key, Iroh locator, MG
identity, seat id, invite, raw metric body, journal identifiers, and cursors
must not appear in logs, errors, traces, or metrics labels. DTO and config
`Debug` output redacts secrets. HTTP metrics use route templates only.

Low-cardinality operational state is limited to whether telemetry is configured
and the current MG target count. The byte-preserving metrics layer is not a
privacy filter; source metrics must be fixed at their producer or governed by
explicit downstream scrape policy.
