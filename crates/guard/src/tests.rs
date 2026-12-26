use super::*;
use permissions::{Config, Locations};
use rig_basics::coding_tools::{EditTool, ReadTool, ShellTool, WriteTool};
use rig_harness::{
    ask::AskPlugin,
    rig_core::{Model, test_utils::MockStreamEvent},
};
use rig_harness_test_support::{
    AnswerAsks, Answers, Collected, Ended, MemoryStore, ToolOutputs, app_on, calls, collect,
    connect, first_agent, log_ended, log_tool_outputs, reply, run_until, start_call,
};
use serde_json::json;
use std::{fs, os::unix::fs::symlink, path::Path, sync::mpsc::Receiver};

fn files() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for folder in ["project", "outside", "other"] {
        fs::create_dir(dir.path().join(folder)).unwrap();
        fs::write(dir.path().join(folder).join("one"), folder).unwrap();
    }

    fs::write(dir.path().join("outside/two"), "second").unwrap();
    dir
}

fn app(root: &Path, store: &MemoryStore, answers: Option<Vec<Answer>>) -> (App, Receiver<()>) {
    let project = root.join("project");
    let locations = Locations {
        project: project.clone(),
        home: root.into(),
        config_dir: root.join("config"),
        data_dir: root.join("data"),
        auth_dir: root.join("data/auth"),
    };
    let config = Config::parse(
        json!({"paths":{"deny":["../outside/blocked"]},"shell":{"deny":["echo blocked"]}}),
    )
    .unwrap();
    let guard = GuardPlugin::new(Policy::new(config, locations).unwrap(), vec![]).unwrap();
    let (mut app, wakes) = app_on(store);
    app.insert_resource(ProjectRoot(project))
        .add_plugins((
            AgentPlugin,
            SessionLogPlugin,
            CommandPlugin,
            AskPlugin,
            ReadTool,
            EditTool,
            WriteTool,
            ShellTool,
            guard,
        ))
        .init_resource::<Ended>()
        .add_observer(log_ended)
        .init_resource::<ToolOutputs>()
        .add_observer(log_tool_outputs);
    if let Some(answers) = answers {
        app.add_plugins(AnswerAsks)
            .insert_resource(Answers::new(answers));
    }

    collect::<Notice>(&mut app);
    app.finish();
    app.update();
    (app, wakes)
}

fn run(app: &mut App, wakes: &Receiver<()>, turns: Vec<Vec<MockStreamEvent>>) -> Entity {
    let model = Model::from_stream_turns(turns.into_iter().chain([reply("done")]));
    let connection = connect(&model).unwrap();
    let agent = spawn_root(app.world_mut(), connection).id();
    app.world_mut()
        .trigger(Deliver::new(agent, "Go.", DeliveryMode::Steer));
    run_until(app, wakes, |world| !world.resource::<Ended>().0.is_empty());
    agent
}

fn read(id: &str, path: &str) -> Vec<MockStreamEvent> {
    calls(id, "read", json!({"path":path}))
}

#[test]
fn project_once_session_and_deny() {
    let dir = files();
    let answers = vec![
        Answer::choice("allow"),
        Answer::choice("session"),
        Answer::choice("deny").with_text("keep it private"),
        Answer::choice("allow"),
    ];
    let (mut app, wakes) = app(dir.path(), &MemoryStore::default(), Some(answers));
    run(
        &mut app,
        &wakes,
        vec![
            read("in", "one"),
            read("once", "../outside/one"),
            read("session", "../outside/one"),
            read("same", "../outside/two"),
            read("other", "../other/one"),
            read("deny", "../outside/blocked"),
            calls("command", "shell", json!({"command":"echo blocked"})),
        ],
    );
    let outputs = &app.world().resource::<ToolOutputs>().0;
    assert!(outputs["in"].contains("project"));
    assert!(outputs["once"].contains("outside"));
    assert!(outputs["session"].contains("outside"));
    assert!(outputs["same"].contains("second"));
    assert!(outputs["other"].contains("keep it private"));
    for id in ["deny", "command"] {
        assert!(outputs[id].contains("permission rule"));
    }

    assert_eq!(
        app.world().resource::<Answers>().asked,
        ["Allow `read`?"; 3]
    );
}

#[test]
fn full_session_grant_is_bound_to_the_directory() {
    let dir = files();
    let answers = vec![Answer::choice("session"), Answer::choice("deny")];
    let (mut app, wakes) = app(dir.path(), &MemoryStore::default(), Some(answers));
    let full = |id, cwd| {
        calls(
            id,
            "shell",
            json!({"command":"cat one","cwd":cwd,"access":"full"}),
        )
    };
    run(
        &mut app,
        &wakes,
        vec![
            full("first", "../outside"),
            full("same", "../outside"),
            full("other", "../other"),
        ],
    );
    let outputs = &app.world().resource::<ToolOutputs>().0;
    assert!(outputs["first"].contains("outside"));
    assert!(outputs["same"].contains("outside"));
    assert!(outputs["other"].contains("denied"));
    assert_eq!(app.world().resource::<Answers>().asked.len(), 2);
}

#[test]
fn full_session_grant_does_not_follow_a_changed_link() {
    let dir = files();
    let link = dir.path().join("project/link");
    symlink("../outside", &link).unwrap();
    let answers = vec![
        Answer::choice("session"),
        Answer::choice("allow"),
        Answer::choice("deny"),
    ];
    let (mut app, wakes) = app(dir.path(), &MemoryStore::default(), Some(answers));
    let full = |id, command| {
        calls(
            id,
            "shell",
            json!({"command":command,"cwd":"link","access":"full"}),
        )
    };
    let relink = json!({"command":"rm link; ln -s ../other link","access":"full"});
    run(
        &mut app,
        &wakes,
        vec![
            full("first", "cat one"),
            calls("relink", "shell", relink),
            full("second", "cat one"),
        ],
    );
    let outputs = &app.world().resource::<ToolOutputs>().0;
    assert!(outputs["first"].contains("outside"));
    assert!(outputs["second"].contains("denied"), "{outputs:?}");
}

#[test]
fn no_answerer_refuses_and_invalid_access_never_runs() {
    let dir = files();
    let (mut app, wakes) = app(dir.path(), &MemoryStore::default(), None);
    run(
        &mut app,
        &wakes,
        vec![
            read("missing", "../outside/one"),
            calls(
                "invalid",
                "shell",
                json!({"command":"true","access":"other"}),
            ),
            calls("unknown", "shell", json!({"command":"true","bad":true})),
        ],
    );
    let outputs = &app.world().resource::<ToolOutputs>().0;
    assert!(outputs["missing"].contains("nobody can answer"));
    assert!(outputs["missing"].contains("outside/one"));
    assert!(outputs["invalid"].contains("access"));
    assert!(outputs["unknown"].contains("bad"));
}

#[test]
fn changed_symlink_needs_a_new_answer() {
    let dir = files();
    let link = dir.path().join("project/link");
    symlink("../outside/one", &link).unwrap();
    let (mut app, wakes) = app(
        dir.path(),
        &MemoryStore::default(),
        Some(vec![Answer::choice("allow"), Answer::choice("deny")]),
    );
    app.add_observer(move |_: On<Add<Pending>>, mut first: Local<bool>| {
        if !*first {
            *first = true;
            fs::remove_file(&link).unwrap();
            symlink("../other/one", &link).unwrap();
        }
    });
    run(&mut app, &wakes, vec![read("link", "link")]);
    assert!(app.world().resource::<ToolOutputs>().0["link"].contains("denied"));
    assert_eq!(app.world().resource::<Answers>().asked.len(), 2);
}

#[test]
fn session_answer_releases_another_open_question() {
    let dir = files();
    let (mut app, wakes) = app(
        dir.path(),
        &MemoryStore::default(),
        Some(vec![Answer::choice("session")]),
    );
    let agent = spawn_root(app.world_mut(), ()).id();
    for id in ["one", "two"] {
        start_call(
            app.world_mut(),
            agent,
            ("read", id),
            json!({"path":format!("../outside/{id}")}),
        )
        .unwrap();
    }

    run_until(&mut app, &wakes, |w| {
        w.resource::<ToolOutputs>().0.len() == 2
    });
    assert_eq!(app.world().resource::<Answers>().asked.len(), 2);
    let outputs = &app.world().resource::<ToolOutputs>().0;
    assert!(outputs["one"].contains("outside"));
    assert!(outputs["two"].contains("second"));
}

fn slash(app: &mut App, wakes: &Receiver<()>, agent: Entity, text: &str, expected: &str) {
    app.world_mut()
        .trigger(Deliver::new(agent, text, DeliveryMode::Steer));
    run_until(app, wakes, |w| {
        w.resource::<Collected<Notice>>()
            .0
            .iter()
            .any(|n| n.text.contains(expected))
    });
}

#[test]
fn session_restore_list_remove_and_new_session() {
    let dir = files();
    let store = MemoryStore::default();
    let (mut first, wakes) = app(dir.path(), &store, Some(vec![Answer::choice("session")]));
    run(&mut first, &wakes, vec![read("first", "../outside/one")]);
    drop(first);
    let (mut fresh, wakes) = app(dir.path(), &MemoryStore::default(), None);
    run(&mut fresh, &wakes, vec![read("fresh", "../outside/one")]);
    assert!(fresh.world().resource::<ToolOutputs>().0["fresh"].contains("permission"));
    let (mut resumed, wakes) = app(dir.path(), &store, None);
    let agent = first_agent(resumed.world_mut()).unwrap();
    slash(&mut resumed, &wakes, agent, "/permissions", "1. read");
    start_call(
        resumed.world_mut(),
        agent,
        ("read", "allowed"),
        json!({"path":"../outside/two"}),
    )
    .unwrap();
    run_until(&mut resumed, &wakes, |w| {
        w.resource::<ToolOutputs>().0.contains_key("allowed")
    });
    assert!(resumed.world().resource::<ToolOutputs>().0["allowed"].contains("second"));
    slash(
        &mut resumed,
        &wakes,
        agent,
        "/permissions remove 1",
        "Removed",
    );
    drop(resumed);
    let (mut reopened, wakes) = app(dir.path(), &store, None);
    let agent = first_agent(reopened.world_mut()).unwrap();
    slash(
        &mut reopened,
        &wakes,
        agent,
        "/permissions",
        "No session grants",
    );
}

#[test]
fn project_writes_and_edits_need_no_answer_but_read_grants_do_not_allow_writes() {
    let dir = files();
    let answers = vec![Answer::choice("session"), Answer::choice("deny")];
    let (mut app, wakes) = app(dir.path(), &MemoryStore::default(), Some(answers));
    run(
        &mut app,
        &wakes,
        vec![
            calls("write", "write", json!({"path":"new", "content":"before"})),
            read("written", "new"),
            calls(
                "edit",
                "edit",
                json!({"path":"new", "edits":[{"old_text":"before","new_text":"after"}]}),
            ),
            read("grant", "../outside/one"),
            calls(
                "outside",
                "write",
                json!({"path":"../outside/new", "content":"blocked"}),
            ),
        ],
    );
    assert_eq!(
        app.world().resource::<Answers>().asked,
        ["Allow `read`?", "Allow `write`?"]
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("project/new")).unwrap(),
        "after"
    );
    assert!(!dir.path().join("outside/new").exists());
}

#[test]
fn unreadable_saved_grants_warn_and_restore_nothing() {
    let dir = files();
    let store = MemoryStore::default();
    let (mut first, wakes) = app(dir.path(), &store, Some(vec![Answer::choice("session")]));
    run(&mut first, &wakes, vec![read("first", "../outside/one")]);
    drop(first);
    let len = store.read_log("session").unwrap().len() as u64;
    let record =
        json!({"seq":99,"n":99,"t":0,"type":"state","key":SavedGrants::type_path(),"value":false});
    store
        .append_log("session", len, format!("{record}\n").as_bytes())
        .unwrap();
    let (resumed, _) = app(dir.path(), &store, None);
    assert!(
        resumed
            .world()
            .resource::<GuardPlugin>()
            .0
            .grants()
            .iter()
            .next()
            .is_none()
    );
    assert!(
        resumed
            .world()
            .resource::<Collected<Notice>>()
            .0
            .iter()
            .any(|notice| notice.text.contains("Skipped saved")
                && notice.text.contains("SavedGrants"))
    );
}

#[test]
fn sandbox_roots_skip_exact_directories_and_malformed_grants() {
    let dir = files();
    let root = dir.path().canonicalize().unwrap();
    let locations = Locations {
        project: root.join("project"),
        home: root.clone(),
        config_dir: root.join("config"),
        data_dir: root.join("data"),
        auth_dir: root.join("data/auth"),
    };
    let policy = Policy::new(Config::default(), locations).unwrap();
    let guard = GuardPlugin::new(policy, vec![]).unwrap();
    for (path, exact) in [
        (root.join("outside"), true),
        (root.join("other/one"), true),
        (PathBuf::from("relative"), false),
        (root.join("other/../data"), false),
    ] {
        guard.0.grants().add(Grant::File {
            path,
            access: FileAccess::Read,
            exact,
        });
    }

    let launcher = shell::launcher(
        &guard.0,
        ShellAccess::Sandboxed,
        Processes::default().launcher(),
    )
    .unwrap();
    let rules: sandbox::Policy =
        serde_json::from_str(launcher.prefix[2].to_str().unwrap()).unwrap();
    assert_eq!(rules.read, [root.join("other/one")]);
}
