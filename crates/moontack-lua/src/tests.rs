use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Instant;

use rig_basics::approval::ALLOW;
use rig_harness::ask::{Answer, AskPlugin};
use rig_harness::rig_core::Model;
use rig_harness::rig_core::test_utils::{MockRuntime, MockScript};
use rig_harness::rig_ecs::model::ModelChoice;
use rig_harness_test_support::{
    AnswerAsks, Answers, Collected, Ended, MemoryStore, ToolOutputs, app_on, calls, collect,
    connect, log_ended, log_tool_outputs, reply, run_until, scratch_home,
};
use serde_json::json;

use super::*;

const INIT: &str = "require('demo').setup()";

const DEMO: &str = r#"
local M = {}

function M.setup()
  agent.tool({
    name = "add",
    description = "Add two integers",
    parameters = {
      type = "object",
      properties = { a = { type = "integer" }, b = { type = "integer" } },
    },
    run = function(args) return tostring(args.a + (args.b or 10)) end,
  })
  agent.tool({ name = "fail", description = "Fails", run = function() error("boom") end })
  agent.tool({
    name = "spin",
    description = "Never ends",
    run = function() while true do pcall(function() while true do end end) end end,
  })
  agent.tool({
    name = "guarded",
    description = "Asks first",
    confirm = true,
    run = function() return "ran" end,
  })
  agent.command("rss", "Show unread items", function(text) return "unread: " .. text end)
end

return M
"#;

type Script = Model<MockScript, MockRuntime>;

type DoneWhen = fn(&World) -> bool;

fn app_with(
    name: &str,
    model: &Script,
    init: Option<&str>,
    approvals: usize,
) -> (App, Entity, impl Fn(&mut App, DoneWhen)) {
    let (home, setup) = setup_with(name, init);
    app_from_setup(home, setup, model, approvals)
}

fn setup_with(name: &str, init: Option<&str>) -> (Home, LuaSetup) {
    setup_with_timeout(name, init, Duration::from_millis(300))
}

fn setup_with_timeout(name: &str, init: Option<&str>, timeout: Duration) -> (Home, LuaSetup) {
    let home = scratch_home(name);
    let root = home.root().to_path_buf();
    fs::create_dir_all(root.join("lua")).unwrap();
    let project = root.join("project");
    fs::create_dir(&project).unwrap();

    if let Some(init) = init {
        fs::write(root.join("init.lua"), init).unwrap();
        fs::write(root.join("lua/demo.lua"), DEMO).unwrap();
    }

    let env = LuaEnv {
        config_dir: root,
        project: ProjectRoot(project),
        processes: Processes::default(),
    };
    (home, load_with_timeout(env, timeout))
}

fn app_from_setup(
    home: Home,
    setup: LuaSetup,
    model: &Script,
    approvals: usize,
) -> (App, Entity, impl Fn(&mut App, DoneWhen)) {
    let (mut app, wakes) = app_on(&MemoryStore::default());
    app.insert_resource(RigHome(home))
        .add_plugins((AgentPlugin, SessionLogPlugin, CommandPlugin, setup.plugin))
        .init_resource::<Ended>()
        .add_observer(log_ended)
        .init_resource::<ToolOutputs>()
        .add_observer(log_tool_outputs);

    if approvals > 0 {
        app.add_plugins((AskPlugin, AnswerAsks))
            .insert_resource(Answers::new((0..approvals).map(|_| Answer::choice(ALLOW))));
    }

    collect::<Notice>(&mut app);
    let connection = connect(model).unwrap();
    let agent = spawn_root(app.world_mut(), connection).id();
    app.finish();
    app.update();

    (app, agent, move |app, until| run_until(app, &wakes, until))
}

fn send(app: &mut App, agent: Entity, text: &str) {
    app.world_mut()
        .trigger(Deliver::new(agent, text, DeliveryMode::Steer));
}

fn output(app: &App, call: &str) -> String {
    app.world().resource::<ToolOutputs>().0[call].clone()
}

fn approved_calls(name: &str, scripts: &[(&str, &str)]) -> App {
    let turns = scripts
        .iter()
        .map(|(id, code)| calls(id, "run_lua", json!({ "code": code })));
    let model = Model::from_stream_turns(turns.chain([reply("done")]));
    let (mut app, agent, run) = app_with(name, &model, None, scripts.len());
    send(&mut app, agent, "Go.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);
    assert_eq!(app.world().resource::<Answers>().asked.len(), scripts.len());

    app
}

fn interrupt_app(
    name: &str,
    init: &str,
    tool: &str,
    args: serde_json::Value,
) -> (App, Entity, PathBuf) {
    let model = Model::from_stream_turns([
        calls("first", tool, args),
        calls("next", "add", json!({ "a": 32, "b": 10 })),
        reply("done"),
    ]);
    let init = format!("{INIT}\n{init}");
    let (home, setup) = setup_with_timeout(name, Some(&init), Duration::from_secs(20));
    let (app, agent, _) = app_from_setup(home, setup, &model, usize::from(tool == "run_lua"));
    let project = app.world().resource::<ProjectRoot>().0.clone();

    (app, agent, project)
}

fn poll(app: &mut App, waiting_for: &str, mut ready: impl FnMut(&mut World) -> bool) {
    let started = Instant::now();

    loop {
        app.update();
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "timed out waiting for {waiting_for}"
        );

        if ready(app.world_mut()) {
            break;
        }

        std::thread::sleep(Duration::from_millis(10));
    }
}

fn check_next_turn(app: &mut App, agent: Entity) {
    poll(app, "interrupted turn to end", |world| {
        world.resource::<Ended>().0.len() == 1
    });
    send(app, agent, "Add.");
    poll(app, "next turn to finish", |world| {
        world.resource::<Ended>().0.len() == 2
    });
    assert_eq!(output(app, "next"), "42");
}

const SHELL: &str = r#"sh("trap '' TERM; sleep 30 & echo $$ > shell.pid; wait")"#;

struct ShellGroup(String);

impl Drop for ShellGroup {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = std::process::Command::new("/bin/kill")
                .args(["-KILL", "--", &self.0])
                .output();
        }
    }
}

fn group_alive(group: &ShellGroup) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", "--", &group.0])
        .output()
        .unwrap()
        .status
        .success()
}

fn check_shell_interrupt(mut app: App, agent: Entity, project: PathBuf) {
    send(&mut app, agent, "Run.");
    let path = project.join("shell.pid");
    poll(&mut app, "shell and child to start", |_| {
        fs::read_to_string(&path).is_ok_and(|pid| pid.ends_with('\n'))
    });
    let pid: u32 = fs::read_to_string(path).unwrap().trim().parse().unwrap();
    assert!(pid > 1);
    let group = ShellGroup(format!("-{pid}"));
    assert!(group_alive(&group), "shell group {pid} never started");
    app.world_mut().trigger(StopTurn::new(agent));
    poll(&mut app, "shell process group to disappear", |_| {
        !group_alive(&group)
    });
    drop(group);
    check_next_turn(&mut app, agent);
}

#[test]
fn stop_turn_kills_plugin_shell_group() {
    let init = format!(
        r#"agent.tool({{ name = "block", description = "Run shell", run = function() {SHELL} end }})"#
    );
    let (app, agent, project) = interrupt_app("plugin_shell", &init, "block", json!({}));
    check_shell_interrupt(app, agent, project);
}

#[test]
fn stop_turn_kills_run_lua_shell_group() {
    let (app, agent, project) = interrupt_app("lua_shell", "", "run_lua", json!({ "code": SHELL }));
    check_shell_interrupt(app, agent, project);
}

#[test]
fn stop_turn_interrupts_plugin_loop() {
    let init = r#"
        agent.tool({ name = "block", description = "Spin", run = function()
            fs.write("started", "")
            while true do pcall(function() while true do end end) end
        end })
    "#;
    let (mut app, agent, project) = interrupt_app("plugin_loop", init, "block", json!({}));
    send(&mut app, agent, "Run.");
    poll(&mut app, "plugin loop to start", |_| {
        project.join("started").exists()
    });
    app.world_mut().trigger(StopTurn::new(agent));
    check_next_turn(&mut app, agent);
}

#[test]
fn stop_turn_interrupts_run_lua_loop() {
    let code = r#"
        local count = 0
        while true do
            pcall(function()
                while true do
                    count += 1
                    fs.write("count", tostring(count))
                end
            end)
        end
    "#;
    let (mut app, agent, project) =
        interrupt_app("lua_loop", "", "run_lua", json!({ "code": code }));
    let path = project.join("count");
    send(&mut app, agent, "Run.");
    poll(&mut app, "run_lua counter to advance", |_| {
        fs::read_to_string(&path).is_ok_and(|value| value.parse::<u64>().is_ok_and(|n| n > 1))
    });
    app.world_mut().trigger(StopTurn::new(agent));
    let mut last = String::new();
    let mut changed = Instant::now();
    poll(&mut app, "run_lua counter to stop", |_| {
        let value = fs::read_to_string(&path).unwrap();

        if value != last {
            last = value;
            changed = Instant::now();
        }

        !last.is_empty() && changed.elapsed() >= Duration::from_millis(500)
    });
}

struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "");
    }
}

#[test]
fn stop_turn_skips_queued_plugin_call() {
    let init = r#"
        agent.command("hold", "Hold VM", function()
            fs.write("holding", "")
            while not pcall(fs.read, "release") do end

            return "released"
        end)
        agent.tool({ name = "mark", description = "Mark", run = function()
            fs.write("marker", "")
        end })
    "#;
    let (mut app, agent, project) = interrupt_app("queued_plugin", init, "mark", json!({}));
    let release = Release(project.join("release"));
    send(&mut app, agent, "/hold");
    poll(&mut app, "slash command to hold VM", |_| {
        project.join("holding").exists()
    });
    send(&mut app, agent, "Mark.");
    poll(&mut app, "marker call to start", |world| {
        world
            .query_filtered::<&ToolRequest, With<Started>>()
            .iter(world)
            .any(|request| request.call.id.to_string() == "first")
    });
    app.world_mut().trigger(StopTurn::new(agent));
    app.update();
    drop(release);
    check_next_turn(&mut app, agent);
    assert!(!project.join("marker").try_exists().unwrap());
}

#[test]
fn run_lua_without_approval_cannot_write() {
    let model = Model::from_stream_turns([
        calls(
            "write",
            "run_lua",
            json!({ "code": "fs.write('blocked', 'ran')" }),
        ),
        reply("done"),
    ]);
    let (mut app, agent, run) = app_with("run_lua_without_approval_cannot_write", &model, None, 0);
    send(&mut app, agent, "Go.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    assert!(output(&app, "write").contains("approval"));
    let blocked = app.world().resource::<ProjectRoot>().0.join("blocked");
    assert!(!blocked.try_exists().unwrap());
}

#[test]
fn run_lua_returns_values_from_fresh_vms() {
    let app = approved_calls(
        "run_lua_returns_values_from_fresh_vms",
        &[
            ("string", "saved = 'hello'\n\nreturn saved"),
            (
                "table",
                "return { fresh = saved == nil, isolated = agent == nil }",
            ),
        ],
    );

    assert_eq!(output(&app, "string"), "hello");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output(&app, "table")).unwrap(),
        json!({"fresh": true, "isolated": true})
    );
}

#[test]
fn run_lua_loads_modules_from_home_and_reads_and_writes_in_project() {
    let code = r#"
        local message = require("greeting")
        fs.write("note", message)

        return fs.read("note")
    "#;
    let model = Model::from_stream_turns([
        calls("files", "run_lua", json!({ "code": code })),
        reply("done"),
    ]);
    let (mut app, agent, run) = app_with("run_lua_files", &model, Some(INIT), 1);
    let module = RigHome::of(app.world()).root().join("lua/greeting.lua");
    fs::write(module, "return 'hello from home'").unwrap();
    send(&mut app, agent, "Go.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    assert_eq!(output(&app, "files"), "hello from home");
    let note = app.world().resource::<ProjectRoot>().0.join("note");
    assert_eq!(fs::read_to_string(note).unwrap(), "hello from home");
}

#[test]
fn sh_returns_both_streams_and_nonzero_status() {
    let app = approved_calls(
        "sh_returns_both_streams_and_nonzero_status",
        &[("shell", "return sh('printf out; printf err >&2; exit 7')")],
    );

    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output(&app, "shell")).unwrap(),
        json!({"stdout":"out", "stderr":"err", "code":7})
    );
}

#[test]
fn sh_timeout_stops_the_background_child_promptly() {
    let started = Instant::now();
    let app = approved_calls(
        "sh_timeout_stops_the_background_child_promptly",
        &[("sleep", "return sh('sleep 10 & echo $! > child.pid; wait')")],
    );
    let elapsed = started.elapsed();
    let error = output(&app, "sleep");
    assert!(error.contains("timeout"), "{error}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");

    let path = app.world().resource::<ProjectRoot>().0.join("child.pid");
    let pid: u32 = fs::read_to_string(path).unwrap().trim().parse().unwrap();
    let status = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    assert!(status.stderr.is_empty(), "{status:?}");
    let state = String::from_utf8(status.stdout).unwrap();
    assert!(
        (status.status.code() == Some(1) && state.is_empty()) || state.trim().starts_with('Z'),
        "child {pid}: {state}"
    );
}

#[test]
fn json_decodes_null_and_round_trips_nested_tables() {
    let code = r#"
        assert(json.decode("null") == nil)
        local value = { item = { count = 2, tags = { "a", "b" } } }

        return json.decode(json.encode(value))
    "#;
    let app = approved_calls("json_round_trip", &[("json", code)]);

    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output(&app, "json")).unwrap(),
        json!({"item":{"count":2,"tags":["a","b"]}})
    );
}

#[test]
fn http_get_returns_bodies_reports_errors_and_follows_redirects() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for (path, status, body) in [
            ("/ok", "200 OK", "first"),
            ("/missing", "404 Not Found", "missing"),
            (
                "/redirect",
                "301 Moved Permanently\r\nLocation: /target",
                "",
            ),
            ("/target", "200 OK", "second"),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&stream).lines();
            let request = lines.next().unwrap().unwrap();
            assert!(request.starts_with(&format!("GET {path} ")), "{request}");
            while !lines.next().unwrap().unwrap().is_empty() {}

            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let app = approved_calls(
        "http_get_responses",
        &[
            ("ok", &format!("return http.get('http://{addr}/ok')")),
            (
                "missing",
                &format!(
                    r#"
                    local ok, err = pcall(http.get, "http://{addr}/missing")
                    assert(not ok)

                    return tostring(err)
                "#
                ),
            ),
            (
                "redirect",
                &format!("return http.get('http://{addr}/redirect')"),
            ),
        ],
    );

    assert_eq!(output(&app, "ok"), "first");
    assert!(output(&app, "missing").contains("404"));
    assert_eq!(output(&app, "redirect"), "second");
    server.join().unwrap();
}

#[test]
fn http_get_times_out_when_the_server_never_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let code = format!("return http.get('http://{addr}/')");
    let app = approved_calls("http_get_timeout", &[("request", &code)]);
    let error = output(&app, "request");
    assert!(error.contains("timeout"), "{error}");
}

#[test]
fn run_lua_without_init_recovers_after_timeout() {
    let app = approved_calls(
        "run_lua_without_init_recovers_after_timeout",
        &[("spin", "while true do end"), ("next", "return 'ready'")],
    );

    assert!(output(&app, "spin").contains("timeout"));
    assert_eq!(output(&app, "next"), "ready");
}

#[test]
fn ten_calls_return_correct_results() {
    let mut turns: Vec<_> = (0..10)
        .map(|i| calls(&i.to_string(), "add", json!({ "a": i, "b": null })))
        .collect();
    turns.push(reply("done"));
    let model = Model::from_stream_turns(turns);
    let (mut app, agent, run) = app_with("ten_calls_return_correct_results", &model, Some(INIT), 0);
    send(&mut app, agent, "Add.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    for i in 0..10 {
        assert_eq!(output(&app, &i.to_string()), (i + 10).to_string());
    }
}

#[test]
fn errors_and_endless_loops_leave_the_vm_usable() {
    let model = Model::from_stream_turns([
        calls("fail", "fail", json!({})),
        calls("spin", "spin", json!({})),
        calls("add", "add", json!({ "a": 1, "b": 2 })),
        reply("done"),
    ]);
    let (mut app, agent, run) = app_with(
        "errors_and_endless_loops_leave_the_vm_usable",
        &model,
        Some(INIT),
        0,
    );
    send(&mut app, agent, "Go.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    assert!(output(&app, "fail").contains("boom"));
    assert!(output(&app, "spin").contains("timeout"));
    assert_eq!(output(&app, "add"), "3");
}

#[test]
fn confirmed_tool_does_not_run_without_approval() {
    let model = Model::from_stream_turns([calls("1", "guarded", json!({})), reply("done")]);
    let (mut app, agent, run) = app_with(
        "confirmed_tool_does_not_run_without_approval",
        &model,
        Some(INIT),
        0,
    );
    send(&mut app, agent, "Go.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    assert!(output(&app, "1").contains("approval"));
}

#[test]
fn command_output_is_shown_but_not_sent_to_the_model() {
    let model = Model::from_stream_turns([reply("hello")]);
    let (mut app, agent, run) = app_with(
        "command_output_is_shown_but_not_sent_to_the_model",
        &model,
        Some(INIT),
        0,
    );
    send(&mut app, agent, "/rss today");
    run(&mut app, |world| {
        let notices = &world.resource::<Collected<Notice>>().0;
        notices.iter().any(|notice| notice.text == "unread: today")
    });
    assert!(model.requests().is_empty());
    send(&mut app, agent, "Hi.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    assert!(!format!("{:?}", model.requests()).contains("unread: today"));
}

#[test]
fn broken_init_is_reported_and_the_agent_still_answers() {
    let model = Model::from_stream_turns([reply("hello")]);
    let (mut app, agent, run) = app_with(
        "broken_init_is_reported_and_the_agent_still_answers",
        &model,
        Some("error('bad init')"),
        0,
    );
    send(&mut app, agent, "Hi.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    let notices = &app.world().resource::<Collected<Notice>>().0;
    assert!(
        notices
            .iter()
            .any(|notice| notice.text.contains("bad init"))
    );
}

#[test]
fn failed_init_keeps_configuration_and_live_tools() {
    let init = r#"
        agent.provider({ name = "gateway" })
        agent.config({ model = { default = "deepseek/deepseek-flash" }, demo = { active = true } })
        agent.tool({ name = "hello", description = "Greet", run = function() return "alive" end })
        error("boom")
    "#;
    let (home, setup) = setup_with("failed_init_keeps_configuration", Some(init));
    assert_eq!(setup.providers, [json!({"name": "gateway"})]);
    assert_eq!(
        toml::from_str::<serde_json::Value>(&setup.settings).unwrap(),
        json!({"demo": {"active": true}})
    );

    let model = Model::from_stream_turns([calls("greet", "hello", json!({})), reply("done")]);
    let (mut app, agent, run) = app_from_setup(home, setup, &model, 0);
    assert_eq!(
        app.world().get::<ModelChoice>(agent).unwrap().0,
        "deepseek/deepseek-flash"
    );
    send(&mut app, agent, "Go.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    assert_eq!(output(&app, "greet"), "alive");
    let notices = &app.world().resource::<Collected<Notice>>().0;
    assert!(
        notices
            .iter()
            .any(|notice| notice.text.starts_with("init.lua failed: ")
                && notice.text.contains("boom"))
    );
}

#[test]
fn config_merges_settings_and_excludes_model_and_prompt() {
    let init = r#"
        agent.config({ demo = { nested = { a = 1, b = 2 }, items = { 1, 2 } }, model = { default = "first" } })
        agent.config({ demo = { nested = { b = 3 }, items = { 4 } }, model = { effort = "off" }, system_prompt = "Hi" })
    "#;
    let (_, setup) = setup_with("config_merge", Some(init));
    assert_eq!(setup.plugin.error, None);
    assert_eq!(setup.plugin.defaults.default.as_deref(), Some("first"));
    assert_eq!(
        toml::from_str::<serde_json::Value>(&setup.settings).unwrap(),
        json!({"demo": {"nested": {"a": 1, "b": 3}, "items": [4]}})
    );
}

#[test]
fn config_rejects_a_table_mixing_items_and_keys() {
    let init = "agent.config({ demo = { 1, enabled = true } })";
    let (_, setup) = setup_with("config_mixed", Some(init));
    assert!(
        setup
            .plugin
            .error
            .unwrap()
            .contains("expected a string key")
    );
    assert_eq!(setup.settings, "");
}

#[test]
fn init_timeout_keeps_configuration_and_live_tools() {
    let init = r#"
        agent.config({ model = { default = "deepseek/deepseek-flash" } })
        agent.tool({ name = "hello", description = "Greet", run = function() return "alive" end })
        while true do end
    "#;
    let (home, setup) = setup_with("init_timeout", Some(init));
    assert!(setup.plugin.error.as_ref().unwrap().contains("timeout"));
    assert_eq!(
        setup.plugin.defaults.default.as_deref(),
        Some("deepseek/deepseek-flash")
    );

    let model = Model::from_stream_turns([calls("greet", "hello", json!({})), reply("done")]);
    let (mut app, agent, run) = app_from_setup(home, setup, &model, 0);
    send(&mut app, agent, "Go.");
    run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

    assert_eq!(output(&app, "greet"), "alive");
}

#[test]
fn invalid_model_options_leave_previous_config_intact() {
    for key in ["unknown", "effort"] {
        let init = format!(
            r#"
            agent.config({{ flag = true, model = {{ default = "first" }} }})
            agent.config({{ flag = false, model = {{ default = "second", {key} = "invalid" }} }})
        "#
        );
        let (_, setup) = setup_with(&format!("invalid_model_{key}"), Some(&init));
        assert!(
            setup
                .plugin
                .error
                .unwrap()
                .contains(&format!("model.{key}"))
        );
        assert_eq!(setup.plugin.defaults.default.as_deref(), Some("first"));
        assert_eq!(
            toml::from_str::<serde_json::Value>(&setup.settings).unwrap(),
            json!({"flag": true})
        );
    }
}

#[test]
fn default_model_only_fills_missing_choices() {
    let init = "agent.config({ model = { default = 'gateway/chat' } })";
    let (_, setup) = setup_with("default_model", Some(init));
    let (mut app, _) = app_on(&MemoryStore::default());
    app.add_plugins((AgentPlugin, SessionLogPlugin, CommandPlugin, setup.plugin));
    let new = spawn_root(app.world_mut(), ()).id();
    let existing = spawn_root(app.world_mut(), ModelChoice("existing".to_owned())).id();
    app.finish();
    app.update();

    assert_eq!(
        app.world().get::<ModelChoice>(new).unwrap().0,
        "gateway/chat"
    );
    assert_eq!(
        app.world().get::<ModelChoice>(existing).unwrap().0,
        "existing"
    );
}

#[test]
fn model_receives_default_or_configured_system_prompt() {
    let custom = "agent.config({ system_prompt = 'Review code.' })";
    for (name, init) in [
        ("default_prompt", None),
        ("configured_prompt", Some(custom)),
    ] {
        let model = Model::from_stream_turns([reply("hello")]);
        let (mut app, agent, run) = app_with(name, &model, init, 0);
        send(&mut app, agent, "Hi.");
        run(&mut app, |world| world.resource::<Ended>().0.len() == 1);

        let requests = model.requests();
        let prompt = requests[0].system_instructions().unwrap();
        if init.is_some() {
            assert_eq!(prompt, "Review code.");
        } else {
            assert!(prompt.starts_with("You are Moontack,"));
        }
    }
}

#[test]
fn permissions_merge_separately_from_rig_settings() {
    let (_, setup) = setup_with(
        "permissions_merge",
        Some(
            r#"
        agent.config({permissions = {paths = {read = {"a"}}, shell = {deny = {"x", "y"}}}})
        agent.config({permissions = {shell = {deny = {"z"}, allow = {"ls"}}}})
    "#,
        ),
    );
    assert_eq!(setup.error, None);
    assert!(!setup.settings.contains("permissions"));
    assert_eq!(
        setup.permissions,
        json!({"paths":{"read":["a"]}, "shell":{"deny":["z"], "allow":["ls"]}})
    );
}
