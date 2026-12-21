-- Per-job model and extra harness args (issue #75): set from a workflow
-- node's `model` and `args`; the model switches the harness at delivery
-- when it differs from the agent's, and both are the record #73 reads.

ALTER TABLE tasks ADD COLUMN model TEXT;
ALTER TABLE tasks ADD COLUMN args TEXT NOT NULL DEFAULT '[]';
