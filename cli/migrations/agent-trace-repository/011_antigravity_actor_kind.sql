BEGIN IMMEDIATE;

DROP TABLE IF EXISTS mutation_trace_scopes_v011;

CREATE TABLE mutation_trace_scopes_v011 (
    scope_id TEXT PRIMARY KEY,
    worktree_id TEXT NOT NULL,
    actor_kind TEXT NOT NULL CHECK (actor_kind IN ('claude_code', 'codex', 'antigravity', 'opencode', 'pi')),
    status TEXT NOT NULL CHECK (status IN ('never_seen', 'active', 'closed', 'abandoned')),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

INSERT INTO mutation_trace_scopes_v011 (
    scope_id,
    worktree_id,
    actor_kind,
    status,
    created_at,
    updated_at
)
SELECT
    scope_id,
    worktree_id,
    actor_kind,
    status,
    created_at,
    updated_at
FROM mutation_trace_scopes;

DROP TABLE mutation_trace_scopes;

ALTER TABLE mutation_trace_scopes_v011 RENAME TO mutation_trace_scopes;

CREATE INDEX IF NOT EXISTS idx_mutation_trace_scopes_worktree
ON mutation_trace_scopes (worktree_id);

CREATE INDEX IF NOT EXISTS idx_mutation_trace_scopes_worktree_status
ON mutation_trace_scopes (worktree_id, status);

COMMIT;
