CREATE TABLE IF NOT EXISTS profile_sleep_policies (
    account_id TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    policy TEXT NOT NULL,
    PRIMARY KEY (account_id, profile_id)
) STRICT;

CREATE TABLE sandbox_sleep_policies (
    account_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL,
    policy TEXT NOT NULL,
    backup_epoch_ms INTEGER,
    backup_snapshot_id BLOB,
    CHECK ((backup_epoch_ms IS NULL) = (backup_snapshot_id IS NULL)),
    PRIMARY KEY (account_id, sandbox_id),
    FOREIGN KEY (account_id, sandbox_id) REFERENCES sandboxes(account_id, id) ON DELETE CASCADE
) STRICT;
