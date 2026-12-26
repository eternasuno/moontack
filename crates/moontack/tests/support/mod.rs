use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(25);

const INIT: &str = r#"
agent.provider({ name = "lab", base_url = "http://ADDRESS/v1", api = "openai-chat", key_env = "LAB_KEY",
  headers = { ["User-Agent"] = "moontack-test" }, models = {
    { id = "mock", context_window = 100000, max_output = 1000 },
    { id = "other" },
    { id = "claude/x", api = "anthropic", max_output = 1000 },
    { id = "gpt", api = "openai-responses" } } })
agent.config({ model = { default = "lab/mock" }, activity = { animate = false } })
agent.tool({ name = "cwd", description = "cwd", run = function() return sh("pwd").stdout end })
agent.command("rss", "rss", function(t) return "RSS-" .. t end)
"#;

pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

fn request(stream: &TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut reader = BufReader::new(stream);
    let mut lines = reader.by_ref().lines();
    let first = lines.next()?.unwrap();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap().to_owned();
    let path = parts.next().unwrap().to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        let line = line.unwrap();
        if line.is_empty() {
            break;
        }

        let (key, value) = line.split_once(':').unwrap();
        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
    }

    let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
    reader.read_exact(&mut bytes).unwrap();
    Some(Request {
        method,
        path,
        headers,
        body: serde_json::from_slice(&bytes).unwrap(),
    })
}

fn chat(body: &Value) -> String {
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let content = last["content"].to_string();
    let (delta, finish) = match last["role"].as_str() {
        Some("user") if content.contains("GUARD ") => {
            let prompt = last["content"]
                .as_str()
                .or_else(|| last["content"][0]["text"].as_str())
                .unwrap();
            let (_, request) = prompt.split_once("GUARD ").unwrap();
            let (name, arguments) = request.split_once(' ').unwrap();
            (
                json!({"role":"assistant", "tool_calls":[{
                    "index":0, "id":"guard", "type":"function", "function":{"name":name,"arguments":arguments}
                }]}),
                "tool_calls",
            )
        }
        Some("user") if content.contains("CWD") => (
            json!({"role":"assistant", "tool_calls":[{
                "index":0, "id":"call1", "type":"function", "function":{"name":"cwd", "arguments":"{}"}
            }]}),
            "tool_calls",
        ),
        Some("tool") => (
            json!({"role":"assistant", "content":format!("TOOL={content}")}),
            "stop",
        ),
        _ => (json!({"role":"assistant", "content":"MOCK-OK"}), "stop"),
    };

    let mut chunk = json!({"id":"x", "object":"chat.completion.chunk", "created":1, "model":body["model"],
        "choices":[{"index":0, "delta":delta, "finish_reason":null}]});
    let start = format!("data: {chunk}\n\n");
    chunk["choices"][0] = json!({"index":0, "delta":{}, "finish_reason":finish});
    chunk["usage"] = json!({"prompt_tokens":1, "completion_tokens":1, "total_tokens":2});
    format!("{start}data: {chunk}\n\ndata: [DONE]\n\n")
}

fn response(request: &Request) -> String {
    let model = &request.body["model"];
    let events = match request.path.as_str() {
        "/v1/chat/completions" => return chat(&request.body),
        "/v1/messages" => json!([
            {"type":"message_start", "message":{"id":"m", "type":"message", "role":"assistant", "model":model,
                "content":[], "stop_reason":null, "stop_sequence":null, "usage":{"input_tokens":1,"output_tokens":1}}},
            {"type":"content_block_start", "index":0, "content_block":{"type":"text","text":""}},
            {"type":"content_block_delta", "index":0, "delta":{"type":"text_delta","text":"CLAUDE-OK"}},
            {"type":"content_block_stop", "index":0},
            {"type":"message_delta", "delta":{"stop_reason":"end_turn","stop_sequence":null}, "usage":{"output_tokens":1}},
            {"type":"message_stop"}
        ]),
        "/v1/responses" => {
            let item = json!({"type":"message", "id":"m1", "role":"assistant", "status":"completed",
                "content":[{"type":"output_text", "text":"RESP-OK", "annotations":[]}]});
            json!([
                {"type":"response.created", "sequence_number":0, "response":{"id":"r", "object":"response",
                    "created_at":1, "status":"in_progress", "model":model, "output":[]}},
                {"type":"response.output_item.added", "sequence_number":1, "output_index":0,
                    "item":{"type":"message", "id":"m1", "role":"assistant", "status":"in_progress", "content":[]}},
                {"type":"response.content_part.added", "sequence_number":2, "item_id":"m1", "output_index":0,
                    "content_index":0, "part":{"type":"output_text", "text":"", "annotations":[]}},
                {"type":"response.output_text.delta", "sequence_number":3, "item_id":"m1", "output_index":0,
                    "content_index":0, "delta":"RESP-OK"},
                {"type":"response.output_text.done", "sequence_number":4, "item_id":"m1", "output_index":0,
                    "content_index":0, "text":"RESP-OK"},
                {"type":"response.output_item.done", "sequence_number":5, "output_index":0, "item":item},
                {"type":"response.completed", "sequence_number":6, "response":{"id":"r", "object":"response",
                    "created_at":1, "status":"completed", "model":model, "output":[item],
                    "usage":{"input_tokens":1, "output_tokens":1, "total_tokens":2,
                        "input_tokens_details":{"cached_tokens":0}, "output_tokens_details":{"reasoning_tokens":0}}}}
            ])
        }
        path => panic!("unexpected path {path}"),
    };

    events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            let name = event["type"].as_str().unwrap();
            format!("event: {name}\ndata: {event}\n\n")
        })
        .collect()
}

pub struct Project {
    pub root: PathBuf,
    address: SocketAddr,
    requests: Receiver<Request>,
    server: Option<JoinHandle<()>>,
}

impl Project {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "moontack-launcher-{}-{}",
            std::process::id(),
            address.port()
        ));
        fs::create_dir(&root).unwrap();
        let (send, requests) = mpsc::channel();
        let server = thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let Some(request) = request(&stream) else {
                    break;
                };

                let body = response(&request);
                send.send(request).unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let project = Self {
            root,
            address,
            requests,
            server: Some(server),
        };
        for dir in ["home", "conf/lua", "project", "elsewhere"] {
            fs::create_dir_all(project.root.join(dir)).unwrap();
        }

        fs::write(
            project.root.join("conf/init.lua"),
            INIT.replace("ADDRESS", &address.to_string()),
        )
        .unwrap();
        project
    }

    pub fn use_saved_key(&self) {
        let init = INIT.replace("key_env = \"LAB_KEY\",", "");
        fs::write(
            self.root.join("conf/init.lua"),
            init.replace("ADDRESS", &self.address.to_string()),
        )
        .unwrap();
    }

    pub fn request(&self) -> Request {
        self.requests.try_recv().expect("missing model request")
    }

    fn command(&self, dir: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_moontack"));
        command
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("MOONTACK_CONFIG", self.root.join("conf"))
            .env("MOONTACK_DATA", self.root.join("data"))
            .env("LAB_KEY", "k")
            .env("TERM", "xterm-256color")
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .current_dir(self.root.join(dir))
            .args(args);
        command
    }

    pub fn run(&self, dir: &str, args: &[&str]) -> Output {
        self.pipe(dir, args, b"")
    }

    pub fn pipe(&self, dir: &str, args: &[&str], input: &[u8]) -> Output {
        let stdout = self.root.join("stdout");
        let stderr = self.root.join("stderr");
        let mut launcher = Launcher(
            self.command(dir, args)
                .process_group(0)
                .stdin(if input.is_empty() {
                    Stdio::null()
                } else {
                    Stdio::piped()
                })
                .stdout(File::create(&stdout).unwrap())
                .stderr(File::create(&stderr).unwrap())
                .spawn()
                .unwrap(),
        );
        if let Some(mut stdin) = launcher.0.stdin.take() {
            stdin.write_all(input).unwrap();
        }

        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = launcher.0.try_wait().unwrap() {
                break status;
            }

            assert!(Instant::now() < deadline, "timed out running {args:?}");
            thread::sleep(Duration::from_millis(10));
        };

        Output {
            status,
            stdout: fs::read_to_string(stdout).unwrap(),
            stderr: fs::read_to_string(stderr).unwrap(),
        }
    }

    pub fn sessions(&self) -> Vec<String> {
        let entries = match fs::read_dir(self.root.join("data/sessions")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return vec![],
            Err(error) => panic!("{error}"),
        };

        entries
            .map(Result::unwrap)
            .filter(|entry| entry.path().join("saved").exists())
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect()
    }

    pub fn saved_session(&self) -> String {
        self.run("project", &["-p", "hello"]).answer("MOCK-OK");
        let [id]: [String; 1] = self.sessions().try_into().unwrap();
        id
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        drop(TcpStream::connect(self.address));
        let result = self.server.take().unwrap().join();
        let cleanup = fs::remove_dir_all(&self.root);
        if !thread::panicking() {
            cleanup.unwrap();
            result.unwrap();
        }
    }
}

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn answer(&self, text: &str) {
        assert!(
            self.status.success() && self.stdout.contains(text),
            "{self:?}"
        );
    }
}

struct Launcher(Child);

impl Drop for Launcher {
    fn drop(&mut self) {
        let group = -(self.0.id() as i32);
        if let Ok(None) = self.0.try_wait() {
            unsafe { libc::kill(-group, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && matches!(self.0.try_wait(), Ok(None)) {
                thread::sleep(Duration::from_millis(10));
            }
        }

        // Each launcher leads a private process group shared with its agent.
        unsafe { libc::kill(group, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

pub struct Terminal {
    // Dropped before the launcher: on macOS its exit waits for unread output.
    master: File,
    launcher: Launcher,
    run: PathBuf,
    pub output: String,
}

impl Terminal {
    pub fn resume(project: &Project, session: &str) -> Self {
        let (mut terminal, _) = Self::start(project, &["-r", session]);
        terminal.wait_for("MOCK-OK");
        terminal
    }

    pub fn login(project: &Project, input: &[u8]) -> (ExitStatus, String) {
        let (mut terminal, _slave) = Self::start(project, &["auth", "login", "lab"]);
        terminal.wait_for("API key for lab: ");
        terminal.master.write_all(input).unwrap();
        let status = terminal.finish();
        terminal.assert_echo();
        (status, terminal.output)
    }

    pub fn terminated_login(project: &Project) -> ExitStatus {
        let (mut terminal, _slave) = Self::start(project, &["auth", "login", "lab"]);
        terminal.wait_for("API key for lab: ");
        assert_eq!(unsafe { libc::kill(terminal.pid(), libc::SIGTERM) }, 0);
        let status = terminal.finish();
        terminal.assert_echo();
        status
    }

    fn assert_echo(&self) {
        let mut mode = std::mem::MaybeUninit::uninit();
        // macOS revokes the slave once the session leader exits.
        assert_eq!(
            unsafe { libc::tcgetattr(self.master.as_raw_fd(), mode.as_mut_ptr()) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        assert_ne!(unsafe { mode.assume_init() }.c_lflag & libc::ECHO, 0);
    }

    fn start(project: &Project, args: &[&str]) -> (Self, File) {
        let mut size = libc::winsize {
            ws_row: 40,
            ws_col: 140,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (mut master, mut slave) = (-1, -1);
        let (master, slave) = unsafe {
            let result = libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            );
            assert_eq!(result, 0, "{}", io::Error::last_os_error());
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }

        let mut command = project.command("elsewhere", args);
        command
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }

                Ok(())
            });
        }

        let launcher = Launcher(command.spawn().unwrap());
        let run = project
            .root
            .join("data/run")
            .join(launcher.0.id().to_string());
        let terminal = Self {
            launcher,
            master,
            run,
            output: String::new(),
        };
        (terminal, slave)
    }

    pub fn pid(&self) -> i32 {
        self.launcher.0.id() as i32
    }

    fn pump(&mut self, timeout: i32) -> bool {
        let mut fd = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, timeout) };
        if ready <= 0 {
            return false;
        }

        let mut buf = [0; 16384];
        match self.master.read(&mut buf) {
            Ok(0) => false,
            Ok(n) => {
                self.output.push_str(&String::from_utf8_lossy(&buf[..n]));
                true
            }
            Err(e) if e.raw_os_error() == Some(libc::EIO) => false,
            Err(e) => panic!("{e}"),
        }
    }

    fn tick(&mut self, deadline: Instant) {
        self.pump(30);
        assert!(
            Instant::now() < deadline,
            "terminal timeout: {:?}",
            self.output
        );
        assert_eq!(self.launcher.0.try_wait().unwrap(), None, "{}", self.output);
    }

    pub fn wait_for(&mut self, text: &str) {
        let deadline = Instant::now() + TIMEOUT;
        while !self.output.contains(text) {
            self.tick(deadline);
        }
    }

    pub fn agent_after(&mut self, previous: Option<i32>) -> i32 {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.tick(deadline);
            let output = Command::new("/usr/bin/pgrep")
                .env_clear()
                .args(["-P", &self.pid().to_string(), "-x", "moontack"])
                .output()
                .unwrap();
            if let Ok(pid) = String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .parse::<i32>()
                && Some(pid) != previous
                && self.run.join("ready").exists()
                && self.run.join("screen").exists()
            {
                return pid;
            }
        }
    }

    pub fn submit(&mut self, text: &str) {
        self.output.clear();
        self.master.write_all(text.as_bytes()).unwrap();
        // The terminal gives no acknowledgement when its paste detection window closes.
        thread::sleep(Duration::from_millis(200));
        self.master.write_all(b"\r").unwrap();
    }

    pub fn finish(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.pump(30);
            assert!(
                Instant::now() < deadline,
                "launcher did not exit: {}",
                self.output
            );
            if let Some(status) = self.launcher.0.try_wait().unwrap() {
                while self.pump(0) {}

                return status;
            }
        }
    }
}
