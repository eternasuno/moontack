use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use guard::Guard;
use mlua::{Function, Lua, Table, Value, VmState};

use rig_harness::prelude::{Processes, ProjectRoot};
use rig_harness::rig_core::tool::CancelToken;
use rig_harness::rig_tools::process::Scope;

use crate::{host, options::Options};

#[derive(Clone)]
pub struct VmConfig {
    pub home: PathBuf,
    pub project: ProjectRoot,
    pub processes: Processes,
    pub timeout: Duration,
}

impl VmConfig {
    fn create(&self, current: CurrentToken) -> mlua::Result<(Lua, Deadline)> {
        let lua = Lua::new();
        let deadline = Rc::new(Cell::new(Instant::now() + self.timeout));
        install_interrupt(&lua, current, deadline.clone(), self.timeout);
        host::install(
            &lua,
            self.project.clone(),
            self.processes.clone(),
            deadline.clone(),
        )?;
        let modules = self.home.join("lua");
        let loaded = lua.create_table()?;
        lua.globals().set(
            "require",
            lua.create_function(move |lua, name: String| require(lua, &modules, &loaded, &name))?,
        )?;

        Ok((lua, deadline))
    }

    pub fn run(
        &self,
        code: &str,
        token: Option<Arc<CancelToken>>,
        guard: Option<Guard>,
    ) -> mlua::Result<String> {
        let (lua, _) = self.create(Rc::new(RefCell::new(token)))?;

        lua.set_app_data(host::Runtime(guard));
        result_text(&lua, lua.load(code).call(())?)
    }
}

#[derive(Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub confirm: bool,
}

#[derive(Clone)]
pub struct CommandSpec {
    pub name: String,
    pub help: String,
}

#[derive(Default)]
pub struct Registered {
    pub error: Option<String>,
    pub providers: Vec<serde_json::Value>,
    pub options: Options,
    pub tools: Vec<ToolSpec>,
    pub commands: Vec<CommandSpec>,
}

#[derive(Default)]
struct Registry {
    registered: Registered,
    tool_callbacks: HashMap<String, Function>,
    command_callbacks: HashMap<String, Function>,
}

type SharedRegistry = Rc<RefCell<Option<Registry>>>;

pub type Deadline = Rc<Cell<Instant>>;

type CurrentToken = Rc<RefCell<Option<Arc<CancelToken>>>>;

const INTERRUPTED: &str = "Lua was interrupted";

type Reply = Result<String, String>;

struct Job {
    call: Call,
    token: Option<Arc<CancelToken>>,
    guard: Option<Guard>,
    scope: Scope,
    reply: mpsc::Sender<Reply>,
}

enum Call {
    Tool {
        name: String,
        arguments: serde_json::Value,
    },
    Command {
        name: String,
        text: String,
    },
}

#[derive(Clone)]
pub struct PluginVm {
    jobs: mpsc::Sender<Job>,
}

impl PluginVm {
    pub fn start(config: VmConfig) -> Result<(Self, Registered), String> {
        let (jobs, received_jobs) = mpsc::channel();
        let (ready, loaded) = mpsc::channel();
        std::thread::Builder::new()
            .name("moontack-lua".to_owned())
            .spawn(move || run_vm(&config, &ready, &received_jobs))
            .map_err(|error| error.to_string())?;
        let registered = loaded
            .recv()
            .map_err(|_| "the Lua thread stopped while loading".to_owned())??;

        Ok((Self { jobs }, registered))
    }

    pub fn call_tool(
        &self,
        name: String,
        arguments: serde_json::Value,
        token: Option<Arc<CancelToken>>,
        guard: Option<Guard>,
    ) -> Reply {
        self.call(Call::Tool { name, arguments }, token, guard)
    }

    pub fn run_command(&self, name: String, text: String, guard: Option<Guard>) -> Reply {
        self.call(Call::Command { name, text }, None, guard)
    }

    fn call(&self, call: Call, token: Option<Arc<CancelToken>>, guard: Option<Guard>) -> Reply {
        let stopped = || "the Lua thread stopped".to_owned();
        let (reply, answer) = mpsc::channel();
        let scope = Scope::current().unwrap_or_default();
        self.jobs
            .send(Job {
                call,
                token,
                guard,
                scope,
                reply,
            })
            .map_err(|_| stopped())?;

        answer.recv().map_err(|_| stopped())?
    }
}

fn run_vm(
    config: &VmConfig,
    ready: &mpsc::Sender<Result<Registered, String>>,
    jobs: &mpsc::Receiver<Job>,
) {
    let current = CurrentToken::default();
    let loaded = config.create(current.clone()).and_then(|(lua, deadline)| {
        let registry = load(&lua, &config.home)?;
        Ok((lua, deadline, registry))
    });
    let (lua, deadline, mut registry) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            ready.send(Err(error.to_string())).ok();

            return;
        }
    };

    if ready
        .send(Ok(std::mem::take(&mut registry.registered)))
        .is_err()
    {
        return;
    }

    for job in jobs {
        if job.token.as_deref().is_some_and(CancelToken::is_cancelled) {
            job.reply.send(Err(INTERRUPTED.to_owned())).ok();
            continue;
        }

        lua.set_app_data(host::Runtime(job.guard));
        current.replace(job.token);
        deadline.set(Instant::now() + config.timeout);
        let result = job
            .scope
            .enter(|| run_call(&lua, &registry, job.call))
            .map_err(|error| error.to_string());
        job.reply.send(result).ok();
    }
}

fn install_interrupt(lua: &Lua, current: CurrentToken, deadline: Deadline, timeout: Duration) {
    lua.set_interrupt(move |lua| {
        let closed = lua
            .app_data_ref::<host::Runtime>()
            .is_some_and(|runtime| runtime.0.as_ref().is_some_and(Guard::stopped));
        if closed
            || current
                .borrow()
                .as_deref()
                .is_some_and(CancelToken::is_cancelled)
        {
            return Err(mlua::Error::runtime(INTERRUPTED));
        }

        if Instant::now() >= deadline.get() {
            return Err(mlua::Error::runtime(format!(
                "Lua ran past its {timeout:?} timeout and was stopped"
            )));
        }

        Ok(VmState::Continue)
    });
}

fn load(lua: &Lua, root: &Path) -> mlua::Result<Registry> {
    let registry: SharedRegistry = Rc::new(RefCell::new(Some(Registry::default())));
    let agent = lua.create_table()?;
    let tools = Rc::clone(&registry);
    agent.set(
        "tool",
        lua.create_function(move |lua, spec: Table| register_tool(lua, &tools, &spec))?,
    )?;
    let commands = Rc::clone(&registry);
    agent.set(
        "command",
        lua.create_function(move |_, (name, help, run): (String, String, Function)| {
            register_command(&commands, name, help, run)
        })?,
    )?;
    let providers = Rc::clone(&registry);
    agent.set(
        "provider",
        lua.create_function(move |lua, spec: Table| {
            let entry = host::to_json(lua, Value::Table(spec))?;
            let mut registry = providers.borrow_mut();
            let registry = registry.as_mut().ok_or_else(registration_closed)?;
            if !entry["name"].is_string() {
                return Err(mlua::Error::runtime(
                    "agent.provider requires a string name",
                ));
            }

            registry.registered.providers.push(entry);

            Ok(())
        })?,
    )?;
    let options = Rc::clone(&registry);
    agent.set(
        "config",
        lua.create_function(move |lua, table: Table| {
            let value = host::to_json(lua, Value::Table(table))?;
            let mut registry = options.borrow_mut();
            let registry = registry.as_mut().ok_or_else(registration_closed)?;
            registry.registered.options.configure(value)
        })?,
    )?;
    lua.globals().set("agent", agent)?;

    let init = root.join("init.lua");
    let source = std::fs::read_to_string(&init)?;
    let result = lua
        .load(source)
        .set_name(format!("@{}", init.display()))
        .exec();
    let mut registry = registry.take().ok_or_else(registration_closed)?;
    registry.registered.error = result.err().map(|error| error.to_string());

    Ok(registry)
}

fn register_tool(lua: &Lua, registry: &SharedRegistry, spec: &Table) -> mlua::Result<()> {
    let name: String = spec.get("name")?;
    let run: Function = spec.get("run")?;
    let parameters = match spec.get::<Value>("parameters")? {
        Value::Nil => serde_json::json!({ "type": "object", "properties": {} }),
        parameters => host::to_json(lua, parameters)?,
    };

    let tool = ToolSpec {
        name: name.clone(),
        description: spec.get("description")?,
        parameters,
        confirm: spec.get::<Option<bool>>("confirm")?.unwrap_or(false),
    };
    let mut registry = registry.borrow_mut();
    let registry = registry.as_mut().ok_or_else(registration_closed)?;

    if registry.tool_callbacks.contains_key(&name) {
        return Err(mlua::Error::runtime(format!(
            "tool `{name}` is already registered"
        )));
    }

    registry.tool_callbacks.insert(name, run);
    registry.registered.tools.push(tool);

    Ok(())
}

fn register_command(
    registry: &SharedRegistry,
    name: String,
    help: String,
    run: Function,
) -> mlua::Result<()> {
    if name.is_empty() || name.contains(char::is_whitespace) || name.starts_with('/') {
        return Err(mlua::Error::runtime(format!(
            "`{name}` is not a valid command name"
        )));
    }

    let mut registry = registry.borrow_mut();
    let registry = registry.as_mut().ok_or_else(registration_closed)?;

    if registry.command_callbacks.contains_key(&name) {
        return Err(mlua::Error::runtime(format!(
            "command `{name}` is already registered"
        )));
    }

    registry.command_callbacks.insert(name.clone(), run);
    registry
        .registered
        .commands
        .push(CommandSpec { name, help });

    Ok(())
}

fn registration_closed() -> mlua::Error {
    mlua::Error::runtime("agent functions can only be called while init.lua loads")
}

fn require(lua: &Lua, modules: &Path, loaded: &Table, name: &str) -> mlua::Result<Value> {
    let cached: Value = loaded.get(name)?;

    if !cached.is_nil() {
        return Ok(cached);
    }

    let valid = name.split('.').all(|part| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    });

    if !valid {
        return Err(mlua::Error::runtime(format!(
            "`{name}` is not a valid module name"
        )));
    }

    let path = modules.join(name.replace('.', "/")).with_extension("lua");
    let path = if lua.app_data_ref::<host::Runtime>().is_some() {
        let root = modules.canonicalize()?;
        let resolved = path.canonicalize()?;
        if !resolved.starts_with(root) {
            return Err(mlua::Error::runtime("Module is outside the Lua directory"));
        }

        resolved
    } else {
        path
    };
    let source = std::fs::read_to_string(&path)
        .map_err(|error| mlua::Error::runtime(format!("{}: {error}", path.display())))?;
    let module: Value = lua
        .load(source)
        .set_name(format!("@{}", path.display()))
        .call(())?;
    let module = if module.is_nil() {
        Value::Boolean(true)
    } else {
        module
    };

    loaded.set(name, &module)?;

    Ok(module)
}

fn run_call(lua: &Lua, registry: &Registry, call: Call) -> mlua::Result<String> {
    let result: Value = match call {
        Call::Tool { name, arguments } => {
            let run = callback(&registry.tool_callbacks, &name)?;
            run.call(host::from_json(lua, &arguments)?)?
        }
        Call::Command { name, text } => callback(&registry.command_callbacks, &name)?.call(text)?,
    };

    result_text(lua, result)
}

fn result_text(lua: &Lua, result: Value) -> mlua::Result<String> {
    match result {
        Value::Nil => Ok(String::new()),
        Value::String(text) => Ok(text.to_string_lossy()),
        value => host::encode(lua, value),
    }
}

fn callback<'a>(
    callbacks: &'a HashMap<String, Function>,
    name: &str,
) -> mlua::Result<&'a Function> {
    callbacks
        .get(name)
        .ok_or_else(|| mlua::Error::runtime(format!("`{name}` is not registered")))
}
