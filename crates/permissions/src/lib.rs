mod config;
mod path;
mod shell;

#[cfg(test)]
mod tests;

pub use config::Config;

pub use path::resolve;

use config::{Decision, Http, normalize_host};

use serde::{Deserialize, Serialize};

use std::path::PathBuf;

#[derive(Debug)]
pub struct Locations {
    pub project: PathBuf,
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub auth_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileAccess {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShellAccess {
    Sandboxed,
    Network,
    Full,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Ask(Request),
    Deny(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub target: String,
    pub grant: Grant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandScope {
    Exact(String),
    Program(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grant {
    File {
        path: PathBuf,
        access: FileAccess,
        exact: bool,
    },
    Command {
        text: String,
        access: ShellAccess,
    },
    Components {
        scopes: Vec<CommandScope>,
        access: ShellAccess,
    },
    Host(String),
}

impl CommandScope {
    fn describe(&self, access: ShellAccess) -> String {
        let command = match self {
            Self::Exact(text) => format!("exactly `{text}`"),
            Self::Program(name) => format!("`{name} *`"),
        };

        match access {
            ShellAccess::Sandboxed => command,
            ShellAccess::Network => format!("{command} with network access"),
            ShellAccess::Full => format!("{command} outside the sandbox"),
        }
    }
}

impl Grant {
    pub fn scopes(&self) -> Vec<String> {
        match self {
            Self::File {
                path,
                access,
                exact,
            } => {
                let verb = match access {
                    FileAccess::Read => "read",
                    FileAccess::Write => "read and write",
                };
                let suffix = if *exact { "" } else { "/" };

                vec![format!("{verb} {}{suffix}", path.display())]
            }
            Self::Command { text, access } => {
                vec![CommandScope::Exact(text.clone()).describe(*access)]
            }
            Self::Components { scopes, access } => {
                scopes.iter().map(|scope| scope.describe(*access)).collect()
            }
            Self::Host(host) => vec![format!("connect to {host}")],
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grants(Vec<Grant>);

impl Grants {
    pub fn add(&mut self, grant: Grant) {
        if !self.0.contains(&grant) {
            self.0.push(grant);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Grant> {
        self.0.iter()
    }

    pub fn remove(&mut self, index: usize) -> Option<Grant> {
        (index < self.0.len()).then(|| self.0.remove(index))
    }
}

#[derive(Debug)]
pub struct Policy {
    paths: path::Paths,
    shell: shell::Rules,
    http: Http,
}

impl Policy {
    pub fn new(config: Config, locations: Locations) -> Result<Self, String> {
        Ok(Self {
            paths: path::Paths::new(config.paths, locations)?,
            shell: shell::Rules::new(config.shell)?,
            http: config.http,
        })
    }

    pub fn explicitly_allows_host(&self, host: &str) -> bool {
        normalize_host(host).is_some_and(|name| self.http.allow.contains(&name))
    }

    pub fn host(&self, grants: &Grants, host: &str) -> Verdict {
        let Some(target) = normalize_host(host) else {
            return Verdict::Deny("Invalid HTTP host".into());
        };

        if self.http.deny.contains(&target) {
            return Verdict::Deny(format!("Denied host {target}"));
        }

        let grant = Grant::Host(target.clone());
        if self.http.allow.contains(&target) || grants.iter().any(|g| *g == grant) {
            return Verdict::Allow;
        }

        match self.http.default {
            Decision::Allow => Verdict::Allow,
            Decision::Deny => Verdict::Deny(format!("Unapproved host {target}")),
            Decision::Ask => Verdict::Ask(Request { target, grant }),
        }
    }
}
