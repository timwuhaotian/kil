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
    remote_code: Option<String>,
    remote_fingerprint: Option<String>,
    remote_public: bool,
    remote_paired: bool,
    remote_error: Option<SharedString>,
    /// The Remote section's warning, set when the QR lands: the session server
    /// is from before the presence frames, so it marks no pane.
    remote_warning: Option<&'static str>,
    /// The loop that watches the bridge while it runs; dropped with the bridge.
    remote_task: Option<Task<()>>,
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
            remote_paired: false,
            remote_error: None,
            remote_warning: None,
            remote_task: None,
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

/// The Remote section's warning when the session server is too old to report a
/// phone: `None` when it reports one. Pure, so the mapping is unit-tested
/// without a server.
fn stale_server_warning(stale: bool) -> Option<&'static str> {
    stale.then_some(
        "Kil's session server is from an older Kil, so a phone won't be marked on your panes. \
         Kil ▸ Restart brings up the new server.",
    )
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

    /// The "Agent on Edge remote" section: enable the bridge, choose public
    /// mode, and once running show the QR, pairing code and connection state.
    fn remote_rows(&self, c: Colors, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let on = cx.global::<Remote>().on();
        let mut rows = vec![
            row(
                "Agent on Edge remote",
                Some(if on {
                    "Scan the QR with the iPhone app"
                } else {
                    "Show a QR for Agent on Edge to scan"
                }),
                c,
                None,
                toggle("agent-on-edge-remote", on, c).on_click(cx.listener(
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
            if let Some(image) = self.remote_qr.as_ref() {
                rows.push(self.remote_qr(image, c, cx));
                if let Some(warning) = self.remote_warning {
                    rows.push(
                        div()
                            .py_1()
                            .text_size(px(11.))
                            .text_color(c.error)
                            .child(warning)
                            .into_any_element(),
                    );
                }
            } else if let Some(err) = self.remote_error.as_ref() {
                rows.push(
                    div()
                        .py_1()
                        .text_size(px(11.))
                        .text_color(c.error)
                        .child(err.clone())
                        .into_any_element(),
                );
            } else {
                rows.push(
                    div()
                        .py_1()
                        .text_size(px(11.))
                        .text_color(c.muted)
                        .child("Starting…")
                        .into_any_element(),
                );
            }
        }
        rows
    }

    /// The running bridge's QR, pairing code, connection state, and the
    /// pairing-reset button.
    fn remote_qr(&self, image: &Arc<RenderImage>, c: Colors, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .py_2()
            .child(
                img(ImageSource::Render(image.clone()))
                    .w(px(220.))
                    .h(px(220.)),
            )
            .child(div().text_size(px(11.)).text_color(c.muted).child(format!(
                "Pairing code: {}",
                self.remote_code.as_deref().unwrap_or("…")
            )))
            .child(div().text_size(px(11.)).text_color(c.muted).child(format!(
                "Fingerprint: sha256:{}",
                self.remote_fingerprint.as_deref().unwrap_or("…")
            )))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(if self.remote_paired {
                        c.accent
                    } else {
                        c.muted
                    })
                    .child(if self.remote_paired {
                        "● Paired — reconnects without scanning"
                    } else {
                        "○ Waiting for scan…"
                    }),
            )
            .child(
                // Pairing persists across restarts, so this is the revoke: a
                // fresh certificate and code, and the old phone is cut off.
                button("remote-new-qr", "Reset pairing", c)
                    .text_size(px(11.))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.cancel_recording(cx);
                        this.remote_restart(window, cx, true);
                    })),
            )
            .into_any_element()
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
                self.remote_error = None;
                self.remote_paired = false;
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

    /// Watches the bridge while it runs: materializes the QR once it is ready,
    /// and keeps the paired indicator true. Started when the bridge starts and
    /// when a panel opens on a bridge that already runs — the bridge is the
    /// app's, so the panel may not be what started it.
    fn remote_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote_task.is_some() {
            return;
        }
        let weak = cx.entity().downgrade();
        self.remote_task = Some(window.spawn(cx, async move |async_cx| {
            loop {
                let delay = async_cx
                    .update(|_, cx| {
                        weak.update(cx, |this, cx| {
                            if !cx.global::<Remote>().on() {
                                return None;
                            }
                            this.remote_poll(cx);
                            // Steady — the QR is up and the phone has paired, or an error
                            // settled it — ends the poll: an open panel on a running bridge
                            // then costs no wakeups at all (DESIGN.md §6.4). Until then the
                            // QR waits on the bridge (fast) and the pairing on a human scan
                            // (slow).
                            if this.remote_steady() {
                                return None;
                            }
                            Some(if this.remote_qr.is_some() {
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

    /// The watch's end: nothing about the bridge can change what the panel draws any more.
    fn remote_steady(&self) -> bool {
        self.remote_error.is_some() || (self.remote_qr.is_some() && self.remote_paired)
    }

    fn remote_stop_inner(&mut self, cx: &mut Context<Self>) {
        cx.global_mut::<Remote>().stop();
        // Dropping the task ends the loop at once; leaving it to notice the
        // bridge is gone would run two loops after a restart.
        self.remote_task = None;
        self.remote_qr_task = None;
        self.remote_warning = None;
        self.remote_qr = None;
        self.remote_code = None;
        self.remote_fingerprint = None;
        self.remote_error = None;
        self.remote_paired = false;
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

    /// Called on a timer while the bridge runs: materialize the QR once it is
    /// ready and refresh the paired indicator.
    fn remote_poll(&mut self, cx: &mut Context<Self>) {
        let Some(bridge) = cx.global::<Remote>().bridge().cloned() else {
            return;
        };
        if self.remote_qr.is_none()
            && self.remote_qr_task.is_none()
            && let Some(qr) = bridge.qr()
        {
            // Asked once, the first time the QR lands: the bridge publishes it only
            // with the server up, so this reads a live answer. A server from before
            // the presence frames reports no phone, however the phone itself does.
            self.remote_warning = stale_server_warning(!bridge.reports_presence());
            let (url, code, fingerprint) = (qr.url, qr.code, qr.fingerprint);
            // The bitmap is a quarter-million pixel writes: on a background executor,
            // like everything else that can wait (DESIGN.md §6.4).
            self.remote_qr_task = Some(cx.spawn(async move |this, cx| {
                let image = cx
                    .background_executor()
                    .spawn(async move { qr::qr_render_image(&url) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.remote_qr_task = None;
                    match image {
                        Ok(image) => {
                            this.remote_qr = Some(image);
                            this.remote_code = Some(code);
                            this.remote_fingerprint = Some(fingerprint);
                        }
                        Err(err) => this.remote_error = Some(err),
                    }
                    cx.notify();
                });
            }));
            cx.notify();
        }
        if let Some(err) = bridge.error()
            && self.remote_error.is_none()
        {
            self.remote_error = Some(err.into());
            cx.notify();
        }
        let paired = bridge.paired();
        if paired != self.remote_paired {
            self.remote_paired = paired;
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
                    .child(section("AGENT ON EDGE", c, remote))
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
    use gpui::{Modifiers, TestAppContext, WindowHandle};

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
