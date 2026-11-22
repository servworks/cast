use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, request::Parts},
};
use muros_token::{Claims, Permission};
use sea_orm::EntityTrait;

use crate::{AppState, api::ApiError, database::entities::token};

pub(crate) mod oidc;
mod routes;
pub(crate) mod sessions;
pub use routes::routes;

#[derive(Clone, Default)]
pub struct Identity {
    pub sub: String,
    pub name: String,
    pub admin: bool,
    pub csrf: String,
    pub(crate) session_id: Option<String>,
    pub(crate) peer: Option<std::net::IpAddr>,
    claims: Option<Claims>,
}

impl Identity {
    pub(crate) fn hides_infrastructure(&self, state: &AppState) -> bool {
        !state.config.ui.public_infrastructure && !self.signed_in()
    }

    pub(crate) fn browser(&self) -> bool {
        self.signed_in() && self.claims.is_none()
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
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Result<Identity, ApiError> {
    if headers.contains_key("authorization") {
        let bearer = single(headers, "authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or(ApiError::Unauthorized)?;
        let claims = state
            .token_key
            .as_ref()
            .ok_or(ApiError::Unauthorized)?
            .verify(bearer)
            .map_err(|_| ApiError::Unauthorized)?;
        let issued = token::Entity::find_by_id(&claims.jti)
            .one(&state.db)
            .await?
            .ok_or(ApiError::Unauthorized)?;
        if issued.revoked {
            return Err(ApiError::Unauthorized);
        }
        return Ok(Identity {
            sub: claims.sub.clone(),
            name: claims.sub.clone(),
            admin: claims.is_server_admin(),
            claims: Some(claims),
            ..Default::default()
        });
    }
    if let Some(proxy) = &state.config.auth.proxy {
        if !peer.is_some_and(|peer| proxy.trusted_proxies.contains(&peer.ip())) {
            return Ok(Identity::default());
        }
        let Some(name) = single(headers, &proxy.header).filter(|name| {
            !name.is_empty()
                && name.len() <= 256
                && name.trim() == *name
                && !name.chars().any(char::is_control)
        }) else {
            return Ok(Identity::default());
        };
        let admin = single(headers, &proxy.groups_header)
            .filter(|groups| groups.len() <= 8192)
            .is_some_and(|groups| {
                groups
                    .split(',')
                    .any(|group| group.trim() == proxy.admin_group)
            });
        let session = sessions::load(state, headers)
            .await?
            .filter(|session| session.subject == name);
        return Ok(Identity {
            sub: name.into(),
            name: name.into(),
            admin,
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
            csrf: session.csrf,
            session_id: Some(session.id),
            claims: None,
            peer: None,
        });
    }
    Ok(Identity::default())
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
