//! HTTP endpoints for inspecting and cryptographically verifying SLSA provenance records.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiError;
use crate::server::{
    AppState,
    access::Identity,
    database::entities::provenance,
    provenance::{DsseEnvelope, verify_provenance_mldsa65},
};

/// Registers provenance query and verification routes.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v1/jobs/{id}/provenance", get(job_provenance))
        .route("/api/v1/runs/{id}/provenance", get(run_provenance))
        .route("/api/v1/provenance/verify", post(verify_provenance))
}

fn provenance_record_json(row: provenance::Model) -> Value {
    let envelope: Value = serde_json::from_str(&row.envelope_json).unwrap_or(Value::Null);
    json!({
        "id": row.id,
        "job_id": row.job_id,
        "run_id": row.run_id,
        "repo_owner": row.repo_owner,
        "repo_name": row.repo_name,
        "repo": format!("{}/{}", row.repo_owner, row.repo_name),
        "out_path": row.out_path,
        "subject_digest": row.subject_digest,
        "predicate_type": row.predicate_type,
        "envelope": envelope,
        "signer_key_id": row.signer_key_id,
        "bank_referrer_digest": row.bank_referrer_digest,
        "created_at": row.created_at,
    })
}

async fn job_provenance(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let job_row = super::load_visible_job(&state, &identity, &id).await?;
    let rows = provenance::Entity::find()
        .filter(provenance::Column::JobId.eq(&job_row.id))
        .order_by_asc(provenance::Column::CreatedAt)
        .order_by_asc(provenance::Column::Id)
        .all(&state.reader)
        .await?;
    let records: Vec<Value> = rows.into_iter().map(provenance_record_json).collect();
    Ok(Json(json!({
        "job_id": job_row.id,
        "run_id": job_row.run_id,
        "count": records.len(),
        "records": records,
    })))
}

async fn run_provenance(
    State(state): State<AppState>,
    identity: Identity,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let run_row = super::load_visible_run(&state, &identity, &id).await?;
    let rows = provenance::Entity::find()
        .filter(provenance::Column::RunId.eq(&run_row.id))
        .order_by_asc(provenance::Column::CreatedAt)
        .order_by_asc(provenance::Column::Id)
        .all(&state.reader)
        .await?;
    let records: Vec<Value> = rows.into_iter().map(provenance_record_json).collect();
    Ok(Json(json!({
        "run_id": run_row.id,
        "count": records.len(),
        "records": records,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyRequest {
    #[serde(default)]
    envelope: Option<DsseEnvelope>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    provenance_id: Option<String>,
    #[serde(default)]
    pubkey: Option<String>,
}

async fn verify_provenance(
    State(state): State<AppState>,
    identity: Identity,
    Json(req): Json<VerifyRequest>,
) -> Result<Json<Value>, ApiError> {
    let (envelope, stored_digest) = if let Some(env) = req.envelope {
        (env, None)
    } else if let Some(prov_id) = req.provenance_id {
        let row = provenance::Entity::find_by_id(&prov_id)
            .one(&state.reader)
            .await?
            .ok_or(ApiError::NotFound)?;
        super::load_visible_job(&state, &identity, &row.job_id).await?;
        let env: DsseEnvelope =
            serde_json::from_str(&row.envelope_json).map_err(|e| ApiError::Internal(e.into()))?;
        (env, Some(row.subject_digest))
    } else if let Some(job_id) = req.job_id {
        super::load_visible_job(&state, &identity, &job_id).await?;
        let row = provenance::Entity::find()
            .filter(provenance::Column::JobId.eq(&job_id))
            .order_by_desc(provenance::Column::CreatedAt)
            .order_by_desc(provenance::Column::Id)
            .one(&state.reader)
            .await?
            .ok_or(ApiError::NotFound)?;
        let env: DsseEnvelope =
            serde_json::from_str(&row.envelope_json).map_err(|e| ApiError::Internal(e.into()))?;
        (env, Some(row.subject_digest))
    } else {
        return Err(ApiError::BadRequest(
            "supply one of envelope, job_id, or provenance_id".into(),
        ));
    };

    let public_key = if let Some(raw_pk) = req.pubkey {
        oath::token::parse_mldsa65_pubkey_bytes(raw_pk.trim().as_bytes())
            .map_err(|e| ApiError::BadRequest(format!("invalid ML-DSA-65 public key: {e:#}")))?
    } else if let Some(pk) = state.mldsa65_verifier.as_deref() {
        pk.clone()
    } else {
        return Err(ApiError::BadRequest(
            "no ML-DSA-65 public key supplied or configured on server".into(),
        ));
    };

    let key_id = envelope.signatures.first().map(|s| s.keyid.clone());
    match verify_provenance_mldsa65(&envelope, &public_key) {
        Ok(statement) => {
            let subject_digest = stored_digest.or_else(|| {
                statement
                    .subject
                    .first()
                    .and_then(|s| s.digest.get("sha256").map(|h| format!("sha256:{h}")))
            });
            Ok(Json(json!({
                "valid": true,
                "key_id": key_id,
                "subject_digest": subject_digest,
                "predicate_type": statement.predicate_type,
                "statement": statement,
                "detail": "ML-DSA-65 DSSE signature verified",
            })))
        }
        Err(err) => Ok(Json(json!({
            "valid": false,
            "key_id": key_id,
            "subject_digest": Value::Null,
            "predicate_type": Value::Null,
            "statement": Value::Null,
            "detail": format!("{err:#}"),
        }))),
    }
}
