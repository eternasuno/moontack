use crate::config::{self, Decision};
use crate::{FileAccess, Grant, Grants, Locations, Policy, Request, Verdict};
use std::path::{Component, Path, PathBuf, absolute};
use std::{fs, io};

pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    follow(&mut resolved, &absolute(path)?, &mut 40)?;
    Ok(resolved)
}

fn follow(resolved: &mut PathBuf, path: &Path, remaining: &mut usize) -> io::Result<()> {
    for component in path.components() {
        match component {
            Component::CurDir => continue,
            Component::ParentDir => {
                resolved.pop();
                continue;
            }
            _ => resolved.push(component),
        }

        match fs::symlink_metadata(&resolved) {
            Ok(metadata) if metadata.is_symlink() => {
                *remaining = remaining
                    .checked_sub(1)
                    .ok_or_else(|| io::Error::other("Too many symbolic links"))?;
                let target = fs::read_link(&resolved)?;
                resolved.pop();
                follow(resolved, &target, remaining)?;
            }
            Ok(_) => {
                #[cfg(target_os = "macos")]
                {
                    *resolved = fs::canonicalize(&resolved)?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    Ok(())
}

fn matches_component(left: &Path, right: &Path) -> bool {
    left == right
        || (cfg!(target_os = "macos")
            && left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase())
}

fn protected_by(path: &Path, root: &Path) -> bool {
    let mut components = path.components();
    root.components().all(|part| {
        components
            .next()
            .is_some_and(|actual| matches_component(actual.as_ref(), part.as_ref()))
    })
}

fn in_git_dir(path: &Path) -> bool {
    path.components()
        .any(|part| matches_component(part.as_ref(), Path::new(".git")))
}

fn expand(path: &Path, project: &Path, home: &Path) -> io::Result<PathBuf> {
    let joined = match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => project.join(path),
    };
    resolve(&joined)
}

#[derive(Debug)]
pub(crate) struct Paths {
    locations: Locations,
    read: Vec<PathBuf>,
    write: Vec<PathBuf>,
    deny: Vec<PathBuf>,
    default: Decision,
}

impl Paths {
    pub(crate) fn new(config: config::Paths, mut locations: Locations) -> Result<Self, String> {
        locations.home = resolve(&locations.home).map_err(|e| format!("home: {e}"))?;
        locations.project = expand(&locations.project, Path::new(""), &locations.home)
            .map_err(|e| format!("project: {e}"))?;
        for (key, path) in [
            ("config_dir", &mut locations.config_dir),
            ("data_dir", &mut locations.data_dir),
            ("auth_dir", &mut locations.auth_dir),
        ] {
            *path = expand(path, &locations.project, &locations.home)
                .map_err(|e| format!("{key}: {e}"))?;
        }

        let mut read = Vec::new();
        let mut write = vec![locations.project.clone()];
        let mut deny = Vec::new();
        for (key, entries, paths) in [
            ("read", config.read, &mut read),
            ("write", config.write, &mut write),
            ("deny", config.deny, &mut deny),
        ] {
            for entry in entries {
                let path = expand(Path::new(&entry), &locations.project, &locations.home)
                    .map_err(|e| format!("paths.{key}: {entry}: {e}"))?;
                if protected_by(&path, &locations.auth_dir) {
                    return Err(format!("paths.{key}: {entry} is inside auth_dir"));
                }

                paths.push(path);
            }
        }

        Ok(Self {
            locations,
            read,
            write,
            deny,
            default: config.default,
        })
    }
}

impl Policy {
    pub fn locations(&self) -> &Locations {
        &self.paths.locations
    }

    pub fn readable(&self) -> &[PathBuf] {
        &self.paths.read
    }

    pub fn writable(&self) -> &[PathBuf] {
        &self.paths.write
    }

    pub fn denied(&self) -> &[PathBuf] {
        &self.paths.deny
    }

    pub fn file(&self, grants: &Grants, access: FileAccess, path: &Path) -> Verdict {
        let locations = self.locations();
        let path = match expand(path, &locations.project, &locations.home) {
            Ok(path) => path,
            Err(error) => {
                return Verdict::Deny(format!("Cannot resolve {}: {error}", path.display()));
            }
        };

        if protected_by(&path, &locations.auth_dir)
            || self.denied().iter().any(|p| protected_by(&path, p))
        {
            return Verdict::Deny(format!("Denied path {}", path.display()));
        }

        let protected = access == FileAccess::Write
            && (protected_by(&path, &locations.config_dir)
                || protected_by(&path, &locations.data_dir)
                || in_git_dir(&path));
        if !protected
            && (self.writable().iter().any(|p| path.starts_with(p))
                || (access == FileAccess::Read
                    && self.readable().iter().any(|p| path.starts_with(p))))
        {
            return Verdict::Allow;
        }

        for grant in grants.iter() {
            if let Grant::File {
                path: root,
                access: granted,
                exact,
            } = grant
                && (*granted == FileAccess::Write || access == FileAccess::Read)
                && (if *exact {
                    path == *root
                } else {
                    !protected && path.starts_with(root)
                })
            {
                return Verdict::Allow;
            }
        }

        if !protected {
            match self.paths.default {
                Decision::Allow => return Verdict::Allow,
                Decision::Deny => {
                    return Verdict::Deny(format!("Unapproved path {}", path.display()));
                }
                Decision::Ask => {}
            }
        }

        let directory = path
            .parent()
            .filter(|p| !protected && !locations.home.starts_with(p));
        Verdict::Ask(Request {
            target: path.display().to_string(),
            grant: Grant::File {
                path: directory.unwrap_or(&path).to_owned(),
                access,
                exact: directory.is_none(),
            },
        })
    }
}
