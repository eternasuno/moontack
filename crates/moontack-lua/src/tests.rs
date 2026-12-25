use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::time::Instant;

use rig_basics::approval::ALLOW;
use rig_harness::ask::{Answer, AskPlugin};
use rig_harness::rig_core::Model;
use rig_harness::rig_core::test_utils::{MockRuntime, MockScript};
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
    let home = scratch_home(name);
    let root = home.root().to_path_buf();
    fs::create_dir_all(root.join("lua")).unwrap();
    let project = root.join("project");
    fs::create_dir(&project).unwrap();

    if let Some(init) = init {
        fs::write(root.join("init.lua"), init).unwrap();
        fs::write(root.join("lua/demo.lua"), DEMO).unwrap();
    }

    let (mut app, wakes) = app_on(&MemoryStore::default());
    app.insert_resource(ProjectRoot(project))
        .insert_resource(RigHome(home))
        .insert_resource(CallTimeout(Duration::from_millis(300)))
        .add_plugins((AgentPlugin, SessionLogPlugin, CommandPlugin, LuaPlugin))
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
