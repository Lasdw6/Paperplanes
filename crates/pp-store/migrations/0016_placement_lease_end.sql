-- What a start leaves behind if nobody sends its order again before it has an answer. The
-- runtime then has to end it with what is saved here. Orders from before this version have
-- none of it, so a pending one would stay pending. No server has one: nobody used orders
-- with schema 15.
ALTER TABLE hosted_placement_orders ADD COLUMN lease_expires_at_ms INTEGER;
ALTER TABLE hosted_placement_orders ADD COLUMN boot_id BLOB;
ALTER TABLE hosted_placement_orders ADD COLUMN stopped_sandbox TEXT;
ALTER TABLE hosted_placement_orders ADD COLUMN start_grant TEXT;
ALTER TABLE hosted_placement_orders ADD COLUMN order_ends_at_ms INTEGER;
-- Who signed the last order that started it. Without a valid signer it gets no grant.
ALTER TABLE hosted_placement_orders ADD COLUMN order_signer TEXT;
