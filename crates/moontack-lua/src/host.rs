use permissions::{FileAccess, ShellAccess};
use reqwest::{Url, blocking::Client, redirect::Policy};
use std::fs;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mlua::serde::{DeserializeOptions, SerializeOptions};
use mlua::{Error, Lua, LuaSerdeExt, Table, Value};
use rig_harness::prelude::{Processes, ProjectRoot};
use rig_harness::rig_tools::process::Spawn;

use crate::vm::Deadline;

pub struct Runtime(pub Option<guard::Guard>);

fn guard(lua: &Lua) -> mlua::Result<Option<guard::Guard>> {
    lua.app_data_ref::<Runtime>()
        .map(|runtime| {
            runtime
                .0
                .clone()
                .ok_or_else(|| Error::runtime("Missing permission guard"))
        })
        .transpose()
}

fn file(
    lua: &Lua,
    root: &Path,
    path: &str,
    access: FileAccess,
    deadline: &Deadline,
) -> mlua::Result<PathBuf> {
    match guard(lua)? {
        Some(guard) => guard.file(access, path, deadline).map_err(Error::runtime),
        None => Ok(root.join(path)),
    }
}

pub fn install(
    lua: &Lua,
    project: ProjectRoot,
    processes: Processes,
    deadline: Deadline,
) -> mlua::Result<()> {
    let globals = lua.globals();
    let files = lua.create_table()?;
    let root = project.0.clone();
    let read_deadline = deadline.clone();
    files.set(
        "read",
        lua.create_function(move |lua, path: String| {
            lua.create_string(fs::read(file(
                lua,
                &root,
                &path,
                FileAccess::Read,
                &read_deadline,
            )?)?)
        })?,
    )?;
    let root = project.0.clone();
    let write_deadline = deadline.clone();
    files.set(
        "write",
        lua.create_function(move |lua, (path, content): (String, mlua::LuaString)| {
            fs::write(
                file(lua, &root, &path, FileAccess::Write, &write_deadline)?,
                content.as_bytes(),
            )?;

            Ok(Value::Nil)
        })?,
    )?;
    globals.set("fs", files)?;

    let shell_deadline = deadline.clone();
    globals.set(
        "sh",
        lua.create_function(
            move |lua, (command, options, extra): (String, Value, mlua::Variadic<Value>)| {
                if !extra.is_empty() {
                    return Err(Error::runtime("Expected sh(command, options)"));
                }

                shell(
                    lua,
                    &project,
                    &processes,
                    &shell_deadline,
                    &command,
                    access(options)?,
                )
            },
        )?,
    )?;

    let http = lua.create_table()?;
    http.set(
        "get",
        lua.create_function(move |lua, url: String| get(lua, &deadline, &url))?,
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

fn access(options: Value) -> mlua::Result<ShellAccess> {
    let invalid = || Error::runtime("Expected only access = 'network' or 'full'");
    let table = match options {
        Value::Nil => return Ok(ShellAccess::Sandboxed),
        Value::Table(table) => table,
        _ => return Err(invalid()),
    };
    let mut pairs = table.pairs::<Value, Value>();
    let Some((Value::String(key), Value::String(value))) = pairs.next().transpose()? else {
        return Err(invalid());
    };
    if key.as_bytes().as_ref() != b"access" || pairs.next().is_some() {
        return Err(invalid());
    }

    match value.as_bytes().as_ref() {
        b"network" => Ok(ShellAccess::Network),
        b"full" => Ok(ShellAccess::Full),
        _ => Err(invalid()),
    }
}

fn shell(
    lua: &Lua,
    project: &ProjectRoot,
    processes: &Processes,
    deadline: &Deadline,
    command: &str,
    access: ShellAccess,
) -> mlua::Result<Table> {
    let launcher = processes.launcher();
    let launcher = match guard(lua)? {
        Some(guard) => guard
            .command(command, access, launcher, deadline)
            .map_err(Error::runtime)?,
        None => launcher.in_dir(&project.0),
    };
    let deadline = deadline.get();
    remaining(deadline)?;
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

pub fn private(address: IpAddr) -> bool {
    let address = address.to_canonical();
    address.is_loopback()
        || address.is_unspecified()
        || address.is_multicast()
        || match address {
            IpAddr::V4(ip) => {
                let [first, second, ..] = ip.octets();
                ip.is_private()
                    || ip.is_link_local()
                    || ip.is_broadcast()
                    || first == 0
                    || (first == 100 && (64..128).contains(&second))
            }
            IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
        }
}

fn get(lua: &Lua, deadline: &Deadline, url: &str) -> mlua::Result<mlua::LuaString> {
    let mut url = Url::parse(url).map_err(Error::external)?;
    let guard = guard(lua)?;
    let mut approved = None;
    for hop in 0..=10 {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::runtime("Expected an HTTP or HTTPS URL"));
        }

        let mut builder = Client::builder().redirect(Policy::none());
        if let Some(guard) = &guard {
            let host = url
                .host_str()
                .ok_or_else(|| Error::runtime("Missing HTTP host"))?;
            let allowed = match &approved {
                Some((name, allowed)) if name == host => *allowed,
                _ => guard.host(host, deadline).map_err(Error::runtime)?,
            };
            approved = Some((host.to_owned(), allowed));
            let host = host.trim_matches(['[', ']']);
            // An empty override prevents a direct DNS retry but lets a proxy resolve the host.
            let addresses: Vec<_> = (host, 0).to_socket_addrs().into_iter().flatten().collect();
            if !allowed && addresses.iter().any(|addr| private(addr.ip())) {
                return Err(Error::runtime(format!(
                    "Private address for {host} requires http.allow"
                )));
            }

            builder = builder.resolve_to_addrs(host, &addresses);
        }

        let response = builder
            .build()
            .map_err(http_error)?
            .get(url.clone())
            .timeout(remaining(deadline.get())?)
            .send()
            .map_err(http_error)?;
        let status = response.status();
        if status.is_success() {
            return lua.create_string(response.bytes().map_err(http_error)?);
        }

        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
            && let Some(location) = response.headers().get(reqwest::header::LOCATION)
        {
            if hop == 10 {
                return Err(Error::runtime("Too many HTTP redirects"));
            }

            url = url
                .join(location.to_str().map_err(Error::external)?)
                .map_err(Error::external)?;
            continue;
        }

        return Err(Error::runtime(format!("HTTP {status}")));
    }

    unreachable!()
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
