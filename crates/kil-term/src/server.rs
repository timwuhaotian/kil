//! The session server, `kil --server` (DESIGN.md §14): owns every session's PTY and child,
//! so they outlive the app that shows them.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions, Permissions},
    io::{self, ErrorKind},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use polling::{Event, Events, PollMode, Poller};

use crate::{
    child,
    events::SessionEvent,
    reaper,
    session::{Session, SessionConfig},
    spawn, sys,
    wire::{self, AdoptRequest, Frame, MIN_PROTOCOL, PROTOCOL, SessionDesc, TabDesc},
};

/// With no session and no client for this long, the server exits.
const IDLE_EXIT: Duration = Duration::from_secs(5);
/// Natural exit after `StopAll` before the reaper escalates, as on quit (DESIGN.md §4.6).
const STOP_GRACE: Duration = Duration::from_millis(500);
/// `sun_path` holds 104 bytes on macOS, the NUL included.
const SOCKET_PATH_MAX: usize = 103;
/// Adopt requests the app has not read yet: at most this many, for at most this long.
const ADOPT_CAP: usize = 8;
const ADOPT_TTL: Duration = Duration::from_secs(10);

/// The socket of the server that keeps its files in `dir`; under `$TMPDIR` if `dir` is too
/// long for a socket path.
#[must_use]
pub fn socket_path(dir: &Path) -> PathBuf {
    let path = dir.join("server.sock");
    if path.as_os_str().len() <= SOCKET_PATH_MAX {
        return path;
    }
    std::env::temp_dir()
        .join(format!("kil-{}", sys::effective_uid()))
        .join("server.sock")
}

/// Starts `exe --server <dir>` from the app, detached from its session and process group,
/// with the hygiene of a shell (DESIGN.md §4.2). Returns once the server has daemonized.
///
/// # Errors
/// If the server can't be started.
pub fn launch(exe: &Path, dir: &Path) -> io::Result<()> {
    private_dir(dir)?;
    let log = File::create(dir.join("server.log"))?;
    let mut command = Command::new(exe);
    command
        .arg("--server")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    sys::install_child_setup(&mut command, spawn::fd_sweep_limit(), false);
    let status = command.spawn()?.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "session server failed to start: {status}"
        )))
    }
}

/// In `kil --server`, before anything else: the launching process exits here, so the
/// server is never a child of the app and leaves no zombie behind.
///
/// # Errors
/// If `fork` fails.
pub fn daemonize() -> io::Result<()> {
    if !sys::fork_single_threaded()? {
        std::process::exit(0);
    }
    Ok(())
}

/// Serves until idle (DESIGN.md §14.3). Returns at once if another server holds `dir`.
///
/// # Errors
/// If the socket can't be set up.
pub fn serve(dir: &Path) -> io::Result<()> {
    let Some(listening) = listen(dir)? else {
        log::info!("another session server owns {}", dir.display());
        return Ok(());
    };
    listening.run();
    Ok(())
}

/// Starts a server on a thread of this process, for tests and for when no separate server
/// can be started; its sessions then end with this process. Returns once it listens.
///
/// # Errors
/// If the socket can't be set up, or another server owns `dir`.
pub fn serve_in_thread(dir: &Path) -> io::Result<()> {
    let listening = listen(dir)?.ok_or_else(|| {
        io::Error::new(
            ErrorKind::AddrInUse,
            "another session server owns the directory",
        )
    })?;
    thread::Builder::new()
        .name("kil-server".into())
        .spawn(move || listening.run())?;
    Ok(())
}

fn private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, Permissions::from_mode(0o700))
}

struct Listening {
    listener: UnixListener,
    socket: PathBuf,
    /// Held for the server's life: a second server would steal the socket.
    _lock: File,
}

fn listen(dir: &Path) -> io::Result<Option<Listening>> {
    private_dir(dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("server.lock"))?;
    if !sys::try_lock(lock.as_fd())? {
        return Ok(None);
    }
    let socket = socket_path(dir);
    if let Some(parent) = socket.parent() {
        private_dir(parent)?;
    }
    // Ours now that we hold the lock: whatever is there is a dead server's.
    match fs::remove_file(&socket) {
        Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, Permissions::from_mode(0o600))?;
    // Streamed sessions ride these sockets, and the kernel starts AF_UNIX sockets with
    // 8 KiB buffers: raised before any accept, so every connection inherits them
    // (DESIGN.md §14.4). A socket that cannot be sized still serves, just slower.
    if let Err(err) = sys::set_socket_buffers(listener.as_raw_fd()) {
        log::warn!("session server: cannot size the socket buffers: {err}");
    }
    Ok(Some(Listening {
        listener,
        socket,
        _lock: lock,
    }))
}

/// A spawn in progress. Before the spawn ran outside the registry lock it held that lock
/// the whole time, so an attach simply blocked behind it; a request that finds
/// [`Entry::Spawning`] waits on this instead, with the same outcome and without stopping
/// every other request (DESIGN.md §14.4).
#[derive(Default)]
struct Claim {
    resolved: Mutex<bool>,
    announced: Condvar,
}

impl Claim {
    /// The spawn is over: whatever waits looks at the registry again and finds it as the
    /// spawn left it.
    fn resolve(&self) {
        *self.resolved.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.announced.notify_all();
    }

    /// Blocks until [`Self::resolve`]. The registry lock must not be held.
    fn wait(&self) {
        let mut resolved = self.resolved.lock().unwrap_or_else(PoisonError::into_inner);
        while !*resolved {
            resolved = self
                .announced
                .wait(resolved)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// What a registry slot holds: the id is taken before its session exists, then held by
/// the live session.
enum Entry {
    /// `Session::spawn` runs on the connection that asked for this id. The claim is given
    /// up when the session is installed, or comes out with nothing when the spawn ends
    /// without one — an `Ended` arriving meanwhile takes the entry out first (a child
    /// that died on arrival), so a session whose `Ended` is spent is never registered.
    Spawning(Arc<Claim>),
    Live(Session),
}

impl Entry {
    /// The live session, if this slot holds one.
    fn live(&self) -> Option<&Session> {
        match self {
            Self::Spawning(_) => None,
            Self::Live(session) => Some(session),
        }
    }
}

/// Sessions by id. A generation tells a session apart from a later one with the same id.
struct Registry {
    sessions: Mutex<HashMap<String, (u64, Entry)>>,
    /// The app's tabs as last published, in sidebar order; filtered to live sessions
    /// when a phone asks. Empty until the app publishes (e.g. no window is open).
    tabs: Mutex<Vec<TabDesc>>,
    /// Phones' adopt requests, oldest first, until the app drains them. The server cannot
    /// reach the app's connection, so it holds them for its next poll.
    pending_adopts: Mutex<VecDeque<(Instant, AdoptRequest)>>,
    generation: AtomicU64,
    /// Connections being served that are not (yet) a session's.
    clients: AtomicUsize,
    /// The accept loop's. It sleeps until a connection comes or something here goes away, so
    /// a server with sessions never wakes on a timer just to see whether it is idle.
    poller: Poller,
}

impl Registry {
    fn new() -> io::Result<Self> {
        Ok(Self {
            sessions: Mutex::default(),
            tabs: Mutex::default(),
            pending_adopts: Mutex::default(),
            generation: AtomicU64::new(0),
            clients: AtomicUsize::new(0),
            poller: Poller::new()?,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u64, Entry)>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish_tabs(&self, tabs: Vec<TabDesc>) {
        *self.tabs.lock().unwrap_or_else(PoisonError::into_inner) = tabs;
    }

    fn queue_adopt(&self, request: AdoptRequest) {
        let mut pending = self
            .pending_adopts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pending.push_back((Instant::now(), request));
        while pending.len() > ADOPT_CAP {
            pending.pop_front();
        }
    }

    /// The adopt requests still within their time to live, taken out as read; the expired
    /// go with them.
    fn drain_adopts(&self) -> Vec<AdoptRequest> {
        let mut pending = self
            .pending_adopts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pending
            .drain(..)
            .filter(|(at, _)| at.elapsed() < ADOPT_TTL)
            .map(|(_, request)| request)
            .collect()
    }

    /// The published tabs with dead panes dropped, order preserved: a tab whose focused
    /// pane died falls back to its first surviving pane, and one with none left goes.
    fn tabs(&self) -> Vec<TabDesc> {
        let live: HashSet<String> = self.lock().keys().cloned().collect();
        let stored = self
            .tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        stored
            .into_iter()
            .filter_map(|mut tab| {
                tab.panes.retain(|pane| live.contains(pane));
                let first = tab.panes.first()?;
                if !live.contains(&tab.session) {
                    tab.session.clone_from(first);
                }
                Some(tab)
            })
            .collect()
    }

    fn is_idle(&self) -> bool {
        self.clients.load(Ordering::Acquire) == 0 && self.lock().is_empty()
    }

    /// A session or a client went away: the accept loop looks again at whether it is idle.
    fn changed(&self) {
        let _ = self.poller.notify();
    }
}

impl Listening {
    #[expect(
        unsafe_code,
        reason = "polling requires a source to outlive its registration: the listener lives in \
                  `self` and is deleted before `run` returns"
    )]
    fn run(self) {
        let registry = match Registry::new() {
            Ok(registry) => Arc::new(registry),
            Err(err) => {
                log::error!("session server: kqueue unavailable: {err}");
                return;
            }
        };
        let poller = &registry.poller;
        if let Err(err) = self.listener.set_nonblocking(true).and_then(|()| {
            // SAFETY: see the method's `expect`.
            // Level-triggered: `add`'s default one-shot would stop watching after the first
            // connection, and nothing would wake the loop for later ones.
            unsafe { poller.add_with_mode(&self.listener, Event::readable(0), PollMode::Level) }
        }) {
            log::error!("session server: cannot watch the socket: {err}");
            return;
        }
        let mut events = Events::new();
        let mut idle_since = None;
        loop {
            // Busy, it sleeps until a connection or `Registry::changed`; idle, until it is
            // time to exit.
            let timeout = if registry.is_idle() {
                let since = *idle_since.get_or_insert_with(Instant::now);
                match IDLE_EXIT.checked_sub(since.elapsed()) {
                    Some(left) if !left.is_zero() => Some(left),
                    _ => break,
                }
            } else {
                idle_since = None;
                None
            };
            events.clear();
            if let Err(err) = poller.wait(&mut events, timeout)
                && err.kind() != ErrorKind::Interrupted
            {
                log::error!("session server: poll failed: {err}");
                break;
            }
            loop {
                match self.listener.accept() {
                    Ok((stream, _)) => accept(stream, &registry),
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(err) => {
                        log::warn!("session server: accept failed: {err}");
                        break;
                    }
                }
            }
        }
        let _ = poller.delete(&self.listener);
        let _ = fs::remove_file(&self.socket);
        log::info!("session server: idle, exiting");
    }
}

fn accept(stream: UnixStream, registry: &Arc<Registry>) {
    // macOS hands out accepted sockets with the listener's O_NONBLOCK. They also inherit
    // its buffer sizes; set again here in case that ever stops being true (DESIGN.md §14.4).
    if let Err(err) = stream.set_nonblocking(false) {
        log::warn!("session server: cannot use a connection: {err}");
        return;
    }
    if let Err(err) = sys::set_socket_buffers(stream.as_raw_fd()) {
        log::warn!("session server: cannot size a connection's buffers: {err}");
    }
    match sys::peer_uid(stream.as_fd()) {
        Ok(uid) if uid == sys::effective_uid() => {}
        result => {
            log::warn!("session server: refused a connection from {result:?}");
            return;
        }
    }
    registry.clients.fetch_add(1, Ordering::AcqRel);
    let served = Arc::clone(registry);
    let spawned = thread::Builder::new()
        .name("kil-server-client".into())
        .spawn(move || {
            if let Err(err) = serve_client(stream, &served) {
                log::debug!("session server: client ended: {err}");
            }
            served.clients.fetch_sub(1, Ordering::AcqRel);
            served.changed();
        });
    if let Err(err) = spawned {
        log::error!("session server: no thread for a client: {err}");
        // Counted above but never served: it must not keep the server from going idle.
        registry.clients.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Serves requests until the connection closes or becomes a session's.
fn serve_client(mut stream: UnixStream, registry: &Arc<Registry>) -> io::Result<()> {
    let mut frame = wire::receive(&mut stream)?;
    // The bridge declares a phone's connection before the phone says hello itself.
    let mut remote = false;
    while frame == Some(Frame::Remote) {
        remote = true;
        frame = wire::receive(&mut stream)?;
    }
    let Some(Frame::Hello { protocol }) = frame else {
        return Ok(());
    };
    wire::send(&mut stream, &Frame::Hello { protocol: PROTOCOL })?;
    if !(MIN_PROTOCOL..=PROTOCOL).contains(&protocol) {
        return Ok(());
    }
    loop {
        let Some(frame) = wire::receive(&mut stream)? else {
            return Ok(());
        };
        match frame {
            Frame::List => {
                let ids = registry.lock().keys().cloned().collect();
                wire::send(&mut stream, &Frame::Sessions(ids))?;
            }
            Frame::Watchers => wire::send(&mut stream, &Frame::Watching(watched(registry)))?,
            Frame::Describe => wire::send(&mut stream, &Frame::Roster(roster(registry)))?,
            // Only the app may say what its tabs are, or read the adopt queue: a phone's
            // snapshot and question are dropped.
            Frame::PublishTabs(tabs) if !remote => registry.publish_tabs(tabs),
            Frame::DescribeTabs => wire::send(&mut stream, &Frame::Tabs(registry.tabs()))?,
            Frame::PendingAdopts if !remote => {
                wire::send(&mut stream, &Frame::Adopts(registry.drain_adopts()))?;
            }
            Frame::PublishTabs(_) | Frame::PendingAdopts => {}
            Frame::Adopt(request) => {
                if valid_adopt_id(&request.id) {
                    registry.queue_adopt(request);
                    wire::send(&mut stream, &Frame::AdoptQueued)?;
                } else {
                    log::warn!("session server: refused an adopt of {:?}", request.id);
                    wire::send(
                        &mut stream,
                        &Frame::Failed(format!("invalid session id {:?}", request.id)),
                    )?;
                }
            }
            Frame::Controllers => {
                let controlling = registry
                    .lock()
                    .iter()
                    .filter(|(_, (_, entry))| entry.live().is_some_and(Session::remote_active))
                    .map(|(id, _)| id.clone())
                    .collect();
                wire::send(&mut stream, &Frame::Controlling(controlling))?;
            }
            // A connection of its own may declare itself remote after its hello.
            Frame::Remote => remote = true,
            // A phone may end a session it shows, not every desktop job.
            Frame::StopAll if !remote => {
                stop_all(registry);
                wire::send(&mut stream, &Frame::Stopped)?;
            }
            Frame::StopAll => {
                log::warn!("session server: refused a StopAll from a remote connection");
                wire::send(
                    &mut stream,
                    &Frame::Failed("remote clients may not stop all".into()),
                )?;
            }
            Frame::Spawn { id, config } => {
                stream = match spawn_in_served(stream, registry, id, &config, remote)? {
                    Some(stream) => stream,
                    None => return Ok(()),
                };
            }
            Frame::Attach { id } => {
                // A spawn in progress holds its id: waited out here exactly as this
                // blocked on the registry lock while the spawn held that.
                loop {
                    let claim = {
                        let sessions = registry.lock();
                        match sessions.get(&id) {
                            Some((_, Entry::Live(session))) => {
                                wire::send(&mut stream, &Frame::Attached(session.identity()))?;
                                session.attach(stream, remote);
                                return Ok(());
                            }
                            Some((_, Entry::Spawning(claim))) => Arc::clone(claim),
                            None => break,
                        }
                    };
                    claim.wait();
                }
                wire::send(&mut stream, &Frame::Missing)?;
            }
            other => {
                log::warn!("session server: unexpected request {other:?}");
                return Ok(());
            }
        }
    }
}

/// A `Spawn` on a served connection: the id is claimed, the session is spawned with the
/// registry lock released, and the stream is handed to it. Back as `Some(stream)` when the
/// spawn was refused or failed — a `Failed` frame went out and the connection serves on —
/// and `None` when the session took the stream (DESIGN.md §14.4).
fn spawn_in_served(
    mut stream: UnixStream,
    registry: &Arc<Registry>,
    id: String,
    config: &SessionConfig,
    remote: bool,
) -> io::Result<Option<UnixStream>> {
    let generation = registry.generation.fetch_add(1, Ordering::AcqRel);
    let weak = Arc::downgrade(registry);
    let name = id.clone();
    let ended = move |event| {
        if let (SessionEvent::Ended, Some(registry)) = (event, weak.upgrade()) {
            let mut sessions = registry.lock();
            if sessions.get(&name).is_some_and(|(g, _)| *g == generation) {
                sessions.remove(&name);
            }
            drop(sessions);
            registry.changed();
        }
    };
    // The id is claimed before the spawn and taken over by the session when
    // it lands: the fork, exec and replay parse run without the registry
    // lock, so k panes restoring at once no longer queue behind each other
    // (DESIGN.md §14.4). A second spawn of the id finds the claim and is
    // refused exactly as it found the locked map before.
    let claim = Arc::new(Claim::default());
    let mut sessions = registry.lock();
    if sessions.contains_key(&id) {
        drop(sessions);
        wire::send(&mut stream, &Frame::Failed(format!("{id} already runs")))?;
        return Ok(Some(stream));
    }
    sessions.insert(
        id.clone(),
        (generation, Entry::Spawning(Arc::clone(&claim))),
    );
    drop(sessions);
    match Session::spawn_served(config, ended) {
        Ok(session) => {
            let mut sessions = registry.lock();
            // An `Ended` that took the claim while spawning (a child that
            // died on arrival) must not be undone: its `Ended` is spent, so
            // a session installed now would stay listed for good. The client
            // is still handed its mirror, which ends as the session did.
            let ours = sessions
                .get(&id)
                .is_some_and(|(g, entry)| *g == generation && matches!(entry, Entry::Spawning(_)));
            let delivered = wire::send(&mut stream, &Frame::Attached(session.identity()));
            if delivered.is_ok() {
                session.attach(stream, remote);
            }
            if ours {
                if delivered.is_ok() {
                    sessions.insert(id, (generation, Entry::Live(session)));
                } else {
                    // The client went away before it heard back; the drop
                    // ends the session and its `Ended` finds nothing here.
                    sessions.remove(&id);
                }
            }
            drop(sessions);
            claim.resolve();
            delivered?;
            Ok(None)
        }
        Err(err) => {
            // A spawn that failed before its loop started emits no `Ended`,
            // so the claim comes out here (one whose loop ran is cleaned up
            // by its `Ended` already).
            let mut sessions = registry.lock();
            if sessions
                .get(&id)
                .is_some_and(|(g, entry)| *g == generation && matches!(entry, Entry::Spawning(_)))
            {
                sessions.remove(&id);
            }
            drop(sessions);
            claim.resolve();
            let message = match std::error::Error::source(&err) {
                Some(source) => format!("{err}: {source}"),
                None => err.to_string(),
            };
            wire::send(&mut stream, &Frame::Failed(message))?;
            Ok(Some(stream))
        }
    }
}

/// Sessions with more than one client: the app holds one per pane it shows, so any
/// extra is a watcher.
fn watched(registry: &Registry) -> Vec<String> {
    registry
        .lock()
        .iter()
        .filter(|(_, (_, entry))| {
            entry
                .live()
                .is_some_and(|session| session.attached_clients() > 1)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Every session described, for a client naming panes it has not attached to.
fn roster(registry: &Registry) -> Vec<SessionDesc> {
    registry
        .lock()
        .iter()
        .map(|(id, (_, entry))| {
            let Some(session) = entry.live() else {
                // A spawn still starting: no title or directory is known yet and no job
                // runs in it (wire.rs takes empty strings for unknown).
                return SessionDesc {
                    id: id.clone(),
                    title: String::new(),
                    cwd: String::new(),
                    busy: false,
                    job: String::new(),
                };
            };
            // One probe per session: `cwd` and `is_busy` would each ask the kernel for
            // the foreground process, and Describe names every pane.
            let foreground = session.foreground();
            let busy = foreground.as_ref().is_some_and(|process| !process.is_shell);
            let job = foreground
                .as_ref()
                .filter(|process| !process.is_shell)
                .map(|process| process.name.clone())
                .unwrap_or_default();
            SessionDesc {
                id: id.clone(),
                title: session.title().unwrap_or_default(),
                cwd: session
                    .cwd_from(foreground)
                    .map(|cwd| cwd.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                busy,
                job,
            }
        })
        .collect()
}

/// Whether `id` is a session id the app may adopt: 1 to 64 of `[A-Za-z0-9-]`.
fn valid_adopt_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// Hangs every session up, then gives their programs a moment before the reaper's SIGKILL.
fn stop_all(registry: &Registry) {
    let sessions: Vec<_> = registry.lock().drain().collect();
    drop(sessions);
    if !child::wait_for_children(STOP_GRACE) {
        reaper::expedite_reaping();
        if !child::wait_for_children(STOP_GRACE) {
            log::warn!(
                "{} session children still running after StopAll",
                child::live_children()
            );
        }
    }
}
