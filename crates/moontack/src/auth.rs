use crate::signals;
use custom_provider::{CustomProviders, SavedKeys};
use http::HeaderValue;
use moontack_lua::LuaEnv;
use rig_harness::{
    harness_protocol::{Home, REFUSED_EXIT_CODE},
    prelude::{Processes, ProjectRoot},
    rig_core::providers::registry::ProviderId,
};
use std::{
    error::Error,
    ffi::OsString,
    fs::File,
    io::{self, IsTerminal, Read},
    os::fd::{AsFd, AsRawFd},
    path::PathBuf,
    process::ExitCode,
};

const USAGE: &str = "Usage: moontack auth login <provider>\n       moontack auth logout <provider>";

fn refused(why: &str) -> ExitCode {
    eprintln!("moontack: {why}");
    ExitCode::from(REFUSED_EXIT_CODE)
}

pub fn run(
    home: &Home,
    config_dir: PathBuf,
    args: &[OsString],
) -> Result<ExitCode, Box<dyn Error>> {
    let [action, name] = args else {
        return Ok(refused(USAGE));
    };
    let (Some(action @ ("login" | "logout")), Some(name)) = (action.to_str(), name.to_str()) else {
        return Ok(refused(USAGE));
    };
    let Ok(provider) = ProviderId::declare(name) else {
        return Ok(refused("invalid provider name"));
    };
    if matches!(name, "." | "..") || name.contains(char::is_control) {
        return Ok(refused("invalid provider name"));
    }

    let keys = SavedKeys::at(home);
    if action == "logout" {
        if !keys.remove(provider)? {
            eprintln!("Nothing saved for {name}");

            return Ok(ExitCode::FAILURE);
        }

        println!("Removed the saved key for {name}");

        return Ok(ExitCode::SUCCESS);
    }

    if name == "chatgpt" {
        return Ok(refused(
            "run `/login chatgpt` inside moontack to sign in through the browser",
        ));
    }

    let setup = moontack_lua::load(LuaEnv {
        config_dir,
        project: ProjectRoot::default(),
        processes: Processes::default(),
    });
    let custom = CustomProviders::from_entries(setup.providers);
    if let Some(entry) = custom
        .providers
        .iter()
        .rev()
        .find(|entry| entry.id == provider)
    {
        if let Some(setting) = entry.key_setting() {
            return Ok(refused(&format!(
                "`{name}` uses `{setting}` in init.lua, so it would ignore a saved key"
            )));
        }
    } else if ProviderId::catalog(name).is_none_or(|id| id.api_key_envs().is_empty()) {
        if let Some(error) = &setup.error {
            eprintln!("moontack: init.lua failed: {error}");
        }

        for problem in &custom.problems {
            eprintln!("moontack: {problem}");
        }

        let names = custom
            .providers
            .iter()
            .map(|entry| entry.id.vendor())
            .collect::<Vec<_>>();
        let list = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };

        return Ok(refused(&format!(
            "unknown provider `{name}`. Providers in init.lua: {list}"
        )));
    }

    let mut input = io::stdin();
    let bytes = if input.is_terminal() {
        // Unbuffered, so that poll sees every byte not read yet.
        let input = File::from(input.as_fd().try_clone_to_owned()?);
        let _watch = signals::Watch::start();
        let mode = SecretMode::enter()?;
        eprint!("API key for {name}: ");
        let answer = read_secret(input);
        drop(mode);
        eprintln!();
        signals::end_as_heard();
        let answer = answer?;
        let Some(answer) = answer else {
            return Ok(ExitCode::from(130));
        };

        answer
    } else {
        let mut answer = Vec::new();
        input.read_to_end(&mut answer)?;
        answer
    };
    let Ok(key) = std::str::from_utf8(&bytes) else {
        return Ok(refused("invalid API key"));
    };
    let key = key.trim();
    if key.is_empty() || HeaderValue::from_str(key).is_err() {
        return Ok(refused("invalid or empty API key"));
    }

    let path = keys.save(provider, key.to_owned())?;
    println!("Saved the API key for {name} in {}", path.display());
    Ok(ExitCode::SUCCESS)
}

struct SecretMode(libc::termios);

impl SecretMode {
    fn enter() -> io::Result<Self> {
        let mut original = std::mem::MaybeUninit::uninit();
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }

        let original = unsafe { original.assume_init() };
        let mut mode = original;
        mode.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
        mode.c_cc[libc::VMIN] = 1;
        mode.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &mode) } < 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self(original))
    }
}

impl Drop for SecretMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
    }
}

/// Reads until Enter, or gives `None` on Ctrl+C or a signal that ends the launcher.
fn read_secret(mut input: File) -> io::Result<Option<Vec<u8>>> {
    let mut answer = Vec::new();
    let mut byte = [0_u8];
    loop {
        let mut ready = libc::pollfd {
            fd: input.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let polled = unsafe { libc::poll(&mut ready, 1, 100) };
        if signals::heard().is_some() {
            return Ok(None);
        }

        if polled <= 0 {
            continue;
        }

        if input.read(&mut byte)? == 0 {
            break;
        }

        match byte {
            [b'\r' | b'\n'] => break,
            [0x03] => return Ok(None),
            [0x7f | 0x08] => {
                // Erase one UTF-8 character, including all continuation bytes.
                while answer.pop().is_some_and(|last| last & 0xc0 == 0x80) {}
            }
            [typed] => answer.push(typed),
        }
    }

    Ok(Some(answer))
}
