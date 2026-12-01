//! `armerald`: command-line frontend of the static recompiler.
//!
//! Every subcommand is a thin wrapper around a library crate so that the same logic is
//! reachable from tests, from `emerald-gen`'s build script and from other tools.

#![forbid(unsafe_code)]

mod cli;
mod commands;

use std::process::ExitCode;

use clap::Parser as _;

use crate::cli::{Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(cli.verbose);

    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // `{:#}` prints the whole context chain on one line.
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: &Cli) -> anyhow::Result<()> {
    match &cli.command {
        Command::RomInfo { rom, json } => commands::rom_info::run(rom, *json),
        Command::Disasm {
            rom,
            mode,
            addr,
            count,
        } => commands::disasm::run(rom, (*mode).into(), *addr, *count),
    }
}

/// Installs the tracing subscriber, honouring `RUST_LOG` when it is set.
fn init_tracing(verbosity: u8) {
    let default_level = match verbosity {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .without_time()
        .init();
}
