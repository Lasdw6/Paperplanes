CREATE TABLE hosted_lease_changes (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL UNIQUE,
    runtime_account_id TEXT NOT NULL,
    change TEXT NOT NULL,
    PRIMARY KEY (account_id, host_id, sandbox_id),
    FOREIGN KEY (account_id, host_id, sandbox_id) REFERENCES hosted_sandboxes (account_id, host_id, sandbox_id),
    FOREIGN KEY (runtime_account_id, sandbox_id) REFERENCES sandboxes (account_id, id)
) STRICT;
