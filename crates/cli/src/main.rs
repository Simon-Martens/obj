//! Binary entry point for the `obj` CLI and TUI.

use std::io;
use std::process::ExitCode as ProcessExit;

use clap::Parser;
use obj_cli::args::Arguments;
use obj_cli::{ExitCode, run_cli};

fn main() -> ProcessExit {
    let args = Arguments::parse();
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("obj: failed to determine current directory: {err}");
            return ProcessExit::from(ExitCode::Arguments as u8);
        }
    };

    if args.tui {
        eprintln!("obj: --tui is being implemented in Milestone 3");
        return ProcessExit::from(ExitCode::Operation as u8);
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("obj: failed to start runtime: {err}");
            return ProcessExit::from(ExitCode::Operation as u8);
        }
    };

    let code = rt.block_on(async {
        tokio::select! {
            code = run_cli(&args, &cwd, io::stdout().lock()) => code,
            _ = tokio::signal::ctrl_c() => ExitCode::Cancelled,
        }
    });
    ProcessExit::from(code as u8)
}
