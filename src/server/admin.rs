use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use clap::Subcommand;
use sea_orm::{ActiveModelTrait, Set};

use crate::server::{
    AppState,
    config::Config,
    database::{self, entities::token},
    token::{Access, Permissions},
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
    MakeToken {
        #[arg(long)]
        sub: String,
        #[arg(long, default_value = "1y", value_parser = humantime::parse_duration)]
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
pub enum SecretCommand {
    Set {
        name: String,
        #[arg(long, help = "OWNER/NAME; without it the secret is global")]
        repo: Option<String>,
        #[arg(long = "ref", help = "Branch or tag pattern that may use the secret")]
        refs: Vec<String>,
    },
    List {
        #[arg(long)]
        repo: Option<String>,
    },
    Rm {
        name: String,
        #[arg(long)]
        repo: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum IntegrationCommand {
    Add {
        name: String,
        #[arg(long, required = true, num_args = 1.., help = "Repository patterns such as team/*")]
        repos: Vec<String>,
        #[arg(long, value_delimiter = ',', default_value = "trigger,feed")]
        scope: Vec<String>,
        #[arg(long, default_value = "1y", value_parser = humantime::parse_duration)]
        validity: Duration,
    },
}

#[derive(Subcommand)]
pub enum PinCommand {
    List,
    Release { name: String },
    Transfer { name: String, repo: String },
}

#[derive(Subcommand)]
pub enum DbCommand {
    Migrate,
}

pub async fn execute(config_path: PathBuf, command: AdminCommand) -> Result<u8> {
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
        return secret(&state, command).await;
    }
    if let AdminCommand::Gc { dry_run } = command {
        let state = AppState::connect(config).await?;
        let report = crate::server::retention::collect(&state, dry_run).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }
    if matches!(command, AdminCommand::CheckBuilders) {
        let credentials = tempfile::tempdir()?;
        config.build.ssh_key_runtime_dir = credentials.path().join("ssh");
        let state = AppState::connect(config).await?;
        let results = crate::server::builders::check_all(&state).await?;
        let failed = results.iter().any(|result| result["reachable"] != true);
        println!("{}", serde_json::to_string_pretty(&results)?);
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
            let name = format!("integration {name}");
            println!("{}", issue(&config, &db, sub, name, validity, repos).await?);
        }
        AdminCommand::CheckBuilders
        | AdminCommand::CheckRecipes { .. }
        | AdminCommand::ImportState { .. }
        | AdminCommand::Secret { .. }
        | AdminCommand::Gc { .. } => {
            unreachable!()
        }
        AdminCommand::Db {
            command: DbCommand::Migrate,
        } => println!("database is up to date"),
        AdminCommand::Pin { command } => return pin(&db, command).await,
        AdminCommand::MakeToken {
            sub,
            validity,
            read,
            control,
            admin,
            name,
        } => {
            let mut repos = BTreeMap::<String, Permissions>::new();
            for pattern in read {
                repos.entry(pattern).or_default().read = true;
            }
            for pattern in control {
                repos.entry(pattern).or_default().control = true;
            }
            for pattern in admin {
                repos.entry(pattern).or_default().admin = true;
            }
            let name = name.unwrap_or_else(|| sub.clone());
            println!("{}", issue(&config, &db, sub, name, validity, repos).await?);
        }
    }
    Ok(0)
}

/// Signs a token and records it so it can be listed and revoked.
async fn issue(
    config: &Config,
    db: &sea_orm::DatabaseConnection,
    sub: String,
    name: String,
    validity: Duration,
    repos: BTreeMap<String, Permissions>,
) -> Result<String> {
    let key = config
        .token_key()?
        .context("token.hs256-secret-file is required")?;
    let (encoded, claims) = key.issue(sub.clone(), validity, Access { repos })?;
    token::ActiveModel {
        id: Set(claims.jti),
        name: Set(name),
        subject: Set(sub),
        scopes: Set(serde_json::to_value(&claims.access)?),
        expiry: Set(i64::try_from(claims.exp)?),
        issued_by: Set("cast admin".into()),
        revoked: Set(false),
    }
    .insert(db)
    .await?;
    Ok(encoded)
}

async fn pin(db: &sea_orm::DatabaseConnection, command: PinCommand) -> Result<u8> {
    use crate::server::database::entities::{pin_owner, repo};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
    match command {
        PinCommand::List => {
            let repos = repo::Entity::find().all(db).await?;
            for owner in pin_owner::Entity::find().all(db).await? {
                let holder = repos
                    .iter()
                    .find(|repo| repo.id == owner.repo_id)
                    .map_or(owner.repo_id.clone(), |repo| {
                        format!("{}/{}", repo.owner, repo.name)
                    });
                println!("{}\t{}\t{holder}", owner.name, owner.endpoint);
            }
        }
        PinCommand::Release { name } => {
            let deleted = pin_owner::Entity::delete_many()
                .filter(pin_owner::Column::Name.eq(&name))
                .exec(db)
                .await?;
            anyhow::ensure!(deleted.rows_affected > 0, "pin {name} has no owner");
            println!("released {name}");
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
            println!("transferred {name} to {owner}/{project}");
        }
    }
    Ok(0)
}

async fn secret(state: &crate::server::AppState, command: SecretCommand) -> Result<u8> {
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
            let repo = repository(repo).await?;
            let mut value = Vec::new();
            std::io::stdin()
                .take(64 * 1024 + 1)
                .read_to_end(&mut value)?;
            if value.ends_with(b"\n") {
                value.pop();
            }
            crate::server::secrets::set(state, repo.as_ref(), &name, &value, refs).await?;
            println!("set {name}");
        }
        SecretCommand::List { repo } => {
            let repo = repository(repo).await?;
            for secret in crate::server::secrets::list(state, repo.as_ref()).await? {
                println!(
                    "{}\t{}\t{}",
                    secret.name,
                    secret.scope,
                    secret.refs.join(",")
                );
            }
        }
        SecretCommand::Rm { name, repo } => {
            let repo = repository(repo).await?;
            anyhow::ensure!(
                crate::server::secrets::delete(state, repo.as_ref(), &name).await?,
                "secret {name} does not exist"
            );
            println!("removed {name}");
        }
    }
    Ok(0)
}
