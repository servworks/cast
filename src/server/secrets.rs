use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set, sea_query::OnConflict};
use serde::Serialize;
use serde_json::json;

use crate::server::{
    AppState, database,
    database::entities::{repo, run, secret, worker_policy},
};

const VALUE_BYTES: usize = 64 * 1024;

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

fn identity(repo: Option<&str>, name: &str) -> String {
    format!("{}/{name}", repo.unwrap_or("*"))
}

async fn key(state: &AppState) -> Result<LessSafeKey> {
    let path = state
        .config
        .secrets
        .key_file
        .as_ref()
        .context("secrets are disabled; set secrets.key-file")?;
    let resolved = oath::config::resolve_credential_path(path);
    let text = tokio::fs::read_to_string(&resolved)
        .await
        .context("reading secrets.key-file")?;
    let text = text.trim();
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
    let key = UnboundKey::new(&CHACHA20_POLY1305, &bytes)
        .map_err(|_| anyhow::anyhow!("invalid secrets key"))?;
    Ok(LessSafeKey::new(key))
}

#[derive(Debug, Serialize)]
pub struct Listed {
    pub name: String,
    pub scope: String,
    pub refs: Vec<String>,
    pub created_at: i64,
}

pub async fn set(
    state: &AppState,
    repo: Option<&repo::Model>,
    name: &str,
    value: &[u8],
    refs: Vec<String>,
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
    let id = identity(repo.map(|repo| repo.id.as_str()), name);
    let key = key(state).await?;
    let mut nonce = [0; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("no randomness for secret encryption"))?;
    let mut sealed = value.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(id.as_bytes()),
        &mut sealed,
    )
    .map_err(|_| anyhow::anyhow!("encrypting the secret failed"))?;
    secret::Entity::insert(secret::ActiveModel {
        id: Set(id),
        repo_id: Set(repo.map(|repo| repo.id.clone())),
        name: Set(name.into()),
        refs: Set(json!(refs)),
        nonce: Set(STANDARD.encode(nonce)),
        ciphertext: Set(STANDARD.encode(sealed)),
        created_at: Set(database::now()),
    })
    .on_conflict(
        OnConflict::column(secret::Column::Id)
            .update_columns([
                secret::Column::Refs,
                secret::Column::Nonce,
                secret::Column::Ciphertext,
                secret::Column::CreatedAt,
            ])
            .to_owned(),
    )
    .exec(&state.db)
    .await?;
    Ok(())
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
        .map(|row| {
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
            })
        })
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
    let mut granted = BTreeMap::new();
    if names.is_empty() {
        return Ok(granted);
    }
    ensure!(
        worker_trusted,
        "secrets are only delivered to trusted workers, and none is available"
    );
    let key = key(state).await?;
    let tag = crate::server::rules::event(state, &parent.id)
        .await?
        .and_then(|event| event.tag);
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
        let refs: Vec<String> = serde_json::from_value(row.refs)?;
        if !refs.iter().any(|pattern| {
            glob::Pattern::new(pattern).is_ok_and(|pattern| pattern.matches(current))
        }) {
            bail!("secret {name} is not granted to {current}; its ref patterns are {refs:?}");
        }
        let nonce: [u8; NONCE_LEN] = STANDARD
            .decode(&row.nonce)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("corrupt secret nonce"))?;
        let mut sealed = STANDARD.decode(&row.ciphertext)?;
        let value = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(row.id.as_bytes()),
                &mut sealed,
            )
            .map_err(|_| {
                anyhow::anyhow!("secret {name} cannot be decrypted with the current key")
            })?;
        granted.insert(
            name.clone(),
            String::from_utf8(value.to_vec()).context("secret values must be UTF-8")?,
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
