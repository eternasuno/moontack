use super::*;
use rig_harness::{
    rig_core::{effect::EffectId, tool::CancelToken},
    rig_tools::process::Launcher,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Resource, Clone)]
pub struct Workers {
    state: Arc<State>,
    requests: mpsc::Sender<Request>,
    wake: Wake,
}

#[derive(Resource)]
struct Inbox(Mutex<mpsc::Receiver<Request>>);

#[derive(Clone)]
enum Caller {
    Tool(EffectId),
    Command(Entity, Entity),
}

#[derive(Clone)]
pub struct Guard {
    workers: Workers,
    caller: Caller,
    name: String,
    token: Option<Arc<CancelToken>>,
    closed: Arc<AtomicBool>,
    refused: Arc<Mutex<Vec<(Target, String)>>>,
}

struct Request {
    caller: Caller,
    name: String,
    target: Target,
    reply: Waiting,
}

#[derive(Component)]
pub(super) struct Waiting(pub mpsc::Sender<Result<(), String>>);

#[derive(Component)]
struct WaitingFor(Entity);

pub(super) fn install(app: &mut App) {
    let (requests, inbox) = mpsc::channel();
    let workers = Workers {
        state: app.world().resource::<GuardPlugin>().0.clone(),
        requests,
        wake: app.world().resource::<Wake>().clone(),
    };
    app.insert_resource(workers)
        .insert_resource(Inbox(Mutex::new(inbox)))
        .add_systems(Update, receive.before(AgentLoop))
        .add_systems(Update, cleanup.after(AgentLoop));
}

impl Workers {
    pub fn tool(&self, id: EffectId, name: String, token: Option<Arc<CancelToken>>) -> Guard {
        Guard {
            workers: self.clone(),
            caller: Caller::Tool(id),
            name,
            token,
            closed: Arc::default(),
            refused: Arc::default(),
        }
    }

    pub fn command(&self, task: Entity, agent: Entity, name: String) -> Guard {
        Guard {
            workers: self.clone(),
            caller: Caller::Command(task, agent),
            name,
            token: None,
            closed: Arc::default(),
            refused: Arc::default(),
        }
    }
}

impl Guard {
    pub fn stopped(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
            || self
                .token
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
    }

    fn active(&self) -> Result<(), String> {
        if self.stopped() {
            return Err("Lua was interrupted".into());
        }

        Ok(())
    }

    fn check(&self, target: Target, deadline: &std::cell::Cell<Instant>) -> Result<(), String> {
        self.active()?;
        let state = &self.workers.state;
        match target.judge(&state.policy, &state.grants()) {
            Verdict::Allow => return Ok(()),
            Verdict::Deny(reason) => {
                return Err(format!(
                    "A permission rule refused `{}`: {reason}",
                    self.name
                ));
            }
            Verdict::Ask(_) => {}
        }

        let refused = self
            .refused
            .lock()
            .unwrap()
            .iter()
            .find_map(|(old, why)| (*old == target).then(|| why.clone()));
        if let Some(why) = refused {
            return Err(why);
        }

        let (reply, answer) = mpsc::channel();
        let start = Instant::now();
        self.workers
            .requests
            .send(Request {
                caller: self.caller.clone(),
                name: self.name.clone(),
                target: target.clone(),
                reply: Waiting(reply),
            })
            .ok();
        self.workers.wake.wake();
        let result = loop {
            match answer.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.closed.store(true, Ordering::Relaxed);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }

            self.active()?;
        };
        deadline.set(deadline.get() + start.elapsed());
        self.active()?;
        if let Err(why) = &result {
            self.refused.lock().unwrap().push((target, why.clone()));
        }

        result
    }

    pub fn file(
        &self,
        access: FileAccess,
        path: &str,
        deadline: &std::cell::Cell<Instant>,
    ) -> Result<PathBuf, String> {
        let path = permissions::resolve(&self.workers.state.policy.locations().project.join(path))
            .map_err(|e| e.to_string())?;
        if path.to_str().is_none() {
            return Err(format!("{} is not UTF-8", path.display()));
        }

        self.check(Target::File(path.clone(), access), deadline)?;
        if permissions::resolve(&path).map_err(|e| e.to_string())? != path {
            return Err("Path changed after permission check".into());
        }

        Ok(path)
    }

    pub fn command(
        &self,
        text: &str,
        access: ShellAccess,
        launcher: Launcher,
        deadline: &std::cell::Cell<Instant>,
    ) -> Result<Launcher, String> {
        let state = &self.workers.state;
        let access = if state.unavailable.is_some() {
            ShellAccess::Full
        } else {
            access
        };
        self.check(
            Target::Command {
                text: text.into(),
                cwd: None,
                access,
            },
            deadline,
        )?;
        shell::launcher(
            state,
            access,
            launcher.in_dir(&state.policy.locations().project),
        )
    }

    pub fn host(&self, host: &str, deadline: &std::cell::Cell<Instant>) -> Result<bool, String> {
        self.check(Target::Host(host.trim_end_matches('.').into()), deadline)?;
        Ok(self.workers.state.policy.explicitly_allows_host(host))
    }
}

type Unprocessed = (With<Waiting>, With<HoldOf>, With<Outcome>);

fn cleanup(
    calls: Query<(Entity, &WaitingFor)>,
    questions: Query<(&ForAgent, &Ask), OpenQuestion>,
    pending: Query<(), With<Waiting>>,
    unprocessed: Query<(), Unprocessed>,
    answerers: Answerers,
    mut commands: Commands,
) {
    for (call, waiting) in &calls {
        if unprocessed.contains(waiting.0) {
            continue;
        }

        if let Ok((agent, _)) = questions.get(waiting.0) {
            if answerers.can_answer(Some(agent.0)) {
                continue;
            }

            commands.entity(waiting.0).despawn();
        } else if pending.contains(waiting.0) {
            commands.entity(waiting.0).remove::<(Waiting, HoldOf)>();
        }

        commands.entity(call).remove::<(Foreground, WaitingFor)>();
    }
}

fn receive(
    inbox: Res<Inbox>,
    guard: Res<GuardPlugin>,
    answerers: Answerers,
    calls: Query<(Entity, &Effect, &ForAgent), Without<Outcome>>,
    entities: Query<()>,
    mut commands: Commands,
) {
    let state = &guard.0;
    for Request {
        caller,
        name,
        target,
        reply,
    } in inbox.0.lock().unwrap().try_iter()
    {
        let (call, agent) = match caller {
            Caller::Tool(id) => {
                let Some((call, _, agent)) = calls.iter().find(|(_, effect, _)| effect.id() == id)
                else {
                    continue;
                };
                (call, agent.0)
            }
            Caller::Command(task, agent) if entities.contains(task) && entities.contains(agent) => {
                (task, agent)
            }
            Caller::Command(..) => continue,
        };
        let grant = match target.judge(&state.policy, &state.grants()) {
            Verdict::Allow => {
                reply.0.send(Ok(())).ok();

                continue;
            }
            Verdict::Deny(reason) => {
                reply.0.send(Err(reason)).ok();

                continue;
            }
            Verdict::Ask(request) => request.grant,
        };
        let pending = Pending {
            targets: vec![target],
            grants: vec![grant],
        };
        match pending.question(&name, state, Some(agent), &answerers) {
            Ok(ask) => {
                let question = commands
                    .spawn((ask, pending, reply, ForAgent(agent), HoldOf(call)))
                    .id();
                commands
                    .entity(call)
                    .insert((Foreground, WaitingFor(question)));
            }
            Err(reason) => {
                reply.0.send(Err(reason)).ok();
            }
        }
    }
}
