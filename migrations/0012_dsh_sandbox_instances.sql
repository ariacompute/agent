-- 0012_dsh_sandbox_instances.sql — liveness for dsh sandbox owners.
--
-- Container and volume labels name the owning agent-cloud process. A process
-- renews its heartbeat here so another instance can distinguish a dead owner's
-- leftovers from a live peer's active sessions.

CREATE TABLE IF NOT EXISTS dsh_sandbox_instances (
    instance_id  TEXT PRIMARY KEY,
    heartbeat_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_dsh_sandbox_instances_heartbeat
    ON dsh_sandbox_instances (heartbeat_at);
