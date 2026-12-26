//! A terminal session: one PTY, one child, one VT state (DESIGN.md §3).

use std::{
    borrow::Cow,
    ffi::OsString,
    io,
    mem::size_of,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use alacritty_terminal::{
    event::{EventListener, WindowSize},
    grid::{Dimensions, Row, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{Config as TermConfig, Osc52, Term, TermMode, cell::Cell},
    vte::ansi::CursorStyle,
};

use crate::{
    error::SpawnError,
    events::{EventProxy, Role, SessionEvent},
    pane_loop::{self, Channel, Command, LoopSender},
    proc_info::{self, ForegroundProcess, Job, Pid, ProcIdentity, TtyId},
    pty::Pty,
    remote::Remote,
    snapshot::{Frame, Palette},
    spawn::{self, Spawned},
    transcript::{self, Transcript},
    wire::{self, Identity},
};

/// Grid size in cells plus one cell's pixel size (reported to programs via `TIOCSWINSZ`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    /// Visible rows; at least 1.
    pub rows: u16,
    /// Columns; at least 1.
    pub cols: u16,
    /// Cell width in pixels.
    pub cell_width: u16,
    /// Cell height in pixels.
    pub cell_height: u16,
}

impl GridSize {
    pub(crate) fn clamped(self) -> Self {
        Self {
            rows: self.rows.max(1),
            cols: self.cols.max(1),
            ..self
        }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn columns(&self) -> usize {
        usize::from(self.cols)
    }
}

impl From<GridSize> for WindowSize {
    fn from(size: GridSize) -> Self {
        Self {
            num_lines: size.rows,
            num_cols: size.cols,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
        }
    }
}

/// What a session runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Program {
    /// The user's login shell (`$SHELL`, else the password database, else `/bin/zsh`).
    #[default]
    LoginShell,
    /// A specific program.
    Command {
        /// Absolute path of the executable.
        program: PathBuf,
        /// Arguments after `argv[0]`.
        args: Vec<OsString>,
    },
}

/// How to start a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    /// What to run.
    pub program: Program,
    /// Working directory; falls back to `$HOME` if missing.
    pub cwd: Option<PathBuf>,
    /// Initial grid size.
    pub size: GridSize,
    /// Scrollback limit; each line costs `cols × 24` bytes (DESIGN.md §5).
    pub scrollback_lines: usize,
    /// Extra environment, applied last.
    pub env: Vec<(OsString, OsString)>,
    /// Painted into the terminal before the program starts, e.g. a [`Transcript`] of an
    /// earlier launch.
    pub replay: Vec<u8>,
    /// Colors reported to programs that ask (OSC 4/10/11), e.g. to tell a light theme.
    pub palette: Palette,
}

impl SessionConfig {
    /// The user's login shell in `$HOME` with 10,000 lines of scrollback.
    #[must_use]
    pub fn new(size: GridSize) -> Self {
        Self {
            program: Program::LoginShell,
            cwd: None,
            size,
            scrollback_lines: 10_000,
            env: Vec::new(),
            replay: Vec::new(),
            palette: Palette::default(),
        }
    }
}

/// Terminal modes that change how input must be encoded. `Default` is a fresh terminal's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputMode(TermMode);

impl InputMode {
    /// DECCKM: arrows send `ESC O x` instead of `ESC [ x`.
    #[must_use]
    pub fn app_cursor(self) -> bool {
        self.0.contains(TermMode::APP_CURSOR)
    }

    /// DECKPAM: keypad sends application sequences.
    #[must_use]
    pub fn app_keypad(self) -> bool {
        self.0.contains(TermMode::APP_KEYPAD)
    }

    /// Pastes must be wrapped in `ESC [200~` … `ESC [201~`.
    #[must_use]
    pub fn bracketed_paste(self) -> bool {
        self.0.contains(TermMode::BRACKETED_PASTE)
    }

    /// The alternate screen is active (full-screen programs).
    #[must_use]
    pub fn alt_screen(self) -> bool {
        self.0.contains(TermMode::ALT_SCREEN)
    }

    /// In the alternate screen, the wheel should send arrow keys.
    #[must_use]
    pub fn alternate_scroll(self) -> bool {
        self.0.contains(TermMode::ALTERNATE_SCROLL)
    }

    /// The program wants mouse events.
    #[must_use]
    pub fn mouse_reporting(self) -> bool {
        self.0.intersects(TermMode::MOUSE_MODE)
    }

    /// The program wants button press, drag and release reports (modes 1002/1003).
    #[must_use]
    pub fn mouse_drag(self) -> bool {
        self.0
            .intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
    }

    /// Mouse reports use SGR encoding (`CSI < … M`, mode 1006).
    #[must_use]
    pub fn sgr_mouse(self) -> bool {
        self.0.contains(TermMode::SGR_MOUSE)
    }

    /// Mouse report coordinates are UTF-8 encoded (mode 1005).
    #[must_use]
    pub fn utf8_mouse(self) -> bool {
        self.0.contains(TermMode::UTF8_MOUSE)
    }
}

/// How a mouse selection grows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    /// Cell by cell (drag).
    Cells,
    /// Whole words (double-click).
    Words,
    /// Whole lines (triple-click).
    Lines,
}

/// A cell in the viewport, plus which half of it the pointer is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewportCell {
    /// Viewport row.
    pub row: usize,
    /// Column.
    pub col: usize,
    /// Pointer is over the right half of the cell.
    pub right_half: bool,
}

/// How long after a phone's last keystroke its session still reads as controlled
/// (DESIGN.md §14.4): then it falls back to watched, until the phone detaches.
/// Hardcoded: presence is a hint, not a setting.
pub(crate) const REMOTE_INPUT_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// A phone's presence on a session, kept by the pane loop for the server's `Controlling`
/// reply: how many remote clients hold it, and when one last typed.
#[derive(Debug, Default)]
pub(crate) struct RemoteState {
    pub(crate) clients: usize,
    pub(crate) last_input: Option<Instant>,
}

/// Whether the phone is driving the session now: one is attached, and typed within
/// [`REMOTE_INPUT_WINDOW`]. Pure, so the decay is unit-tested without waiting it out.
fn is_remote_active(clients: usize, last_input: Option<Instant>, now: Instant) -> bool {
    clients > 0
        && last_input.is_some_and(|at| now.saturating_duration_since(at) < REMOTE_INPUT_WINDOW)
}

/// Memory a session holds: its grid, and the program running in it (DESIGN.md §5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryUsage {
    /// Lines of scrollback currently stored: the primary screen's, still counted while a
    /// full-screen program parks it off the active grid.
    pub history_lines: usize,
    /// Grid width.
    pub columns: usize,
    /// Bytes of cell storage: `2 × (history + visible) × columns × size_of::<Cell>()` —
    /// the server's Term and the app's mirror each hold a grid (DESIGN.md §14.4).
    pub grid_bytes: usize,
    /// Resident memory of the session's program and everything it started.
    pub process_bytes: u64,
}

/// The cheap half of [`Session::memory`] taken, and the slow half waiting: walking the process
/// tree asks the kernel about every process below the shell, so [`Self::read`] can run on any
/// thread while the caller goes on.
#[derive(Clone, Copy, Debug)]
pub struct MemoryProbe {
    grid_bytes: usize,
    shell: Option<ProcIdentity>,
}

impl MemoryProbe {
    /// The session's total cost in bytes: its grid, and the program with all it started.
    #[must_use]
    pub fn read(self) -> u64 {
        u64::try_from(self.grid_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(self.shell.map_or(0, proc_info::subtree_rss))
    }
}

/// A running terminal: a child on a PTY, parsed by alacritty's VT state machine.
///
/// The PTY is either in this process ([`Session::spawn`]) or in the session server
/// ([`crate::Client`]), with a mirror of its terminal here (DESIGN.md §14.4). Either way the
/// terminal is read the same.
///
/// Dropping a local session closes it without blocking: its thread hangs up the child and
/// the reaper finishes it (DESIGN.md §4.5). Dropping a remote one only detaches from it: the
/// program keeps running in the server. [`Session::close`] ends either.
///
/// Cheap to clone: the terminal and the feed are shared handles.
#[derive(Clone)]
pub struct Session {
    term: Arc<FairMutex<Term<EventProxy>>>,
    link: Link,
    events: EventProxy,
    pid: Pid,
    shell: Option<ProcIdentity>,
    tty: TtyId,
    /// Attached clients, kept by the pane loop; a mirror of a session elsewhere reads 0.
    clients: Arc<AtomicUsize>,
    /// The phone's presence, kept by the pane loop; a mirror reads none.
    remote: Arc<Mutex<RemoteState>>,
}

#[derive(Clone)]
enum Link {
    Local(LoopSender),
    Remote(Remote),
}

pub(crate) fn term_config(scrollback_lines: usize) -> TermConfig {
    TermConfig {
        scrolling_history: scrollback_lines,
        osc52: Osc52::OnlyCopy,
        kitty_keyboard: false,
        // Kil blinks by default; the cursor_blink setting gates the timer, and programs
        // override per cursor via DECSCUSR.
        default_cursor_style: CursorStyle {
            blinking: true,
            ..CursorStyle::default()
        },
        ..TermConfig::default()
    }
}

/// How [`Session::start`] brings a session's I/O thread up: [`pane_loop::spawn`] scans
/// the output for OSC 9/777 notifications, [`pane_loop::spawn_without_notifications`]
/// skips the scan for a sink that drops them.
type StartLoop = fn(
    Channel,
    Arc<FairMutex<Term<EventProxy>>>,
    EventProxy,
    Pty,
    Palette,
    Arc<AtomicUsize>,
    Arc<Mutex<RemoteState>>,
) -> io::Result<()>;

impl Session {
    /// Starts `config.program` on a new PTY. `sink` receives events on the PTY thread,
    /// and the output is scanned for OSC 9/777 notifications beside the parser.
    ///
    /// # Errors
    /// When the PTY, the child or the event loop cannot be created.
    pub fn spawn(
        config: &SessionConfig,
        sink: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> Result<Self, SpawnError> {
        Self::start(config, sink, pane_loop::spawn)
    }

    /// Starts `config.program` for the session server: like [`Self::spawn`], but the
    /// output is not scanned for notifications. The server's sink drops every
    /// [`SessionEvent::Notify`] (it matches only `Ended`), and the app's mirror feed
    /// scans what it is sent (DESIGN.md §14.4).
    ///
    /// # Errors
    /// When the PTY, the child or the event loop cannot be created.
    pub(crate) fn spawn_served(
        config: &SessionConfig,
        sink: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> Result<Self, SpawnError> {
        Self::start(config, sink, pane_loop::spawn_without_notifications)
    }

    fn start(
        config: &SessionConfig,
        sink: impl Fn(SessionEvent) + Send + Sync + 'static,
        start_loop: StartLoop,
    ) -> Result<Self, SpawnError> {
        let size = config.size.clamped();
        let channel = Channel::new().map_err(SpawnError::EventLoop)?;
        let Spawned { master, child, tty } = spawn::spawn(config)?;
        let pid = child.pid();
        let shell = ProcIdentity::capture(pid);
        let events = EventProxy::new(Box::new(sink), size, Role::Local);
        events.attach(channel.sender());
        let term = Arc::new(FairMutex::new(Term::new(
            term_config(config.scrollback_lines),
            &size,
            events.clone(),
        )));
        // Under the new term's own lock, before the PTY thread starts, so the program's
        // first output lands after the replay and nothing contends for the lock yet. On
        // the server this runs outside the registry lock (server.rs), where a restore's
        // parse must never hold up another pane's spawn.
        transcript::replay(&mut *term.lock(), &config.replay);
        let pty = Pty::new(master, child, events.clone());
        let io = channel.sender();
        let clients = Arc::new(AtomicUsize::new(0));
        let remote = Arc::new(Mutex::new(RemoteState::default()));
        // Detached on purpose: the thread ends on Shutdown or child exit and drops the PTY
        // itself, so nothing ever joins (and blocks on) it.
        start_loop(
            channel,
            Arc::clone(&term),
            events.clone(),
            pty,
            config.palette.clone(),
            Arc::clone(&clients),
            Arc::clone(&remote),
        )
        .map_err(SpawnError::EventLoop)?;
        Ok(Self {
            term,
            link: Link::Local(io),
            events,
            pid,
            shell,
            tty,
            clients,
            remote,
        })
    }

    /// A mirror of a session in the server: `remote` feeds `term` from the connection.
    pub(crate) fn mirror(
        identity: Identity,
        term: Arc<FairMutex<Term<EventProxy>>>,
        events: EventProxy,
        remote: Remote,
    ) -> Option<Self> {
        let pid = Pid::new(identity.pid)?;
        Some(Self {
            term,
            link: Link::Remote(remote),
            events,
            pid,
            shell: Some(ProcIdentity::from_parts(
                pid,
                identity.start_sec,
                identity.start_usec,
            )),
            tty: TtyId(identity.tty),
            clients: Arc::new(AtomicUsize::new(0)),
            remote: Arc::new(Mutex::new(RemoteState::default())),
        })
    }

    /// Colors reported to programs that ask from now on, e.g. after the theme changed. A
    /// server older than protocol 2 keeps the palette the session started with.
    pub fn set_palette(&self, palette: &Palette) {
        match &self.link {
            Link::Local(io) => io.send(Command::Palette(palette.clone())),
            Link::Remote(remote) => remote.send_palette(palette),
        }
    }

    /// Ends the session: hangs the program up, wherever it runs.
    pub fn close(self) {
        if let Link::Remote(remote) = &self.link {
            remote.send(wire::Frame::Close);
        }
    }

    /// Where the session's process is, for a client attaching to it.
    pub(crate) fn identity(&self) -> Identity {
        let (sec, usec) = self.shell.map_or((0, 0), ProcIdentity::start_parts);
        Identity {
            pid: self.pid.get(),
            start_sec: sec,
            start_usec: usec,
            tty: self.tty.0,
            size: self.events.size(),
        }
    }

    /// Gives `stream` this session: its whole state, then its output (DESIGN.md §14.5).
    /// `remote` marks the connection a phone's, so its input reads as driving.
    pub(crate) fn attach(&self, stream: UnixStream, remote: bool) {
        if let Link::Local(io) = &self.link {
            io.send(Command::Attach { stream, remote });
        }
    }

    /// How many clients hold this session now (server side).
    pub(crate) fn attached_clients(&self) -> usize {
        self.clients.load(Ordering::Acquire)
    }

    /// Whether a phone attached to this session typed within [`REMOTE_INPUT_WINDOW`]
    /// (server side): it is driving, not just watching.
    pub(crate) fn remote_active(&self) -> bool {
        let state = self.remote.lock().unwrap_or_else(PoisonError::into_inner);
        is_remote_active(state.clients, state.last_input, Instant::now())
    }

    /// PID of the child (the shell).
    #[must_use]
    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// Sends input bytes to the program.
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if bytes.is_empty() {
            return;
        }
        match &self.link {
            Link::Local(io) => io.input(bytes),
            Link::Remote(remote) => {
                let bytes = bytes.into_owned();
                // A paste over the frame limit would trip it and hang the connection up,
                // losing the paste: an oversized Input goes as several frames, which the
                // server appends in order (DESIGN.md §14.4). The common case — a keystroke
                // — moves as one frame without a copy.
                if bytes.len() <= wire::OUTPUT_CHUNK {
                    remote.send(wire::Frame::Input(bytes));
                } else {
                    for chunk in bytes.chunks(wire::OUTPUT_CHUNK) {
                        remote.send(wire::Frame::Input(chunk.to_vec()));
                    }
                }
            }
        }
    }

    /// Resizes the grid and the PTY; the program receives one `SIGWINCH`.
    pub fn resize(&self, size: GridSize) {
        let size = size.clamped();
        self.events.set_size(size);
        self.term.lock().resize(size);
        self.events.mark_dirty();
        match &self.link {
            Link::Local(io) => io.send(Command::Resize(size.into())),
            Link::Remote(remote) => remote.send(wire::Frame::Resize(size)),
        }
    }

    /// Whether the viewport changed since the last snapshot: new output, or a resize, scroll
    /// or selection made through this session. A clean session's last snapshot is current.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.events.is_dirty()
    }

    /// The last title the program set, with this session's pending title event taken: the
    /// pane reads the value through this when the (coalesced) `Title` event arrives, so a
    /// program that retitles in a loop costs one event (DESIGN.md §6.4).
    #[must_use]
    pub fn take_title(&self) -> Option<String> {
        self.events.take_title()
    }

    /// The last title the program set, for a roster naming panes nobody is drawing
    /// (server side).
    pub(crate) fn title(&self) -> Option<String> {
        self.events.title()
    }

    /// Where the pane is working: the probed process's directory, else the shell's own
    /// (server side, best-effort). The probe is taken by the caller because a roster row
    /// needs [`Self::is_busy`]'s fact from the same one, and each probe walks the kernel
    /// (DESIGN.md §5.2).
    pub(crate) fn cwd_from(&self, foreground: Option<ForegroundProcess>) -> Option<PathBuf> {
        foreground
            .and_then(|process| process.cwd)
            .or_else(|| self.shell_cwd())
    }

    /// Clears [`Self::is_dirty`] without a snapshot and returns what it was.
    ///
    /// For a session nobody is drawing (a background tab): a dirty session sends no further
    /// [`SessionEvent::Wakeup`], so without this its later output would go unnoticed.
    #[must_use]
    pub fn take_dirty(&self) -> bool {
        self.events.take_dirty()
    }

    /// Copies the viewport into `frame`, reusing its allocation.
    pub fn snapshot_into(&self, frame: &mut Frame, palette: &Palette) {
        // Clear first: output racing with the copy sets it again and sends a new Wakeup.
        self.events.clear_dirty();
        frame.fill(&self.term.lock(), palette);
    }

    /// Input encoding modes currently set by the program.
    #[must_use]
    pub fn input_mode(&self) -> InputMode {
        InputMode(*self.term.lock().mode())
    }

    /// Whether the program wants a blinking cursor (DECSCUSR odd, `?12h`): one short
    /// terminal lock, so a blink-state change flips the view's one bit instead of
    /// snapshotting the whole viewport for it.
    #[must_use]
    pub fn cursor_blinking(&self) -> bool {
        self.term.lock().cursor_style().blinking
    }

    /// Reads input encoding and prepares the view for a keystroke under one terminal lock.
    /// A live, unselected viewport takes the fast path without dirtying a fresh snapshot.
    #[must_use]
    pub fn pre_key(&self) -> InputMode {
        let (mode, changed) = prepare_for_key(&mut self.term.lock());
        if changed {
            self.events.mark_dirty();
        }
        mode
    }

    /// Reads input encoding and moves the view for a wheel notch under one terminal lock:
    /// the notch scrolls the viewport unless the program scrolls itself (mouse reporting,
    /// or the alternate screen with alternate scroll), in which case the caller reports it
    /// and nothing moves here.
    #[must_use]
    pub fn pre_wheel(&self, lines: i32) -> InputMode {
        let (mode, changed) = prepare_for_wheel(&mut self.term.lock(), lines);
        if changed {
            self.events.mark_dirty();
        }
        mode
    }

    /// Scrolls the viewport by `lines` (positive = back in history).
    pub fn scroll(&self, lines: i32) {
        self.term.lock().scroll_display(Scroll::Delta(lines));
        self.events.mark_dirty();
    }

    /// Returns the viewport to the live screen.
    pub fn scroll_to_bottom(&self) {
        let mut term = self.term.lock();
        if term.grid().display_offset() != 0 {
            term.scroll_display(Scroll::Bottom);
            self.events.mark_dirty();
        }
    }

    /// Drops all scrollback. The allocator keeps the pages for reuse (DESIGN.md §5.1).
    pub fn clear_history(&self) {
        self.term.lock().grid_mut().clear_history();
        self.events.mark_dirty();
    }

    /// Starts a selection at `cell`, replacing any previous one.
    pub fn start_selection(&self, kind: SelectionKind, cell: ViewportCell) {
        let ty = match kind {
            SelectionKind::Cells => SelectionType::Simple,
            SelectionKind::Words => SelectionType::Semantic,
            SelectionKind::Lines => SelectionType::Lines,
        };
        let mut term = self.term.lock();
        let (point, side) = grid_point(&term, cell);
        term.selection = Some(Selection::new(ty, point, side));
        self.events.mark_dirty();
    }

    /// Extends the current selection to `cell`.
    pub fn update_selection(&self, cell: ViewportCell) {
        let mut term = self.term.lock();
        let (point, side) = grid_point(&term, cell);
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side);
        }
        self.events.mark_dirty();
    }

    /// Removes the selection.
    pub fn clear_selection(&self) {
        let mut term = self.term.lock();
        if term.selection.take().is_some() {
            self.events.mark_dirty();
        }
    }

    /// The OSC 8 hyperlink at `cell`, if the program put one there.
    #[must_use]
    pub fn hyperlink_at(&self, cell: ViewportCell) -> Option<String> {
        let term = self.term.lock();
        let (point, _) = grid_point(&term, cell);
        term.grid()[point.line][point.column]
            .hyperlink()
            .map(|link| link.uri().to_owned())
    }

    /// Selected text, if any.
    #[must_use]
    pub fn selection_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    /// Memory this session holds: its grids, and the program running in it.
    #[must_use]
    pub fn memory(&self) -> MemoryUsage {
        // Before the lock: the process tree is walked in the kernel, not in the terminal.
        let process_bytes = self.process_memory();
        let mut term = self.term.lock();
        let history = history_lines(&mut term);
        let columns = term.columns();
        MemoryUsage {
            history_lines: history,
            columns,
            grid_bytes: grid_bytes(history, columns, term.screen_lines()),
            process_bytes,
        }
    }

    /// What [`Self::memory`] reads, with the process tree left to [`MemoryProbe::read`].
    #[must_use]
    pub fn memory_probe(&self) -> MemoryProbe {
        let mut term = self.term.lock();
        let history = history_lines(&mut term);
        MemoryProbe {
            grid_bytes: grid_bytes(history, term.columns(), term.screen_lines()),
            shell: self.shell,
        }
    }

    /// Resident memory of the session's program and everything it started, in bytes.
    ///
    /// This is what a program in the pane costs the machine: an agent with its own
    /// subprocesses dwarfs the terminal's own grid (DESIGN.md §5.2).
    #[must_use]
    pub fn process_memory(&self) -> u64 {
        self.shell.map_or(0, proc_info::subtree_rss)
    }

    /// The process in the foreground of this terminal, verified against PID reuse.
    #[must_use]
    pub fn foreground(&self) -> Option<ForegroundProcess> {
        proc_info::foreground(self.shell?, self.tty)
    }

    /// The terminal's content, to save for a later launch.
    #[must_use]
    pub fn transcript(&self) -> Transcript {
        Transcript::new(Arc::clone(&self.term))
    }

    /// Working directory of the shell itself, even while its job runs elsewhere.
    #[must_use]
    pub fn shell_cwd(&self) -> Option<PathBuf> {
        proc_info::shell_cwd(self.shell?)
    }

    /// The foreground job, verified like [`Self::foreground`]. `None` while the shell is idle.
    #[must_use]
    pub fn job(&self) -> Option<Job> {
        proc_info::job(self.shell?, self.tty)
    }

    /// Whether a job other than the shell is in the foreground (closing should confirm).
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.foreground().is_some_and(|process| !process.is_shell)
    }
}

fn prepare_for_key<T: EventListener>(term: &mut Term<T>) -> (InputMode, bool) {
    let mode = InputMode(*term.mode());
    let scrolled = term.grid().display_offset() != 0;
    if scrolled {
        term.scroll_display(Scroll::Bottom);
    }
    let selected = term.selection.take().is_some();
    (mode, scrolled || selected)
}

fn prepare_for_wheel<T: EventListener>(term: &mut Term<T>, lines: i32) -> (InputMode, bool) {
    let mode = InputMode(*term.mode());
    if mode.mouse_reporting() || (mode.alt_screen() && mode.alternate_scroll()) {
        return (mode, false);
    }
    term.scroll_display(Scroll::Delta(lines));
    (mode, true)
}

fn line_at(line: usize) -> Line {
    Line(i32::try_from(line).unwrap_or(i32::MAX))
}

/// The scrollback the terminal holds, in lines: the active grid's history, or — while a
/// full-screen program shows the alternate screen — the parked primary grid's, which
/// alacritty exposes only through the active one. The screens are swapped for the read and
/// put back exactly, the way the state stream copies the parked grid (DESIGN.md §14.5), so
/// the ledger counts what the pane holds instead of a parked screen's 0 (DESIGN.md §5.2).
fn history_lines<T: EventListener>(term: &mut Term<T>) -> usize {
    let active = term.history_size();
    if !term.mode().contains(TermMode::ALT_SCREEN) {
        return active;
    }
    // Entering the alternate screen resets it, so its rows, cursor and saved cursor are
    // copied out first and put back after the second swap. The selection goes with them:
    // every swap drops it.
    let rows: Vec<Row<Cell>> = (0..term.screen_lines())
        .map(|line| term.grid()[line_at(line)].clone())
        .collect();
    let cursor = term.grid().cursor.clone();
    let saved = term.grid().saved_cursor.clone();
    let selection = term.selection.take();
    term.swap_alt();
    let parked = term.history_size();
    term.swap_alt();
    {
        let grid = term.grid_mut();
        for (line, row) in rows.into_iter().enumerate() {
            grid[line_at(line)] = row;
        }
        grid.cursor = cursor;
        grid.saved_cursor = saved;
    }
    term.selection = selection;
    // Whichever grid holds the scrollback now: the parked one while the alternate screen
    // hides it.
    active.max(parked)
}

/// Bytes of cell storage for one session's grids: the server's Term and the app's mirror
/// each store the scrollback and the screen (DESIGN.md §14.4), so the cost counts twice.
fn grid_bytes(history: usize, columns: usize, rows: usize) -> usize {
    2 * (history + rows) * columns * size_of::<Cell>()
}

fn grid_point(term: &Term<EventProxy>, cell: ViewportCell) -> (Point, Side) {
    let row = cell.row.min(term.screen_lines().saturating_sub(1));
    let line = i32::try_from(row).unwrap_or(i32::MAX)
        - i32::try_from(term.grid().display_offset()).unwrap_or(i32::MAX);
    let col = cell.col.min(term.columns().saturating_sub(1));
    let side = if cell.right_half {
        Side::Right
    } else {
        Side::Left
    };
    (Point::new(Line(line), Column(col)), side)
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Link::Local(io) = &self.link {
            io.send(Command::Shutdown);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alacritty_terminal::event::VoidListener;

    use super::*;
    use crate::transcript::replay;

    const SIZE: GridSize = GridSize {
        rows: 2,
        cols: 10,
        cell_width: 8,
        cell_height: 16,
    };

    #[test]
    fn pre_key_should_leave_a_live_unselected_view_unchanged() {
        let mut term = Term::new(term_config(100), &SIZE, VoidListener);
        let (mode, changed) = prepare_for_key(&mut term);
        assert_eq!(mode, InputMode::default());
        assert!(!changed, "the fast path must not request another snapshot");
        assert_eq!(term.grid().display_offset(), 0);
        assert!(term.selection.is_none());
    }

    #[test]
    fn pre_key_should_scroll_and_clear_selection_as_one_mutation() {
        let mut term = Term::new(term_config(100), &SIZE, VoidListener);
        replay(&mut term, b"one\r\ntwo\r\nthree\r\nfour");
        term.scroll_display(Scroll::Delta(1));
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        ));

        let (_, changed) = prepare_for_key(&mut term);
        assert!(changed);
        assert_eq!(term.grid().display_offset(), 0);
        assert!(term.selection.is_none());

        let (_, changed_again) = prepare_for_key(&mut term);
        assert!(!changed_again, "a second key takes the clean fast path");
    }

    #[test]
    fn history_lines_should_count_the_parked_grid_and_leave_the_screen_alone() {
        let mut term = Term::new(term_config(100), &SIZE, VoidListener);
        replay(&mut term, b"one\r\ntwo\r\nthree\r\nfour");
        let parked = term.history_size();
        assert!(parked > 0, "the two-row screen parks the first lines");
        replay(&mut term, b"\x1b[?1049h\x1b[HXY");
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        ));
        assert_eq!(history_lines(&mut term), parked);
        assert_eq!(history_lines(&mut term), parked);
        // The read leaves the alternate screen, its cells and the selection as they were.
        assert!(term.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(term.grid()[Line(0)][Column(0)].c, 'X');
        assert_eq!(term.grid()[Line(0)][Column(1)].c, 'Y');
        assert!(term.selection.is_some());
        replay(&mut term, b"\x1b[?1049l");
        assert_eq!(history_lines(&mut term), parked);
    }

    #[test]
    fn remote_presence_needs_an_attached_phone_and_a_recent_keystroke() {
        let now = Instant::now();
        // Attached but idle: watching, not driving.
        assert!(!is_remote_active(1, None, now));
        // Detached right after typing: nothing to show.
        assert!(!is_remote_active(
            0,
            now.checked_sub(Duration::from_secs(1)),
            now
        ));
        // Typed just now: driving.
        assert!(is_remote_active(
            1,
            now.checked_sub(Duration::from_secs(1)),
            now
        ));
        // Quiet past the window: back to watching.
        assert!(!is_remote_active(
            1,
            now.checked_sub(REMOTE_INPUT_WINDOW),
            now
        ));
    }
}
