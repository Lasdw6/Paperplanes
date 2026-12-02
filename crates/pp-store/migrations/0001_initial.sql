CREATE TABLE templates (
    account_id TEXT NOT NULL,
    id TEXT NOT NULL,
    image_ref TEXT NOT NULL,
    kernel_ref TEXT NOT NULL,
    PRIMARY KEY (account_id, id)
) STRICT;

CREATE TABLE profiles (
    account_id TEXT NOT NULL,
    id TEXT NOT NULL,
    template_id TEXT NOT NULL,
    definition TEXT NOT NULL,
    PRIMARY KEY (account_id, id),
    FOREIGN KEY (account_id, template_id) REFERENCES templates (account_id, id)
) STRICT;

CREATE TABLE nodes (
    account_id TEXT NOT NULL,
    id TEXT NOT NULL,
    protocol_version TEXT NOT NULL,
    PRIMARY KEY (account_id, id)
) STRICT;

CREATE TABLE sandboxes (
    account_id TEXT NOT NULL,
    id BLOB NOT NULL,
    profile_id TEXT NOT NULL,
    template_id TEXT NOT NULL,
    node_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('running', 'paused')),
    labels TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    deleted INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
    idempotency_key TEXT,
    PRIMARY KEY (account_id, id),
    UNIQUE (account_id, idempotency_key),
    FOREIGN KEY (account_id, profile_id) REFERENCES profiles (account_id, id),
    FOREIGN KEY (account_id, template_id) REFERENCES templates (account_id, id),
    FOREIGN KEY (account_id, node_id) REFERENCES nodes (account_id, id)
) STRICT;
