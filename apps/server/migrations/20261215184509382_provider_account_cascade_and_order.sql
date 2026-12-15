ALTER TABLE suplex_provider_instances ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 1000;
--> statement-breakpoint
ALTER TABLE suplex_profiles ADD COLUMN account_mode TEXT NOT NULL DEFAULT 'cascade';
--> statement-breakpoint
UPDATE suplex_profiles SET account_mode = 'single' WHERE provider_instance_id IS NOT NULL;
