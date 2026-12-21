use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use oath::cli::{GlobalArgs, Table, emit_output, print_kv};
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, QueryOrder, Set};
use serde_json::json;

use crate::server::{
    AppState,
    config::Config,
    database::{self, entities::token},
    token::{Access, Permissions, TokenAlg},
};

#[derive(Subcommand)]
pub enum AdminCommand {
    CheckBuilders,
    CheckRecipes {
        #[arg(default_value = ".")]
        worktree: PathBuf,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long, default_value = "main")]
        default_branch: String,
        #[arg(
            long,
            help = "OWNER/NAME whose cache allowlist the configuration is checked against"
        )]
        repo: Option<String>,
    },
    ImportState {
        state_dir: PathBuf,
        #[arg(
            long,
            help = "Validate and print the source snapshot without opening the target database"
        )]
        dry_run: bool,
    },
    #[command(about = "Issue a revocable token for an integration such as cast-forge")]
    Integration {
        #[command(subcommand)]
        command: IntegrationCommand,
    },
    #[command(about = "Generate keys and create, list, or revoke API tokens")]
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    #[command(hide = true)]
    MakeToken {
        #[arg(long)]
        sub: String,
        #[arg(long, alias = "ttl", default_value = "1y", value_parser = humantime::parse_duration)]
        validity: Duration,
        #[arg(long)]
        read: Vec<String>,
        #[arg(long)]
        control: Vec<String>,
        #[arg(long)]
        admin: Vec<String>,
        #[arg(long)]
        name: Option<String>,
    },
    Db {
        #[command(subcommand)]
        command: DbCommand,
    },
    Gc {
        #[arg(long, help = "Report what retention would delete without deleting it")]
        dry_run: bool,
    },
    Pin {
        #[command(subcommand)]
        command: PinCommand,
    },
    #[command(about = "Manage job secrets; values are read from standard input")]
    Secret {
        #[command(subcommand)]
        command: SecretCommand,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum TokenCommand {
    #[command(about = "Generate a post-quantum HS512 or ML-DSA-65 signing key")]
    Keygen {
        #[arg(long, default_value = "hs512")]
        alg: String,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    #[command(about = "Mint and record a signed API token")]
    Create {
        #[arg(long)]
        sub: String,
        #[arg(long, alias = "ttl", default_value = "1y", value_parser = humantime::parse_duration)]
        validity: Duration,
        #[arg(long)]
        read: Vec<String>,
        #[arg(long)]
        trigger: Vec<String>,
        #[arg(long)]
        control: Vec<String>,
        #[arg(long)]
        register: Vec<String>,
        #[arg(long, help = "Repository patterns granted ad-hoc remote exec")]
        exec: Vec<String>,
        #[arg(long, help = "Grant global ad-hoc remote exec permission")]
        allow_exec: bool,
        #[arg(long)]
        admin: Vec<String>,
        #[arg(long, help = "Grant top-level server administrator privileges")]
        server_admin: bool,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, help = "Signing algorithm: hs512, mldsa65, or hs256")]
        alg: Option<String>,
        #[arg(long, alias = "aud", help = "Override token audience; repeatable")]
        audience: Vec<String>,
    },
    #[command(
        about = "List recorded tokens and revocation tombstones",
        alias = "list"
    )]
    Ls,
    #[command(
        about = "Revoke a token JTI (upserts a tombstone even for external tokens)",
        alias = "rm",
        alias = "delete",
        alias = "remove"
    )]
    Revoke { jti: String },
}

#[derive(Subcommand)]
pub enum SecretCommand {
    Set {
        name: String,
        #[arg(long, help = "OWNER/NAME; without it the secret is global")]
        repo: Option<String>,
        #[arg(long = "ref", help = "Branch or tag pattern that may use the secret")]
        refs: Vec<String>,
    },
    #[command(alias = "list")]
    Ls {
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(alias = "remove", alias = "delete")]
    Rm {
        name: String,
        #[arg(long)]
        repo: Option<String>,
    },
    #[command(about = "Re-encrypt all stored secrets with the current primary key")]
    RotateKey,
}

#[derive(Subcommand)]
pub enum IntegrationCommand {
    Add {
        name: String,
        #[arg(long, required = true, num_args = 1.., help = "Repository patterns such as team/*")]
        repos: Vec<String>,
        #[arg(long, value_delimiter = ',', default_value = "trigger,feed")]
        scope: Vec<String>,
        #[arg(long, alias = "ttl", default_value = "1y", value_parser = humantime::parse_duration)]
        validity: Duration,
    },
}

#[derive(Subcommand)]
pub enum PinCommand {
    #[command(alias = "list")]
    Ls,
    Release {
        name: String,
    },
    Transfer {
        name: String,
        repo: String,
    },
}

#[derive(Subcommand)]
pub enum DbCommand {
    Migrate,
}

fn write_key_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use std::{
        io::Write,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn run_keygen(global: &GlobalArgs, alg: &str, out: Option<&Path>) -> Result<u8> {
    match alg.to_ascii_lowercase().as_str() {
        "hs512" => {
            let encoded = oath::token::generate_hs512_key_b64();
            if let Some(path) = out {
                write_key_file(path, format!("{encoded}\n").as_bytes(), 0o600)?;
                let val = json!({
                    "alg": "HS512",
                    "secret_file": path.display().to_string(),
                });
                emit_output(global, &val, |_| println!("{}", path.display()))?;
            } else {
                let val = json!({
                    "alg": "HS512",
                    "secret": encoded,
                });
                emit_output(global, &val, |_| println!("{encoded}"))?;
            }
        }
        "mldsa65" | "ml-dsa-65" => {
            let (seed_b64, pk_b64) = oath::token::generate_mldsa65_keypair_b64();
            if let Some(path) = out {
                write_key_file(path, format!("{seed_b64}\n").as_bytes(), 0o600)?;
                let mut pub_os = path.as_os_str().to_owned();
                pub_os.push(".pub");
                let pub_path = PathBuf::from(pub_os);
                write_key_file(&pub_path, format!("{pk_b64}\n").as_bytes(), 0o644)?;
                let val = json!({
                    "alg": "ML-DSA-65",
                    "secret_file": path.display().to_string(),
                    "pubkey_file": pub_path.display().to_string(),
                    "public_key": pk_b64,
                });
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Algorithm", "ML-DSA-65".into()),
                            ("Secret file", path.display().to_string()),
                            ("Public key file", pub_path.display().to_string()),
                            ("Public key", pk_b64.clone()),
                        ],
                        fmt,
                    );
                })?;
            } else {
                let val = json!({
                    "alg": "ML-DSA-65",
                    "seed": seed_b64,
                    "public_key": pk_b64,
                });
                emit_output(global, &val, |fmt| {
                    print_kv(
                        &[
                            ("Algorithm", "ML-DSA-65".into()),
                            ("Seed", seed_b64.clone()),
                            ("Public key", pk_b64.clone()),
                        ],
                        fmt,
                    );
                })?;
            }
        }
        _ => bail!("unsupported keygen algorithm {alg:?}; expected hs512 or mldsa65"),
    }
    Ok(0)
}

pub async fn execute(
    config_path: PathBuf,
    global: &GlobalArgs,
    command: AdminCommand,
) -> Result<u8> {
    if let AdminCommand::Token {
        command: TokenCommand::Keygen { alg, out },
    } = &command
    {
        return run_keygen(global, alg, out.as_deref());
    }
    if let AdminCommand::CheckRecipes {
        worktree,
        branch,
        default_branch,
        repo,
    } = &command
    {
        let report =
            crate::server::recipes::check(worktree.clone(), branch.clone(), default_branch.clone())
                .await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        let mut failed = report.error.is_some();
        if let (Some(repo), Ok(config)) = (repo, report.config()) {
            let state = AppState::connect(Config::load(&config_path)?).await?;
            let (owner, name) = repo
                .split_once('/')
                .context("repository must be OWNER/NAME")?;
            let repository = database::find_repo(&state.db, owner, name)
                .await?
                .context("repository not found")?;
            for cache in
                crate::server::publishing::disallowed_caches(&state, &repository.id, &config)
                    .await?
            {
                eprintln!("cache {cache} is not allowed for {repo}; its publications would fail");
                failed = true;
            }
        }
        return Ok(if failed { 2 } else { 0 });
    }
    if let AdminCommand::ImportState { state_dir, dry_run } = &command {
        let snapshot = crate::server::import_state::Snapshot::load(state_dir)?;
        if *dry_run {
            println!("{}", serde_json::to_string_pretty(&snapshot)?);
            return Ok(0);
        }
        let config = Config::load(&config_path)?;
        tokio::fs::create_dir_all(&config.state.path).await?;
        let db = database::connect(&config.database.url).await?;
        let report = snapshot.apply(&db).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        eprintln!(
            "Repositories are staged disabled. Start/restart cast serve to reconcile builders; review credentials and host keys before enabling repositories."
        );
        return Ok(0);
    }
    let mut config = Config::load(&config_path)?;
    if let AdminCommand::Secret { command } = command {
        let state = AppState::connect(config).await?;
        return secret(&state, global, command).await;
    }
    if let AdminCommand::Gc { dry_run } = command {
        let state = AppState::connect(config).await?;
        let report = crate::server::retention::collect(&state, dry_run).await?;
        let val = json!({
            "dry_run": dry_run,
            "runs": report.runs,
            "logs": report.logs,
            "directories": report.directories,
            "feed": report.feed,
            "artifacts": report.artifacts,
        });
        emit_output(global, &val, |fmt| {
            print_kv(
                &[
                    ("Dry run", dry_run.to_string()),
                    ("Runs", report.runs.to_string()),
                    ("Logs", report.logs.to_string()),
                    ("Directories", report.directories.to_string()),
                    ("Feed", report.feed.to_string()),
                    ("Artifacts", report.artifacts.to_string()),
                ],
                fmt,
            );
        })?;
        return Ok(0);
    }
    if matches!(command, AdminCommand::CheckBuilders) {
        let credentials = tempfile::tempdir()?;
        config.build.ssh_key_runtime_dir = credentials.path().join("ssh");
        let state = AppState::connect(config).await?;
        let results = crate::server::builders::check_all(&state).await?;
        let failed = results.iter().any(|result| result["reachable"] != true);
        emit_output(global, &results, |fmt| {
            let mut t = Table::new(&["BUILDER", "REACHABLE", "ERROR"]);
            for r in &results {
                t.row([
                    r["name"].as_str().unwrap_or("-"),
                    if r["reachable"] == true { "yes" } else { "no" },
                    r["error"].as_str().unwrap_or("-"),
                ]);
            }
            t.print(fmt);
        })?;
        return Ok(u8::from(failed));
    }
    tokio::fs::create_dir_all(&config.state.path).await?;
    let db = database::connect(&config.database.url).await?;
    match command {
        AdminCommand::Integration {
            command:
                IntegrationCommand::Add {
                    name,
                    repos,
                    scope,
                    validity,
                },
        } => {
            let mut granted = Permissions::default();
            for scope in &scope {
                match scope.as_str() {
                    "feed" => granted.read = true,
                    "trigger" => granted.trigger = true,
                    "register" => granted.register = true,
                    _ => anyhow::bail!("integration scopes are trigger, feed and register"),
                }
            }
            let repos = repos
                .into_iter()
                .map(|pattern| (pattern, granted.clone()))
                .collect();
            let sub = format!("integration:{name}");
            let label = format!("integration {name}");
            let issued = issue(
                &config,
                &db,
                sub,
                label,
                validity,
                false,
                Access { repos, exec: false },
                None,
                None,
            )
            .await?;
            let val = issued.to_json();
            emit_output(global, &val, |_| println!("{}", issued.token))?;
        }
        AdminCommand::Token { command } => match command {
            TokenCommand::Keygen { .. } => unreachable!(),
            TokenCommand::Create {
                sub,
                validity,
                read,
                trigger,
                control,
                register,
                exec,
                allow_exec,
                admin,
                server_admin,
                name,
                alg,
                audience,
            } => {
                let issued = create_token(
                    &config,
                    &db,
                    CreateTokenParams {
                        sub,
                        validity,
                        read,
                        trigger,
                        control,
                        register,
                        exec,
                        allow_exec,
                        admin,
                        server_admin,
                        name,
                        alg,
                        audience,
                    },
                )
                .await?;
                let val = issued.to_json();
                emit_output(global, &val, |_| println!("{}", issued.token))?;
            }
            TokenCommand::Ls => {
                let rows = token::Entity::find()
                    .order_by_asc(token::Column::Expiry)
                    .all(&db)
                    .await?;
                let items: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|row| {
                        json!({
                            "jti": row.id,
                            "name": row.name,
                            "subject": row.subject,
                            "expires_at": row.expiry,
                            "revoked": row.revoked,
                            "issued_by": row.issued_by,
                        })
                    })
                    .collect();
                let out = json!({ "total": items.len(), "tokens": items });
                emit_output(global, &out, |fmt| {
                    let mut t =
                        Table::new(&["JTI", "NAME", "SUBJECT", "EXPIRES", "REVOKED", "ISSUED_BY"]);
                    for row in &rows {
                        t.row([
                            row.id.as_str(),
                            row.name.as_str(),
                            row.subject.as_str(),
                            &row.expiry.to_string(),
                            if row.revoked { "true" } else { "false" },
                            row.issued_by.as_str(),
                        ]);
                    }
                    t.print(fmt);
                })?;
            }
            TokenCommand::Revoke { jti } => {
                anyhow::ensure!(!jti.trim().is_empty(), "jti must not be empty");
                if let Some(existing) = token::Entity::find_by_id(&jti).one(&db).await? {
                    let mut active = existing.into_active_model();
                    active.revoked = Set(true);
                    active.update(&db).await?;
                } else {
                    token::ActiveModel {
                        id: Set(jti.clone()),
                        name: Set("revoked-external".into()),
                        subject: Set("external".into()),
                        scopes: Set(serde_json::json!({})),
                        expiry: Set(0),
                        issued_by: Set("tombstone".into()),
                        revoked: Set(true),
                    }
                    .insert(&db)
                    .await?;
                }
                let out = json!({ "jti": jti, "revoked": true });
                emit_output(global, &out, |_| println!("revoked {jti}"))?;
            }
        },
        AdminCommand::CheckBuilders
        | AdminCommand::CheckRecipes { .. }
        | AdminCommand::ImportState { .. }
        | AdminCommand::Secret { .. }
        | AdminCommand::Gc { .. } => {
            unreachable!()
        }
        AdminCommand::Db {
            command: DbCommand::Migrate,
        } => {
            let out = json!({ "status": "ok", "message": "database is up to date" });
            emit_output(global, &out, |_| println!("database is up to date"))?;
        }
        AdminCommand::Pin { command } => return pin(&db, global, command).await,
        AdminCommand::MakeToken {
            sub,
            validity,
            read,
            control,
            admin,
            name,
        } => {
            let issued = create_token(
                &config,
                &db,
                CreateTokenParams {
                    sub,
                    validity,
                    read,
                    trigger: Vec::new(),
                    control,
                    register: Vec::new(),
                    exec: Vec::new(),
                    allow_exec: false,
                    admin,
                    server_admin: false,
                    name,
                    alg: None,
                    audience: Vec::new(),
                },
            )
            .await?;
            let val = issued.to_json();
            emit_output(global, &val, |_| println!("{}", issued.token))?;
        }
    }
    Ok(0)
}

struct IssuedToken {
    token: String,
    jti: String,
    subject: String,
    name: String,
    admin: bool,
    alg: TokenAlg,
    expires_at: u64,
}

impl IssuedToken {
    fn to_json(&self) -> serde_json::Value {
        json!({
            "token": self.token,
            "jti": self.jti,
            "subject": self.subject,
            "name": self.name,
            "admin": self.admin,
            "alg": self.alg.as_str(),
            "expires_at": self.expires_at,
        })
    }
}

struct CreateTokenParams {
    sub: String,
    validity: Duration,
    read: Vec<String>,
    trigger: Vec<String>,
    control: Vec<String>,
    register: Vec<String>,
    exec: Vec<String>,
    allow_exec: bool,
    admin: Vec<String>,
    server_admin: bool,
    name: Option<String>,
    alg: Option<String>,
    audience: Vec<String>,
}

async fn create_token(
    config: &Config,
    db: &sea_orm::DatabaseConnection,
    params: CreateTokenParams,
) -> Result<IssuedToken> {
    let mut repos = BTreeMap::<String, Permissions>::new();
    for pattern in params.read {
        repos.entry(pattern).or_default().read = true;
    }
    for pattern in params.trigger {
        repos.entry(pattern).or_default().trigger = true;
    }
    for pattern in params.control {
        repos.entry(pattern).or_default().control = true;
    }
    for pattern in params.register {
        repos.entry(pattern).or_default().register = true;
    }
    for pattern in params.exec {
        repos.entry(pattern).or_default().exec = true;
    }
    for pattern in params.admin {
        repos.entry(pattern).or_default().admin = true;
    }
    let is_admin = params.server_admin || repos.get("*/*").is_some_and(|p| p.admin);
    let alg = params
        .alg
        .as_deref()
        .map(str::parse::<TokenAlg>)
        .transpose()?;
    let audiences = (!params.audience.is_empty()).then_some(params.audience);
    let name = params.name.unwrap_or_else(|| params.sub.clone());
    let access = Access {
        repos,
        exec: params.allow_exec,
    };
    issue(
        config,
        db,
        params.sub,
        name,
        params.validity,
        is_admin,
        access,
        alg,
        audiences,
    )
    .await
}

/// Signs a token and records it so it can be listed and revoked.
#[allow(clippy::too_many_arguments)]
async fn issue(
    config: &Config,
    db: &sea_orm::DatabaseConnection,
    sub: String,
    name: String,
    validity: Duration,
    admin: bool,
    access: Access,
    alg: Option<TokenAlg>,
    audiences: Option<Vec<String>>,
) -> Result<IssuedToken> {
    let key = config.token_key()?.context(
        "a token signing key (hs512-secret-file, mldsa65-secret-file, or hs256-secret-file) is required",
    )?;
    let (encoded, claims, used_alg) =
        key.issue_with_options(sub.clone(), validity, admin, access, alg, audiences)?;
    token::ActiveModel {
        id: Set(claims.jti.clone()),
        name: Set(name.clone()),
        subject: Set(sub.clone()),
        scopes: Set(serde_json::to_value(&claims.access)?),
        expiry: Set(i64::try_from(claims.exp)?),
        issued_by: Set("cast admin".into()),
        revoked: Set(false),
    }
    .insert(db)
    .await?;
    Ok(IssuedToken {
        token: encoded,
        jti: claims.jti,
        subject: sub,
        name,
        admin: claims.admin,
        alg: used_alg,
        expires_at: claims.exp,
    })
}

async fn pin(
    db: &sea_orm::DatabaseConnection,
    global: &GlobalArgs,
    command: PinCommand,
) -> Result<u8> {
    use crate::server::database::entities::{pin_owner, repo};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
    match command {
        PinCommand::Ls => {
            let repos = repo::Entity::find().all(db).await?;
            let owners = pin_owner::Entity::find().all(db).await?;
            let rows: Vec<(String, String, String)> = owners
                .iter()
                .map(|owner| {
                    let holder = repos
                        .iter()
                        .find(|repo| repo.id == owner.repo_id)
                        .map_or(owner.repo_id.clone(), |repo| {
                            format!("{}/{}", repo.owner, repo.name)
                        });
                    (owner.name.clone(), owner.endpoint.clone(), holder)
                })
                .collect();
            let items: Vec<serde_json::Value> = rows
                .iter()
                .map(|(name, endpoint, holder)| {
                    json!({ "name": name, "endpoint": endpoint, "repo": holder })
                })
                .collect();
            emit_output(global, &items, |fmt| {
                let mut t = Table::new(&["NAME", "ENDPOINT", "REPO"]);
                for (name, endpoint, holder) in &rows {
                    t.row([name.as_str(), endpoint.as_str(), holder.as_str()]);
                }
                t.print(fmt);
            })?;
        }
        PinCommand::Release { name } => {
            let deleted = pin_owner::Entity::delete_many()
                .filter(pin_owner::Column::Name.eq(&name))
                .exec(db)
                .await?;
            anyhow::ensure!(deleted.rows_affected > 0, "pin {name} has no owner");
            let out = json!({ "name": name, "released": true });
            emit_output(global, &out, |_| println!("released {name}"))?;
        }
        PinCommand::Transfer { name, repo: target } => {
            let (owner, project) = target
                .split_once('/')
                .context("repository must be OWNER/NAME")?;
            let target = database::find_repo(db, owner, project)
                .await?
                .context("repository not found")?;
            let moved = pin_owner::Entity::update_many()
                .col_expr(pin_owner::Column::RepoId, Expr::value(target.id))
                .col_expr(pin_owner::Column::ClaimedAt, Expr::value(database::now()))
                .filter(pin_owner::Column::Name.eq(&name))
                .exec(db)
                .await?;
            anyhow::ensure!(moved.rows_affected > 0, "pin {name} has no owner");
            let repo_full = format!("{owner}/{project}");
            let out = json!({ "name": name, "repo": repo_full, "transferred": true });
            emit_output(global, &out, |_| {
                println!("transferred {name} to {owner}/{project}")
            })?;
        }
    }
    Ok(0)
}

async fn secret(
    state: &crate::server::AppState,
    global: &GlobalArgs,
    command: SecretCommand,
) -> Result<u8> {
    use std::io::Read;
    let repository = |repo: Option<String>| async move {
        let Some(repo) = repo else {
            return Ok::<_, anyhow::Error>(None);
        };
        let (owner, name) = repo
            .split_once('/')
            .context("repository must be OWNER/NAME")?;
        Ok(Some(
            database::find_repo(&state.db, owner, name)
                .await?
                .context("repository not found")?,
        ))
    };
    match command {
        SecretCommand::Set { name, repo, refs } => {
            let repo_model = repository(repo.clone()).await?;
            let mut value = Vec::new();
            std::io::stdin()
                .take(64 * 1024 + 1)
                .read_to_end(&mut value)?;
            if value.ends_with(b"\n") {
                value.pop();
            }
            crate::server::secrets::set(state, repo_model.as_ref(), &name, &value, refs.clone())
                .await?;
            let out = json!({ "name": name, "repo": repo, "refs": refs, "set": true });
            emit_output(global, &out, |_| println!("set {name}"))?;
        }
        SecretCommand::Ls { repo } => {
            let repo = repository(repo).await?;
            let secrets = crate::server::secrets::list(state, repo.as_ref()).await?;
            emit_output(global, &secrets, |fmt| {
                let mut t = Table::new(&["NAME", "SCOPE", "REFS", "ENV"]);
                for s in &secrets {
                    t.row([
                        s.name.as_str(),
                        s.scope.as_str(),
                        &s.refs.join(","),
                        s.environment.as_deref().unwrap_or("-"),
                    ]);
                }
                t.print(fmt);
            })?;
        }
        SecretCommand::Rm { name, repo } => {
            let repo_model = repository(repo.clone()).await?;
            anyhow::ensure!(
                crate::server::secrets::delete(state, repo_model.as_ref(), &name).await?,
                "secret {name} does not exist"
            );
            let out = json!({ "name": name, "repo": repo, "removed": true });
            emit_output(global, &out, |_| println!("removed {name}"))?;
        }
        SecretCommand::RotateKey => {
            let rotated = crate::server::secrets::rotate_all_secrets(state).await?;
            let out = json!({ "rotated": rotated });
            emit_output(global, &out, |_| println!("rotated {rotated} secret(s)"))?;
        }
    }
    Ok(0)
}
