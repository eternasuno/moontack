use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{self, Command};

#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
mod platform;

pub use platform::available;

type Error = Box<dyn std::error::Error>;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub deny: Vec<PathBuf>,
    pub read_only: Vec<PathBuf>,
    pub network: bool,
}

fn validate(policy: &Policy) -> Result<(), String> {
    for path in policy
        .read
        .iter()
        .chain(&policy.write)
        .chain(&policy.deny)
        .chain(&policy.read_only)
    {
        if !path.is_absolute()
            || path.as_os_str().as_bytes().contains(&0)
            || path.components().any(|c| c == Component::ParentDir)
            || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
        {
            return Err("sandbox paths must be resolved and absolute".into());
        }
    }

    Ok(())
}

pub fn wrapper(exe: &Path, policy: &Policy) -> Result<Vec<OsString>, String> {
    validate(policy)?;
    let json = serde_json::to_string(policy).map_err(|e| e.to_string())?;

    Ok(vec![
        exe.into(),
        "__sandbox".into(),
        json.into(),
        "--".into(),
    ])
}

/// Called immediately on startup with the arguments following `__sandbox`.
pub fn run(args: impl IntoIterator<Item = OsString>) -> ! {
    let error = execute(args.into_iter()).unwrap_err();
    eprintln!("sandbox: {error}");
    process::exit(125)
}

fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let json = args.next().ok_or("missing policy")?;
    let policy: Policy = serde_json::from_slice(json.as_bytes())?;
    validate(&policy)?;

    if args.next().as_deref() != Some(OsStr::new("--")) {
        return Err("missing --".into());
    }

    let program = args.next().ok_or("missing program")?;
    if program.is_empty() || program.as_bytes().starts_with(b"-") {
        return Err("invalid sandbox program".into());
    }

    let mut command: Command = platform::prepare(&policy, &program)?;
    command.args(args);

    for (key, _) in env::vars_os() {
        let name = key.as_bytes();
        if matches!(name, b"ENV" | b"BASH_ENV")
            || name.starts_with(b"DYLD_")
            || name.starts_with(b"LD_")
        {
            command.env_remove(key);
        }
    }

    Err(command.exec().into())
}
