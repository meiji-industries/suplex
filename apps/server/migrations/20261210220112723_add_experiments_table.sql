CREATE TABLE suplex_experiments (
  key TEXT PRIMARY KEY NOT NULL,
  enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
  updated_at TEXT NOT NULL
);
--> statement-breakpoint
INSERT OR IGNORE INTO suplex_experiments (key, enabled, updated_at)
SELECT 'today-page', today_page_enabled, COALESCE(updated_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
FROM suplex_environment_settings
WHERE id = 'host' AND today_page_enabled = 1;
--> statement-breakpoint
INSERT OR IGNORE INTO suplex_experiments (key, enabled, updated_at)
SELECT 'git2', git2_enabled, COALESCE(updated_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
FROM suplex_environment_settings
WHERE id = 'host' AND git2_enabled = 1;
