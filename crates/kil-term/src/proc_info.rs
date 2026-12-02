//! Process identity and foreground-job queries (DESIGN.md §4.3).

use std::{
    collections::HashSet,
    ffi::OsString,
    fs, io,
    num::NonZeroI32,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::sys;

/// A process ID; never zero or negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pid(NonZeroI32);

impl Pid {
    /// Wraps a raw PID, rejecting zero and negative values (which address groups in `kill`).
    #[must_use]
    pub fn new(raw: i32) -> Option<Self> {
        NonZeroI32::new(raw).filter(|pid| pid.get() > 0).map(Self)
    }

    /// The raw PID.
    #[must_use]
    pub fn get(self) -> i32 {
        self.0.get()
    }
}

/// Device number of a PTY; processes it controls report it as their `e_tdev`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TtyId(pub(crate) u32);

/// macOS reports `NODEV` for a process without a controlling terminal.
const NO_TTY: u32 = u32::MAX;
/// Enough to cross nested agents and shells without trusting an unbounded parent chain.
const MAX_ANCESTORS: usize = 64;

/// The nearest process in this process's parent chain that has a controlling terminal.
pub(crate) fn ancestor_tty() -> Option<TtyId> {
    let raw = i32::try_from(std::process::id()).ok()?;
    ancestor_tty_from(Pid::new(raw)?, |pid| {
        let info = sys::bsd_info(pid.get())?;
        Some((Pid::new(info.ppid), info.tdev))
    })
}

fn ancestor_tty_from(
    start: Pid,
    mut info: impl FnMut(Pid) -> Option<(Option<Pid>, u32)>,
) -> Option<TtyId> {
    let mut seen = HashSet::new();
    let mut current = Some(start);
    for _ in 0..MAX_ANCESTORS {
        let pid = current?;
        if !seen.insert(pid) {
            return None;
        }
        let (parent, tdev) = info(pid)?;
        if tdev != NO_TTY {
            return Some(TtyId(tdev));
        }
        current = parent;
    }
    None
}

/// The `/dev` entry for a controlling terminal's device number.
pub(crate) fn tty_path(tty: TtyId) -> io::Result<PathBuf> {
    for entry in fs::read_dir("/dev")? {
        let entry = entry?;
        if entry.file_type()?.is_char_device() && entry.metadata()?.rdev() == u64::from(tty.0) {
            return Ok(entry.path());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no /dev entry for terminal device {}", tty.0),
    ))
}

/// When a process was forked. With the PID it names one process for its whole life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StartTime {
    sec: u64,
    usec: u64,
}

impl StartTime {
    fn of(info: &sys::BsdInfo) -> Self {
        Self {
            sec: info.start_sec,
            usec: info.start_usec,
        }
    }
}

/// A PID pinned to one process: a recycled PID has a different start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProcIdentity {
    pid: Pid,
    start: StartTime,
}

impl ProcIdentity {
    /// Records the identity of the process currently holding `pid`.
    #[must_use]
    pub fn capture(pid: Pid) -> Option<Self> {
        let info = sys::bsd_info(pid.get())?;
        Some(Self {
            pid,
            start: StartTime::of(&info),
        })
    }

    /// The PID.
    #[must_use]
    pub fn pid(self) -> Pid {
        self.pid
    }

    /// An identity captured by another process (the session server).
    pub(crate) fn from_parts(pid: Pid, sec: u64, usec: u64) -> Self {
        Self {
            pid,
            start: StartTime { sec, usec },
        }
    }

    /// When the process started.
    pub(crate) fn started(self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.start.sec) + Duration::from_micros(self.start.usec)
    }

    pub(crate) fn start_parts(self) -> (u64, u64) {
        (self.start.sec, self.start.usec)
    }

    /// Whether this exact process is still running (not exited, not recycled).
    #[must_use]
    pub fn is_alive(self) -> bool {
        self.info().is_some_and(|info| !info.zombie)
    }

    /// Current info, if `pid` still names this process.
    fn info(self) -> Option<sys::BsdInfo> {
        sys::bsd_info(self.pid.get()).filter(|info| StartTime::of(info) == self.start)
    }
}

/// The process group leader in the foreground of a session's terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForegroundProcess {
    /// Leader of the foreground process group.
    pub pid: Pid,
    /// Executable name; empty if the leader already exited while its group lives on.
    pub name: String,
    /// Working directory of the leader, when readable.
    pub cwd: Option<PathBuf>,
    /// True when the shell itself is in the foreground, i.e. the session is idle.
    pub is_shell: bool,
}

/// Finds the foreground process of `shell`'s terminal.
///
/// Every PID is verified before use: the shell by start time, the foreground leader by
/// controlling terminal. A recycled PID therefore yields `None`, never a stranger.
pub(crate) fn foreground(shell: ProcIdentity, tty: TtyId) -> Option<ForegroundProcess> {
    let info = shell
        .info()
        .filter(|info| !info.zombie && info.tdev == tty.0)?;
    if info.tpgid <= 0 || info.tpgid == info.pgid {
        return Some(ForegroundProcess {
            pid: shell.pid,
            cwd: sys::cwd(shell.pid.get()),
            name: info.name,
            is_shell: true,
        });
    }
    let pid = Pid::new(info.tpgid)?;
    let Some(leader) = sys::bsd_info(pid.get()) else {
        // A pipeline whose leader exited: the group is still busy, its name unknown.
        return Some(ForegroundProcess {
            pid,
            name: String::new(),
            cwd: None,
            is_shell: false,
        });
    };
    (leader.tdev == tty.0).then(|| ForegroundProcess {
        pid,
        cwd: sys::cwd(pid.get()),
        name: leader.name,
        is_shell: false,
    })
}

/// The job in the foreground of a session's terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// Arguments of its leader, `argv[0]` first, as the leader's memory holds them now: a
    /// program that set its title has overwritten them.
    pub args: Vec<OsString>,
    /// The command line the shell started it from, as typed, when the shell reported it.
    pub command_line: Option<String>,
}

/// The foreground job. `None` while the shell itself is in the foreground, or when the job
/// can't be read (another user's process, e.g. `sudo`).
pub(crate) fn job(shell: ProcIdentity, tty: TtyId) -> Option<Job> {
    let leader = foreground(shell, tty).filter(|job| !job.is_shell)?.pid;
    let args = sys::proc_args(leader.get())?;
    // The line is the shell's: a job's own children, e.g. a shell it runs, ran something else.
    let started_by_shell =
        sys::bsd_info(leader.get()).is_some_and(|info| info.ppid == shell.pid.get());
    let command_line = started_by_shell
        .then(|| crate::shell::command_line(shell))
        .flatten();
    Some(Job { args, command_line })
}

/// The resident memory of `shell` and every process below it, in bytes.
///
/// The tree is walked down the parent link, so a program that reparented itself to launchd
/// is not counted: it is no longer the session's. A session's own shell is counted, so the
/// figure is what closing the session would give back.
pub(crate) fn subtree_rss(shell: ProcIdentity) -> u64 {
    let mut total = 0;
    let mut seen = HashSet::new();
    let mut queue = vec![shell.pid.get()];
    while let Some(pid) = queue.pop() {
        // A PID can be listed twice if it was recycled while the tree was walked.
        if !seen.insert(pid) {
            continue;
        }
        total += sys::rss(pid).unwrap_or(0);
        queue.extend(sys::child_pids(pid));
    }
    total
}

/// Working directory of the shell itself, wherever its foreground job runs.
pub(crate) fn shell_cwd(shell: ProcIdentity) -> Option<PathBuf> {
    shell.info().filter(|info| !info.zombie)?;
    sys::cwd(shell.pid.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Pid {
        Pid::new(i32::try_from(std::process::id()).unwrap()).unwrap()
    }

    #[test]
    fn pid_new_should_reject_zero_and_negative() {
        assert_eq!((Pid::new(0), Pid::new(-1)), (None, None));
    }

    #[test]
    fn ancestor_tty_should_choose_the_nearest_controlling_terminal() {
        let start = Pid::new(10).unwrap();
        let parent = Pid::new(11).unwrap();
        let found = ancestor_tty_from(start, |pid| {
            if pid == start {
                Some((Some(parent), NO_TTY))
            } else {
                assert_eq!(pid, parent);
                Some((None, 42))
            }
        });
        assert_eq!(found, Some(TtyId(42)));
    }

    #[test]
    fn ancestor_tty_should_stop_at_a_parent_loop() {
        let start = Pid::new(10).unwrap();
        let found = ancestor_tty_from(start, |pid| Some((Some(pid), NO_TTY)));
        assert_eq!(found, None);
    }

    #[test]
    fn ancestor_tty_should_bound_the_walk() {
        let start = Pid::new(10).unwrap();
        let mut calls = 0;
        let found = ancestor_tty_from(start, |pid| {
            calls += 1;
            Some((Pid::new(pid.get().checked_add(1)?), NO_TTY))
        });
        assert_eq!(found, None);
        assert_eq!(calls, MAX_ANCESTORS);
    }

    #[test]
    fn is_alive_should_be_true_for_current_process() {
        assert!(ProcIdentity::capture(me()).unwrap().is_alive());
    }

    #[test]
    fn is_alive_should_be_false_when_pid_was_recycled() {
        let mut identity = ProcIdentity::capture(me()).unwrap();
        identity.start.usec += 1;
        assert!(!identity.is_alive());
    }

    #[test]
    fn is_alive_should_be_false_after_child_is_reaped() {
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = Pid::new(i32::try_from(child.id()).unwrap()).unwrap();
        let identity = ProcIdentity::capture(pid);
        child.wait().unwrap();
        assert!(!identity.is_some_and(ProcIdentity::is_alive));
    }

    #[test]
    fn subtree_rss_should_count_the_processes_below_the_shell() {
        let mut shell = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & sleep 30; wait"])
            .spawn()
            .unwrap();
        let pid = Pid::new(i32::try_from(shell.id()).unwrap()).unwrap();
        let identity = ProcIdentity::capture(pid).unwrap();
        // The children need a moment to be forked.
        let mut tree = 0;
        for _ in 0..50 {
            tree = subtree_rss(identity);
            if tree > sys::rss(pid.get()).unwrap_or(0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let alone = sys::rss(pid.get()).unwrap_or(0);
        assert!(tree > alone, "the children are not counted");
        // Nothing may outlive the test.
        for child in sys::child_pids(pid.get()) {
            let _ = sys::kill(child, libc::SIGKILL);
        }
        let _ = shell.kill();
        let _ = shell.wait();
    }
}
