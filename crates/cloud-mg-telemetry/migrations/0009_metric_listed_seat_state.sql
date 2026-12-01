-- The lifecycle state the MG stated for each listed seat. Rows listed before
-- this migration read as unknown until the MG's next successful listing
-- replaces them.
ALTER TABLE metric_listed_seats ADD COLUMN state TEXT NOT NULL DEFAULT 'unknown'
    CHECK (state IN ('forming', 'transferring_in', 'running', 'data_loss',
                     'transferred', 'removed', 'decommissioned', 'unknown'));
