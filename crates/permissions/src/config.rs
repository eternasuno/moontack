use serde_json::{Map, Value};
use std::net::Ipv6Addr;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum Decision {
    #[default]
    Ask,
    Allow,
    Deny,
}

#[derive(Debug, Default)]
pub(crate) struct Paths {
    pub read: Vec<String>,
    pub write: Vec<String>,
    pub deny: Vec<String>,
    pub default: Decision,
}

#[derive(Debug, Default)]
pub(crate) struct Shell {
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
    pub network: Vec<String>,
    pub full: Vec<String>,
    pub default: Decision,
}

#[derive(Debug, Default)]
pub(crate) struct Http {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub default: Decision,
}

#[derive(Debug, Default)]
pub struct Config {
    pub(crate) paths: Paths,
    pub(crate) shell: Shell,
    pub(crate) http: Http,
}

fn table(key: &str, value: Value) -> Result<Map<String, Value>, String> {
    match value {
        Value::Object(map) => Ok(map),
        Value::Array(items) if items.is_empty() => Ok(Map::new()),
        _ => Err(format!("{key}: expected a table")),
    }
}

fn strings(key: &str, value: Value) -> Result<Vec<String>, String> {
    let items = match value {
        Value::Object(map) if map.is_empty() => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => return Err(format!("{key}: expected a list")),
    };

    items
        .into_iter()
        .map(|item| match item {
            Value::String(s) if !s.trim().is_empty() && !s.contains('\0') => Ok(s),
            _ => Err(format!("{key}: expected nonempty strings")),
        })
        .collect()
}

pub(crate) fn normalize_host(host: &str) -> Option<String> {
    let name = host.strip_suffix('.').unwrap_or(host);
    let address = name
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(name);
    if let Ok(address) = address.parse::<Ipv6Addr>() {
        return Some(address.to_string());
    }

    let valid = name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });

    valid.then(|| name.to_ascii_lowercase())
}

fn hosts(key: &str, value: Value) -> Result<Vec<String>, String> {
    strings(key, value)?
        .iter()
        .map(|host| {
            normalize_host(host)
                .ok_or_else(|| format!("{key}: expected a host without scheme or port"))
        })
        .collect()
}

fn decision(key: &str, value: Value) -> Result<Decision, String> {
    match value.as_str() {
        Some("allow") => Ok(Decision::Allow),
        Some("ask") => Ok(Decision::Ask),
        Some("deny") => Ok(Decision::Deny),
        _ => Err(format!("{key}: expected allow, ask or deny")),
    }
}

impl Config {
    pub fn parse(value: Value) -> Result<Self, String> {
        let mut config = Self::default();
        for (section, value) in table("permissions", value)? {
            if !matches!(section.as_str(), "paths" | "shell" | "http") {
                return Err(format!("Unknown permissions key {section:?}"));
            }

            for (field, value) in table(&section, value)? {
                let key = format!("{section}.{field}");
                match key.as_str() {
                    "paths.read" => config.paths.read = strings(&key, value)?,
                    "paths.write" => config.paths.write = strings(&key, value)?,
                    "paths.deny" => config.paths.deny = strings(&key, value)?,
                    "paths.default" => config.paths.default = decision(&key, value)?,
                    "shell.allow" => config.shell.allow = strings(&key, value)?,
                    "shell.ask" => config.shell.ask = strings(&key, value)?,
                    "shell.deny" => config.shell.deny = strings(&key, value)?,
                    "shell.network" => config.shell.network = strings(&key, value)?,
                    "shell.full" => config.shell.full = strings(&key, value)?,
                    "shell.default" => config.shell.default = decision(&key, value)?,
                    "http.allow" => config.http.allow = hosts(&key, value)?,
                    "http.deny" => config.http.deny = hosts(&key, value)?,
                    "http.default" => config.http.default = decision(&key, value)?,
                    _ => return Err(format!("Unknown permissions key {key}")),
                }
            }
        }

        Ok(config)
    }

    pub fn without_allowances(mut self) -> Self {
        for allowed in [
            &mut self.paths.read,
            &mut self.paths.write,
            &mut self.shell.allow,
            &mut self.shell.network,
            &mut self.shell.full,
            &mut self.http.allow,
        ] {
            allowed.clear();
        }

        for default in [
            &mut self.paths.default,
            &mut self.shell.default,
            &mut self.http.default,
        ] {
            if *default == Decision::Allow {
                *default = Decision::Ask;
            }
        }

        self
    }
}
