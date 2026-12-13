-- Converge a legacy seed id (`agent-demo`, seeded through v1.15.x, and the
-- older `playground-demo`) onto the `agent-dsh` row and carry every child
-- reference with it.
--
-- Idempotent: once no legacy id is left, every statement below is a no-op, so
-- both `sqlx migrate run` and the boot path (`ensure_schema` replays this file
-- before it seeds) can run it any number of times. The statements are sent as
-- one simple-query batch, which PostgreSQL executes as a single transaction.
--
-- Order matters. `runs.agent_id` carries `REFERENCES agents(id)` in databases
-- built from `migrations/0001_init.sql` (the constraint defaults to
-- `ON UPDATE NO ACTION`), so the successor row must exist *before* the child
-- rows are re-pointed: copy the row, move the children, delete the old row.
--
-- The copy is `CREATE TEMP TABLE ... AS SELECT *` on purpose: a column added to
-- `agents` later rides along without editing a hand-written column list.
--
-- Every reference to the scratch table is schema-qualified with `pg_temp.`,
-- including the `DROP` that makes a replay safe. Unqualified, that `DROP` would
-- resolve through `search_path` and, on a database that happens to own a
-- permanent table of the same name, delete it before the temporary one exists.

DROP TABLE IF EXISTS pg_temp._legacy_seed;
CREATE TEMP TABLE pg_temp._legacy_seed AS
    SELECT * FROM agents WHERE id = 'agent-demo';
-- `agent-demo` wins when both legacy ids exist (only a hand-edited database can
-- be in that state); the other row's children still move below and the row is
-- dropped, so the deployment ends up with exactly one seed.
INSERT INTO pg_temp._legacy_seed
    SELECT * FROM agents
     WHERE id = 'playground-demo'
       AND NOT EXISTS (SELECT 1 FROM pg_temp._legacy_seed);

-- Only the seeded display name is rewritten; a name an operator set through the
-- API survives the rename.
UPDATE pg_temp._legacy_seed
   SET id = 'agent-dsh',
       name = CASE WHEN name = 'Agent Demo' THEN 'Agent DSH' ELSE name END;

-- When `agent-dsh` already exists (a database that booted once on v1.16.0, which
-- seeded the new id next to the old row) the copy is skipped. The legacy row is
-- then only drained of its child rows, so both seeds converge into the one agent
-- `A2A_DEFAULT_AGENT` points at. The successor's own columns are kept: an
-- operator may already have configured it.
INSERT INTO agents
    SELECT * FROM pg_temp._legacy_seed
     WHERE NOT EXISTS (SELECT 1 FROM agents WHERE id = 'agent-dsh');

-- The skipped copy is where the legacy row's `instructions` used to disappear:
-- the successor was seeded without them, nothing above reads them, and the
-- `DELETE` below then removed the only copy. Fold the text into a successor that
-- has none; a successor an operator already configured keeps its own.
UPDATE agents
   SET instructions = (
           SELECT instructions FROM pg_temp._legacy_seed
            WHERE instructions IS NOT NULL AND btrim(instructions) <> ''
       )
 WHERE id = 'agent-dsh'
   AND (instructions IS NULL OR btrim(instructions) = '');

UPDATE runs           SET agent_id = 'agent-dsh' WHERE agent_id IN ('agent-demo', 'playground-demo');
UPDATE agent_sessions SET agent_id = 'agent-dsh' WHERE agent_id IN ('agent-demo', 'playground-demo');
UPDATE session_turns  SET agent_id = 'agent-dsh' WHERE agent_id IN ('agent-demo', 'playground-demo');
UPDATE a2a_tasks      SET agent_id = 'agent-dsh' WHERE agent_id IN ('agent-demo', 'playground-demo');

DELETE FROM agents WHERE id IN ('agent-demo', 'playground-demo');
DROP TABLE pg_temp._legacy_seed;
