-- An agent profile can carry one specialist definition. The id names a
-- built-in definition file; NULL keeps the agent general.
ALTER TABLE suplex_profiles ADD COLUMN specialist_id TEXT;
