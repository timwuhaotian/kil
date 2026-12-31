//! Kil ▸ Settings…: a separate window that edits `config.toml` one key at a time
//! (DESIGN.md §9). Each change is written, then applied by the same reload that runs when
//! the terminal window regains focus.

use std::{fs, sync::Arc, time::Duration};

use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, ClickEvent, Context, Div, ElementId, Entity,
    FocusHandle, Focusable, Hsla, ImageSource, KeyBinding, Keystroke, MouseButton, MouseDownEvent,
    PathPromptOptions, RenderImage, SharedString, Stateful, Subscription, Task, TitlebarOptions,
    Window, WindowBounds, WindowOptions, actions, div, img, point, prelude::*, px, size,
};
use kil_remote::DeviceInfo;

use crate::{
    config,
    keymap::{self, Command},
    qr,
    remote::Remote,
    settings::{MAX_SCROLLBACK_LINES, Settings, abbreviate_home, config_dir, expand_home},
    text_field::{FieldEvent, TextField},
    theme::{Theme, ThemeName, hsla},
    update, workspace,
};

actions!(settings_window, [CloseWindow]);

const TITLEBAR: f32 = 40.;

pub fn bindings() -> Vec<KeyBinding> {
    vec![KeyBinding::new("cmd-w", CloseWindow, Some("Settings"))]
}

/// Opens the window, or brings the open one forward.
pub fn open(cx: &mut App) {
    if let Some(open) = cx
        .windows()
        .iter()
        .find_map(AnyWindowHandle::downcast::<SettingsWindow>)
    {
        let _ = open.update(cx, |_, window, _| window.activate_window());
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(460.), px(700.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("Settings".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(13.))),
        }),
        is_resizable: false,
        is_minimizable: false,
        ..Default::default()
    };
    let opened = cx.open_window(options, |window, cx| {
        cx.new(|cx| {
            let this = SettingsWindow::new(window, cx);
            window.focus(&this.focus_handle);
            this
        })
    });
    if let Err(err) = opened {
        log::error!("failed to open settings: {err:#}");
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent UI flags: settings recording, update check, and the remote panel's state"
)]
pub struct SettingsWindow {
    focus_handle: FocusHandle,
    /// What `config.toml` holds, not the live font zoom.
    file: Settings,
    font_family: Entity<TextField>,
    scrollback: Entity<TextField>,
    directory: Entity<TextField>,
    tunnel_hostname: Entity<TextField>,
    tunnel_token: Entity<TextField>,
    /// `keymap.toml` resolved over the defaults: which keys run which command.
    keys: Vec<(String, Command)>,
    /// The command whose next keypress is being recorded.
    recording: Option<Command>,
    /// Swallows every keypress while recording, so `cmd-w` is read and not acted on.
    recorder: Option<Subscription>,
    /// Last problem reading or writing the file.
    error: Option<SharedString>,
    /// Check Now is waiting on its update check.
    checking_update: bool,
    remote_qr: Option<Arc<RenderImage>>,
    /// The code the QR bitmap shows; `None` once every pairing code is spent.
    remote_code: Option<String>,
    remote_fingerprint: Option<String>,
    remote_public: bool,
    /// The bridge was ready and its device list read at least once.
    remote_ready: bool,
    /// The paired phones, as the bridge lists them (never their verifiers).
    remote_devices: Vec<DeviceInfo>,
    /// A problem with the last Add device / Revoke click, shown under the panel.
    remote_notice: Option<SharedString>,
    remote_error: Option<SharedString>,
    /// The Remote section's warning, set when the QR lands: the session server
    /// is from before the presence frames, so it marks no pane.
    remote_warning: Option<&'static str>,
    /// The loop that watches the bridge while it runs; dropped with the bridge.
    remote_task: Option<Task<()>>,
    /// Whether the watch loop is still running; it ends with the window or an error.
    remote_watching: bool,
    /// The QR's render, on a background executor; dropped with the bridge.
    remote_qr_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (file, error) = match config::read_settings() {
            Ok(file) => (file, None),
            Err(err) => (cx.global::<Settings>().clone(), Some(err.into())),
        };
        let font_family = cx.new(|cx| TextField::new(&file.font_family, window, cx));
        let scrollback =
            cx.new(|cx| TextField::new(&file.scrollback_lines.to_string(), window, cx));
        let directory = cx.new(|cx| TextField::new(&shown_directory(&file), window, cx));
        let tunnel_hostname = cx.new(|cx| {
            TextField::new(
                file.tunnel_hostname.as_deref().unwrap_or_default(),
                window,
                cx,
            )
        });
        let tunnel_token = cx
            .new(|cx| TextField::new(file.tunnel_token.as_deref().unwrap_or_default(), window, cx));
        let mut subscriptions = vec![
            cx.subscribe_in(&font_family, window, Self::font_family_edited),
            cx.subscribe_in(&scrollback, window, Self::scrollback_edited),
            cx.subscribe_in(&directory, window, Self::directory_edited),
            cx.subscribe_in(&tunnel_hostname, window, Self::tunnel_hostname_edited),
            cx.subscribe_in(&tunnel_token, window, Self::tunnel_token_edited),
        ];
        // A field taking focus stands recording down: the next keystroke is typed text.
        for field in [
            &font_family,
            &scrollback,
            &directory,
            &tunnel_hostname,
            &tunnel_token,
        ] {
            subscriptions.push(cx.on_focus(&field.focus_handle(cx), window, |this, _, cx| {
                this.cancel_recording(cx);
            }));
        }
        let remote_public = file.remote_public;
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            file,
            font_family,
            scrollback,
            directory,
            tunnel_hostname,
            tunnel_token,
            keys: Vec::new(),
            recording: None,
            recorder: None,
            error,
            checking_update: false,
            remote_qr: None,
            remote_code: None,
            remote_fingerprint: None,
            remote_public,
            remote_ready: false,
            remote_devices: Vec::new(),
            remote_notice: None,
            remote_error: None,
            remote_warning: None,
            remote_task: None,
            remote_watching: false,
            remote_qr_task: None,
            _subscriptions: subscriptions,
        };
        this.load_keys();
        // A panel opened on an auto-started bridge shows its state and QR.
        if cx.global::<Remote>().on() {
            this.remote_watch(window, cx);
        }
        this
    }

    fn write(&mut self, key: &str, value: &toml::Value, cx: &mut Context<Self>) {
        self.cancel_recording(cx);
        self.applied(config::write_setting(key, value), cx);
    }

    fn applied(&mut self, written: Result<Settings, String>, cx: &mut Context<Self>) {
        match written {
            Ok(file) => {
                self.file = file;
                self.error = None;
                workspace::reload_config(cx);
            }
            Err(err) => self.error = Some(err.into()),
        }
        cx.notify();
    }

    fn font_family_edited(
        &mut self,
        field: &Entity<TextField>,
        event: &FieldEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let FieldEvent::Confirmed(text) = event else {
            return;
        };
        match text.trim() {
            "" => self.error = Some("Font family can't be empty.".into()),
            family => self.write("font_family", &family.into(), cx),
        }
        let shown = self.file.font_family.clone();
        field.update(cx, |field, cx| field.set_text(&shown, cx));
    }

    fn scrollback_edited(
        &mut self,
        field: &Entity<TextField>,
        event: &FieldEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let FieldEvent::Confirmed(text) = event else {
            return;
        };
        match text.trim().parse::<usize>() {
            Ok(lines) => {
                let lines = i64::try_from(lines.min(MAX_SCROLLBACK_LINES)).unwrap_or(i64::MAX);
                self.write("scrollback_lines", &lines.into(), cx);
            }
            Err(_) => self.error = Some("Scrollback is a whole number of lines.".into()),
        }
        let shown = self.file.scrollback_lines.to_string();
        field.update(cx, |field, cx| field.set_text(&shown, cx));
    }

    /// Saves `dir` as where new tabs open; `None` clears it.
    fn set_directory(&mut self, dir: Option<&std::path::Path>, cx: &mut Context<Self>) {
        match dir {
            None => self.write("default_directory", &"".into(), cx),
            // A relative dir would resolve against wherever Kil was launched, not the home
            // it was typed in front of.
            Some(dir) if !dir.is_absolute() => {
                self.error = Some(format!("Use an absolute path or ~/…: {}", dir.display()).into());
            }
            Some(dir) if dir.is_dir() => {
                self.write("default_directory", &abbreviate_home(dir).into(), cx);
            }
            Some(dir) if dir.exists() => {
                self.error = Some(format!("Not a folder: {}", dir.display()).into());
            }
            Some(dir) => self.error = Some(format!("No such folder: {}", dir.display()).into()),
        }
        let shown = shown_directory(&self.file);
        self.directory
            .update(cx, |field, cx| field.set_text(&shown, cx));
    }

    fn tunnel_hostname_edited(
        &mut self,
        field: &Entity<TextField>,
        event: &FieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tunnel_edited("tunnel_hostname", field, event, window, cx);
    }

    fn tunnel_token_edited(
        &mut self,
        field: &Entity<TextField>,
        event: &FieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tunnel_edited("tunnel_token", field, event, window, cx);
    }

    fn tunnel_edited(
        &mut self,
        key: &'static str,
        field: &Entity<TextField>,
        event: &FieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let FieldEvent::Confirmed(text) = event else {
            return;
        };
        let value = text.trim();
        self.write(key, &value.into(), cx);
        let shown = match key {
            "tunnel_hostname" => self.file.tunnel_hostname.clone(),
            _ => self.file.tunnel_token.clone(),
        }
        .unwrap_or_default();
        field.update(cx, |field, cx| field.set_text(&shown, cx));
        if self.error.is_none() && self.remote_public && cx.global::<Remote>().on() {
            self.remote_restart(window, cx, false);
        }
    }

    fn directory_edited(
        &mut self,
        _: &Entity<TextField>,
        event: &FieldEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let FieldEvent::Confirmed(text) = event {
            self.set_directory(expand_home(text).as_deref(), cx);
        }
    }

    fn choose_directory(cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| this.set_directory(Some(&dir), cx));
            }
        })
        .detach();
    }

    /// Every chord `command` runs on now, resolved from `keymap.toml` over the defaults.
    fn keys_for(&self, command: Command) -> Vec<&str> {
        chords_in(&self.keys, command)
    }

    /// `keymap.toml` resolved over the defaults; bad entries show in the error line.
    fn load_keys(&mut self) {
        match config::read_keymap() {
            Ok(text) => {
                let (keys, errors) = keymap::resolve(text.as_deref());
                self.keys = keys;
                if !errors.is_empty() {
                    let problems = errors
                        .iter()
                        .map(|err| format!("keymap.toml: {}: {}", err.key, err.reason))
                        .collect::<Vec<_>>()
                        .join("; ");
                    self.error = Some(problems.into());
                }
            }
            Err(err) => self.error = Some(err.into()),
        }
    }

    /// Rewrites `keymap.toml` with `edit`, then shows and applies what it now holds.
    fn write_keymap(&mut self, edit: impl FnOnce(&str) -> String, cx: &mut Context<Self>) {
        match config::update_keymap(edit) {
            Ok(()) => {
                self.error = None;
                self.load_keys();
                workspace::reload_config(cx);
            }
            Err(err) => self.error = Some(err.into()),
        }
        cx.notify();
    }

    /// Waits for a keypress and saves it as `command`'s shortcut. Keys are read, not acted
    /// on, so `cmd-w` can be recorded without closing the window. Clicking the row that is
    /// already listening puts it back.
    fn record(&mut self, command: Command, cx: &mut Context<Self>) {
        if self.recording == Some(command) {
            self.recording = None;
            self.recorder = None;
            cx.notify();
            return;
        }
        self.recording = Some(command);
        self.recorder = Some(cx.intercept_keystrokes(|event, window, cx| {
            // Only this window's keys are swallowed; a terminal keeps its typing.
            if let Some(handle) = window.window_handle().downcast::<SettingsWindow>() {
                let keystroke = event.keystroke.clone();
                let _ = handle.update(cx, |this, _, cx| this.recorded(&keystroke, cx));
                cx.stop_propagation();
            }
        }));
        cx.notify();
    }

    /// Stands down from recording: a field took focus, or another control ran.
    fn cancel_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording.take().is_some() {
            self.recorder = None;
            cx.notify();
        }
    }

    /// A key arrived while recording.
    fn recorded(&mut self, event: &Keystroke, cx: &mut Context<Self>) {
        let Some(command) = self.recording else {
            return;
        };
        // Escape backs out instead of binding.
        if event.key == "escape" {
            self.recording = None;
            self.recorder = None;
            cx.notify();
            return;
        }
        // A modifier on its own arrives as a keystroke of its own; the shortcut is the key
        // pressed with it.
        let Some(keys) = keymap::keystroke_of(event) else {
            return;
        };
        // Bare keys would fire while typing; only function keys may stand alone. Recording
        // stays armed, so the next press can be the chord meant.
        if !event.modifiers.modified() && !is_function_key(&event.key) {
            self.error = Some(
                format!(
                    "{} needs ⌘, ⌃, ⌥ or ⇧ — bare keys can't be shortcuts.",
                    keymap::display(&keys)
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.recording = None;
        self.recorder = None;
        let taken = self
            .keys
            .iter()
            .find(|(bound, other)| bound == &keys && *other != command)
            .map(|(_, other)| *other);
        match taken {
            Some(taken) => {
                self.error = Some(
                    format!("{} is already {}.", keymap::display(&keys), taken.title()).into(),
                );
                cx.notify();
            }
            None => self.write_keymap(|text| keymap::rebind(text, command, &keys), cx),
        }
    }

    /// Drops the user's shortcut, so the default runs again.
    fn reset_key(&mut self, command: Command, cx: &mut Context<Self>) {
        self.recording = None;
        self.recorder = None;
        self.write_keymap(|text| keymap::clear_command(text, command), cx);
    }

    fn step_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let size = (f32::from(self.file.font_size) + delta).clamp(6., 72.);
        self.write("font_size", &f64::from(size).into(), cx);
    }

    fn step_sidebar_opacity(&mut self, up: bool, cx: &mut Context<Self>) {
        let opacity = step_percent(sidebar_opacity(&self.file), up);
        self.write("sidebar_opacity", &f64::from(opacity).into(), cx);
    }

    fn unset(&mut self, key: &str, cx: &mut Context<Self>) {
        self.cancel_recording(cx);
        self.applied(config::unset_setting(key), cx);
    }

    fn open_folder(&mut self, cx: &mut Context<Self>) {
        self.cancel_recording(cx);
        match config_dir() {
            None => self.error = Some("No home directory.".into()),
            Some(dir) => match fs::create_dir_all(&dir) {
                Ok(()) => cx.open_with_system(&dir),
                Err(err) => self.error = Some(format!("{}: {err}", dir.display()).into()),
            },
        }
        cx.notify();
    }
}

/// The sidebar opacity in effect: the file's, else the theme's.
fn sidebar_opacity(file: &Settings) -> f32 {
    file.sidebar_opacity
        .unwrap_or_else(|| Theme::named(file.theme).sidebar_bg.a)
}

/// `opacity` moved one 5 % step up or down to a multiple of 5 %, within 0–1: the themes'
/// own 72 % steps to 75 % or 70 %, not 77 % or 67 %.
fn step_percent(opacity: f32, up: bool) -> f32 {
    let percent = (opacity * 100.).round();
    let stepped = if up {
        (percent / 5.).floor() * 5. + 5.
    } else {
        (percent / 5.).ceil() * 5. - 5.
    };
    (stepped / 100.).clamp(0., 1.)
}

/// Whether `key` is a function key, the only bare keys shortcuts may use.
fn is_function_key(key: &str) -> bool {
    matches!(
        key,
        "f1" | "f2"
            | "f3"
            | "f4"
            | "f5"
            | "f6"
            | "f7"
            | "f8"
            | "f9"
            | "f10"
            | "f11"
            | "f12"
            | "f13"
            | "f14"
            | "f15"
            | "f16"
            | "f17"
            | "f18"
            | "f19"
            | "f20"
    )
}

/// Every chord in `table` running `command`, in the table's order.
fn chords_in(table: &[(String, Command)], command: Command) -> Vec<&str> {
    table
        .iter()
        .filter(|(_, bound)| *bound == command)
        .map(|(keys, _)| keys.as_str())
        .collect()
}

/// The default directory as typed in the field: `~` for home, empty for none.
fn shown_directory(file: &Settings) -> String {
    file.default_directory
        .as_deref()
        .map(abbreviate_home)
        .unwrap_or_default()
}

/// A theme's card: its background, its accent and a run of its ANSI colors.
fn swatch(name: ThemeName, chosen: bool, c: Colors) -> Stateful<Div> {
    let theme = Theme::named(name);
    let strip = [1, 2, 3, 4, 5, 6].map(|index| {
        div()
            .size(px(7.))
            .rounded_full()
            .bg(hsla(theme.terminal.ansi[index]))
    });
    div()
        .id(name.key())
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .cursor_pointer()
        .child(
            div()
                .id(ElementId::Name(
                    format!("swatch-card-{}", name.key()).into(),
                ))
                .w(px(64.))
                .h(px(44.))
                .p(px(7.))
                .flex()
                .flex_col()
                .justify_between()
                .rounded_md()
                .border_2()
                .border_color(if chosen { c.accent } else { c.field_border })
                .hover(|style| style.border_color(c.accent))
                .active(|style| style.bg(pressed(theme.terminal_bg)))
                .bg(theme.terminal_bg)
                .child(div().w(px(26.)).h(px(4.)).rounded_full().bg(theme.accent))
                .child(div().flex().gap(px(1.)).children(strip)),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(if chosen { c.text } else { c.muted })
                .child(name.label()),
        )
}

/// Theme colors copied out so `cx` stays free for listeners while rendering.
#[derive(Clone, Copy)]
pub struct Colors {
    pub bg: Hsla,
    pub card: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub hover: Hsla,
    pub off: Hsla,
    pub accent: Hsla,
    pub divider: Hsla,
    pub field_border: Hsla,
    pub error: Hsla,
}

impl Colors {
    pub fn of(theme: &Theme) -> Self {
        Self {
            bg: theme.terminal_bg,
            card: theme.sidebar_hover,
            text: theme.sidebar_text,
            muted: theme.sidebar_muted,
            hover: theme.sidebar_selected,
            off: theme.sidebar_selected,
            accent: theme.accent,
            divider: theme.divider,
            field_border: theme.field_border,
            error: hsla(theme.terminal.ansi[9]),
        }
    }
}

fn section(title: &'static str, c: Colors, rows: Vec<AnyElement>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .px_1()
                .text_size(px(11.))
                .text_color(c.muted)
                .child(title),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .px_3()
                .rounded_lg()
                .bg(c.card)
                .children(rows),
        )
}

/// `color` a step darker, for pressed controls.
fn pressed(color: Hsla) -> Hsla {
    Hsla {
        l: (color.l - 0.07).max(0.),
        ..color
    }
}

/// A short status line under the QR or device list.
fn remote_message(text: impl Into<SharedString>, color: Hsla) -> AnyElement {
    div()
        .py_1()
        .text_size(px(11.))
        .text_color(color)
        .child(text.into())
        .into_any_element()
}

/// The Remote section's warning when the session server is too old to report a
/// phone: `None` when it reports one. Pure, so the mapping is unit-tested
/// without a server.
fn stale_server_warning(stale: bool) -> Option<&'static str> {
    stale.then_some(
        "Kil's session server is from an older Kil, so a phone won't be marked on your panes. \
         Kil ▸ Restart brings up the new server.",
    )
}

/// `name · paired <date> · online` (or `last seen <relative>`) for a paired device row.
fn device_line(device: &DeviceInfo, now: u64) -> String {
    let status = if device.online {
        "online".to_owned()
    } else {
        format!("last seen {}", relative_time(device.last_seen_at, now))
    };
    format!(
        "{} · paired {} · {status}",
        device.name,
        format_date(device.created_at)
    )
}

/// A unix timestamp in seconds as `YYYY-MM-DD` (UTC); "unknown" for 0.
fn format_date(unix: u64) -> String {
    if unix == 0 {
        return "unknown".to_owned();
    }
    let days = i64::try_from(unix / 86_400).unwrap_or(i64::MAX);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Days since 1970-01-01 to `(year, month, day)` (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// `at` (unix seconds) relative to `now`: never, just now, 5m ago, 3h ago, 2d ago.
fn relative_time(at: u64, now: u64) -> String {
    if at == 0 {
        return "never".to_owned();
    }
    let elapsed = now.saturating_sub(at);
    match elapsed {
        0..=59 => "just now".to_owned(),
        60..=3_599 => format!("{}m ago", elapsed / 60),
        3_600..=86_399 => format!("{}h ago", elapsed / 3_600),
        _ => format!("{}d ago", elapsed / 86_400),
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A settings row; clicking `label_for`'s label focuses its field.
fn row(
    label: &'static str,
    hint: Option<&'static str>,
    c: Colors,
    label_for: Option<FocusHandle>,
    control: impl IntoElement,
) -> AnyElement {
    div()
        .h(px(44.))
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(match label_for {
                    Some(handle) => div()
                        .truncate()
                        .child(label)
                        .id(ElementId::Name(format!("label-{label}").into()))
                        .cursor_pointer()
                        .on_click(move |_, window, _| {
                            window.focus(&handle);
                        })
                        .into_any_element(),
                    None => div().truncate().child(label).into_any_element(),
                })
                .children(hint.map(|hint| {
                    div()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(c.muted)
                        .child(hint)
                })),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    c: Colors,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(24.))
        .min_w(px(24.))
        .px_2()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .border_1()
        .border_color(c.field_border)
        .cursor_pointer()
        .hover(|style| style.bg(c.hover).border_color(c.accent))
        .active(|style| style.bg(pressed(c.hover)))
        .child(label.into())
}

/// A command and its shortcuts. The key box is a button: press it, then press the keys.
/// The box is fixed-width, so "Press keys…" never moves the rows around it.
fn key_row(
    command: Command,
    keys: &[&str],
    changed: bool,
    recording: Option<Command>,
    c: Colors,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let name = command.key();
    let listening = recording == Some(command);
    let shown = if keys.is_empty() {
        "None".to_owned()
    } else {
        keys.iter()
            .map(|keys| keymap::display(keys))
            .collect::<Vec<_>>()
            .join(" / ")
    };
    let keys_box = div()
        .id(ElementId::Name(format!("keys-{name}").into()))
        .h(px(22.))
        .w(px(96.))
        .px_2()
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .rounded_md()
        .border_1()
        .border_color(if listening { c.accent } else { c.field_border })
        .cursor_pointer()
        .hover(|style| style.bg(c.hover).border_color(c.accent))
        .active(|style| style.bg(pressed(c.hover)))
        .text_size(px(12.))
        .text_color(if changed { c.accent } else { c.text })
        .child(if listening {
            "Press keys…".to_owned()
        } else {
            shown
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.record(command, cx)));
    let reset = button(ElementId::Name(format!("reset-{name}").into()), "Reset", c)
        .text_size(px(11.))
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.reset_key(command, cx)));
    div()
        .h(px(32.))
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .child(command.title()),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .child(keys_box)
                .child(
                    div()
                        .w(px(48.))
                        .flex()
                        .justify_end()
                        .when(changed, |row| row.child(reset)),
                ),
        )
        .into_any_element()
}

fn toggle(id: &'static str, on: bool, c: Colors) -> Stateful<Div> {
    let track = if on { c.accent } else { c.off };
    div()
        .id(id)
        .w(px(34.))
        .h(px(20.))
        .p(px(1.))
        .flex()
        .rounded_full()
        .cursor_pointer()
        .border_1()
        .border_color(if on { c.accent } else { c.field_border })
        .hover(|style| style.border_color(c.accent))
        .active(|style| style.bg(pressed(track)))
        .bg(track)
        .when(on, Styled::justify_end)
        .child(
            div()
                .size(px(16.))
                .rounded_full()
                .bg(crate::theme::on_accent()),
        )
}

fn field_box(field: &Entity<TextField>, width: f32, window: &Window, c: Colors, cx: &App) -> Div {
    let focused = field.focus_handle(cx).is_focused(window);
    div()
        .w(px(width))
        .h(px(26.))
        .px_2()
        .flex()
        .items_center()
        .rounded_md()
        .border_1()
        .border_color(if focused { c.accent } else { c.field_border })
        .bg(c.bg)
        .child(field.clone())
}

impl SettingsWindow {
    fn font_rows(&self, c: Colors, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let file = &self.file;
        vec![
            row(
                "Family",
                None,
                c,
                Some(self.font_family.focus_handle(cx)),
                field_box(&self.font_family, 180., window, c, cx),
            ),
            row(
                "Size",
                None,
                c,
                None,
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(button("font-smaller", "−", c).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.step_font_size(-1., cx)),
                    ))
                    .child(
                        div()
                            .w(px(40.))
                            .flex()
                            .justify_center()
                            .child(f32::from(file.font_size).to_string()),
                    )
                    .child(button("font-bigger", "+", c).on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.step_font_size(1., cx)),
                    )),
            ),
        ]
    }

    fn appearance_rows(&self, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let chosen = self.file.theme;
        let swatches = ThemeName::ALL.map(|name| {
            swatch(name, name == chosen, c).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| this.write("theme", &name.key().into(), cx),
            ))
        });
        let custom = self.file.sidebar_opacity.is_some();
        let percent = (sidebar_opacity(&self.file) * 100.).round();
        vec![
            div()
                .py_3()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(swatches)
                .into_any_element(),
            row(
                "Sidebar opacity",
                Some("Lower lets the desktop show through"),
                c,
                None,
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(custom, |stepper| {
                        stepper.child(
                            button("sidebar-opacity-reset", "Reset", c)
                                .text_size(px(11.))
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.unset("sidebar_opacity", cx);
                                })),
                        )
                    })
                    .child(button("sidebar-opacity-less", "−", c).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| this.step_sidebar_opacity(false, cx),
                    )))
                    .child(
                        div()
                            .w(px(44.))
                            .flex()
                            .justify_center()
                            .child(format!("{percent}%")),
                    )
                    .child(button("sidebar-opacity-more", "+", c).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| this.step_sidebar_opacity(true, cx),
                    ))),
            ),
        ]
    }

    /// Every command with the keys it runs on: click a shortcut and press the new one.
    fn keyboard_rows(&self, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        Command::all()
            .into_iter()
            .map(|command| {
                let keys = self.keys_for(command);
                let mut bound = keys.clone();
                let mut defaulted = command.all_default_keys();
                bound.sort_unstable();
                defaulted.sort_unstable();
                key_row(command, &keys, bound != defaulted, self.recording, c, cx)
            })
            .collect()
    }

    fn terminal_rows(&self, c: Colors, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let file = &self.file;
        vec![
            row(
                "Default directory",
                Some("New tabs start here; empty follows the focused pane"),
                c,
                Some(self.directory.focus_handle(cx)),
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(field_box(&self.directory, 130., window, c, cx))
                    .child(
                        button("choose-directory", "Choose…", c).on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.cancel_recording(cx);
                                Self::choose_directory(cx);
                            },
                        )),
                    ),
            ),
            row(
                "Scrollback lines",
                Some("Applies to new tabs and panes"),
                c,
                Some(self.scrollback.focus_handle(cx)),
                field_box(&self.scrollback, 100., window, c, cx),
            ),
            row(
                "Option as Meta",
                Some("Off to type é, ü … with Option"),
                c,
                None,
                toggle("option-as-meta", file.option_as_meta, c).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        let on = !this.file.option_as_meta;
                        this.write("option_as_meta", &on.into(), cx);
                    },
                )),
            ),
            row(
                "Cursor blink",
                None,
                c,
                None,
                toggle("cursor-blink", file.cursor_blink, c).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        let on = !this.file.cursor_blink;
                        this.write("cursor_blink", &on.into(), cx);
                    },
                )),
            ),
        ]
    }
}

impl SettingsWindow {
    fn update_rows(&self, c: Colors, cx: &mut Context<Self>) -> Vec<AnyElement> {
        vec![
            row(
                "Update automatically",
                Some("Downloads in the background, installs when Kil quits"),
                c,
                None,
                toggle("auto-update", self.file.auto_update, c).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        let on = !this.file.auto_update;
                        this.write("auto_update", &on.into(), cx);
                    },
                )),
            ),
            row(
                concat!("Kil ", env!("CARGO_PKG_VERSION")),
                None,
                c,
                None,
                // Called, not dispatched, so it doesn't depend on which window is active.
                if self.checking_update {
                    button("check-for-updates", "Checking…", c).opacity(0.5)
                } else {
                    button("check-for-updates", "Check Now", c).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            if this.checking_update {
                                return;
                            }
                            this.cancel_recording(cx);
                            this.checking_update = true;
                            cx.notify();
                            let weak = cx.entity().downgrade();
                            update::check_now_with_callback(cx, move |cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.checking_update = false;
                                    cx.notify();
                                });
                            });
                        },
                    ))
                },
            ),
        ]
    }

    /// The "Kil Mobile remote" section: enable the bridge, choose public mode, and once
    /// running show the QR, pairing code, paired devices and connection state.
    fn remote_rows(&self, c: Colors, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let on = cx.global::<Remote>().on();
        let mut rows = vec![
            row(
                "Kil Mobile remote",
                Some(if on {
                    "Scan the QR with the Kil Mobile app"
                } else {
                    "Show a QR for Kil Mobile to scan"
                }),
                c,
                None,
                toggle("kil-mobile-remote", on, c).on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.cancel_recording(cx);
                        this.remote_set_enabled(!cx.global::<Remote>().on(), window, cx);
                    },
                )),
            ),
            row(
                "Public internet",
                Some(
                    "Through your own Cloudflare Tunnel — works away from this network, no router setup",
                ),
                c,
                None,
                toggle("remote-public", self.remote_public, c).on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| {
                        this.remote_public = !this.remote_public;
                        let public = this.remote_public;
                        this.write("remote_public", &public.into(), cx);
                        if cx.global::<Remote>().on() {
                            this.remote_restart(window, cx, false);
                        }
                    },
                )),
            ),
            row(
                "Tunnel hostname",
                Some("Your Cloudflare Tunnel's public hostname, e.g. kil.example.com"),
                c,
                Some(self.tunnel_hostname.focus_handle(cx)),
                field_box(&self.tunnel_hostname, 260., window, c, cx),
            ),
            row(
                "Tunnel token",
                Some("From Cloudflare Zero Trust ▸ Networks ▸ Tunnels — stored in config.toml"),
                c,
                Some(self.tunnel_token.focus_handle(cx)),
                field_box(&self.tunnel_token, 260., window, c, cx),
            ),
        ];

        if on {
            if self.remote_ready || self.remote_qr.is_some() || self.remote_code.is_some() {
                rows.push(self.remote_qr(c, cx));
                if let Some(warning) = self.remote_warning {
                    rows.push(remote_message(warning, c.error));
                }
                if let Some(notice) = self.remote_notice.as_ref() {
                    rows.push(remote_message(notice.clone(), c.error));
                }
                if let Some(err) = self.remote_error.as_ref() {
                    rows.push(remote_message(err.clone(), c.error));
                }
            } else if let Some(err) = self.remote_error.as_ref() {
                rows.push(remote_message(err.clone(), c.error));
            } else {
                rows.push(remote_message("Starting…", c.muted));
            }
        }
        rows
    }

    /// The running bridge's QR (only while a pairing code is pending), pending code,
    /// fingerprint, paired devices and the pairing buttons.
    fn remote_qr(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        let mut column = div().flex().flex_col().items_center().gap_1().py_2();
        if let (Some(image), Some(code)) = (self.remote_qr.as_ref(), self.remote_code.as_ref()) {
            column = column
                .child(
                    img(ImageSource::Render(image.clone()))
                        .w(px(220.))
                        .h(px(220.)),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(c.muted)
                        .child(format!("Pairing code: {code}")),
                );
        } else if let Some(code) = self.remote_code.as_ref() {
            column = column.child(
                div()
                    .text_size(px(11.))
                    .text_color(c.muted)
                    .child(format!("Pairing code: {code}")),
            );
        } else if self.remote_ready {
            column = column.child(
                div()
                    .text_size(px(11.))
                    .text_color(c.muted)
                    .child("All pairing codes used — Add device for a new QR")
                    .debug_selector(|| "remote-no-codes".to_owned()),
            );
        }
        column = column.child(div().text_size(px(11.)).text_color(c.muted).child(format!(
            "Fingerprint: sha256:{}",
            self.remote_fingerprint.as_deref().unwrap_or("…")
        )));
        column = column.child(self.remote_device_list(c, cx));
        column = column.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    button("remote-add-device", "Add device", c)
                        .text_size(px(11.))
                        .debug_selector(|| "remote-add-device".to_owned())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.cancel_recording(cx);
                            this.remote_add_device(window, cx);
                        })),
                )
                .child(
                    // Revokes every device and rotates the certificate, code and port.
                    button("remote-new-qr", "Reset pairing", c)
                        .text_size(px(11.))
                        .debug_selector(|| "remote-new-qr".to_owned())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.cancel_recording(cx);
                            this.remote_restart(window, cx, true);
                        })),
                ),
        );
        column.into_any_element()
    }

    /// The paired phones, each line naming when it paired and was last seen, with a
    /// Revoke button; a placeholder when there are none yet.
    fn remote_device_list(&self, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        if self.remote_devices.is_empty() {
            return div()
                .text_size(px(11.))
                .text_color(c.muted)
                .child("No devices paired yet.")
                .debug_selector(|| "remote-no-devices".to_owned())
                .into_any_element();
        }
        let now = unix_now();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .w_full()
            .children(self.remote_devices.iter().map(|device| {
                let id = device.id.clone();
                let row_selector = format!("remote-device-{}", device.id);
                let revoke_selector = format!("remote-revoke-{}", device.id);
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(11.))
                            .text_color(c.text)
                            .child(device_line(device, now)),
                    )
                    .child(
                        button(
                            ElementId::Name(format!("remote-revoke-{}", device.id).into()),
                            "Revoke",
                            c,
                        )
                        .text_size(px(11.))
                        .debug_selector(move || revoke_selector)
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                this.cancel_recording(cx);
                                this.remote_revoke(&id, cx);
                            },
                        )),
                    )
                    .debug_selector(move || row_selector)
                    .into_any_element()
            }))
            .into_any_element()
    }

    /// Mints one more one-time code for a new phone without revoking anyone, and shows its
    /// QR at once.
    fn remote_add_device(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bridge) = cx.global::<Remote>().bridge().cloned() else {
            return;
        };
        match bridge.add_device() {
            Ok(qr) => {
                self.remote_notice = None;
                self.remote_error = None;
                self.remote_ready = true;
                self.remote_warning = stale_server_warning(!bridge.reports_presence());
                self.render_qr(qr.url, qr.code, qr.fingerprint, cx);
                self.remote_devices = bridge.devices();
                self.remote_watch(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.remote_notice = Some(format!("Couldn't add a device: {err:#}").into());
                cx.notify();
            }
        }
    }

    /// Revokes one paired phone and refreshes the list.
    fn remote_revoke(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(bridge) = cx.global::<Remote>().bridge().cloned() else {
            return;
        };
        match bridge.revoke_device(id) {
            Ok(true) => self.remote_notice = None,
            Ok(false) => {
                self.remote_notice = Some("That device was already gone.".into());
            }
            Err(err) => {
                self.remote_notice = Some(format!("Couldn't revoke the device: {err:#}").into());
            }
        }
        self.remote_devices = bridge.devices();
        cx.notify();
    }

    /// Draws `url` for `code` on a background executor (a quarter-million pixel writes,
    /// DESIGN.md §6.4), replacing any render in flight. A QR whose code is spent before it
    /// lands is dropped.
    fn render_qr(
        &mut self,
        url: String,
        code: String,
        fingerprint: String,
        cx: &mut Context<Self>,
    ) {
        self.remote_qr = None;
        self.remote_code = Some(code.clone());
        self.remote_fingerprint = Some(fingerprint);
        self.remote_qr_task = Some(cx.spawn(async move |this, cx| {
            let image = cx
                .background_executor()
                .spawn(async move { qr::qr_render_image(&url) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.remote_qr_task = None;
                if this.remote_code.as_deref() != Some(code.as_str()) {
                    return;
                }
                match image {
                    Ok(image) => this.remote_qr = Some(image),
                    Err(err) => this.remote_error = Some(err),
                }
                cx.notify();
            });
        }));
    }

    /// The user's bridge toggle: persists `remote_enabled` to match. The
    /// enabled=true write happens only after the bridge actually starts, so
    /// the file never claims a bridge the UI shows as off.
    fn remote_set_enabled(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if on {
            if self.remote_start_inner(window, cx, false) {
                self.write("remote_enabled", &true.into(), cx);
            }
        } else {
            self.remote_stop_inner(cx);
            self.write("remote_enabled", &false.into(), cx);
        }
    }

    /// Starts the bridge without touching the persisted switch (internal
    /// restarts keep whatever the user chose). False when it did not start.
    fn remote_start_inner(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        reset_pairing: bool,
    ) -> bool {
        let Some(config) =
            crate::remote::bridge_config(&self.file, self.remote_public, reset_pairing)
        else {
            self.remote_error = Some("No session server directory available.".into());
            cx.notify();
            return false;
        };
        match cx.global_mut::<Remote>().start(&config) {
            Ok(()) => {
                self.remote_warning = None;
                self.remote_qr = None;
                self.remote_code = None;
                self.remote_fingerprint = None;
                self.remote_ready = false;
                self.remote_devices.clear();
                self.remote_notice = None;
                self.remote_error = None;
                self.remote_qr_task = None;
                cx.notify();
                self.remote_watch(window, cx);
                true
            }
            Err(err) => {
                self.remote_error = Some(err.into());
                cx.notify();
                false
            }
        }
    }

    /// Watches the bridge while it runs: draws the QR while a code is pending and keeps the
    /// paired device list fresh. Started when the bridge starts, when the panel opens on a
    /// bridge that already runs — the bridge is the app's, so the panel may not be what
    /// started it — and when Add device resumes a settled watch.
    fn remote_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote_watching {
            return;
        }
        self.remote_watching = true;
        let weak = cx.entity().downgrade();
        self.remote_task = Some(window.spawn(cx, async move |async_cx| {
            loop {
                let delay = async_cx
                    .update(|_, cx| {
                        weak.update(cx, |this, cx| {
                            if !cx.global::<Remote>().on() {
                                this.remote_watching = false;
                                return None;
                            }
                            this.remote_poll(cx);
                            // The panel stays open while the user looks: keep the
                            // device list fresh so online state and last-seen stay
                            // accurate; the task ends with the window.
                            if this.remote_steady() {
                                this.remote_watching = false;
                                return None;
                            }
                            Some(if this.remote_ready {
                                Duration::from_secs(2)
                            } else {
                                Duration::from_millis(500)
                            })
                        })
                        .unwrap_or(None)
                    })
                    .unwrap_or(None);
                let Some(delay) = delay else {
                    break;
                };
                async_io::Timer::after(delay).await;
            }
        }));
    }

    /// The watch's end: only an error settles the panel; while the bridge runs the
    /// device list keeps refreshing so online state and last-seen stay accurate.
    fn remote_steady(&self) -> bool {
        self.remote_error.is_some()
    }

    fn remote_stop_inner(&mut self, cx: &mut Context<Self>) {
        cx.global_mut::<Remote>().stop();
        // Dropping the task ends the loop at once; leaving it to notice the
        // bridge is gone would run two loops after a restart.
        self.remote_task = None;
        self.remote_watching = false;
        self.remote_qr_task = None;
        self.remote_warning = None;
        self.remote_qr = None;
        self.remote_code = None;
        self.remote_fingerprint = None;
        self.remote_ready = false;
        self.remote_devices.clear();
        self.remote_notice = None;
        self.remote_error = None;
        cx.notify();
    }

    /// Restarts the bridge in place (public toggle, tunnel edits, pairing
    /// reset) without changing the persisted `remote_enabled` — unless the
    /// restart fails, in which case the file is brought in line with the
    /// now-off bridge rather than claiming one is running.
    fn remote_restart(&mut self, window: &mut Window, cx: &mut Context<Self>, reset: bool) {
        self.remote_stop_inner(cx);
        if !self.remote_start_inner(window, cx, reset) {
            self.write("remote_enabled", &false.into(), cx);
        }
    }

    /// Called on a timer while the bridge runs: draw the QR while a code is pending and
    /// refresh the paired device list.
    fn remote_poll(&mut self, cx: &mut Context<Self>) {
        let Some(bridge) = cx.global::<Remote>().bridge().cloned() else {
            return;
        };
        if bridge.is_ready() {
            self.remote_ready = true;
            // Asked the first time the bridge is up: the bridge publishes its QR only with
            // the server up, so this reads a live answer. A server from before the presence
            // frames reports no phone, however the phone itself does.
            self.remote_warning = stale_server_warning(!bridge.reports_presence());
            match bridge.qr() {
                Some(qr) => {
                    if self.remote_code.as_deref() != Some(qr.code.as_str())
                        && self.remote_qr_task.is_none()
                    {
                        self.render_qr(qr.url, qr.code, qr.fingerprint, cx);
                        cx.notify();
                    }
                }
                None => {
                    if self.remote_code.take().is_some() {
                        // Every pending code was spent: the QR goes away, and a render in
                        // flight for one of them is dropped.
                        self.remote_qr_task = None;
                        cx.notify();
                    }
                }
            }
            let devices = bridge.devices();
            if devices != self.remote_devices {
                self.remote_devices = devices;
                cx.notify();
            }
        }
        if let Some(err) = bridge.error()
            && self.remote_error.is_none()
        {
            self.remote_error = Some(err.into());
            cx.notify();
        }
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Colors::of(cx.global::<Theme>());
        let font = self.font_rows(c, window, cx);
        let terminal = self.terminal_rows(c, window, cx);
        let appearance = self.appearance_rows(c, cx);
        let keyboard = self.keyboard_rows(c, cx);
        let updates = self.update_rows(c, cx);
        let remote = self.remote_rows(c, window, cx);
        let files = vec![row(
            "Config files",
            Some("config.toml, keymap.toml"),
            c,
            None,
            button("open-folder", "Open Folder", c)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.open_folder(cx))),
        )];

        div()
            .key_context("Settings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &CloseWindow, window, _| window.remove_window()))
            // A click on empty space ends a field edit (blur confirms it).
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, _| {
                    window.focus(&this.focus_handle);
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(c.bg)
            .text_size(px(13.))
            .text_color(c.text)
            .child(
                div()
                    .h(px(TITLEBAR))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(c.muted)
                    .child("Settings"),
            )
            .child(
                div()
                    .id("settings-body")
                    .flex_1()
                    .min_h_0()
                    .px_5()
                    .pb_4()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(section("THEME", c, appearance))
                    .child(section("FONT", c, font))
                    .child(section("KEYBOARD", c, keyboard))
                    .child(section("TERMINAL", c, terminal))
                    .child(section("KIL MOBILE", c, remote))
                    .child(section("UPDATES", c, updates))
                    .child(section("FILES", c, files)),
            )
            // The error stays pinned below the scroll body, never under the fold.
            .child(
                div().flex_none().px_5().pb_4().child(
                    div()
                        .min_h(px(16.))
                        .px_1()
                        .text_size(px(11.))
                        .text_color(c.error)
                        .children(self.error.clone()),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext, WindowHandle};

    use super::*;

    fn settings_window(cx: &mut TestAppContext) -> WindowHandle<SettingsWindow> {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_global(Settings::default());
            cx.set_global(crate::remote::Remote::default());
            crate::register_app_actions(cx);
            cx.dispatch_action(&crate::OpenSettings);
        });
        cx.run_until_parked();
        cx.windows()
            .iter()
            .find_map(AnyWindowHandle::downcast::<SettingsWindow>)
            .expect("the Settings window")
    }

    #[test]
    fn only_a_server_too_old_to_report_a_phone_gets_the_warning() {
        assert_eq!(stale_server_warning(false), None);
        assert!(
            stale_server_warning(true).is_some_and(|warning| warning.contains("Restart")),
            "the warning says the marks are missing and names the remedy"
        );
    }

    #[test]
    fn a_device_row_shows_its_name_pairing_date_and_last_seen() {
        let device = DeviceInfo {
            id: "0123456789abcdef".to_owned(),
            name: "iPhone".to_owned(),
            created_at: 1_700_000_000,
            last_seen_at: 1_700_000_060,
            online: false,
        };
        assert_eq!(
            device_line(&device, 1_700_000_360),
            "iPhone · paired 2023-11-14 · last seen 5m ago"
        );
        let online = DeviceInfo {
            online: true,
            ..device
        };
        assert_eq!(
            device_line(&online, 1_700_000_360),
            "iPhone · paired 2023-11-14 · online"
        );
    }

    #[test]
    fn dates_and_relative_times_read_naturally() {
        assert_eq!(format_date(0), "unknown");
        assert_eq!(format_date(1_700_000_000), "2023-11-14");
        assert_eq!(relative_time(0, 1_700_000_000), "never");
        assert_eq!(relative_time(1_700_000_000, 1_700_000_010), "just now");
        assert_eq!(relative_time(1_700_000_000, 1_700_000_300), "5m ago");
        assert_eq!(relative_time(1_700_000_000, 1_700_007_200), "2h ago");
        assert_eq!(relative_time(1_700_000_000, 1_700_172_800), "2d ago");
    }

    #[gpui::test]
    fn the_remote_panel_should_show_the_qr_while_a_code_is_pending(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("kil-settings-{}-remote", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        kil_term::server::serve_in_thread(&dir).unwrap();
        let config = kil_remote::Config {
            dir,
            port: 0,
            host: Some("127.0.0.1".to_owned()),
            launcher: None,
            public: false,
            tunnel_hostname: None,
            tunnel_token: None,
            reset_pairing: true,
        };
        let settings = settings_window(cx);
        let mut visual = VisualTestContext::from_window(settings.into(), cx);
        cx.update(|cx| {
            cx.global_mut::<Remote>().start(&config).unwrap();
        });
        for _ in 0..500 {
            if cx.update(|cx| {
                cx.global::<Remote>()
                    .bridge()
                    .is_some_and(|bridge| bridge.is_ready())
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        settings
            .update(&mut visual, |this, _, cx| this.remote_poll(cx))
            .unwrap();
        for _ in 0..500 {
            visual.run_until_parked();
            if settings
                .read_with(&visual, |this, _| this.remote_qr.is_some())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            settings
                .read_with(&visual, |this, _| this.remote_code.is_some())
                .unwrap(),
            "a pending code shows its QR"
        );
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
        assert!(visual.debug_bounds("remote-add-device").is_some());
        assert!(visual.debug_bounds("remote-new-qr").is_some());
        assert!(visual.debug_bounds("remote-no-codes").is_none());
        assert!(visual.debug_bounds("remote-no-devices").is_some());

        // All codes spent and one phone paired: the QR hides, the message and the device
        // row show, and the watch can settle.
        settings
            .update(&mut visual, |this, _, cx| {
                this.remote_code = None;
                this.remote_devices = vec![DeviceInfo {
                    id: "0123456789abcdef".to_owned(),
                    name: "iPhone".to_owned(),
                    created_at: unix_now(),
                    last_seen_at: unix_now(),
                    online: true,
                }];
                cx.notify();
            })
            .unwrap();
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
        assert!(visual.debug_bounds("remote-no-codes").is_some());
        assert!(
            visual
                .debug_bounds("remote-device-0123456789abcdef")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("remote-revoke-0123456789abcdef")
                .is_some()
        );
        assert!(
            !settings
                .read_with(&visual, |this, _| this.remote_steady())
                .unwrap(),
            "the device list stays fresh while the panel is open"
        );
        cx.update(|cx| cx.global_mut::<Remote>().stop());
    }

    #[gpui::test]
    fn adding_a_device_should_mint_a_new_qr_without_restarting(cx: &mut TestAppContext) {
        let dir =
            std::env::temp_dir().join(format!("kil-settings-{}-add-device", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        kil_term::server::serve_in_thread(&dir).unwrap();
        let config = kil_remote::Config {
            dir,
            port: 0,
            host: Some("127.0.0.1".to_owned()),
            launcher: None,
            public: false,
            tunnel_hostname: None,
            tunnel_token: None,
            reset_pairing: true,
        };
        let settings = settings_window(cx);
        let mut visual = VisualTestContext::from_window(settings.into(), cx);
        cx.update(|cx| {
            cx.global_mut::<Remote>().start(&config).unwrap();
        });
        for _ in 0..500 {
            if cx.update(|cx| {
                cx.global::<Remote>()
                    .bridge()
                    .is_some_and(|bridge| bridge.is_ready())
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        settings
            .update(&mut visual, |this, _, cx| this.remote_poll(cx))
            .unwrap();
        for _ in 0..500 {
            visual.run_until_parked();
            if settings
                .read_with(&visual, |this, _| this.remote_qr.is_some())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let first = settings
            .read_with(&visual, |this, _| this.remote_code.clone())
            .unwrap()
            .expect("a pending code");
        let bridge = cx.update(|cx| cx.global::<Remote>().bridge().unwrap().clone());

        settings
            .update(&mut visual, |this, window, cx| {
                this.remote_add_device(window, cx);
            })
            .unwrap();
        // Same bridge (no restart), and a new code replacing the QR.
        assert!(std::sync::Arc::ptr_eq(
            &bridge,
            &cx.update(|cx| cx.global::<Remote>().bridge().unwrap().clone())
        ));
        let second = settings
            .read_with(&visual, |this, _| this.remote_code.clone())
            .unwrap()
            .expect("a new pending code");
        assert_ne!(first, second);
        for _ in 0..500 {
            visual.run_until_parked();
            if settings
                .read_with(&visual, |this, _| this.remote_qr.is_some())
                .unwrap()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            settings
                .read_with(&visual, |this, _| this.remote_qr.is_some())
                .unwrap(),
            "the new code's QR is rendered"
        );
        assert!(bridge.devices().is_empty(), "nobody is paired yet");
        cx.update(|cx| cx.global_mut::<Remote>().stop());
    }

    #[test]
    fn opacity_steps_should_land_on_multiples_of_5_percent_within_0_to_1() {
        let steps = [
            (0.72, true),
            (0.72, false),
            (0.7, false),
            (0.98, true),
            (0.02, false),
        ]
        .map(|(opacity, up)| (step_percent(opacity, up) * 100.).round());
        assert_eq!(steps, [75., 70., 65., 100., 0.]);
    }

    #[gpui::test]
    fn a_modifier_on_its_own_should_not_end_recording(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let modifier = Keystroke {
            key: "shift".into(),
            key_char: None,
            modifiers: Modifiers::default(),
        };
        settings
            .update(cx, |this, _, cx| {
                this.record(Command::SplitRight, cx);
                this.recorded(&modifier, cx);
                assert_eq!(this.recording, Some(Command::SplitRight));
            })
            .unwrap();
        // Drops the recorder, which is armed and holds a keystroke interceptor.
        settings
            .update(cx, |this, _, _| this.recording = None)
            .unwrap();
    }

    #[gpui::test]
    fn escape_should_cancel_recording_without_binding(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let escape = Keystroke {
            key: "escape".into(),
            key_char: None,
            modifiers: Modifiers::default(),
        };
        settings
            .update(cx, |this, _, cx| {
                this.record(Command::SplitRight, cx);
                this.recorded(&escape, cx);
                assert_eq!(this.recording, None);
                assert!(this.error.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_bare_letter_should_be_refused_while_recording_stays_armed(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let letter = Keystroke {
            key: "d".into(),
            key_char: Some("d".into()),
            modifiers: Modifiers::default(),
        };
        settings
            .update(cx, |this, _, cx| {
                this.record(Command::SplitRight, cx);
                this.recorded(&letter, cx);
                assert_eq!(this.recording, Some(Command::SplitRight));
                assert!(
                    this.error
                        .as_ref()
                        .is_some_and(|err| err.contains("can't be shortcuts"))
                );
                this.recording = None;
            })
            .unwrap();
    }

    #[gpui::test]
    fn keys_for_should_list_every_bound_chord(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, _| {
                this.keys = vec![
                    ("cmd-shift-]".to_owned(), Command::NextTab),
                    ("ctrl-tab".to_owned(), Command::NextTab),
                ];
                assert_eq!(this.keys_for(Command::NextTab), ["cmd-shift-]", "ctrl-tab"]);
                assert_eq!(this.keys_for(Command::PrevTab), Vec::<&str>::new());
            })
            .unwrap();
    }

    #[gpui::test]
    fn set_directory_should_reject_relative_paths_files_and_missing_folders(
        cx: &mut TestAppContext,
    ) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, cx| {
                this.set_directory(Some(std::path::Path::new("code/kil")), cx);
                assert!(
                    this.error
                        .as_ref()
                        .is_some_and(|err| err.contains("absolute"))
                );
                let exe = std::env::current_exe().unwrap();
                this.set_directory(Some(&exe), cx);
                assert!(
                    this.error
                        .as_ref()
                        .is_some_and(|err| err.contains("Not a folder"))
                );
                this.set_directory(Some(std::path::Path::new("/no/such/kil-folder")), cx);
                assert!(
                    this.error
                        .as_ref()
                        .is_some_and(|err| err.contains("No such folder"))
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn clicking_the_listening_row_should_stop_recording(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, cx| {
                this.record(Command::SplitRight, cx);
                this.record(Command::SplitRight, cx);
                assert_eq!(this.recording, None);
            })
            .unwrap();
    }

    #[gpui::test]
    fn open_settings_should_open_one_window_and_reuse_it(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_global(Settings::default());
            cx.set_global(crate::remote::Remote::default());
            crate::register_app_actions(cx);
            cx.dispatch_action(&crate::OpenSettings);
            cx.dispatch_action(&crate::OpenSettings);
        });
        cx.run_until_parked();
        let open = cx
            .windows()
            .iter()
            .filter_map(AnyWindowHandle::downcast::<SettingsWindow>)
            .count();
        assert_eq!(open, 1);
    }
}
