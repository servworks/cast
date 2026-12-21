use std::{collections::HashMap, net::IpAddr, sync::Mutex, time::Instant};

use oath::flows::{FLOW_TTL, PendingSshChallenge, PendingWebCode};

use crate::server::{api::ApiError, config::normalize_ip, token::Access};

const SSH_CHALLENGES_PER_IP: usize = 20;
const MAX_TRACKED_SSH_IPS: usize = 10_000;

pub(crate) fn ssh_login_namespace() -> String {
    oath::flows::ssh_login_namespace("cast").expect("valid static service name")
}

#[derive(Debug, Clone)]
pub(crate) struct CliLoginScope {
    pub admin: bool,
    pub access: Access,
    pub max_exp: Option<u64>,
    pub parent_jti: Option<String>,
}

#[derive(Default)]
pub(crate) struct AuthFlows {
    inner: oath::flows::AuthFlows<CliLoginScope>,
    ssh_clients: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

impl AuthFlows {
    pub(crate) fn mint_cli_code(
        &self,
        sub: String,
        admin: bool,
        access: Access,
        state: String,
        max_exp: Option<u64>,
        parent_jti: Option<String>,
    ) -> Result<String, ApiError> {
        self.inner
            .mint_web_code(
                sub,
                state,
                CliLoginScope {
                    admin,
                    access,
                    max_exp,
                    parent_jti,
                },
            )
            .map_err(|_| ApiError::TooManyRequests)
    }

    pub(crate) fn consume_cli_code(
        &self,
        code: &str,
        expected_state: &str,
    ) -> Result<PendingWebCode<CliLoginScope>, ApiError> {
        self.inner
            .consume_web_code(code, expected_state)
            .map_err(|_| ApiError::Unauthorized)
    }

    pub(crate) fn admit_ssh_challenge(&self, client: Option<IpAddr>) -> Result<(), ApiError> {
        let Some(client) = client.map(normalize_ip) else {
            return Ok(());
        };
        let now = Instant::now();
        let cutoff = now.checked_sub(FLOW_TTL).unwrap_or(now);
        let mut clients = self
            .ssh_clients
            .lock()
            .map_err(|_| ApiError::Internal(anyhow::anyhow!("ssh rate limiter poisoned")))?;
        if clients.len() >= MAX_TRACKED_SSH_IPS && !clients.contains_key(&client) {
            clients.retain(|_, times| {
                times.retain(|t| *t > cutoff);
                !times.is_empty()
            });
            if clients.len() >= MAX_TRACKED_SSH_IPS
                && let Some(oldest) = clients
                    .iter()
                    .min_by_key(|(_, times)| times.last().copied().unwrap_or(cutoff))
                    .map(|(ip, _)| *ip)
            {
                clients.remove(&oldest);
            }
        }
        let times = clients.entry(client).or_default();
        times.retain(|t| *t > cutoff);
        if times.len() >= SSH_CHALLENGES_PER_IP {
            return Err(ApiError::TooManyRequests);
        }
        times.push(now);
        Ok(())
    }

    pub(crate) fn mint_ssh_challenge(
        &self,
        username: Option<String>,
    ) -> Result<(String, String, String), ApiError> {
        let namespace = ssh_login_namespace();
        let (id, challenge) = self
            .inner
            .mint_ssh_challenge(username, namespace.clone())
            .map_err(|_| ApiError::TooManyRequests)?;
        Ok((id, challenge, namespace))
    }

    pub(crate) fn consume_ssh_challenge(
        &self,
        challenge_id: &str,
    ) -> Result<PendingSshChallenge, ApiError> {
        self.inner
            .consume_ssh_challenge(challenge_id)
            .map_err(|_| ApiError::Unauthorized)
    }
}
