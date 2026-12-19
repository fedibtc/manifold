-- The uptime history a new MG proves without a head start, when the
-- setup-payment policy requires one
-- (crates/mg/specs/SPEC-advertisement.md#readiness-gate).
--
-- history says how far this MG has proven its uptime:
-- 'upgrade_pending', when an earlier release kept only the scores and this
-- release has not recorded a slot yet, or 'since_upgrade' or
-- 'since_first_up_slot', measuring from measured_since_slot.
-- measured_up_slots counts the up slots after measured_since_slot, and
-- measured_day, measured_week and measured_month are the moving averages of
-- those slots from 0. proven_days is the longest required history whose
-- completion replaced the scores with the measured figures, 0 while they
-- still carry the head start. An upgraded MG's age at the upgrade is derived
-- from identity.created_at_ms.
ALTER TABLE uptime ADD COLUMN history TEXT NOT NULL DEFAULT 'upgrade_pending'
    CHECK (history IN ('upgrade_pending', 'since_upgrade', 'since_first_up_slot'));
ALTER TABLE uptime ADD COLUMN measured_since_slot INTEGER
    CHECK (measured_since_slot >= 0);
ALTER TABLE uptime ADD COLUMN measured_up_slots INTEGER NOT NULL DEFAULT 0
    CHECK (measured_up_slots >= 0);
ALTER TABLE uptime ADD COLUMN measured_day REAL NOT NULL DEFAULT 0
    CHECK (measured_day >= 0 AND measured_day <= 1);
ALTER TABLE uptime ADD COLUMN measured_week REAL NOT NULL DEFAULT 0
    CHECK (measured_week >= 0 AND measured_week <= 1);
ALTER TABLE uptime ADD COLUMN measured_month REAL NOT NULL DEFAULT 0
    CHECK (measured_month >= 0 AND measured_month <= 1);
ALTER TABLE uptime ADD COLUMN proven_days INTEGER NOT NULL DEFAULT 0
    CHECK (proven_days >= 0);
