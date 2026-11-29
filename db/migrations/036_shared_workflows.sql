-- foreign_keys: off
-- A workflow no longer belongs to one agent: the agents that may run it are the ones that list it
-- in `agents.workflows` (none at first). Each workflow's old owner lists it, so the same agents can
-- run it as before, and deleting an agent no longer deletes its workflows. Names are unique across
-- the app now: a clash gets a number, as saving a draft does ("Daily report 2"). A run keeps the
-- agent that ran it, since the workflow no longer says. The table is copied without `agent_id`;
-- foreign keys are off meanwhile, or dropping the old one would delete its runs and schedules.
UPDATE agents SET workflows = (
    SELECT json_group_array(id) FROM (
        SELECT value AS id FROM json_each(agents.workflows)
        UNION
        SELECT w.id FROM workflows w WHERE w.agent_id = agents.id
    )
)
WHERE EXISTS (SELECT 1 FROM workflows w WHERE w.agent_id = agents.id);

ALTER TABLE workflow_runs ADD COLUMN agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL;
UPDATE workflow_runs
SET agent_id = (SELECT w.agent_id FROM workflows w WHERE w.id = workflow_runs.workflow_id);

CREATE TABLE workflows_new (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL CHECK (length(trim(name)) > 0),
    goal         TEXT NOT NULL DEFAULT '',
    definition   TEXT NOT NULL,
    created_at   INTEGER NOT NULL DEFAULT (unixepoch()),
    published    TEXT CHECK (published IS NULL OR json_valid(published)),
    published_at INTEGER
) STRICT;

INSERT INTO workflows_new (id, name, goal, definition, created_at, published, published_at)
SELECT id,
       CASE WHEN n = 1 THEN name ELSE name || ' ' || n END,
       goal, definition, created_at, published, published_at
FROM (
    SELECT *, row_number() OVER (PARTITION BY lower(name) ORDER BY created_at, rowid) AS n
    FROM workflows
);

DROP TABLE workflows;
ALTER TABLE workflows_new RENAME TO workflows;
