-- Never persist bearer tokens, download URLs, file contents or form text.
CREATE TABLE mcp_approvals (
    id uuid PRIMARY KEY,
    kb_id uuid NOT NULL REFERENCES knowledge_bases(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_id uuid NOT NULL,
    tool text NOT NULL,
    fingerprint text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','expired','declined','running','done','failed')),
    decision text,
    decided_at timestamptz
);
CREATE UNIQUE INDEX mcp_active_request ON mcp_approvals(kb_id,user_id,token_id,fingerprint)
    WHERE status IN ('pending','running');
CREATE INDEX mcp_approval_history ON mcp_approvals(kb_id,created_at DESC);
