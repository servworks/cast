macro_rules! entity {
    ($module:ident, $table:literal, { $($field:ident: $ty:ty),* $(,)? }) => {
        pub mod $module {
            use sea_orm::entity::prelude::*;
            use serde::Serialize;

            #[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize)]
            #[sea_orm(table_name = $table)]
            pub struct Model {
                #[sea_orm(primary_key, auto_increment = false)]
                pub id: String,
                $(pub $field: $ty,)*
            }

            #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
            pub enum Relation {}
            impl ActiveModelBehavior for ActiveModel {}
        }
    };
}

entity!(repo, "repo", {
    url: String, owner: String, name: String,
    default_branch: String, enabled: bool, poll_interval: i64,
    credentials_ref: Option<String>, added_by: String, created_at: i64,
    private: bool, forge: Option<String>, description: Option<String>,
    default_priority: Option<i32>, build_timeout_secs: Option<i64>,
    eval_timeout_secs: Option<i64>, max_concurrent_jobs: Option<i32>,
    retention_run_age_secs: Option<i64>, retention_runs_per_repo: Option<i32>,
});
entity!(run, "run", {
    repo_id: String, branch: String, commit: String, tree_hash: Option<String>,
    status: String, priority: i32, created_at: i64, started_at: Option<i64>, finished_at: Option<i64>,
    eval_log_id: Option<String>, config: Json, error: Option<String>,
    parent_run_id: Option<String>, run_number: Option<i32>, attempt: i32,
    pr_number: Option<i32>,
});
entity!(job, "job", {
    run_id: String, attr: String, system: String, drv_path: String, outputs: Json,
    cache_status: String, status: String, builder: Option<String>,
    started_at: Option<i64>, finished_at: Option<i64>, log_id: Option<String>,
    error: Option<String>, attempts: i32,
});
entity!(log, "log", { path: String, size: i64, truncated: bool });
entity!(builder, "builder", {
    name: String, address: String, user: String, jobs: i32, speed: i32,
    features: Json, host_key: String, enabled: bool, last_check: Option<i64>, last_error: Option<String>,
    draining: bool,
});
entity!(system_map, "system_map", { system: String, builder_name: String });
entity!(system_fallback, "system_fallback", {
    system: String, builder_name: String, position: i32, overflow: bool,
});
entity!(publish_queue, "publish_queue", {
    job_id: String, target_cache: String, pin_name: Option<String>, attempts: i32,
    last_error: Option<String>, next_attempt_at: i64, status: String,
});
entity!(token, "token", {
    name: String, subject: String, scopes: Json, expiry: i64, issued_by: String, revoked: bool,
    parent_jti: Option<String>, admin: Option<bool>,
});
entity!(setting, "setting", { value: String });
entity!(web_session, "web_session", {
    subject: String, name: String, admin: bool, csrf: String, provider: String,
    expires_at: i64,
});
entity!(oidc_login, "oidc_login", {
    browser_hash: String, nonce: String, verifier: String, provider: String,
    expires_at: i64, previous_session_id: Option<String>,
});
entity!(trigger_delivery, "trigger_delivery", {
    provider: String, body_hash: String, repo_id: String, repo_url: String, branch: String, commit: String,
    status: String, attempts: i32, next_attempt_at: i64, received_at: i64, last_error: Option<String>,
});
entity!(job_eval, "job_eval", { warnings: Json, raw: Json });
entity!(job_runtime, "job_runtime", { ordinal: i64, cancel_requested: bool });
entity!(job_restart, "job_restart", {});
entity!(run_policy, "run_policy", { reuse_failures: bool });
entity!(job_reuse, "job_reuse", {
    source_run_id: String, source_job_id: String, source_log_id: Option<String>,
    source_finished_at: i64, source_error: Option<String>,
});
entity!(root_record, "root_record", { run_created_at: i64, job_id: String });
entity!(root_snapshot, "root_snapshot", { generation: String, outputs: Json });
entity!(publish_payload, "publish_payload", { snapshot: Json, created_at: i64, post_index: i32 });
entity!(pin_generation, "pin_generation", { run_created_at: i64, queued_at: i64, publication_id: String });
entity!(repo_settings, "repo_settings", {
    config: Json, resolved: Option<Json>, source: String, source_head: Option<String>,
    source_url: String, refs: Json, observed: Json, error: Option<String>, decision: String,
});
entity!(run_event, "run_event", { key: String, context: Json });
entity!(run_manifest, "run_manifest", { run_id: String, created_at: i64, content: Json });
entity!(worker_capability, "worker_capability", {
    builder_id: String, system: String, generation: String, fingerprint: String,
    request: Json, status: String, requested_at: i64, verified_at: Option<i64>,
    proof: Json, error: Option<String>,
});
entity!(build_attempt, "build_attempt", {
    job_id: String, log_id: String, ordinal: i32, mode: String, status: String,
    started_at: i64, finished_at: Option<i64>, dispatch: Json,
    observations_complete: bool, error: Option<String>,
});
entity!(build_observation, "build_observation", {
    attempt_id: String, sequence: i64, observed_at: i64, kind: String,
    derivation: String, endpoint: Option<String>, authorized: bool, evidence: Json,
});
entity!(pin_owner, "pin_owner", { repo_id: String, endpoint: String, name: String, claimed_at: i64 });
entity!(repo_cache, "repo_cache", { caches: Json });
entity!(run_lock, "run_lock", { locks: Json });
entity!(secret, "secret", {
    repo_id: Option<String>, name: String, refs: Json, nonce: String, ciphertext: String,
    created_at: i64, environment: Option<String>, description: Option<String>,
    key_id: Option<String>,
});
entity!(worker_policy, "worker_policy", { trusted: bool, labels: Json });
entity!(run_context, "run_context", { context: Json });
entity!(worker_jobs, "worker_jobs", { slots: i32, probe: Option<Json> });
entity!(ssh_key, "ssh_key", {
    subject: String, name: String, public_key: String, fingerprint: String,
    permissions_json: String, admin: bool, created_at: i64,
    parent_jti: Option<String>, expires_at: Option<i64>,
});
entity!(cas_blob, "cas_blob", {
    size: i64, created_at: i64, last_used_at: i64,
});
entity!(adhoc_run, "adhoc_run", {
    owner_sub: String, project_key: String, repo_hint_id: Option<String>,
    targets_json: String, manifest_hash: String, system_override: Option<String>,
    no_cache: bool, expires_at: i64,
});
entity!(action_cache, "action_cache", {
    env_path: String, system: String, job_name: String, status: String,
    outputs_json: String, artifacts_json: String, artifact_dir: String,
    total_bytes: i64, created_at: i64, last_hit_at: i64,
});
entity!(provenance, "provenance", {
    job_id: String, run_id: String, repo_owner: String, repo_name: String,
    out_path: String, subject_digest: String, predicate_type: String,
    envelope_json: String, signer_key_id: Option<String>,
    bank_referrer_digest: Option<String>, created_at: i64,
});
entity!(webhook, "webhook", {
    repo_owner: Option<String>, repo_name: Option<String>, url: String,
    format: String, events_json: String, secret_ciphertext: Option<String>,
    enabled: bool, created_at: i64, updated_at: i64,
});
entity!(webhook_delivery, "webhook_delivery", {
    webhook_id: String, event: String, payload_json: String,
    status_code: Option<i32>, response_body: Option<String>,
    attempts: i32, succeeded: bool, error: Option<String>,
    created_at: i64, delivered_at: Option<i64>,
});

pub mod feed {
    use sea_orm::entity::prelude::*;
    use serde::Serialize;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize)]
    #[sea_orm(table_name = "feed")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub seq: i64,
        pub repo_id: String,
        pub run_id: Option<String>,
        pub kind: String,
        pub data: Json,
        pub created_at: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}
