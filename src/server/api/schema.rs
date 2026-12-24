use axum::{Json, Router, routing::get};
use serde_json::{Map, Value, json};

use crate::server::AppState;

/// Registers the OpenAPI 3.1 schema route.
pub fn routes() -> Router<AppState> {
    Router::new().route("/api/v1/schema", get(schema))
}

async fn schema() -> Json<Value> {
    Json(openapi_document())
}

/// Builds the OpenAPI 3.1 specification describing Cast's HTTP API.
pub fn openapi_document() -> Value {
    let entries: &[(&str, &[(&str, &str)])] = &[
        ("/health", &[("get", "Health check")]),
        ("/healthz", &[("get", "Liveness probe")]),
        ("/readyz", &[("get", "Readiness probe")]),
        ("/metrics", &[("get", "Prometheus metrics")]),
        ("/api/v1/health", &[("get", "API health check")]),
        ("/api/v1/schema", &[("get", "OpenAPI 3.1 JSON schema")]),
        (
            "/api/v1/auth/whoami",
            &[("get", "Authenticated caller identity")],
        ),
        (
            "/api/v1/auth/cli-login",
            &[("get", "Interactive CLI OIDC login redirect")],
        ),
        (
            "/api/v1/auth/cli-exchange",
            &[("post", "Exchange CLI login code for token")],
        ),
        (
            "/api/v1/auth/ssh-keys",
            &[
                ("get", "List registered SSH keys"),
                ("post", "Register an SSH public key"),
            ],
        ),
        (
            "/api/v1/auth/ssh-keys/{id}",
            &[("delete", "Revoke a registered SSH key")],
        ),
        (
            "/api/v1/auth/ssh/challenge",
            &[("post", "Request an SSH login challenge")],
        ),
        (
            "/api/v1/auth/ssh/verify",
            &[("post", "Verify signed SSH challenge")],
        ),
        (
            "/api/v1/internal/revocations",
            &[("post", "Receive token revocation webhook")],
        ),
        (
            "/api/v1/repos",
            &[
                ("get", "List visible repositories"),
                ("post", "Register a repository"),
            ],
        ),
        (
            "/api/v1/repos/{repo}",
            &[
                (
                    "get",
                    "Get repository metadata (supports nested owner/team/.../repo)",
                ),
                (
                    "patch",
                    "Partially update repository settings and overrides",
                ),
                ("delete", "Delete a repository and its history"),
            ],
        ),
        (
            "/api/v1/repos/{repo}/runs",
            &[("get", "List and filter runs for a repository")],
        ),
        (
            "/api/v1/repos/{repo}/settings",
            &[
                ("get", "Get repository rules and precedence metadata"),
                (
                    "put",
                    "Update repository rules, schedules, recipes, and input defaults",
                ),
            ],
        ),
        (
            "/api/v1/repos/{repo}/caches",
            &[
                ("get", "Get permitted publish caches for repository"),
                ("put", "Set repository cache allowlist"),
                ("delete", "Clear repository cache allowlist"),
            ],
        ),
        (
            "/api/v1/repos/{repo}/secrets",
            &[("get", "List repository-scoped secrets")],
        ),
        (
            "/api/v1/repos/{repo}/secrets/{secret}",
            &[
                ("put", "Create or replace a repository secret"),
                (
                    "patch",
                    "Update repository secret metadata without re-sending value",
                ),
                ("delete", "Delete a repository secret"),
            ],
        ),
        (
            "/api/v1/repos/{repo}/refs",
            &[(
                "get",
                "List discovered branches and tags with latest run status",
            )],
        ),
        (
            "/api/v1/repos/{repo}/flake-inputs",
            &[(
                "get",
                "Inspect pinned flake.lock inputs and diff for a repository ref",
            )],
        ),
        (
            "/api/v1/repos/{repo}/outputs",
            &[(
                "get",
                "List evaluated flake attributes and outputs for a repository ref or run",
            )],
        ),
        (
            "/api/v1/repos/{repo}/trigger",
            &[(
                "post",
                "Trigger a build with optional ref/branch/tag/commit/attributes/inputs/priority/force_rebuild",
            )],
        ),
        (
            "/api/v1/repos/{repo}/dispatch",
            &[("post", "Dispatch a parameterized run")],
        ),
        (
            "/api/v1/repos/{repo}/triggers",
            &[(
                "post",
                "Submit a push, tag, or change trigger (resolves omitted commit for authenticated users)",
            )],
        ),
        (
            "/api/v1/repos/{repo}/schedules",
            &[("get", "List repository cron schedules with next fire time")],
        ),
        (
            "/api/v1/repos/{repo}/schedules/{name}/pause",
            &[("post", "Pause a repository schedule")],
        ),
        (
            "/api/v1/repos/{repo}/schedules/{name}/resume",
            &[("post", "Resume a paused repository schedule")],
        ),
        (
            "/api/v1/repos/{repo}/schedules/{name}/fire",
            &[("post", "Manually fire a repository schedule")],
        ),
        (
            "/api/v1/repos/{repo}/badge",
            &[("get", "Render repository status SVG badge")],
        ),
        (
            "/badge/{repo}.svg",
            &[("get", "Render repository status SVG badge")],
        ),
        (
            "/api/v1/schedules",
            &[("get", "List all schedules across visible repositories")],
        ),
        (
            "/api/v1/runs",
            &[("get", "List and filter runs with pagination")],
        ),
        (
            "/api/v1/runs/compare",
            &[(
                "get",
                "Compare two runs across attributes, status transitions, durations, and flake inputs",
            )],
        ),
        (
            "/api/v1/runs/cancel-all",
            &[(
                "post",
                "Cancel all active runs globally or for a repository",
            )],
        ),
        (
            "/api/v1/runs/{id}",
            &[
                ("get", "Get run details and trigger metadata"),
                (
                    "delete",
                    "Delete a finished or cancelled run and clean up its logs/artifacts/roots",
                ),
            ],
        ),
        (
            "/api/v1/runs/{id}/jobs",
            &[(
                "get",
                "List and filter jobs in a run (supports include=artifacts and pagination)",
            )],
        ),
        (
            "/api/v1/runs/{id}/manifests",
            &[("get", "List evaluation manifests for a run")],
        ),
        (
            "/api/v1/runs/{id}/flake-inputs",
            &[(
                "get",
                "Inspect parsed flake.lock inputs and diff against prior run on same ref",
            )],
        ),
        (
            "/api/v1/runs/{id}/log",
            &[(
                "get",
                "Fetch evaluation log with tail/head/offset/limit/q/timestamps/Range/download support",
            )],
        ),
        (
            "/api/v1/runs/{id}/log/stream",
            &[("get", "Stream live evaluation log via SSE")],
        ),
        (
            "/api/v1/runs/{id}/cancel",
            &[("post", "Cancel an active run")],
        ),
        (
            "/api/v1/runs/{id}/priority",
            &[("post", "Update priority of an active run")],
        ),
        (
            "/api/v1/runs/{id}/restart",
            &[(
                "post",
                "Create a new linked run attempt (supports failed_only and priority)",
            )],
        ),
        (
            "/api/v1/jobs/{id}",
            &[(
                "get",
                "Get full job metadata, attempts, reuse source, artifacts, publications, and provenance",
            )],
        ),
        (
            "/api/v1/jobs/{id}/attempts",
            &[("get", "List build attempts for a job")],
        ),
        (
            "/api/v1/jobs/{id}/log",
            &[(
                "get",
                "Fetch job log with tail/head/offset/limit/q/timestamps/Range/download support",
            )],
        ),
        (
            "/api/v1/jobs/{id}/log/stream",
            &[("get", "Stream live job log via SSE")],
        ),
        (
            "/api/v1/jobs/{id}/artifacts",
            &[("get", "List CI job artifacts")],
        ),
        (
            "/api/v1/jobs/{id}/artifacts/{name}",
            &[("get", "Download a CI job artifact tar archive")],
        ),
        (
            "/api/v1/jobs/{id}/nar",
            &[("get", "Stream a Nix job output as NAR or tar")],
        ),
        (
            "/api/v1/jobs/{id}/restart",
            &[("post", "Restart a single job")],
        ),
        (
            "/api/v1/jobs/{id}/cancel",
            &[("post", "Cancel a single queued or building job")],
        ),
        (
            "/api/v1/attempts/{id}/observations",
            &[("get", "Paginate build observations for an attempt")],
        ),
        (
            "/api/v1/builders",
            &[
                (
                    "get",
                    "List builders (supports include=capabilities,policy)",
                ),
                ("post", "Register or update a builder"),
            ],
        ),
        (
            "/api/v1/builders/{name}",
            &[
                (
                    "get",
                    "Get builder details (supports include=capabilities,policy)",
                ),
                (
                    "patch",
                    "Partially update builder configuration while preserving health state",
                ),
                ("delete", "Remove a builder"),
            ],
        ),
        (
            "/api/v1/builders/{name}/drain",
            &[("post", "Drain a builder so no new jobs are scheduled on it")],
        ),
        (
            "/api/v1/builders/{name}/undrain",
            &[("post", "Return a draining builder to active scheduling")],
        ),
        (
            "/api/v1/builders/{name}/check",
            &[("post", "Check builder SSH and Nix store reachability")],
        ),
        (
            "/api/v1/builders/{name}/inspect",
            &[("post", "Inspect worker host profile and inventory")],
        ),
        (
            "/api/v1/builders/{name}/capabilities",
            &[("get", "List verified worker capabilities")],
        ),
        (
            "/api/v1/builders/{name}/probe",
            &[("post", "Enqueue an execution capability probe")],
        ),
        (
            "/api/v1/builders/{name}/probe/{system}/cancel",
            &[("post", "Cancel a pending capability probe")],
        ),
        (
            "/api/v1/builders/{name}/hostkey",
            &[("post", "Scan candidate SSH host key for builder")],
        ),
        (
            "/api/v1/builders/{name}/policy",
            &[
                ("get", "Get builder trust policy and slot settings"),
                ("put", "Update builder trust policy and slot settings"),
            ],
        ),
        (
            "/api/v1/builders/{name}/job-probe",
            &[("post", "Probe builder CI job capabilities")],
        ),
        (
            "/api/v1/systems",
            &[(
                "get",
                "List systems with their builders in order of preference",
            )],
        ),
        (
            "/api/v1/systems/{system}",
            &[
                (
                    "put",
                    "Set the first builder of a Nix system, or its whole ordered list",
                ),
                ("delete", "Unassign a Nix system"),
            ],
        ),
        (
            "/api/v1/systems/{system}/builders/{name}",
            &[("delete", "Remove one builder from a Nix system")],
        ),
        ("/api/v1/secrets", &[("get", "List global secrets")]),
        (
            "/api/v1/secrets/rotate-key",
            &[(
                "post",
                "Re-encrypt stored secrets with the current primary key (admin)",
            )],
        ),
        (
            "/api/v1/secrets/{secret}",
            &[
                ("put", "Create or replace a global secret"),
                (
                    "patch",
                    "Update global secret metadata without re-sending value",
                ),
                ("delete", "Delete a global secret"),
            ],
        ),
        (
            "/api/v1/daemon/credentials",
            &[("get", "List configured daemon credentials")],
        ),
        (
            "/api/v1/daemon/credentials/{name}",
            &[
                ("get", "Get daemon credential metadata"),
                ("put", "Store an encrypted daemon credential"),
                ("delete", "Delete a stored daemon credential"),
            ],
        ),
        ("/api/v1/pins", &[("get", "List claimed deployment pins")]),
        ("/api/v1/pins/{key}", &[("delete", "Release pin ownership")]),
        (
            "/api/v1/pins/{key}/transfer",
            &[("post", "Transfer pin ownership to another repository")],
        ),
        (
            "/api/v1/publications",
            &[("get", "List and filter publication queue entries")],
        ),
        (
            "/api/v1/publications/{id}/retry",
            &[("post", "Retry a failed publication")],
        ),
        (
            "/api/v1/publications/{id}/override",
            &[(
                "post",
                "Override pin conflict and retry publication (admin)",
            )],
        ),
        (
            "/api/v1/publications/{id}/cancel",
            &[("post", "Cancel a pending or failed publication")],
        ),
        (
            "/api/v1/publications/{id}",
            &[("delete", "Cancel a pending or failed publication")],
        ),
        (
            "/api/v1/publications/retry-failed",
            &[(
                "post",
                "Retry all failed publications (optionally filtered by repo or run_id)",
            )],
        ),
        (
            "/api/v1/publications/cancel-failed",
            &[(
                "post",
                "Cancel all failed publications (optionally filtered by repo or run_id)",
            )],
        ),
        (
            "/api/v1/feed",
            &[(
                "get",
                "Poll or long-poll CI event feed (supports after and since alias)",
            )],
        ),
        (
            "/api/v1/cas/missing",
            &[("post", "Check missing CAS blobs")],
        ),
        ("/api/v1/cas/upload", &[("post", "Upload CAS blob batch")]),
        (
            "/api/v1/exec",
            &[("post", "Submit an ad-hoc remote exec run")],
        ),
        (
            "/api/v1/jobs/{id}/provenance",
            &[("get", "List signed SLSA provenance attestations for a job")],
        ),
        (
            "/api/v1/runs/{id}/provenance",
            &[("get", "List signed SLSA provenance attestations for a run")],
        ),
        (
            "/api/v1/provenance/verify",
            &[(
                "post",
                "Cryptographically verify an ML-DSA-65 DSSE SLSA provenance envelope",
            )],
        ),
        (
            "/api/v1/queues",
            &[(
                "get",
                "Inspect live eval, build, publish queues and builder slot utilization",
            )],
        ),
        (
            "/api/v1/analytics/overview",
            &[(
                "get",
                "Get global build analytics, trends, cache hit rates, and flaky jobs",
            )],
        ),
        (
            "/api/v1/analytics/repos/{repo}",
            &[(
                "get",
                "Get per-repository build analytics, trends, cache hit rates, and flaky jobs",
            )],
        ),
        (
            "/api/v1/tokens",
            &[
                ("get", "List registered API tokens (admin)"),
                ("post", "Mint and register an API token (admin)"),
            ],
        ),
        (
            "/api/v1/tokens/{jti}",
            &[
                ("get", "Show a registered API token by JTI (admin)"),
                ("delete", "Revoke an API token by JTI (admin)"),
            ],
        ),
        (
            "/api/v1/tokens/{jti}/rotate",
            &[(
                "post",
                "Rotate an API token and revoke the previous JTI (admin)",
            )],
        ),
        (
            "/api/v1/gc",
            &[(
                "post",
                "Preview or execute retention and orphan garbage collection (admin)",
            )],
        ),
        (
            "/api/v1/webhooks",
            &[
                ("get", "List global or repository outbound webhooks"),
                (
                    "post",
                    "Create an outbound webhook with optional HMAC-SHA256 secret",
                ),
            ],
        ),
        (
            "/api/v1/webhooks/{id}",
            &[
                ("get", "Get outbound webhook configuration"),
                ("patch", "Partially update outbound webhook configuration"),
                ("delete", "Delete an outbound webhook and its delivery log"),
            ],
        ),
        (
            "/api/v1/webhooks/{id}/deliveries",
            &[("get", "List paginated delivery log for an outbound webhook")],
        ),
        (
            "/api/v1/webhooks/{id}/deliveries/{delivery_id}/replay",
            &[("post", "Replay a recorded outbound webhook delivery")],
        ),
        (
            "/api/v1/webhooks/{id}/test",
            &[(
                "post",
                "Send a synchronous test delivery to an outbound webhook",
            )],
        ),
    ];

    let mut paths = Map::new();
    for (path, ops) in entries {
        let mut item = Map::new();
        for (method, summary) in *ops {
            item.insert((*method).to_owned(), json!({ "summary": summary }));
        }
        paths.insert((*path).to_owned(), Value::Object(item));
    }

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Cast API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Remote Nix builder, CI/CD engine, and Bank publisher HTTP API."
        },
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "JWT"
                }
            },
            "schemas": {
                "ErrorEnvelope": {
                    "type": "object",
                    "properties": {
                        "error": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "required": ["error", "message"]
                },
                "PageEnvelope": {
                    "type": "object",
                    "properties": {
                        "items": { "type": "array", "items": {} },
                        "total": { "type": "integer" },
                        "limit": { "type": "integer" },
                        "offset": { "type": "integer" },
                        "has_more": { "type": "boolean" }
                    },
                    "required": ["items", "total", "limit", "offset", "has_more"]
                }
            }
        },
        "paths": Value::Object(paths)
    })
}
