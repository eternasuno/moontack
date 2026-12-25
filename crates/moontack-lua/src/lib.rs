mod host;
mod vm;

use std::collections::HashSet;
use std::time::Duration;

use bevy_tasks::AsyncComputeTaskPool;
use rig_basics::approval::{ApprovalPlugin, Approved, NeedsApproval};
use rig_harness::prelude::*;
use rig_harness::rig_core::message::ToolName;
use rig_harness::rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use rig_harness::rig_ecs::commands::{Args, SlashCommand};
use rig_harness::rig_ecs::tasks::{Done, Running, Wake};

use vm::{CommandSpec, PluginVm, ToolSpec, VmConfig};

const PLUGIN_NAME: &str = "moontack-lua";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIRMED_BUILTINS: [&str; 4] = ["write", "edit", "shell", "run_lua"];
const RUN_LUA_DESCRIPTION: &str = "Run Luau in a fresh VM. Use return to give the result. \
    require(\"name\") loads modules from RIG_HOME/lua. Paths and shell commands start at the project root. \
    Available functions include fs.read(path) -> string, fs.write(path, content) -> nil, \
    sh(command) -> { stdout = string, stderr = string, code = integer or nil }, \
    http.get(url) -> string, json.encode(value) -> string, json.decode(string) -> value.";

#[derive(Default)]
pub struct LuaPlugin;

impl Plugin for LuaPlugin {
    fn build(&self, app: &mut App) {
        rig_harness::load::<ApprovalPlugin>(app, "rig-basics", "");
        app.insert_resource(ConfirmedTools(CONFIRMED_BUILTINS.map(str::to_owned).into()))
            .init_resource::<CallTimeout>()
            .init_resource::<ProjectRoot>()
            .init_resource::<Processes>()
            .add_systems(Startup, load_plugins)
            .add_systems(AgentPass, confirm_calls.in_set(Stage::Gate))
            .add_observer(show_command_output);
    }
}

#[derive(Resource)]
struct ConfirmedTools(HashSet<String>);

#[derive(Resource)]
struct CallTimeout(Duration);

impl Default for CallTimeout {
    fn default() -> Self {
        Self(CALL_TIMEOUT)
    }
}

struct CommandOutput {
    agent: Entity,
    result: Result<String, String>,
}

fn load_plugins(world: &mut World) {
    let config = VmConfig {
        home: RigHome::of(world).root().to_path_buf(),
        project: world.resource::<ProjectRoot>().clone(),
        processes: world.resource::<Processes>().clone(),
        timeout: world.resource::<CallTimeout>().0,
    };

    if let Err(error) = add_run_lua(world, config.clone()) {
        world.write_message(Notice::error(None, error));
    }

    if !config.home.join("init.lua").exists() {
        return;
    }

    let (vm, registered) = match PluginVm::start(config) {
        Ok(started) => started,
        Err(error) => {
            world.write_message(Notice::error(None, format!("init.lua failed: {error}")));

            return;
        }
    };

    for tool in registered.tools {
        if let Err(error) = add_tool(world, &vm, tool) {
            world.write_message(Notice::error(None, error));
        }
    }

    for command in registered.commands {
        if let Err(error) = add_command(world, &vm, command) {
            world.write_message(Notice::error(None, error));
        }
    }
}

fn add_run_lua(world: &mut World, config: VmConfig) -> Result<(), String> {
    let name = ToolName::new("run_lua").map_err(|error| error.to_string())?;
    let parameters = serde_json::json!({
        "type": "object",
        "properties": { "code": { "type": "string" } },
        "required": ["code"]
    });
    let tool = DynamicTool::new(name, RUN_LUA_DESCRIPTION, parameters, move |arguments| {
        let config = config.clone();
        Box::pin(blocking(move || {
            let code = arguments["code"]
                .as_str()
                .ok_or_else(|| ToolExecutionError::other("code must be a string"))?;
            config
                .run(code)
                .map(ToolOutput::text)
                .map_err(|error| ToolExecutionError::other(error.to_string()))
        }))
    });
    let (definition, handler, _) = tool.into_parts();
    world
        .spawn_tool(definition, handler, ToolOptions::default())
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
    let tool = DynamicTool::new(tool_name, description, parameters, move |arguments| {
        let vm = vm.clone();
        let name = called.clone();
        Box::pin(blocking(move || {
            vm.call_tool(name, arguments)
                .map(ToolOutput::text)
                .map_err(ToolExecutionError::other)
        }))
    });
    let (definition, handler, _) = tool.into_parts();
    world
        .spawn_tool(definition, handler, ToolOptions::default())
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
        move |In(args): In<CommandArgs>, wake: Res<Wake>, mut commands: Commands| {
            let vm = vm.clone();
            let name = name.clone();
            let CommandArgs { agent, args, .. } = args;
            let run = async move {
                let result = blocking(move || {
                    vm.run_command(name, args)
                        .map_err(ToolExecutionError::other)
                })
                .await
                .map_err(|error| error.message().to_owned());

                CommandOutput { agent, result }
            };
            commands.spawn(Running::spawn(AsyncComputeTaskPool::get(), &wake, run));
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
