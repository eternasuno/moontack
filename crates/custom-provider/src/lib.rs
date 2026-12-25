//! Derived from corpus/base/src/custom_provider.rs in rig ba13f96.
//! Entries from Lua's `agent.provider` register catalog models as `<name>/<model>`.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use http::{HeaderMap, HeaderName, HeaderValue};
use rig_harness::harness_protocol::Home;
use rig_harness::prelude::*;
use rig_harness::rig_core::catalog::{
    Catalog, ModelFacts, ModelSpec, Pricing, Provide, ReasoningSupport, Transport,
};
use rig_harness::rig_core::http_client::{self, Exchange, HttpMiddleware};
use rig_harness::rig_core::providers::anthropic::wire::{AnthropicConfig, compatible};
use rig_harness::rig_core::providers::auth::{FileTokenStore, TokenStore};
use rig_harness::rig_core::providers::openai::wire::{Auth, Dialect, OpenAIConfig, Route};
use rig_harness::rig_core::providers::registry::{ConnectError, ProviderConfig, ProviderId};
use rig_harness::rig_core::serve::ErasedHandler;
use rig_harness::rig_core::wasm_compat::WasmBoxedFuture;
use rig_harness::services::RigHome;
use serde::Deserialize;

/// How long a token a `key_command` printed is used when it says nothing
/// of its expiry.
const TOKEN_LIFETIME: Duration = Duration::from_secs(300);

/// Adds the providers supplied by Lua to the catalog.
#[derive(Default)]
pub struct CustomProviderPlugin;

impl Plugin for CustomProviderPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<CustomProviders>()
            .add_systems(Startup, report_problems);
    }

    /// Registers the providers once every plugin's `build` ran, so the
    /// process launcher and tokio runtime they run `key_command` with exist.
    fn finish(&self, app: &mut App) {
        let world = app.world_mut();
        let processes = world.get_resource_or_init::<Processes>().clone();
        let runtime = world
            .get_resource::<TokioRuntime>()
            .cloned()
            .or_else(|| rig_http::runtime::handle().ok().map(TokioRuntime));
        let providers = world
            .get_resource::<CustomProviders>()
            .map(|providers| providers.providers.clone())
            .unwrap_or_default();
        let keys = SavedKeys::at(&RigHome::of(world));
        let mut models = world.get_resource_or_init::<Models>();
        for provider in providers {
            for model in &provider.models {
                models.0.catalog_mut().insert(model.spec.clone());
            }

            let gateway = Gateway {
                provider: Arc::clone(&provider),
                keys: keys.clone(),
                processes: processes.clone(),
                runtime: runtime.clone(),
            };
            models.0.provide(provider.id, gateway);
        }
    }
}

/// Configured providers and problems with individual Lua entries.
#[derive(Resource, Clone, Default)]
pub struct CustomProviders {
    /// The providers.
    pub providers: Vec<Arc<Provider>>,
    /// Each rejected entry and its reason.
    pub problems: Vec<String>,
}

/// One provider from Lua.
pub struct Provider {
    /// The vendor its models are filed under.
    pub id: ProviderId,
    key: KeySource,
    headers: HeaderMap,
    /// The models it lists; no other is reached.
    pub models: Vec<ProviderModel>,
}

/// One model of a provider, on a wire of its own.
pub struct ProviderModel {
    /// The model as a catalog spec of the provider's vendor.
    pub spec: ModelSpec,
    /// Its wire, at its URL, without a key: the key goes on each request.
    config: ProviderConfig,
    api: Api,
}

/// Where a provider's key comes from.
enum KeySource {
    Saved,
    /// An environment variable.
    Env(String),
    /// A command's output, kept until it expires.
    Command {
        command: String,
        cached: Mutex<Option<(String, Instant)>>,
    },
}

/// The wire a model is reached on.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Api {
    OpenaiChat,
    OpenaiResponses,
    Anthropic,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderEntry {
    name: String,
    /// For the models that name none.
    base_url: Option<String>,
    /// For the models that name none.
    api: Option<Api>,
    key_env: Option<String>,
    key_command: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    models: Vec<ModelEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelEntry {
    id: String,
    name: Option<String>,
    base_url: Option<String>,
    api: Option<Api>,
    context_window: Option<u32>,
    max_output: Option<u32>,
    price: Option<Price>,
    #[serde(default)]
    reasoning: bool,
    #[serde(default = "yes")]
    tools: bool,
}

/// USD per million tokens.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Price {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

fn yes() -> bool {
    true
}

impl CustomProviders {
    pub fn from_entries(entries: impl IntoIterator<Item = serde_json::Value>) -> Self {
        let mut providers = Self::default();
        for entry in entries {
            let provider = ProviderEntry::deserialize(&entry)
                .map_err(|why| why.to_string())
                .and_then(Provider::new);
            match provider {
                Ok(provider) => providers.providers.push(Arc::new(provider)),
                Err(why) => {
                    let name = entry["name"].as_str().unwrap_or("?");
                    providers
                        .problems
                        .push(format!("agent.provider: provider `{name}` skipped: {why}."));
                }
            }
        }

        providers
    }
}

impl Provider {
    fn new(entry: ProviderEntry) -> Result<Self, String> {
        let id = ProviderId::declare(&entry.name).map_err(|why| why.to_string())?;
        // Key files are named after providers, and macOS ignores case in file names.
        let lowercase = ProviderId::catalog(&entry.name.to_ascii_lowercase());
        if !id.is_declared() || lowercase.is_some_and(|known| !known.is_declared()) {
            return Err("the name is a built-in provider's".to_owned());
        }

        let key = match (entry.key_env, entry.key_command) {
            (None, None) => KeySource::Saved,
            (Some(env), None) => KeySource::Env(env),
            (None, Some(command)) => KeySource::Command {
                command,
                cached: Mutex::new(None),
            },
            (Some(_), Some(_)) => {
                return Err("cannot set both `key_env` and `key_command`".to_owned());
            }
        };
        let mut headers = HeaderMap::new();
        for (name, value) in entry.headers {
            let name = header_name(&name)?;
            let value =
                HeaderValue::from_str(&value).map_err(|why| format!("header `{name}`: {why}"))?;
            headers.insert(name, value);
        }

        let models = entry
            .models
            .into_iter()
            .map(|model| {
                let missing = |field| format!("model `{}` has no `{field}`", model.id);
                let api = model.api.or(entry.api).ok_or_else(|| missing("api"))?;
                let base_url = model
                    .base_url
                    .as_deref()
                    .or(entry.base_url.as_deref())
                    .ok_or_else(|| missing("base_url"))?;

                Ok(ProviderModel {
                    config: wire(id, api, base_url),
                    api,
                    spec: model_spec(id, model),
                })
            })
            .collect::<Result<_, String>>()?;

        Ok(Self {
            id,
            key,
            headers,
            models,
        })
    }

    pub fn key_setting(&self) -> Option<&'static str> {
        match self.key {
            KeySource::Saved => None,
            KeySource::Env(_) => Some("key_env"),
            KeySource::Command { .. } => Some("key_command"),
        }
    }

    /// The token a `key_command` printed, if it has not expired.
    fn cached(&self) -> Option<String> {
        let KeySource::Command { cached, .. } = &self.key else {
            return None;
        };
        let cached = cached.lock().unwrap_or_else(PoisonError::into_inner);
        cached
            .as_ref()
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(token, _)| token.clone())
    }
}

fn header_name(name: &str) -> Result<HeaderName, String> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|why| format!("header `{name}`: {why}"))
}

fn wire(id: ProviderId, api: Api, base_url: &str) -> ProviderConfig {
    let route = match api {
        Api::OpenaiChat => Route::Chat,
        Api::OpenaiResponses => Route::Responses,
        Api::Anthropic => {
            let dialect = compatible(id.vendor(), "", "", None);

            return ProviderConfig::Anthropic(
                AnthropicConfig::with_key(&dialect, "").with_base_url(base_url),
            );
        }
    };
    let mut config = OpenAIConfig::with_key(&Dialect::gateway(id.vendor(), "", ""), "");
    // The key is put on each request: the wire sends none.
    config.auth = Auth::OptionalBearer;

    ProviderConfig::OpenAi(config.with_base_url(base_url).with_route(route))
}

/// The header the key goes in.
fn auth(api: Api, key: &str) -> Result<(HeaderName, HeaderValue), String> {
    let (name, value) = match api {
        Api::OpenaiChat | Api::OpenaiResponses => {
            (http::header::AUTHORIZATION, format!("Bearer {key}"))
        }
        Api::Anthropic => (HeaderName::from_static("x-api-key"), key.to_owned()),
    };
    let mut value = HeaderValue::from_str(&value).map_err(|why| why.to_string())?;
    value.set_sensitive(true);

    Ok((name, value))
}

/// A configured model as a catalog spec of the vendor `id`.
fn model_spec(id: ProviderId, model: ModelEntry) -> ModelSpec {
    let mut spec = ModelSpec::new(id, &model.id)
        .with_display_name(model.name.unwrap_or_else(|| model.id.clone()))
        .with_tools(model.tools);
    if let Some(tokens) = model.context_window {
        spec = spec.with_context_window(tokens);
    }
    if let Some(tokens) = model.max_output {
        spec = spec.with_max_output_tokens(tokens);
    }
    if let Some(price) = model.price {
        let mut pricing = Pricing::new(price.input, price.output);
        if let Some(read) = price.cache_read {
            pricing = pricing.with_cache_read(read);
        }
        if let Some(write) = price.cache_write {
            pricing = pricing.with_cache_write(write);
        }
        spec = spec.with_pricing(pricing);
    }
    if model.reasoning {
        spec = spec.with_reasoning(ReasoningSupport::Unknown { default: None });
    }
    spec
}

/// Shares the record format and directory used by rig's `/login`.
#[derive(Clone)]
pub struct SavedKeys(FileTokenStore);

#[derive(Deserialize, serde::Serialize)]
struct Saved {
    key: String,
}

impl SavedKeys {
    pub fn at(home: &Home) -> Self {
        Self(FileTokenStore::new(home.auth().join("keys")))
    }

    fn load(&self, provider: ProviderId) -> Result<String, ConnectError> {
        let name = provider.vendor();
        let path = self.0.path(name);
        let record = bevy_tasks::block_on(self.0.load(name)).map_err(|why| {
            ConnectError::Provider(format!(
                "cannot read {}: {}",
                path.display(),
                why.into_inner()
            ))
        })?;
        let Some(record) = record else {
            return Err(ConnectError::Provider(format!(
                "no key for `{name}`: run `moontack auth login {name}`"
            )));
        };

        // Serde's error can quote the secret.
        let saved: Saved = serde_json::from_str(&record)
            .map_err(|_| ConnectError::Provider(format!("invalid key file {}", path.display())))?;
        Ok(saved.key)
    }

    pub fn save(&self, provider: ProviderId, key: String) -> Result<PathBuf, Box<dyn Error>> {
        let name = provider.vendor();
        let record = serde_json::to_string(&Saved { key })?;
        bevy_tasks::block_on(self.0.save(name, &record))
            .map_err(|why| why.into_inner() as Box<dyn Error>)?;
        Ok(self.0.path(name))
    }

    pub fn remove(&self, provider: ProviderId) -> Result<bool, Box<dyn Error>> {
        let name = provider.vendor();
        let had = self.0.path(name).is_file();
        bevy_tasks::block_on(self.0.delete(name))
            .map_err(|why| why.into_inner() as Box<dyn Error>)?;
        Ok(had)
    }
}

/// How a configured provider's models are reached.
#[derive(Clone)]
struct Gateway {
    provider: Arc<Provider>,
    keys: SavedKeys,
    /// How `key_command` starts.
    processes: Processes,
    /// Where `key_command` runs, off the request's future.
    runtime: Option<TokioRuntime>,
}

/// Puts the provider's headers and current key on each request of a model
/// reached on `api`.
struct RequestHeaders {
    gateway: Gateway,
    api: Api,
}

impl Provide for Gateway {
    /// A model of the provider, priced and windowed by its spec. A missing
    /// `key_env` refuses it, so `/model` marks it and choosing it says what
    /// to set.
    fn handler(
        &self,
        spec: &ModelSpec,
        catalog: &Catalog,
        transport: &Transport,
    ) -> Result<ErasedHandler, ConnectError> {
        if matches!(self.provider.key, KeySource::Saved) {
            self.keys.load(self.provider.id)?;
        }

        if let KeySource::Env(name) = &self.provider.key
            && env_key(name).is_none()
        {
            return Err(ConnectError::MissingKey {
                vendor: self.provider.id.vendor().to_owned(),
                tried: vec![name.clone().into()],
            });
        }

        let model = self
            .provider
            .models
            .iter()
            .find(|model| model.spec.id == spec.id)
            .ok_or_else(|| {
                ConnectError::Provider(format!(
                    "agent.provider `{}` lists no model `{}`",
                    self.provider.id.vendor(),
                    spec.id
                ))
            })?;
        let headers = RequestHeaders {
            gateway: self.clone(),
            api: model.api,
        };
        let http = transport.wrap(rig_reqwest::shared().with_middleware(headers));
        let facts = ModelFacts::new(spec.clone()).with_catalog(catalog);

        Ok(model
            .config
            .completion_handler(&spec.reference(), &spec.id, http, facts))
    }
}

impl Gateway {
    /// Read the current key on each request. Only command tokens are cached.
    async fn key(&self) -> Result<String, String> {
        let command = match &self.provider.key {
            KeySource::Saved => {
                return self
                    .keys
                    .load(self.provider.id)
                    .map_err(|why| why.to_string());
            }
            KeySource::Env(name) => {
                return env_key(name).ok_or_else(|| format!("no key: set `{name}`"));
            }
            KeySource::Command { command, .. } => command,
        };
        if let Some(token) = self.provider.cached() {
            return Ok(token);
        }

        let mut sh = self.processes.launcher().command("sh");
        sh.args(["-c", command]);
        let run = {
            let command = command.clone();
            move || run_key_command(sh, &command)
        };
        let (token, lifetime) = match &self.runtime {
            Some(runtime) => runtime
                .0
                .spawn_blocking(run)
                .await
                .map_err(|why| format!("`{command}` did not finish: {why}"))??,
            None => run()?,
        };
        if let KeySource::Command { cached, .. } = &self.provider.key {
            *cached.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((token.clone(), Instant::now() + lifetime));
        }

        Ok(token)
    }
}

impl HttpMiddleware for RequestHeaders {
    fn before_request_headers<'a>(
        &'a self,
        _exchange: Exchange<'a>,
        headers: &'a mut HeaderMap,
    ) -> WasmBoxedFuture<'a, Result<(), http_client::Error>> {
        Box::pin(async move {
            let failed = |why: String| http_client::Error::permanent(why);
            let gateway = &self.gateway;
            let key = gateway.key().await.map_err(failed)?;
            let (name, value) = auth(self.api, &key).map_err(failed)?;
            for (name, value) in &gateway.provider.headers {
                headers.insert(name.clone(), value.clone());
            }

            headers.insert(name, value);
            Ok(())
        })
    }
}

/// The non-empty value of the variable `name`.
fn env_key(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|key| !key.is_empty())
}

/// Runs `sh`, a `key_command` started as every child process starts: its
/// output is the token, or JSON with `token` and `expires_in` seconds.
fn run_key_command(mut sh: Command, command: &str) -> Result<(String, Duration), String> {
    let output = sh
        .output()
        .map_err(|why| format!("`{command}` did not run: {why}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{command}` failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    #[derive(Deserialize)]
    struct Token {
        token: String,
        expires_in: Option<u64>,
    }
    let (token, lifetime) = match serde_json::from_str::<Token>(&stdout) {
        Ok(Token { token, expires_in }) => (
            token,
            expires_in.map_or(TOKEN_LIFETIME, Duration::from_secs),
        ),
        Err(_) => (stdout, TOKEN_LIFETIME),
    };
    if token.is_empty() {
        return Err(format!("`{command}` printed no token"));
    }
    Ok((token, lifetime))
}

/// Report rejected Lua entries as notices.
fn report_problems(providers: Res<CustomProviders>, mut notices: MessageWriter<Notice>) {
    for problem in &providers.problems {
        notices.write(Notice::error(None, problem.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn from_entries_reports_bad_providers_individually() {
        let entries = CustomProviders::from_entries([
            json!({"name": "broken", "key_env": "KEY", "key_command": "cmd"}),
            json!({
                "name": "gateway",
                "api": "openai-chat",
                "base_url": "https://example.com/v1",
                "key_env": "GATEWAY_KEY",
                "models": [{"id": "chat"}]
            }),
        ]);

        assert_eq!(entries.providers.len(), 1);
        assert_eq!(entries.providers[0].models.len(), 1);
        assert_eq!(entries.problems.len(), 1);
        assert!(entries.problems[0].starts_with("agent.provider: provider `broken` skipped: "));
        assert!(entries.problems[0].contains("both `key_env` and `key_command`"));
    }

    #[test]
    fn a_built_in_name_in_other_case_is_refused() {
        let entries =
            CustomProviders::from_entries([json!({"name": "OpenAI"}), json!({"name": "openai"})]);
        assert!(entries.providers.is_empty());
        assert_eq!(entries.problems.len(), 2);
    }

    #[test]
    fn corrupt_saved_key_does_not_quote_the_record() {
        let root =
            std::env::temp_dir().join(format!("moontack-corrupt-key-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let keys = SavedKeys::at(&Home::at(&root));
        let id = ProviderId::declare("lab").unwrap();
        bevy_tasks::block_on(keys.0.save(id.vendor(), r#""secret-content""#)).unwrap();
        let why = keys.load(id).unwrap_err().to_string();
        std::fs::remove_dir_all(root).unwrap();
        assert!(why.contains("lab.json"));
        assert!(!why.contains("secret-content"));
    }

    #[test]
    fn models_choose_their_wire_over_the_provider_default() {
        let entries = CustomProviders::from_entries([json!({
            "name": "mixed",
            "api": "openai-chat",
            "base_url": "https://example.com/v1",
            "key_env": "MIXED_KEY",
            "models": [
                {"id": "open/chat"},
                {"id": "claude", "api": "anthropic"},
                {"id": "gpt", "api": "openai-responses", "base_url": "https://other.example.com/v1"}
            ]
        })]);
        assert_eq!(entries.problems, [""; 0]);

        let apis: Vec<_> = entries.providers[0]
            .models
            .iter()
            .map(|model| model.api)
            .collect();
        assert_eq!(
            apis,
            [Api::OpenaiChat, Api::Anthropic, Api::OpenaiResponses]
        );
    }

    #[test]
    fn a_model_without_any_wire_is_named() {
        let entries = CustomProviders::from_entries([json!({
            "name": "wireless",
            "base_url": "https://example.com/v1",
            "key_env": "WIRELESS_KEY",
            "models": [{"id": "lost"}]
        })]);
        assert!(entries.problems[0].contains("model `lost` has no `api`"));
    }
}
