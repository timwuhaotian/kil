//! Paints a pane's grid: merged backgrounds, grid-locked glyph runs and IME text; and, as a
//! view of its own, the pane's cursor (DESIGN.md §6.2).

use std::ops::Range;

use gpui::{
    Animation, AnimationExt, App, BorderStyle, Bounds, Context, DispatchPhase, Element, ElementId,
    Entity, Focusable, Font, FontStyle, FontWeight, Global, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, MouseButton, MouseMoveEvent, MouseUpEvent,
    PaintQuad, Pixels, Point, Render, ShapedLine, SharedString, StrikethroughStyle, Style,
    Subscription, TextRun, UnderlineStyle, WeakEntity, Window, fill, outline, point, px, relative,
    size,
};
use kil_term::{CellFlags, CursorShape, Frame, GridSize, RenderCell, Rgba};

use crate::{
    motion::{self, Ease, Motion},
    settings::Settings,
    terminal_pane::{Geometry, RowTexts, TerminalInput, TerminalPane},
    theme::{Theme, hsla},
};

const PADDING_X: Pixels = px(10.);
const PADDING_Y: Pixels = px(6.);
const LINE_HEIGHT: f32 = 1.25;

pub struct TerminalElement {
    pane: Entity<TerminalPane>,
}

impl TerminalElement {
    pub fn new(pane: Entity<TerminalPane>) -> Self {
        Self { pane }
    }
}

/// A frame's grid, laid out and ready to paint. Kept in the window's element state between
/// frames, so a dirty frame clears and refills its buffers instead of allocating them
/// (DESIGN.md §6.4).
#[derive(Default)]
pub struct Layout {
    line_height: Pixels,
    backgrounds: Vec<PaintQuad>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    overlays: Vec<(Point<Pixels>, ShapedLine)>,
    /// One row's text, runs and spans; reused per row with the rest of the layout.
    row: RowPlan,
}

/// Colors the element needs, copied out of the theme so `cx` is free for the pane update.
struct Colors {
    default_bg: Rgba,
    foreground: Rgba,
    selection: Hsla,
}

/// Where the grid sits and how it looks: the font it is shaped in and the theme's colors,
/// gathered once per prepaint.
struct Look {
    geometry: Geometry,
    font: Font,
    font_size: Pixels,
    colors: Colors,
}

/// The style of one cell that a glyph run carries: its color and its decoration flags. Bold
/// and italic live here too, but they shape the run's font face (see [`RunStyle::face`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RunStyle {
    fg: Rgba,
    flags: CellFlags,
}

impl RunStyle {
    const DECORATIONS: [CellFlags; 2] = [CellFlags::UNDERLINE, CellFlags::STRIKEOUT];

    fn of(cell: &RenderCell) -> Self {
        let keep = [
            CellFlags::BOLD,
            CellFlags::ITALIC,
            CellFlags::UNDERLINE,
            CellFlags::STRIKEOUT,
        ];
        let flags = keep
            .into_iter()
            .filter(|flag| cell.flags.contains(*flag))
            .fold(CellFlags::default(), |acc, flag| acc | flag);
        Self { fg: cell.fg, flags }
    }

    fn decorated(self) -> bool {
        Self::DECORATIONS
            .iter()
            .any(|flag| self.flags.contains(*flag))
    }

    /// The font face a run is shaped in. A run breaks where it changes, since one shaped line
    /// carries one glyph size and GPUI lays out a font per face.
    fn face(self) -> (bool, bool) {
        (
            self.flags.contains(CellFlags::BOLD),
            self.flags.contains(CellFlags::ITALIC),
        )
    }

    /// Whether `self` and `other` paint identically beyond the font face: same color,
    /// underline and strikethrough. Neighbors like that are one `TextRun` of a shaped line
    /// instead of separate glyph runs (DESIGN.md §6.4).
    fn same_decoration(self, other: Self) -> bool {
        self.fg == other.fg
            && self.flags.contains(CellFlags::UNDERLINE)
                == other.flags.contains(CellFlags::UNDERLINE)
            && self.flags.contains(CellFlags::STRIKEOUT)
                == other.flags.contains(CellFlags::STRIKEOUT)
    }

    fn run(self, len: usize, base: &Font, font_size: Pixels) -> TextRun {
        let color = hsla(self.fg);
        let mut font = base.clone();
        if self.flags.contains(CellFlags::BOLD) {
            font.weight = FontWeight::BOLD;
        }
        if self.flags.contains(CellFlags::ITALIC) {
            font.style = FontStyle::Italic;
        }
        TextRun {
            len,
            font,
            color,
            background_color: None,
            underline: self
                .flags
                .contains(CellFlags::UNDERLINE)
                .then(|| UnderlineStyle {
                    color: Some(color),
                    thickness: hairline(font_size),
                    wavy: false,
                }),
            strikethrough: self
                .flags
                .contains(CellFlags::STRIKEOUT)
                .then(|| StrikethroughStyle {
                    color: Some(color),
                    thickness: hairline(font_size),
                }),
        }
    }
}

/// A stretch of one glyph run with one color, underline and strikethrough: the smallest unit
/// that paints differently, so the smallest unit of a `TextRun`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    /// Byte length of the span's text.
    len: usize,
    /// The span's color and decorations.
    style: RunStyle,
}

/// One glyph run: a maximal stretch of a row's cells with one font face and one grid width.
/// A run is one `shape_line` call; its colors and decorations split it into [`Span`]s, one
/// `TextRun` each (DESIGN.md §6.4).
#[derive(Clone, Debug, PartialEq, Eq)]
struct GlyphRun {
    /// First grid column.
    col: usize,
    /// Byte offset of the run's text in the row's text.
    start: usize,
    /// Byte length of the run's text.
    len: usize,
    /// Double-wide glyphs, laid out at two cells each.
    wide: bool,
    /// The run's [`Span`]s, as indices into the row's span list.
    spans: Range<usize>,
}

/// One row of text being shaped: the row's characters, its glyph runs and their decoration
/// spans, its `TextRun`s. Kept in the [`Layout`], so laying out a row allocates nothing once
/// the buffers have grown to the widest row (DESIGN.md §6.4).
#[derive(Default)]
struct RowPlan {
    /// The row's characters, wide spacers excluded; runs refer to byte ranges in it.
    text: String,
    /// Maximal runs of cells sharing one font face and one width.
    runs: Vec<GlyphRun>,
    /// Color and decoration spans of every run above; one `TextRun` each.
    spans: Vec<Span>,
    /// The `TextRun`s of the run being shaped, reused across runs.
    text_runs: Vec<TextRun>,
}

impl IntoElement for TerminalElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        // One stable id per pane (the enclosing view's id tells panes apart), so `prepaint`
        // and `paint` can pass the laid-out grid through the window's element state
        // (DESIGN.md §6.4).
        Some(ElementId::Name("terminal-grid".into()))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let settings = cx.global::<Settings>();
        let font = gpui::font(settings.font_family.clone());
        let font_size = settings.font_size;
        let theme = cx.global::<Theme>();
        let palette = theme.terminal.clone();
        let colors = Colors {
            default_bg: palette.background,
            foreground: palette.foreground,
            selection: theme.selection_bg,
        };

        let cell_width = cell_width(&font, font_size, window, cx);
        let line_height = (font_size * LINE_HEIGHT).round();
        let geometry = Geometry {
            origin: point(bounds.origin.x + PADDING_X, bounds.origin.y + PADDING_Y),
            cell: size(cell_width, line_height),
        };
        let grid = GridSize {
            rows: count(bounds.size.height - PADDING_Y * 2., line_height),
            cols: count(bounds.size.width - PADDING_X * 2., cell_width),
            cell_width: pixels_u16(cell_width),
            cell_height: pixels_u16(line_height),
        };
        let look = Look {
            geometry,
            font,
            font_size,
            colors,
        };
        self.pane.update(cx, |pane, _| {
            pane.layout(grid, geometry, &palette);
            // The laid-out grid is kept in this element's state: paint draws it from there,
            // and the next prepaint clears and refills the same buffers instead of
            // allocating them (DESIGN.md §6.4).
            window.with_optional_element_state::<Layout, _>(global_id, |state, window| {
                let has_id = state.is_some();
                let mut layout = state.flatten().unwrap_or_default();
                build(&pane.frame, &mut pane.row_texts, &mut layout, &look, window);
                if let Some(text) = &pane.marked_text {
                    layout
                        .overlays
                        .extend(marked(&pane.frame, &look, text, window));
                }
                ((), has_id.then_some(layout))
            });
        });
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        &mut (): &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Draws the grid laid out in prepaint, then hands it back to the element state so its
        // buffers survive to the next frame (DESIGN.md §6.4).
        window.with_optional_element_state::<Layout, _>(global_id, |state, window| {
            let has_id = state.is_some();
            let mut layout = state.flatten().unwrap_or_default();
            for quad in layout.backgrounds.drain(..) {
                window.paint_quad(quad);
            }
            for (origin, line) in &layout.lines {
                if let Err(err) = line.paint(*origin, layout.line_height, window, cx) {
                    log::warn!("glyph paint failed: {err}");
                }
            }
            for (origin, line) in &layout.overlays {
                let _ = line.paint(*origin, layout.line_height, window, cx);
            }
            ((), has_id.then_some(layout))
        });
        // A lost release (dragged out of the window, the window blurred) leaves forwarding
        // stuck: clear it when the window or the pane lost focus, sending the release the
        // program still waits for.
        let forwarding = self.pane.read(cx).forwarding;
        let guarded = self.pane.read(cx).forwarding_guarded;
        let focused = self.pane.read(cx).focus_handle(cx).is_focused(window);
        if forwarding && guarded && (!window.is_window_active() || !focused) {
            self.pane.update(cx, |pane, _| pane.cancel_forwarding());
        }
        // While a drag belongs to the program, the pointer may leave the pane, where the pane's
        // own handlers stop firing: moves and the release are caught at window level instead
        // (capture phase, once per event), so the program's edge autoscroll doesn't stall and
        // the release always arrives. The listeners live one frame; each paint while forwarding
        // registers them again.
        if self.pane.read(cx).forwarding {
            let pane = self.pane.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && event.dragging() {
                    pane.update(cx, |pane, _| {
                        pane.forward_drag(event.position, event.modifiers);
                    });
                }
            });
            let pane = self.pane.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    pane.update(cx, |pane, _| {
                        pane.forward_up(event.position, event.modifiers);
                    });
                }
            });
        }
        // A selection drag is handled at window level only (capture phase, once per event):
        // past the pane's edge the pane's own move handler never fires, and its in-pane
        // branch is gone, so a move is never handled twice and the pane is redrawn only when
        // the drag did something. The move listener is registered every paint, not only while
        // selecting — a press's first moves arrive before the frame that would see it — and
        // gated on the drag inside.
        let pane = self.pane.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture && event.dragging() && pane.read(cx).selecting {
                pane.update(cx, |pane, cx| {
                    if pane.select_drag(event.position) {
                        cx.notify();
                    }
                });
            }
        });
        // The release is caught at window level too, so it arrives wherever the pointer ended
        // up. The listeners live one frame; each paint while selecting registers it again.
        if self.pane.read(cx).selecting {
            let pane = self.pane.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    pane.update(cx, |pane, _| pane.select_up());
                }
            });
        }
        let focus = self.pane.read(cx).focus_handle(cx);
        window.handle_input(
            &focus,
            TerminalInput {
                pane: self.pane.clone(),
            },
            cx,
        );
    }
}

/// Width of one cell for `font` at `size`, remembered across frames.
#[derive(Default)]
struct CellWidth {
    key: Option<(SharedString, Pixels)>,
    width: Pixels,
}

impl Global for CellWidth {}

/// Asking the text system costs a CoreText glyph lookup (measured at ~15% of the UI thread
/// while output streams), so it runs only when the font or size changes.
fn cell_width(font: &Font, size: Pixels, window: &Window, cx: &mut App) -> Pixels {
    let cached = cx.default_global::<CellWidth>();
    if let Some((family, at)) = &cached.key
        && *family == font.family
        && *at == size
    {
        return cached.width;
    }
    let text_system = window.text_system();
    let width = text_system
        .advance(text_system.resolve_font(font), size, 'm')
        .map_or(size * 0.6, |advance| advance.width);
    cx.set_global(CellWidth {
        key: Some((font.family.clone(), size)),
        width,
    });
    width
}

fn build(
    frame: &Frame,
    row_texts: &mut RowTexts,
    layout: &mut Layout,
    look: &Look,
    window: &Window,
) {
    let Geometry { origin, cell } = look.geometry;
    layout.line_height = cell.height;
    layout.backgrounds.clear();
    layout.lines.clear();
    layout.overlays.clear();
    let Layout {
        backgrounds,
        lines,
        row,
        ..
    } = layout;
    for index in 0..frame.rows {
        let cells_in_row = frame.row(index);
        let y = origin.y + cell.height * cells(index);

        let background = |cell: &RenderCell| {
            if cell.flags.contains(CellFlags::SELECTED) {
                Some(look.colors.selection)
            } else {
                (cell.bg != look.colors.default_bg).then(|| hsla(cell.bg))
            }
        };
        let mut col = 0;
        while col < cells_in_row.len() {
            let bg = background(&cells_in_row[col]);
            let start = col;
            while col < cells_in_row.len() && background(&cells_in_row[col]) == bg {
                col += 1;
            }
            if let Some(bg) = bg {
                let bounds = Bounds::new(
                    point(origin.x + cell.width * cells(start), y),
                    size(cell.width * cells(col - start), cell.height),
                );
                backgrounds.push(fill(bounds, bg));
            }
        }

        plan_row(cells_in_row, row);
        for (run_ix, run) in row.runs.iter().enumerate() {
            let text = &row.text[run.start..run.start + run.len];
            // An unchanged run re-shapes from the same `SharedString`: a refcount bump here,
            // and a layout-cache hit inside GPUI, where before each run rebuilt its text as
            // a fresh `String` and `SharedString` every frame (DESIGN.md §5.3, §6.4).
            let shared = row_texts.share(index, run_ix, text);
            row.text_runs.clear();
            for span in &row.spans[run.spans.clone()] {
                row.text_runs
                    .push(span.style.run(span.len, &look.font, look.font_size));
            }
            // One shape_line call per run; its spans paint their own colors and decorations
            // inside that one shaped line (DESIGN.md §6.4).
            let advance = if run.wide {
                cell.width * 2.
            } else {
                cell.width
            };
            let line = window.text_system().shape_line(
                shared,
                look.font_size,
                &row.text_runs,
                Some(advance),
            );
            lines.push((point(origin.x + cell.width * cells(run.col), y), line));
        }
    }
}

/// Splits one row into glyph runs (DESIGN.md §6.2): a run breaks on a wide/narrow boundary or
/// on a change of font face, never on color or decoration. Those become [`Span`]s inside the
/// run — one `TextRun` each — so a whole row of colored cells is one `shape_line` call, not
/// one per cell (DESIGN.md §6.4).
fn plan_row(cells_in_row: &[RenderCell], row: &mut RowPlan) {
    row.text.clear();
    row.runs.clear();
    row.spans.clear();
    let mut col = 0;
    while let Some(first) = cells_in_row.get(col) {
        if first.flags.contains(CellFlags::WIDE_SPACER) {
            col += 1;
            continue;
        }
        // A run never mixes wide and narrow glyphs, so every glyph can be forced onto the
        // grid: fallback fonts (CJK, symbols) would otherwise drift the columns after them.
        let wide = first.flags.contains(CellFlags::WIDE);
        let face = RunStyle::of(first).face();
        let start_col = col;
        let start = row.text.len();
        let span_start = row.spans.len();
        while let Some(next) = cells_in_row.get(col) {
            if next.flags.contains(CellFlags::WIDE_SPACER) {
                col += 1;
                continue;
            }
            if next.flags.contains(CellFlags::WIDE) != wide {
                break;
            }
            let style = RunStyle::of(next);
            if style.face() != face {
                break;
            }
            let len = next.ch.len_utf8();
            let continued = span_start < row.spans.len()
                && row
                    .spans
                    .last()
                    .is_some_and(|span| span.style.same_decoration(style));
            if continued {
                if let Some(span) = row.spans.last_mut() {
                    span.len += len;
                }
            } else {
                row.spans.push(Span { len, style });
            }
            row.text.push(next.ch);
            col += 1;
        }
        // Blank cells paint nothing; keep them only for their underline or strikethrough.
        let blank = row.text[start..].chars().all(|ch| ch == ' ');
        if blank
            && row.spans[span_start..]
                .iter()
                .all(|span| !span.style.decorated())
        {
            row.text.truncate(start);
            row.spans.truncate(span_start);
            continue;
        }
        row.runs.push(GlyphRun {
            col: start_col,
            start,
            len: row.text.len() - start,
            wide,
            spans: span_start..row.spans.len(),
        });
    }
}

/// A pane's cursor, drawn over the pane as a view of its own. A blink then redraws this one
/// quad: when the pane drew it, every blink laid out and painted every glyph of the grid
/// again (~2.9 ms twice a second for a screen of colored text, measured).
///
/// It follows the pane's notifications, since output, scrolling or a resize move the cursor;
/// the blink notifies only this.
pub struct TerminalCursor {
    pane: WeakEntity<TerminalPane>,
    /// The blink's phase.
    pub(crate) visible: bool,
    _pane_changed: Subscription,
}

impl TerminalCursor {
    pub fn new(pane: &Entity<TerminalPane>, cx: &mut Context<Self>) -> Self {
        Self {
            pane: pane.downgrade(),
            visible: true,
            _pane_changed: cx.observe(pane, |_, _, cx| cx.notify()),
        }
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            cx.notify();
        }
    }
}

impl Render for TerminalCursor {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // DESIGN.md §7: a blink fades the cursor over 100ms, ease-in-out. One id per phase
        // restarts the animation on every toggle, as the focus dim does.
        let visible = self.visible;
        if !Motion::enabled() {
            return CursorElement {
                pane: self.pane.clone(),
                opacity: if visible { 1. } else { 0. },
            }
            .into_any_element();
        }
        let id = if visible { "cursor-in" } else { "cursor-out" };
        CursorElement {
            pane: self.pane.clone(),
            opacity: 1.,
        }
        .with_animation(
            ElementId::Name(id.into()),
            Animation::new(motion::BLINK_FADE).with_easing(|t| Ease::InOut.apply(t)),
            move |mut cursor, delta| {
                cursor.opacity = if visible { delta } else { 1. - delta };
                cursor
            },
        )
        .into_any_element()
    }
}

struct CursorElement {
    pane: WeakEntity<TerminalPane>,
    /// The blink's fade phase: 1 draws the cursor, 0 draws nothing.
    opacity: f32,
}

impl IntoElement for CursorElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for CursorElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<PaintQuad>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let color = hsla(cx.global::<Theme>().terminal.cursor);
        let font_size = cx.global::<Settings>().font_size;
        let pane = self.pane.upgrade()?;
        let focused = pane.focus_handle(cx).is_focused(window);
        // The pane's own prepaint, earlier in this frame, laid out the grid and took the
        // frame this reads.
        let pane = pane.read(cx);
        // A dead pane keeps its last screen, not its cursor.
        if pane.ended_badly() {
            return None;
        }
        cursor(
            &pane.frame,
            pane.geometry?,
            color,
            focused,
            pane.marked_text.is_some(),
            hairline(font_size),
            self.opacity,
        )
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        &mut (): &mut Self::RequestLayoutState,
        cursor: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        if let Some(cursor) = cursor.take() {
            window.paint_quad(cursor);
        }
    }
}

fn cursor(
    frame: &Frame,
    geometry: Geometry,
    color: Hsla,
    focused: bool,
    composing: bool,
    bar: Pixels,
    opacity: f32,
) -> Option<PaintQuad> {
    let cursor = frame
        .cursor
        .filter(|cursor| cursor.shape != CursorShape::Hidden)?;
    // A steady cursor ignores the blink phase: always drawn.
    let opacity = if frame.cursor_blinking { opacity } else { 1. };
    if opacity <= 0. {
        return None;
    }
    let Geometry { origin, cell } = geometry;
    let wide = frame
        .row(cursor.row)
        .get(cursor.col)
        .is_some_and(|c| c.flags.contains(CellFlags::WIDE));
    let width = if wide { cell.width * 2. } else { cell.width };
    let at = point(
        origin.x + cell.width * cells(cursor.col),
        origin.y + cell.height * cells(cursor.row),
    );
    let block = Bounds::new(at, size(width, cell.height));
    // Unfocused cursors are hollow; so is a block under composition text, which would
    // otherwise paint over the first character being composed.
    if !focused
        || cursor.shape == CursorShape::HollowBlock
        || (composing && cursor.shape == CursorShape::Block)
    {
        return Some(outline(block, color.opacity(opacity), BorderStyle::Solid));
    }
    Some(match cursor.shape {
        CursorShape::Beam => fill(
            Bounds::new(at, size(bar, cell.height)),
            color.opacity(opacity),
        ),
        CursorShape::Underline => fill(
            Bounds::new(point(at.x, at.y + cell.height - bar), size(width, bar)),
            color.opacity(opacity),
        ),
        // Translucent so the glyph underneath stays readable without a second text pass.
        CursorShape::Block | CursorShape::HollowBlock => fill(block, color.opacity(0.7 * opacity)),
        CursorShape::Hidden => return None,
    })
}

/// A hairline scaled from the font size: 1px at 13pt and up from there.
fn hairline(font_size: Pixels) -> Pixels {
    px((f32::from(font_size) / 13.).round().max(1.))
}

/// IME composition text drawn over the cursor cell, underlined. A long composition shifts
/// left so it stays inside the grid instead of overflowing the pane's right edge.
fn marked(
    frame: &Frame,
    look: &Look,
    text: &str,
    window: &Window,
) -> Option<(Point<Pixels>, ShapedLine)> {
    let cursor = frame.cursor?;
    let Geometry { origin, cell } = look.geometry;
    let color = hsla(look.colors.foreground);
    let run = TextRun {
        len: text.len(),
        font: look.font.clone(),
        color,
        background_color: Some(look.colors.selection),
        underline: Some(UnderlineStyle {
            color: Some(color),
            thickness: hairline(look.font_size),
            wavy: false,
        }),
        strikethrough: None,
    };
    let line = window.text_system().shape_line(
        SharedString::from(text.to_owned()),
        look.font_size,
        &[run],
        None,
    );
    let right = origin.x + cell.width * cells(frame.cols);
    let mut at = point(
        origin.x + cell.width * cells(cursor.col),
        origin.y + cell.height * cells(cursor.row),
    );
    let over = at.x + line.width - right;
    if over > px(0.) {
        let shifted = at.x - over;
        at.x = if shifted > origin.x {
            shifted
        } else {
            origin.x
        };
    }
    Some((at, line))
}

/// A grid index as a multiplier for pixel math.
#[expect(
    clippy::cast_precision_loss,
    reason = "grid indices are far below 2^24"
)]
pub fn cells(n: usize) -> f32 {
    n as f32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 1..=u16::MAX first"
)]
fn count(available: Pixels, cell: Pixels) -> u16 {
    (available / cell).floor().clamp(1., f32::from(u16::MAX)) as u16
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0..=u16::MAX first"
)]
fn pixels_u16(pixels: Pixels) -> u16 {
    f32::from(pixels).round().clamp(0., f32::from(u16::MAX)) as u16
}

#[cfg(test)]
mod tests {
    use kil_term::CursorSnapshot;

    use super::*;

    fn frame(blinking: bool) -> Frame {
        Frame {
            cursor: Some(CursorSnapshot {
                row: 0,
                col: 0,
                shape: CursorShape::Block,
            }),
            cursor_blinking: blinking,
            ..Frame::default()
        }
    }

    fn geometry() -> Geometry {
        Geometry {
            origin: point(px(0.), px(0.)),
            cell: size(px(8.), px(16.)),
        }
    }

    fn cell(ch: char, fg: Rgba, flags: CellFlags) -> RenderCell {
        RenderCell {
            ch,
            fg,
            bg: Rgba::default(),
            flags,
        }
    }

    fn plan(cells: &[RenderCell]) -> RowPlan {
        let mut row = RowPlan::default();
        plan_row(cells, &mut row);
        row
    }

    #[test]
    fn a_colored_underlined_row_should_shape_as_one_run_with_decoration_spans() {
        let red = Rgba::hex(0xff_00_00);
        let green = Rgba::hex(0x00_ff_00);
        let cells = [
            cell('a', red, CellFlags::UNDERLINE),
            cell('b', red, CellFlags::UNDERLINE),
            cell('c', green, CellFlags::UNDERLINE),
            cell('d', green, CellFlags::default()),
        ];
        let row = plan(&cells);
        // The whole colored row is one shaped line: colors and decorations are spans inside
        // it, not separate runs.
        assert_eq!(row.runs.len(), 1);
        assert!(row.runs.len() < cells.len());
        assert_eq!(row.text, "abcd");
        let run = &row.runs[0];
        assert_eq!((run.col, run.start, run.len, run.wide), (0, 0, 4, false));
        // The spans of the merge keep every color/underline boundary exactly.
        let spans = &row.spans[run.spans.clone()];
        assert_eq!(spans.len(), 3, "one TextRun per color/decoration change");
        assert_eq!((spans[0].len, spans[0].style.fg), (2, red));
        assert_eq!((spans[1].len, spans[1].style.fg), (1, green));
        assert_eq!((spans[2].len, spans[2].style.fg), (1, green));
        // Building the TextRuns from the spans preserves the decoration spans through the
        // merge.
        let font = gpui::font("Menlo");
        let runs: Vec<TextRun> = spans
            .iter()
            .map(|span| span.style.run(span.len, &font, px(13.)))
            .collect();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].len, 2);
        assert_eq!(runs[0].color, hsla(red));
        assert!(runs[0].underline.is_some());
        assert!(runs[0].strikethrough.is_none());
        assert_eq!(runs[1].color, hsla(green));
        assert!(runs[1].underline.is_some());
        assert!(runs[2].underline.is_none());
        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), 4);
    }

    #[test]
    fn a_bold_stretch_should_start_a_new_run() {
        let fg = Rgba::hex(0xff_ff_ff);
        let cells = [
            cell('a', fg, CellFlags::default()),
            cell('b', fg, CellFlags::BOLD),
            cell('c', fg, CellFlags::BOLD),
        ];
        let row = plan(&cells);
        assert_eq!(row.runs.len(), 2, "the face change starts a run");
        assert_eq!(row.runs[0].col, 0);
        assert_eq!(
            (row.runs[1].col, row.runs[1].start, row.runs[1].len),
            (1, 1, 2)
        );
        assert_eq!(
            row.spans.len(),
            2,
            "spans never merge across a glyph-run break"
        );
    }

    #[test]
    fn wide_characters_should_keep_their_own_runs() {
        let fg = Rgba::hex(0xff_ff_ff);
        let cells = [
            cell('a', fg, CellFlags::default()),
            cell('広', fg, CellFlags::WIDE),
            cell(' ', fg, CellFlags::WIDE_SPACER),
            cell('b', fg, CellFlags::default()),
        ];
        let row = plan(&cells);
        assert_eq!(row.text, "a広b", "wide spacers carry no glyph");
        assert_eq!(row.runs.len(), 3);
        assert_eq!((row.runs[0].col, row.runs[0].wide), (0, false));
        assert_eq!((row.runs[1].col, row.runs[1].wide), (1, true));
        assert_eq!(
            (row.runs[1].start, row.runs[1].len),
            (1, 3),
            "广 is three bytes"
        );
        assert_eq!(
            (row.runs[2].col, row.runs[2].start, row.runs[2].len),
            (3, 4, 1)
        );
    }

    #[test]
    fn blank_cells_should_be_skipped_unless_decorated() {
        let fg = Rgba::hex(0xff_ff_ff);
        let plain = plan(&[
            cell(' ', fg, CellFlags::default()),
            cell(' ', fg, CellFlags::default()),
        ]);
        assert!(plain.runs.is_empty(), "blank cells paint nothing");
        assert_eq!(plain.text, "");
        let underlined = plan(&[cell(' ', fg, CellFlags::UNDERLINE)]);
        assert_eq!(underlined.runs.len(), 1, "kept for its underline");
        assert_eq!(underlined.text, " ");
    }

    #[test]
    fn cursor_should_stay_visible_when_steady_during_blink_off_phase() {
        let frame = frame(false);
        let quad = cursor(
            &frame,
            geometry(),
            hsla(Rgba::hex(0xff_ff_ff)),
            true,
            false,
            px(1.),
            0.,
        );
        assert!(quad.is_some());
    }

    #[test]
    fn cursor_should_hide_when_blinking_during_blink_off_phase() {
        let frame = frame(true);
        let quad = cursor(
            &frame,
            geometry(),
            hsla(Rgba::hex(0xff_ff_ff)),
            true,
            false,
            px(1.),
            0.,
        );
        assert!(quad.is_none());
    }
}
