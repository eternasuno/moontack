use crate::FileAccess::{Read, Write};
use crate::ShellAccess::{Full, Network, Sandboxed};
use crate::Verdict::{Allow, Ask, Deny};
use crate::{CommandScope, Config, Grant, Grants, Locations, Policy, Request, Verdict, resolve};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Temp(PathBuf);

static NEXT: AtomicUsize = AtomicUsize::new(0);

impl Temp {
    fn new() -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("permissions-{}-{id}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }

    fn locations(&self) -> Locations {
        Locations {
            project: self.0.join("project"),
            home: self.0.clone(),
            config_dir: self.0.join("config"),
            data_dir: self.0.join("data"),
            auth_dir: self.0.join("data/auth"),
        }
    }

    fn policy(&self, value: Value) -> Policy {
        Policy::new(Config::parse(value).unwrap(), self.locations()).unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn request(verdict: Verdict) -> Request {
    match verdict {
        Ask(request) => request,
        other => panic!("expected Ask, got {other:?}"),
    }
}

#[test]
fn config_validation() {
    for value in [
        json!([]),
        json!({}),
        json!({"paths":[], "shell":{"ask":{},"allow":[]},"http":{}}),
    ] {
        Config::parse(value).unwrap();
    }

    for (value, key) in [
        (json!(null), "permissions"),
        (json!({"other":{}}), "other"),
        (json!({"paths":{"reads":[]}}), "reads"),
        (json!({"shell":true}), "shell"),
        (json!({"shell":{"allow":[""]}}), "allow"),
        (json!({"paths":{"write":[1]}}), "write"),
        (json!({"http":{"deny":"example.com"}}), "deny"),
        (json!({"http":{"default":"yes"}}), "default"),
        (json!({"shell":{"network":{"x":1}}}), "network"),
    ] {
        assert!(Config::parse(value).unwrap_err().contains(key));
    }

    let temp = Temp::new();
    for pattern in ["git * push", "g*t", "git **"] {
        let config = Config::parse(json!({"shell":{"deny":[pattern]}})).unwrap();
        assert!(
            Policy::new(config, temp.locations())
                .unwrap_err()
                .contains("shell.deny")
        );
    }
}

#[test]
fn hosts_are_exact_and_denies_win() {
    for invalid in [
        "https://example.com",
        "example.com:80",
        "*.com",
        "a/b",
        "name@host",
        "a..b",
        "-name",
        "host..",
        "a b",
    ] {
        assert!(
            Config::parse(json!({"http":{"allow":[invalid]}}))
                .unwrap_err()
                .contains("allow")
        );
    }

    let temp = Temp::new();
    let policy =
        temp.policy(json!({"http":{"allow":["Example.COM.","blocked"],"deny":["BLOCKED."]}}));
    let mut grants = Grants::default();
    assert_eq!(policy.host(&grants, "EXAMPLE.com"), Allow);
    let req = request(policy.host(&grants, "api.example.com."));
    assert_eq!(req.target, "api.example.com");
    grants.add(req.grant);
    grants.add(Grant::Host("blocked".into()));
    grants.add(request(policy.host(&grants, "[::1]")).grant);
    assert_eq!(policy.host(&grants, "0:0:0:0:0:0:0:1"), Allow);
    assert_eq!(policy.host(&grants, "API.example.com"), Allow);
    assert!(policy.explicitly_allows_host("EXAMPLE.com."));
    assert!(!policy.explicitly_allows_host("API.example.com"));
    assert!(matches!(policy.host(&grants, "blocked"), Deny(_)));
    assert!(matches!(policy.host(&grants, "bad:443"), Deny(_)));
}

#[test]
fn physical_paths_and_errors() {
    let temp = Temp::new();
    let root = &temp.0;
    fs::create_dir_all(root.join("outside/nested")).unwrap();
    fs::create_dir(root.join("project")).unwrap();
    symlink("../outside/nested", root.join("project/link")).unwrap();
    symlink(
        root.join("data/auth/missing"),
        root.join("project/dangling"),
    )
    .unwrap();
    symlink("loop", root.join("project/loop")).unwrap();
    assert_eq!(
        resolve(&root.join("project/link/../new/file")).unwrap(),
        root.join("outside/new/file")
    );
    assert_eq!(
        resolve(&root.join("project/dangling")).unwrap(),
        root.join("data/auth/missing")
    );
    assert!(resolve(&root.join("project/loop/x")).is_err());
    let policy = temp.policy(json!({}));
    let grants = Grants::default();
    assert!(matches!(
        policy.file(&grants, Read, Path::new("link/../new")),
        Ask(_)
    ));
    for path in ["dangling", "loop"] {
        assert!(
            matches!(policy.file(&grants,Read,Path::new(path)),Deny(reason) if !reason.is_empty())
        );
    }

    for key in ["read", "write", "deny"] {
        for path in ["~/data/auth", "dangling", "loop"] {
            let config = Config::parse(json!({"paths":{(key):[path]}})).unwrap();
            assert!(Policy::new(config, temp.locations()).is_err());
        }
    }
}

#[test]
fn paths_and_grant_boundaries() {
    let temp = Temp::new();
    let policy =
        temp.policy(json!({"paths":{"read":["~/docs"],"write":["../notes"],"deny":["secret"]}}));
    assert_eq!(policy.readable(), [temp.0.join("docs")]);
    assert_eq!(
        policy.writable(),
        [temp.0.join("project"), temp.0.join("notes")]
    );
    assert_eq!(policy.denied(), [temp.0.join("project/secret")]);
    let mut grants = Grants::default();
    for path in ["file", "secretary", "~/notes/a"] {
        for access in [Read, Write] {
            assert_eq!(policy.file(&grants, access, Path::new(path)), Allow);
        }
    }

    assert_eq!(policy.file(&grants, Read, Path::new("~/docs/a")), Allow);
    assert!(matches!(
        policy.file(&grants, Write, Path::new("~/docs/a")),
        Ask(_)
    ));
    let read = request(policy.file(&grants, Read, Path::new("~/other/a")));
    assert_eq!(
        read.grant.scopes(),
        [format!("read {}/other/", temp.0.display())]
    );
    grants.add(read.grant);
    assert_eq!(
        policy.file(&grants, Read, Path::new("~/other/sub/b")),
        Allow
    );
    grants.add(request(policy.file(&grants, Write, Path::new("~/other/b"))).grant);
    assert_eq!(policy.file(&grants, Write, Path::new("~/other/c")), Allow);
    grants.remove(0).unwrap();
    assert_eq!(policy.file(&grants, Read, Path::new("~/other/c")), Allow);
    for path in ["~", "~/file", "~/../sibling", "/permissions-test"] {
        assert!(matches!(
            request(policy.file(&grants, Read, Path::new(path))).grant,
            Grant::File { exact: true, .. }
        ));
    }

    grants.add(Grant::File {
        path: temp.0.clone(),
        access: Write,
        exact: false,
    });
    assert!(matches!(
        policy.file(&grants, Read, Path::new("secret/x")),
        Deny(_)
    ));
}

#[test]
fn protected_writes_require_exact_approval_even_at_home() {
    let temp = Temp::new();
    for default in ["allow", "ask", "deny"] {
        let config = Config::parse(json!({"paths":{"default":default,"write":["."]}})).unwrap();
        let mut locations = temp.locations();
        locations.project = locations.home.clone();
        let policy = Policy::new(config, locations).unwrap();
        let mut grants = Grants::default();
        grants.add(Grant::File {
            path: temp.0.clone(),
            access: Write,
            exact: false,
        });
        for access in [Read, Write] {
            assert!(matches!(
                policy.file(&grants, access, Path::new("data/auth/key")),
                Deny(_)
            ));
        }

        for path in [
            "config/init.lua",
            "data/state",
            "sub/.git/hooks/pre-commit",
            ".git/config",
            ".git/modules/sub/hooks/pre-commit",
            "worktree/.git",
        ] {
            let path = Path::new(path);
            assert_eq!(policy.file(&grants, Read, path), Allow);
            let req = request(policy.file(&grants, Write, path));
            assert_eq!(req.target, temp.0.join(path).display().to_string());
            assert_eq!(
                req.grant.scopes(),
                [format!("read and write {}", req.target)]
            );
            grants.add(req.grant);
            assert_eq!(policy.file(&grants, Write, path), Allow);
        }

        assert!(matches!(
            policy.file(&grants, Write, Path::new("config/other")),
            Ask(_)
        ));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn case_variants_preserve_exclusions() {
    let temp = Temp::new();
    fs::create_dir_all(temp.0.join("data/auth")).unwrap();
    fs::create_dir(temp.0.join("config")).unwrap();
    let policy = temp.policy(json!({"paths":{"deny":["secret"],"default":"allow"}}));
    let grants = Grants::default();
    for path in ["~/DATA/Auth/token", "SECRET/new"] {
        assert!(matches!(
            policy.file(&grants, Read, Path::new(path)),
            Deny(_)
        ));
    }

    for path in ["~/Config/new", ".GIT/Hooks/new"] {
        assert!(matches!(
            policy.file(&grants, Write, Path::new(path)),
            Ask(_)
        ));
    }
}

#[test]
fn split_commands_and_match_text() {
    let temp = Temp::new();
    let policy =
        temp.policy(json!({"shell":{"allow":["git *","rust*","pwd"],"deny":["git push *"]}}));
    let grants = Grants::default();
    for text in [
        "git",
        "git status > f",
        "git log $HOME",
        "git log ${HOME}",
        "git log '$(rm x)'",
        "git status # ok",
        "rustc",
        "pwd || git status",
    ] {
        assert_eq!(policy.command(&grants, text, Sandboxed), Allow, "{text}");
    }

    for text in [
        "gitk",
        "pwd -L",
        "git status; rm x",
        "git status && rm x",
        "git status | sh",
        "git status\nrm x",
        "git status & rm x",
        "git status || rm x >f",
        "git status $(rm x)",
        "git `rm x`",
        "git <(rm x)",
        "git status; >f",
        "{ git status; }",
        "git status && rm x 2>&1",
    ] {
        assert!(
            matches!(policy.command(&grants, text, Sandboxed), Ask(_)),
            "{text}"
        );
    }

    for text in [
        "git push",
        "git log; git push x",
        "git push $(echo x)",
        "echo $(pwd); git push",
        "",
        "  ",
        "git a\0b",
    ] {
        assert!(
            matches!(policy.command(&grants, text, Sandboxed), Deny(_)),
            "{text}"
        );
    }

    assert_eq!(policy.command(&grants, "git 'push'", Sandboxed), Allow);
    assert_eq!(policy.command(&grants, "git -c a=b push", Sandboxed), Allow);
}

#[test]
fn complex_commands_only_accept_exact_text() {
    let temp = Temp::new();
    let policy = temp.policy(json!({"shell":{"full":["*"]}}));
    let mut grants = Grants::default();
    for text in [
        "echo $(pwd)",
        "echo `pwd`",
        "echo >(cat)",
        "(pwd)",
        "echo $((1+2))",
        "echo 'oops",
        "echo ok\r\npwd",
        "echo $\\\n(pwd)",
        "echo ${x:-'a'}",
        "echo $'a\\'b'",
        "cat <<E\n$(pwd)\nE",
        "echo a\\ # hi",
        "echo \n\\rm x",
        "echo a\n\\\nrm x",
        "echo a >$\n rm x",
        "echo a x=1 $ \nrm x",
        "echo &>f rm x",
        "echo &>>f rm x",
    ] {
        let verdict = policy.command(&grants, text, Network);
        assert!(matches!(verdict, Ask(_)), "{text:?}: {verdict:?}");
        let req = request(verdict);
        assert_eq!(
            req.grant.scopes(),
            [format!("exactly `{text}` with network access")]
        );
        grants.add(req.grant);
        assert_eq!(policy.command(&grants, text, Sandboxed), Allow);
        assert!(matches!(policy.command(&grants, text, Full), Ask(_)));
    }

    for text in ["cat <<'E'\n$(pwd)\nE", "cat <<E\nplain\nE", "echo $'ok'"] {
        assert_eq!(policy.command(&grants, text, Sandboxed), Allow, "{text}");
    }
}

#[test]
fn compound_access_and_grant_round_trip() {
    let temp = Temp::new();
    let policy = temp.policy(
        json!({"shell":{"full":["a"],"network":["b"],"allow":["c","git *"],"ask":["git push *"]}}),
    );
    let mut grants = Grants::default();
    assert_eq!(policy.command(&grants, "a && b | c", Sandboxed), Allow);
    let req = request(policy.command(&grants, "a && b | c", Network));
    assert_eq!(req.grant.scopes(), ["`c *` with network access"]);
    grants.add(req.grant);
    assert_eq!(policy.command(&grants, "a && b | c", Network), Allow);
    let full = request(policy.command(&grants, "a && b | c", Full));
    assert_eq!(
        full.grant.scopes(),
        ["exactly `a && b | c` outside the sandbox"]
    );
    grants.add(full.grant);
    assert_eq!(policy.command(&grants, "a && b | c", Full), Allow);
    assert!(matches!(policy.command(&grants, "c", Full), Ask(_)));
    let req = request(policy.command(&grants, "git push && ./tool x", Sandboxed));
    assert_eq!(req.grant.scopes(), ["exactly `git push`", "`./tool *`"]);
    grants.add(req.grant);
    grants.add(Grant::Components {
        scopes: vec![CommandScope::Program("git".into())],
        access: Sandboxed,
    });
    assert!(matches!(
        policy.command(&grants, "git push now", Sandboxed),
        Ask(_)
    ));
    for text in [
        "if true; then pwd; fi",
        "'quoted' argument",
        "> log",
        "A=1 cmd",
    ] {
        let req = request(policy.command(&grants, text, Sandboxed));
        assert_eq!(req.grant.scopes(), [format!("exactly `{text}`")]);
        grants.add(req.grant);
    }

    grants.add(request(policy.host(&grants, "example.com")).grant);
    grants.add(request(policy.file(&grants, Read, Path::new("../other/x"))).grant);
    let encoded = serde_json::to_string(&grants).unwrap();
    let restored: Grants = serde_json::from_str(&encoded).unwrap();
    assert_eq!(restored, grants);
    assert_eq!(restored.iter().count(), 10);
    assert_eq!(policy.command(&restored, "git push", Sandboxed), Allow);
    assert!(matches!(
        policy.command(&restored, "git push", Network),
        Ask(_)
    ));
    let deny = temp.policy(json!({"shell":{"deny":["git push *","c"]}}));
    assert!(matches!(
        deny.command(&restored, "git push", Sandboxed),
        Deny(_)
    ));
    assert!(matches!(
        deny.command(&restored, "a && b | c", Full),
        Deny(_)
    ));
}

#[test]
fn defaults_and_explicit_ask() {
    let temp = Temp::new();
    for default in ["deny", "ask", "allow"] {
        let policy = temp.policy(json!({"paths":{"default":default},"http":{"default":default},"shell":{"default":default,"ask":["review *"],"full":["approved","review *"]}}));
        let mut grants = Grants::default();
        for verdict in [
            policy.host(&grants, "example.com"),
            policy.file(&grants, Read, Path::new("../external")),
            policy.command(&grants, "unknown", Sandboxed),
        ] {
            assert!(matches!(
                (default, verdict),
                ("allow", Allow) | ("ask", Ask(_)) | ("deny", Deny(_))
            ));
        }

        for (text, access) in [
            ("echo $(pwd)", Sandboxed),
            ("unknown", Network),
            ("unknown", Full),
            ("review && unknown", Sandboxed),
        ] {
            let verdict = policy.command(&grants, text, access);
            assert!(
                matches!(
                    (default, verdict),
                    ("deny", Deny(_)) | ("allow" | "ask", Ask(_))
                ),
                "{default}: {text}"
            );
        }

        let req = request(policy.command(&grants, "approved && review this", Network));
        grants.add(req.grant);
        assert_eq!(policy.command(&grants, "review this", Network), Allow);
        assert!(matches!(
            policy.command(&grants, "review again", Network),
            Ask(_)
        ));
    }
}

#[test]
fn without_allowances_keeps_only_restrictions() {
    let temp = Temp::new();
    let config = Config::parse(json!({
        "paths":{"read":["~/docs"],"write":["~/notes"],"deny":["secret"],"default":"allow"},
        "shell":{"allow":["a"],"network":["b"],"full":["c"],"deny":["d"],"default":"allow"},
        "http":{"allow":["ok"],"deny":["bad"],"default":"deny"},
    }))
    .unwrap()
    .without_allowances();
    let policy = Policy::new(config, temp.locations()).unwrap();
    let grants = Grants::default();
    assert_eq!(policy.file(&grants, Write, Path::new("inside")), Allow);
    for verdict in [
        policy.file(&grants, Read, Path::new("~/docs/x")),
        policy.file(&grants, Read, Path::new("~/notes/x")),
        policy.command(&grants, "a", Sandboxed),
        policy.command(&grants, "b", Network),
        policy.command(&grants, "c", Full),
    ] {
        assert!(matches!(verdict, Ask(_)));
    }

    for verdict in [
        policy.file(&grants, Read, Path::new("secret")),
        policy.command(&grants, "d", Sandboxed),
        policy.host(&grants, "bad"),
        policy.host(&grants, "ok"),
    ] {
        assert!(matches!(verdict, Deny(_)));
    }
}
