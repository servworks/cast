use std::{path::PathBuf, process::ExitCode};

use clap::Parser;

#[derive(Parser)]
pub struct StepArgs {
    #[arg(long)]
    pub stdio: bool,
    #[arg(long)]
    pub probe: bool,
    #[arg(long, default_value = "/var/tmp/muros-workspace")]
    pub workspace: PathBuf,
}

pub fn run(args: StepArgs) -> ExitCode {
    if args.probe {
        return probe();
    }
    if !args.stdio {
        eprintln!("usage: muros step --stdio [--workspace DIR] | --probe");
        return ExitCode::from(2);
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("muros step: {error}");
            return ExitCode::from(2);
        }
    };
    let served = runtime.block_on(async {
        tokio::fs::create_dir_all(&args.workspace).await?;
        crate::server::core::step::serve(
            tokio::io::stdin(),
            tokio::io::stdout(),
            &args.workspace,
            std::path::Path::new("/nix/store"),
        )
        .await
    });
    runtime.shutdown_background();
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("muros step: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn probe() -> ExitCode {
    let uid = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|ids| ids.split_whitespace().next())
                .and_then(|uid| uid.parse::<u32>().ok())
        });
    let report = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "system": crate::server::core::recipes::native_system(),
        "uid": uid,
        "cache": std::env::var_os("CACHE_DIRECTORY").is_some(),
    });
    println!("{report}");
    ExitCode::SUCCESS
}
