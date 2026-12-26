use super::*;
use rig_harness::{
    rig_core::{
        serve::{ErasedHandler, adapters::ToolAdapter},
        tool::ExitStatus,
    },
    rig_ecs::effects::Handler,
    rig_tools::{Shell, ShellArgs, process::Launcher},
};
use serde_json::{Map, Value, json};
use std::{env, path::Path};

pub(super) fn extend(world: &mut World) {
    for mut tool in world.query::<&mut ToolDef>().iter_mut(world) {
        if tool.0.name == "shell" {
            let definition = Arc::make_mut(&mut tool.0);
            definition.parameters["properties"]["access"] =
                json!({"type":"string", "enum":["network", "full"]});
            definition.description.push_str(" Commands run in a sandbox with read and write access only to the project directory and $TMPDIR, without network access. Only when needed, request access \"network\" for networking or \"full\" to run outside the sandbox. The user is asked for permission.");
        }
    }
}

pub(super) fn parse(
    arguments: &Map<String, Value>,
    state: &State,
) -> Result<(ShellArgs, ShellAccess), String> {
    let mut args = arguments.clone();
    let access = match args.remove("access") {
        None => ShellAccess::Sandboxed,
        Some(value) if value == "network" => ShellAccess::Network,
        Some(value) if value == "full" => ShellAccess::Full,
        _ => return Err("Invalid arguments: access must be network or full".into()),
    };
    let mut args: ShellArgs = serde_json::from_value(Value::Object(args))
        .map_err(|e| format!("Invalid arguments: {e}"))?;
    if let Some(cwd) = &mut args.cwd {
        *cwd = directory(cwd, state)?;
    }

    let access = if state.unavailable.is_some() {
        ShellAccess::Full
    } else {
        access
    };
    Ok((args, access))
}

fn directory(cwd: &str, state: &State) -> Result<String, String> {
    let locations = state.policy.locations();
    let path = match Path::new(cwd).strip_prefix("~") {
        Ok(rest) => locations.home.join(rest),
        Err(_) => locations.project.join(cwd),
    };

    permissions::resolve(&path)
        .map_err(|error| format!("Cannot resolve cwd {cwd}: {error}"))?
        .into_os_string()
        .into_string()
        .map_err(|_| format!("cwd {cwd} is not UTF-8"))
}

pub(super) fn judged(args: &ShellArgs, access: ShellAccess) -> String {
    match &args.cwd {
        Some(cwd) if access == ShellAccess::Full => {
            format!("cd '{}' && {}", cwd.replace('\'', r"'\''"), args.command)
        }
        _ => args.command.clone(),
    }
}

pub(super) fn launcher(
    state: &State,
    access: ShellAccess,
    mut launcher: Launcher,
) -> Result<Launcher, String> {
    launcher
        .env
        .retain(|(name, _)| !state.keys.iter().any(|key| name == key.as_str()));
    launcher = launcher
        .without_env(&state.keys)
        .without_env(["ENV", "BASH_ENV"]);
    launcher.prefix.clear();
    if access == ShellAccess::Full {
        return Ok(launcher);
    }

    let policy = &state.policy;
    let locations = policy.locations();
    let temp = state.temp.path();
    let mut rules = sandbox::Policy {
        write: policy.writable().to_vec(),
        read: policy.readable().to_vec(),
        deny: policy.denied().to_vec(),
        read_only: vec![locations.config_dir.clone(), locations.data_dir.clone()],
        network: access == ShellAccess::Network,
    };
    rules.write.push(temp.to_owned());
    rules.deny.push(locations.auth_dir.clone());
    #[cfg(target_os = "macos")]
    {
        let git = permissions::resolve(&locations.project.join(".git"))
            .map_err(|error| error.to_string())?;
        if git.is_file() {
            rules.read_only.push(git);
        } else {
            for name in ["hooks", "config"] {
                rules.read_only.push(
                    permissions::resolve(&git.join(name)).map_err(|error| error.to_string())?,
                );
            }
        }
    }

    let grants = state.grants();
    for grant in grants.iter() {
        if let Grant::File {
            path,
            access,
            exact,
        } = grant
            && !(*exact && path.is_dir())
            && permissions::resolve(path).is_ok_and(|resolved| resolved == *path)
        {
            match access {
                FileAccess::Read => rules.read.push(path.clone()),
                FileAccess::Write => rules.write.push(path.clone()),
            }
        }
    }

    let config = env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| locations.home.join(".config"));
    for path in [locations.home.join(".gitconfig"), config.join("git/config")] {
        if path.try_exists().unwrap_or(true)
            && policy.file(&grants, FileAccess::Read, &path) != Verdict::Allow
        {
            launcher = launcher.with_env("GIT_CONFIG_GLOBAL", "/dev/null");
            break;
        }
    }

    let exe = env::current_exe().map_err(|error| error.to_string())?;
    Ok(launcher
        .wrapped(sandbox::wrapper(&exe, &rules)?)
        .with_env("TMPDIR", temp))
}

struct GuardedShell {
    shell: Shell,
    state: Arc<State>,
    judged: String,
    access: ShellAccess,
}

pub(super) fn handler(
    place: CallPlace,
    processes: &Processes,
    output: &ShellOutput,
    state: Arc<State>,
    judged: String,
    access: ShellAccess,
) -> CallHandler {
    let mut launcher = processes.launcher();
    if place.confine || launcher.cwd.is_none() {
        launcher = launcher.in_dir(place.base);
    }

    let shell = Shell {
        workspace: place.workspace,
        live: place.live,
        filter: place.filter,
        confine: place.confine,
        spill: place.spill,
        launcher,
        cut: output.cut(),
    };
    let tool = GuardedShell {
        shell,
        state,
        judged,
        access,
    };
    CallHandler(Handler(ErasedHandler::new(ToolAdapter::new(tool))))
}

impl Tool for GuardedShell {
    const NAME: &'static str = "shell";
    type Args = Map<String, Value>;
    type Output = String;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        self.shell.description()
    }

    fn parameters(&self) -> Value {
        self.shell.parameters()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<String, ToolExecutionError> {
        let (args, _) = parse(&args, &self.state).map_err(ToolExecutionError::invalid_args)?;
        if judged(&args, self.access) != self.judged {
            return Err(ToolExecutionError::invalid_args(
                "Command changed after permission check",
            ));
        }

        let mut shell = self.shell.clone();
        shell.launcher = launcher(&self.state, self.access, shell.launcher)
            .map_err(ToolExecutionError::other)?;
        let mut text = shell.call(context, args).await?;
        if self.access != ShellAccess::Full
            && matches!(context.result::<ExitStatus>()?, Some(ExitStatus::Exited(code)) if code != 0)
        {
            text.push_str("\nThis command ran in the sandbox. If it failed for lack of network or files outside the project, repeat it with `access` set to \"network\" or \"full\" as needed.");
        }

        Ok(text)
    }
}
