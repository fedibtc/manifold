-- The reasons a pulling phone is answered with get_attention_reasons
-- (SPEC-guardian-link): a JSON array with one entry per reason that holds,
-- each {"code", "onset", "release", "read_at_ms"}. `release` is the security
-- release a security entry is about; `read_at_ms` is when the phone first
-- read the entry. Reasons that held before this migration get an entry the
-- next time the reasons are read.
ALTER TABLE guardian_link ADD COLUMN attention_entries TEXT NOT NULL DEFAULT '[]';
