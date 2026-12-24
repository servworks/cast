-- index action_cache_lru
CREATE INDEX "action_cache_lru" ON "action_cache" ("last_hit_at");

-- index adhoc_run_expiry
CREATE INDEX "adhoc_run_expiry" ON "adhoc_run" ("expires_at");

-- index adhoc_run_owner
CREATE INDEX "adhoc_run_owner" ON "adhoc_run" ("owner_sub");

-- index attempt_job_lookup
CREATE INDEX "attempt_job_lookup" ON "build_attempt" ("job_id");

-- index builder_name_unique
CREATE UNIQUE INDEX "builder_name_unique" ON "builder" ("name");

-- index capability_builder_system_unique
CREATE UNIQUE INDEX "capability_builder_system_unique" ON "worker_capability" ("builder_id", "system");

-- index cas_blob_lru
CREATE INDEX "cas_blob_lru" ON "cas_blob" ("last_used_at");

-- index fallback_system_builder_unique
CREATE UNIQUE INDEX "fallback_system_builder_unique" ON "system_fallback" ("system", "builder_name");

-- index feed_created_lookup
CREATE INDEX "feed_created_lookup" ON "feed" ("created_at");

-- index job_attr_unique
CREATE UNIQUE INDEX "job_attr_unique" ON "job" ("run_id", "attr");

-- index job_run_status_lookup
CREATE INDEX "job_run_status_lookup" ON "job" ("run_id", "status");

-- index job_status_lookup
CREATE INDEX "job_status_lookup" ON "job" ("status");

-- index manifest_run_lookup
CREATE INDEX "manifest_run_lookup" ON "run_manifest" ("run_id");

-- index observation_attempt_sequence
CREATE UNIQUE INDEX "observation_attempt_sequence" ON "build_observation" ("attempt_id", "sequence");

-- index oidc_login_browser
CREATE INDEX "oidc_login_browser" ON "oidc_login" ("browser_hash");

-- index oidc_login_expiry
CREATE INDEX "oidc_login_expiry" ON "oidc_login" ("expires_at");

-- index pin_owner_name_lookup
CREATE INDEX "pin_owner_name_lookup" ON "pin_owner" ("name");

-- index provenance_job_lookup
CREATE INDEX "provenance_job_lookup" ON "provenance" ("job_id");

-- index provenance_run_lookup
CREATE INDEX "provenance_run_lookup" ON "provenance" ("run_id");

-- index publish_due_lookup
CREATE INDEX "publish_due_lookup" ON "publish_queue" ("status", "next_attempt_at");

-- index publish_job_lookup
CREATE INDEX "publish_job_lookup" ON "publish_queue" ("job_id");

-- index repo_name_unique
CREATE UNIQUE INDEX "repo_name_unique" ON "repo" ("owner", "name");

-- index run_branch_created_lookup
CREATE INDEX "run_branch_created_lookup" ON "run" ("repo_id", "branch", "created_at");

-- index run_commit_lookup
CREATE INDEX "run_commit_lookup" ON "run" ("repo_id", "branch", "commit");

-- index run_created_lookup
CREATE INDEX "run_created_lookup" ON "run" ("created_at");

-- index run_event_unique
CREATE UNIQUE INDEX "run_event_unique" ON "run_event" ("key");

-- index run_parent_lookup
CREATE INDEX "run_parent_lookup" ON "run" ("parent_run_id");

-- index run_queue_priority
CREATE INDEX "run_queue_priority" ON "run" ("status", "priority", "created_at");

-- index run_repo_number_lookup
CREATE INDEX "run_repo_number_lookup" ON "run" ("repo_id", "run_number");

-- index run_status_lookup
CREATE INDEX "run_status_lookup" ON "run" ("status");

-- index run_tree_lookup
CREATE INDEX "run_tree_lookup" ON "run" ("repo_id", "tree_hash");

-- index ssh_key_fingerprint_unique
CREATE UNIQUE INDEX "ssh_key_fingerprint_unique" ON "ssh_key" ("fingerprint");

-- index ssh_key_subject_lookup
CREATE INDEX "ssh_key_subject_lookup" ON "ssh_key" ("subject");

-- index system_unique
CREATE UNIQUE INDEX "system_unique" ON "system_map" ("system");

-- index trigger_delivery_due
CREATE INDEX "trigger_delivery_due" ON "trigger_delivery" ("status", "next_attempt_at");

-- index trigger_delivery_received
CREATE INDEX "trigger_delivery_received" ON "trigger_delivery" ("received_at");

-- index web_session_expiry
CREATE INDEX "web_session_expiry" ON "web_session" ("expires_at");

-- index webhook_delivery_webhook_lookup
CREATE INDEX "webhook_delivery_webhook_lookup" ON "webhook_delivery" ("webhook_id", "created_at");

-- index webhook_repo_lookup
CREATE INDEX "webhook_repo_lookup" ON "webhook" ("repo_owner", "repo_name");

-- table action_cache
CREATE TABLE "action_cache" ( "id" varchar NOT NULL PRIMARY KEY, "env_path" varchar NOT NULL, "system" varchar NOT NULL, "job_name" varchar NOT NULL, "status" varchar NOT NULL, "outputs_json" varchar NOT NULL, "artifacts_json" varchar NOT NULL, "artifact_dir" varchar NOT NULL, "total_bytes" bigint NOT NULL, "created_at" bigint NOT NULL, "last_hit_at" bigint NOT NULL );

-- table adhoc_run
CREATE TABLE "adhoc_run" ( "id" varchar NOT NULL PRIMARY KEY, "owner_sub" varchar NOT NULL, "project_key" varchar NOT NULL, "repo_hint_id" varchar, "targets_json" varchar NOT NULL, "manifest_hash" varchar NOT NULL, "system_override" varchar, "no_cache" boolean NOT NULL, "expires_at" bigint NOT NULL, FOREIGN KEY ("id") REFERENCES "run" ("id") ON DELETE CASCADE );

-- table build_attempt
CREATE TABLE "build_attempt" ( "id" varchar NOT NULL PRIMARY KEY, "job_id" varchar NOT NULL, "log_id" varchar NOT NULL, "ordinal" integer NOT NULL, "mode" varchar NOT NULL, "status" varchar NOT NULL, "started_at" bigint NOT NULL, "finished_at" bigint, "dispatch" json_text NOT NULL, "observations_complete" boolean NOT NULL, "error" varchar, FOREIGN KEY ("job_id") REFERENCES "job" ("id") ON DELETE CASCADE );

-- table build_observation
CREATE TABLE "build_observation" ( "id" varchar NOT NULL PRIMARY KEY, "attempt_id" varchar NOT NULL, "sequence" bigint NOT NULL, "observed_at" bigint NOT NULL, "kind" varchar NOT NULL, "derivation" varchar NOT NULL, "endpoint" varchar, "authorized" boolean NOT NULL, "evidence" json_text NOT NULL, FOREIGN KEY ("attempt_id") REFERENCES "build_attempt" ("id") ON DELETE CASCADE );

-- table builder
CREATE TABLE "builder" ( "id" varchar NOT NULL PRIMARY KEY, "name" varchar NOT NULL, "address" varchar NOT NULL, "user" varchar NOT NULL, "jobs" integer NOT NULL, "speed" integer NOT NULL, "features" json_text NOT NULL, "host_key" varchar NOT NULL, "enabled" boolean NOT NULL, "last_check" bigint, "last_error" varchar , "draining" boolean NOT NULL DEFAULT false);

-- table cas_blob
CREATE TABLE "cas_blob" ( "id" varchar NOT NULL PRIMARY KEY, "size" bigint NOT NULL, "created_at" bigint NOT NULL, "last_used_at" bigint NOT NULL );

-- table feed
CREATE TABLE "feed" ( "seq" integer NOT NULL PRIMARY KEY AUTOINCREMENT, "repo_id" varchar NOT NULL, "run_id" varchar, "kind" varchar NOT NULL, "data" json_text NOT NULL, "created_at" bigint NOT NULL, FOREIGN KEY ("repo_id") REFERENCES "repo" ("id") ON DELETE CASCADE );

-- table job
CREATE TABLE "job" ( "id" varchar NOT NULL PRIMARY KEY, "run_id" varchar NOT NULL, "attr" varchar NOT NULL, "system" varchar NOT NULL, "drv_path" varchar NOT NULL, "outputs" json_text NOT NULL, "cache_status" varchar NOT NULL, "status" varchar NOT NULL, "builder" varchar, "started_at" bigint, "finished_at" bigint, "log_id" varchar, "error" varchar, "attempts" integer NOT NULL, FOREIGN KEY ("run_id") REFERENCES "run" ("id") ON DELETE CASCADE, FOREIGN KEY ("log_id") REFERENCES "log" ("id") ON DELETE SET NULL );

-- table job_eval
CREATE TABLE "job_eval" ( "id" varchar NOT NULL PRIMARY KEY, "warnings" json_text NOT NULL, "raw" json_text NOT NULL, FOREIGN KEY ("id") REFERENCES "job" ("id") ON DELETE CASCADE );

-- table job_restart
CREATE TABLE "job_restart" ( "id" varchar NOT NULL PRIMARY KEY, FOREIGN KEY ("id") REFERENCES "job" ("id") ON DELETE CASCADE );

-- table job_reuse
CREATE TABLE "job_reuse" ( "id" varchar NOT NULL PRIMARY KEY, "source_run_id" varchar NOT NULL, "source_job_id" varchar NOT NULL, "source_log_id" varchar, "source_finished_at" bigint NOT NULL, "source_error" varchar, FOREIGN KEY ("id") REFERENCES "job" ("id") ON DELETE CASCADE );

-- table job_runtime
CREATE TABLE "job_runtime" ( "id" varchar NOT NULL PRIMARY KEY, "ordinal" bigint NOT NULL, "cancel_requested" boolean NOT NULL, FOREIGN KEY ("id") REFERENCES "job" ("id") ON DELETE CASCADE );

-- table log
CREATE TABLE "log" ( "id" varchar NOT NULL PRIMARY KEY, "path" varchar NOT NULL, "size" bigint NOT NULL, "truncated" boolean NOT NULL );

-- table oidc_login
CREATE TABLE "oidc_login" ( "id" varchar NOT NULL PRIMARY KEY, "browser_hash" varchar NOT NULL, "nonce" varchar NOT NULL, "verifier" varchar NOT NULL, "provider" varchar NOT NULL, "expires_at" bigint NOT NULL, "previous_session_id" varchar );

-- table pin_generation
CREATE TABLE "pin_generation" ( "id" varchar NOT NULL PRIMARY KEY, "run_created_at" bigint NOT NULL, "queued_at" bigint NOT NULL, "publication_id" varchar NOT NULL );

-- table pin_owner
CREATE TABLE "pin_owner" ( "id" varchar NOT NULL PRIMARY KEY, "repo_id" varchar NOT NULL, "endpoint" varchar NOT NULL, "name" varchar NOT NULL, "claimed_at" bigint NOT NULL, FOREIGN KEY ("repo_id") REFERENCES "repo" ("id") ON DELETE CASCADE );

-- table provenance
CREATE TABLE "provenance" ( "id" varchar NOT NULL PRIMARY KEY, "job_id" varchar NOT NULL, "run_id" varchar NOT NULL, "repo_owner" varchar NOT NULL, "repo_name" varchar NOT NULL, "out_path" varchar NOT NULL, "subject_digest" varchar NOT NULL, "predicate_type" varchar NOT NULL, "envelope_json" varchar NOT NULL, "signer_key_id" varchar, "bank_referrer_digest" varchar, "created_at" bigint NOT NULL, FOREIGN KEY ("job_id") REFERENCES "job" ("id") ON DELETE CASCADE );

-- table publish_payload
CREATE TABLE "publish_payload" ( "id" varchar NOT NULL PRIMARY KEY, "snapshot" json_text NOT NULL, "created_at" bigint NOT NULL, "post_index" integer NOT NULL, FOREIGN KEY ("id") REFERENCES "publish_queue" ("id") ON DELETE CASCADE );

-- table publish_queue
CREATE TABLE "publish_queue" ( "id" varchar NOT NULL PRIMARY KEY, "job_id" varchar NOT NULL, "target_cache" varchar NOT NULL, "pin_name" varchar, "attempts" integer NOT NULL, "last_error" varchar, "next_attempt_at" bigint NOT NULL, "status" varchar NOT NULL );

-- table repo
CREATE TABLE "repo" ( "id" varchar NOT NULL PRIMARY KEY, "url" varchar NOT NULL, "owner" varchar NOT NULL, "name" varchar NOT NULL, "default_branch" varchar NOT NULL, "enabled" boolean NOT NULL, "poll_interval" bigint NOT NULL, "credentials_ref" varchar, "added_by" varchar NOT NULL, "created_at" bigint NOT NULL , "private" boolean NOT NULL DEFAULT false, "forge" text, "description" text, "default_priority" integer, "build_timeout_secs" bigint, "eval_timeout_secs" bigint, "max_concurrent_jobs" integer, "retention_run_age_secs" bigint, "retention_runs_per_repo" integer);

-- table repo_cache
CREATE TABLE "repo_cache" ( "id" varchar NOT NULL PRIMARY KEY, "caches" json_text NOT NULL, FOREIGN KEY ("id") REFERENCES "repo" ("id") ON DELETE CASCADE );

-- table repo_settings
CREATE TABLE "repo_settings" ( "id" varchar NOT NULL PRIMARY KEY, "config" json_text NOT NULL, "resolved" json_text, "source" varchar NOT NULL, "source_head" varchar, "source_url" varchar NOT NULL, "refs" json_text NOT NULL, "observed" json_text NOT NULL, "error" varchar, "decision" varchar NOT NULL, FOREIGN KEY ("id") REFERENCES "repo" ("id") ON DELETE CASCADE );

-- table root_record
CREATE TABLE "root_record" ( "id" varchar NOT NULL PRIMARY KEY, "run_created_at" bigint NOT NULL, "job_id" varchar NOT NULL );

-- table root_snapshot
CREATE TABLE "root_snapshot" ( "id" varchar NOT NULL PRIMARY KEY, "generation" varchar NOT NULL, "outputs" json_text NOT NULL, FOREIGN KEY ("id") REFERENCES "root_record" ("id") ON DELETE CASCADE );

-- table run
CREATE TABLE "run" ( "id" varchar NOT NULL PRIMARY KEY, "repo_id" varchar NOT NULL, "branch" varchar NOT NULL, "commit" varchar NOT NULL, "tree_hash" varchar, "status" varchar NOT NULL, "created_at" bigint NOT NULL, "started_at" bigint, "finished_at" bigint, "eval_log_id" varchar, "config" json_text NOT NULL, "error" varchar, "priority" integer NOT NULL DEFAULT 0, "parent_run_id" text, "run_number" integer, "attempt" integer NOT NULL DEFAULT 1, "pr_number" integer, FOREIGN KEY ("repo_id") REFERENCES "repo" ("id") ON DELETE CASCADE, FOREIGN KEY ("eval_log_id") REFERENCES "log" ("id") ON DELETE SET NULL );

-- table run_context
CREATE TABLE "run_context" ( "id" varchar NOT NULL PRIMARY KEY, "context" json_text NOT NULL, FOREIGN KEY ("id") REFERENCES "run" ("id") ON DELETE CASCADE );

-- table run_event
CREATE TABLE "run_event" ( "id" varchar NOT NULL PRIMARY KEY, "key" varchar NOT NULL, "context" json_text NOT NULL, FOREIGN KEY ("id") REFERENCES "run" ("id") ON DELETE CASCADE );

-- table run_lock
CREATE TABLE "run_lock" ( "id" varchar NOT NULL PRIMARY KEY, "locks" json_text NOT NULL, FOREIGN KEY ("id") REFERENCES "run" ("id") ON DELETE CASCADE );

-- table run_manifest
CREATE TABLE "run_manifest" ( "id" varchar NOT NULL PRIMARY KEY, "run_id" varchar NOT NULL, "created_at" bigint NOT NULL, "content" json_text NOT NULL, FOREIGN KEY ("run_id") REFERENCES "run" ("id") ON DELETE CASCADE );

-- table run_policy
CREATE TABLE "run_policy" ( "id" varchar NOT NULL PRIMARY KEY, "reuse_failures" boolean NOT NULL, FOREIGN KEY ("id") REFERENCES "run" ("id") ON DELETE CASCADE );

-- table secret
CREATE TABLE "secret" ( "id" varchar NOT NULL PRIMARY KEY, "repo_id" varchar, "name" varchar NOT NULL, "refs" json_text NOT NULL, "nonce" varchar NOT NULL, "ciphertext" varchar NOT NULL, "created_at" bigint NOT NULL, "environment" text, "description" text, "key_id" text, FOREIGN KEY ("repo_id") REFERENCES "repo" ("id") ON DELETE CASCADE );

-- table setting
CREATE TABLE "setting" ( "id" varchar NOT NULL PRIMARY KEY, "value" varchar NOT NULL );

-- table ssh_key
CREATE TABLE "ssh_key" ( "id" varchar NOT NULL PRIMARY KEY, "subject" varchar NOT NULL, "name" varchar NOT NULL, "public_key" varchar NOT NULL, "fingerprint" varchar NOT NULL, "permissions_json" varchar NOT NULL, "admin" boolean NOT NULL, "created_at" bigint NOT NULL , "parent_jti" text, "expires_at" bigint);

-- table system_fallback
CREATE TABLE "system_fallback" ( "id" varchar NOT NULL PRIMARY KEY, "system" varchar NOT NULL, "builder_name" varchar NOT NULL, "position" integer NOT NULL, "overflow" boolean NOT NULL, FOREIGN KEY ("builder_name") REFERENCES "builder" ("name") ON DELETE CASCADE ON UPDATE CASCADE );

-- table system_map
CREATE TABLE "system_map" ( "id" varchar NOT NULL PRIMARY KEY, "system" varchar NOT NULL, "builder_name" varchar NOT NULL, FOREIGN KEY ("builder_name") REFERENCES "builder" ("name") ON DELETE CASCADE ON UPDATE CASCADE );

-- table token
CREATE TABLE "token" ( "id" varchar NOT NULL PRIMARY KEY, "name" varchar NOT NULL, "subject" varchar NOT NULL, "scopes" json_text NOT NULL, "expiry" bigint NOT NULL, "issued_by" varchar NOT NULL, "revoked" boolean NOT NULL , "parent_jti" text, "admin" boolean);

-- table trigger_delivery
CREATE TABLE "trigger_delivery" ( "id" varchar NOT NULL PRIMARY KEY, "provider" varchar NOT NULL, "body_hash" varchar NOT NULL, "repo_id" varchar NOT NULL, "repo_url" varchar NOT NULL, "branch" varchar NOT NULL, "commit" varchar NOT NULL, "status" varchar NOT NULL, "attempts" integer NOT NULL, "next_attempt_at" bigint NOT NULL, "received_at" bigint NOT NULL, "last_error" varchar );

-- table web_session
CREATE TABLE "web_session" ( "id" varchar NOT NULL PRIMARY KEY, "subject" varchar NOT NULL, "name" varchar NOT NULL, "admin" boolean NOT NULL, "csrf" varchar NOT NULL, "provider" varchar NOT NULL, "expires_at" bigint NOT NULL );

-- table webhook
CREATE TABLE "webhook" ( "id" varchar NOT NULL PRIMARY KEY, "repo_owner" varchar, "repo_name" varchar, "url" varchar NOT NULL, "format" varchar NOT NULL, "events_json" varchar NOT NULL, "secret_ciphertext" varchar, "enabled" boolean NOT NULL, "created_at" bigint NOT NULL, "updated_at" bigint NOT NULL );

-- table webhook_delivery
CREATE TABLE "webhook_delivery" ( "id" varchar NOT NULL PRIMARY KEY, "webhook_id" varchar NOT NULL, "event" varchar NOT NULL, "payload_json" varchar NOT NULL, "status_code" integer, "response_body" varchar, "attempts" integer NOT NULL, "succeeded" boolean NOT NULL, "error" varchar, "created_at" bigint NOT NULL, "delivered_at" bigint, FOREIGN KEY ("webhook_id") REFERENCES "webhook" ("id") ON DELETE CASCADE );

-- table worker_capability
CREATE TABLE "worker_capability" ( "id" varchar NOT NULL PRIMARY KEY, "builder_id" varchar NOT NULL, "system" varchar NOT NULL, "generation" varchar NOT NULL, "fingerprint" varchar NOT NULL, "request" json_text NOT NULL, "status" varchar NOT NULL, "requested_at" bigint NOT NULL, "verified_at" bigint, "proof" json_text NOT NULL, "error" varchar, FOREIGN KEY ("builder_id") REFERENCES "builder" ("id") ON DELETE CASCADE );

-- table worker_jobs
CREATE TABLE "worker_jobs" ( "id" varchar NOT NULL PRIMARY KEY, "slots" integer NOT NULL, "probe" json_text, FOREIGN KEY ("id") REFERENCES "builder" ("id") ON DELETE CASCADE );

-- table worker_policy
CREATE TABLE "worker_policy" ( "id" varchar NOT NULL PRIMARY KEY, "trusted" boolean NOT NULL, "labels" json_text NOT NULL, FOREIGN KEY ("id") REFERENCES "builder" ("id") ON DELETE CASCADE );

