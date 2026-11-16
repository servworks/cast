use std::{collections::BTreeMap, path::PathBuf, process::ExitCode, time::Duration};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use muros_server::{
    config::Config,
    database::{self, entities::token},
};
use muros_token::{Access, Permissions};
use sea_orm::{ActiveModelTrait, Set};

#[derive(Parser)]
#[command(version, about = "Administer a muros server")]
struct Args {
    #[arg(short = 'f', long, default_value = "/etc/murosd.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    CheckBuilders,
    CheckRecipes {
        #[arg(default_value = ".")]
        worktree: PathBuf,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long, default_value = "main")]
        default_branch: String,
    },
    ImportState {
        state_dir: PathBuf,
        #[arg(
            long,
            help = "Validate and print the source snapshot without opening the target database"
        )]
        dry_run: bool,
    },
    #[command(about = "Issue a revocable token for an integration such as muros-forge")]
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
}

#[derive(Subcommand)]
enum IntegrationCommand {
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
enum PinCommand {
    List,
    Release { name: String },
    Transfer { name: String, repo: String },
}

#[derive(Subcommand)]
enum DbCommand {
    Migrate,
}

fn main() -> ExitCode {
    if let Some(result) = muros_server::recipes::worker_entry() {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error:#}");
                ExitCode::from(2)
            }
        };
    }
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(run()),
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> ExitCode {
    let args = Args::parse();
    let result = tokio::select! {
        result = execute(args) => result,
        signal = tokio::signal::ctrl_c() => signal.context("handling interrupt").map(|()| 130),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(2)
        }
    }
}

async fn execute(args: Args) -> Result<u8> {
    if let Command::CheckRecipes {
        worktree,
        branch,
        default_branch,
    } = &args.command
    {
        let report =
            muros_server::recipes::check(worktree.clone(), branch.clone(), default_branch.clone())
                .await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(if report.error.is_some() { 2 } else { 0 });
    }
    if let Command::ImportState { state_dir, dry_run } = &args.command {
        let snapshot = muros_server::import_state::Snapshot::load(state_dir)?;
        if *dry_run {
            println!("{}", serde_json::to_string_pretty(&snapshot)?);
            return Ok(0);
        }
        let config = Config::load(&args.config)?;
        tokio::fs::create_dir_all(&config.state.path).await?;
        let db = database::connect(&config.database.url).await?;
        let report = snapshot.apply(&db).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        eprintln!(
            "Repositories are staged disabled. Start/restart murosd to reconcile builders; review credentials and host keys before enabling repositories."
        );
        return Ok(0);
    }
    let mut config = Config::load(&args.config)?;
    if let Command::Gc { dry_run } = args.command {
        let state = muros_server::AppState::connect(config).await?;
        let report = muros_server::retention::collect(&state, dry_run).await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(0);
    }
    if matches!(args.command, Command::CheckBuilders) {
        let credentials = tempfile::tempdir()?;
        config.build.ssh_key_runtime_dir = credentials.path().join("ssh");
        let state = muros_server::AppState::connect(config).await?;
        let results = muros_server::builders::check_all(&state).await?;
        let failed = results.iter().any(|result| result["reachable"] != true);
        println!("{}", serde_json::to_string_pretty(&results)?);
        return Ok(u8::from(failed));
    }
    tokio::fs::create_dir_all(&config.state.path).await?;
    let db = database::connect(&config.database.url).await?;
    let command = match args.command {
        Command::Integration {
            command:
                IntegrationCommand::Add {
                    name,
                    repos,
                    scope,
                    validity,
                },
        } => {
            for scope in &scope {
                anyhow::ensure!(
                    matches!(scope.as_str(), "trigger" | "feed"),
                    "integration scopes are trigger and feed"
                );
            }
            let granted = |wanted: &str| {
                if scope.iter().any(|scope| scope == wanted) {
                    repos.clone()
                } else {
                    Vec::new()
                }
            };
            Command::MakeToken {
                sub: format!("integration:{name}"),
                validity,
                read: granted("feed"),
                control: granted("trigger"),
                admin: Vec::new(),
                name: Some(format!("integration {name}")),
            }
        }
        command => command,
    };
    match command {
        Command::Integration { .. } => unreachable!(),
        Command::CheckBuilders
        | Command::CheckRecipes { .. }
        | Command::ImportState { .. }
        | Command::Gc { .. } => {
            unreachable!()
        }
        Command::Db {
            command: DbCommand::Migrate,
        } => println!("database is up to date"),
        Command::Pin { command } => return pin(&db, command).await,
        Command::MakeToken {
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
            let key = config
                .token_key()?
                .context("token.hs256-secret-file is required")?;
            let (encoded, claims) = key.issue(sub.clone(), validity, Access { repos })?;
            token::ActiveModel {
                id: Set(claims.jti),
                name: Set(name.unwrap_or_else(|| sub.clone())),
                subject: Set(sub),
                scopes: Set(serde_json::to_value(&claims.access)?),
                expiry: Set(i64::try_from(claims.exp)?),
                issued_by: Set("murosadm".into()),
                revoked: Set(false),
            }
            .insert(&db)
            .await?;
            println!("{encoded}");
        }
    }
    Ok(0)
}

async fn pin(db: &sea_orm::DatabaseConnection, command: PinCommand) -> Result<u8> {
    use muros_server::database::entities::{pin_owner, repo};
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
