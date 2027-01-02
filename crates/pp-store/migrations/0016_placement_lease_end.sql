-- What a start leaves behind if nobody sends its order again before it has an answer. The
-- runtime then has to end it with what is saved here.
ALTER TABLE hosted_placement_orders ADD COLUMN lease_expires_at_ms INTEGER;
ALTER TABLE hosted_placement_orders ADD COLUMN boot_id BLOB;
ALTER TABLE hosted_placement_orders ADD COLUMN stopped_sandbox TEXT;
ALTER TABLE hosted_placement_orders ADD COLUMN start_grant TEXT;
ALTER TABLE hosted_placement_orders ADD COLUMN order_ends_at_ms INTEGER;
