CREATE TABLE hosted_type_versions (
    account_id TEXT NOT NULL REFERENCES hosted_enrollment(account_id),
    type_id TEXT NOT NULL,
    revision TEXT NOT NULL,
    catalog_id TEXT NOT NULL,
    spec TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    internet_authorized_version INTEGER NOT NULL DEFAULT 0 CHECK (internet_authorized_version >= 0),
    PRIMARY KEY (account_id, type_id, revision)
) STRICT;
CREATE INDEX hosted_type_catalog ON hosted_type_versions(account_id, catalog_id);

CREATE TABLE hosted_types (
    account_id TEXT NOT NULL REFERENCES hosted_enrollment(account_id),
    type_id TEXT NOT NULL,
    version INTEGER NOT NULL CHECK (version >= 1),
    revision TEXT NOT NULL,
    active INTEGER NOT NULL CHECK (active IN (0, 1)),
    baseline INTEGER NOT NULL CHECK (baseline IN (0, 1)),
    internet_closed_version INTEGER NOT NULL DEFAULT 0 CHECK (internet_closed_version >= 0),
    PRIMARY KEY (account_id, type_id)
) STRICT;

-- Sandbox account_id is the local storage namespace. Hosted type rows use
-- the enrolled account. A runtime database has at most one hosted enrollment.
CREATE TABLE hosted_sandbox_types (
    account_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL,
    type_id TEXT NOT NULL,
    revision TEXT NOT NULL,
    PRIMARY KEY (account_id, sandbox_id),
    FOREIGN KEY (account_id, sandbox_id) REFERENCES sandboxes(account_id, id) ON DELETE CASCADE
) STRICT;
CREATE INDEX hosted_sandbox_type ON hosted_sandbox_types(account_id, type_id, revision);

CREATE TABLE hosted_type_profiles (
    account_id TEXT NOT NULL,
    catalog_id TEXT NOT NULL,
    PRIMARY KEY (account_id, catalog_id),
    FOREIGN KEY (account_id, catalog_id) REFERENCES profiles(account_id, id) ON DELETE CASCADE
) STRICT;

CREATE TABLE hosted_type_restores (
    account_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL,
    snapshot_id BLOB NOT NULL,
    type_id TEXT NOT NULL,
    source_revision TEXT NOT NULL,
    target_revision TEXT NOT NULL,
    PRIMARY KEY (account_id, sandbox_id),
    FOREIGN KEY (account_id, sandbox_id) REFERENCES sandboxes(account_id, id) ON DELETE CASCADE
) STRICT;
