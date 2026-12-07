-- SeatGrants (SPEC-seat-grant). Authority comes from the MG's signature over
-- a grant naming this install, refusal from the used and revoked nonces;
-- these tables hold the install's identity, those two refusal sets and the
-- operator's list.

-- This install's identity, drawn once when the database is created and never
-- backed up: a restore is a new install, and every grant issued before it is
-- refused there.
CREATE TABLE seat_grant_installation (
    id INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
    installation BLOB NOT NULL CHECK (
        typeof(installation) = 'blob' AND length(installation) = 32
    )
);
INSERT INTO seat_grant_installation (id, installation) VALUES (1, randomblob(32));

-- The grants this install issued: the operator's list. It grants nothing, so
-- it is display state: it shows each grant's state and shows an unused
-- grant's code again. The exact signed payload and its signature are kept so
-- the code shown again is the code that was issued; the payload carries the
-- issue time and label, and `grant_nonce` repeats its nonce as the key the
-- refusal sets join on. A restore starts the list empty: no earlier grant
-- redeems on the new install.
CREATE TABLE seat_grants (
    grant_nonce BLOB PRIMARY KEY NOT NULL CHECK (
        typeof(grant_nonce) = 'blob' AND length(grant_nonce) = 32
    ),
    payload BLOB NOT NULL,
    signature BLOB NOT NULL CHECK (
        typeof(signature) = 'blob' AND length(signature) = 64
    )
);

-- Revoked nonces. Only an unused grant is revoked, and only an unrevoked one
-- is redeemed; the writer transactions of both check the other table.
CREATE TABLE seat_grant_revocations (
    grant_nonce BLOB PRIMARY KEY NOT NULL CHECK (
        typeof(grant_nonce) = 'blob' AND length(grant_nonce) = 32
    )
);

-- The grant a seat was redeemed from, written in the transaction that admits
-- the seat. The primary key is what lets one nonce create one seat. The label
-- is the grant's, carried with the nonce in the seat's backup document so a
-- restored seat still shows which code it came from.
CREATE TABLE seat_grant_redemptions (
    grant_nonce BLOB PRIMARY KEY NOT NULL CHECK (
        typeof(grant_nonce) = 'blob' AND length(grant_nonce) = 32
    ),
    quote_id BLOB UNIQUE NOT NULL REFERENCES seats (quote_id),
    label TEXT CHECK (label IS NULL OR length(label) > 0)
);
