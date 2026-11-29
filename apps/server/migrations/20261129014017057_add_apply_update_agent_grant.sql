ALTER TABLE suplex_external_agents ADD COLUMN apply_update_granted_by_user_id TEXT REFERENCES suplex_users(id);
--> statement-breakpoint
ALTER TABLE suplex_external_agents ADD COLUMN apply_update_granted_at TEXT;
--> statement-breakpoint
CREATE TABLE suplex_external_agent_update_receipts (
  agent_id text NOT NULL REFERENCES suplex_external_agents(id),
  idempotency_key text NOT NULL,
  request_hash text NOT NULL,
  outcome text NOT NULL,
  result_json text NOT NULL,
  created_at text NOT NULL,
  PRIMARY KEY (agent_id, idempotency_key)
);
--> statement-breakpoint
CREATE INDEX suplex_external_agent_update_receipts_started ON suplex_external_agent_update_receipts (outcome, created_at);
