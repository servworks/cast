use sea_orm::prelude::Json;
use sea_orm_migration::prelude::*;

trait Frozen {
    fn define(name: &str) -> ColumnDef;
}

macro_rules! frozen_type {
    ($($ty:ty => $method:ident, $required:expr;)*) => {$(
        impl Frozen for $ty {
            fn define(name: &str) -> ColumnDef {
                let mut column = ColumnDef::new(Alias::new(name));
                column.$method();
                if $required {
                    column.not_null();
                }
                column
            }
        }
    )*};
}

frozen_type! {
    String => string, true;
    Option<String> => string, false;
    i64 => big_integer, true;
    Option<i64> => big_integer, false;
    i32 => integer, true;
    Option<i32> => integer, false;
    bool => boolean, true;
    Json => json, true;
    Option<Json> => json, false;
}

macro_rules! frozen {
    ($($table:ident { $($field:ident: $ty:ty),* $(,)? })*) => {$(
        pub(super) fn $table() -> TableCreateStatement {
            Table::create()
                .table(Alias::new(stringify!($table)))
                .col(ColumnDef::new(Alias::new("id")).string().not_null().primary_key())
                $(.col(<$ty as Frozen>::define(stringify!($field))))*
                .to_owned()
        }
    )*};
}

frozen! {
    repo {
        forge: String, url: String, owner: String, name: String,
        default_branch: String, enabled: bool, poll_interval: i64,
        credentials_ref: Option<String>, added_by: String, created_at: i64,
    }
    run {
        repo_id: String, branch: String, commit: String, tree_hash: Option<String>,
        status: String, created_at: i64, started_at: Option<i64>, finished_at: Option<i64>,
        eval_log_id: Option<String>, config: Json, error: Option<String>,
    }
    job {
        run_id: String, attr: String, system: String, drv_path: String, outputs: Json,
        cache_status: String, status: String, builder: Option<String>,
        started_at: Option<i64>, finished_at: Option<i64>, log_id: Option<String>,
        error: Option<String>, attempts: i32,
    }
    log { path: String, size: i64, truncated: bool }
    builder {
        name: String, address: String, user: String, jobs: i32, speed: i32,
        features: Json, host_key: String, enabled: bool, last_check: Option<i64>,
        last_error: Option<String>,
    }
    system_map { system: String, builder_name: String }
    system_fallback { system: String, builder_name: String, position: i32, overflow: bool }
    publish_queue {
        job_id: String, target_cache: String, pin_name: Option<String>, attempts: i32,
        last_error: Option<String>, next_attempt_at: i64, status: String,
    }
    token {
        name: String, subject: String, scopes: Json, expiry: i64, issued_by: String,
        revoked: bool,
    }
    setting { value: String }
    web_session {
        subject: String, name: String, admin: bool, csrf: String, provider: String,
        expires_at: i64,
    }
    oidc_login {
        browser_hash: String, nonce: String, verifier: String, provider: String,
        expires_at: i64, previous_session_id: Option<String>,
    }
    hook_delivery {
        provider: String, body_hash: String, repo_id: String, repo_url: String,
        branch: String, commit: String, status: String, attempts: i32,
        next_attempt_at: i64, received_at: i64, last_error: Option<String>,
    }
    forge_status {
        provider: String, binding: String, throttle_key: String,
        repo_id: String, repo_url: String, run_id: String, owner: String, name: String,
        commit: String, payload: Json, generation: i64, acknowledged: i64, status: String,
        attempts: i32, next_attempt_at: i64, updated_at: i64, last_error: Option<String>,
    }
    forge_cooldown { until: i64 }
    job_eval { warnings: Json, raw: Json }
    job_runtime { ordinal: i64, cancel_requested: bool }
    job_restart {}
    run_policy { reuse_failures: bool }
    job_reuse {
        source_run_id: String, source_job_id: String, source_log_id: Option<String>,
        source_finished_at: i64, source_error: Option<String>,
    }
    root_record { run_created_at: i64, job_id: String }
    root_snapshot { generation: String, outputs: Json }
    publish_payload { snapshot: Json, created_at: i64, post_index: i32 }
    pin_generation { run_created_at: i64, queued_at: i64, publication_id: String }
    repo_settings {
        config: Json, resolved: Option<Json>, source: String, source_head: Option<String>,
        source_url: String, refs: Json, observed: Json, error: Option<String>,
        decision: String,
    }
    run_event { key: String, context: Json }
    run_manifest { run_id: String, created_at: i64, content: Json }
    worker_capability {
        builder_id: String, system: String, generation: String, fingerprint: String,
        request: Json, status: String, requested_at: i64, verified_at: Option<i64>,
        proof: Json, error: Option<String>,
    }
    build_attempt {
        job_id: String, log_id: String, ordinal: i32, mode: String, status: String,
        started_at: i64, finished_at: Option<i64>, dispatch: Json,
        observations_complete: bool, error: Option<String>,
    }
    build_observation {
        attempt_id: String, sequence: i64, observed_at: i64, kind: String,
        derivation: String, endpoint: Option<String>, authorized: bool, evidence: Json,
    }
    pin_owner { repo_id: String, endpoint: String, name: String, claimed_at: i64 }
    repo_cache { caches: Json }
    run_lock { locks: Json }
    secret {
        repo_id: Option<String>, name: String, refs: Json, nonce: String, ciphertext: String,
        created_at: i64,
    }
    worker_policy { trusted: bool, labels: Json }
    run_context { context: Json }
    worker_jobs { slots: i32, probe: Option<Json> }
    ssh_key {
        subject: String, name: String, public_key: String, fingerprint: String,
        permissions_json: String, admin: bool, created_at: i64,
    }
    cas_blob { size: i64, created_at: i64, last_used_at: i64 }
    adhoc_run {
        owner_sub: String, project_key: String, repo_hint_id: Option<String>,
        targets_json: String, manifest_hash: String, system_override: Option<String>,
        no_cache: bool, expires_at: i64,
    }
    action_cache {
        env_path: String, system: String, job_name: String, status: String,
        outputs_json: String, artifacts_json: String, artifact_dir: String,
        total_bytes: i64, created_at: i64, last_hit_at: i64,
    }
    provenance {
        job_id: String, run_id: String, repo_owner: String, repo_name: String,
        out_path: String, subject_digest: String, predicate_type: String,
        envelope_json: String, signer_key_id: Option<String>,
        bank_referrer_digest: Option<String>, created_at: i64,
    }
    webhook {
        repo_owner: Option<String>, repo_name: Option<String>, url: String,
        format: String, events_json: String, secret_ciphertext: Option<String>,
        enabled: bool, created_at: i64, updated_at: i64,
    }
    webhook_delivery {
        webhook_id: String, event: String, payload_json: String,
        status_code: Option<i32>, response_body: Option<String>,
        attempts: i32, succeeded: bool, error: Option<String>,
        created_at: i64, delivered_at: Option<i64>,
    }
}

pub(super) fn feed() -> TableCreateStatement {
    Table::create()
        .table(Alias::new("feed"))
        .col(
            ColumnDef::new(Alias::new("seq"))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key(),
        )
        .col(<String as Frozen>::define("repo_id"))
        .col(<Option<String> as Frozen>::define("run_id"))
        .col(<String as Frozen>::define("kind"))
        .col(<Json as Frozen>::define("data"))
        .col(<i64 as Frozen>::define("created_at"))
        .to_owned()
}
