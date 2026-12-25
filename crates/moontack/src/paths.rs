use std::{env, ffi::OsString, path::PathBuf};

pub fn config() -> Result<PathBuf, String> {
    directory(
        "MOONTACK_CONFIG",
        "XDG_CONFIG_HOME",
        ".config",
        |key| env::var_os(key),
        env::home_dir(),
    )
}

pub fn data() -> Result<PathBuf, String> {
    directory(
        "MOONTACK_DATA",
        "XDG_DATA_HOME",
        ".local/share",
        |key| env::var_os(key),
        env::home_dir(),
    )
}

fn directory(
    explicit: &str,
    xdg: &str,
    default: &str,
    variable: impl Fn(&str) -> Option<OsString>,
    home: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let path = if let Some(value) = variable(explicit).filter(|v| !v.is_empty()) {
        PathBuf::from(value)
    } else if let Some(base) = variable(xdg).map(PathBuf::from).filter(|p| p.is_absolute()) {
        base.join("moontack")
    } else {
        let home = home
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| format!("no home directory, set {explicit}"))?;
        home.join(default).join("moontack")
    };

    std::path::absolute(path).map_err(|error| format!("{explicit}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_precedence() {
        let here = env::current_dir().unwrap();
        for (explicit, xdg, expected) in [
            ("/custom", "/xdg", PathBuf::from("/custom")),
            ("local", "/xdg", here.join("local")),
            ("", "/xdg", PathBuf::from("/xdg/moontack")),
            ("", "relative", PathBuf::from("/home/.config/moontack")),
            ("", "", PathBuf::from("/home/.config/moontack")),
        ] {
            let path = directory(
                "MOONTACK_CONFIG",
                "XDG_CONFIG_HOME",
                ".config",
                |key| match key {
                    "MOONTACK_CONFIG" => Some(explicit.into()),
                    "XDG_CONFIG_HOME" => Some(xdg.into()),
                    _ => None,
                },
                Some("/home".into()),
            )
            .unwrap();
            assert_eq!(path, expected);
        }
    }

    #[test]
    fn missing_home_names_the_override() {
        let error = directory(
            "MOONTACK_DATA",
            "XDG_DATA_HOME",
            ".local/share",
            |_| None,
            None,
        )
        .unwrap_err();
        assert!(error.contains("MOONTACK_DATA"));
    }
}
