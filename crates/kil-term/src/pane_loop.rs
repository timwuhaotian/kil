//! A session's I/O thread (DESIGN.md §3, §14.4): reads the PTY into the terminal, writes
//! input, watches the child's exit, answers the program's queries, and forwards output to
//! the clients attached through the session server.
//!
//! Not alacritty's `EventLoop`: that reads before it takes the terminal lock, so an attach
//! landing between a read and its parse would lose or repeat those bytes. Here one thread
//! reads, parses and forwards, and handles attaches, so the hand-off is exact.

use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{self, ErrorKind, Read, Write},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use alacritty_terminal::{
    event::{Event as TermEvent, EventListener, WindowSize},
    sync::FairMutex,
    term::Term,
    vte::ansi::{Processor, StdSyncHandler},
};
use polling::{Event, Events, PollMode, Poller};

use crate::{
    events::{EventProxy, SessionEvent},
    pty::{CHILD_EVENT_TOKEN, Pty, READ_WRITE_TOKEN},
    session::{GridSize, RemoteState},
    snapshot::{Palette, Rgba},
    state,
    wire::{self, Frame, Inbox, OUTPUT_CHUNK, Outbox},
};

/// Poller key of the attached clients. They share one key: on an event every
/// client is polled (non-blocking), so it does not matter which one fired it.
const CLIENT_TOKEN: usize = 2;
/// Bytes parsed per terminal lock, so the UI's snapshots are not starved.
const MAX_LOCKED_READ: usize = 64 << 10;
/// Bytes read before the loop goes back to the poller, so input and commands keep flowing:
/// they are drained only at the loop top, so a small cap bounds how long a keystroke can
/// queue behind a program's flood.
const MAX_READ: usize = 256 << 10;
/// A client with this much live output waiting is dropped: it fell too far behind
/// to catch up, and the program must never wait for a terminal (DESIGN.md
/// §14.4). A dropped app reattaches with the full state. Well above one read's worth, so
/// a burst read in one go can't sink a client that keeps up; the state an attach starts
/// with doesn't count (see [`Client::grace`]).
const CLIENT_HIGH_WATER: usize = 4 << 20;
/// A client that takes nothing for this long while output waits is dropped, so a stopped
/// or hung app never stalls the program. It reattaches with the full state.
const CLIENT_STALL: Duration = Duration::from_secs(2);
/// A full-screen program attached to is made to redraw: shrunk by a row, then this much
/// later restored (DESIGN.md §14.5).
const REDRAW_NUDGE: Duration = Duration::from_millis(30);
/// Time to send a closing client what is queued for it, e.g. the exit status.
const FLUSH_ON_EXIT: Duration = Duration::from_millis(200);
/// Room left on top of a client's whole state when it attaches: the ≤64 KiB Output frames
/// carry headers, and a phone is sent the palette right after.
const ATTACH_MARGIN: usize = OUTPUT_CHUNK;

pub(crate) enum Command {
    Input(Cow<'static, [u8]>),
    Resize(WindowSize),
    /// Hand this connection the session: its state, then its output. `remote` marks it a
    /// phone's, so its input reads as driving the session.
    Attach {
        stream: UnixStream,
        remote: bool,
    },
    /// Answer color queries from this palette.
    Palette(Palette),
    Shutdown,
}

/// Commands to a pane loop, from any thread.
#[derive(Clone)]
pub(crate) struct LoopSender {
    tx: Sender<Command>,
    poller: Arc<Poller>,
}

impl LoopSender {
    pub(crate) fn send(&self, command: Command) {
        if self.tx.send(command).is_ok() {
            let _ = self.poller.notify();
        }
    }

    pub(crate) fn input(&self, bytes: Cow<'static, [u8]>) {
        self.send(Command::Input(bytes));
    }
}

/// The poller and the command channel, made before the terminal so its replies can reach
/// the loop from the first parse.
pub(crate) struct Channel {
    sender: LoopSender,
    rx: Receiver<Command>,
}

impl Channel {
    pub(crate) fn new() -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let poller = Arc::new(Poller::new()?);
        Ok(Self {
            sender: LoopSender { tx, poller },
            rx,
        })
    }

    pub(crate) fn sender(&self) -> LoopSender {
        self.sender.clone()
    }
}

/// Starts the loop. It ends on [`Command::Shutdown`], a client's `Close`, or the child's
/// exit, and drops the PTY itself (hangup, then the reaper), so nothing ever joins it.
pub(crate) fn spawn(
    channel: Channel,
    term: Arc<FairMutex<Term<EventProxy>>>,
    events: EventProxy,
    pty: Pty,
    palette: Palette,
    clients: Arc<AtomicUsize>,
    remote: Arc<Mutex<RemoteState>>,
) -> io::Result<()> {
    let mut pane_loop = PaneLoop::new(channel, term, events, pty, palette, clients, remote);
    pane_loop.notifications = Some(crate::notify::Scanner::default());
    start(pane_loop)
}

/// Starts a loop for a session whose events a server owns: its sink drops every
/// [`SessionEvent::Notify`] (server.rs's matches only `Ended`), so scanning the output for
/// OSC 9/777 would be an O(bytes) pass for nothing (DESIGN.md §14.4).
pub(crate) fn spawn_without_notifications(
    channel: Channel,
    term: Arc<FairMutex<Term<EventProxy>>>,
    events: EventProxy,
    pty: Pty,
    palette: Palette,
    clients: Arc<AtomicUsize>,
    remote: Arc<Mutex<RemoteState>>,
) -> io::Result<()> {
    start(PaneLoop::new(
        channel, term, events, pty, palette, clients, remote,
    ))
}

fn start(pane_loop: PaneLoop) -> io::Result<()> {
    thread::Builder::new()
        .name("kil-pane".into())
        .spawn(move || pane_loop.run())
        .map(drop)
}

struct PaneLoop {
    poller: Arc<Poller>,
    rx: Receiver<Command>,
    pty: Pty,
    term: Arc<FairMutex<Term<EventProxy>>>,
    events: EventProxy,
    parser: Processor<StdSyncHandler>,
    /// Picks OSC 9 and 777 notifications out of the output, which the parser drops; `None`
    /// when the sink drops them all (a server session), so the scan is skipped.
    notifications: Option<crate::notify::Scanner>,
    /// Input for the program; `writing` bytes of the front one are already written.
    writes: VecDeque<Cow<'static, [u8]>>,
    writing: usize,
    /// What the master is registered for.
    interest: Event,
    /// Every attached client: the Kil window's mirror feed, a phone, a test.
    /// Output is fanned out to all of them; input is taken from any.
    clients: Vec<Client>,
    /// Frames read from the clients in one pass, and paired with whose client each was;
    /// kept here so a pass allocates no Vecs of its own.
    fresh: Vec<Frame>,
    frames: Vec<(Frame, bool)>,
    /// How many are attached, for the server's `Watching` reply.
    attached: Arc<AtomicUsize>,
    /// The phone's presence, for the server's `Controlling` reply.
    remote: Arc<Mutex<RemoteState>>,
    /// When to restore the size shrunk to make a full-screen program redraw.
    nudge: Option<(Instant, WindowSize)>,
    /// What color queries are answered from, after the program's own overrides.
    palette: Palette,
}

/// What ended the loop.
enum Stop {
    Exited(std::process::ExitStatus),
    /// A client sent `Close`: the session is over for every client, as an exit is.
    ClosedByClient,
    Closed,
}

impl PaneLoop {
    fn new(
        channel: Channel,
        term: Arc<FairMutex<Term<EventProxy>>>,
        events: EventProxy,
        pty: Pty,
        palette: Palette,
        clients: Arc<AtomicUsize>,
        remote: Arc<Mutex<RemoteState>>,
    ) -> Self {
        let Channel { sender, rx } = channel;
        Self {
            poller: Arc::clone(&sender.poller),
            rx,
            pty,
            term,
            events,
            parser: Processor::new(),
            notifications: None,
            writes: VecDeque::new(),
            writing: 0,
            interest: Event::readable(READ_WRITE_TOKEN),
            clients: Vec::new(),
            fresh: Vec::new(),
            frames: Vec::new(),
            attached: clients,
            remote,
            nudge: None,
            palette,
        }
    }

    fn run(mut self) {
        if let Err(err) = self
            .pty
            .register(&self.poller, Event::readable(READ_WRITE_TOKEN))
        {
            log::error!("pane loop registration failed: {err}");
            return;
        }
        let mut events = Events::new();
        let mut buf = vec![0_u8; MAX_LOCKED_READ];
        let stop = loop {
            events.clear();
            if let Err(err) = self.poller.wait(&mut events, self.timeout())
                && err.kind() != ErrorKind::Interrupted
            {
                log::error!("pane loop poll failed: {err}");
                break Stop::Closed;
            }
            self.timers();
            if !self.commands() {
                break Stop::Closed;
            }
            let mut exited = None;
            let mut closed = false;
            let mut close_requested = false;
            for event in events.iter() {
                match event.key {
                    CHILD_EVENT_TOKEN => exited = self.pty.next_child_event().or(exited),
                    READ_WRITE_TOKEN => {
                        if event.readable
                            && let Err(err) = self.read(&mut buf)
                        {
                            log::error!("PTY read failed: {err}");
                            closed = true;
                        }
                        if event.writable
                            && let Err(err) = self.write()
                        {
                            log::error!("PTY write failed: {err}");
                            closed = true;
                        }
                    }
                    CLIENT_TOKEN => close_requested |= self.serve_clients(event),
                    _ => {}
                }
            }
            if let Some(status) = exited {
                break Stop::Exited(status);
            }
            if closed {
                break Stop::Closed;
            }
            if close_requested {
                break Stop::ClosedByClient;
            }
            self.update_interest();
        };
        match stop {
            Stop::Exited(status) => {
                self.events.emit(SessionEvent::ChildExited(status));
                // The program's last words, written just before it exited (F13).
                let _ = self.read(&mut buf);
                self.term.lock().exit();
                self.events.send_event(TermEvent::Wakeup);
                for client in &mut self.clients {
                    client.queue(&Frame::Exited(status));
                }
            }
            // The clients read the close as a clean exit, so a phone's mirror shows the
            // pane ended instead of attaching again to a session that is gone.
            Stop::ClosedByClient => {
                let status = std::process::ExitStatus::from_raw(0);
                for client in &mut self.clients {
                    client.queue(&Frame::Exited(status));
                }
            }
            Stop::Closed => {}
        }
        self.detach_all(true);
        let _ = self.pty.deregister(&self.poller);
        // Dropping the PTY hangs the session up and hands a live child to the reaper.
    }

    fn timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        let sync = self.parser.sync_timeout().sync_timeout();
        let nudge = self.nudge.map(|(at, _)| at);
        let stall = self
            .clients
            .iter()
            .filter(|client| client.pending() > 0)
            .map(|client| client.progress + CLIENT_STALL)
            .min();
        [sync, nudge, stall]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.saturating_duration_since(now))
    }

    fn timers(&mut self) {
        let now = Instant::now();
        if self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|at| at <= now)
        {
            self.parser.stop_sync(&mut *self.term.lock());
            self.events.send_event(TermEvent::Wakeup);
        }
        if let Some((at, size)) = self.nudge
            && at <= now
        {
            self.nudge = None;
            self.pty.on_resize(size);
        }
    }

    /// Drains the command channel; `false` on shutdown.
    fn commands(&mut self) -> bool {
        loop {
            match self.rx.try_recv() {
                Ok(Command::Input(bytes)) => self.writes.push_back(bytes),
                Ok(Command::Resize(size)) => self.pty.on_resize(size),
                Ok(Command::Palette(palette)) => self.set_palette(palette),
                Ok(Command::Attach { stream, remote }) => {
                    if let Err(err) = self.attach(stream, remote) {
                        log::warn!("attach failed: {err}");
                    }
                }
                Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => return false,
                Err(TryRecvError::Empty) => return true,
            }
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let mut total = 0;
        let mut synced = 0;
        // The PTY is always read: a client that falls behind is dropped
        // (`update_interest`), never waited for.
        while total < MAX_READ {
            let read = match self.pty.master().read(buf) {
                // macOS reports a hung-up slave as EOF; the child's exit follows.
                Ok(0) => break,
                Ok(read) => read,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            };
            let bytes = &buf[..read];
            {
                let mut term = self.term.lock();
                self.parser.advance(&mut *term, bytes);
            }
            if let Some(scanner) = &mut self.notifications {
                for notification in scanner.scan(bytes) {
                    self.events.emit(SessionEvent::Notify(notification));
                }
            }
            synced = self.parser.sync_bytes_count();
            for client in &mut self.clients {
                client.queue_output(bytes);
                // Handed over as it comes, so each client parses alongside this loop
                // instead of getting a whole read's worth at once. A failure is the
                // client's to report on its next event.
                let _ = client.flush();
            }
            total += read;
        }
        self.answer_colors();
        if total > 0 && synced < total {
            self.events.send_event(TermEvent::Wakeup);
        }
        Ok(())
    }

    /// OSC 4/10/11 queries from the parse just done: the program's own overrides first,
    /// then the palette of the app's theme.
    fn answer_colors(&mut self) {
        let queries = self.events.take_color_queries();
        if queries.is_empty() {
            return;
        }
        let term = self.term.lock();
        for query in queries {
            let color = term.colors()[query.index]
                .map_or_else(|| self.palette.slot(query.index), Rgba::from);
            self.writes
                .push_back((query.reply)(color.into()).into_bytes().into());
        }
    }

    fn write(&mut self) -> io::Result<()> {
        while let Some(front) = self.writes.front() {
            if front.is_empty() {
                self.writes.pop_front();
                continue;
            }
            match self.pty.master().write(&front[self.writing..]) {
                Ok(0) => break,
                Ok(written) => {
                    self.writing += written;
                    if self.writing == front.len() {
                        self.writes.pop_front();
                        self.writing = 0;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn update_interest(&mut self) {
        // A client that stopped taking output, or fell more than a megabyte
        // behind, is dropped on its own: the others keep their session.
        let mut i = 0;
        while i < self.clients.len() {
            let client = &self.clients[i];
            let stalled = client.pending() > 0 && client.progress.elapsed() >= CLIENT_STALL;
            let drowned = client.backlog() > CLIENT_HIGH_WATER;
            if stalled || drowned {
                if stalled {
                    log::warn!("client took nothing for {CLIENT_STALL:?}; detaching it");
                } else {
                    log::warn!("client fell past {CLIENT_HIGH_WATER} bytes; detaching it");
                }
                self.drop_client(i, false);
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.clients.len() {
            let result = self.clients[i].watch(&self.poller);
            if let Err(err) = result {
                log::warn!("client watch failed: {err}");
                self.drop_client(i, false);
            } else {
                i += 1;
            }
        }
        let mut interest = Event::readable(READ_WRITE_TOKEN);
        interest.writable = !self.writes.is_empty();
        if (interest.readable, interest.writable)
            != (self.interest.readable, self.interest.writable)
        {
            self.interest = interest;
            if let Err(err) = self.pty.reregister(&self.poller, interest) {
                log::error!("PTY reregister failed: {err}");
            }
        }
    }

    fn attach(&mut self, stream: UnixStream, remote: bool) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        // The state is copied out in bands and encoded after the lock is released
        // (DESIGN.md §14.5), so the parser keeps running alongside.
        let title = self.events.title();
        let (bytes, alt) = state::render(&self.term, title.as_deref());
        let mut client = Client::new(stream, remote);
        // One allocation for the whole state: the ≤64 KiB Output frames would otherwise
        // double the Vec six or seven times on the way to a few megabytes.
        client.out.for_append().reserve(bytes.len() + ATTACH_MARGIN);
        client.queue_output(&bytes);
        // A whole scrollback can be megabytes: what the client starts with is not falling
        // behind, so only the output after it counts toward the high-water mark.
        client.grace = client.pending();
        if remote {
            // A phone can't know the app's theme otherwise; the Kil window sends it.
            client.queue(&Frame::Palette(self.palette.clone()));
        }
        client.register(&self.poller)?;
        self.clients.push(client);
        self.attached.fetch_add(1, Ordering::AcqRel);
        if remote {
            self.remote_state().clients += 1;
        }
        if alt {
            self.nudge_redraw();
        }
        Ok(())
    }

    fn remote_state(&self) -> std::sync::MutexGuard<'_, RemoteState> {
        self.remote.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes a full-screen program redraw, which also sets its scroll region again in both
    /// terminals: alacritty doesn't expose the region, so the state stream can't carry it.
    fn nudge_redraw(&mut self) {
        let size = self.events.size();
        if size.rows < 2 {
            return;
        }
        let shrunk = GridSize {
            rows: size.rows - 1,
            ..size
        };
        self.pty.on_resize(shrunk.into());
        self.nudge = Some((Instant::now() + REDRAW_NUDGE, size.into()));
    }

    /// Reads every client's frames and writes what is queued for each; `true`
    /// if any of them asked to close the session. A client that went away is
    /// dropped on its own.
    fn serve_clients(&mut self, event: Event) -> bool {
        self.fresh.clear();
        self.frames.clear();
        let mut i = 0;
        while i < self.clients.len() {
            let client = &mut self.clients[i];
            let alive = (!event.readable || client.receive(&mut self.fresh))
                && (!event.writable || client.flush().is_ok());
            // Honored even from a client going away: its last frame may be `Close`.
            // Whose input it was matters too: a phone's reads as driving the session.
            self.frames
                .extend(self.fresh.drain(..).map(|frame| (frame, client.remote)));
            if alive {
                i += 1;
            } else {
                self.drop_client(i, false);
            }
        }
        let mut frames = std::mem::take(&mut self.frames);
        let mut close = false;
        for (frame, remote) in frames.drain(..) {
            match frame {
                Frame::Input(bytes) => {
                    if remote {
                        self.remote_state().last_input = Some(Instant::now());
                    }
                    self.writes.push_back(bytes.into());
                }
                Frame::Resize(size) => self.resize(size),
                Frame::Palette(palette) => self.set_palette(palette),
                Frame::Close => close = true,
                other => log::warn!("unexpected frame from client: {other:?}"),
            }
        }
        self.frames = frames;
        close
    }

    fn resize(&mut self, size: GridSize) {
        let size = size.clamped();
        self.events.set_size(size);
        self.term.lock().resize(size);
        self.events.mark_dirty();
        self.nudge = None;
        self.pty.on_resize(size.into());
        // A phone mirrors the grid it was handed on attach; tell it the window's new one.
        self.tell_remotes(&Frame::Resize(size));
    }

    /// Color queries are answered from `palette` from now on, and phones restyle with it.
    fn set_palette(&mut self, palette: Palette) {
        self.tell_remotes(&Frame::Palette(palette.clone()));
        self.palette = palette;
    }

    /// Queues `frame` for every phone. The Kil window sends these, so it never needs them
    /// back; a phone too old to know them skips their kind.
    fn tell_remotes(&mut self, frame: &Frame) {
        for client in self.clients.iter_mut().filter(|client| client.remote) {
            client.queue(frame);
        }
    }

    /// Drops every client, after a last try at sending what is queued for each
    /// if `flush`.
    fn detach_all(&mut self, flush: bool) {
        while !self.clients.is_empty() {
            let last = self.clients.len() - 1;
            self.drop_client(last, flush);
        }
    }

    /// Drops one client, after a last try at sending what is queued for it if
    /// `flush`.
    fn drop_client(&mut self, index: usize, flush: bool) {
        let mut client = self.clients.remove(index);
        self.attached.fetch_sub(1, Ordering::AcqRel);
        if client.remote {
            let mut state = self.remote_state();
            state.clients = state.clients.saturating_sub(1);
        }
        let _ = self.poller.delete(&client.stream);
        if flush {
            let _ = client.stream.set_nonblocking(false);
            let _ = client.stream.set_write_timeout(Some(FLUSH_ON_EXIT));
            let _ = client.flush();
        }
    }
}

/// The connection of an attached client.
struct Client {
    stream: UnixStream,
    inbox: Inbox,
    /// A phone's, relayed by the bridge: its input drives the session.
    remote: bool,
    /// When it last took output, or had none waiting.
    progress: Instant,
    out: Outbox,
    /// Bytes of the state it was attached with that it has yet to take: not a backlog.
    grace: usize,
    registered: bool,
    writable: bool,
}

impl Client {
    fn new(stream: UnixStream, remote: bool) -> Self {
        Self {
            stream,
            inbox: Inbox::default(),
            remote,
            progress: Instant::now(),
            out: Outbox::default(),
            grace: 0,
            registered: false,
            writable: false,
        }
    }

    fn pending(&self) -> usize {
        self.out.pending()
    }

    /// Live output waiting: what is pending beyond the rest of the attach state.
    fn backlog(&self) -> usize {
        self.pending().saturating_sub(self.grace)
    }

    fn queue(&mut self, frame: &Frame) {
        frame.encode(self.output_buffer());
    }

    /// Output starts waiting now, if none was: the stall clock runs from here.
    fn output_buffer(&mut self) -> &mut Vec<u8> {
        if self.pending() == 0 {
            self.progress = Instant::now();
        }
        self.out.for_append()
    }

    fn queue_output(&mut self, bytes: &[u8]) {
        let out = self.output_buffer();
        for chunk in bytes.chunks(OUTPUT_CHUNK) {
            wire::encode_output(out, chunk);
        }
    }

    #[expect(
        unsafe_code,
        reason = "polling requires a source to outlive its registration: the stream lives in \
                  `self`, and `PaneLoop::drop_client` deletes it before dropping it"
    )]
    fn register(&mut self, poller: &Poller) -> io::Result<()> {
        let mut interest = Event::readable(CLIENT_TOKEN);
        interest.writable = true;
        // SAFETY: see the method's `expect`.
        unsafe { poller.add_with_mode(&self.stream, interest, PollMode::Level)? };
        self.registered = true;
        self.writable = true;
        Ok(())
    }

    /// Watches for writability only while something is queued.
    fn watch(&mut self, poller: &Poller) -> io::Result<()> {
        let wants = self.pending() > 0;
        if self.registered && wants != self.writable {
            let mut interest = Event::readable(CLIENT_TOKEN);
            interest.writable = wants;
            poller.modify_with_mode(&self.stream, interest, PollMode::Level)?;
            self.writable = wants;
        }
        Ok(())
    }

    /// Appends the frames that arrived; `false` once the client is gone.
    fn receive(&mut self, frames: &mut Vec<Frame>) -> bool {
        let open = matches!(self.inbox.fill(&mut self.stream), Ok(true));
        loop {
            match self.inbox.next() {
                Ok(Some(frame)) => frames.push(frame),
                Ok(None) => return open,
                Err(err) => {
                    log::warn!("bad frame from client: {err}");
                    return false;
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let pending = self.pending();
        let result = self.out.flush(&mut self.stream);
        let written = pending - self.pending();
        if written > 0 {
            self.grace = self.grace.saturating_sub(written);
            self.progress = Instant::now();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use alacritty_terminal::{grid::Dimensions, index::Column};

    use super::*;
    use crate::{
        events::Role,
        session::{Program, SessionConfig, term_config},
    };

    const SIZE: GridSize = GridSize {
        rows: 24,
        cols: 80,
        cell_width: 8,
        cell_height: 16,
    };

    /// A child printing an OSC 9 (a notification) and then some text, and exiting.
    const OSC_9: &str = "printf '\\033]9;Done\\aOK'; exit 0";

    /// Runs `script` on a PTY through the pane loop, scanning notifications or not; the
    /// terminal and the events the loop emitted come back for reading.
    fn run(
        script: &str,
        notifications: bool,
    ) -> (
        Arc<FairMutex<Term<EventProxy>>>,
        mpsc::Receiver<SessionEvent>,
    ) {
        let channel = Channel::new().expect("poller");
        let mut config = SessionConfig::new(SIZE);
        config.program = Program::Command {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
        };
        let crate::spawn::Spawned { master, child, .. } =
            crate::spawn::spawn(&config).expect("spawn");
        let (tx, rx) = mpsc::channel();
        let events = EventProxy::new(
            Box::new(move |event| {
                let _ = tx.send(event);
            }),
            SIZE,
            Role::Local,
        );
        events.attach(channel.sender());
        let term = Arc::new(FairMutex::new(Term::new(
            term_config(100),
            &SIZE,
            events.clone(),
        )));
        let pty = Pty::new(master, child, events.clone());
        let clients = Arc::new(AtomicUsize::new(0));
        let remote = Arc::new(Mutex::new(RemoteState::default()));
        if notifications {
            spawn(
                channel,
                Arc::clone(&term),
                events,
                pty,
                Palette::default(),
                clients,
                remote,
            )
            .expect("pane loop");
        } else {
            spawn_without_notifications(
                channel,
                Arc::clone(&term),
                events,
                pty,
                Palette::default(),
                clients,
                remote,
            )
            .expect("pane loop");
        }
        (term, rx)
    }

    /// Collects events until the session ends; `true` if a `Notify` came first.
    fn notified(events: &mpsc::Receiver<SessionEvent>) -> bool {
        let mut notified = false;
        loop {
            match events.recv_timeout(Duration::from_secs(10)) {
                Ok(SessionEvent::Notify(_)) => notified = true,
                Ok(SessionEvent::Ended) => return notified,
                Ok(_) => {}
                Err(err) => panic!("the session never ended: {err}"),
            }
        }
    }

    /// Every row of `term`, as text.
    fn text(term: &Term<EventProxy>) -> String {
        let grid = term.grid();
        let mut text = String::new();
        let mut line = grid.topmost_line();
        while line <= grid.bottommost_line() {
            text.extend(
                (0..grid.columns())
                    .map(|col| grid[line][Column(col)].c)
                    .filter(|c| *c != ' '),
            );
            line += 1;
        }
        text
    }

    #[test]
    fn partial_flushes_should_bound_storage_for_a_steady_backlog() {
        let (stream, mut reader) = UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut client = Client::new(stream, false);
        let mut inbox = Inbox::default();
        for byte in 0..16 {
            client.queue_output(&vec![byte; OUTPUT_CHUNK]);
        }
        client.grace = client.pending();
        let mut received = 0_u8;
        while received < 128 {
            let pending = client.pending();
            client.flush().unwrap();
            assert!((1..pending).contains(&client.pending()));
            inbox.fill(&mut reader).unwrap();
            while let Some((kind, bytes)) = inbox.next_raw().unwrap() {
                assert_eq!(kind, wire::OUTPUT);
                assert_eq!(bytes.len(), OUTPUT_CHUNK);
                assert!(bytes.iter().all(|&b| b == received));
                client.queue_output(&vec![received + 16; OUTPUT_CHUNK]);
                received += 1;
            }
        }
        let retained = client.out.for_append().capacity();
        assert!(retained <= 4 << 20, "{retained} bytes retained");
        assert_eq!(client.backlog(), client.pending());
    }

    #[test]
    fn a_session_whose_sink_drops_notifications_should_skip_the_scan() {
        // A server's sink matches only `Ended` (server.rs), so its loop is started without
        // the scan: the OSC 9 goes by and the text still parses. A sink that wants the
        // notifications still gets them.
        let (term, events) = run(OSC_9, false);
        assert!(!notified(&events));
        assert!(text(&term.lock()).contains("OK"));

        let (_term, events) = run(OSC_9, true);
        assert!(notified(&events));
    }
}
