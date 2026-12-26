use custom_provider::{CustomProviderPlugin, CustomProviders};
use guard::GuardPlugin;
use moontack_lua::{LuaEnv, LuaSetup};
use permissions::{Config, Locations, Policy};
use rig_harness::{
    App, AppExit, Loaded, PluginGroup, PluginGroupBuilder,
    prelude::{Processes, ProjectRoot, Settings},
};
use std::path::PathBuf;

pub fn run(config_dir: PathBuf) -> AppExit {
    let project = ProjectRoot::default();
    let processes = Processes::default();
    let setup = moontack_lua::load(LuaEnv {
        config_dir: config_dir.clone(),
        project: project.clone(),
        processes: processes.clone(),
    });
    let guard = match guard(&setup, project.0.clone(), config_dir) {
        Ok(guard) => guard,
        Err(reason) => {
            eprintln!("moontack: permissions: {reason}");

            return AppExit::error();
        }
    };
    let mut app = App::new();
    app.set_error_handler(rig_harness::error::warn);
    app.insert_resource(project)
        .insert_resource(processes)
        .insert_resource(Settings::from_toml(&setup.settings))
        .insert_resource(CustomProviders::from_entries(setup.providers))
        .add_plugins((
            rig_harness::HeadlessPlugins,
            rig_harness::RigHarnessPlugins,
            Chosen,
            guard,
            setup.plugin,
        ));

    #[cfg(debug_assertions)]
    rig_harness::check_stages_at_start(&mut app);

    rig_harness::run(app)
}

fn guard(setup: &LuaSetup, project: PathBuf, config_dir: PathBuf) -> Result<GuardPlugin, String> {
    let config = if setup.permissions.is_null() {
        Config::default()
    } else {
        Config::parse(setup.permissions.clone())?
    };
    let config = if setup.error.is_some() {
        config.without_allowances()
    } else {
        config
    };
    let data_dir = crate::paths::data()?;
    let locations = Locations {
        project,
        home: std::env::home_dir().ok_or("no home directory")?,
        config_dir,
        auth_dir: data_dir.join("auth"),
        data_dir,
    };
    let keys = setup
        .providers
        .iter()
        .filter_map(|entry| entry.get("key_env")?.as_str().map(str::to_owned))
        .collect();
    GuardPlugin::new(Policy::new(config, locations)?, keys)
}

struct Chosen;

impl PluginGroup for Chosen {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::start::<Self>()
            .add(Loaded::<rig_basics::agents_md::AgentsMdPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::models::ModelsPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::login::LoginPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::sessions::SessionsPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::compaction::CompactionPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::telemetry::usage::UsagePlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::activity::ActivityPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<
                rig_basics::activity::animation::WorkingAnimationPlugin,
            >::new("rig-basics", "rig ba13f96"))
            .add(Loaded::<rig_basics::coding_tools::ReadTool>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::coding_tools::EditTool>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::coding_tools::WriteTool>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::coding_tools::ShellTool>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::coding_tools::AttachPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::approval::ApprovalPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::BasicCommandsPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_basics::print::PrintPlugin>::new(
                "rig-basics",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_tui::TuiPlugin>::new("rig-tui", "rig ba13f96"))
            .add(Loaded::<rig_tui::status::StatusLinePlugin>::new(
                "rig-tui",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_tui::hints::KeyHintsPlugin>::new(
                "rig-tui",
                "rig ba13f96",
            ))
            .add(Loaded::<rig_tui::sticky::StickyPromptPlugin>::new(
                "rig-tui",
                "rig ba13f96",
            ))
            .add(Loaded::<CustomProviderPlugin>::new(
                "custom-provider",
                "workspace",
            ))
    }
}
