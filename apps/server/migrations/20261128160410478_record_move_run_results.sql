-- The result of a terminal Move run, from its own process: when its command
-- ended, its exit code, and succeeded, failed, or stopped. An older run keeps
-- NULL, which reads as an unknown result.
ALTER TABLE suplex_move_runs ADD COLUMN ended_at TEXT;
--> statement-breakpoint
ALTER TABLE suplex_move_runs ADD COLUMN exit_code INTEGER;
--> statement-breakpoint
ALTER TABLE suplex_move_runs ADD COLUMN result TEXT CHECK (result IS NULL OR result IN ('succeeded', 'failed', 'stopped'));
