use std::{collections::BTreeMap, time::Duration};

use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use muros_token::{Access, Permission, Permissions};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    sea_query::Expr,
};
use serde::Deserialize;

use super::{Error, message, render, time, write};
use crate::{
    AppState,
    access::{self, Identity},
    api::ApiError,
    database::entities::token,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/actions/tokens/issue", post(issue))
        .route("/actions/tokens/{id}/revoke", post(revoke))
        .route("/actions/secrets", post(set_secret))
        .route("/actions/secrets/{name}/delete", post(delete_secret))
}

struct Token {
    record: token::Model,
    expiry: String,
}
#[derive(Template)]
#[template(path = "settings.html")]
struct Settings<'a> {
    identity: &'a Identity,
    auth: &'a str,
    endpoint: String,
    tokens: Vec<Token>,
    tokens_enabled: bool,
    page: u32,
    more: bool,
    secrets_enabled: bool,
    secrets: Vec<super::repo_settings::SecretRow>,
}

pub async fn page(
    State(state): State<AppState>,
    identity: Identity,
    Query(query): Query<super::pages::PageQuery>,
) -> Result<Response, Error> {
    let offset = query.offset()?;
    let mut tokens: Vec<Token> = if identity.browser() && identity.admin {
        token::Entity::find()
            .order_by_desc(token::Column::Expiry)
            .order_by_asc(token::Column::Id)
            .offset(offset)
            .limit(101)
            .all(&state.db)
            .await?
            .into_iter()
            .map(|record| Token {
                expiry: time(record.expiry.checked_mul(1000)),
                record,
            })
            .collect()
    } else {
        vec![]
    };
    let more = tokens.len() > 100;
    tokens.truncate(100);
    let secrets = if identity.browser() && identity.admin {
        super::repo_settings::secret_rows(crate::secrets::list(&state, None).await?)
    } else {
        Vec::new()
    };
    let auth = if state.config.auth.oidc.is_some() {
        "OpenID Connect"
    } else if state.config.auth.proxy.is_some() {
        "Trusted reverse proxy"
    } else {
        "API tokens only"
    };
    render(&state, identity, "Settings", "settings", |identity| {
        Settings {
            identity,
            auth,
            endpoint: state.config.api_endpoint.to_string(),
            tokens,
            tokens_enabled: state.token_key.is_some(),
            page: query.page,
            more,
            secrets_enabled: state.config.secrets.key_file.is_some(),
            secrets,
        }
        .render()
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    csrf: String,
    name: String,
    subject: String,
    scope: String,
    permission: String,
    days: u64,
}
async fn issue(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Form(form): Form<Issue>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    access::require(&identity, &state, None, Permission::Admin).await?;
    if [&form.name, &form.subject, &form.scope]
        .iter()
        .any(|s| s.is_empty() || s.len() > 256 || s.chars().any(char::is_control))
        || !(1..=365).contains(&form.days)
        || glob::Pattern::new(&form.scope).is_err()
        || form.scope.split('/').count() != 2
    {
        return Err(ApiError::BadRequest("invalid token parameters".into()).into());
    }
    let permissions = match form.permission.as_str() {
        "read" => Permissions {
            read: true,
            ..Default::default()
        },
        "control" => Permissions {
            control: true,
            ..Default::default()
        },
        "admin" => Permissions {
            admin: true,
            ..Default::default()
        },
        _ => return Err(ApiError::BadRequest("invalid permission".into()).into()),
    };
    let key = state.token_key.as_ref().ok_or(ApiError::Unavailable)?;
    let (encoded, claims) = key.issue(
        form.subject.clone(),
        Duration::from_secs(form.days * 86400),
        Access {
            repos: BTreeMap::from([(form.scope, permissions)]),
        },
    )?;
    token::ActiveModel { id: Set(claims.jti), name: Set(form.name), subject: Set(form.subject),
        scopes: Set(serde_json::to_value(&claims.access).map_err(|e| ApiError::Internal(e.into()))?),
        expiry: Set(claims.exp as i64), issued_by: Set(identity.sub.clone()), revoked: Set(false),
    }.insert(&state.db).await?;
    message(State(state), identity, "Token created", &format!("Copy this token now. The server stores only its metadata, not the token itself. Do not share it.\n\n{encoded}")).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    csrf: String,
}
async fn revoke(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<Revoke>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    access::require(&identity, &state, None, Permission::Admin).await?;
    if token::Entity::update_many()
        .col_expr(token::Column::Revoked, Expr::value(true))
        .filter(token::Column::Id.eq(id))
        .exec(&state.db)
        .await?
        .rows_affected
        == 0
    {
        return Err(ApiError::NotFound.into());
    }
    Ok(Redirect::to("/settings").into_response())
}

async fn set_secret(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Form(input): Form<super::repo_settings::SecretInput>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &input.csrf)?;
    access::require(&identity, &state, None, Permission::Admin).await?;
    crate::secrets::set(
        &state,
        None,
        input.name.trim(),
        input.value.as_bytes(),
        super::repo_settings::words(&input.refs),
    )
    .await
    .map_err(|error| ApiError::BadRequest(format!("{error:#}")))?;
    Ok(Redirect::to("/settings").into_response())
}

async fn delete_secret(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
    Path(name): Path<String>,
    Form(form): Form<Revoke>,
) -> Result<Response, Error> {
    write(&state, &identity, &headers, &form.csrf)?;
    access::require(&identity, &state, None, Permission::Admin).await?;
    if !crate::secrets::delete(&state, None, &name).await? {
        return Err(ApiError::NotFound.into());
    }
    Ok(Redirect::to("/settings").into_response())
}
