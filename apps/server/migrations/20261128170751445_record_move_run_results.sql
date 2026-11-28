ALTER TABLE suplex_move_runs ADD COLUMN ended_at TEXT;
--> statement-breakpoint
ALTER TABLE suplex_move_runs ADD COLUMN exit_code INTEGER;
--> statement-breakpoint
ALTER TABLE suplex_move_runs ADD COLUMN error TEXT;
--> statement-breakpoint
ALTER TABLE suplex_move_runs ADD COLUMN terminal_ended_at TEXT;
--> statement-breakpoint
ALTER TABLE suplex_move_runs ADD COLUMN output_json TEXT;
