-- What a start leaves behind if its lease ends before it has an answer. Nobody sends the
-- order again then, so the runtime has to end it with what is saved here.
ALTER TABLE hosted_placement_orders ADD COLUMN lease_expires_at_ms INTEGER;
ALTER TABLE hosted_placement_orders ADD COLUMN boot_id BLOB;
ALTER TABLE hosted_placement_orders ADD COLUMN stopped_sandbox TEXT;
