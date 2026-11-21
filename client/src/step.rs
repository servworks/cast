use std::{path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut workspace = PathBuf::from("/var/tmp/muros-workspace");
    let mut stdio = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stdio" => stdio = true,
            "--probe" => return probe(),
            "--workspace" => match args.next() {
                Some(path) => workspace = path.into(),
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    if !stdio {
        return usage();
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("muros-step: {error}");
            return ExitCode::from(2);
        }
    };
    let served = runtime.block_on(async {
        tokio::fs::create_dir_all(&workspace).await?;
        muros::step::serve(
            tokio::io::stdin(),
            tokio::io::stdout(),
            &workspace,
            std::path::Path::new("/nix/store"),
        )
        .await
    });
    runtime.shutdown_background();
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("muros-step: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("usage: muros-step --stdio [--workspace DIR] | --probe");
    ExitCode::from(2)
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
        "system": muros::recipes::native_system(),
        "uid": uid,
        "cache": std::env::var_os("CACHE_DIRECTORY").is_some(),
    });
    println!("{report}");
    ExitCode::SUCCESS
}
