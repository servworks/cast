use std::{collections::HashSet, net::SocketAddr};

use crate::server::token::{Claims, Permission};
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, request::Parts},
};
use sea_orm::{ConnectionTrait, EntityTrait};

use crate::server::{AppState, api::ApiError, database::entities::token};

pub(crate) mod flows;
pub(crate) mod oidc;
mod routes;
pub(crate) mod sessions;
pub use routes::{routes, upsert_revocation_tombstone};

#[derive(Clone, Default)]
pub struct Identity {
    pub sub: String,
    pub name: String,
    pub admin: bool,
    pub groups: Vec<String>,
    pub auth_method: &'static str,
    pub csrf: String,
    pub(crate) session_id: Option<String>,
    pub(crate) peer: Option<std::net::IpAddr>,
    pub(crate) claims: Option<Claims>,
}

impl Identity {
    pub(crate) fn hides_infrastructure(&self, state: &AppState) -> bool {
        !state.config.ui.public_infrastructure && !self.signed_in()
    }

    pub fn signed_in(&self) -> bool {
        !self.sub.is_empty()
    }

    pub fn allows(&self, repo: Option<&str>, permission: Permission) -> bool {
        match &self.claims {
            Some(claims) => match repo {
                Some(repo) => claims.allows(repo, permission),
                None => claims.is_server_admin(),
            },
            None => self.signed_in() && self.admin,
        }
    }

    pub fn allows_exec(&self, repo_hint: Option<&str>) -> bool {
        match &self.claims {
            Some(claims) => claims.allows_exec(repo_hint),
            None => self.signed_in() && self.admin,
        }
    }

    pub fn allows_cas(&self) -> bool {
        match &self.claims {
            Some(claims) => claims.allows_cas(),
            None => self.signed_in() && self.admin,
        }
    }
}

impl FromRequestParts<AppState> for Identity {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0);
        let mut identity = authenticate(state, &parts.headers, peer).await?;
        identity.peer = peer.map(|peer| peer.ip());
        if !parts.method.is_safe()
            && parts.uri.path().starts_with("/api/")
            && identity.signed_in()
            && identity.claims.is_none()
        {
            sessions::check_csrf(
                &identity,
                &parts.headers,
                state,
                single(&parts.headers, "x-csrf-token").unwrap_or_default(),
            )?;
        }
        Ok(identity)
    }
}

pub(crate) fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    oath::proxy::get_single_header(headers, name).ok().flatten()
}

pub(crate) async fn is_jti_revoked_chain<C: ConnectionTrait>(
    db: &C,
    jti: &str,
) -> Result<bool, sea_orm::DbErr> {
    const MAX_DEPTH: usize = 16;
    let mut visited = HashSet::new();
    let mut current = jti.to_owned();
    for _ in 0..MAX_DEPTH {
        if !visited.insert(current.clone()) {
            return Ok(true);
        }
        let Some(row) = token::Entity::find_by_id(&current).one(db).await? else {
            return Ok(false);
        };
        if row.revoked {
            return Ok(true);
        }
        match row.parent_jti {
            Some(parent) if !parent.is_empty() => current = parent,
            _ => return Ok(false),
        }
    }
    Ok(true)
}

pub(crate) async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<Identity, ApiError> {
    if let Some(bearer) = oath::proxy::parse_bearer_header(headers) {
        let bearer = bearer.map_err(|_| ApiError::Unauthorized)?;
        let claims = state
            .token_key
            .as_ref()
            .ok_or(ApiError::Unauthorized)?
            .verify(bearer)
            .map_err(|_| ApiError::Unauthorized)?;
        let require_jti = state.config.effective_token().require_registered_jti;
        if claims.jti.is_empty() {
            if require_jti {
                return Err(ApiError::Unauthorized);
            }
        } else {
            match token::Entity::find_by_id(&claims.jti)
                .one(&state.db)
                .await?
            {
                Some(issued) => {
                    if issued.revoked {
                        return Err(ApiError::Unauthorized);
                    }
                    if issued.parent_jti.as_deref().is_some_and(|p| !p.is_empty())
                        && is_jti_revoked_chain(&state.db, &claims.jti).await?
                    {
                        return Err(ApiError::Unauthorized);
                    }
                }
                None if require_jti => return Err(ApiError::Unauthorized),
                None => {}
            }
        }
        return Ok(Identity {
            sub: claims.sub.clone(),
            name: claims.sub.clone(),
            admin: claims.is_server_admin(),
            groups: claims.groups.clone(),
            auth_method: "jwt",
            claims: Some(claims),
            ..Default::default()
        });
    }
    if let Some(proxy_auth) = state.proxy_auth.as_deref() {
        let Ok(Some(proxy_id)) =
            oath::proxy::extract_proxy_identity(proxy_auth, headers, peer.map(|p| p.ip()), false)
        else {
            return Ok(Identity::default());
        };
        let Some(raw_user) = single(headers, &proxy_auth.header) else {
            return Ok(Identity::default());
        };
        if raw_user.trim() != raw_user || proxy_id.sub.chars().any(char::is_control) {
            return Ok(Identity::default());
        }
        let session = sessions::load(state, headers)
            .await?
            .filter(|session| session.subject == proxy_id.sub);
        return Ok(Identity {
            sub: proxy_id.sub.clone(),
            name: proxy_id.sub,
            admin: proxy_id.admin,
            groups: proxy_id.groups,
            auth_method: "proxy",
            csrf: session
                .as_ref()
                .map(|session| session.csrf.clone())
                .unwrap_or_default(),
            session_id: session.map(|session| session.id),
            claims: None,
            peer: None,
        });
    }
    if state.config.auth.oidc.is_some()
        && let Some(session) = sessions::load(state, headers).await?
    {
        return Ok(Identity {
            sub: session.subject,
            name: session.name,
            admin: session.admin,
            groups: Vec::new(),
            auth_method: "oidc",
            csrf: session.csrf,
            session_id: Some(session.id),
            claims: None,
            peer: None,
        });
    }
    Ok(Identity::default())
}

pub async fn require_cas(identity: &Identity) -> Result<&Identity, ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    if !identity.allows_cas() {
        return Err(ApiError::Forbidden);
    }
    Ok(identity)
}

pub async fn require_exec<'a>(
    identity: &'a Identity,
    repo_hint: Option<&str>,
) -> Result<&'a Identity, ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    if !identity.allows_exec(repo_hint) {
        return Err(ApiError::Forbidden);
    }
    Ok(identity)
}

pub async fn require<'a>(
    identity: &'a Identity,
    _state: &AppState,
    repo: Option<&str>,
    permission: Permission,
) -> Result<&'a Identity, ApiError> {
    if !identity.signed_in() {
        return Err(ApiError::Unauthorized);
    }
    if !identity.allows(repo, permission) {
        return Err(ApiError::Forbidden);
    }
    Ok(identity)
}
