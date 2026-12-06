-- The Iroh endpoint id the linked phone dialed from (SPEC-guardian-link): its
-- device key. Only a connection from it may use the link's later verbs. NULL
-- for a link made before links held one; that phone links again to use them.
ALTER TABLE guardian_link ADD COLUMN device_endpoint_id TEXT;
