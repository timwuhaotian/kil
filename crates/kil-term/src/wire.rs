//! The session server's frames (DESIGN.md §14.4): a `u32` length, a `u8` kind, then the
//! payload, all little-endian. Hand-written, so the protocol needs no dependency.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::unix::{ffi::OsStringExt, process::ExitStatusExt},
    path::PathBuf,
    process::ExitStatus,
};

use crate::{
    session::{GridSize, Program, SessionConfig},
    snapshot::{Palette, Rgba},
};

/// The newest protocol spoken. 2 added `Palette`, and the palette at the end of a `Spawn`,
/// which a protocol-1 server ignores. Each side speaks down to `MIN_PROTOCOL`, so a new app
/// keeps the jobs of a server started by an older one (DESIGN.md §14.3).
pub(crate) const PROTOCOL: u32 = 2;
pub(crate) const MIN_PROTOCOL: u32 = 1;
/// A frame larger than this is a corrupt or hostile stream.
pub(crate) const MAX_FRAME: usize = 16 << 20;
/// Output is forwarded in chunks of at most this many bytes.
pub(crate) const OUTPUT_CHUNK: usize = 64 << 10;

/// Where a session's process lives, so the client can query it like a local one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) pid: i32,
    pub(crate) start_sec: u64,
    pub(crate) start_usec: u64,
    pub(crate) tty: u32,
    /// The server's grid when the session was attached: the state stream is laid out for it.
    pub(crate) size: GridSize,
}

/// One session as a roster describes it, for a client choosing among panes without
/// attaching to each: empty strings are unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDesc {
    /// The session's id, as in [`Frame::Sessions`].
    pub id: String,
    /// The last title its program set.
    pub title: String,
    /// Its foreground process's working directory, else the shell's.
    pub cwd: String,
    /// A job other than the shell is in the foreground.
    pub busy: bool,
    /// The foreground non-shell program's name; empty for an idle session or unknown.
    /// Trailing, so a payload from before it decodes with it empty.
    pub job: String,
}

/// A phone's request that the app open a session it spawned in a tab or a split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptRequest {
    /// The session's id, as in [`Frame::Spawn`].
    pub id: String,
    /// 0 new tab, 1 split right, 2 split down.
    pub placement: u8,
}

/// One desktop tab as the app's sidebar shows it, published by the app so a phone's roster
/// can match the desktop's order, name and state rather than bare session ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabDesc {
    /// The user-set name, else the focused pane's program title.
    pub title: String,
    /// The focused pane's working directory, as the sidebar shows it.
    pub cwd: String,
    /// The focused pane's session id: the one a one-pane client opens for this tab.
    pub session: String,
    /// Every pane's session id, in split-tree order.
    pub panes: Vec<String>,
    /// The tab is pinned.
    pub pinned: bool,
    /// The tab is the desktop's active one.
    pub active: bool,
    /// 0 idle, 1 running, 2 done, 3 failed.
    pub status: u8,
    /// The focused pane's foreground non-shell program's name; empty if unknown.
    /// Trailing (from here on), so a payload from before it decodes with it empty.
    pub job: String,
    /// 0 none, 1 done, 2 error, 3 blocked.
    pub notice_class: u8,
    /// The notice's headline.
    pub notice_title: String,
    /// The notice's detail.
    pub notice_body: String,
    /// When the notice was raised, unix milliseconds.
    pub notice_at_ms: u64,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Frame {
    /// The first frame on every connection, both ways.
    Hello {
        protocol: u32,
    },
    // Client to server.
    List,
    StopAll,
    Spawn {
        id: String,
        config: SessionConfig,
    },
    Attach {
        id: String,
    },
    Input(Vec<u8>),
    Resize(GridSize),
    /// Ends the session (hangup, then the reaper), unlike closing the connection.
    Close,
    /// Asks which sessions another client watches; answered with [`Frame::Watching`].
    Watchers,
    /// Declares the connection a phone's, relayed by the bridge: the first frame it sends,
    /// before its `Hello`, or any time before `Attach` on a connection of its own. Input
    /// from a remote client marks the session controlled. An older server hangs up on it.
    Remote,
    /// Asks which sessions a phone recently typed in; answered with [`Frame::Controlling`].
    Controllers,
    /// Asks for every session described; answered with [`Frame::Roster`].
    Describe,
    /// The app publishing its tabs, in sidebar order; no reply. Only a non-remote
    /// connection may publish.
    PublishTabs(Vec<TabDesc>),
    /// Asks for the tabs the app published; answered with [`Frame::Tabs`].
    DescribeTabs,
    /// A phone asks the app to show a session it spawned, in a new tab or a split of the
    /// active one ([`AdoptRequest`]). Answered with [`Frame::AdoptQueued`] or [`Frame::Failed`].
    Adopt(AdoptRequest),
    /// Asks for the phone's adopt requests; answered with [`Frame::Adopts`]. Only a
    /// non-remote connection may ask.
    PendingAdopts,
    // Server to client.
    Sessions(Vec<String>),
    Stopped,
    /// The connection now carries this session: output follows.
    Attached(Identity),
    Missing,
    Failed(String),
    Output(Vec<u8>),
    Exited(ExitStatus),
    /// Client to server, protocol 2: answer color queries from this from now on.
    Palette(Palette),
    /// Sessions with more than one attached client: the app holds one per pane it shows,
    /// so any extra is a phone watching (DESIGN.md §14.4). Asked with [`Frame::Watchers`]
    /// on its own connection, so an older server hanging up on the unknown frame disturbs
    /// nothing.
    Watching(Vec<String>),
    /// Sessions with a remote client attached that typed within
    /// [`REMOTE_INPUT_WINDOW`][crate::session::REMOTE_INPUT_WINDOW]: the phone is driving,
    /// not just watching. Asked with [`Frame::Controllers`] on its own connection, so an
    /// older server hanging up on the unknown frame disturbs nothing.
    Controlling(Vec<String>),
    /// Every session, described: a phone's roster names panes it has never shown, where
    /// [`Frame::Sessions`] gives bare ids. Asked with [`Frame::Describe`] on its own
    /// connection, so an older server hanging up on the unknown frame disturbs nothing.
    Roster(Vec<SessionDesc>),
    /// The app's tabs as last published, filtered to sessions still live, in published
    /// order. Asked with [`Frame::DescribeTabs`] on its own connection, so an older server
    /// hanging up on the unknown frame disturbs nothing.
    Tabs(Vec<TabDesc>),
    /// The server took an [`Frame::Adopt`]; the app drains it with [`Frame::PendingAdopts`].
    AdoptQueued,
    /// The adopt requests queued, oldest first: each leaves the server as it is read.
    Adopts(Vec<AdoptRequest>),
}

impl Frame {
    fn kind(&self) -> u8 {
        match self {
            Self::Hello { .. } => 1,
            Self::List => 2,
            Self::StopAll => 3,
            Self::Spawn { .. } => 4,
            Self::Attach { .. } => 5,
            Self::Input(_) => 6,
            Self::Resize(_) => 7,
            Self::Close => 8,
            Self::Sessions(_) => 9,
            Self::Stopped => 10,
            Self::Attached(_) => 11,
            Self::Missing => 12,
            Self::Failed(_) => 13,
            Self::Output(_) => OUTPUT,
            Self::Exited(_) => 15,
            Self::Palette(_) => 16,
            Self::Watchers => 17,
            Self::Watching(_) => 18,
            Self::Remote => 19,
            Self::Controllers => 20,
            Self::Controlling(_) => 21,
            Self::Describe => 22,
            Self::Roster(_) => 23,
            Self::PublishTabs(_) => 24,
            Self::DescribeTabs => 25,
            Self::Tabs(_) => 26,
            Self::Adopt(_) => 27,
            Self::AdoptQueued => 28,
            Self::PendingAdopts => 29,
            Self::Adopts(_) => 30,
        }
    }

    /// Appends the encoded frame to `out`.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&[0; 4]);
        out.push(self.kind());
        let mut put = Put(out);
        match self {
            Self::Hello { protocol } => put.u32(*protocol),
            Self::List
            | Self::StopAll
            | Self::Close
            | Self::Stopped
            | Self::Missing
            | Self::Watchers
            | Self::Remote
            | Self::Controllers
            | Self::Describe
            | Self::DescribeTabs
            | Self::AdoptQueued
            | Self::PendingAdopts => {}
            Self::Spawn { id, config } => {
                put.str(id);
                put.config(config);
            }
            Self::Attach { id } => put.str(id),
            Self::Input(bytes) | Self::Output(bytes) => put.0.extend_from_slice(bytes),
            Self::Resize(size) => put.size(*size),
            Self::Sessions(ids) | Self::Watching(ids) | Self::Controlling(ids) => {
                put.len(ids.len());
                for id in ids {
                    put.str(id);
                }
            }
            Self::Attached(identity) => {
                put.u32(identity.pid.cast_unsigned());
                put.u64(identity.start_sec);
                put.u64(identity.start_usec);
                put.u32(identity.tty);
                put.size(identity.size);
            }
            Self::Roster(descriptions) => {
                put.len(descriptions.len());
                for desc in descriptions {
                    put.str(&desc.id);
                    put.str(&desc.title);
                    put.str(&desc.cwd);
                    put.0.push(u8::from(desc.busy));
                    put.str(&desc.job);
                }
            }
            Self::Adopt(AdoptRequest { id, placement }) => {
                put.str(id);
                put.0.push(*placement);
            }
            Self::Adopts(requests) => {
                put.len(requests.len());
                for AdoptRequest { id, placement } in requests {
                    put.str(id);
                    put.0.push(*placement);
                }
            }
            Self::PublishTabs(tabs) | Self::Tabs(tabs) => {
                put.len(tabs.len());
                for tab in tabs {
                    put.tab(tab);
                }
            }
            Self::Failed(message) => put.str(message),
            Self::Exited(status) => put.u32(status.into_raw().cast_unsigned()),
            Self::Palette(palette) => put.palette(palette),
        }
        let len = u32::try_from(out.len() - start - 4).unwrap_or(u32::MAX);
        out[start..start + 4].copy_from_slice(&len.to_le_bytes());
    }

    pub(crate) fn decode(kind: u8, payload: &[u8]) -> io::Result<Self> {
        let mut get = Get(payload);
        let frame = match kind {
            1 => Self::Hello {
                protocol: get.u32()?,
            },
            2 => Self::List,
            3 => Self::StopAll,
            4 => Self::Spawn {
                id: get.str()?,
                config: get.config()?,
            },
            5 => Self::Attach { id: get.str()? },
            6 => Self::Input(get.rest()),
            7 => Self::Resize(get.size()?),
            8 => Self::Close,
            9 => {
                let count = get.len()?;
                Self::Sessions((0..count).map(|_| get.str()).collect::<io::Result<_>>()?)
            }
            10 => Self::Stopped,
            11 => Self::Attached(Identity {
                pid: get.u32()?.cast_signed(),
                start_sec: get.u64()?,
                start_usec: get.u64()?,
                tty: get.u32()?,
                size: get.size()?,
            }),
            12 => Self::Missing,
            13 => Self::Failed(get.str()?),
            OUTPUT => Self::Output(get.rest()),
            15 => Self::Exited(ExitStatus::from_raw(get.u32()?.cast_signed())),
            16 => Self::Palette(get.palette()?),
            17 => Self::Watchers,
            18 => {
                let count = get.len()?;
                Self::Watching((0..count).map(|_| get.str()).collect::<io::Result<_>>()?)
            }
            19 => Self::Remote,
            20 => Self::Controllers,
            21 => {
                let count = get.len()?;
                Self::Controlling((0..count).map(|_| get.str()).collect::<io::Result<_>>()?)
            }
            22 => Self::Describe,
            23 => Self::Roster(get.roster()?),
            24 => Self::PublishTabs(get.tabs()?),
            25 => Self::DescribeTabs,
            26 => Self::Tabs(get.tabs()?),
            27 => Self::Adopt(get.adopt()?),
            28 => Self::AdoptQueued,
            29 => Self::PendingAdopts,
            30 => {
                let count = get.len()?;
                Self::Adopts((0..count).map(|_| get.adopt()).collect::<io::Result<_>>()?)
            }
            _ => return Err(invalid("unknown frame kind")),
        };
        Ok(frame)
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

struct Put<'a>(&'a mut Vec<u8>);

impl Put<'_> {
    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn len(&mut self, len: usize) {
        self.u32(u32::try_from(len).unwrap_or(u32::MAX));
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.len(bytes.len());
        self.0.extend_from_slice(bytes);
    }

    fn str(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    fn os(&mut self, text: &OsString) {
        self.bytes(text.as_encoded_bytes());
    }

    fn tab(&mut self, tab: &TabDesc) {
        self.str(&tab.title);
        self.str(&tab.cwd);
        self.str(&tab.session);
        self.len(tab.panes.len());
        for pane in &tab.panes {
            self.str(pane);
        }
        self.0.push(u8::from(tab.pinned));
        self.0.push(u8::from(tab.active));
        self.0.push(tab.status);
        self.str(&tab.job);
        self.0.push(tab.notice_class);
        self.str(&tab.notice_title);
        self.str(&tab.notice_body);
        self.u64(tab.notice_at_ms);
    }

    fn size(&mut self, size: GridSize) {
        self.u16(size.rows);
        self.u16(size.cols);
        self.u16(size.cell_width);
        self.u16(size.cell_height);
    }

    fn palette(&mut self, palette: &Palette) {
        let colors =
            palette
                .ansi
                .iter()
                .chain([&palette.foreground, &palette.background, &palette.cursor]);
        for color in colors {
            self.0.extend_from_slice(&[color.r, color.g, color.b]);
        }
    }

    fn config(&mut self, config: &SessionConfig) {
        match &config.program {
            Program::LoginShell => self.0.push(0),
            Program::Command { program, args } => {
                self.0.push(1);
                self.os(&program.clone().into_os_string());
                self.len(args.len());
                for arg in args {
                    self.os(arg);
                }
            }
        }
        match &config.cwd {
            Some(cwd) => {
                self.0.push(1);
                self.os(&cwd.clone().into_os_string());
            }
            None => self.0.push(0),
        }
        self.size(config.size);
        self.u64(config.scrollback_lines as u64);
        self.len(config.env.len());
        for (key, value) in &config.env {
            self.os(key);
            self.os(value);
        }
        self.bytes(&config.replay);
        // Last, so a protocol-1 server stops reading before it.
        self.palette(&config.palette);
    }
}

struct Get<'a>(&'a [u8]);

impl Get<'_> {
    fn take(&mut self, count: usize) -> io::Result<&[u8]> {
        if self.0.len() < count {
            return Err(invalid("truncated frame"));
        }
        let (head, tail) = self.0.split_at(count);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().map_err(|_| invalid("u16"))?,
        ))
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| invalid("u32"))?,
        ))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| invalid("u64"))?,
        ))
    }

    fn len(&mut self) -> io::Result<usize> {
        usize::try_from(self.u32()?).map_err(|_| invalid("length"))
    }

    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.len()?;
        Ok(self.take(len)?.to_vec())
    }

    fn str(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?).map_err(|_| invalid("not UTF-8"))
    }

    fn os(&mut self) -> io::Result<OsString> {
        Ok(OsString::from_vec(self.bytes()?))
    }

    fn rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0).to_vec()
    }

    fn size(&mut self) -> io::Result<GridSize> {
        Ok(GridSize {
            rows: self.u16()?,
            cols: self.u16()?,
            cell_width: self.u16()?,
            cell_height: self.u16()?,
        })
    }

    fn color(&mut self) -> io::Result<Rgba> {
        let rgb = self.take(3)?;
        Ok(Rgba {
            r: rgb[0],
            g: rgb[1],
            b: rgb[2],
        })
    }

    /// `None` once the bytes run out: a peer from before the trailing fields sends fewer.
    fn opt<T>(&mut self, read: impl FnOnce(&mut Self) -> io::Result<T>) -> io::Result<Option<T>> {
        if self.0.is_empty() {
            return Ok(None);
        }
        read(self).map(Some)
    }

    /// A tab list, trying the newer shape (with each tab's `job` and notice) first
    /// and falling back to the old base-only shape when that does not consume the frame
    /// exactly: a server from before the extras sends no tail at all, and its next tab's
    /// first bytes must not be read as this tab's tail.
    fn tabs(&mut self) -> io::Result<Vec<TabDesc>> {
        let payload = self.0;
        let mut tailed = Get(payload);
        if let Ok(tabs) = tailed.tabs_from(true)
            && tailed.0.is_empty()
        {
            return Ok(tabs);
        }
        Get(payload).tabs_from(false)
    }

    fn tabs_from(&mut self, tail: bool) -> io::Result<Vec<TabDesc>> {
        let count = self.len()?;
        (0..count)
            .map(|_| self.tab(tail))
            .collect::<io::Result<_>>()
    }

    fn tab(&mut self, tail: bool) -> io::Result<TabDesc> {
        let title = self.str()?;
        let cwd = self.str()?;
        let session = self.str()?;
        let count = self.len()?;
        let panes = (0..count).map(|_| self.str()).collect::<io::Result<_>>()?;
        let pinned = self.u8()? != 0;
        let active = self.u8()? != 0;
        let status = self.u8()?;
        if !tail {
            return Ok(TabDesc {
                title,
                cwd,
                session,
                panes,
                pinned,
                active,
                status,
                job: String::new(),
                notice_class: 0,
                notice_title: String::new(),
                notice_body: String::new(),
                notice_at_ms: 0,
            });
        }
        let job = self.str()?;
        let notice_class = self.u8()?;
        if notice_class > 3 {
            return Err(invalid("notice class"));
        }
        let notice_title = self.str()?;
        let notice_body = self.str()?;
        let notice_at_ms = self.u64()?;
        Ok(TabDesc {
            title,
            cwd,
            session,
            panes,
            pinned,
            active,
            status,
            job,
            notice_class,
            notice_title,
            notice_body,
            notice_at_ms,
        })
    }

    /// A roster, trying the newer shape (each session's `job`) first and falling back
    /// to the old base-only shape when that does not consume the frame exactly.
    fn roster(&mut self) -> io::Result<Vec<SessionDesc>> {
        let payload = self.0;
        let mut tailed = Get(payload);
        if let Ok(descs) = tailed.roster_from(true)
            && tailed.0.is_empty()
        {
            return Ok(descs);
        }
        Get(payload).roster_from(false)
    }

    fn roster_from(&mut self, tail: bool) -> io::Result<Vec<SessionDesc>> {
        let count = self.len()?;
        (0..count)
            .map(|_| self.desc(tail))
            .collect::<io::Result<_>>()
    }

    fn desc(&mut self, tail: bool) -> io::Result<SessionDesc> {
        let id = self.str()?;
        let title = self.str()?;
        let cwd = self.str()?;
        let busy = self.u8()? != 0;
        let job = if tail { self.str()? } else { String::new() };
        Ok(SessionDesc {
            id,
            title,
            cwd,
            busy,
            job,
        })
    }

    fn adopt(&mut self) -> io::Result<AdoptRequest> {
        Ok(AdoptRequest {
            id: self.str()?,
            placement: self.u8()?,
        })
    }

    fn palette(&mut self) -> io::Result<Palette> {
        let mut ansi = [Rgba::default(); 16];
        for slot in &mut ansi {
            *slot = self.color()?;
        }
        Ok(Palette {
            ansi,
            foreground: self.color()?,
            background: self.color()?,
            cursor: self.color()?,
        })
    }

    fn config(&mut self) -> io::Result<SessionConfig> {
        let program = match self.u8()? {
            0 => Program::LoginShell,
            1 => {
                let program = PathBuf::from(self.os()?);
                let count = self.len()?;
                let args = (0..count).map(|_| self.os()).collect::<io::Result<_>>()?;
                Program::Command { program, args }
            }
            _ => return Err(invalid("program")),
        };
        let cwd = match self.u8()? {
            0 => None,
            _ => Some(PathBuf::from(self.os()?)),
        };
        let size = self.size()?;
        let scrollback_lines = usize::try_from(self.u64()?).map_err(|_| invalid("scrollback"))?;
        let count = self.len()?;
        let env = (0..count)
            .map(|_| Ok((self.os()?, self.os()?)))
            .collect::<io::Result<_>>()?;
        let replay = self.bytes()?;
        // A protocol-1 client sends none.
        let palette = if self.0.is_empty() {
            Palette::default()
        } else {
            self.palette()?
        };
        let mut config = SessionConfig::new(size);
        config.palette = palette;
        config.program = program;
        config.cwd = cwd;
        config.scrollback_lines = scrollback_lines;
        config.env = env;
        config.replay = replay;
        Ok(config)
    }
}

const OUTPUT_FLOOR: usize = OUTPUT_CHUNK * 4;

#[derive(Default)]
pub(crate) struct Outbox {
    buf: Vec<u8>,
    sent: usize,
}

impl Outbox {
    pub(crate) fn pending(&self) -> usize {
        self.buf.len() - self.sent
    }

    pub(crate) fn for_append(&mut self) -> &mut Vec<u8> {
        if self.sent >= OUTPUT_CHUNK && self.sent >= self.pending() {
            self.buf.drain(..self.sent);
            self.sent = 0;
        }
        &mut self.buf
    }

    pub(crate) fn flush(&mut self, stream: &mut impl Write) -> io::Result<()> {
        while self.sent < self.buf.len() {
            match stream.write(&self.buf[self.sent..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => self.sent += written,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err),
            }
        }
        self.buf.clear();
        self.sent = 0;
        if self.buf.capacity() > OUTPUT_FLOOR * 2 {
            self.buf.shrink_to(OUTPUT_FLOOR);
        }
        Ok(())
    }
}

/// Collects bytes from a non-blocking stream and cuts them into frames.
#[derive(Default)]
pub(crate) struct Inbox {
    buf: Vec<u8>,
    /// Where the next frame starts: frames are taken without moving what follows them.
    start: usize,
}

impl Inbox {
    /// Reads what `stream` has. `Ok(false)` once it is closed.
    pub(crate) fn fill(&mut self, stream: &mut impl Read) -> io::Result<bool> {
        // What is left is at most one partial frame.
        self.buf.drain(..self.start);
        self.start = 0;
        loop {
            match self.read_spare(stream) {
                Ok(0) => return Ok(false),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }

    /// Reads into the buffer's spare capacity: a frame is as small as 5 bytes and a zero-fill
    /// of the 64 KiB chunk per read was paid for all of them (DESIGN.md §14.4). How many
    /// bytes were read.
    #[expect(
        unsafe_code,
        reason = "the read initializes the tail it fills, and its count says how much"
    )]
    fn read_spare(&mut self, stream: &mut impl Read) -> io::Result<usize> {
        let filled = self.buf.len();
        self.buf.reserve(OUTPUT_CHUNK);
        // SAFETY: see the function's `expect`.
        let result = unsafe {
            let spare = self.buf.spare_capacity_mut();
            stream.read(std::slice::from_raw_parts_mut(
                spare.as_mut_ptr().cast::<u8>(),
                spare.len(),
            ))
        };
        if let Ok(read) = result {
            // SAFETY: the read initialized these `read` bytes at the tail.
            unsafe { self.buf.set_len(filled + read) };
        }
        result
    }

    /// The next complete frame, if one has arrived.
    pub(crate) fn next(&mut self) -> io::Result<Option<Frame>> {
        match self.next_raw()? {
            Some((kind, payload)) => Frame::decode(kind, payload).map(Some),
            None => Ok(None),
        }
    }

    /// The next complete frame's kind and payload, borrowed: output is parsed straight
    /// from here, without a copy.
    pub(crate) fn next_raw(&mut self) -> io::Result<Option<(u8, &[u8])>> {
        let Some(header) = self.buf.get(self.start..self.start + 5) else {
            return Ok(None);
        };
        let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        if len == 0 || len > MAX_FRAME {
            return Err(invalid("frame length"));
        }
        let end = self.start + 4 + len;
        if self.buf.len() < end {
            return Ok(None);
        }
        let (kind, payload) = (self.buf[self.start + 4], self.start + 5..end);
        self.start = end;
        Ok(Some((kind, &self.buf[payload])))
    }
}

/// Kind of [`Frame::Output`], which the hot path encodes and decodes in place.
pub(crate) const OUTPUT: u8 = 14;

/// Appends an output frame for `bytes`, as `Frame::Output(bytes.to_vec()).encode` would.
pub(crate) fn encode_output(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len() + 1).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.push(OUTPUT);
    out.extend_from_slice(bytes);
}

/// Writes one frame to a blocking stream.
pub(crate) fn send(stream: &mut impl Write, frame: &Frame) -> io::Result<()> {
    let mut out = Vec::new();
    frame.encode(&mut out);
    stream.write_all(&out)
}

/// Writes a `PublishTabs` frame. `legacy` leaves out the trailing `job` and notice
/// fields, for a session server from before them: that server's decoder reads one base
/// record at a time, so it would take one tab's extras for the next tab's first field.
/// The tabs' titles, folders, order and status still arrive whole.
pub(crate) fn send_tabs(stream: &mut impl Write, tabs: &[TabDesc], legacy: bool) -> io::Result<()> {
    if !legacy {
        return send(stream, &Frame::PublishTabs(tabs.to_vec()));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&[0; 4]);
    out.push(Frame::PublishTabs(Vec::new()).kind());
    let mut put = Put(&mut out);
    put.len(tabs.len());
    for tab in tabs {
        put.str(&tab.title);
        put.str(&tab.cwd);
        put.str(&tab.session);
        put.len(tab.panes.len());
        for pane in &tab.panes {
            put.str(pane);
        }
        put.0.push(u8::from(tab.pinned));
        put.0.push(u8::from(tab.active));
        put.0.push(tab.status);
    }
    let len = u32::try_from(out.len() - 4).unwrap_or(u32::MAX);
    out[..4].copy_from_slice(&len.to_le_bytes());
    stream.write_all(&out)
}

/// Reads one frame from a blocking stream; `None` if it closed first.
pub(crate) fn receive(stream: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut header = [0; 4];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let len = u32::from_le_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(invalid("frame length"));
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body)?;
    Frame::decode(body[0], &body[1..]).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(frame: &Frame) -> Frame {
        let mut out = Vec::new();
        frame.encode(&mut out);
        let mut inbox = Inbox { buf: out, start: 0 };
        inbox.next().unwrap().unwrap()
    }

    fn tab(status: u8) -> TabDesc {
        TabDesc {
            title: "build".into(),
            cwd: "~/code/kil".into(),
            session: "a-2".into(),
            panes: vec!["a-1".into(), "a-2".into()],
            pinned: true,
            active: false,
            status,
            job: "cargo".into(),
            notice_class: 2,
            notice_title: "build failed".into(),
            notice_body: "error: could not compile".into(),
            notice_at_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn frames_should_round_trip() {
        let size = GridSize {
            rows: 30,
            cols: 100,
            cell_width: 8,
            cell_height: 16,
        };
        let mut config = SessionConfig::new(size);
        config.program = Program::Command {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo 中".into()],
        };
        config.cwd = Some("/tmp".into());
        config.env = vec![("A".into(), "b".into())];
        config.replay = b"\x1b[31mold".to_vec();
        config.palette.background = Rgba { r: 1, g: 2, b: 3 };
        let palette = config.palette.clone();
        let frames = [
            Frame::Hello { protocol: PROTOCOL },
            Frame::Spawn {
                id: "a-1".into(),
                config,
            },
            Frame::Sessions(vec!["a-1".into(), "b-2".into()]),
            Frame::Attached(Identity {
                pid: 42,
                start_sec: 1,
                start_usec: 2,
                tty: 3,
                size,
            }),
            Frame::Output(b"\x00\xff".to_vec()),
            Frame::Exited(ExitStatus::from_raw(3 << 8)),
            Frame::Close,
            Frame::Palette(palette),
            Frame::Watchers,
            Frame::Watching(vec!["a-1".into()]),
            Frame::Remote,
            Frame::Controllers,
            Frame::Controlling(vec!["a-1".into()]),
            Frame::Describe,
            Frame::Roster(vec![
                SessionDesc {
                    id: "a-1".into(),
                    title: "killi".into(),
                    cwd: "/Users/me/code/kil".into(),
                    busy: true,
                    job: "cargo".into(),
                },
                SessionDesc {
                    id: "b-2".into(),
                    title: String::new(),
                    cwd: String::new(),
                    busy: false,
                    job: String::new(),
                },
            ]),
            Frame::PublishTabs(vec![tab(1)]),
            Frame::DescribeTabs,
            Frame::Tabs(vec![tab(3)]),
            Frame::Tabs(vec![TabDesc {
                job: String::new(),
                notice_class: 0,
                notice_title: String::new(),
                notice_body: String::new(),
                notice_at_ms: 0,
                ..tab(0)
            }]),
            Frame::Adopt(AdoptRequest {
                id: "p-1".into(),
                placement: 2,
            }),
            Frame::AdoptQueued,
            Frame::PendingAdopts,
            Frame::Adopts(vec![
                AdoptRequest {
                    id: "p-1".into(),
                    placement: 0,
                },
                AdoptRequest {
                    id: "p-2".into(),
                    placement: 1,
                },
            ]),
            Frame::Adopts(Vec::new()),
        ];
        for frame in frames {
            assert_eq!(round_trip(&frame), frame);
        }
    }

    #[test]
    fn old_base_only_multi_record_frames_should_decode_whole() {
        // Two tabs in the pre-extras shape: title, cwd, session, panes, pinned, active,
        // status, and nothing after.
        let mut payload = 2_u32.to_le_bytes().to_vec();
        for (title, session) in [("one", "a-1"), ("two", "a-2")] {
            wire_str(&mut payload, title);
            wire_str(&mut payload, "~/code");
            wire_str(&mut payload, session);
            payload.extend_from_slice(&1_u32.to_le_bytes());
            wire_str(&mut payload, session);
            payload.extend_from_slice(&[0, 0, 1]);
        }
        let Ok(Frame::Tabs(tabs)) = Frame::decode(26, &payload) else {
            panic!("tabs decode")
        };
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].title, "one");
        assert_eq!(tabs[1].title, "two");
        assert!(tabs.iter().all(|t| t.job.is_empty() && t.notice_class == 0));

        // Two sessions in the pre-extras roster shape.
        let mut payload = 2_u32.to_le_bytes().to_vec();
        for (id, title) in [("a-1", "zsh"), ("a-2", "killi")] {
            wire_str(&mut payload, id);
            wire_str(&mut payload, title);
            wire_str(&mut payload, "/tmp");
            payload.push(1);
        }
        let Ok(Frame::Roster(descs)) = Frame::decode(23, &payload) else {
            panic!("roster decode")
        };
        assert_eq!(descs.len(), 2);
        assert_eq!(descs[0].id, "a-1");
        assert_eq!(descs[1].id, "a-2");
        assert!(descs.iter().all(|d| d.job.is_empty()));
    }

    #[test]
    fn legacy_publish_should_encode_the_base_fields_only() {
        let tabs = vec![tab(1)];
        let mut legacy = Vec::new();
        send_tabs(&mut legacy, &tabs, true).unwrap();
        let mut full = Vec::new();
        send_tabs(&mut full, &tabs, false).unwrap();
        assert!(legacy.len() < full.len(), "legacy omits the extras");
        let mut get = Get(&legacy[5..]);
        let decoded = get.tabs_from(false).unwrap();
        assert!(get.0.is_empty());
        assert_eq!(decoded[0].title, tabs[0].title);
        assert_eq!(decoded[0].session, tabs[0].session);
        assert_eq!(decoded[0].status, tabs[0].status);
        assert!(decoded[0].job.is_empty() && decoded[0].notice_class == 0);
        let Ok(Frame::PublishTabs(back)) = Frame::decode(24, &legacy[5..]) else {
            panic!("publish decode")
        };
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].title, tabs[0].title);
        assert!(back[0].job.is_empty());
    }

    /// A `str` on the wire: `u32` byte length, then the bytes.
    fn wire_str(out: &mut Vec<u8>, text: &str) {
        out.extend_from_slice(&u32::try_from(text.len()).unwrap().to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }

    #[test]
    fn descriptions_from_an_older_peer_should_decode_with_the_new_fields_empty() {
        // A tab as an app from before `job` and the notice sent it: title, cwd, session,
        // panes, pinned, active, status — and nothing after.
        let mut old_tab = Vec::new();
        wire_str(&mut old_tab, "build");
        wire_str(&mut old_tab, "~/code/kil");
        wire_str(&mut old_tab, "a-2");
        old_tab.extend_from_slice(&2_u32.to_le_bytes());
        wire_str(&mut old_tab, "a-1");
        wire_str(&mut old_tab, "a-2");
        old_tab.extend_from_slice(&[1, 0, 1]);
        let mut payload = 1_u32.to_le_bytes().to_vec();
        payload.extend_from_slice(&old_tab);
        assert_eq!(
            Frame::decode(26, &payload).unwrap(),
            Frame::Tabs(vec![TabDesc {
                job: String::new(),
                notice_class: 0,
                notice_title: String::new(),
                notice_body: String::new(),
                notice_at_ms: 0,
                ..tab(1)
            }])
        );

        // A session as a server from before `job` sent it: id, title, cwd, busy.
        let mut old_roster = 1_u32.to_le_bytes().to_vec();
        wire_str(&mut old_roster, "a-1");
        wire_str(&mut old_roster, "killi");
        wire_str(&mut old_roster, "/tmp");
        old_roster.push(1);
        let desc = SessionDesc {
            id: "a-1".into(),
            title: "killi".into(),
            cwd: "/tmp".into(),
            busy: true,
            job: String::new(),
        };
        assert_eq!(
            Frame::decode(23, &old_roster).unwrap(),
            Frame::Roster(vec![desc])
        );
    }

    #[test]
    fn encode_output_should_match_the_frame() {
        let (mut direct, mut framed) = (Vec::new(), Vec::new());
        encode_output(&mut direct, b"abc");
        Frame::Output(b"abc".to_vec()).encode(&mut framed);
        assert_eq!(direct, framed);
    }

    #[test]
    fn partial_flushes_should_not_move_the_tail_of_a_large_paste() {
        let (mut stream, mut reader) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut out = Outbox::default();
        let mut inbox = Inbox::default();
        for byte in 0..64 {
            Frame::Input(vec![byte; OUTPUT_CHUNK]).encode(out.for_append());
        }
        let end = out.buf.as_ptr_range().end;
        for _ in 0..2 {
            let pending = out.pending();
            out.flush(&mut stream).unwrap();
            assert!((1..pending).contains(&out.pending()));
            assert_eq!(out.buf.as_ptr_range().end, end);
            inbox.fill(&mut reader).unwrap();
        }
        out.flush(&mut inbox.buf).unwrap();
        assert_eq!(out.pending(), 0);
        assert!(out.buf.capacity() <= 256 << 10);
        for byte in 0..64 {
            assert_eq!(
                inbox.next().unwrap(),
                Some(Frame::Input(vec![byte; OUTPUT_CHUNK]))
            );
        }
        assert_eq!(inbox.next().unwrap(), None);
    }

    #[test]
    fn inbox_should_wait_for_a_whole_frame() {
        let mut out = Vec::new();
        Frame::Input(b"abc".to_vec()).encode(&mut out);
        let mut inbox = Inbox {
            buf: out[..out.len() - 1].to_vec(),
            start: 0,
        };
        assert_eq!(inbox.next().unwrap(), None);
    }
}
