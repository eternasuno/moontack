use std::process::Child;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::time::Instant;

use rig_harness::harness_protocol::{CLOSE_WAIT, STOP_WAIT};

pub(super) fn bounded(close: impl FnOnce() + Send + 'static) {
    let (done, closed) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().spawn(move || {
        close();
        done.send(()).ok();
    });
    if spawned.is_ok() {
        closed.recv_timeout(CLOSE_WAIT).ok();
    }
}

static HEARD: AtomicI32 = AtomicI32::new(0);

static TIMES: AtomicUsize = AtomicUsize::new(0);

pub(super) fn heard() -> Option<i32> {
    Some(HEARD.load(Ordering::SeqCst)).filter(|signal| *signal != 0)
}

pub(super) struct Watch {
    told: Option<Instant>,
    passed: usize,
    killed: bool,
    replaced: Vec<(libc::c_int, libc::sigaction)>,
}

impl Watch {
    pub(super) fn start() -> Self {
        Self {
            told: None,
            passed: 0,
            killed: false,
            replaced: listen(),
        }
    }

    pub(super) fn pass_on(&mut self, child: &mut Child) {
        let Some(signal) = heard() else {
            return;
        };

        let times = TIMES.load(Ordering::SeqCst).max(1);
        if self.passed < times {
            self.passed = times;
            tell(child, signal);
        }

        let told = *self.told.get_or_insert_with(Instant::now);
        if !self.killed && told.elapsed() >= STOP_WAIT {
            self.killed = true;
            child.kill().ok();
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if heard().is_none() {
            restore(&self.replaced);
        }
    }
}

pub(super) fn end_as_heard() {
    if let Some(signal) = heard() {
        raise(signal);
    }
}

const ENDING: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

fn listen() -> Vec<(libc::c_int, libc::sigaction)> {
    let mut replaced = Vec::new();
    for signal in ENDING {
        unsafe {
            let mut before: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &raw mut before);
            if before.sa_sigaction == libc::SIG_IGN {
                continue;
            }

            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(signal, &raw const action, std::ptr::null_mut());
            replaced.push((signal, before));
        }
    }

    replaced
}

fn restore(replaced: &[(libc::c_int, libc::sigaction)]) {
    for (signal, before) in replaced {
        unsafe {
            libc::sigaction(*signal, before, std::ptr::null_mut());
        }
    }
}

extern "C" fn on_signal(signal: libc::c_int) {
    let _ = HEARD.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    TIMES.fetch_add(1, Ordering::SeqCst);
}

fn tell(child: &Child, signal: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

fn raise(signal: libc::c_int) {
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        let mut unblocked: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut unblocked);
        libc::sigaddset(&raw mut unblocked, signal);
        libc::pthread_sigmask(
            libc::SIG_UNBLOCK,
            &raw const unblocked,
            std::ptr::null_mut(),
        );
        libc::raise(signal);
    }
}
