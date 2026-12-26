use rig_basics::agents_md::instruction_files;
use rig_harness::{
    prelude::*,
    rig_ecs::prompt::PromptSection,
    services::{Project, ProjectRoot, RigHome},
};
use std::path::Path;

const INTRODUCTION: &str = "Instructions from the user and the project, in AGENTS.md files: the user's own first, then from the project's root down to the working directory. Follow them. Where two disagree, the later file wins. The user's explicit request overrides them all.";

#[derive(Default)]
pub struct AgentsMdPlugin;

impl Plugin for AgentsMdPlugin {
    fn build(&self, _app: &mut App) {}

    fn finish(&self, app: &mut App) {
        let world = app.world_mut();
        world.init_resource::<Project>();
        let home = RigHome::of(world).root().to_owned();
        let files = instruction_files(
            world.resource::<Project>(),
            &world.resource::<ProjectRoot>().0,
            &home,
        );
        let texts: Vec<_> = files
            .iter()
            .filter(|file| file.parent() == Some(&home) || stays_in_directory(file))
            .filter_map(|file| instructions(file))
            .collect();
        if texts.is_empty() {
            return;
        }

        world.spawn((
            Name::new("prompt:project_instructions"),
            PromptSection::new(
                PromptSection::ORDER_PROJECT,
                "project_instructions",
                format!("{INTRODUCTION}\n\n{}", texts.join("\n\n")),
            ),
        ));
    }
}

fn stays_in_directory(file: &Path) -> bool {
    let directory = file.parent().and_then(|parent| parent.canonicalize().ok());
    let target = file.canonicalize().ok();

    directory.is_some() && target.as_deref().and_then(Path::parent) == directory.as_deref()
}

fn instructions(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file)
        .inspect_err(|error| eprintln!("moontack: {}: {error}", file.display()))
        .ok()?;
    let text = text.trim();

    (!text.is_empty()).then(|| format!("<file path=\"{}\">\n{text}\n</file>", file.display()))
}
