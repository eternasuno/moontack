use std::fs;
use std::time::{Duration, Instant};

use mlua::serde::{DeserializeOptions, SerializeOptions};
use mlua::{Error, Lua, LuaSerdeExt, Table, Value};
use rig_harness::prelude::{Processes, ProjectRoot};
use rig_harness::rig_tools::process::Spawn;

use crate::vm::Deadline;

pub fn install(
    lua: &Lua,
    project: ProjectRoot,
    processes: Processes,
    deadline: Deadline,
) -> mlua::Result<()> {
    let globals = lua.globals();
    let files = lua.create_table()?;
    let root = project.0.clone();
    files.set(
        "read",
        lua.create_function(move |lua, path: String| {
            lua.create_string(fs::read(root.join(path))?)
        })?,
    )?;
    let root = project.0.clone();
    files.set(
        "write",
        lua.create_function(move |_, (path, content): (String, mlua::LuaString)| {
            fs::write(root.join(path), content.as_bytes())?;

            Ok(Value::Nil)
        })?,
    )?;
    globals.set("fs", files)?;

    let shell_deadline = deadline.clone();
    globals.set(
        "sh",
        lua.create_function(move |lua, command: String| {
            shell(lua, &project, &processes, shell_deadline.get(), &command)
        })?,
    )?;

    let http = lua.create_table()?;
    http.set(
        "get",
        lua.create_function(move |lua, url: String| get(lua, deadline.get(), &url))?,
    )?;
    globals.set("http", http)?;

    let json = lua.create_table()?;
    json.set("encode", lua.create_function(encode)?)?;
    json.set(
        "decode",
        lua.create_function(|lua, text: mlua::LuaString| {
            let value = serde_json::from_slice(&text.as_bytes()).map_err(Error::external)?;
            from_json(lua, &value)
        })?,
    )?;
    globals.set("json", json)
}

fn remaining(deadline: Instant) -> mlua::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| Error::runtime("Lua timeout"))
}

fn shell(
    lua: &Lua,
    project: &ProjectRoot,
    processes: &Processes,
    deadline: Instant,
    command: &str,
) -> mlua::Result<Table> {
    remaining(deadline)?;
    let launcher = processes.launcher().in_dir(&project.0);
    let how = Spawn {
        grace: Some(Duration::ZERO),
        ..Spawn::default()
    };
    let process = launcher.spawn("sh", ["-c", command], how)?;
    let output = process.output(Some(deadline.saturating_duration_since(Instant::now())))?;
    let result = lua.create_table()?;
    result.set("stdout", lua.create_string(output.stdout)?)?;
    result.set("stderr", lua.create_string(output.stderr)?)?;
    result.set("code", output.status.code())?;

    Ok(result)
}

fn get(lua: &Lua, deadline: Instant, url: &str) -> mlua::Result<mlua::LuaString> {
    let client = reqwest::blocking::Client::new();
    let response = client
        .get(url)
        .timeout(remaining(deadline)?)
        .send()
        .map_err(http_error)?;
    let status = response.status();

    if !status.is_success() {
        return Err(Error::runtime(format!("HTTP {status}")));
    }

    lua.create_string(response.bytes().map_err(http_error)?)
}

fn http_error(error: reqwest::Error) -> Error {
    if error.is_timeout() {
        return Error::runtime("HTTP timeout");
    }

    Error::external(error.without_url())
}

pub fn from_json(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    let null_as_nil = SerializeOptions::new()
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false);

    lua.to_value_with(value, null_as_nil)
}

pub fn encode(lua: &Lua, value: Value) -> mlua::Result<String> {
    serde_json::to_string(&to_json(lua, value)?).map_err(Error::external)
}

pub fn to_json(lua: &Lua, value: Value) -> mlua::Result<serde_json::Value> {
    lua.from_value_with(value, DeserializeOptions::new().detect_mixed_tables(true))
}
