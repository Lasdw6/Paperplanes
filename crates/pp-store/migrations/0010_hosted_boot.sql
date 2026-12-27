-- A record made before this migration has no verified boot identity.
ALTER TABLE hosted_sandboxes ADD COLUMN boot_id BLOB
    CHECK (boot_id IS NULL OR length(boot_id) = 16);
