mod support;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;

use support::{Project, Terminal};

fn assert_no_toml(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        assert_ne!(path.extension(), Some("toml".as_ref()), "{path:?}");
        if entry.file_type().unwrap().is_dir() {
            assert_no_toml(&path);
        }
    }
}

#[test]
fn print_uses_only_the_lua_provider() {
    let project = Project::new();
    project.run("project", &["-p", "hello"]).answer("MOCK-OK");
    let request = project.request();
    assert_eq!(request.body["model"], "mock");
    assert_eq!(request.headers["user-agent"], "moontack-test");
    let system = &request.body["messages"][0];
    assert_eq!(system["role"], "system");
    let prompt = system["content"][0]["text"].as_str().unwrap();
    assert!(prompt.starts_with("You are Moontack,"), "{prompt}");
    assert!(!prompt.contains("You are rig"));
    assert!(!project.root.join("home/.rig").try_exists().unwrap());
    assert_no_toml(&project.root);
}

#[test]
fn one_provider_routes_models_over_three_wires() {
    let project = Project::new();
    for (model, path, answer) in [
        ("mock", "/v1/chat/completions", "MOCK-OK"),
        ("claude/x", "/v1/messages", "CLAUDE-OK"),
        ("gpt", "/v1/responses", "RESP-OK"),
    ] {
        project
            .run("project", &["-m", &format!("lab/{model}"), "-p", "hi"])
            .answer(answer);
        let request = project.request();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, path);
        assert_eq!(request.body["model"], model);
        if path == "/v1/messages" {
            assert_eq!(request.headers["x-api-key"], "k");
            assert!(!request.headers.contains_key("authorization"));
        } else {
            assert_eq!(request.headers["authorization"], "Bearer k");
        }
    }
}

#[test]
fn saved_key_reaches_both_custom_wires_until_logout() {
    use std::os::unix::fs::PermissionsExt;

    let project = Project::new();
    project.use_saved_key();
    let missing = || {
        let output = project.run("project", &["-p", "hi"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            output.stderr.contains("moontack auth login lab"),
            "{output:?}"
        );
    };
    missing();
    let login = project.pipe("project", &["auth", "login", "lab"], b"  saved-token\n");
    assert!(login.status.success(), "{login:?}");
    assert!(login.stdout.contains("auth/keys/lab.json"));
    assert!(!login.stdout.contains("saved-token"));
    assert!(!login.stderr.contains("saved-token"));
    let file = project.root.join("data/auth/keys/lab.json");
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    for (model, answer, header, value) in [
        ("lab/mock", "MOCK-OK", "authorization", "Bearer saved-token"),
        ("lab/claude/x", "CLAUDE-OK", "x-api-key", "saved-token"),
    ] {
        project
            .run("project", &["-m", model, "-p", "hi"])
            .answer(answer);
        let request = project.request();
        assert_eq!(request.headers[header], value);
        assert_eq!(request.headers["user-agent"], "moontack-test");
    }

    assert!(
        project
            .run("project", &["auth", "logout", "lab"])
            .status
            .success()
    );
    assert!(!file.exists());
    missing();
}

#[test]
fn terminal_login_hides_the_key_and_restores_echo() {
    let project = Project::new();
    project.use_saved_key();
    let file = project.root.join("data/auth/keys/lab.json");
    let (status, output) = Terminal::login(&project, b"cancelled\x03");
    assert_eq!(status.code(), Some(130));
    assert!(!output.contains("cancelled"));
    assert!(!file.exists());
    let status = Terminal::terminated_login(&project);
    assert_eq!(status.signal(), Some(libc::SIGTERM));
    assert!(!file.exists());
    let (status, output) = Terminal::login(&project, b"typed-token\r");
    assert!(status.success(), "{output}");
    assert!(!output.contains("typed-token"));
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(saved, serde_json::json!({"key":"typed-token"}));
    assert!(!project.root.join("data/run").exists());
    assert!(!project.root.join("data/sessions").exists());
}

#[test]
fn key_changes_apply_to_an_open_terminal() {
    let project = Project::new();
    project.use_saved_key();
    let login = |key: &[u8]| {
        let login = project.pipe("project", &["auth", "login", "lab"], key);
        assert!(login.status.success(), "{login:?}");
    };
    login(b"first");
    let session = project.saved_session();
    assert_eq!(project.request().headers["authorization"], "Bearer first");
    let mut terminal = Terminal::resume(&project, &session);
    login(b"second");
    terminal.submit("hello again");
    terminal.wait_for("MOCK-OK");
    assert_eq!(project.request().headers["authorization"], "Bearer second");
    let logout = project.run("project", &["auth", "logout", "lab"]);
    assert!(logout.status.success(), "{logout:?}");
    terminal.submit("and again");
    terminal.wait_for("auth login lab");
}

#[test]
fn login_reports_a_broken_init_file() {
    let project = Project::new();
    fs::write(project.root.join("conf/init.lua"), "agent.provider(").unwrap();
    let output = project.pipe("project", &["auth", "login", "lab"], b"secret");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.contains("init.lua failed"), "{output:?}");
}

#[test]
fn invalid_logins_save_nothing() {
    let project = Project::new();
    for (name, hint) in [
        ("unknown-provider", "lab"),
        ("../lab", "invalid"),
        ("..", "invalid"),
        ("lab", "key_env"),
        ("chatgpt", "/login chatgpt"),
    ] {
        let output = project.pipe("project", &["auth", "login", name], b"secret");
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stderr.contains(hint), "{output:?}");
    }

    project.use_saved_key();
    for input in [" \n", "secret\nsecond", "secret\0"] {
        let output = project.pipe("project", &["auth", "login", "lab"], input.as_bytes());
        assert_eq!(output.status.code(), Some(2));
        assert!(!output.stderr.contains("secret"));
        assert!(!output.stdout.contains("secret"));
    }

    assert!(!project.root.join("data/auth").exists());
}

#[test]
fn logout_does_not_require_a_current_declaration() {
    let project = Project::new();
    project.use_saved_key();
    for name in ["lab", "openai"] {
        let login = project.pipe("project", &["auth", "login", name], b"token");
        assert!(login.status.success(), "{login:?}");
    }

    fs::remove_file(project.root.join("conf/init.lua")).unwrap();
    for name in ["lab", "openai"] {
        let args = ["auth", "logout", name];
        assert!(project.run("project", &args).status.success());
        assert_eq!(project.run("project", &args).status.code(), Some(1));
    }
}

#[test]
fn model_flag_overrides_lua_default() {
    let project = Project::new();
    project
        .run("project", &["--model", "lab/other", "-p", "hi"])
        .answer("MOCK-OK");
    assert_eq!(project.request().body["model"], "other");
}

#[test]
fn print_command_writes_to_stderr_without_saving_a_session() {
    let project = Project::new();
    let output = project.run("project", &["-p", "/rss"]);
    assert!(
        output.status.success() && output.stderr.contains("RSS-"),
        "{output:?}"
    );
    assert!(project.sessions().is_empty());
}

#[test]
fn resumed_tool_runs_in_original_project() {
    let project = Project::new();
    let session = project.saved_session();
    let output = project.run("elsewhere", &["-r", &session, "-p", "CWD"]);
    output.answer("TOOL=");
    assert!(
        output
            .stdout
            .contains(project.root.join("project").to_str().unwrap()),
        "{output:?}"
    );
    assert!(
        !output
            .stdout
            .contains(project.root.join("elsewhere").to_str().unwrap())
    );
}

#[test]
fn terminal_session_refuses_a_second_open() {
    let project = Project::new();
    let session = project.saved_session();
    let mut terminal = Terminal::resume(&project, &session);
    assert!(!terminal.output.contains("\x1b]2;rig"));
    let output = project.run("project", &["-r", &session, "-p", "again"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        output.stderr.contains("open in another moontack"),
        "{output:?}"
    );
    terminal.submit("/quit");
    assert!(terminal.finish().success());
}

#[test]
fn new_and_resume_replace_the_agent_and_release_the_old_session() {
    let project = Project::new();
    let session = project.saved_session();
    let mut terminal = Terminal::resume(&project, &session);
    let first = terminal.agent_after(None);
    terminal.submit("/new");
    let second = terminal.agent_after(Some(first));
    terminal.submit("hello again");
    terminal.wait_for("MOCK-OK");
    let sessions = project.sessions();
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    assert!(sessions.contains(&session));
    project
        .run("project", &["-r", &session, "-p", "released"])
        .answer("MOCK-OK");
    terminal.submit(&format!("/resume {session}"));
    terminal.agent_after(Some(second));
    terminal.wait_for("released");
    terminal.submit("/quit");
    assert!(terminal.finish().success());
}

#[test]
fn sigterm_prints_resume_hint_and_reaps_agent() {
    let project = Project::new();
    let session = project.saved_session();
    let mut terminal = Terminal::resume(&project, &session);
    let agent = terminal.agent_after(None);
    terminal.output.clear();
    assert_eq!(unsafe { libc::kill(terminal.pid(), libc::SIGTERM) }, 0);
    assert_eq!(terminal.finish().signal(), Some(libc::SIGTERM));
    assert!(
        terminal.output.contains("moontack --resume"),
        "{}",
        terminal.output
    );
    assert!(!terminal.output.contains("rig --resume"));
    assert_eq!(unsafe { libc::kill(agent, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[test]
fn agent_crash_restores_terminal() {
    let project = Project::new();
    let session = project.saved_session();
    let mut terminal = Terminal::resume(&project, &session);
    let agent = terminal.agent_after(None);
    terminal.output.clear();
    assert_eq!(unsafe { libc::kill(agent, libc::SIGKILL) }, 0);
    terminal.finish();
    for text in [
        "\x1b[?1049l",
        "\x1b[?25h",
        "\x1b[?2004l",
        "\x1b[?1004l",
        "\x1b[<2u",
        "The agent stopped",
    ] {
        assert!(
            terminal.output.contains(text),
            "missing {text:?} in {:?}",
            terminal.output
        );
    }
}

#[test]
fn late_init_error_is_reported_and_keeps_the_model() {
    let project = Project::new();
    let mut init = OpenOptions::new()
        .append(true)
        .open(project.root.join("conf/init.lua"))
        .unwrap();
    writeln!(init, r#"error("late boom")"#).unwrap();
    let output = project.run("project", &["-p", "hello"]);
    output.answer("MOCK-OK");
    assert!(output.stderr.contains("late boom"), "{output:?}");
    assert_eq!(project.request().body["model"], "mock");
}
