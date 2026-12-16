ALTER TABLE suplex_environment_settings ADD COLUMN archive_retention_days INTEGER NOT NULL DEFAULT 30 CHECK (archive_retention_days >= 0);
--> statement-breakpoint
ALTER TABLE suplex_tasks ADD COLUMN retention_swept_at TEXT;
--> statement-breakpoint
CREATE INDEX suplex_tasks_archived_at_idx ON suplex_tasks(archived_at) WHERE archived_at IS NOT NULL;
