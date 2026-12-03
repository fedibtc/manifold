-- The unlock seat limit (REQ-seat-capacity-default).
--
-- An MG unlocks seats over weeks: the publication's start, or the seats it
-- ran when its unlock clock started if that is more, plus the publication's
-- rate for each whole week since. The clock starts here, at the first start
-- of the release that brings the limit, with the seats that are active (not
-- decommissioned and not transferred out) then. A new MG starts it with
-- none; a restore starts it again with the restored seats.
--
-- unlock_max_seats is the limit as last written, which admission reads beside
-- the other limits. It starts at the default start of 3, or the active seats
-- if more, until the MG writes it from the publication.
ALTER TABLE offer_state ADD COLUMN seat_unlock_started_at_ms INTEGER NOT NULL DEFAULT 0
    CHECK (seat_unlock_started_at_ms >= 0);
ALTER TABLE offer_state ADD COLUMN seat_unlock_base_seats INTEGER NOT NULL DEFAULT 0
    CHECK (seat_unlock_base_seats BETWEEN 0 AND 4294967295);
ALTER TABLE offer_state ADD COLUMN unlock_max_seats INTEGER NOT NULL DEFAULT 3
    CHECK (unlock_max_seats BETWEEN 0 AND 4294967295);

UPDATE offer_state SET
    seat_unlock_started_at_ms = CAST(strftime('%s', 'now') AS INTEGER) * 1000,
    seat_unlock_base_seats = (
        SELECT COUNT(*) FROM seats s
        LEFT JOIN decommissioned_seats d USING (quote_id)
        LEFT JOIN seat_transfer_out t USING (quote_id)
        WHERE d.quote_id IS NULL AND t.quote_id IS NULL
    )
WHERE id = 1;

-- An MG with 3 or more active seats has no free slot under the new limit, so
-- a quote issued before the upgrade is refused with its refund
-- (SPEC-quote-settlement), as when admission takes the last free slot.
UPDATE offer_state SET
    unlock_max_seats = MAX(seat_unlock_base_seats, 3),
    offer_epoch = CASE WHEN seat_unlock_base_seats >= 3 THEN randomblob(32) ELSE offer_epoch END
WHERE id = 1;
