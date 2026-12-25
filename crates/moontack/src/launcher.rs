// Derived from rig-cli/src/{run.rs, run/stop.rs, locks.rs}. See LICENSE-rig.
use crate::{
    paths,
    session::{self, Claimed, Start},
    signals,
};
use rig_harness::harness_protocol::{
    AgentDescription, Home, REFUSED_EXIT_CODE, RunDir, SessionId, Stamp, StartReason,
    end::AgentEnd,
    fs,
    launch::{AbsPath, Agent, Carry, Launch, Purpose},
};
use std::{
    error::Error,
    ffi::OsString,
    path::Path,
    process::{Command, ExitCode, ExitStatus},
    time::Duration,
};

const POLL: Duration = Duration::from_millis(100);

const VERSION: &str = env!("CARGO_PKG_VERSION");

// RIG_DESCRIBE output for the fixed plugin group.
const DESCRIPTION: &str = "rig-describe 1
command\treplay\t<session-id> [--at N] [--json]\theadless\tsessionless\tA saved session's agents at its record N (--at N, the session's record counter), read-only
flag\ttools\tNAME[,NAME…]\tGive this run only these tools; an empty list gives none
flag\tanswer\tID[,ID…]\tAnswer the questions of a -p run with these choices
flag\tjson\t-\tWrite the run as JSON lines; without -p, read requests as JSON lines on stdin (rig help-agents)";

pub fn run() -> Result<ExitCode, Box<dyn Error>> {
    let config = paths::config()?;
    let data = paths::data()?;
    let mut launch = Launch::from_process()?;
    launch.home = AbsPath::new(data)?;
    launch.carry = Carry::default();
    let home = launch.home();
    match launch.args.first().and_then(|arg| arg.to_str()) {
        Some("auth") => return crate::auth::run(&home, config, &launch.args[1..]),
        Some("--version") => {
            println!("moontack {VERSION} (rig 0.48.0-rc.3 ba13f96)");

            return Ok(ExitCode::SUCCESS);
        }
        Some("--help" | "-h") => {
            println!(
                "Usage: moontack [options] [-p [prompt…]]
       moontack replay <session-id> [--at N] [--json]
       moontack auth login <provider>
       moontack auth logout <provider>

  -r, --resume <id|name>    Resume a saved session
  -m, --model vendor/model  Choose a model for this run
  -p, --print [prompt…]     Answer one prompt and exit
      --tools NAME[,NAME…]  Allow only the listed tools
      --answer ID[,ID…]     Supply choices for a print run
      --json                Read or write JSON lines
  -h, --help                Show this help
      --version             Show the version"
            );

            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }

    let report = AgentDescription::parse(DESCRIPTION);
    let Some(args) = launch
        .args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(refused("arguments must be UTF-8"));
    };

    let invocation = match report.invocation(&args) {
        Ok(invocation) => invocation,
        Err(why) => return Ok(refused(&why)),
    };

    let start = match report.resume(&args) {
        Some(name) => match home.find(&name) {
            Ok(id) => Start::Resume(id),
            Err(why) => return Ok(refused(&why)),
        },
        None => Start::New,
    };

    let command = invocation
        .command
        .as_deref()
        .and_then(|name| report.command(name));
    let view = launch.terminal
        && !invocation.is_headless()
        && !invocation.has_flag("json")
        && command.is_none_or(|command| command.terminal);
    let (run, claimed) = {
        let _lock = session::launcher_lock(&home)?;
        session::sweep(&home);
        let run = session::hold_run(&home)?;
        let (claimed, notice) = session::claim(&home, start, launch.here.as_deref())?;
        launch.carry.notice = notice;
        (run, claimed)
    };
    let result = run_agent(
        launch,
        &config,
        &run.dir,
        claimed,
        &invocation.to_args(),
        view,
    );
    drop(run);
    signals::end_as_heard();
    result
}

fn refused(why: &str) -> ExitCode {
    eprintln!("moontack: {why}");
    ExitCode::from(REFUSED_EXIT_CODE)
}

#[derive(Debug, PartialEq)]
enum Step {
    Switch(Option<SessionId>),
    GoBack(SessionId, String),
    Resume,
    Stopped,
    Silent,
}

fn next(
    end: &AgentEnd,
    view: bool,
    heard: bool,
    back: Option<SessionId>,
    ready: bool,
    saved: bool,
) -> Step {
    if !view {
        return Step::Silent;
    }

    match (end, back) {
        (AgentEnd::Switch(target), _) if !heard => Step::Switch(target.clone()),
        (AgentEnd::Refused(why), Some(id)) if !heard => Step::GoBack(id, why.clone()),
        (AgentEnd::Quit, _) if ready && saved => Step::Resume,
        (AgentEnd::Quit, _) => Step::Silent,
        _ => Step::Stopped,
    }
}

fn run_agent(
    mut launch: Launch,
    config: &Path,
    run: &RunDir,
    mut claimed: Claimed,
    args: &[OsString],
    view: bool,
) -> Result<ExitCode, Box<dyn Error>> {
    let home = launch.home();
    let installed = Stamp::of(&launch.launcher)?;
    let mut screen = Screen::new(&launch);
    let mut kept_screen = false;
    let mut watch = signals::Watch::start();
    loop {
        run.clear_messages()?;
        launch.carry.warnings = claimed.moved.take().into_iter().collect();
        launch.carry.session = Some(claimed.id.clone());
        launch.carry.reason.get_or_insert(claimed.reason);
        let mut command = launch.agent(&Agent {
            program: &launch.launcher,
            args,
            dir: claimed.directory.as_deref(),
            run,
            version: VERSION,
            launcher: Some(installed),
        });
        command
            .env("MOONTACK_CONFIG", config)
            .env("MOONTACK_DATA", home.root());
        let mut child = command
            .spawn()
            .map_err(fs::named("start", &launch.launcher))?;
        launch.carry.notice = None;
        let status = loop {
            watch.pass_on(&mut child);
            if let Some(status) = child.try_wait()? {
                break status;
            }

            std::thread::sleep(POLL);
        };

        let end = AgentEnd::read(run, status);
        let ready = run.heard_ready();
        screen.taken |= run.took_screen();
        let accepted = match end {
            AgentEnd::Refused(_) => false,
            AgentEnd::Quit | AgentEnd::Reload | AgentEnd::Switch(_) => true,
            AgentEnd::Signal | AgentEnd::Failed(_) => ready,
        };

        if accepted {
            claimed.commit_working_directory()?;
        }

        let step = next(
            &end,
            view,
            signals::heard().is_some(),
            launch.carry.left.take(),
            ready,
            claimed.session.is_saved(),
        );
        let session = claimed.id.clone();
        if let Step::Switch(target) = step {
            let start = target.map_or(Start::New, Start::Resume);
            let notice;
            (claimed, notice) = session::switch(&home, claimed, start)?;
            let switched = claimed.id != session;
            launch.carry = Carry {
                reason: Some(if switched {
                    claimed.reason
                } else {
                    StartReason::Reloaded
                }),
                left: switched.then_some(session),
                notice,
                ..Carry::default()
            };
            kept_screen = true;
            continue;
        }

        run.kill_left_groups().ok();
        if let Step::GoBack(to, why) = &step {
            let back = if home.session(to).is_saved() {
                Start::Resume(to.clone())
            } else {
                Start::New
            };

            (claimed, _) = session::switch(&home, claimed, back)?;
            if claimed.id != session {
                fs::optional(fs::remove_file(run.log()))?;
                launch.carry.notice = Some(format!("Could not switch sessions: {why}"));
                launch.carry.reason = Some(claimed.reason);
                continue;
            }
        }

        let log = claimed.leave(run, &end);
        let refused = matches!(end, AgentEnd::Refused(_));
        let resume = ready
            .then(|| resume_command(&home, &session, refused))
            .flatten();
        let said = match step {
            Step::Silent => None,
            Step::Resume => resume.map(|resume| format!("To resume this session: {resume}")),
            Step::Stopped | Step::GoBack(..) => stopped(
                &end,
                status,
                resume.as_deref(),
                kept_screen || screen.taken,
                log.exists().then_some(log.as_path()),
            ),
            Step::Switch(_) => unreachable!(),
        };

        screen.taken &= end != AgentEnd::Quit;
        screen.close(said);

        return Ok(ExitCode::from(end.launcher_code()));
    }
}

#[derive(Debug)]
struct Screen {
    taken: bool,
    sane: Option<Command>,
}

impl Screen {
    fn new(launch: &Launch) -> Self {
        Self {
            taken: false,
            sane: launch.terminal.then(|| {
                let mut stty = launch.build_child(Purpose::Stty);
                stty.arg("sane");
                stty
            }),
        }
    }

    fn close(&mut self, said: Option<String>) {
        let restore = std::mem::take(&mut self.taken);
        let mut sane = self.sane.take();
        let output = move || {
            if restore {
                restore_terminal(sane.as_mut());
            }

            if let Some(said) = said {
                eprintln!("{said}");
            }
        };
        match signals::heard() {
            None => output(),
            Some(_) => signals::bounded(output),
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if self.taken {
            self.close(None);
        }
    }
}

fn restore_terminal(sane: Option<&mut Command>) {
    // The keyboard modes belong to the alternate screen, so they go before it.
    eprint!("\x1b[<2u\x1b[?1006l\x1b[?1002l\x1b[?2004l\x1b[?1004l\x1b[?1049l\x1b[?25h");
    if let Some(sane) = sane {
        sane.status().ok();
    }
}

fn stopped(
    end: &AgentEnd,
    status: ExitStatus,
    resume: Option<&str>,
    kept_screen: bool,
    log: Option<&Path>,
) -> Option<String> {
    match end {
        AgentEnd::Signal => resume.map(|resume| format!("To resume this session: {resume}")),
        AgentEnd::Refused(why) => kept_screen.then(|| format!("moontack: {why}")),
        _ => {
            let resume = resume.map_or_else(String::new, |resume| {
                format!(" `{resume}` resumes the session where it stopped.")
            });
            let log = log.map_or_else(String::new, |log| format!(" Log: {}", log.display()));
            Some(format!("The agent stopped ({status}).{resume}{log}"))
        }
    }
}

fn resume_command(home: &Home, session: &SessionId, refused: bool) -> Option<String> {
    let directory = home.session(session);
    if refused || !directory.is_saved() {
        return None;
    }

    let name = directory.name().ok().flatten().filter(|name| {
        !name.starts_with('-')
            && !name.chars().any(|c| c.is_control() || is_format(c))
            && name.parse::<SessionId>().is_err()
            && home.find(name).as_ref() == Ok(session)
    });
    Some(match name {
        Some(name) => format!("moontack --resume '{}'", name.replace('\'', r"'\''")),
        None => format!("moontack --resume {session}"),
    })
}

fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
            | '\u{e0100}'..='\u{e01ef}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_requires_an_interactive_run_without_a_signal() {
        let id = SessionId::generate();
        let end = AgentEnd::Switch(Some(id.clone()));
        assert_eq!(
            next(&end, true, false, None, true, false),
            Step::Switch(Some(id))
        );
        assert_eq!(next(&end, false, false, None, true, false), Step::Silent);
        assert_eq!(next(&end, true, true, None, true, false), Step::Stopped);
        assert_eq!(
            next(&AgentEnd::Switch(None), true, false, None, true, false),
            Step::Switch(None)
        );
    }

    #[test]
    fn refused_switch_returns_to_the_previous_session() {
        let id = SessionId::generate();
        let end = AgentEnd::Refused("unavailable".into());
        assert_eq!(
            next(&end, true, false, Some(id.clone()), false, true),
            Step::GoBack(id.clone(), "unavailable".into())
        );
        assert_eq!(next(&end, true, true, Some(id), false, true), Step::Stopped);
        assert_eq!(next(&end, true, false, None, false, true), Step::Stopped);
    }

    #[test]
    fn quit_only_offers_resume_for_a_ready_saved_session() {
        let end = AgentEnd::Quit;
        assert_eq!(next(&end, true, false, None, true, true), Step::Resume);
        assert_eq!(next(&end, true, false, None, true, false), Step::Silent);
        assert_eq!(next(&end, true, false, None, false, true), Step::Silent);
        assert_eq!(next(&end, false, false, None, true, true), Step::Silent);
    }
}
