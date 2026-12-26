mod host;
mod options;
mod vm;

use guard::Workers;
use rig_harness::rig_core::{
    effect::{EffectId, EffectKind, HandlerDescriptor},
    serve::{Dispatch, ErasedHandler, Reply, Serve},
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bevy_tasks::AsyncComputeTaskPool;
use rig_basics::approval::{ApprovalPlugin, Approved, NeedsApproval};
use rig_harness::prelude::*;
use rig_harness::rig_core::message::ToolName;
use rig_harness::rig_core::tool::{CancelToken, DynamicTool, ToolExecutionError, ToolOutput};
use rig_harness::rig_ecs::commands::{Args, SlashCommand};
use rig_harness::rig_ecs::tasks::{Done, Running, Wake};

use vm::{CommandSpec, PluginVm, ToolSpec, VmConfig};

const PLUGIN_NAME: &str = "moontack-lua";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const RUN_LUA_DESCRIPTION: &str = "Run Luau in a fresh VM. Use return to give the result. \
    require(\"name\") loads modules from the config directory's lua/. Paths and shell commands start at the project root. Ordinary project files are free, other paths ask permission. \
    Available functions include fs.read(path) -> string, fs.write(path, content) -> nil, \
    sh(command, options?) runs in a sandbox without network. Request {access = \"network\"} for network or {access = \"full\"} to leave the sandbox. sh returns { stdout = string, stderr = string, code = integer or nil }, \
    http.get(url) -> string asks per host, json.encode(value) -> string, json.decode(string) -> value.";

pub struct LuaEnv {
    pub config_dir: PathBuf,
    pub project: ProjectRoot,
    pub processes: Processes,
}

pub struct LuaSetup {
    pub settings: String,
    pub permissions: serde_json::Value,
    pub providers: Vec<serde_json::Value>,
    pub error: Option<String>,
    pub plugin: LuaPlugin,
}

pub fn load(env: LuaEnv) -> LuaSetup {
    load_with_timeout(env, CALL_TIMEOUT)
}

fn load_with_timeout(env: LuaEnv, timeout: Duration) -> LuaSetup {
    let config = VmConfig {
        home: env.config_dir,
        project: env.project,
        processes: env.processes,
        timeout,
    };
    let started = config
        .home
        .join("init.lua")
        .try_exists()
        .map_err(|error| error.to_string())
        .and_then(|exists| exists.then(|| PluginVm::start(config.clone())).transpose());
    let (vm, registered) = match started {
        Ok(Some((vm, registered))) => (Some(vm), registered),
        Ok(None) => (None, vm::Registered::default()),
        Err(error) => (
            None,
            vm::Registered {
                error: Some(error),
                ..Default::default()
            },
        ),
    };

    LuaSetup {
        settings: registered.options.toml,
        permissions: registered.options.permissions,
        providers: registered.providers,
        error: registered.error.clone(),
        plugin: LuaPlugin {
            config,
            vm,
            defaults: registered.options.defaults,
            tools: registered.tools,
            commands: registered.commands,
            error: registered.error,
        },
    }
}

#[derive(Clone, Resource)]
pub struct LuaPlugin {
    config: VmConfig,
    vm: Option<PluginVm>,
    defaults: options::Defaults,
    tools: Vec<ToolSpec>,
    commands: Vec<CommandSpec>,
    error: Option<String>,
}

impl Plugin for LuaPlugin {
    fn build(&self, app: &mut App) {
        if !app.world().contains_resource::<ProjectRoot>() {
            app.insert_resource(self.config.project.clone());
        }

        if !app.world().contains_resource::<Processes>() {
            app.insert_resource(self.config.processes.clone());
        }

        options::install(app, self.defaults.clone());
        rig_harness::load::<ApprovalPlugin>(app, "rig-basics", "");
        app.init_resource::<ConfirmedTools>()
            .insert_resource(self.clone())
            .add_systems(Startup, register_plugins)
            .add_systems(AgentPass, confirm_calls.in_set(Stage::Gate))
            .add_observer(show_command_output);
    }
}

#[derive(Resource, Default)]
struct ConfirmedTools(HashSet<String>);

struct CommandOutput {
    agent: Entity,
    result: Result<String, String>,
}

fn register_plugins(world: &mut World) {
    let plugin = world.remove_resource::<LuaPlugin>().unwrap();
    if let Err(error) = add_run_lua(world, plugin.config) {
        world.write_message(Notice::error(None, error));
    }

    if let Some(error) = plugin.error {
        world.write_message(Notice::error(None, format!("init.lua failed: {error}")));
    }

    let Some(vm) = plugin.vm else {
        return;
    };

    for tool in plugin.tools {
        if let Err(error) = add_tool(world, &vm, tool) {
            world.write_message(Notice::error(None, error));
        }
    }

    for command in plugin.commands {
        if let Err(error) = add_command(world, &vm, command) {
            world.write_message(Notice::error(None, error));
        }
    }
}

struct LuaHandler(ErasedHandler);

impl Serve for LuaHandler {
    fn descriptor(&self) -> HandlerDescriptor {
        self.0.descriptor()
    }

    fn footprint(&self, kind: &EffectKind) -> Option<Touches> {
        self.0.footprint(kind)
    }

    async fn serve(&self, kind: EffectKind, dispatch: Dispatch) -> Reply {
        let id = dispatch.id();
        self.0.handle(kind, dispatch.with_scope(Arc::new(id))).await
    }
}

fn add_run_lua(world: &mut World, config: VmConfig) -> Result<(), String> {
    let name = ToolName::new("run_lua").map_err(|error| error.to_string())?;
    let parameters = serde_json::json!({
        "type": "object",
        "properties": { "code": { "type": "string" } },
        "required": ["code"]
    });
    let workers = world.get_resource::<Workers>().cloned();
    let tool = DynamicTool::new_with_context(
        name,
        RUN_LUA_DESCRIPTION,
        parameters,
        move |context, arguments| {
            let token = context.scope::<CancelToken>();
            let config = config.clone();
            let guard = workers
                .as_ref()
                .zip(context.scope::<EffectId>())
                .map(|(workers, id)| workers.tool(*id, "run_lua".into(), token.clone()));

            Box::pin(blocking(move || {
                let code = arguments["code"]
                    .as_str()
                    .ok_or_else(|| ToolExecutionError::other("code must be a string"))?;

                config
                    .run(code, token, guard)
                    .map(ToolOutput::text)
                    .map_err(|error| ToolExecutionError::other(error.to_string()))
            }))
        },
    );
    let (definition, handler, _) = tool.into_parts();
    world
        .spawn_tool(
            definition,
            ErasedHandler::new(LuaHandler(handler)),
            ToolOptions::default(),
        )
        .ok_or_else(|| "Lua tool `run_lua` skipped: the name is taken".to_owned())?;

    Ok(())
}

fn add_tool(world: &mut World, vm: &PluginVm, spec: ToolSpec) -> Result<(), String> {
    let ToolSpec {
        name,
        description,
        parameters,
        confirm,
    } = spec;
    let tool_name =
        ToolName::new(&name).map_err(|error| format!("Lua tool `{name}` skipped: {error}"))?;
    let vm = vm.clone();
    let called = name.clone();
    let workers = world.get_resource::<Workers>().cloned();
    let tool = DynamicTool::new_with_context(
        tool_name,
        description,
        parameters,
        move |context, arguments| {
            let token = context.scope::<CancelToken>();
            let vm = vm.clone();
            let name = called.clone();
            let guard = workers
                .as_ref()
                .zip(context.scope::<EffectId>())
                .map(|(workers, id)| workers.tool(*id, name.clone(), token.clone()));

            Box::pin(blocking(move || {
                vm.call_tool(name, arguments, token, guard)
                    .map(ToolOutput::text)
                    .map_err(ToolExecutionError::other)
            }))
        },
    );
    let (definition, handler, _) = tool.into_parts();
    world
        .spawn_tool(
            definition,
            ErasedHandler::new(LuaHandler(handler)),
            ToolOptions::default(),
        )
        .ok_or_else(|| format!("Lua tool `{name}` skipped: the name is taken"))?;

    if confirm {
        world.resource_mut::<ConfirmedTools>().0.insert(name);
    }

    Ok(())
}

fn add_command(world: &mut World, vm: &PluginVm, spec: CommandSpec) -> Result<(), String> {
    let CommandSpec { name, help } = spec;
    let slash_name = format!("/{name}");
    let taken = world
        .query_filtered::<&Name, With<SlashCommand>>()
        .iter(world)
        .any(|existing| existing.as_str() == slash_name);

    if taken {
        return Err(format!(
            "Lua command {slash_name} skipped: the name is taken"
        ));
    }

    let vm = vm.clone();
    let system = world.register_system(
        move |In(args): In<CommandArgs>,
              wake: Res<Wake>,
              workers: Option<Res<Workers>>,
              mut commands: Commands| {
            let vm = vm.clone();
            let name = name.clone();
            let CommandArgs { agent, args, .. } = args;
            let task = commands.spawn_empty().id();
            let guard = workers.map(|workers| workers.command(task, agent, format!("/{name}")));
            let run = async move {
                let result = blocking(move || {
                    vm.run_command(name, args, guard)
                        .map_err(ToolExecutionError::other)
                })
                .await
                .map_err(|error| error.message().to_owned());

                CommandOutput { agent, result }
            };
            commands
                .entity(task)
                .insert(Running::spawn(AsyncComputeTaskPool::get(), &wake, run));
        },
    );
    world.entity_mut(system.entity()).insert((
        Name::new(slash_name),
        SlashCommand {
            help,
            args: Args::Text,
        },
    ));

    Ok(())
}

fn show_command_output(
    done: On<Insert<Done<CommandOutput>>>,
    outputs: Query<&Done<CommandOutput>>,
    mut notices: MessageWriter<Notice>,
    mut commands: Commands,
) {
    let Ok(Done(output)) = outputs.get(done.entity) else {
        return;
    };

    notices.write(match &output.result {
        Ok(text) => Notice::info(output.agent, text.clone()),
        Err(error) => Notice::error(output.agent, error.clone()),
    });
    commands.entity(done.entity).despawn();
}

fn confirm_calls(
    calls: Query<(Entity, &ToolRequest), (ReadyToStart, ToolCalls, Without<Approved>)>,
    confirmed: Res<ConfirmedTools>,
    mut commands: Commands,
) {
    for (call, request) in &calls {
        let name = request.call.function.name.as_str();

        if confirmed.0.contains(name) {
            commands.entity(call).queue(NeedsApproval::add(
                PLUGIN_NAME,
                format!("`{name}` needs confirmation."),
            ));
        }
    }
}

#[cfg(test)]
mod tests;
