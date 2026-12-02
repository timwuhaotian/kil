//! A terminal pane: one session, its input, its screen (DESIGN.md §6, §8).

use std::{
    borrow::Cow,
    cell::RefCell,
    ops::Range,
    path::PathBuf,
    process::ExitStatus,
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{StreamExt, channel::mpsc};
use gpui::{
    App, AsyncApp, BackgroundExecutor, Bounds, ClipboardItem, Context, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, InputHandler, KeyDownEvent, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollDelta, ScrollWheelEvent,
    SharedString, Size, Task, UTF16Selection, WeakEntity, Window, actions, div, point, prelude::*,
};
use kil_term::{
    Client, Frame, GridSize, Palette, SelectionKind, Session, SessionConfig, SessionEvent,
    Transcript, ViewportCell,
};

#[cfg(test)]
use crate::agents::Agent;
use crate::{
    keys, links,
    restore::{self, SavedPane},
    settings::{Settings, abbreviate_home},
    terminal_element::{TerminalCursor, TerminalElement, cells},
    theme::Theme,
};

actions!(terminal, [Copy, Paste, ClearScrollback]);

pub const BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// Process info (title, cwd, busy) refreshes at most this often, trailing the last output.
const INFO_DEBOUNCE: Duration = Duration::from_millis(250);
/// A pane nobody draws probes its info at 1 Hz instead ([`TerminalPane::schedule_info_refresh`],
/// DESIGN.md §5.2): the foreground walks the kernel.
const INFO_SLOW: Duration = Duration::from_millis(1000);
/// A restored job is typed this long after its shell started, if the shell's line editor
/// never announced itself (see [`TerminalPane::rerun`]).
const RERUN_FALLBACK: Duration = Duration::from_secs(3);
/// Live divider drags reflow scrollback at display-independent intervals, not once per frame.
const RESIZE_INTERVAL: Duration = Duration::from_millis(33);

/// What a pane tells its tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneEvent {
    /// [`TerminalPane::info`] or [`TerminalPane::ended_badly`] changed.
    InfoChanged,
    /// A foreground job ended; the shell is back in the foreground.
    JobFinished,
    /// The user clicked into the pane.
    Focused,
    /// The program posted a notification (OSC 9 or 777).
    Notified(kil_term::Notification),
    /// The pane should be removed (clean exit, or the user dismissed the exit banner).
    Closed,
    /// The screen changed since it was last taken for saving ([`TerminalPane::take_screen`]).
    Output,
}

/// How a pane starts: fresh, back on a session the server kept running (DESIGN.md §14), or
/// reopened from what an earlier launch saved (§4.9).
#[derive(Default)]
pub struct Launch {
    /// Names the pane's session in the server and its saved screen; kept across launches.
    pub id: String,
    /// The server still runs the session: show it instead of starting one. If it ended in
    /// the meantime, the pane starts afresh from the fields below.
    pub attach: bool,
    pub cwd: Option<PathBuf>,
    /// A job to type into the shell once it is ready.
    pub rerun: Option<String>,
    /// The saved screen, painted before the shell starts.
    pub replay: Vec<u8>,
    /// A store whose saved screen for [`Self::id`] is read when the pane spawns, in place of
    /// [`Self::replay`]: `Workspace::restore` must not read every pane's `.ansi` on the UI
    /// thread (DESIGN.md §4.9).
    pub screen: Option<restore::Store>,
}

/// What the sidebar shows for a pane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneInfo {
    pub title: SharedString,
    pub cwd: SharedString,
    /// A job other than the shell is in the foreground.
    pub busy: bool,
    /// Name of that job, for close confirmations.
    pub job: Option<SharedString>,
}

enum Status {
    Starting,
    Running,
    /// Ended with a non-zero status, a signal, or unknown; shown in a banner.
    Exited(Option<ExitStatus>),
    Failed(SharedString),
    /// Closed by the user; shown without a banner while it animates out.
    Closing,
}

/// Where the grid was last laid out, for mouse hit-testing and IME placement.
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    pub origin: Point<Pixels>,
    pub cell: Size<Pixels>,
}

#[derive(Default)]
struct ResizeThrottle {
    last: Option<Instant>,
    pending: Option<GridSize>,
    scheduled: bool,
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum ResizeAction {
    Apply,
    Defer(Duration),
    Coalesced,
}

impl ResizeThrottle {
    fn request(&mut self, size: GridSize, now: Instant) -> ResizeAction {
        let elapsed = self
            .last
            .map_or(RESIZE_INTERVAL, |last| now.saturating_duration_since(last));
        if elapsed >= RESIZE_INTERVAL {
            self.last = Some(now);
            self.pending = None;
            return ResizeAction::Apply;
        }
        self.pending = Some(size);
        if self.scheduled {
            ResizeAction::Coalesced
        } else {
            self.scheduled = true;
            ResizeAction::Defer(RESIZE_INTERVAL.saturating_sub(elapsed))
        }
    }

    fn applied(&mut self, now: Instant) {
        self.last = Some(now);
        self.pending = None;
    }

    fn flush(&mut self, now: Instant) -> Option<GridSize> {
        self.scheduled = false;
        let size = self.pending.take()?;
        self.last = Some(now);
        Some(size)
    }
}

/// Each row's shape-run text as last laid out, so an unchanged run hands `shape_line` the same
/// `SharedString` — a refcount bump — instead of rebuilding its text every frame (DESIGN.md
/// §5.3).
#[derive(Default)]
pub(crate) struct RowTexts {
    rows: Vec<Vec<RowText>>,
    #[cfg(test)]
    rebuilds: usize,
}

struct RowText {
    text: String,
    shared: SharedString,
}

impl RowTexts {
    /// The shared copy of `text`, for run `run` of `row`. GPUI keys its line-layout cache on
    /// the text, so an unchanged run re-shapes from the returned `Arc` without copying it;
    /// only a run whose text changed is rebuilt here.
    #[must_use]
    pub(crate) fn share(&mut self, row: usize, run: usize, text: &str) -> SharedString {
        if self.rows.len() <= row {
            self.rows.resize_with(row + 1, Vec::new);
        }
        let runs = &mut self.rows[row];
        if runs.len() <= run {
            runs.resize_with(run + 1, || RowText {
                text: String::new(),
                shared: SharedString::default(),
            });
        }
        let cached = &mut runs[run];
        if cached.text == text {
            return cached.shared.clone();
        }
        cached.text.clear();
        cached.text.push_str(text);
        cached.shared = SharedString::new(text);
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        cached.shared.clone()
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent view flags (cursor, drag, layout freeze, frame staleness), not states"
)]
pub struct TerminalPane {
    focus_handle: FocusHandle,
    session: Option<Session>,
    status: Status,
    exit_status: Option<ExitStatus>,
    title: Option<SharedString>,
    pub(crate) frame: Frame,
    /// Each row's shape-run text as last laid out, so unchanged rows re-shape from a shared
    /// copy instead of rebuilding their text (DESIGN.md §5.3).
    pub(crate) row_texts: RowTexts,
    /// `frame` is behind the session even though the session reads clean (see
    /// [`Self::refresh_info`]).
    stale: bool,
    grid: Option<GridSize>,
    resize: ResizeThrottle,
    resize_tx: mpsc::UnboundedSender<()>,
    background: BackgroundExecutor,
    pub(crate) geometry: Option<Geometry>,
    pub(crate) marked_text: Option<String>,
    /// Drawn over the pane as a view of its own; see [`TerminalCursor`].
    cursor: Entity<TerminalCursor>,
    last_input: Instant,
    scroll_remainder: f32,
    pub(crate) selecting: bool,
    /// A drag belongs to the program (it asked for 1002/1003): its press, drags and release go
    /// to it as reports, and Kil selects nothing.
    pub(crate) forwarding: bool,
    /// The cell the last report named, so a drag the platform re-emits without moving sends
    /// nothing.
    last_cell: Option<(usize, usize)>,
    /// The cell (and half) the selection drag last extended to, so a move that lands on it
    /// again does nothing: moves come at pointer rate, far above the rate cells change.
    select_cell: Option<ViewportCell>,
    /// The press that started this forwarding saw an active window: only then does a later
    /// inactive paint mean the window blurred (test windows are never active).
    pub(crate) forwarding_guarded: bool,
    info: PaneInfo,
    info_refresh: Option<Task<()>>,
    /// When the pane was last laid out, i.e. drawn: a pane nobody draws probes its info
    /// more slowly (DESIGN.md §5.2).
    drawn: Instant,
    /// Another client (a phone) is attached to this pane's session.
    watched: bool,
    /// The phone recently typed in this pane's session: it is driving, not just watching.
    controlled: bool,
    /// While the tab's layout animates, keep the grid: one resize when it settles, not one
    /// per frame (DESIGN.md §6.3).
    frozen: bool,
    id: String,
    /// Where the shell was asked to start.
    start_dir: Option<PathBuf>,
    /// A job from the last launch, typed into the shell once it is ready (DESIGN.md §4.9).
    rerun: Option<String>,
    /// [`Self::saved`] as last computed, since the info or job last changed (DESIGN.md §5.2).
    saved: RefCell<Option<SavedPane>>,
    /// Output arrived since the screen was last taken for saving.
    screen_changed: bool,
    /// How many times the grid was laid out: once per redraw of this pane's view.
    #[cfg(test)]
    pub(crate) layouts: usize,
    /// How many times a press or move updated the selection, each dirtying the pane: a move
    /// that lands on the cell the last one named does none.
    #[cfg(test)]
    pub(crate) select_updates: usize,
    _tasks: Vec<Task<()>>,
}

impl EventEmitter<PaneEvent> for TerminalPane {}

/// A new pane's session config: the grid it opens at, its directory, scrollback and the
/// saved screen to paint before the shell starts (DESIGN.md §4.9).
fn launch_config(cwd: Option<&PathBuf>, replay: Vec<u8>, cx: &App) -> SessionConfig {
    let mut config = SessionConfig::new(GridSize {
        rows: 24,
        cols: 80,
        cell_width: 8,
        cell_height: 16,
    });
    config.cwd = cwd.cloned();
    config.scrollback_lines = cx.global::<Settings>().scrollback_lines;
    config.replay = replay;
    config
}

impl Focusable for TerminalPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The sink a pane's session writes its events to: its channel, bounded (DESIGN.md §6.4).
/// A program spamming while the UI is blocked must not queue without bound — past the cap the
/// spam (notifications, clipboard writes) drops. Exit news never do.
fn event_sink(
    tx: mpsc::UnboundedSender<SessionEvent>,
) -> impl Fn(SessionEvent) + Clone + Send + Sync {
    const CAP: usize = 4096;
    move |event| {
        let droppable = matches!(
            event,
            SessionEvent::Notify(_) | SessionEvent::ClipboardStore(_)
        );
        if droppable && tx.len() >= CAP {
            return;
        }
        let _ = tx.unbounded_send(event);
    }
}

impl TerminalPane {
    pub fn new(launch: Launch, client: Arc<Client>, cx: &mut Context<Self>) -> Self {
        let Launch {
            id,
            attach,
            cwd,
            rerun,
            replay,
            screen,
        } = launch;
        let mut config = launch_config(cwd.as_ref(), replay, cx);
        config.palette = cx.global::<Theme>().terminal.clone();

        let (tx, rx) = mpsc::unbounded();
        let (resize_tx, resize_rx) = mpsc::unbounded();
        let sink = event_sink(tx);
        let session_id = id.clone();
        // Socket round trips, and a fork+exec in the server: keep them off the UI thread.
        let spawn = cx.background_spawn(async move {
            if attach {
                match client.attach(&session_id, config.scrollback_lines, sink.clone()) {
                    Ok(Some(session)) => return Ok(session),
                    Ok(None) => {
                        log::info!("session {session_id} ended meanwhile; starting it again");
                    }
                    Err(err) => return Err(kil_term::SpawnError::Server(err)),
                }
            }
            if let Some(store) = screen {
                // The saved screen, read here rather than in restore() on the UI thread
                // (DESIGN.md §4.9).
                config.replay = store.transcript(&session_id);
            }
            client.spawn(&session_id, config, sink)
        });
        let tasks = vec![
            cx.spawn(async move |this, cx| {
                let result = spawn.await;
                let _ = this.update(cx, |pane, cx| pane.attach(result, cx));
            }),
            cx.spawn(async move |this, cx| pump(this, rx, cx).await),
            cx.spawn(async move |this, cx| resize_pump(this, resize_rx, cx).await),
        ];
        let pane = cx.entity();
        let cursor = cx.new(|cx| TerminalCursor::new(&pane, cx));
        // Named for its folder from the start, not "shell" until the shell is up. Where a
        // fresh shell starts (DESIGN.md §4.2): the asked-for directory, else `$HOME`. A session
        // the server kept may be anywhere, so it waits for the first refresh.
        let start = if attach {
            None
        } else {
            cwd.clone()
                .filter(|dir| dir.is_dir())
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        };

        Self {
            focus_handle: cx.focus_handle(),
            session: None,
            status: Status::Starting,
            exit_status: None,
            title: None,
            frame: Frame::default(),
            row_texts: RowTexts::default(),
            stale: true,
            grid: None,
            resize: ResizeThrottle::default(),
            resize_tx,
            background: cx.background_executor().clone(),
            geometry: None,
            marked_text: None,
            cursor,
            last_input: Instant::now(),
            scroll_remainder: 0.,
            selecting: false,
            forwarding: false,
            last_cell: None,
            select_cell: None,
            forwarding_guarded: false,
            info: PaneInfo {
                title: start
                    .as_deref()
                    .map_or_else(|| "shell".into(), |dir| dir_name(dir).into()),
                cwd: start
                    .as_deref()
                    .map(abbreviate_home)
                    .unwrap_or_default()
                    .into(),
                ..PaneInfo::default()
            },
            info_refresh: None,
            drawn: Instant::now(),
            watched: false,
            controlled: false,
            frozen: false,
            id,
            start_dir: cwd,
            rerun,
            saved: RefCell::new(None),
            screen_changed: false,
            #[cfg(test)]
            layouts: 0,
            #[cfg(test)]
            select_updates: 0,
            _tasks: tasks,
        }
    }

    pub fn info(&self) -> &PaneInfo {
        &self.info
    }

    #[cfg(test)]
    pub(crate) fn set_agent_for_test(&mut self, agent: Option<Agent>, cx: &mut Context<Self>) {
        self.info.job = agent.map(|agent| agent.name().into());
        cx.emit(PaneEvent::InfoChanged);
    }

    /// Whether a phone is attached to this pane's session.
    pub fn watched(&self) -> bool {
        self.watched
    }

    /// Whether a phone recently typed in this pane's session.
    pub fn controlled(&self) -> bool {
        self.controlled
    }

    /// Sets the presence marks; `true` if either changed.
    pub(crate) fn set_presence(&mut self, watched: bool, controlled: bool) -> bool {
        if self.watched == watched && self.controlled == controlled {
            return false;
        }
        self.watched = watched;
        self.controlled = controlled;
        true
    }

    /// This pane's session, for a background read of its memory figures (DESIGN.md §5.2):
    /// the probe is taken and read on a clone of the shared handle, off the UI thread.
    pub fn memory_session(&self) -> Option<Session> {
        self.session.clone()
    }

    /// The program ended on its own with a failure (or never started): the banner is up.
    pub fn ended_badly(&self) -> bool {
        matches!(self.status, Status::Exited(_) | Status::Failed(_))
    }

    /// Working directory of the foreground job (else the shell), queried fresh: new tabs and
    /// splits open here. Until the shell is up, where it was asked to start: a split made
    /// right after another opened in `$HOME`.
    pub fn current_dir(&self) -> Option<PathBuf> {
        self.session
            .as_ref()
            .and_then(Session::foreground)
            .and_then(|foreground| foreground.cwd)
            .or_else(|| self.start_dir.clone())
    }

    /// Name of the foreground job if it is not the shell, queried fresh for confirmations.
    pub fn busy_job(&self) -> Option<SharedString> {
        let foreground = self.session.as_ref()?.foreground()?;
        (!foreground.is_shell).then(|| {
            if foreground.name.is_empty() {
                "a job".into()
            } else {
                foreground.name.into()
            }
        })
    }

    pub fn set_frozen(&mut self, frozen: bool, cx: &mut Context<Self>) {
        if self.frozen != frozen {
            self.frozen = frozen;
            if !frozen {
                cx.notify();
            }
        }
    }

    /// What to reopen here at the next launch: the shell's directory and its foreground job,
    /// or the job still waiting to be re-run. Probed once per change, not once per save: the
    /// probes walk the kernel (DESIGN.md §5.2), and a save tick asks every pane every 2 s.
    pub fn saved(&self) -> SavedPane {
        if let Some(saved) = self.saved.borrow().as_ref() {
            return saved.clone();
        }
        let session = self.session.as_ref();
        let cwd = session
            .and_then(Session::shell_cwd)
            .or_else(|| self.start_dir.clone());
        let command = self.rerun.clone().or_else(|| {
            let job = session.and_then(Session::job)?;
            job.command_line
                .or_else(|| restore::command_line(&job.args))
        });
        let saved = SavedPane {
            id: self.id.clone(),
            cwd: cwd.and_then(|dir| dir.into_os_string().into_string().ok()),
            command,
        };
        *self.saved.borrow_mut() = Some(saved.clone());
        saved
    }

    #[cfg(test)]
    pub fn start_dir(&self) -> Option<&PathBuf> {
        self.start_dir.as_ref()
    }

    #[cfg(test)]
    pub fn pid(&self) -> Option<kil_term::Pid> {
        self.session.as_ref().map(Session::pid)
    }

    #[cfg(test)]
    pub fn input_mode(&self) -> Option<kil_term::InputMode> {
        self.session.as_ref().map(Session::input_mode)
    }

    #[cfg(test)]
    pub fn screen_text(&self) -> String {
        let session = self.session.as_ref().expect("session");
        let mut frame = Frame::default();
        session.snapshot_into(&mut frame, &Palette::default());
        (0..frame.rows)
            .map(|row| frame.row_text(row))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[cfg(test)]
    pub fn selection_text(&self) -> Option<String> {
        self.session.as_ref()?.selection_text()
    }

    /// The pane's id: its session's name in the server, kept across launches.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Whether [`Self::take_screen`] has a screen to give.
    pub fn screen_changed(&self) -> bool {
        self.screen_changed && self.session.is_some()
    }

    /// The screen to save, if it changed since last taken.
    pub fn take_screen(&mut self) -> Option<(String, Transcript)> {
        let session = self.session.as_ref().filter(|_| self.screen_changed)?;
        self.screen_changed = false;
        Some((self.id.clone(), session.transcript()))
    }

    fn mark_screen_changed(&mut self, cx: &mut Context<Self>) {
        if !self.screen_changed {
            self.screen_changed = true;
            cx.emit(PaneEvent::Output);
        }
    }

    /// Types the restored job into the shell once its line editor waits for input, which
    /// zsh, bash 5.1+ and fish announce by turning on bracketed paste; pasted, the line can't
    /// trigger completion or other widgets. `force` types it anyway, for shells that never do.
    fn rerun(&mut self, force: bool) {
        let Some(session) = self.session.as_ref().filter(|_| self.rerun.is_some()) else {
            return;
        };
        let bracketed = session.input_mode().bracketed_paste();
        if !bracketed && !force {
            return;
        }
        if let Some(command) = self.rerun.take() {
            self.saved = RefCell::new(None);
            let mut bytes = keys::paste(&command, bracketed);
            bytes.push(b'\r');
            session.write(bytes);
        }
    }

    /// Applies a new theme or font: redraws from a fresh snapshot (cells are resolved to
    /// colors when copied), and tells the program's color queries about the palette.
    pub fn restyle(&mut self, cx: &mut Context<Self>) {
        self.stale = true;
        if let Some(session) = &self.session {
            session.set_palette(&cx.global::<Theme>().terminal);
        }
        cx.notify();
    }

    /// Ends the session now (hangup + reaper), keeping the last frame on screen for the
    /// close animation.
    pub fn shutdown(&mut self) {
        if let Some(session) = self.session.take() {
            session.close();
        }
        self.saved = RefCell::new(None);
        self.status = Status::Closing;
    }

    fn schedule_info_refresh(&mut self, cx: &mut Context<Self>) {
        if self.info_refresh.is_some() {
            return;
        }
        // The probe walks the kernel for the foreground job, so a pane nobody draws — a
        // streaming job in a background tab — waits a second between probes, while a pane
        // on screen keeps answering as its job changes (DESIGN.md §5.2).
        let delay = if self.drawn.elapsed() < INFO_SLOW {
            INFO_DEBOUNCE
        } else {
            INFO_SLOW
        };
        self.info_refresh = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |pane, cx| {
                pane.info_refresh = None;
                pane.refresh_info(cx);
            });
        }));
    }

    fn refresh_info(&mut self, cx: &mut Context<Self>) {
        // A pane in a background tab is never drawn, so its session would stay dirty and stop
        // sending wakeups: later output, and the end of its job, would go unseen. Re-arm them
        // here (at most once per debounce) and snapshot on the next draw instead.
        if self.session.as_ref().is_some_and(Session::take_dirty) {
            self.stale = true;
        }
        self.rerun(false);
        let foreground = self.session.as_ref().and_then(Session::foreground);
        let cwd = foreground.as_ref().and_then(|fg| fg.cwd.clone());
        let job = foreground
            .filter(|fg| !fg.is_shell)
            .map(|fg| SharedString::from(fg.name));
        let cwd_text = cwd.as_deref().map(abbreviate_home).unwrap_or_default();
        let title = self
            .title
            .clone()
            .or_else(|| job.clone())
            .or_else(|| cwd.as_deref().map(|dir| SharedString::from(dir_name(dir))))
            .unwrap_or_else(|| "shell".into());
        let info = PaneInfo {
            title,
            cwd: cwd_text.into(),
            busy: job.is_some(),
            job,
        };
        if info != self.info {
            let finished = self.info.busy && !info.busy;
            self.info = info;
            self.saved = RefCell::new(None);
            cx.emit(PaneEvent::InfoChanged);
            if finished {
                cx.emit(PaneEvent::JobFinished);
            }
        }
    }

    fn attach(&mut self, result: Result<Session, kil_term::SpawnError>, cx: &mut Context<Self>) {
        self.saved = RefCell::new(None);
        match result {
            Ok(session) => {
                if let Some(grid) = self.grid {
                    session.resize(grid);
                    self.resize.applied(Instant::now());
                }
                // An attached session started with whatever theme was on then.
                session.set_palette(&cx.global::<Theme>().terminal);
                self.session = Some(session);
                self.stale = true;
                self.status = Status::Running;
                self.schedule_info_refresh(cx);
                if self.rerun.is_some() {
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(RERUN_FALLBACK).await;
                        let _ = this.update(cx, |pane, _| pane.rerun(true));
                    })
                    .detach();
                }
            }
            Err(err) => {
                log::error!("session failed to start: {err:#}");
                let mut message = err.to_string();
                if let Some(source) = std::error::Error::source(&err) {
                    message = format!("{message}: {source}");
                }
                self.status = Status::Failed(message.into());
                cx.emit(PaneEvent::InfoChanged);
            }
        }
        cx.notify();
    }

    fn handle_events(&mut self, batch: &mut Vec<SessionEvent>, cx: &mut Context<Self>) {
        for event in batch.drain(..) {
            match event {
                SessionEvent::Wakeup => {
                    self.mark_screen_changed(cx);
                    self.rerun(false);
                    self.schedule_info_refresh(cx);
                    cx.notify();
                }
                SessionEvent::Title(_) => {
                    // The event is only the signal: the latest title is read from the
                    // session, so a program setting it a thousand times queues one event
                    // (DESIGN.md §6.4).
                    self.title = self
                        .session
                        .as_ref()
                        .and_then(Session::take_title)
                        .filter(|title| !title.trim().is_empty())
                        .map(Into::into);
                    self.schedule_info_refresh(cx);
                }
                SessionEvent::ClipboardStore(text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                SessionEvent::ChildExited(status) => self.exit_status = Some(status),
                SessionEvent::Notify(notification) => cx.emit(PaneEvent::Notified(notification)),
                SessionEvent::Ended => self.ended(cx),
                SessionEvent::Bell => {}
                SessionEvent::CursorBlinkingChange => {
                    // DECSCUSR/`?12h` change no cells, so no Wakeup follows: flip the one
                    // bit in place under one short lock, instead of snapshotting the whole
                    // viewport for it (DESIGN.md §5.3).
                    if let Some(session) = &self.session {
                        self.frame.cursor_blinking = session.cursor_blinking();
                    }
                    cx.notify();
                }
            }
        }
    }

    fn ended(&mut self, cx: &mut Context<Self>) {
        if matches!(self.status, Status::Closing) {
            return;
        }
        self.saved = RefCell::new(None);
        if self.exit_status.is_some_and(|status| status.success()) {
            cx.emit(PaneEvent::Closed);
        } else {
            self.status = Status::Exited(self.exit_status);
            cx.emit(PaneEvent::InfoChanged);
            cx.notify();
        }
    }

    /// Called by the element each prepaint with the laid-out grid.
    pub(crate) fn layout(&mut self, grid: GridSize, geometry: Geometry, palette: &Palette) {
        self.drawn = Instant::now();
        #[cfg(test)]
        {
            self.layouts += 1;
        }
        self.geometry = Some(geometry);
        // Not even a new pane's first size while frozen: a pane split off grows in from
        // nothing, and its shell starting one row high, then grown, put its blank screen into
        // scrollback and pulled it back above the prompt, which sat at the bottom.
        if self.grid != Some(grid) && !self.frozen {
            self.grid = Some(grid);
            if self.session.is_some() {
                match self.resize.request(grid, Instant::now()) {
                    ResizeAction::Apply => {
                        if let Some(session) = &self.session {
                            session.resize(grid);
                        }
                    }
                    ResizeAction::Defer(delay) => self.schedule_resize_flush(delay),
                    ResizeAction::Coalesced => {}
                }
            }
        }
        // Skipped when nothing changed, e.g. for a cursor blink: the copy holds the terminal
        // lock that the PTY thread parses under.
        if let Some(session) = &self.session
            && (self.stale || session.is_dirty())
        {
            session.snapshot_into(&mut self.frame, palette);
            self.stale = false;
        }
    }

    fn schedule_resize_flush(&self, delay: Duration) {
        let tx = self.resize_tx.clone();
        let timer = self.background.timer(delay);
        self.background
            .spawn(async move {
                timer.await;
                // A trailing flush applies the latest size even after the divider stops moving.
                let _ = tx.unbounded_send(());
            })
            .detach();
    }

    fn flush_resize(&mut self) {
        let Some(size) = self.resize.flush(Instant::now()) else {
            return;
        };
        if let Some(session) = &self.session {
            session.resize(size);
        }
    }

    fn send(&mut self, bytes: impl Into<Cow<'static, [u8]>>, cx: &mut Context<Self>) {
        self.send_inner(bytes, false, cx);
    }

    fn send_pre_keyed(&mut self, bytes: impl Into<Cow<'static, [u8]>>, cx: &mut Context<Self>) {
        self.send_inner(bytes, true, cx);
    }

    fn send_inner(
        &mut self,
        bytes: impl Into<Cow<'static, [u8]>>,
        pre_keyed: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = &self.session else { return };
        // Typing before the restored job ran: the user has taken the pane over.
        self.rerun = None;
        self.saved = RefCell::new(None);
        if !pre_keyed {
            let _ = session.pre_key();
        }
        session.write(bytes);
        self.last_input = Instant::now();
        self.show_cursor(cx);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.status, Status::Exited(_) | Status::Failed(_)) {
            if !event.keystroke.modifiers.platform {
                cx.emit(PaneEvent::Closed);
                cx.stop_propagation();
            }
            return;
        }
        let Some(session) = &self.session else { return };
        let option_as_meta = cx.global::<Settings>().option_as_meta;
        let mode = session.pre_key();
        if let Some(bytes) = keys::encode(&event.keystroke, mode, option_as_meta) {
            self.send_pre_keyed(bytes, cx);
            cx.stop_propagation();
        }
    }

    fn cell_at(&self, position: Point<Pixels>) -> Option<ViewportCell> {
        let geometry = self.geometry?;
        let x = ((position.x - geometry.origin.x) / geometry.cell.width).max(0.);
        let y = ((position.y - geometry.origin.y) / geometry.cell.height).max(0.);
        Some(ViewportCell {
            row: index(y),
            col: index(x),
            right_half: x.fract() >= 0.5,
        })
    }

    /// The link under `cell`: the program's OSC 8 hyperlink first, else a URL in the row's
    /// text (DESIGN.md §8). The frame only carries text, so the hyperlink is read live.
    fn link_at(&self, session: &Session, cell: ViewportCell) -> Option<String> {
        session
            .hyperlink_at(cell)
            .filter(|url| links::is_openable(url))
            .or_else(|| links::link_at_frame(&self.frame, cell.row, cell.col))
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        cx.emit(PaneEvent::Focused);
        let (Some(session), Some(cell)) = (&self.session, self.cell_at(event.position)) else {
            return;
        };
        if event.modifiers.platform || event.modifiers.control {
            // Cmd-click opens the link under the pointer, before the program below can
            // claim the press: reports can't carry Cmd, so it can't belong to the program.
            // Ctrl is honored too, though macOS delivers Ctrl-click as a right click.
            if cell.row < self.frame.rows
                && cell.col < self.frame.cols
                && let Some(url) = self.link_at(session, cell)
            {
                cx.open_url(&url);
                return;
            }
        }
        let mode = session.input_mode();
        if mode.mouse_drag() && !event.modifiers.shift {
            // The program owns the selection (e.g. killi in fullscreen mode): it gets the
            // press, the drags and the release as reports, and Kil selects nothing.
            session.clear_selection();
            let (col, row) = self.clamp_cell(cell);
            if let Some(report) =
                keys::button_report(0, false, true, col, row, event.modifiers, mode)
            {
                session.write(report);
            }
            self.forwarding = true;
            self.forwarding_guarded = window.is_window_active();
            self.last_cell = Some((col, row));
            return;
        }
        self.forwarding = false;
        self.last_cell = None;
        // The drag starts at the press's cell: a move that stays on it extends nothing.
        self.select_cell = Some(self.clamp_view(cell));
        // Shift-click extends the selection from its anchor instead of starting a new one.
        // Shift already bypassed the program above, so this never steals its drags.
        if event.modifiers.shift && session.selection_text().is_some() {
            session.update_selection(cell);
            self.selecting = true;
            #[cfg(test)]
            {
                self.select_updates += 1;
            }
            cx.notify();
            return;
        }
        let kind = match event.click_count {
            0 | 1 => SelectionKind::Cells,
            2 => SelectionKind::Words,
            _ => SelectionKind::Lines,
        };
        session.start_selection(kind, cell);
        self.selecting = true;
        #[cfg(test)]
        {
            self.select_updates += 1;
        }
        cx.notify();
    }

    /// A viewport cell inside the grid: a drag past the pane's edge names its first or last
    /// cell, so the program's edge autoscroll keeps moving until the button is let go.
    fn clamp_cell(&self, cell: ViewportCell) -> (usize, usize) {
        (
            cell.col.min(self.frame.cols.saturating_sub(1)),
            cell.row.min(self.frame.rows.saturating_sub(1)),
        )
    }

    /// The cell a selection move names: [`Self::clamp_cell`], with which half of it the
    /// pointer is over, since that half moves the selection's end.
    fn clamp_view(&self, cell: ViewportCell) -> ViewportCell {
        let (col, row) = self.clamp_cell(cell);
        ViewportCell {
            row,
            col,
            right_half: cell.right_half,
        }
    }

    /// A drag the program owns: its cell as a drag report, unless the pointer hasn't left the
    /// last reported cell (the platform re-emits the position while the button is held).
    pub(crate) fn forward_drag(&mut self, position: Point<Pixels>, modifiers: Modifiers) {
        let (Some(session), Some(cell)) = (&self.session, self.cell_at(position)) else {
            return;
        };
        let mode = session.input_mode();
        if !mode.mouse_drag() {
            self.forwarding = false;
            self.last_cell = None;
            return;
        }
        let cell = self.clamp_cell(cell);
        if self.last_cell == Some(cell) {
            return;
        }
        self.last_cell = Some(cell);
        if let Some(report) = keys::button_report(0, true, true, cell.0, cell.1, modifiers, mode) {
            session.write(report);
        }
    }

    /// The release of a drag the program owns, at its (clamped) position.
    pub(crate) fn forward_up(&mut self, position: Point<Pixels>, modifiers: Modifiers) {
        self.forwarding = false;
        self.last_cell = None;
        let (Some(session), Some(cell)) = (&self.session, self.cell_at(position)) else {
            return;
        };
        let (col, row) = self.clamp_cell(cell);
        let mode = session.input_mode();
        if let Some(report) = keys::button_report(0, false, false, col, row, modifiers, mode) {
            session.write(report);
        }
    }

    /// A selection drag, possibly past the pane's edge: the clamped cell extends the
    /// selection, and while the pointer is held outside, the viewport scrolls a few lines
    /// per move so the selection keeps growing. Whether anything changed: a move that lands
    /// on the cell (and half) the last one named does nothing at all — moves come at pointer
    /// rate, far above the rate cells change.
    pub(crate) fn select_drag(&mut self, position: Point<Pixels>) -> bool {
        let (Some(session), Some(geometry)) = (self.session.as_ref(), self.geometry) else {
            return false;
        };
        if self.frame.rows == 0 {
            return false;
        }
        let mut changed = false;
        let top = geometry.origin.y;
        let bottom = geometry.origin.y + geometry.cell.height * cells(self.frame.rows);
        let margin = geometry.cell.height * 6.;
        if position.y < top {
            session.scroll(if position.y + margin < top { 3 } else { 1 });
            // The scroll moved the grid under the pointer's cell, so its next move extends.
            self.select_cell = None;
            changed = true;
        } else if position.y > bottom {
            session.scroll(if position.y > bottom + margin { -3 } else { -1 });
            self.select_cell = None;
            changed = true;
        }
        if let Some(cell) = self.cell_at(position) {
            let cell = self.clamp_view(cell);
            if self.select_cell != Some(cell) {
                self.select_cell = Some(cell);
                session.update_selection(cell);
                #[cfg(test)]
                {
                    self.select_updates += 1;
                }
                changed = true;
            }
        }
        changed
    }

    /// The release of a selection drag.
    pub(crate) fn select_up(&mut self) {
        self.selecting = false;
        self.select_cell = None;
    }

    /// A drag the program owns, ended without its release (the window blurred or the pane
    /// lost focus): the program gets the release at the last reported cell, so it doesn't
    /// keep waiting for it.
    pub(crate) fn cancel_forwarding(&mut self) {
        self.forwarding = false;
        let (Some(session), Some((col, row))) = (self.session.as_ref(), self.last_cell) else {
            self.last_cell = None;
            return;
        };
        self.last_cell = None;
        let mode = session.input_mode();
        if let Some(report) =
            keys::button_report(0, false, false, col, row, Modifiers::default(), mode)
        {
            session.write(report);
        }
    }

    /// A move during a drag the program owns. A selection drag is handled at window level
    /// only (`TerminalElement::paint`), so it runs exactly once per move, wherever the
    /// pointer is.
    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        if self.forwarding && event.dragging() {
            self.forward_drag(event.position, event.modifiers);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.flush_resize();
        if self.forwarding {
            if event.button == MouseButton::Left {
                self.forward_up(event.position, event.modifiers);
            }
            return;
        }
        self.selecting = false;
    }

    fn right_down(&mut self, _: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        cx.emit(PaneEvent::Focused);
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (Some(session), Some(geometry)) = (&self.session, self.geometry) else {
            return;
        };
        let lines = match event.delta {
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => delta.y / geometry.cell.height,
        };
        self.scroll_remainder += lines;
        let whole = self.scroll_remainder.trunc();
        self.scroll_remainder -= whole;
        let Some(steps) = whole_lines(whole) else {
            return;
        };
        // One terminal lock: the mode read and the scrollback move together, and a plain
        // screen is scrolled by `pre_wheel` itself.
        let mode = session.pre_wheel(steps);
        let notches = usize::try_from(steps.unsigned_abs()).unwrap_or(0);
        if mode.mouse_reporting() {
            // The program scrolls itself (e.g. Claude Code): it gets wheel events, as in xterm.
            // Arrow keys would move its cursor or history instead.
            let Some(cell) = self.cell_at(event.position) else {
                return;
            };
            let col = cell.col.min(self.frame.cols.saturating_sub(1));
            let row = cell.row.min(self.frame.rows.saturating_sub(1));
            if let Some(report) = keys::wheel_report(steps > 0, col, row, event.modifiers, mode) {
                session.write(report.repeat(notches));
            }
        } else if mode.alt_screen() && mode.alternate_scroll() {
            let arrow = keys::wheel_arrow(steps > 0, mode);
            session.write(arrow.repeat(notches));
        }
        cx.notify();
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.session.as_ref().and_then(Session::selection_text) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(session) = &self.session else { return };
        let bracketed = session.pre_key().bracketed_paste();
        let Some(bytes) = keys::paste_clipboard(item.text().as_deref(), bracketed) else {
            return;
        };
        self.send_pre_keyed(bytes, cx);
    }

    /// Files dropped on the pane are typed as their paths, the way Terminal.app does it.
    fn drop_files(&mut self, paths: &ExternalPaths, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        let bracketed = session.pre_key().bracketed_paste();
        self.send_pre_keyed(keys::drop(paths.paths(), bracketed), cx);
    }

    fn clear_scrollback(&mut self, _: &ClearScrollback, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = &self.session {
            session.clear_history();
            self.mark_screen_changed(cx);
            cx.notify();
        }
    }

    /// One blink step; the window's cursor timer calls it on the focused pane only.
    pub fn blink(&mut self, window: &Window, cx: &mut Context<Self>) {
        // A steady cursor (DECSCUSR even, e.g. vim) stays drawn: no blink effect.
        if !self.frame.cursor_blinking {
            self.show_cursor(cx);
            return;
        }
        let active = self.focus_handle.is_focused(window) && window.is_window_active();
        let typing = self.last_input.elapsed() < BLINK_INTERVAL;
        self.cursor.update(cx, |cursor, cx| {
            // Keep the cursor solid while typing.
            let visible = !active || typing || !cursor.visible;
            cursor.set_visible(visible, cx);
        });
    }

    /// Leaves the cursor drawn, for when blinking stops or moves to another pane.
    pub fn show_cursor(&mut self, cx: &mut Context<Self>) {
        self.cursor
            .update(cx, |cursor, cx| cursor.set_visible(true, cx));
    }

    /// The view that draws this pane's cursor, over the pane.
    pub fn cursor(&self) -> &Entity<TerminalCursor> {
        &self.cursor
    }

    fn banner(&self) -> Option<SharedString> {
        match &self.status {
            Status::Starting | Status::Running | Status::Closing => None,
            Status::Failed(message) => Some(format!("{message} — press any key to close").into()),
            Status::Exited(status) => {
                let how = match status {
                    Some(status) => {
                        if let Some(code) = status.code() {
                            format!("exited {code}")
                        } else {
                            use std::os::unix::process::ExitStatusExt;
                            format!("killed: {}", signame(status.signal().unwrap_or_default()))
                        }
                    }
                    None => "ended".to_owned(),
                };
                Some(format!("{how} — press any key to close").into())
            }
        }
    }
}

impl Render for TerminalPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>();
        let banner = self.banner().map(|text| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .px_3()
                .py_2()
                .bg(theme.banner_bg)
                .text_color(theme.sidebar_text)
                .text_sm()
                .truncate()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _: &MouseDownEvent, _, cx| {
                        cx.emit(PaneEvent::Closed);
                        cx.stop_propagation();
                    }),
                )
                .child(text)
        });
        div()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(theme.terminal_bg)
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::clear_scrollback))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::right_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_scroll_wheel(cx.listener(Self::scroll))
            .on_drop(cx.listener(Self::drop_files))
            .child(TerminalElement::new(cx.entity()))
            .children(banner)
    }
}

/// A signal number as its name; unknown numbers stay numeric.
fn signame(signal: i32) -> String {
    match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGEMT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGBUS",
        11 => "SIGSEGV",
        12 => "SIGSYS",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        16 => "SIGURG",
        17 => "SIGSTOP",
        18 => "SIGTSTP",
        19 => "SIGCONT",
        20 => "SIGCHLD",
        21 => "SIGTTIN",
        22 => "SIGTTOU",
        23 => "SIGIO",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        26 => "SIGVTALRM",
        27 => "SIGPROF",
        28 => "SIGWINCH",
        29 => "SIGINFO",
        30 => "SIGUSR1",
        31 => "SIGUSR2",
        n => return format!("SIG{n}"),
    }
    .to_owned()
}

fn dir_name(dir: &std::path::Path) -> String {
    let abbreviated = abbreviate_home(dir);
    if abbreviated == "~" || abbreviated == "/" {
        return abbreviated;
    }
    dir.file_name()
        .map_or(abbreviated, |name| name.to_string_lossy().into_owned())
}

/// Applies the latest requested grid after the resize throttle's trailing timer.
async fn resize_pump(
    this: WeakEntity<TerminalPane>,
    mut rx: mpsc::UnboundedReceiver<()>,
    cx: &mut AsyncApp,
) {
    while rx.next().await.is_some() {
        if this
            .update(cx, |pane, cx| {
                pane.flush_resize();
                cx.notify();
            })
            .is_err()
        {
            return;
        }
    }
}

/// Feeds session events to the pane in batches: one entity update per wakeup, not per event.
async fn pump(
    this: WeakEntity<TerminalPane>,
    mut rx: mpsc::UnboundedReceiver<SessionEvent>,
    cx: &mut AsyncApp,
) {
    let mut batch = Vec::new();
    while let Some(first) = rx.next().await {
        batch.push(first);
        while let Ok(event) = rx.try_recv() {
            batch.push(event);
        }
        if this
            .update(cx, |pane, cx| pane.handle_events(&mut batch, cx))
            .is_err()
        {
            return;
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0..=u16::MAX first"
)]
fn index(cells: f32) -> usize {
    cells.floor().clamp(0., f32::from(u16::MAX)) as usize
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to ±1000 lines first"
)]
fn whole_lines(lines: f32) -> Option<i32> {
    let lines = lines.clamp(-1000., 1000.) as i32;
    (lines != 0).then_some(lines)
}

/// IME and text input for a pane. Wraps the pane so press-and-hold can be turned off:
/// a terminal wants key repeat, not the accent picker.
pub struct TerminalInput {
    pub pane: Entity<TerminalPane>,
}

impl InputHandler for TerminalInput {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        let end = self
            .pane
            .read(cx)
            .marked_text
            .as_deref()
            .map_or(0, |text| text.encode_utf16().count());
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        let text = self.pane.read(cx).marked_text.as_deref()?;
        Some(0..text.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let text = self.pane.read(cx).marked_text.as_deref()?;
        let units: Vec<u16> = text.encode_utf16().collect();
        let range = range.start.min(units.len())..range.end.min(units.len());
        *adjusted = Some(range.clone());
        String::from_utf16(&units[range]).ok()
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.pane.update(cx, |pane, cx| {
            if text.is_empty() {
                pane.marked_text = None;
            } else {
                // The composition's own buffer carries the commit out, so typing through an
                // IME allocates nothing per keystroke (DESIGN.md §6.4).
                let mut bytes = pane
                    .marked_text
                    .take()
                    .map_or_else(Vec::new, String::into_bytes);
                bytes.clear();
                bytes.extend_from_slice(text.as_bytes());
                pane.send(bytes, cx);
            }
            cx.notify();
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.pane.update(cx, |pane, cx| {
            if text.is_empty() {
                pane.marked_text = None;
            } else {
                // Refilled in place: a composition re-marks this several times per character
                // (DESIGN.md §6.4).
                let mut marked = pane.marked_text.take().unwrap_or_default();
                marked.clear();
                marked.push_str(text);
                pane.marked_text = Some(marked);
            }
            cx.notify();
        });
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        self.pane.update(cx, |pane, cx| {
            pane.marked_text = None;
            cx.notify();
        });
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let pane = self.pane.read(cx);
        let geometry = pane.geometry?;
        let cursor = pane.frame.cursor?;
        let origin = point(
            geometry.origin.x + geometry.cell.width * cells(cursor.col),
            geometry.origin.y + geometry.cell.height * cells(cursor.row),
        );
        Some(Bounds::new(origin, geometry.cell))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }

    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unchanged_row_should_share_its_text() {
        let mut texts = RowTexts::default();
        let first = texts.share(0, 0, "make");
        assert_eq!(texts.rebuilds, 1);
        let again = texts.share(0, 0, "make");
        // Same buffer, so the second hand-out is an `Arc` bump, not a copy.
        assert_eq!(again.as_str().as_ptr(), first.as_str().as_ptr());
        assert_eq!(again.as_ref(), "make");
        assert_eq!(texts.rebuilds, 1, "an unchanged run is shared, not rebuilt");
    }

    #[test]
    fn a_changed_row_should_be_rebuilt() {
        let mut texts = RowTexts::default();
        let before = texts.share(0, 0, "make");
        let changed = texts.share(0, 0, "make all");
        assert_ne!(before, changed);
        assert_eq!(changed.as_ref(), "make all");
        assert_eq!(texts.rebuilds, 2);
        assert_eq!(texts.share(0, 0, "make all"), changed);
        assert_eq!(texts.rebuilds, 2, "the rebuilt text is shared from then on");
    }

    #[test]
    fn resize_bursts_should_coalesce_and_flush_the_latest_size() {
        let start = Instant::now();
        let first = GridSize {
            rows: 24,
            cols: 80,
            cell_width: 8,
            cell_height: 16,
        };
        let middle = GridSize { cols: 100, ..first };
        let last = GridSize { cols: 120, ..first };
        let mut throttle = ResizeThrottle::default();

        assert_eq!(throttle.request(first, start), ResizeAction::Apply);
        assert_eq!(
            throttle.request(middle, start + Duration::from_millis(10)),
            ResizeAction::Defer(Duration::from_millis(23))
        );
        assert_eq!(
            throttle.request(last, start + Duration::from_millis(20)),
            ResizeAction::Coalesced
        );
        assert_eq!(
            throttle.flush(start + RESIZE_INTERVAL),
            Some(last),
            "the trailing flush must not apply the middle of the burst"
        );
        assert_eq!(throttle.flush(start + RESIZE_INTERVAL), None);
    }

    #[test]
    fn signame_should_name_signals_and_number_the_rest() {
        assert_eq!(signame(1), "SIGHUP");
        assert_eq!(signame(9), "SIGKILL");
        assert_eq!(signame(15), "SIGTERM");
        assert_eq!(signame(16), "SIGURG");
        assert_eq!(signame(17), "SIGSTOP");
        assert_eq!(signame(18), "SIGTSTP");
        assert_eq!(signame(19), "SIGCONT");
        assert_eq!(signame(20), "SIGCHLD");
        assert_eq!(signame(21), "SIGTTIN");
        assert_eq!(signame(22), "SIGTTOU");
        assert_eq!(signame(23), "SIGIO");
        assert_eq!(signame(24), "SIGXCPU");
        assert_eq!(signame(25), "SIGXFSZ");
        assert_eq!(signame(26), "SIGVTALRM");
        assert_eq!(signame(27), "SIGPROF");
        assert_eq!(signame(28), "SIGWINCH");
        assert_eq!(signame(29), "SIGINFO");
        assert_eq!(signame(30), "SIGUSR1");
        assert_eq!(signame(31), "SIGUSR2");
        assert_eq!(signame(99), "SIG99");
    }
}
