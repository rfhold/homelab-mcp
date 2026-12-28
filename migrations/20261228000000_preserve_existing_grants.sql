CREATE TABLE homelab.mcp_policy_epochs (
    epoch uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    fingerprint text NOT NULL,
    retired boolean NOT NULL DEFAULT false
);
CREATE UNIQUE INDEX active_mcp_policy ON homelab.mcp_policy_epochs (fingerprint) WHERE NOT retired;

CREATE TABLE homelab.mcp_grant_bindings (
    grant_id text PRIMARY KEY,
    epoch uuid NOT NULL REFERENCES homelab.mcp_policy_epochs(epoch)
);

CREATE TABLE homelab.mcp_code_bindings (
    code_digest bytea PRIMARY KEY,
    epoch uuid NOT NULL REFERENCES homelab.mcp_policy_epochs(epoch),
    expires_at_ms bigint NOT NULL
);
CREATE INDEX mcp_code_expiry ON homelab.mcp_code_bindings (expires_at_ms);

CREATE TABLE homelab.mcp_legacy_admins (principal_id text PRIMARY KEY);

-- Fresh installs run application migrations before Waltr creates its schema.
DO $$
DECLARE
    legacy_epoch uuid;
BEGIN
    IF to_regclass('mcp.oauth_grants') IS NOT NULL THEN
        INSERT INTO homelab.mcp_policy_epochs (fingerprint) VALUES ('legacy') RETURNING epoch INTO legacy_epoch;
        WITH eligible AS (
            SELECT grant_id, principal_id FROM mcp.oauth_grants
            WHERE revoked_at_ms IS NULL AND jsonb_array_length(scopes::jsonb) = 8
                AND scopes::jsonb @> '["mcp:use","kubernetes:read","kubernetes:write","inventory:read","inventory:write","inventory:host-trust","deploy:read","deploy:run"]'::jsonb
        ), bindings AS (
            INSERT INTO homelab.mcp_grant_bindings (grant_id, epoch)
            SELECT grant_id, legacy_epoch FROM eligible
        )
        INSERT INTO homelab.mcp_legacy_admins SELECT DISTINCT principal_id FROM eligible;
    END IF;
END
$$;
