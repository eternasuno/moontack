use custom_provider::{CustomProviderPlugin, CustomProviders};
use moontack_lua::LuaEnv;
use rig_harness::{
    App, AppExit, Loaded, PluginGroup, PluginGroupBuilder,
    prelude::{Processes, ProjectRoot, Settings},
};
use std::path::PathBuf;

pub fn run(config_dir: PathBuf) -> AppExit {
    let project = ProjectRoot::default();
    let processes = Processes::default();
    let setup = moontack_lua::load(LuaEnv {
        config_dir,
        project: project.clone(),
        processes: processes.clone(),
    });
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
            setup.plugin,
        ));

    #[cfg(debug_assertions)]
    rig_harness::check_stages_at_start(&mut app);

    rig_harness::run(app)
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
