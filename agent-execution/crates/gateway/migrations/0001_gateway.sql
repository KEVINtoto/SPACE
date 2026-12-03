CREATE TABLE workspaces (
    id TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL,
    session_id TEXT NOT NULL UNIQUE,
    topology TEXT NOT NULL,
    state TEXT NOT NULL,
    epoch INTEGER NOT NULL DEFAULT 0,
    pending_action TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE workspace_sandboxes (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    role TEXT NOT NULL,
    sandbox_id TEXT,
    state TEXT NOT NULL,
    create_idempotency_key TEXT NOT NULL UNIQUE,
    create_request TEXT NOT NULL,
    create_submitted_at INTEGER,
    pending_operation_id TEXT,
    action_attempt INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (workspace_id, role)
);

CREATE TABLE tool_calls (
    call_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    tool TEXT NOT NULL,
    request_fingerprint BLOB NOT NULL,
    state TEXT NOT NULL,
    sandbox_id TEXT,
    process_id TEXT,
    script_path TEXT,
    dispatched_at INTEGER,
    created_at INTEGER NOT NULL,
    completed_at INTEGER,
    replay_json TEXT,
    encrypted_payload BLOB,
    encrypted_expires_at INTEGER
);

CREATE INDEX tool_calls_workspace ON tool_calls(workspace_id);
CREATE INDEX tool_calls_encrypted_expiry ON tool_calls(encrypted_expires_at);

CREATE TABLE browser_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    sandbox_role TEXT NOT NULL,
    FOREIGN KEY (workspace_id, sandbox_role) REFERENCES workspace_sandboxes(workspace_id, role)
);

CREATE TABLE computer_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    sandbox_role TEXT NOT NULL,
    FOREIGN KEY (workspace_id, sandbox_role) REFERENCES workspace_sandboxes(workspace_id, role)
);

CREATE TABLE artifacts (
    id TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE audit_events (
    id TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    call_id TEXT REFERENCES tool_calls(call_id),
    sandbox_id TEXT,
    event TEXT NOT NULL,
    state TEXT NOT NULL,
    error_code TEXT,
    wall_ms INTEGER,
    created_at INTEGER NOT NULL
);
