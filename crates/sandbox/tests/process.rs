use sandbox::{Policy, available, run, wrapper};
use std::env;
use std::fs::{self, File};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn shell(project: &Path, policy: &Policy, script: &str) -> Command {
    let prefix = wrapper(&env::current_exe().unwrap(), policy).unwrap();
    let mut command = Command::new(&prefix[0]);
    command
        .args(&prefix[1..])
        .args(["/bin/sh", "-c", script])
        .current_dir(project)
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("HOME", project.parent().unwrap().join("home"))
        .env("TMPDIR", project)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    command
}

fn succeeds(command: &mut Command) {
    let output = command.stdout(Stdio::null()).output().unwrap();
    assert!(
        output.status.success(),
        "{} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn main() {
    if env::args_os().nth(1).as_deref() == Some("__sandbox".as_ref()) {
        run(env::args_os().skip(2));
    }

    available().unwrap();
    let root = Path::new("/tmp")
        .canonicalize()
        .unwrap()
        .join(format!("sb-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let _cleanup = Temp(root.clone());
    let project = root.join("work=\"$");
    let deep = project.join("a/b");
    let home = root.join("home");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir(&home).unwrap();
    fs::write(home.join("secret"), "outside").unwrap();
    symlink(&home, project.join("escape")).unwrap();
    let mut policy = Policy {
        write: vec![project.clone(), root.join("missing")],
        read: vec![root.join("absent")],
        ..Policy::default()
    };
    succeeds(&mut shell(
        &project,
        &policy,
        "set -e; echo ok > file; test \"$(cat file)\" = ok; git init; git add file; git -c user.name=test -c user.email=x@example.invalid commit -m first; git status",
    ));
    let blocked = r#"
        ls .. && exit 10
        ls /tmp && exit 11
        cat file >/dev/null || exit 1
        cat ../home/secret && exit 2
        echo bad > ../home/new && exit 3
        ls ../home && exit 4
        mv file ../home/moved && exit 5
        ln ../home/secret link && exit 6
        cat escape/secret && exit 7
        echo bad > escape/new && exit 8
        exit 0
    "#;
    succeeds(&mut shell(&project, &policy, blocked));
    succeeds(
        shell(
            &project,
            &policy,
            "/bin/sh -c \"$1\"; result=$?; exit $result",
        )
        .args(["sh", blocked]),
    );
    assert!(!home.join("new").exists());
    assert!(!project.join("link").exists());
    assert_eq!(
        shell(&project, &policy, "exit 37").status().unwrap().code(),
        Some(37)
    );
    assert_eq!(
        shell(&project, &policy, "kill -TERM $$")
            .status()
            .unwrap()
            .signal(),
        Some(15)
    );
    fs::write(project.join("startup"), "exit 42").unwrap();
    succeeds(
        shell(
            &project,
            &policy,
            "test -z \"$ENV$BASH_ENV$LD_TEST$DYLD_TEST\"",
        )
        .env("ENV", "startup")
        .env("BASH_ENV", "startup")
        .env("LD_TEST", "x")
        .env("DYLD_TEST", "x"),
    );
    let broken = Command::new(env::current_exe().unwrap())
        .args(["__sandbox", "{}", "--", "/bin/sh", "-c", "touch marker"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert_eq!(broken.status.code(), Some(125));
    assert!(!project.join("marker").exists());
    policy.read.push(home.join("secret"));
    succeeds(&mut shell(
        &project,
        &policy,
        r#"
        test "$(cat ../home/secret)" = outside || exit 1
        echo bad > ../home/secret && exit 2
        exit 0
    "#,
    ));
    policy.read.pop();
    network(&project, &mut policy);
    #[cfg(target_os = "macos")]
    services(&project, &policy);
    for dir in ["auth", "config", "allowed"] {
        fs::create_dir(deep.join(dir)).unwrap();
        fs::write(deep.join(dir).join("data"), "ok").unwrap();
    }

    fs::create_dir(project.join("replacement")).unwrap();
    fs::create_dir(project.join("empty")).unwrap();
    policy.deny = vec![
        deep.join("auth"),
        deep.join("missing"),
        project.join("file/missing"),
        project.join("empty/protected"),
        PathBuf::from("/etc/hosts"),
        PathBuf::from("/private/etc/hosts"),
    ];
    policy.read_only = vec![deep.join("config"), deep.join("future")];
    policy
        .write
        .extend([deep.join("auth/data"), deep.join("config/data")]);
    succeeds(&mut shell(
        &project,
        &policy,
        r#"
        echo ok > a/b/allowed/new || exit 1
        ls . a a/b >/dev/null || exit 17
        test "$(cat file)" = ok || exit 18
        git status --short >/dev/null || exit 19
        ln a/b/config/data a/b/allowed/link && exit 15
        ln a/b/auth/data a/b/allowed/link && exit 16
        test "$(cat a/b/config/data)" = ok || exit 2
        cat a/b/auth/data && exit 3
        echo bad > a/b/auth/data && exit 4
        echo bad > a/b/config/data && exit 5
        touch a/b/missing && exit 6
        mkdir a/b/future && exit 7
        mv a/b a/old && exit 8
        mv a moved && exit 9
        cat /etc/hosts && exit 10
        rm a/b/config/data && exit 11
        python3 -IS -c 'import os
try: os.replace("replacement", "empty")
except OSError as e: assert e.errno in [1, 13, 18], e
else: raise AssertionError("parent replaced")' || exit 12
        mv a/b/config a/b/changed && exit 13
        mv a/b/auth a/b/changed && exit 14
        exit 0
    "#,
    ));
    #[cfg(target_os = "macos")]
    succeeds(&mut shell(&project, &policy, "echo ok > new-at-root"));
    assert_eq!(fs::read_to_string(deep.join("auth/data")).unwrap(), "ok");
    assert_eq!(fs::read_to_string(deep.join("config/data")).unwrap(), "ok");
}

unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

fn network(project: &Path, policy: &mut Policy) {
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let _unix = UnixListener::bind(project.join("socket")).unwrap();
    let (stream, _peer) = UnixStream::pair().unwrap();
    let file = File::open(project.join("../home/secret")).unwrap();
    let ports = tcp.local_addr().unwrap().port();
    for fd in [file.as_raw_fd(), stream.as_raw_fd()] {
        // SAFETY: both descriptors are live and F_SETFD takes integer flags.
        assert_eq!(unsafe { fcntl(fd, 2, 0_i32) }, 0);
    }

    let mut control = Command::new("/bin/sh");
    control.arg("-c").arg(format!(
        "test -f /dev/fd/{} && test -S /dev/fd/{}",
        file.as_raw_fd(),
        stream.as_raw_fd()
    ));
    succeeds(&mut control);

    for enabled in [true, false] {
        policy.network = enabled;
        let script = r#"exec python3 -IS -c '
import socket, os, sys
for fd in sys.argv[3:]:
    try: os.fstat(int(fd))
    except OSError: continue
    raise AssertionError("inherited fd")
with socket.socketpair()[0] as pair: pass
if sys.argv[2]=="true":
    with socket.socket() as listener:
        listener.bind(("127.0.0.1",0))
        listener.listen()
for family, addr, expected in [(socket.AF_INET, ("127.0.0.1",int(sys.argv[1])),sys.argv[2]=="true"),(socket.AF_UNIX,"socket",False)]:
    try:
        with socket.socket(family) as s:
            s.settimeout(2)
            s.connect(addr)
    except OSError as err:
        assert not expected and err.errno in [1,13], err
    else: assert expected, family
' "$@""#;
        succeeds(shell(project, policy, script).arg("sh").args([
            ports.to_string(),
            enabled.to_string(),
            file.as_raw_fd().to_string(),
            stream.as_raw_fd().to_string(),
        ]));
    }
}

#[cfg(target_os = "macos")]
fn services(project: &Path, policy: &Policy) {
    succeeds(&mut shell(
        project,
        policy,
        r#"
        ls / >/dev/null || exit 1
        test "$(id -un)" != "$(id -u)" || exit 6
        python3 -IS -c 'import multiprocessing; multiprocessing.Semaphore()' || exit 7
        ls /private && exit 2
        cat /System/Volumes/Data"$HOME"/secret && exit 3
        kill -0 "$PPID" && exit 4
        exit 0
    "#,
    ));
    let nested = shell(
        project,
        policy,
        "/usr/bin/sandbox-exec -p '(version 1)(deny default)' /usr/bin/true",
    )
    .output()
    .unwrap();
    assert!(!nested.status.success());
    assert!(String::from_utf8_lossy(&nested.stderr).contains("sandbox_apply"));

    for script in [
        "/usr/bin/open -R file",
        "/usr/bin/open file",
        "osascript -e 'tell application \"Finder\" to get version'",
        "launchctl submit -l local.moontack.sandbox.test -- /usr/bin/true",
        "/bin/launchctl asuser $(id -u) /usr/bin/true",
        "/bin/launchctl bootstrap gui/$(id -u) ./missing.plist",
        "pbpaste",
    ] {
        let status = shell(project, policy, script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "{script}");
    }
}
