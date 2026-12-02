//! Process-wide owner of children whose sessions closed (DESIGN.md §4.5).
//!
//! Closing never blocks the caller: the child is adopted here, reaped when kqueue reports
//! its exit, and `SIGKILL`ed if it outlives its grace period.

use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, OnceLock,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use polling::{Events, Poller};

use crate::{
    child::{OwnedChild, Reap},
    sys,
};

/// Time a closed session's child gets to exit after hangup before `SIGKILL`.
pub(crate) const CLOSE_GRACE: Duration = Duration::from_secs(3);
/// Re-check interval after `SIGKILL`; logs if a child still has not exited.
const KILL_WAIT: Duration = Duration::from_secs(2);
/// Fallback sweep in case a kqueue registration failed (e.g. the child exited first).
const SWEEP: Duration = Duration::from_millis(250);

enum Command {
    Adopt { child: OwnedChild, grace: Duration },
    Expedite,
}

pub(crate) struct Reaper {
    tx: Sender<Command>,
    poller: Option<Arc<Poller>>,
}

impl Reaper {
    /// The process-wide reaper, started on first use.
    pub(crate) fn get() -> &'static Self {
        static REAPER: OnceLock<Reaper> = OnceLock::new();
        REAPER.get_or_init(Self::start)
    }

    fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let poller = Poller::new()
            .inspect_err(|err| log::error!("reaper: kqueue unavailable ({err}); sweeping only"))
            .ok()
            .map(Arc::new);
        let worker = poller.clone();
        if let Err(err) = thread::Builder::new()
            .name("kil-reaper".into())
            .spawn(move || run(&rx, worker.as_deref()))
        {
            log::error!("reaper: failed to start thread ({err}); launchd reaps at exit");
        }
        Self { tx, poller }
    }

    /// Takes ownership of `child`, which must already have been hung up.
    pub(crate) fn adopt(&self, child: OwnedChild, grace: Duration) {
        self.send(Command::Adopt { child, grace });
    }

    fn send(&self, command: Command) {
        if self.tx.send(command).is_err() {
            log::error!("reaper thread is gone; launchd reaps at exit");
        }
        if let Some(poller) = &self.poller {
            let _ = poller.notify();
        }
    }
}

/// Ends every pending grace period: remaining closed-session children get `SIGKILL` now.
pub fn expedite_reaping() {
    Reaper::get().send(Command::Expedite);
}

struct Ward {
    /// The child, taken out for the length of one sweep's reap attempt and put back once it
    /// is seen still running.
    child: Option<OwnedChild>,
    deadline: Instant,
    killed: bool,
}

fn key(child: &OwnedChild) -> usize {
    usize::try_from(child.pid().get()).unwrap_or_default()
}

fn run(rx: &Receiver<Command>, poller: Option<&Poller>) {
    let mut wards: HashMap<usize, Ward> = HashMap::new();
    let mut events = Events::new();
    loop {
        if !receive(rx, poller, &mut wards) && wards.is_empty() {
            return;
        }
        let now = Instant::now();
        // Swept in place: handing the map back and forth rebuilt it, with fresh allocations,
        // on every 250ms wake for as long as any ward lingered.
        wards.retain(|_, ward| sweep(ward, poller, now));
        let timeout = wards
            .values()
            .map(|ward| ward.deadline.saturating_duration_since(now).min(SWEEP))
            .min();
        let Some(poller) = poller else {
            thread::sleep(timeout.unwrap_or(SWEEP));
            continue;
        };
        events.clear();
        if let Err(err) = poller.wait(&mut events, timeout)
            && err.kind() != io::ErrorKind::Interrupted
        {
            log::error!("reaper: kqueue wait failed: {err}");
            thread::sleep(SWEEP);
        }
    }
}

/// Drains commands; returns `false` once every sender is gone.
fn receive(
    rx: &Receiver<Command>,
    poller: Option<&Poller>,
    wards: &mut HashMap<usize, Ward>,
) -> bool {
    loop {
        match rx.try_recv() {
            Ok(Command::Adopt { child, grace }) => {
                if let Some(poller) = poller {
                    // Failure means the child already exited; the sweep reaps it.
                    let _ = sys::watch_exit(poller, child.as_std(), key(&child));
                }
                let deadline = Instant::now() + grace;
                wards.insert(
                    key(&child),
                    Ward {
                        child: Some(child),
                        deadline,
                        killed: false,
                    },
                );
            }
            Ok(Command::Expedite) => {
                let now = Instant::now();
                for ward in wards.values_mut().filter(|ward| !ward.killed) {
                    ward.deadline = now;
                }
            }
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
        }
    }
}

/// One sweep of one ward: reaps it if it exited, escalates past its deadline, and reports
/// whether it is to stay in the map. The kqueue watch is re-armed every sweep, exactly as
/// before: polling keeps a fired one-shot's source, so it must be deleted while the PID is
/// still ours or it would refuse the watch of a recycled PID.
fn sweep(ward: &mut Ward, poller: Option<&Poller>, now: Instant) -> bool {
    let Some(child) = ward.child.take() else {
        return false;
    };
    if let Some(poller) = poller {
        sys::unwatch_exit(poller, child.as_std());
    }
    let child = match child.try_reap() {
        Reap::Exited(status) => {
            log::debug!("reaper: child exited with {status}");
            return false;
        }
        Reap::Running(child) => child,
    };
    if now >= ward.deadline {
        if ward.killed {
            log::error!(
                "reaper: pid {} survived SIGKILL; still waiting",
                child.pid().get()
            );
        } else if let Err(err) = child.signal(libc::SIGKILL) {
            log::error!("reaper: SIGKILL pid {} failed: {err}", child.pid().get());
        }
        ward.deadline = now + KILL_WAIT;
        ward.killed = true;
    }
    if let Some(poller) = poller {
        // Failure means the child already began exiting; the sweep reaps it.
        let _ = sys::watch_exit(poller, child.as_std(), key(&child));
    }
    ward.child = Some(child);
    true
}
