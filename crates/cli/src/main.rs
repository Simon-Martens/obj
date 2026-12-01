//! Binary entry point for the `obj` CLI and TUI.

use std::io;
use std::process::ExitCode as ProcessExit;

use clap::Parser;
use obj_cli::args::Arguments;
#[cfg(feature = "tui")]
use obj_cli::config::WorkspaceConfig;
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

    if args.tui {
        return run_tui_mode(&args, &cwd, &rt);
    }

    let code = rt.block_on(async {
        tokio::select! {
            code = run_cli(&args, &cwd, io::stdout().lock()) => code,
            _ = tokio::signal::ctrl_c() => ExitCode::Cancelled,
        }
    });
    ProcessExit::from(code as u8)
}

#[cfg(feature = "tui")]
fn run_tui_mode(
    args: &Arguments,
    cwd: &std::path::Path,
    rt: &tokio::runtime::Runtime,
) -> ProcessExit {
    let config = match WorkspaceConfig::resolve(args, cwd) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("obj: {err}");
            return ProcessExit::from(ExitCode::Arguments as u8);
        }
    };
    match obj_cli::tui::run_tui(config, args, rt) {
        Ok(()) => ProcessExit::from(ExitCode::Success as u8),
        Err(err) => {
            eprintln!("obj: {err}");
            ProcessExit::from(ExitCode::Operation as u8)
        }
    }
}

#[cfg(not(feature = "tui"))]
fn run_tui_mode(
    _args: &Arguments,
    _cwd: &std::path::Path,
    _rt: &tokio::runtime::Runtime,
) -> ProcessExit {
    eprintln!("obj: built without the `tui` feature");
    ProcessExit::from(ExitCode::Arguments as u8)
}
