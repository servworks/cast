use std::{path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut workspace = PathBuf::from("/var/tmp/muros-workspace");
    let mut stdio = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stdio" => stdio = true,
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
    eprintln!("usage: muros-step --stdio [--workspace DIR]");
    ExitCode::from(2)
}
