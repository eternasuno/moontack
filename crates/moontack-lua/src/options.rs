use std::marker::PhantomData;

use mlua::Error;
use rig_basics::prompt::DEFAULT_SYSTEM_PROMPT;
use rig_harness::host::launcher::Invoked;
use rig_harness::prelude::*;
use rig_harness::rig_core::catalog::{CacheSupport, ModelSpec, ReasoningSupport};
use rig_harness::rig_ecs::agent::{Agent, Notice, SpawnedBy};
use rig_harness::rig_ecs::model::{CacheSetting, Connection, ModelChoice, ReasoningSetting};
use rig_harness::rig_ecs::stage::{Admitted, AgentPass, PrepareSystems};
use rig_harness::rig_ecs::turn::{ModelRequest, SideCall, TurnCall};
use serde_json::{Map, Value};

#[derive(Default)]
pub struct Options {
    settings: Map<String, Value>,
    pub toml: String,
    pub permissions: Value,
    pub defaults: Defaults,
}

#[derive(Clone, Default, Resource)]
pub struct Defaults {
    pub default: Option<String>,
    effort: Option<String>,
    cache: Option<String>,
    system_prompt: Option<String>,
}

impl Options {
    pub fn configure(&mut self, options: Value) -> mlua::Result<()> {
        let Value::Object(mut options) = options else {
            return Err(Error::runtime("agent.config expects an object"));
        };
        match (&mut self.permissions, options.remove("permissions")) {
            (Value::Object(old), Some(Value::Object(new))) => merge(old, new),
            (old, Some(new)) => *old = new,
            (_, None) => {}
        }

        let mut defaults = self.defaults.clone();
        if let Some(prompt) = options.remove("system_prompt") {
            defaults.system_prompt = Some(string("system_prompt", prompt)?);
        }

        if let Some(model) = options.remove("model") {
            let Value::Object(model) = model else {
                return Err(Error::runtime("model must be an object"));
            };
            for (key, value) in model {
                let word = string(&format!("model.{key}"), value)?;
                match key.as_str() {
                    "default" => defaults.default = Some(word),
                    "effort" if ReasoningSupport::reads(&word) => defaults.effort = Some(word),
                    "cache" if CacheSupport::reads(&word) => defaults.cache = Some(word),
                    "effort" => {
                        return Err(Error::runtime(
                            "model.effort expects `default`, `off`, a level or `<n> tokens`",
                        ));
                    }
                    "cache" => {
                        return Err(Error::runtime(
                            "model.cache expects `default`, `off`, `short`, `long` or a duration such as `1h`",
                        ));
                    }
                    _ => return Err(Error::runtime(format!("unknown key model.{key}"))),
                }
            }
        }

        let mut settings = self.settings.clone();
        merge(&mut settings, options);
        self.toml = toml::to_string(&settings).map_err(Error::external)?;
        self.settings = settings;
        self.defaults = defaults;

        Ok(())
    }
}

fn string(key: &str, value: Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text),
        _ => Err(Error::runtime(format!("{key} must be a string"))),
    }
}

fn merge(settings: &mut Map<String, Value>, options: Map<String, Value>) {
    for (key, value) in options {
        match (settings.get_mut(&key), value) {
            (Some(Value::Object(old)), Value::Object(new)) => merge(old, new),
            (_, value) => {
                settings.insert(key, value);
            }
        }
    }
}

pub fn install(app: &mut App, defaults: Defaults) {
    app.insert_resource(defaults)
        .add_systems(AgentPass, default_prompt.in_set(PrepareSystems::Compose))
        .add_systems(PostStartup, apply_defaults)
        .add_observer(resolve::<ReasoningSetting>)
        .add_observer(forget::<ReasoningSetting>)
        .add_observer(resolve::<CacheSetting>)
        .add_observer(forget::<CacheSetting>);
}

#[derive(Component, Debug)]
struct Saved<S>(String, PhantomData<fn() -> S>);

impl<S> Saved<S> {
    fn new(text: String) -> Self {
        Self(text, PhantomData)
    }
}

trait SavedSetting: Component<Mutability = bevy_ecs::component::Immutable> + Sized {
    const LABEL: &'static str;
    fn parse(spec: &ModelSpec, text: &str) -> Result<Self, String>;
}

impl SavedSetting for ReasoningSetting {
    const LABEL: &'static str = "Reasoning";
    fn parse(spec: &ModelSpec, text: &str) -> Result<Self, String> {
        spec.reasoning
            .parse(text)
            .map(Self)
            .map_err(|why| why.to_string())
    }
}

impl SavedSetting for CacheSetting {
    const LABEL: &'static str = "Cache";
    fn parse(spec: &ModelSpec, text: &str) -> Result<Self, String> {
        spec.parse_cache(text)
            .map(Self)
            .map_err(|why| why.to_string())
    }
}

type UnconfiguredRoot = (With<Agent>, Without<ModelChoice>, Without<SpawnedBy>);

fn apply_defaults(
    agents: Query<Entity, UnconfiguredRoot>,
    invoked: Option<Res<Invoked>>,
    defaults: Res<Defaults>,
    mut commands: Commands,
) {
    if agents.is_empty() {
        return;
    }

    let named = invoked.is_some_and(|invoked| invoked.args.model.is_some());
    let model = defaults.default.clone().filter(|_| !named).map(ModelChoice);
    for agent in &agents {
        let mut agent = commands.entity(agent);
        if let Some(effort) = &defaults.effort {
            agent.insert(Saved::<ReasoningSetting>::new(effort.clone()));
        }

        if let Some(cache) = &defaults.cache {
            agent.insert(Saved::<CacheSetting>::new(cache.clone()));
        }

        if let Some(model) = &model {
            agent.insert(model.clone());
        }
    }
}

fn resolve<S: SavedSetting>(
    inserted: On<Insert<(Connection, Saved<S>)>>,
    agents: Query<(&Connection, &Saved<S>)>,
    mut commands: Commands,
    mut notices: MessageWriter<Notice>,
) {
    let agent = inserted.entity;
    let Ok((connection, Saved(text, _))) = agents.get(agent) else {
        return;
    };

    let mut entity = commands.entity(agent);
    entity.remove::<Saved<S>>();
    match S::parse(&connection.spec, text) {
        Ok(setting) => {
            entity.insert(setting);
        }
        Err(why) => {
            notices.write(Notice::warn(
                agent,
                format!("{} reset to default: {why}.", S::LABEL),
            ));
        }
    }
}

fn forget<S: SavedSetting>(
    inserted: On<Insert<S>>,
    saved: Query<(), With<Saved<S>>>,
    mut commands: Commands,
) {
    if saved.contains(inserted.entity) {
        commands.entity(inserted.entity).remove::<Saved<S>>();
    }
}

type AdmittedCall = (Added<Admitted>, Or<(With<TurnCall>, With<SideCall>)>);

fn default_prompt(defaults: Res<Defaults>, mut calls: Query<&mut ModelRequest, AdmittedCall>) {
    for mut call in &mut calls {
        if let Some(prompt) = &mut call.prompt
            && prompt.role.is_empty()
        {
            prompt.role = defaults.system_prompt.clone().unwrap_or_else(|| {
                DEFAULT_SYSTEM_PROMPT.replacen("You are rig,", "You are Moontack,", 1)
            });
        }
    }
}
