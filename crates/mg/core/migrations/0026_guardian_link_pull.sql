-- Pull links (SPEC-guardian-link): the linked phone asks the MG for attention
-- itself, so a link may hold no hook while it stays live. Such a link is in
-- delivery 'pull': no callback, and always a device key, since only that
-- endpoint may ask. A pushed link turns 'pull' for good the first time its
-- phone asks.
--
-- attention_onset is the latest onset's random id (32 hex characters), which
-- the phone alerts on once; NULL until a reason first appears while pulling.
-- last_checked_at_ms is when the linked phone last asked; NULL until it does.
--
-- SQLite cannot widen a CHECK in place, so the table is rebuilt.
CREATE TABLE guardian_link_0026 (
    id INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
    device_label TEXT NOT NULL,
    -- JSON DkgCompletionCallback (hook URL + idempotency key); NULL once
    -- terminal or pulling.
    callback TEXT,
    linked_at_ms INTEGER NOT NULL CHECK (linked_at_ms >= 0),
    -- Count of delivered notifications; part of the next idempotency key.
    notification_seq INTEGER NOT NULL DEFAULT 0 CHECK (notification_seq >= 0),
    -- JSON array of reason codes the device was last told about and that
    -- still hold. A reason leaving and returning notifies again.
    notified_reasons TEXT NOT NULL DEFAULT '[]',
    last_notified_at_ms INTEGER,
    -- 'inactive': the gateway holds the phone until the app is opened again.
    -- 'pull': the phone asks; the MG holds no hook.
    delivery TEXT NOT NULL DEFAULT 'active'
        CHECK (delivery IN ('active', 'inactive', 'terminal', 'pull')),
    delivery_reason TEXT,
    device_endpoint_id TEXT,
    attention_onset TEXT
        CHECK (attention_onset IS NULL OR length(attention_onset) = 32),
    last_checked_at_ms INTEGER,
    CHECK (delivery != 'pull' OR (callback IS NULL AND device_endpoint_id IS NOT NULL))
);

INSERT INTO guardian_link_0026 (
    id, device_label, callback, linked_at_ms, notification_seq, notified_reasons,
    last_notified_at_ms, delivery, delivery_reason, device_endpoint_id
)
SELECT
    id, device_label, callback, linked_at_ms, notification_seq, notified_reasons,
    last_notified_at_ms, delivery, delivery_reason, device_endpoint_id
FROM guardian_link;

DROP TABLE guardian_link;
ALTER TABLE guardian_link_0026 RENAME TO guardian_link;
