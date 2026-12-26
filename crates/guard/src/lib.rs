mod shell;
mod worker;

pub use worker::{Guard, Workers};

#[cfg(test)]
mod tests;

use permissions::{FileAccess, Grant, Grants, Policy, ShellAccess, Verdict};
use rig_basics::approval::ApprovalSystems;
use rig_harness::{prelude::*, rig_ecs::session_log::Reset};
use serde::{Deserialize, Serialize};
use std::{
    fs::Permissions,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Resource, Clone)]
pub struct GuardPlugin(Arc<State>);

struct State {
    policy: Policy,
    grants: Mutex<Grants>,
    keys: Vec<String>,
    unavailable: Option<String>,
    temp: tempfile::TempDir,
}

impl State {
    fn grants(&self) -> MutexGuard<'_, Grants> {
        self.grants.lock().unwrap()
    }
}

impl GuardPlugin {
    pub fn new(policy: Policy, keys: Vec<String>) -> Result<Self, String> {
        let root = std::env::temp_dir()
            .canonicalize()
            .map_err(|error| error.to_string())?;
        let temp = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .rand_bytes(24)
            .tempdir_in(root)
            .map_err(|error| error.to_string())?;
        Ok(Self(Arc::new(State {
            policy,
            grants: Mutex::default(),
            keys,
            unavailable: sandbox::available().err(),
            temp,
        })))
    }
}

impl Plugin for GuardPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(self.clone())
            .register_type::<SavedGrants>()
            .keeps_saved::<SavedGrants>()
            .add_observer(restore)
            .init_resource::<SavedGrants>()
            .add_command(
                "permissions",
                "List session grants or revoke one with /permissions remove <n>",
                permissions,
            )
            .add_systems(
                AgentPass,
                (answered, release, gate)
                    .chain()
                    .in_set(Stage::Gate)
                    .after(CommandSystems)
                    .before(ApprovalSystems)
                    .before(AskSystems),
            );
        worker::install(app);
        shell::extend(app.world_mut());
    }
}

#[derive(Resource, Reflect, Default, Clone, Serialize, Deserialize)]
#[reflect(opaque, Resource, Saved(Reset), Default, Clone, Serialize, Deserialize)]
struct SavedGrants(Vec<Grant>);

fn restore(_: On<Insert<SavedGrants>>, saved: Res<SavedGrants>, guard: Res<GuardPlugin>) {
    let mut grants = Grants::default();
    for grant in &saved.0 {
        grants.add(grant.clone());
    }

    *guard.0.grants() = grants;
}

fn permissions(
    In(args): In<CommandArgs>,
    guard: Res<GuardPlugin>,
    mut saved: ResMut<SavedGrants>,
    mut notices: MessageWriter<Notice>,
) {
    let mut grants = guard.0.grants();
    let text = match args.args.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => {
            let lines: Vec<_> = grants
                .iter()
                .enumerate()
                .map(|(i, grant)| format!("{}. {}", i + 1, grant.scopes().join(", ")))
                .collect();
            if lines.is_empty() {
                "No session grants.".into()
            } else {
                lines.join("\n")
            }
        }
        ["remove", number] => match number
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| grants.remove(i))
        {
            Some(grant) => {
                saved.0 = grants.iter().cloned().collect();
                format!("Removed {}", grant.scopes().join(", "))
            }
            None => "No such session grant.".into(),
        },
        _ => "Usage: /permissions [remove <n>]".into(),
    };
    notices.write(Notice::info(args.agent, text));
}

#[derive(PartialEq, Clone)]
enum Target {
    File(PathBuf, FileAccess),
    Host(String),
    Command {
        text: String,
        cwd: Option<String>,
        access: ShellAccess,
    },
}

impl Target {
    fn describe(&self, state: &State) -> String {
        match self {
            Self::Host(host) => format!("Connect to {host}"),
            Self::File(path, access) => format!("{access:?} {}", path.display()),
            Self::Command { text, cwd, access } => {
                let mut body = text.clone();
                if let Some(cwd) = cwd {
                    body.push_str(&format!("\nDirectory: {cwd}"));
                }

                if let Some(reason) = &state.unavailable {
                    body.push_str(&format!("\nSandbox unavailable: {reason}"));
                }

                match access {
                    ShellAccess::Sandboxed => {}
                    ShellAccess::Network => body.push_str("\nThis command may use the network."),
                    ShellAccess::Full => body.push_str("\nThis command runs OUTSIDE the sandbox: it can read and change every file of yours, including saved API keys, and use the network."),
                }

                body
            }
        }
    }

    fn judge(&self, policy: &Policy, grants: &Grants) -> Verdict {
        match self {
            Self::Host(host) => policy.host(grants, host),
            Self::File(path, access) => policy.file(grants, *access, path),
            Self::Command { text, access, .. } => policy.command(grants, text, *access),
        }
    }
}

#[derive(Component)]
struct Once(Vec<Target>);

#[derive(Component)]
struct Pending {
    targets: Vec<Target>,
    grants: Vec<Grant>,
}

type AnsweredQuestion<'a> = (
    Entity,
    &'a Pending,
    &'a Outcome,
    &'a HoldOf,
    Option<&'a worker::Waiting>,
);

fn answered(
    asks: Query<AnsweredQuestion, Added<Outcome>>,
    mut effects: Query<(&mut Decision, Option<&mut Once>), Without<Ask>>,
    guard: Res<GuardPlugin>,
    mut saved: ResMut<SavedGrants>,
    mut commands: Commands,
) {
    for (ask, pending, outcome, &HoldOf(effect), waiting) in &asks {
        commands.entity(ask).remove::<HoldOf>();
        let mut effect_state = if waiting.is_some() {
            None
        } else {
            effects.get_mut(effect).ok()
        };
        if waiting.is_none() && effect_state.is_none() {
            continue;
        }

        let answer = Answer::of(outcome);
        if waiting.is_some() && answer.is_none() {
            commands.entity(ask).remove::<worker::Waiting>();

            continue;
        }

        let result = match answer {
            Some(answer) if answer.is("allow") => {
                if let Some((_, once)) = effect_state.take() {
                    if let Some(mut once) = once {
                        once.0.extend_from_slice(&pending.targets);
                    } else {
                        commands
                            .entity(effect)
                            .insert(Once(pending.targets.clone()));
                    }
                }

                Ok(())
            }
            Some(answer) if answer.is("session") => {
                let mut grants = guard.0.grants();
                for grant in &pending.grants {
                    grants.add(grant.clone());
                }

                saved.0 = grants.iter().cloned().collect();
                Ok(())
            }
            answer => {
                let note = answer.and_then(|answer| answer.text);
                let why = match note.as_deref().map(str::trim) {
                    Some(reason) if !reason.is_empty() => format!("The user denied this: {reason}"),
                    _ => "The user denied this.".to_owned(),
                };
                Err(why)
            }
        };
        if let Some(waiting) = waiting {
            waiting.0.send(result).ok();
        } else if let (Some((mut decision, _)), Err(why)) = (effect_state, result) {
            decision.decide(Decider::Person, Outcome::refused(why));
        }
    }
}

type OpenQuestion = (With<HoldOf>, Without<Outcome>);

fn release(
    mut asks: Query<(Entity, &Pending, &mut Decision, Option<&worker::Waiting>), OpenQuestion>,
    guard: Res<GuardPlugin>,
    saved: Res<SavedGrants>,
    mut commands: Commands,
) {
    if !saved.is_changed() {
        return;
    }

    let state = &guard.0;
    let grants = state.grants();
    for (ask, pending, mut decision, waiting) in &mut asks {
        if pending
            .targets
            .iter()
            .all(|target| target.judge(&state.policy, &grants) == Verdict::Allow)
            && decision.decide(
                Decider::plugin("guard"),
                Answer::choice("session").outcome(),
            )
        {
            if let Some(waiting) = waiting {
                waiting.0.send(Ok(())).ok();
            }

            commands.entity(ask).remove::<HoldOf>();
        }
    }
}

fn targets(
    request: &ToolRequest,
    footprint: Option<&Footprint>,
    state: &State,
) -> Result<Vec<Target>, String> {
    let function = &request.call.function;
    if function.name == "shell" {
        let (args, access) = shell::parse(&function.arguments, state)?;

        return Ok(vec![Target::Command {
            text: shell::judged(&args, access),
            cwd: args.cwd,
            access,
        }]);
    }

    let access = if function.name == "read" {
        FileAccess::Read
    } else {
        FileAccess::Write
    };
    let paths = match footprint.map(|f| &f.0) {
        Some(Touches::Reads(Scope::Paths(paths)) | Touches::Writes(Scope::Paths(paths)))
            if !paths.is_empty() =>
        {
            paths
        }
        _ => return Err("No concrete paths in the tool footprint".into()),
    };
    paths
        .iter()
        .map(|path| {
            let path = permissions::resolve(&state.policy.locations().project.join(path))
                .map_err(|error| error.to_string())?;
            if path.to_str().is_none() {
                return Err(format!("{} is not UTF-8", path.display()));
            }

            Ok(Target::File(path, access))
        })
        .collect()
}

type Call<'a> = (
    Entity,
    &'a ToolRequest,
    Option<&'a ForAgent>,
    Option<&'a Footprint>,
    Option<&'a Once>,
    Option<&'a CallPlace>,
    &'a mut Decision,
);

fn gate(
    mut calls: Query<Call, ReadyToStart>,
    guard: Res<GuardPlugin>,
    answerers: Answerers,
    processes: Res<Processes>,
    output: Res<ShellOutput>,
    mut commands: Commands,
) {
    let state = &guard.0;
    'calls: for (entity, request, agent, footprint, once, place, mut decision) in &mut calls {
        let name = request.call.function.name.as_str();
        if decision.is_decided() || !matches!(name, "read" | "edit" | "write" | "shell") {
            continue;
        }

        let targets = match targets(request, footprint, state) {
            Ok(targets) => targets,
            Err(reason) => {
                let outcome = if name == "shell" {
                    Outcome(Err(ToolExecutionError::invalid_args(reason).into()))
                } else {
                    Outcome::refused(reason)
                };
                decision.decide(Decider::plugin("guard"), outcome);

                continue;
            }
        };
        let mut pending = Pending {
            targets: Vec::new(),
            grants: Vec::new(),
        };
        let grants = state.grants();
        for target in &targets {
            match target.judge(&state.policy, &grants) {
                Verdict::Deny(reason) => {
                    decision.decide(
                        Decider::plugin("guard"),
                        Outcome::refused(format!("A permission rule refused `{name}`: {reason}")),
                    );

                    continue 'calls;
                }
                Verdict::Ask(request) if !once.is_some_and(|once| once.0.contains(target)) => {
                    pending.targets.push(target.clone());
                    pending.grants.push(request.grant);
                }
                _ => {}
            }
        }

        if pending.targets.is_empty() {
            if let [Target::Command { text, access, .. }] = targets.as_slice() {
                let Some(place) = place else {
                    decision.decide(
                        Decider::plugin("guard"),
                        Outcome::refused("Missing shell call place"),
                    );

                    continue;
                };
                commands.entity(entity).insert(shell::handler(
                    place.clone(),
                    &processes,
                    &output,
                    state.clone(),
                    text.clone(),
                    *access,
                ));
            }

            continue;
        }

        let agent = agent.map(|a| a.0);
        let ask = match pending.question(name, state, agent, &answerers) {
            Ok(ask) => ask,
            Err(reason) => {
                decision.decide(Decider::plugin("guard"), Outcome::refused(reason));

                continue;
            }
        };
        let mut question = commands.spawn((ask, pending, HoldOf(entity)));
        if let Some(agent) = agent {
            question.insert(ForAgent(agent));
        }
    }
}

impl Pending {
    fn question(
        &self,
        name: &str,
        state: &State,
        agent: Option<Entity>,
        answerers: &Answerers,
    ) -> Result<Ask, String> {
        let body = self
            .targets
            .iter()
            .map(|target| target.describe(state))
            .collect::<Vec<_>>()
            .join("\n");
        if !answerers.can_answer(agent) {
            return Err(format!("Needs permission and nobody can answer: {body}"));
        }

        let scopes = self
            .grants
            .iter()
            .flat_map(Grant::scopes)
            .collect::<Vec<_>>()
            .join(", ");
        let ask = Ask::new(format!("Allow `{name}`?"))
            .body(format!("{body}\nType a reason to deny it with."))
            .choice("deny", "Deny")
            .choice("allow", "Allow once")
            .choice("session", format!("Allow for this session: {scopes}"))
            .free_text();
        Ok(ask)
    }
}
