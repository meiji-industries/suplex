-- When a person, an agent, or the automatic archive archived the Move. NULL
-- means the Move is not archived. The unique (project_id, name) index covers
-- archived Moves too, so an archived Move keeps its name.
ALTER TABLE suplex_moves ADD COLUMN archived_at TEXT;
