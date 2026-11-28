-- A terminal Move run's failure summary, recorded with its result, and its
-- plain-text output, saved when its command or its terminal ends.
ALTER TABLE suplex_move_runs ADD COLUMN error TEXT;
--> statement-breakpoint
ALTER TABLE suplex_move_runs ADD COLUMN output_json TEXT;
