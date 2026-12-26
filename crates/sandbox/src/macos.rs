use crate::{Error, Policy};
use std::ffi::OsStr;
use std::fmt::Write;
use std::fs;
use std::io;
use std::process::Command;

const EXEC: &str = "/usr/bin/sandbox-exec";

pub fn available() -> Result<(), String> {
    let result = Command::new(EXEC)
        .args(["-p", include_str!("macos.sbpl"), "/usr/bin/true"])
        .output()
        .map_err(|e| format!("{EXEC}: {e}"))?;
    if !result.status.success() {
        return Err(format!(
            "{EXEC}: {} {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        ));
    }

    Ok(())
}

unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

pub(crate) fn prepare(policy: &Policy, program: &OsStr) -> Result<Command, Error> {
    for entry in fs::read_dir("/dev/fd")? {
        let fd = entry?
            .file_name()
            .to_str()
            .ok_or("invalid descriptor")?
            .parse::<i32>()?;
        // SAFETY: Darwin F_SETFD (2) takes an integer FD_CLOEXEC (1). Startup is single-threaded.
        if fd > 2 && unsafe { fcntl(fd, 2, 1_i32) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
    }

    let mut command = Command::new(EXEC);
    let mut profile = String::from(include_str!("macos.sbpl"));
    if policy.network {
        profile.push_str(r#"
(allow network-outbound (remote ip "*:*") (remote unix-socket (path "/private/var/run/mDNSResponder")))
(allow network-bind network-inbound (local ip "localhost:*"))
(allow mach-lookup (global-name "com.apple.trustd.agent") (global-name "com.apple.TrustEvaluationAgent"))
"#);
    }

    for (group, paths) in [&policy.read, &policy.write, &policy.read_only, &policy.deny]
        .into_iter()
        .enumerate()
    {
        for (i, path) in paths.iter().enumerate() {
            let key = format!("P{group}_{i}");
            command
                .arg("-D")
                .arg(format!("{key}={}", path.to_str().ok_or("invalid path")?));
            let param = format!(r#"(param "{key}")"#);
            if group < 2 {
                writeln!(
                    profile,
                    "(allow file-read-metadata file-test-existence (path-ancestors {param}))"
                )?;
                writeln!(
                    profile,
                    "(allow file-read* file-test-existence process-exec file-map-executable (subpath {param}))"
                )?;
                if group == 1 {
                    writeln!(profile, "(allow file-write* (subpath {param}))")?;
                }
            } else {
                writeln!(
                    profile,
                    "(deny file-write* (subpath {param}) (path-ancestors {param}))"
                )?;
                if group == 3 {
                    writeln!(
                        profile,
                        "(deny file-read* file-test-existence process-exec file-map-executable (subpath {param}))"
                    )?;
                }
            }
        }
    }

    profile.push_str(
        r#"(deny process-exec
        (literal "/usr/bin/open") (literal "/bin/launchctl")
        (literal "/usr/bin/osascript") (literal "/usr/bin/pbcopy") (literal "/usr/bin/pbpaste"))"#,
    );
    command.arg("-p").arg(profile).arg(program);
    Ok(command)
}
