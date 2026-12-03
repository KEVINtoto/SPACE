ALTER TABLE browser_sessions ADD COLUMN is_default INTEGER NOT NULL DEFAULT 0;

CREATE UNIQUE INDEX browser_default_context ON browser_sessions(workspace_id)
    WHERE is_default = 1;

CREATE TABLE pending_ui_actions (
    workspace_id TEXT PRIMARY KEY NOT NULL REFERENCES workspaces(id),
    sandbox_id TEXT NOT NULL,
    boot_id TEXT NOT NULL,
    action_id TEXT NOT NULL
);
