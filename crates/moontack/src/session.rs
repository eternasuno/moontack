use rig_harness::harness_protocol::{
    Home, RunDir, SessionDir, SessionId, StartReason, end::AgentEnd, fs, is_free, lock_file,
};
use std::{
    error::Error,
    fs::File,
    path::{Path, PathBuf},
};

pub enum Start {
    Resume(SessionId),
    New,
}

pub fn launcher_lock(home: &Home) -> std::io::Result<File> {
    fs::create_dir_all(home.root())?;
    let file = lock_file(&home.root().join("launcher.lock"), true)?;
    file.lock()?;
    Ok(file)
}

pub struct Run {
    pub dir: RunDir,
    _lock: File,
}

impl Drop for Run {
    fn drop(&mut self) {
        clean_run(&self.dir);
    }
}

fn clean_run(run: &RunDir) {
    run.kill_left_groups().ok();
    if !run.log().exists() {
        fs::remove_dir_all(run.path()).ok();
    }
}

pub fn hold_run(home: &Home) -> Result<Run, Box<dyn Error>> {
    home.keep_private();
    let dir = home.run(std::process::id());
    fs::create_dir_all(dir.path())?;
    let lock = lock_file(&dir.lock(), true)?;
    lock.try_lock()?;
    Ok(Run { dir, _lock: lock })
}

pub fn sweep(home: &Home) {
    for entry in fs::read_dir(home.runs()).into_iter().flatten().flatten() {
        let Some(launcher) = entry.file_name().to_str().and_then(|id| id.parse().ok()) else {
            continue;
        };

        let run = home.run(launcher);
        if is_free(&run.lock()) {
            clean_run(&run);
        }
    }

    for entry in fs::read_dir(home.sessions())
        .into_iter()
        .flatten()
        .flatten()
    {
        let session = SessionDir::at(entry.path());
        if session.is_deleting_trash() {
            continue;
        }

        let Ok(Some(lock)) = session.hold_existing_lock() else {
            continue;
        };

        if !session.is_deleting() {
            session.discard_unsaved_locked(lock).ok();
        }
    }
}

pub fn switch(
    home: &Home,
    current: Claimed,
    target: Start,
) -> Result<(Claimed, Option<String>), Box<dyn Error>> {
    let _lock = launcher_lock(home)?;
    match claim(home, target, current.directory.as_deref()) {
        Ok((next, notice)) => {
            drop(current);
            Ok((next, notice))
        }
        Err(failure) => Ok((
            current,
            Some(format!("Could not switch sessions: {failure}.")),
        )),
    }
}

pub struct Claimed {
    pub session: SessionDir,
    pub id: SessionId,
    pub reason: StartReason,
    pub directory: Option<PathBuf>,
    pending_directory: bool,
    pub moved: Option<String>,
    lock: Option<File>,
}

impl Claimed {
    pub fn commit_working_directory(&mut self) -> Result<(), Box<dyn Error>> {
        if self.pending_directory
            && let (Some(directory), Some(lock)) = (&self.directory, &self.lock)
        {
            self.session.set_working_directory_locked(lock, directory)?;
            self.pending_directory = false;
        }

        Ok(())
    }

    pub fn leave(self, run: &RunDir, end: &AgentEnd) -> PathBuf {
        let session = &self.session;
        if session.is_saved() {
            return if matches!(end, AgentEnd::Refused(_)) {
                run.log()
            } else {
                session.log()
            };
        }

        if *end != AgentEnd::Quit {
            fs::rename(session.log(), run.log()).ok();
        }

        run.log()
    }
}

impl Drop for Claimed {
    fn drop(&mut self) {
        if let Some(lock) = self.lock.take() {
            self.session.discard_unsaved_locked(lock).ok();
        }
    }
}

pub fn claim(
    home: &Home,
    start: Start,
    here: Option<&Path>,
) -> Result<(Claimed, Option<String>), Box<dyn Error>> {
    let (id, session, lock, reason) = match start {
        Start::Resume(id) => {
            let session = home.session(&id);
            let missing = || format!("session {id} has no saved conversation");
            if !session.is_saved() {
                return Err(missing().into());
            }

            let lock = fs::optional(session.hold_existing())?
                .ok_or_else(missing)?
                .ok_or_else(|| format!("session {id} is open in another moontack"))?;
            if !session.is_saved() || session.is_deleting() {
                return Err(missing().into());
            }

            (id, session, lock, StartReason::Resumed)
        }
        Start::New => {
            let (id, session, lock) = home.claim_new_session()?;
            let lock = lock.ok_or_else(|| format!("session {id} is already running"))?;
            (id, session, lock, StartReason::New)
        }
    };

    let mut claimed = Claimed {
        session,
        id,
        reason,
        directory: None,
        pending_directory: false,
        moved: None,
        lock: Some(lock),
    };

    let session = &claimed.session;
    let saved = session.saved_directory()?;
    if saved.as_ref().is_some_and(|dir| dir.is_dir()) {
        claimed.directory = saved;
    } else if let Some(here) = here {
        claimed.directory = Some(here.to_path_buf());
        if reason == StartReason::New {
            session.set_working_directory(here)?;
        } else {
            claimed.pending_directory = true;
            claimed.moved = saved.map(|gone| {
                format!(
                    "The session's directory {} is gone, so it runs in {}.",
                    gone.display(),
                    here.display()
                )
            });
        }
    }

    let notice = (reason == StartReason::Resumed).then(|| "Resumed the session.".to_owned());
    Ok((claimed, notice))
}
