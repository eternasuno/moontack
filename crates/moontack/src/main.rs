mod agent;
mod agents_md;
mod auth;
mod launcher;
mod paths;
mod session;
mod signals;

use rig_harness::harness_protocol::RunDir;
use std::{
    error::Error,
    process::{ExitCode, Termination},
};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("__sandbox")) {
        sandbox::run(args);
    }

    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("moontack: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, Box<dyn Error>> {
    if RunDir::from_env().is_some() {
        return Ok(agent::run(paths::config()?).report());
    }

    launcher::run()
}
