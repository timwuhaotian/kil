//! The update window (DESIGN.md §15): it follows a manual check from start to end, so a
//! click is answered at once and a download shows how far it has got, and it opens on its
//! own when a periodic check has a release ready, to ask about it with its changelog entries.

use std::{sync::Arc, time::Instant};

use gpui::{
    Animation, AnimationExt as _, AnyElement, AnyWindowHandle, App, Bounds, ClickEvent, Context,
    Div, FocusHandle, Focusable, FontWeight, Hsla, KeyBinding, Pixels, Point, SharedString,
    Stateful, Task, TitlebarOptions, Window, WindowBounds, WindowOptions, actions, div, point,
    prelude::*, px, relative, size,
};

use crate::{
    motion::{self, Ease, Motion, Tween},
    settings_window::{Colors, button},
    theme::Theme,
    update::{self, Progress, Step},
    workspace::Workspace,
};

actions!(update_window, [Dismiss, Confirm]);

const WIDTH: f32 = 360.;
const HEIGHT: f32 = 156.;
/// With release notes to show, the window grows so a few entries fit without scrolling.
const NOTES_WIDTH: f32 = 440.;
const NOTES_HEIGHT: f32 = 380.;
/// Of the track, for the bar that sweeps while the size of the work isn't known.
const SWEEP_WIDTH: f32 = 0.35;

pub fn bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("cmd-w", Dismiss, Some("UpdateWindow")),
        KeyBinding::new("escape", Dismiss, Some("UpdateWindow")),
        KeyBinding::new("enter", Confirm, Some("UpdateWindow")),
    ]
}

/// What the window says.
pub enum Shown {
    /// A check under way, read from its thread.
    Working(Arc<Progress>),
    /// The version that installs when Kil quits, with its changelog entries (maybe empty).
    Ready {
        version: String,
        notes: String,
    },
    UpToDate,
    Failed(String),
}

/// The size `shown` needs: the compact progress window, or one big enough for the notes.
fn dims(shown: &Shown) -> (f32, f32) {
    match shown {
        Shown::Ready { notes, .. } if !notes.is_empty() => (NOTES_WIDTH, NOTES_HEIGHT),
        Shown::Ready { .. } | Shown::Working(_) | Shown::UpToDate | Shown::Failed(_) => {
            (WIDTH, HEIGHT)
        }
    }
}

/// Shows `shown` in the update window, opening it if it isn't open.
pub fn show(shown: Shown, cx: &mut App) {
    open(shown, true, cx);
}

/// Shows `shown` without taking focus: for the background ask, which must not interrupt.
pub fn show_passive(shown: Shown, cx: &mut App) {
    open(shown, false, cx);
}

fn open(shown: Shown, focus: bool, cx: &mut App) {
    let (width, height) = dims(&shown);
    if let Some(open) = cx
        .windows()
        .iter()
        .find_map(AnyWindowHandle::downcast::<UpdateWindow>)
    {
        let _ = open.update(cx, |this, window, cx| {
            window.resize(size(px(width), px(height)));
            this.show(shown, cx);
            if focus {
                window.activate_window();
            }
        });
        return;
    }
    let size = size(px(width), px(height));
    let bounds = kil_window_center(cx).map_or_else(
        || Bounds::centered(None, size, cx),
        |center| Bounds::centered_at(center, size),
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Software Update".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(13.))),
        }),
        focus,
        is_resizable: false,
        is_minimizable: false,
        ..Default::default()
    };
    let opened = cx.open_window(options, |window, cx| {
        cx.new(|cx| {
            let mut this = UpdateWindow {
                focus_handle: cx.focus_handle(),
                shown: Shown::UpToDate,
                step: Step::Checking,
                bar: Tween::settled(0.),
                sweep_origin: Instant::now(),
                poll: None,
            };
            this.show(shown, cx);
            if focus {
                window.focus(&this.focus_handle);
            }
            this
        })
    });
    if let Err(err) = opened {
        log::error!("failed to open the update window: {err:#}");
    }
}

/// The Kil window's center, to open over instead of the screen's; `None` without one.
fn kil_window_center(cx: &mut App) -> Option<Point<Pixels>> {
    cx.windows().iter().find_map(|handle| {
        handle.downcast::<Workspace>()?;
        handle
            .update(cx, |_, window, _| window.bounds().center())
            .ok()
    })
}

pub struct UpdateWindow {
    focus_handle: FocusHandle,
    shown: Shown,
    /// The working check's step, as last read.
    step: Step,
    /// The download bar's fill, from 0 to 1.
    bar: Tween,
    /// When the unknown-total sweep started; its phase is read from the clock, stepped by
    /// the poll below instead of an endless animation (DESIGN.md §6.4).
    sweep_origin: Instant,
    /// Reads the working check's step until it ends; idle otherwise.
    poll: Option<Task<()>>,
}

impl Focusable for UpdateWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl UpdateWindow {
    fn show(&mut self, shown: Shown, cx: &mut Context<Self>) {
        self.poll = match &shown {
            Shown::Working(progress) => Some(self.poll(progress.clone(), cx)),
            _ => None,
        };
        self.shown = shown;
        cx.notify();
    }

    fn poll(&mut self, progress: Arc<Progress>, cx: &mut Context<Self>) -> Task<()> {
        self.observe(progress.step(), cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(update::POLL).await;
                let step = progress.step();
                if this.update(cx, |this, cx| this.tick(step, cx)).is_err() {
                    return;
                }
            }
        })
    }

    /// The poll's work each tick: a new step, and — while the unknown-total sweep runs — a
    /// redraw for its next position. The sweep is stepped here, at the poll's 100 ms, not
    /// by an animation that never ends and keeps the display link running for as long as
    /// the window shows (DESIGN.md §6.4).
    fn tick(&mut self, step: Step, cx: &mut Context<Self>) {
        self.observe(step, cx);
        if self.sweeping() {
            cx.notify();
        }
    }

    /// The indeterminate sweep is what the bar shows: working, with no size to fill.
    fn sweeping(&self) -> bool {
        matches!(self.shown, Shown::Working(_))
            && !matches!(self.step, Step::Downloading { total: Some(_), .. })
    }

    fn observe(&mut self, step: Step, cx: &mut Context<Self>) {
        if step == self.step {
            return;
        }
        match &step {
            Step::Downloading {
                got,
                total: Some(total),
                ..
            } => self.bar.retarget(
                fraction(*got, *total),
                motion::PROGRESS,
                Ease::OutQuint,
                Instant::now(),
            ),
            _ => self.bar.set(0.),
        }
        self.step = step;
        cx.notify();
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.shown, Shown::Ready { .. }) {
            update::restart(cx);
        } else {
            window.remove_window();
        }
    }

    /// The headline and the line under it.
    fn words(&self) -> (SharedString, SharedString) {
        match (&self.shown, &self.step) {
            (Shown::Working(_), Step::Checking) => (
                "Checking for updates…".into(),
                concat!("You have Kil ", env!("CARGO_PKG_VERSION"), ".").into(),
            ),
            (
                Shown::Working(_),
                Step::Downloading {
                    version,
                    got,
                    total,
                },
            ) => (
                format!("Downloading Kil {version}…").into(),
                match total {
                    Some(total) => format!("{} of {}", megabytes(*got), megabytes(*total)),
                    None => megabytes(*got),
                }
                .into(),
            ),
            (Shown::Working(_), Step::Verifying { version }) => (
                format!("Verifying Kil {version}…").into(),
                "Checking its signature and Apple's notarization.".into(),
            ),
            (Shown::Ready { version, .. }, _) => (
                format!("Update to Kil {version}?").into(),
                "It's downloaded and checked. Restart now, or it installs when Kil quits. Running jobs keep going."
                    .into(),
            ),
            (Shown::UpToDate, _) => (
                "Kil is up to date".into(),
                concat!(env!("CARGO_PKG_VERSION"), " is the newest version.").into(),
            ),
            (Shown::Failed(err), _) => ("Kil can't update right now".into(), err.clone().into()),
        }
    }

    /// The bar while working, a mark once done.
    fn indicator(&self, c: Colors, window: &mut Window) -> impl IntoElement {
        let track = div()
            .relative()
            .w_full()
            .h(px(4.))
            .rounded_full()
            .overflow_hidden()
            .bg(c.off);
        match (&self.shown, &self.step) {
            (Shown::Working(_), Step::Downloading { total: Some(_), .. }) => {
                let now = Instant::now();
                if self.bar.is_animating(now) {
                    window.request_animation_frame();
                }
                track
                    .child(
                        div()
                            .h_full()
                            .w(relative(self.bar.value(now)))
                            .rounded_full()
                            .bg(c.accent),
                    )
                    .into_any_element()
            }
            (Shown::Working(_), _) => {
                let bar = div()
                    .absolute()
                    .top_0()
                    .h_full()
                    .w(relative(SWEEP_WIDTH))
                    .rounded_full()
                    .bg(c.accent);
                let bar = if Motion::enabled() {
                    // Phase from the clock, redrawn by the window's 100 ms poll (`tick`):
                    // an endless `.repeat()` animation kept the display link running (§6.4).
                    let t = (self.sweep_origin.elapsed().as_secs_f32()
                        / motion::SWEEP.as_secs_f32())
                        % 1.0;
                    let t = Ease::InOut.apply(t);
                    bar.left(relative(t * (1. + SWEEP_WIDTH) - SWEEP_WIDTH))
                        .into_any_element()
                } else {
                    bar.left(relative((1. - SWEEP_WIDTH) / 2.))
                        .into_any_element()
                };
                track.child(bar).into_any_element()
            }
            (Shown::Ready { .. } | Shown::UpToDate, _) => mark("✓", c.accent, c),
            (Shown::Failed(_), _) => mark("!", c.error, c),
        }
    }

    /// The changelog entries to show under the ask, if the ready update brought any.
    fn notes(&self) -> Option<&str> {
        match &self.shown {
            Shown::Ready { notes, .. } if !notes.is_empty() => Some(notes),
            _ => None,
        }
    }

    fn buttons(&self, c: Colors, cx: &mut Context<Self>) -> Div {
        let dismiss =
            |id, label| button(id, label, c).on_click(|_, window, _| window.remove_window());
        let row = div().flex().justify_end().gap_2();
        match self.shown {
            Shown::Working(_) => row.child(dismiss("update-hide", "Hide")),
            Shown::Ready { .. } => row.child(dismiss("update-later", "Later")).child(
                primary("update-restart", "Restart Now", c)
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| update::restart(cx))),
            ),
            Shown::UpToDate | Shown::Failed(_) => row.child(dismiss("update-ok", "OK")),
        }
    }
}

/// A finished check's mark, popped in once.
fn mark(glyph: &'static str, color: Hsla, c: Colors) -> AnyElement {
    let base = div()
        .size(px(22.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(color)
        .text_size(px(13.))
        .text_color(c.bg)
        .child(glyph);
    if Motion::enabled() {
        base.with_animation(
            "update-mark",
            Animation::new(motion::PILL).with_easing(|t| Ease::OutQuint.apply(t)),
            |mark, t| mark.opacity(t).size(px(22. * (0.6 + 0.4 * t))),
        )
        .into_any_element()
    } else {
        base.into_any_element()
    }
}

/// The answer Return gives, filled like a switch that is on; `button`'s hover would hide it.
fn primary(id: &'static str, label: &'static str, c: Colors) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(24.))
        .px_3()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .bg(c.accent)
        .text_color(c.bg)
        .cursor_pointer()
        .hover(|style| style.opacity(0.85))
        .child(label)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a ratio for a bar, which needs no more than f32's 24 bits"
)]
fn fraction(got: u64, total: u64) -> f32 {
    (got as f32 / total as f32).clamp(0., 1.)
}

/// Decimal, as Finder counts.
#[expect(
    clippy::cast_precision_loss,
    reason = "shown to one decimal; a download is far below 2^52 bytes"
)]
fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

impl Render for UpdateWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Colors::of(cx.global::<Theme>());
        let (headline, detail) = self.words();
        let working = matches!(self.shown, Shown::Working(_));
        let notes: Option<SharedString> = self.notes().map(|notes| notes.to_owned().into());
        div()
            .key_context("UpdateWindow")
            .track_focus(&self.focus_handle)
            .on_action(|_: &Dismiss, window, _| window.remove_window())
            .on_action(cx.listener(Self::confirm))
            .size_full()
            .flex()
            .flex_col()
            .pt(px(36.))
            .px_5()
            .pb_4()
            .gap_3()
            .bg(c.bg)
            .text_size(px(13.))
            .text_color(c.text)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(!working, |head| head.child(self.indicator(c, window)))
                    .child(div().font_weight(FontWeight::MEDIUM).child(headline)),
            )
            .when(working, |body| body.child(self.indicator(c, window)))
            .child(
                div()
                    .when(notes.is_none(), gpui::Styled::flex_1)
                    .min_h_0()
                    .overflow_hidden()
                    .text_size(px(11.))
                    .text_color(c.muted)
                    .line_clamp(3)
                    .child(detail),
            )
            .when_some(notes, |body, notes| {
                body.child(
                    div()
                        .id("update-notes")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .rounded_md()
                        .border_1()
                        .border_color(c.divider)
                        .bg(c.card)
                        .px_3()
                        .py_2()
                        .text_size(px(11.))
                        .text_color(c.text)
                        .child(notes),
                )
            })
            .child(self.buttons(c, cx))
    }
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, WindowHandle};

    use super::*;

    fn open_windows(cx: &mut TestAppContext) -> Vec<WindowHandle<UpdateWindow>> {
        cx.windows()
            .iter()
            .filter_map(AnyWindowHandle::downcast::<UpdateWindow>)
            .collect()
    }

    fn headline(window: WindowHandle<UpdateWindow>, cx: &mut TestAppContext) -> String {
        window
            .update(cx, |this, _, _| this.words().0.to_string())
            .unwrap()
    }

    #[gpui::test]
    fn the_window_should_follow_the_check_to_its_end(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.bind_keys(bindings());
        });
        let progress = Arc::new(Progress::default());
        cx.update(|cx| show(Shown::Working(progress.clone()), cx));
        cx.run_until_parked();
        let [window] = open_windows(cx)[..] else {
            panic!("one update window");
        };
        assert_eq!(headline(window, cx), "Checking for updates…");

        progress.set(Step::Downloading {
            version: "9.9.9".into(),
            got: 1_500_000,
            total: Some(3_000_000),
        });
        cx.executor().advance_clock(update::POLL);
        cx.run_until_parked();
        let (words, bar) = window
            .update(cx, |this, _, _| (this.words(), this.bar.target()))
            .unwrap();
        assert_eq!(
            (words.0.as_ref(), words.1.as_ref(), bar),
            ("Downloading Kil 9.9.9…", "1.5 MB of 3.0 MB", 0.5)
        );

        cx.update(|cx| {
            show(
                Shown::Ready {
                    version: "9.9.9".into(),
                    notes: "Kil 9.9.9\n• A new thing.".into(),
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(open_windows(cx).len(), 1);
        assert_eq!(headline(window, cx), "Update to Kil 9.9.9?");
        assert_eq!(
            window
                .update(cx, |this, _, _| this.notes().map(str::to_owned))
                .unwrap(),
            Some("Kil 9.9.9\n• A new thing.".to_owned())
        );
        assert!(window.update(cx, |this, _, _| this.poll.is_none()).unwrap());

        // Later: the window goes, and the update waits for Kil to quit.
        window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(Dismiss), cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(open_windows(cx).len(), 0);
    }

    #[test]
    fn sizes_should_read_as_finder_shows_them() {
        assert_eq!(
            (megabytes(0), megabytes(4_570_610), fraction(5, 4)),
            ("0.0 MB".to_owned(), "4.6 MB".to_owned(), 1.)
        );
    }
}
