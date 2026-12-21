column action_cache.artifact_dir character varying NO 
column action_cache.artifacts_json character varying NO 
column action_cache.created_at bigint NO 
column action_cache.env_path character varying NO 
column action_cache.id character varying NO 
column action_cache.job_name character varying NO 
column action_cache.last_hit_at bigint NO 
column action_cache.outputs_json character varying NO 
column action_cache.status character varying NO 
column action_cache.system character varying NO 
column action_cache.total_bytes bigint NO 
column adhoc_run.expires_at bigint NO 
column adhoc_run.id character varying NO 
column adhoc_run.manifest_hash character varying NO 
column adhoc_run.no_cache boolean NO 
column adhoc_run.owner_sub character varying NO 
column adhoc_run.project_key character varying NO 
column adhoc_run.repo_hint_id character varying YES 
column adhoc_run.system_override character varying YES 
column adhoc_run.targets_json character varying NO 
column build_attempt.dispatch json NO 
column build_attempt.error character varying YES 
column build_attempt.finished_at bigint YES 
column build_attempt.id character varying NO 
column build_attempt.job_id character varying NO 
column build_attempt.log_id character varying NO 
column build_attempt.mode character varying NO 
column build_attempt.observations_complete boolean NO 
column build_attempt.ordinal integer NO 
column build_attempt.started_at bigint NO 
column build_attempt.status character varying NO 
column build_observation.attempt_id character varying NO 
column build_observation.authorized boolean NO 
column build_observation.derivation character varying NO 
column build_observation.endpoint character varying YES 
column build_observation.evidence json NO 
column build_observation.id character varying NO 
column build_observation.kind character varying NO 
column build_observation.observed_at bigint NO 
column build_observation.sequence bigint NO 
column builder.address character varying NO 
column builder.draining boolean NO false
column builder.enabled boolean NO 
column builder.features json NO 
column builder.host_key character varying NO 
column builder.id character varying NO 
column builder.jobs integer NO 
column builder.last_check bigint YES 
column builder.last_error character varying YES 
column builder.name character varying NO 
column builder.speed integer NO 
column builder.user character varying NO 
column cas_blob.created_at bigint NO 
column cas_blob.id character varying NO 
column cas_blob.last_used_at bigint NO 
column cas_blob.size bigint NO 
column feed.created_at bigint NO 
column feed.data json NO 
column feed.kind character varying NO 
column feed.repo_id character varying NO 
column feed.run_id character varying YES 
column feed.seq bigint NO nextval('feed_seq_seq'::regclass)
column job.attempts integer NO 
column job.attr character varying NO 
column job.builder character varying YES 
column job.cache_status character varying NO 
column job.drv_path character varying NO 
column job.error character varying YES 
column job.finished_at bigint YES 
column job.id character varying NO 
column job.log_id character varying YES 
column job.outputs json NO 
column job.run_id character varying NO 
column job.started_at bigint YES 
column job.status character varying NO 
column job.system character varying NO 
column job_eval.id character varying NO 
column job_eval.raw json NO 
column job_eval.warnings json NO 
column job_restart.id character varying NO 
column job_reuse.id character varying NO 
column job_reuse.source_error character varying YES 
column job_reuse.source_finished_at bigint NO 
column job_reuse.source_job_id character varying NO 
column job_reuse.source_log_id character varying YES 
column job_reuse.source_run_id character varying NO 
column job_runtime.cancel_requested boolean NO 
column job_runtime.id character varying NO 
column job_runtime.ordinal bigint NO 
column log.id character varying NO 
column log.path character varying NO 
column log.size bigint NO 
column log.truncated boolean NO 
column oidc_login.browser_hash character varying NO 
column oidc_login.expires_at bigint NO 
column oidc_login.id character varying NO 
column oidc_login.nonce character varying NO 
column oidc_login.previous_session_id character varying YES 
column oidc_login.provider character varying NO 
column oidc_login.verifier character varying NO 
column pin_generation.id character varying NO 
column pin_generation.publication_id character varying NO 
column pin_generation.queued_at bigint NO 
column pin_generation.run_created_at bigint NO 
column pin_owner.claimed_at bigint NO 
column pin_owner.endpoint character varying NO 
column pin_owner.id character varying NO 
column pin_owner.name character varying NO 
column pin_owner.repo_id character varying NO 
column provenance.bank_referrer_digest character varying YES 
column provenance.created_at bigint NO 
column provenance.envelope_json character varying NO 
column provenance.id character varying NO 
column provenance.job_id character varying NO 
column provenance.out_path character varying NO 
column provenance.predicate_type character varying NO 
column provenance.repo_name character varying NO 
column provenance.repo_owner character varying NO 
column provenance.run_id character varying NO 
column provenance.signer_key_id character varying YES 
column provenance.subject_digest character varying NO 
column publish_payload.created_at bigint NO 
column publish_payload.id character varying NO 
column publish_payload.post_index integer NO 
column publish_payload.snapshot json NO 
column publish_queue.attempts integer NO 
column publish_queue.id character varying NO 
column publish_queue.job_id character varying NO 
column publish_queue.last_error character varying YES 
column publish_queue.next_attempt_at bigint NO 
column publish_queue.pin_name character varying YES 
column publish_queue.status character varying NO 
column publish_queue.target_cache character varying NO 
column repo.added_by character varying NO 
column repo.build_timeout_secs bigint YES 
column repo.created_at bigint NO 
column repo.credentials_ref character varying YES 
column repo.default_branch character varying NO 
column repo.default_priority integer YES 
column repo.description text YES 
column repo.enabled boolean NO 
column repo.eval_timeout_secs bigint YES 
column repo.forge text YES 
column repo.id character varying NO 
column repo.max_concurrent_jobs integer YES 
column repo.name character varying NO 
column repo.owner character varying NO 
column repo.poll_interval bigint NO 
column repo.private boolean NO false
column repo.retention_run_age_secs bigint YES 
column repo.retention_runs_per_repo integer YES 
column repo.url character varying NO 
column repo_cache.caches json NO 
column repo_cache.id character varying NO 
column repo_settings.config json NO 
column repo_settings.decision character varying NO 
column repo_settings.error character varying YES 
column repo_settings.id character varying NO 
column repo_settings.observed json NO 
column repo_settings.refs json NO 
column repo_settings.resolved json YES 
column repo_settings.source character varying NO 
column repo_settings.source_head character varying YES 
column repo_settings.source_url character varying NO 
column root_record.id character varying NO 
column root_record.job_id character varying NO 
column root_record.run_created_at bigint NO 
column root_snapshot.generation character varying NO 
column root_snapshot.id character varying NO 
column root_snapshot.outputs json NO 
column run.attempt integer NO 1
column run.branch character varying NO 
column run.commit character varying NO 
column run.config json NO 
column run.created_at bigint NO 
column run.error character varying YES 
column run.eval_log_id character varying YES 
column run.finished_at bigint YES 
column run.id character varying NO 
column run.parent_run_id text YES 
column run.pr_number integer YES 
column run.priority integer NO 0
column run.repo_id character varying NO 
column run.run_number integer YES 
column run.started_at bigint YES 
column run.status character varying NO 
column run.tree_hash character varying YES 
column run_context.context json NO 
column run_context.id character varying NO 
column run_event.context json NO 
column run_event.id character varying NO 
column run_event.key character varying NO 
column run_lock.id character varying NO 
column run_lock.locks json NO 
column run_manifest.content json NO 
column run_manifest.created_at bigint NO 
column run_manifest.id character varying NO 
column run_manifest.run_id character varying NO 
column run_policy.id character varying NO 
column run_policy.reuse_failures boolean NO 
column secret.ciphertext character varying NO 
column secret.created_at bigint NO 
column secret.description text YES 
column secret.environment text YES 
column secret.id character varying NO 
column secret.key_id text YES 
column secret.name character varying NO 
column secret.nonce character varying NO 
column secret.refs json NO 
column secret.repo_id character varying YES 
column setting.id character varying NO 
column setting.value character varying NO 
column ssh_key.admin boolean NO 
column ssh_key.created_at bigint NO 
column ssh_key.expires_at bigint YES 
column ssh_key.fingerprint character varying NO 
column ssh_key.id character varying NO 
column ssh_key.name character varying NO 
column ssh_key.parent_jti text YES 
column ssh_key.permissions_json character varying NO 
column ssh_key.public_key character varying NO 
column ssh_key.subject character varying NO 
column system_map.builder_name character varying NO 
column system_map.id character varying NO 
column system_map.system character varying NO 
column token.admin boolean NO false
column token.expiry bigint NO 
column token.id character varying NO 
column token.issued_by character varying NO 
column token.name character varying NO 
column token.parent_jti text YES 
column token.revoked boolean NO 
column token.scopes json NO 
column token.subject character varying NO 
column trigger_delivery.attempts integer NO 
column trigger_delivery.body_hash character varying NO 
column trigger_delivery.branch character varying NO 
column trigger_delivery.commit character varying NO 
column trigger_delivery.id character varying NO 
column trigger_delivery.last_error character varying YES 
column trigger_delivery.next_attempt_at bigint NO 
column trigger_delivery.provider character varying NO 
column trigger_delivery.received_at bigint NO 
column trigger_delivery.repo_id character varying NO 
column trigger_delivery.repo_url character varying NO 
column trigger_delivery.status character varying NO 
column web_session.admin boolean NO 
column web_session.csrf character varying NO 
column web_session.expires_at bigint NO 
column web_session.id character varying NO 
column web_session.name character varying NO 
column web_session.provider character varying NO 
column web_session.subject character varying NO 
column webhook.created_at bigint NO 
column webhook.enabled boolean NO 
column webhook.events_json character varying NO 
column webhook.format character varying NO 
column webhook.id character varying NO 
column webhook.repo_name character varying YES 
column webhook.repo_owner character varying YES 
column webhook.secret_ciphertext character varying YES 
column webhook.updated_at bigint NO 
column webhook.url character varying NO 
column webhook_delivery.attempts integer NO 
column webhook_delivery.created_at bigint NO 
column webhook_delivery.delivered_at bigint YES 
column webhook_delivery.error character varying YES 
column webhook_delivery.event character varying NO 
column webhook_delivery.id character varying NO 
column webhook_delivery.payload_json character varying NO 
column webhook_delivery.response_body character varying YES 
column webhook_delivery.status_code integer YES 
column webhook_delivery.succeeded boolean NO 
column webhook_delivery.webhook_id character varying NO 
column worker_capability.builder_id character varying NO 
column worker_capability.error character varying YES 
column worker_capability.fingerprint character varying NO 
column worker_capability.generation character varying NO 
column worker_capability.id character varying NO 
column worker_capability.proof json NO 
column worker_capability.request json NO 
column worker_capability.requested_at bigint NO 
column worker_capability.status character varying NO 
column worker_capability.system character varying NO 
column worker_capability.verified_at bigint YES 
column worker_jobs.id character varying NO 
column worker_jobs.probe json YES 
column worker_jobs.slots integer NO 
column worker_policy.id character varying NO 
column worker_policy.labels json NO 
column worker_policy.trusted boolean NO 
constraint action_cache.action_cache_pkey PRIMARY KEY (id)
constraint adhoc_run.adhoc_run_fk FOREIGN KEY (id) REFERENCES run(id) ON DELETE CASCADE
constraint adhoc_run.adhoc_run_pkey PRIMARY KEY (id)
constraint build_attempt.build_attempt_job_id_fkey FOREIGN KEY (job_id) REFERENCES job(id) ON DELETE CASCADE
constraint build_attempt.build_attempt_pkey PRIMARY KEY (id)
constraint build_observation.build_observation_attempt_id_fkey FOREIGN KEY (attempt_id) REFERENCES build_attempt(id) ON DELETE CASCADE
constraint build_observation.build_observation_pkey PRIMARY KEY (id)
constraint builder.builder_pkey PRIMARY KEY (id)
constraint cas_blob.cas_blob_pkey PRIMARY KEY (id)
constraint feed.feed_pkey PRIMARY KEY (seq)
constraint feed.feed_repo_id_fkey FOREIGN KEY (repo_id) REFERENCES repo(id) ON DELETE CASCADE
constraint job.job_log_fk FOREIGN KEY (log_id) REFERENCES log(id) ON DELETE SET NULL
constraint job.job_pkey PRIMARY KEY (id)
constraint job.job_run_fk FOREIGN KEY (run_id) REFERENCES run(id) ON DELETE CASCADE
constraint job_eval.job_eval_fk FOREIGN KEY (id) REFERENCES job(id) ON DELETE CASCADE
constraint job_eval.job_eval_pkey PRIMARY KEY (id)
constraint job_restart.job_restart_fk FOREIGN KEY (id) REFERENCES job(id) ON DELETE CASCADE
constraint job_restart.job_restart_pkey PRIMARY KEY (id)
constraint job_reuse.job_reuse_fk FOREIGN KEY (id) REFERENCES job(id) ON DELETE CASCADE
constraint job_reuse.job_reuse_pkey PRIMARY KEY (id)
constraint job_runtime.job_runtime_fk FOREIGN KEY (id) REFERENCES job(id) ON DELETE CASCADE
constraint job_runtime.job_runtime_pkey PRIMARY KEY (id)
constraint log.log_pkey PRIMARY KEY (id)
constraint oidc_login.oidc_login_pkey PRIMARY KEY (id)
constraint pin_generation.pin_generation_pkey PRIMARY KEY (id)
constraint pin_owner.pin_owner_pkey PRIMARY KEY (id)
constraint pin_owner.pin_owner_repo_id_fkey FOREIGN KEY (repo_id) REFERENCES repo(id) ON DELETE CASCADE
constraint provenance.provenance_job_fk FOREIGN KEY (job_id) REFERENCES job(id) ON DELETE CASCADE
constraint provenance.provenance_pkey PRIMARY KEY (id)
constraint publish_payload.publish_payload_fk FOREIGN KEY (id) REFERENCES publish_queue(id) ON DELETE CASCADE
constraint publish_payload.publish_payload_pkey PRIMARY KEY (id)
constraint publish_queue.publish_queue_pkey1 PRIMARY KEY (id)
constraint repo.repo_pkey PRIMARY KEY (id)
constraint repo_cache.repo_cache_id_fkey FOREIGN KEY (id) REFERENCES repo(id) ON DELETE CASCADE
constraint repo_cache.repo_cache_pkey PRIMARY KEY (id)
constraint repo_settings.repo_settings_id_fkey FOREIGN KEY (id) REFERENCES repo(id) ON DELETE CASCADE
constraint repo_settings.repo_settings_pkey PRIMARY KEY (id)
constraint root_record.root_record_pkey PRIMARY KEY (id)
constraint root_snapshot.root_snapshot_fk FOREIGN KEY (id) REFERENCES root_record(id) ON DELETE CASCADE
constraint root_snapshot.root_snapshot_pkey PRIMARY KEY (id)
constraint run.run_log_fk FOREIGN KEY (eval_log_id) REFERENCES log(id) ON DELETE SET NULL
constraint run.run_pkey PRIMARY KEY (id)
constraint run.run_repo_fk FOREIGN KEY (repo_id) REFERENCES repo(id) ON DELETE CASCADE
constraint run_context.run_context_id_fkey FOREIGN KEY (id) REFERENCES run(id) ON DELETE CASCADE
constraint run_context.run_context_pkey PRIMARY KEY (id)
constraint run_event.run_event_id_fkey FOREIGN KEY (id) REFERENCES run(id) ON DELETE CASCADE
constraint run_event.run_event_pkey PRIMARY KEY (id)
constraint run_lock.run_lock_id_fkey FOREIGN KEY (id) REFERENCES run(id) ON DELETE CASCADE
constraint run_lock.run_lock_pkey PRIMARY KEY (id)
constraint run_manifest.run_manifest_pkey PRIMARY KEY (id)
constraint run_manifest.run_manifest_run_id_fkey FOREIGN KEY (run_id) REFERENCES run(id) ON DELETE CASCADE
constraint run_policy.run_policy_fk FOREIGN KEY (id) REFERENCES run(id) ON DELETE CASCADE
constraint run_policy.run_policy_pkey PRIMARY KEY (id)
constraint secret.secret_pkey PRIMARY KEY (id)
constraint secret.secret_repo_id_fkey FOREIGN KEY (repo_id) REFERENCES repo(id) ON DELETE CASCADE
constraint setting.setting_pkey PRIMARY KEY (id)
constraint ssh_key.ssh_key_pkey PRIMARY KEY (id)
constraint system_map.system_builder_fk FOREIGN KEY (builder_name) REFERENCES builder(name) ON UPDATE CASCADE ON DELETE CASCADE
constraint system_map.system_map_pkey PRIMARY KEY (id)
constraint token.token_pkey PRIMARY KEY (id)
constraint trigger_delivery.hook_delivery_pkey PRIMARY KEY (id)
constraint web_session.web_session_pkey PRIMARY KEY (id)
constraint webhook.webhook_pkey PRIMARY KEY (id)
constraint webhook_delivery.webhook_delivery_pkey PRIMARY KEY (id)
constraint webhook_delivery.webhook_delivery_webhook_fk FOREIGN KEY (webhook_id) REFERENCES webhook(id) ON DELETE CASCADE
constraint worker_capability.worker_capability_builder_id_fkey FOREIGN KEY (builder_id) REFERENCES builder(id) ON DELETE CASCADE
constraint worker_capability.worker_capability_pkey PRIMARY KEY (id)
constraint worker_jobs.worker_jobs_id_fkey FOREIGN KEY (id) REFERENCES builder(id) ON DELETE CASCADE
constraint worker_jobs.worker_jobs_pkey PRIMARY KEY (id)
constraint worker_policy.worker_policy_id_fkey FOREIGN KEY (id) REFERENCES builder(id) ON DELETE CASCADE
constraint worker_policy.worker_policy_pkey PRIMARY KEY (id)
index action_cache_lru CREATE INDEX action_cache_lru ON action_cache USING btree (last_hit_at)
index action_cache_pkey CREATE UNIQUE INDEX action_cache_pkey ON action_cache USING btree (id)
index adhoc_run_expiry CREATE INDEX adhoc_run_expiry ON adhoc_run USING btree (expires_at)
index adhoc_run_owner CREATE INDEX adhoc_run_owner ON adhoc_run USING btree (owner_sub)
index adhoc_run_pkey CREATE UNIQUE INDEX adhoc_run_pkey ON adhoc_run USING btree (id)
index attempt_job_lookup CREATE INDEX attempt_job_lookup ON build_attempt USING btree (job_id)
index build_attempt_pkey CREATE UNIQUE INDEX build_attempt_pkey ON build_attempt USING btree (id)
index build_observation_pkey CREATE UNIQUE INDEX build_observation_pkey ON build_observation USING btree (id)
index builder_name_unique CREATE UNIQUE INDEX builder_name_unique ON builder USING btree (name)
index builder_pkey CREATE UNIQUE INDEX builder_pkey ON builder USING btree (id)
index capability_builder_system_unique CREATE UNIQUE INDEX capability_builder_system_unique ON worker_capability USING btree (builder_id, system)
index cas_blob_lru CREATE INDEX cas_blob_lru ON cas_blob USING btree (last_used_at)
index cas_blob_pkey CREATE UNIQUE INDEX cas_blob_pkey ON cas_blob USING btree (id)
index feed_created_lookup CREATE INDEX feed_created_lookup ON feed USING btree (created_at)
index feed_pkey CREATE UNIQUE INDEX feed_pkey ON feed USING btree (seq)
index hook_delivery_pkey CREATE UNIQUE INDEX hook_delivery_pkey ON trigger_delivery USING btree (id)
index job_attr_unique CREATE UNIQUE INDEX job_attr_unique ON job USING btree (run_id, attr)
index job_eval_pkey CREATE UNIQUE INDEX job_eval_pkey ON job_eval USING btree (id)
index job_pkey CREATE UNIQUE INDEX job_pkey ON job USING btree (id)
index job_restart_pkey CREATE UNIQUE INDEX job_restart_pkey ON job_restart USING btree (id)
index job_reuse_pkey CREATE UNIQUE INDEX job_reuse_pkey ON job_reuse USING btree (id)
index job_run_status_lookup CREATE INDEX job_run_status_lookup ON job USING btree (run_id, status)
index job_runtime_pkey CREATE UNIQUE INDEX job_runtime_pkey ON job_runtime USING btree (id)
index job_status_lookup CREATE INDEX job_status_lookup ON job USING btree (status)
index log_pkey CREATE UNIQUE INDEX log_pkey ON log USING btree (id)
index manifest_run_lookup CREATE INDEX manifest_run_lookup ON run_manifest USING btree (run_id)
index observation_attempt_sequence CREATE UNIQUE INDEX observation_attempt_sequence ON build_observation USING btree (attempt_id, sequence)
index oidc_login_browser CREATE INDEX oidc_login_browser ON oidc_login USING btree (browser_hash)
index oidc_login_expiry CREATE INDEX oidc_login_expiry ON oidc_login USING btree (expires_at)
index oidc_login_pkey CREATE UNIQUE INDEX oidc_login_pkey ON oidc_login USING btree (id)
index pin_generation_pkey CREATE UNIQUE INDEX pin_generation_pkey ON pin_generation USING btree (id)
index pin_owner_name_lookup CREATE INDEX pin_owner_name_lookup ON pin_owner USING btree (name)
index pin_owner_pkey CREATE UNIQUE INDEX pin_owner_pkey ON pin_owner USING btree (id)
index provenance_job_lookup CREATE INDEX provenance_job_lookup ON provenance USING btree (job_id)
index provenance_pkey CREATE UNIQUE INDEX provenance_pkey ON provenance USING btree (id)
index provenance_run_lookup CREATE INDEX provenance_run_lookup ON provenance USING btree (run_id)
index publish_due_lookup CREATE INDEX publish_due_lookup ON publish_queue USING btree (status, next_attempt_at)
index publish_job_lookup CREATE INDEX publish_job_lookup ON publish_queue USING btree (job_id)
index publish_payload_pkey CREATE UNIQUE INDEX publish_payload_pkey ON publish_payload USING btree (id)
index publish_queue_pkey1 CREATE UNIQUE INDEX publish_queue_pkey1 ON publish_queue USING btree (id)
index repo_cache_pkey CREATE UNIQUE INDEX repo_cache_pkey ON repo_cache USING btree (id)
index repo_name_unique CREATE UNIQUE INDEX repo_name_unique ON repo USING btree (owner, name)
index repo_pkey CREATE UNIQUE INDEX repo_pkey ON repo USING btree (id)
index repo_settings_pkey CREATE UNIQUE INDEX repo_settings_pkey ON repo_settings USING btree (id)
index root_record_pkey CREATE UNIQUE INDEX root_record_pkey ON root_record USING btree (id)
index root_snapshot_pkey CREATE UNIQUE INDEX root_snapshot_pkey ON root_snapshot USING btree (id)
index run_branch_created_lookup CREATE INDEX run_branch_created_lookup ON run USING btree (repo_id, branch, created_at)
index run_commit_lookup CREATE INDEX run_commit_lookup ON run USING btree (repo_id, branch, commit)
index run_context_pkey CREATE UNIQUE INDEX run_context_pkey ON run_context USING btree (id)
index run_created_lookup CREATE INDEX run_created_lookup ON run USING btree (created_at)
index run_event_pkey CREATE UNIQUE INDEX run_event_pkey ON run_event USING btree (id)
index run_event_unique CREATE UNIQUE INDEX run_event_unique ON run_event USING btree (key)
index run_lock_pkey CREATE UNIQUE INDEX run_lock_pkey ON run_lock USING btree (id)
index run_manifest_pkey CREATE UNIQUE INDEX run_manifest_pkey ON run_manifest USING btree (id)
index run_parent_lookup CREATE INDEX run_parent_lookup ON run USING btree (parent_run_id)
index run_pkey CREATE UNIQUE INDEX run_pkey ON run USING btree (id)
index run_policy_pkey CREATE UNIQUE INDEX run_policy_pkey ON run_policy USING btree (id)
index run_queue_priority CREATE INDEX run_queue_priority ON run USING btree (status, priority, created_at)
index run_repo_number_lookup CREATE INDEX run_repo_number_lookup ON run USING btree (repo_id, run_number)
index run_status_lookup CREATE INDEX run_status_lookup ON run USING btree (status)
index run_tree_lookup CREATE INDEX run_tree_lookup ON run USING btree (repo_id, tree_hash)
index secret_pkey CREATE UNIQUE INDEX secret_pkey ON secret USING btree (id)
index setting_pkey CREATE UNIQUE INDEX setting_pkey ON setting USING btree (id)
index ssh_key_fingerprint_unique CREATE UNIQUE INDEX ssh_key_fingerprint_unique ON ssh_key USING btree (fingerprint)
index ssh_key_pkey CREATE UNIQUE INDEX ssh_key_pkey ON ssh_key USING btree (id)
index ssh_key_subject_lookup CREATE INDEX ssh_key_subject_lookup ON ssh_key USING btree (subject)
index system_map_pkey CREATE UNIQUE INDEX system_map_pkey ON system_map USING btree (id)
index system_unique CREATE UNIQUE INDEX system_unique ON system_map USING btree (system)
index token_pkey CREATE UNIQUE INDEX token_pkey ON token USING btree (id)
index trigger_delivery_due CREATE INDEX trigger_delivery_due ON trigger_delivery USING btree (status, next_attempt_at)
index trigger_delivery_received CREATE INDEX trigger_delivery_received ON trigger_delivery USING btree (received_at)
index web_session_expiry CREATE INDEX web_session_expiry ON web_session USING btree (expires_at)
index web_session_pkey CREATE UNIQUE INDEX web_session_pkey ON web_session USING btree (id)
index webhook_delivery_pkey CREATE UNIQUE INDEX webhook_delivery_pkey ON webhook_delivery USING btree (id)
index webhook_delivery_webhook_lookup CREATE INDEX webhook_delivery_webhook_lookup ON webhook_delivery USING btree (webhook_id, created_at)
index webhook_pkey CREATE UNIQUE INDEX webhook_pkey ON webhook USING btree (id)
index webhook_repo_lookup CREATE INDEX webhook_repo_lookup ON webhook USING btree (repo_owner, repo_name)
index worker_capability_pkey CREATE UNIQUE INDEX worker_capability_pkey ON worker_capability USING btree (id)
index worker_jobs_pkey CREATE UNIQUE INDEX worker_jobs_pkey ON worker_jobs USING btree (id)
index worker_policy_pkey CREATE UNIQUE INDEX worker_policy_pkey ON worker_policy USING btree (id)
