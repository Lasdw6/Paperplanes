ALTER TABLE sandboxes ADD COLUMN reclaiming INTEGER NOT NULL DEFAULT 0 CHECK (reclaiming IN (0, 1));
