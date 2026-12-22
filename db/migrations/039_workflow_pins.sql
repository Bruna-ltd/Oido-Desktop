-- Step results pinned on a workflow's draft for test runs to use instead of running the step
-- (docs/workflow-builder.md, ADR-16): step id -> pin. Beside the draft, never in `definition` or
-- `published`, so publishing never carries them and a published run never sees them.
ALTER TABLE workflows ADD COLUMN pins TEXT CHECK (pins IS NULL OR json_valid(pins));
