use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder, Set,
    TransactionTrait, sea_query::OnConflict,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::server::{
    AppState, database,
    database::entities::{repo, run, secret, setting, webhook, worker_policy},
};

const VALUE_BYTES: usize = 64 * 1024;
const DAEMON_CRED_PREFIX: &str = "daemon_cred:";

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_uppercase()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'),
        "secret names are uppercase letters, digits and underscores, starting with a letter"
    );
    Ok(())
}

/// Validates an optional secret environment name.
pub fn validate_environment(environment: &str) -> Result<()> {
    ensure!(
        !environment.is_empty()
            && environment.len() <= 64
            && environment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "secret environment must be 1..=64 ASCII alphanumeric, '-', '_' or '.' characters"
    );
    Ok(())
}

/// Validates a daemon credential identifier.
pub fn validate_daemon_credential_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "daemon credential name must be 1..=64 ASCII alphanumeric, '-', '_' or '.' characters"
    );
    Ok(())
}

fn identity(repo: Option<&str>, name: &str) -> String {
    format!("{}/{name}", repo.unwrap_or("*"))
}

struct LoadedKey {
    id: String,
    key: LessSafeKey,
}

fn parse_key_line(line: &str) -> Result<LoadedKey> {
    let text = line.trim();
    let bytes = if text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        (0..32)
            .map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        STANDARD
            .decode(text)
            .context("secrets.key-file must hold 32 bytes as hex or base64")?
    };
    ensure!(
        bytes.len() == 32,
        "secrets.key-file must hold exactly 32 bytes"
    );
    let id = hex::encode(Sha256::digest(&bytes))[..16].to_owned();
    let key = UnboundKey::new(&CHACHA20_POLY1305, &bytes)
        .map_err(|_| anyhow::anyhow!("invalid secrets key"))?;
    Ok(LoadedKey {
        id,
        key: LessSafeKey::new(key),
    })
}

async fn load_keys(state: &AppState) -> Result<Vec<LoadedKey>> {
    let path = state
        .config
        .secrets
        .key_file
        .as_ref()
        .context("secrets are disabled; set secrets.key-file")?;
    let mut keys = Vec::new();
    let resolved = oath::config::resolve_credential_path(path);
    let text = tokio::fs::read_to_string(&resolved)
        .await
        .context("reading secrets.key-file")?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        keys.push(parse_key_line(trimmed)?);
    }
    ensure!(
        !keys.is_empty(),
        "secrets.key-file must contain at least one 32-byte key"
    );
    for prev_path in &state.config.secrets.previous_key_files {
        let resolved = oath::config::resolve_credential_path(prev_path);
        let text = tokio::fs::read_to_string(&resolved)
            .await
            .with_context(|| {
                format!("reading previous secrets key file {}", prev_path.display())
            })?;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            keys.push(parse_key_line(trimmed)?);
        }
    }
    Ok(keys)
}

fn encrypt_with_key(loaded: &LoadedKey, aad: &str, value: &[u8]) -> Result<(String, String)> {
    let mut nonce = [0; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("no randomness for secret encryption"))?;
    let mut sealed = value.to_vec();
    loaded
        .key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad.as_bytes()),
            &mut sealed,
        )
        .map_err(|_| anyhow::anyhow!("encrypting the secret failed"))?;
    Ok((STANDARD.encode(nonce), STANDARD.encode(sealed)))
}

fn decrypt_with_keys(
    keys: &[LoadedKey],
    aad: &str,
    nonce_b64: &str,
    ciphertext_b64: &str,
) -> Result<Vec<u8>> {
    let nonce: [u8; NONCE_LEN] = STANDARD
        .decode(nonce_b64)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("corrupt secret nonce"))?;
    let raw_cipher = STANDARD.decode(ciphertext_b64)?;
    for loaded in keys {
        let mut buf = raw_cipher.clone();
        if let Ok(plain) = loaded.key.open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad.as_bytes()),
            &mut buf,
        ) {
            return Ok(plain.to_vec());
        }
    }
    bail!("secret cannot be decrypted with any configured key")
}

/// Seals a UTF-8 string using Cast's primary ChaCha20-Poly1305 secrets key.
pub(crate) async fn seal_text(state: &AppState, aad: &str, plaintext: &str) -> Result<String> {
    let keys = load_keys(state).await?;
    let (nonce, ciphertext) = encrypt_with_key(&keys[0], aad, plaintext.as_bytes())?;
    Ok(format!("{nonce}:{ciphertext}"))
}

/// Opens a string previously sealed by [`seal_text`] using any configured secrets key.
pub(crate) async fn open_text(state: &AppState, aad: &str, sealed: &str) -> Result<String> {
    let (nonce, ciphertext) = sealed
        .split_once(':')
        .context("malformed sealed secret value")?;
    let keys = load_keys(state).await?;
    let bytes = decrypt_with_keys(&keys, aad, nonce, ciphertext)?;
    String::from_utf8(bytes).context("decrypted text must be UTF-8")
}

#[derive(Debug, Serialize)]
pub struct Listed {
    pub name: String,
    pub scope: String,
    pub refs: Vec<String>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

fn to_listed(row: secret::Model) -> Result<Listed> {
    Ok(Listed {
        scope: if row.repo_id.is_some() {
            "repository"
        } else {
            "global"
        }
        .into(),
        refs: serde_json::from_value(row.refs)?,
        name: row.name,
        created_at: row.created_at,
        environment: row.environment,
        description: row.description,
        key_id: row.key_id,
    })
}

pub async fn set(
    state: &AppState,
    repo: Option<&repo::Model>,
    name: &str,
    value: &[u8],
    refs: Vec<String>,
) -> Result<()> {
    set_with_metadata(state, repo, name, value, refs, None, None).await
}

/// Encrypts and stores a secret with optional environment scoping and description.
pub async fn set_with_metadata(
    state: &AppState,
    repo: Option<&repo::Model>,
    name: &str,
    value: &[u8],
    refs: Vec<String>,
    environment: Option<String>,
    description: Option<String>,
) -> Result<()> {
    validate_name(name)?;
    ensure!(
        !value.is_empty() && value.len() <= VALUE_BYTES,
        "secret values are 1 byte to 64 KiB"
    );
    ensure!(refs.len() <= 32, "at most 32 ref patterns");
    for pattern in &refs {
        glob::Pattern::new(pattern).with_context(|| format!("invalid ref pattern {pattern:?}"))?;
    }
    if let Some(env) = &environment {
        validate_environment(env)?;
    }
    if let Some(desc) = &description {
        ensure!(
            desc.len() <= 1024
                && !desc
                    .chars()
                    .any(|c| c.is_control() && c != '\n' && c != '\t'),
            "invalid secret description"
        );
    }
    let id = identity(repo.map(|repo| repo.id.as_str()), name);
    let keys = load_keys(state).await?;
    let primary = &keys[0];
    let (nonce, ciphertext) = encrypt_with_key(primary, &id, value)?;
    secret::Entity::insert(secret::ActiveModel {
        id: Set(id),
        repo_id: Set(repo.map(|repo| repo.id.clone())),
        name: Set(name.into()),
        refs: Set(json!(refs)),
        nonce: Set(nonce),
        ciphertext: Set(ciphertext),
        created_at: Set(database::now()),
        environment: Set(environment),
        description: Set(description),
        key_id: Set(Some(primary.id.clone())),
    })
    .on_conflict(
        OnConflict::column(secret::Column::Id)
            .update_columns([
                secret::Column::Refs,
                secret::Column::Nonce,
                secret::Column::Ciphertext,
                secret::Column::CreatedAt,
                secret::Column::Environment,
                secret::Column::Description,
                secret::Column::KeyId,
            ])
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(())
}

/// Updates secret metadata (`refs`, `environment`, `description`) without re-encrypting its value.
pub async fn patch(
    state: &AppState,
    repo: Option<&repo::Model>,
    name: &str,
    refs: Option<Vec<String>>,
    environment: Option<Option<String>>,
    description: Option<Option<String>>,
) -> Result<Option<Listed>> {
    validate_name(name)?;
    let id = identity(repo.map(|repo| repo.id.as_str()), name);
    let Some(existing) = secret::Entity::find_by_id(&id).one(&state.db).await? else {
        return Ok(None);
    };
    let mut active = existing.into_active_model();
    if let Some(refs) = refs {
        ensure!(refs.len() <= 32, "at most 32 ref patterns");
        for pattern in &refs {
            glob::Pattern::new(pattern)
                .with_context(|| format!("invalid ref pattern {pattern:?}"))?;
        }
        active.refs = Set(json!(refs));
    }
    if let Some(env_opt) = environment {
        if let Some(env) = &env_opt {
            validate_environment(env)?;
        }
        active.environment = Set(env_opt);
    }
    if let Some(desc_opt) = description {
        if let Some(desc) = &desc_opt {
            ensure!(
                desc.len() <= 1024
                    && !desc
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t'),
                "invalid secret description"
            );
        }
        active.description = Set(desc_opt);
    }
    let updated = active.update(&state.db).await?;
    Ok(Some(to_listed(updated)?))
}

/// Re-encrypts all stored secrets, daemon credentials, and webhook secrets with the current primary key.
pub async fn rotate_all_secrets(state: &AppState) -> Result<usize> {
    let keys = load_keys(state).await?;
    let primary = &keys[0];
    let tx = state.db.begin().await?;
    let rows = secret::Entity::find().all(&tx).await?;
    let mut rotated = 0usize;
    for row in rows {
        if row.key_id.as_deref() == Some(primary.id.as_str()) {
            continue;
        }
        let plain = decrypt_with_keys(&keys, &row.id, &row.nonce, &row.ciphertext)
            .with_context(|| format!("decrypting secret {} during rotation", row.name))?;
        let (nonce, ciphertext) = encrypt_with_key(primary, &row.id, &plain)?;
        let mut active = row.into_active_model();
        active.nonce = Set(nonce);
        active.ciphertext = Set(ciphertext);
        active.key_id = Set(Some(primary.id.clone()));
        active.update(&tx).await?;
        rotated += 1;
    }
    let cred_rows = setting::Entity::find()
        .filter(setting::Column::Id.starts_with(DAEMON_CRED_PREFIX))
        .all(&tx)
        .await?;
    for row in cred_rows {
        let mut record: DaemonCredentialRecord = serde_json::from_str(&row.value)
            .with_context(|| format!("parsing daemon credential {}", row.id))?;
        if record.key_id.as_deref() == Some(primary.id.as_str()) {
            continue;
        }
        let plain = decrypt_with_keys(&keys, &row.id, &record.nonce, &record.ciphertext)
            .with_context(|| format!("decrypting daemon credential {} during rotation", row.id))?;
        let (nonce, ciphertext) = encrypt_with_key(primary, &row.id, &plain)?;
        record.nonce = nonce;
        record.ciphertext = ciphertext;
        record.key_id = Some(primary.id.clone());
        let mut active = row.into_active_model();
        active.value = Set(serde_json::to_string(&record)?);
        active.update(&tx).await?;
        rotated += 1;
    }
    let webhook_rows = webhook::Entity::find()
        .filter(webhook::Column::SecretCiphertext.is_not_null())
        .all(&tx)
        .await?;
    for row in webhook_rows {
        let Some(ref stored) = row.secret_ciphertext else {
            continue;
        };
        let aad = format!("webhook:{}", row.id);
        let plain = if let Some(rest) = stored.strip_prefix("v1:") {
            let (nonce, ciphertext) = rest
                .split_once(':')
                .with_context(|| format!("malformed webhook secret ciphertext for {}", row.id))?;
            decrypt_with_keys(&keys, &aad, nonce, ciphertext)
                .with_context(|| format!("decrypting webhook {} secret during rotation", row.id))?
        } else if let Some(rest) = stored.strip_prefix("fb:") {
            crate::server::webhooks::decrypt_fallback_secret(state, &row.id, rest).with_context(
                || {
                    format!(
                        "decrypting fallback webhook {} secret during rotation",
                        row.id
                    )
                },
            )?
        } else {
            continue;
        };
        let (new_nonce, new_ciphertext) = encrypt_with_key(primary, &aad, &plain)?;
        let mut active = row.into_active_model();
        active.secret_ciphertext = Set(Some(format!("v1:{new_nonce}:{new_ciphertext}")));
        active.update(&tx).await?;
        rotated += 1;
    }
    tx.commit().await?;
    Ok(rotated)
}

#[derive(Debug, Serialize, Deserialize)]
struct DaemonCredentialRecord {
    nonce: String,
    ciphertext: String,
    updated_at: i64,
    #[serde(default)]
    key_id: Option<String>,
}

/// Public metadata for an encrypted daemon credential (never contains plaintext).
#[derive(Debug, Serialize)]
pub struct DaemonCredentialMeta {
    pub name: String,
    pub configured: bool,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

/// Lists all encrypted daemon credentials stored in the database.
pub async fn list_daemon_credentials(state: &AppState) -> Result<Vec<DaemonCredentialMeta>> {
    let rows = setting::Entity::find()
        .filter(setting::Column::Id.starts_with(DAEMON_CRED_PREFIX))
        .order_by_asc(setting::Column::Id)
        .all(&state.db)
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(name) = row.id.strip_prefix(DAEMON_CRED_PREFIX) else {
            continue;
        };
        let record: DaemonCredentialRecord = serde_json::from_str(&row.value)?;
        out.push(DaemonCredentialMeta {
            name: name.to_owned(),
            configured: true,
            updated_at: record.updated_at,
            key_id: record.key_id,
        });
    }
    Ok(out)
}

/// Returns metadata for a single daemon credential if configured.
pub async fn get_daemon_credential_meta(
    state: &AppState,
    name: &str,
) -> Result<Option<DaemonCredentialMeta>> {
    validate_daemon_credential_name(name)?;
    let key = format!("{DAEMON_CRED_PREFIX}{name}");
    let Some(row) = setting::Entity::find_by_id(&key).one(&state.db).await? else {
        return Ok(None);
    };
    let record: DaemonCredentialRecord = serde_json::from_str(&row.value)?;
    Ok(Some(DaemonCredentialMeta {
        name: name.to_owned(),
        configured: true,
        updated_at: record.updated_at,
        key_id: record.key_id,
    }))
}

/// Decrypts a stored daemon credential value for internal daemon use.
pub async fn get_daemon_credential_value(state: &AppState, name: &str) -> Result<Option<String>> {
    validate_daemon_credential_name(name)?;
    let key = format!("{DAEMON_CRED_PREFIX}{name}");
    let Some(row) = setting::Entity::find_by_id(&key).one(&state.db).await? else {
        return Ok(None);
    };
    let record: DaemonCredentialRecord = serde_json::from_str(&row.value)?;
    let keys = load_keys(state).await?;
    let plain = decrypt_with_keys(&keys, &key, &record.nonce, &record.ciphertext)?;
    Ok(Some(
        String::from_utf8(plain).context("daemon credential must be UTF-8")?,
    ))
}

/// Encrypts and saves a daemon credential in the database.
pub async fn set_daemon_credential(
    state: &AppState,
    name: &str,
    value: &str,
) -> Result<DaemonCredentialMeta> {
    validate_daemon_credential_name(name)?;
    let trimmed = value.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= VALUE_BYTES,
        "credential value must be 1 byte to 64 KiB"
    );
    let keys = load_keys(state).await?;
    let primary = &keys[0];
    let key = format!("{DAEMON_CRED_PREFIX}{name}");
    let (nonce, ciphertext) = encrypt_with_key(primary, &key, trimmed.as_bytes())?;
    let updated_at = database::now();
    let record = DaemonCredentialRecord {
        nonce,
        ciphertext,
        updated_at,
        key_id: Some(primary.id.clone()),
    };
    setting::Entity::insert(setting::ActiveModel {
        id: Set(key),
        value: Set(serde_json::to_string(&record)?),
    })
    .on_conflict(
        OnConflict::column(setting::Column::Id)
            .update_column(setting::Column::Value)
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(DaemonCredentialMeta {
        name: name.to_owned(),
        configured: true,
        updated_at,
        key_id: record.key_id,
    })
}

/// Removes a stored daemon credential.
pub async fn delete_daemon_credential(state: &AppState, name: &str) -> Result<bool> {
    validate_daemon_credential_name(name)?;
    let key = format!("{DAEMON_CRED_PREFIX}{name}");
    Ok(setting::Entity::delete_by_id(key)
        .exec(&state.db)
        .await?
        .rows_affected
        == 1)
}

pub async fn list(state: &AppState, repo: Option<&repo::Model>) -> Result<Vec<Listed>> {
    let mut select = secret::Entity::find().order_by_asc(secret::Column::Name);
    select = match repo {
        Some(repo) => select.filter(secret::Column::RepoId.eq(&repo.id)),
        None => select.filter(secret::Column::RepoId.is_null()),
    };
    select
        .all(&state.db)
        .await?
        .into_iter()
        .map(to_listed)
        .collect()
}

pub async fn delete(state: &AppState, repo: Option<&repo::Model>, name: &str) -> Result<bool> {
    let id = identity(repo.map(|repo| repo.id.as_str()), name);
    Ok(secret::Entity::delete_by_id(id)
        .exec(&state.db)
        .await?
        .rows_affected
        == 1)
}

fn reference(parent: &run::Model) -> &str {
    parent
        .branch
        .strip_prefix("refs/tags/")
        .or_else(|| parent.branch.strip_prefix("refs/heads/"))
        .unwrap_or(&parent.branch)
}

pub async fn policy(state: &AppState, name: &str) -> Result<Option<worker_policy::Model>> {
    use crate::server::database::entities::builder;
    let Some(row) = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
    else {
        return Ok(None);
    };
    Ok(worker_policy::Entity::find_by_id(row.id)
        .one(&state.db)
        .await?)
}

pub async fn trusted(state: &AppState, name: &str) -> Result<bool> {
    Ok(policy(state, name)
        .await?
        .is_some_and(|policy| policy.trusted))
}

pub async fn set_policy(
    state: &AppState,
    name: &str,
    trusted: bool,
    labels: Vec<String>,
) -> Result<bool> {
    use crate::server::database::entities::builder;
    for label in &labels {
        crate::server::core::builder::validate_word(label)?;
    }
    let Some(row) = builder::Entity::find()
        .filter(builder::Column::Name.eq(name))
        .one(&state.db)
        .await?
    else {
        return Ok(false);
    };
    worker_policy::Entity::insert(worker_policy::ActiveModel {
        id: Set(row.id),
        trusted: Set(trusted),
        labels: Set(json!(labels)),
    })
    .on_conflict(
        OnConflict::column(worker_policy::Column::Id)
            .update_columns([
                worker_policy::Column::Trusted,
                worker_policy::Column::Labels,
            ])
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(true)
}

pub async fn grant(
    state: &AppState,
    parent: &run::Model,
    names: &[String],
    worker_trusted: bool,
) -> Result<BTreeMap<String, String>> {
    grant_for_env(state, parent, names, worker_trusted, None).await
}

/// Resolves and decrypts secrets granted to a run and optional deployment environment.
pub async fn grant_for_env(
    state: &AppState,
    parent: &run::Model,
    names: &[String],
    worker_trusted: bool,
    environment: Option<&str>,
) -> Result<BTreeMap<String, String>> {
    let mut granted = BTreeMap::new();
    if names.is_empty() {
        return Ok(granted);
    }
    ensure!(
        worker_trusted,
        "secrets are only delivered to trusted workers, and none is available"
    );
    let keys = load_keys(state).await?;
    let event = crate::server::rules::event(state, &parent.id).await?;
    let effective_env = environment.map(str::to_owned).or_else(|| {
        event
            .as_ref()
            .and_then(|ev| ev.inputs.get("environment").cloned())
    });
    let tag = event.and_then(|event| event.tag);
    let current = match &tag {
        Some(tag) => tag.strip_prefix("refs/tags/").unwrap_or(tag),
        None => reference(parent),
    };
    for name in names {
        let row = match secret::Entity::find_by_id(identity(Some(&parent.repo_id), name))
            .one(&state.db)
            .await?
        {
            Some(row) => row,
            None => match secret::Entity::find_by_id(identity(None, name))
                .one(&state.db)
                .await?
            {
                Some(row) => row,
                None => bail!("secret {name} is not defined for this repository"),
            },
        };
        if let Some(required_env) = &row.environment
            && effective_env.as_deref() != Some(required_env.as_str())
        {
            bail!(
                "secret {name} is scoped to environment {required_env:?}, not {:?}",
                effective_env
            );
        }
        let refs: Vec<String> = serde_json::from_value(row.refs)?;
        if !refs.iter().any(|pattern| {
            glob::Pattern::new(pattern).is_ok_and(|pattern| pattern.matches(current))
        }) {
            bail!("secret {name} is not granted to {current}; its ref patterns are {refs:?}");
        }
        let value =
            decrypt_with_keys(&keys, &row.id, &row.nonce, &row.ciphertext).map_err(|_| {
                anyhow::anyhow!("secret {name} cannot be decrypted with the current key")
            })?;
        granted.insert(
            name.clone(),
            String::from_utf8(value).context("secret values must be UTF-8")?,
        );
    }
    Ok(granted)
}

pub struct Masker {
    values: Vec<Vec<u8>>,
    pending: Vec<u8>,
    longest: usize,
}

impl Masker {
    pub fn new(secrets: &BTreeMap<String, String>) -> Self {
        let mut values: Vec<Vec<u8>> = secrets
            .values()
            .filter(|value| value.len() >= 4)
            .flat_map(|value| {
                let encoded: String =
                    url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
                [
                    value.as_bytes().to_vec(),
                    STANDARD.encode(value).into_bytes(),
                    encoded.into_bytes(),
                ]
            })
            .collect();
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        values.dedup();
        let longest = values.iter().map(Vec::len).max().unwrap_or(0);
        Self {
            values,
            pending: Vec::new(),
            longest,
        }
    }

    fn replace(&self, mut bytes: Vec<u8>) -> Vec<u8> {
        for value in &self.values {
            let mut output = Vec::with_capacity(bytes.len());
            let mut index = 0;
            while index < bytes.len() {
                if bytes[index..].starts_with(value) {
                    output.extend_from_slice(b"***");
                    index += value.len();
                } else {
                    output.push(bytes[index]);
                    index += 1;
                }
            }
            bytes = output;
        }
        bytes
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.values.is_empty() {
            return bytes.to_vec();
        }
        self.pending.extend_from_slice(bytes);
        let pending = std::mem::take(&mut self.pending);
        let masked = self.replace(pending);
        let keep = masked.len().min(self.longest.saturating_sub(1));
        let split = masked.len() - keep;
        self.pending = masked[split..].to_vec();
        masked[..split].to_vec()
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let pending = std::mem::take(&mut self.pending);
        self.replace(pending)
    }

    /// Masks a complete text, such as an error message, without touching the stream.
    pub fn text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.replace(text.as_bytes().to_vec())).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking_survives_chunk_boundaries_and_common_encodings() {
        let secrets = BTreeMap::from([("TOKEN".to_owned(), "hunter2-secret".to_owned())]);
        let mut masker = Masker::new(&secrets);
        let mut output = Vec::new();
        for chunk in [
            &b"before hunt"[..],
            b"er2-sec",
            b"ret after ",
            STANDARD.encode("hunter2-secret").as_bytes(),
            b" end",
        ] {
            output.extend(masker.push(chunk));
        }
        output.extend(masker.finish());
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text, "before *** after *** end");
        assert_eq!(
            masker.text("step failed: curl -H 'token: hunter2-secret' exited 22"),
            "step failed: curl -H 'token: ***' exited 22"
        );
        let encoded = BTreeMap::from([("TOKEN".to_owned(), "a b/c&d".to_owned())]);
        assert_eq!(
            Masker::new(&encoded).text("url ?t=a+b%2Fc%26d"),
            "url ?t=***"
        );
        assert_eq!(Masker::new(&BTreeMap::new()).push(b"plain"), b"plain");
        assert!(validate_name("GITEA_TOKEN").is_ok());
        for bad in ["token", "1A", "A-B", ""] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, IntoActiveModel};

    #[tokio::test]
    async fn secrets_are_encrypted_scoped_by_ref_and_only_for_trusted_workers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let key = root.path().join("secrets-key");
        std::fs::write(&key, "ab".repeat(32))?;
        let mut config = crate::server::config::Config::default();
        config.state.path = root.path().into();
        config.build.gc_roots = root.path().join("roots");
        config.database.url = "sqlite::memory:".into();
        config.secrets.key_file = Some(key);
        let state = AppState::new(config).await?;
        let repository = database::add_repo(
            &state.db,
            serde_json::from_value(
                json!({"url":"https://example.org/team/project", "owner":"team", "name":"project"}),
            )?,
            "test",
        )
        .await?;
        set(&state, None, "SHARED", b"global-value", vec!["*".into()]).await?;
        set(
            &state,
            Some(&repository),
            "DEPLOY",
            b"deploy-value",
            vec!["main".into(), "v*".into()],
        )
        .await?;
        set(
            &state,
            Some(&repository),
            "SHARED",
            b"repository-value",
            vec!["main".into()],
        )
        .await?;
        assert!(set(&state, None, "lower", b"x", vec![]).await.is_err());
        let stored = secret::Entity::find().all(&state.db).await?;
        assert!(stored.iter().all(|row| !row.ciphertext.contains("value")));
        let listed = list(&state, Some(&repository)).await?;
        assert_eq!(
            listed
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["DEPLOY", "SHARED"]
        );
        let id = crate::server::pipeline::enqueue(&state, &repository.id, "main", &"a".repeat(40))
            .await?
            .unwrap();
        let mut parent = run::Entity::find_by_id(&id).one(&state.db).await?.unwrap();
        let names = vec!["DEPLOY".to_owned(), "SHARED".to_owned()];
        let granted = grant(&state, &parent, &names, true).await?;
        assert_eq!(granted["DEPLOY"], "deploy-value");
        assert_eq!(granted["SHARED"], "repository-value");
        assert!(grant(&state, &parent, &names, false).await.is_err());
        let mut active = parent.clone().into_active_model();
        active.branch = Set("feature/x".into());
        parent = active.update(&state.db).await?;
        let error = grant(&state, &parent, &["DEPLOY".into()], true)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("not granted to feature/x"),
            "{error:#}"
        );
        parent.branch = "refs/tags/v1.0".into();
        assert_eq!(
            grant(&state, &parent, &["DEPLOY".into()], true).await?["DEPLOY"],
            "deploy-value"
        );
        let tagged =
            crate::server::pipeline::enqueue(&state, &repository.id, "release", &"b".repeat(40))
                .await?
                .unwrap();
        let event: crate::server::rules::Event = serde_json::from_value(json!({
            "key": "tag", "kind": "tag", "tag": "v2.0", "manual": false, "source": "lua",
            "policy_commit": "b".repeat(40), "fallback": null, "changed_files": []
        }))?;
        crate::server::rules::record(&state.db, &tagged, &event).await?;
        let tagged = run::Entity::find_by_id(&tagged)
            .one(&state.db)
            .await?
            .unwrap();
        let only_tags = vec!["v*".to_owned()];
        set(
            &state,
            Some(&repository),
            "SIGNING",
            b"signing-value",
            only_tags,
        )
        .await?;
        assert_eq!(
            grant(&state, &tagged, &["SIGNING".into()], true).await?["SIGNING"],
            "signing-value",
            "a tag build on a branch matches its tag, not the branch"
        );
        assert!(delete(&state, Some(&repository), "DEPLOY").await?);
        assert!(
            grant(&state, &parent, &["DEPLOY".into()], true)
                .await
                .is_err()
        );
        Ok(())
    }
}
