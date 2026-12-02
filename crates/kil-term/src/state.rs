//! A whole terminal as bytes that a fresh one, of the same size, parses into the same state:
//! what a client gets when it attaches to a session in the server (DESIGN.md §14.5).

use std::fmt::Write as _;

use alacritty_terminal::{
    event::EventListener,
    grid::{Cursor, Dimensions, Row},
    index::{Line, Point},
    sync::FairMutex,
    term::{
        Term, TermMode,
        cell::Cell,
        color::{COUNT, Colors},
    },
    vte::ansi::{CursorShape, CursorStyle, NamedColor},
};

use crate::transcript::Painter;

/// Rows copied out of the terminal per hold of its lock, so a long scrollback never stalls
/// the parser for the whole copy (DESIGN.md §14.5).
const BAND_ROWS: usize = 256;
/// Bytes reserved per cell for the state: colored output runs 2–3+ bytes a cell (a full SGR
/// per style change, UTF-8 chars), so one byte a cell would reallocate and copy the whole
/// buffer on any colored screen.
const BYTES_PER_CELL: usize = 3;
/// Ceiling on the reserve, so a huge scrollback's ×3 stays bounded up front.
const MAX_RESERVE: usize = 16 << 20;

/// Renders `term`, and leaves it as it was: the state stream, and whether the alternate
/// screen was up.
///
/// The state is copied out in bands of [`BAND_ROWS`] rows, the terminal lock released
/// between them, and encoded after the last copy: painting 10,000 rows × 200 columns under
/// the lock held it for ~5 ms and cloned the alternate screen besides (DESIGN.md §14.5).
pub(crate) fn render<T: EventListener>(
    term: &FairMutex<Term<T>>,
    title: Option<&str>,
) -> (Vec<u8>, bool) {
    let state = State::take(term);
    (paint(&state, title), state.alt.is_some())
}

/// What the bytes need, copied out of the terminal under its lock.
struct State {
    /// The primary screen's scrollback and rows, topmost line first.
    rows: Vec<Row<Cell>>,
    /// The number of the topmost line of `rows`.
    topmost: Line,
    /// The primary screen's cursor.
    cursor: Cursor<Cell>,
    /// The alternate screen, while a full-screen program shows it.
    alt: Option<Alt>,
    /// As the bytes set them: the mode flags, the cursor shape and the redefined colors.
    mode: TermMode,
    style: CursorStyle,
    colors: Colors,
}

/// The alternate screen, copied while it is active: re-entering it resets it, so its rows
/// and cursors are put back into the grid as they were.
struct Alt {
    rows: Vec<Row<Cell>>,
    cursor: Cursor<Cell>,
    saved: Cursor<Cell>,
}

impl State {
    fn take<T: EventListener>(term: &FairMutex<Term<T>>) -> Self {
        if term.lock().mode().contains(TermMode::ALT_SCREEN) {
            Self::take_alt(term)
        } else {
            Self::take_primary(term)
        }
    }

    /// No full-screen program: everything to paint is in the active grid.
    fn take_primary<T: EventListener>(term: &FairMutex<Term<T>>) -> Self {
        let (topmost, cursor, mode, style, colors) = {
            let term = term.lock();
            let grid = term.grid();
            (
                grid.topmost_line(),
                grid.cursor.clone(),
                *term.mode(),
                term.cursor_style(),
                *term.colors(),
            )
        };
        Self {
            rows: copy_rows(term),
            topmost,
            cursor,
            alt: None,
            mode,
            style,
            colors,
        }
    }

    /// A full-screen program: alacritty exposes the inactive grid only through the active
    /// one, so the screens are swapped for the copy. Leaving alt is a plain swap; entering
    /// it resets the alt grid and cursor, so the copies are put back exactly.
    fn take_alt<T: EventListener>(term: &FairMutex<Term<T>>) -> Self {
        let alt = {
            let term = term.lock();
            let grid = term.grid();
            Alt {
                rows: (0..grid.screen_lines())
                    .map(|line| grid[line_at(line)].clone())
                    .collect(),
                cursor: grid.cursor.clone(),
                saved: grid.saved_cursor.clone(),
            }
        };
        let (cursor, topmost) = {
            let mut term = term.lock();
            term.swap_alt();
            let grid = term.grid();
            (grid.cursor.clone(), grid.topmost_line())
        };
        let rows = copy_rows(term);
        let (mode, style, colors) = {
            let mut term = term.lock();
            term.swap_alt();
            {
                let grid = term.grid_mut();
                for (line, row) in alt.rows.iter().enumerate() {
                    grid[line_at(line)] = row.clone();
                }
                grid.cursor = alt.cursor.clone();
                grid.saved_cursor = alt.saved.clone();
            }
            (*term.mode(), term.cursor_style(), *term.colors())
        };
        Self {
            rows,
            topmost,
            cursor,
            alt: Some(alt),
            mode,
            style,
            colors,
        }
    }
}

/// Copies every row of the active grid, topmost first, [`BAND_ROWS`] rows per hold of the
/// lock. The pane thread is the only writer, so a copy resumes exactly across bands.
fn copy_rows<T: EventListener>(term: &FairMutex<Term<T>>) -> Vec<Row<Cell>> {
    let (top, count) = {
        let term = term.lock();
        let grid = term.grid();
        let top = grid.topmost_line();
        let count = usize::try_from(grid.bottommost_line().0 - top.0 + 1).unwrap_or_default();
        (top, count)
    };
    let mut rows = Vec::with_capacity(count);
    let mut done = 0;
    while done < count {
        let end = (done + BAND_ROWS).min(count);
        let term = term.lock();
        let grid = term.grid();
        for index in done..end {
            let line = Line(top.0 + i32::try_from(index).unwrap_or(i32::MAX));
            rows.push(grid[line].clone());
        }
        done = end;
    }
    rows
}

/// Encodes the copied state (DESIGN.md §14.5): every row where it belongs, then the
/// cursor's position and pen, the modes, the colors the program redefined and the title.
fn paint(state: &State, title: Option<&str>) -> Vec<u8> {
    let cells = state
        .rows
        .len()
        .saturating_mul(state.rows.first().map_or(0, Row::len));
    let mut paint = Painter::with_capacity(cells.saturating_mul(BYTES_PER_CELL).min(MAX_RESERVE));
    // Every position and color sequence goes through this one buffer, not a `format!` each.
    let mut seq = String::new();
    primary(&mut paint, &state.rows);
    cursor(
        &mut paint,
        &mut seq,
        &state.cursor,
        at(&state.rows, state.topmost, state.cursor.point),
    );
    if let Some(alt) = &state.alt {
        paint.reset();
        paint.raw(b"\x1b[?1049h");
        alternate(&mut paint, &mut seq, &alt.rows);
        cursor(
            &mut paint,
            &mut seq,
            &alt.cursor,
            at(&alt.rows, Line(0), alt.cursor.point),
        );
    }
    modes(&mut paint, &mut seq, state.mode, state.style);
    colors(&mut paint, &mut seq, &state.colors);
    if let Some(title) = title {
        seq.clear();
        seq.extend(title.chars().filter(|c| !c.is_control()));
        paint.raw(b"\x1b]2;");
        paint.raw(seq.as_bytes());
        paint.raw(b"\x07");
    }
    paint.out
}

fn line_at(line: usize) -> Line {
    Line(i32::try_from(line).unwrap_or(i32::MAX))
}

/// The cell `point` names in `rows`, copied topmost-first from `top`.
fn at(rows: &[Row<Cell>], top: Line, point: Point) -> &Cell {
    let row = usize::try_from(point.line.0 - top.0).unwrap_or_default();
    &rows[row][point.column]
}

/// Scrollback and the whole screen, so the history and the screen split where they did.
fn primary(paint: &mut Painter, rows: &[Row<Cell>]) {
    for (index, row) in rows.iter().enumerate() {
        let wrapped = paint.row(row);
        if !wrapped && index + 1 < rows.len() {
            paint.reset();
            paint.raw(b"\r\n");
        }
    }
}

/// Each row at its own position: a full-screen program's screen has no flow to keep.
fn alternate(paint: &mut Painter, seq: &mut String, rows: &[Row<Cell>]) {
    for (line, row) in rows.iter().enumerate() {
        seq.clear();
        let _ = write!(seq, "\x1b[{};1H", line + 1);
        paint.raw(seq.as_bytes());
        paint.row(row);
    }
}

/// The cursor's position, pending wrap and pen.
fn cursor(paint: &mut Painter, seq: &mut String, cursor: &Cursor<Cell>, at_point: &Cell) {
    seq.clear();
    let _ = write!(
        seq,
        "\x1b[{};{}H",
        cursor.point.line.0 + 1,
        cursor.point.column.0 + 1
    );
    paint.raw(seq.as_bytes());
    if cursor.input_needs_wrap {
        // Printing the last cell again leaves the next character to wrap, as it would have.
        paint.cell(at_point);
    }
    paint.reset();
    paint.pen(&cursor.template);
}

fn modes(paint: &mut Painter, seq: &mut String, mode: TermMode, style: CursorStyle) {
    // Each is set or reset explicitly: the new terminal's defaults may differ.
    set(paint, seq, mode.contains(TermMode::APP_CURSOR), "?1");
    set(
        paint,
        seq,
        mode.contains(TermMode::BRACKETED_PASTE),
        "?2004",
    );
    set(paint, seq, mode.contains(TermMode::FOCUS_IN_OUT), "?1004");
    set(
        paint,
        seq,
        mode.contains(TermMode::ALTERNATE_SCROLL),
        "?1007",
    );
    set(paint, seq, mode.contains(TermMode::LINE_WRAP), "?7");
    set(paint, seq, mode.contains(TermMode::SHOW_CURSOR), "?25");
    set(paint, seq, mode.contains(TermMode::INSERT), "4");
    set(
        paint,
        seq,
        mode.contains(TermMode::LINE_FEED_NEW_LINE),
        "20",
    );
    // The mouse reporting modes exclude each other; setting one clears the rest.
    paint.raw(b"\x1b[?1000l");
    for (flag, code) in [
        (TermMode::MOUSE_REPORT_CLICK, "?1000"),
        (TermMode::MOUSE_DRAG, "?1002"),
        (TermMode::MOUSE_MOTION, "?1003"),
    ] {
        if mode.contains(flag) {
            set(paint, seq, true, code);
        }
    }
    set(paint, seq, mode.contains(TermMode::SGR_MOUSE), "?1006");
    set(paint, seq, mode.contains(TermMode::UTF8_MOUSE), "?1005");
    paint.raw(if mode.contains(TermMode::APP_KEYPAD) {
        b"\x1b="
    } else {
        b"\x1b>"
    });
    let shape = match style.shape {
        CursorShape::Block | CursorShape::HollowBlock | CursorShape::Hidden => 1,
        CursorShape::Underline => 3,
        CursorShape::Beam => 5,
    };
    let code = if style.blinking { shape } else { shape + 1 };
    seq.clear();
    let _ = write!(seq, "\x1b[{code} q");
    paint.raw(seq.as_bytes());
}

/// One `CSI [{code} h|l`, set or reset.
fn set(paint: &mut Painter, seq: &mut String, on: bool, code: &str) {
    seq.clear();
    let _ = write!(seq, "\x1b[{code}{}", if on { 'h' } else { 'l' });
    paint.raw(seq.as_bytes());
}

/// Colors the program redefined (OSC 4, 10, 11, 12).
fn colors(paint: &mut Painter, seq: &mut String, colors: &Colors) {
    let named = [
        (NamedColor::Foreground as usize, "10"),
        (NamedColor::Background as usize, "11"),
        (NamedColor::Cursor as usize, "12"),
    ];
    for index in 0..COUNT {
        let Some(rgb) = colors[index] else {
            continue;
        };
        seq.clear();
        if index < 256 {
            let _ = write!(
                seq,
                "\x1b]4;{index};rgb:{:02x}/{:02x}/{:02x}\x07",
                rgb.r, rgb.g, rgb.b
            );
            paint.raw(seq.as_bytes());
        } else if let Some((_, code)) = named.iter().find(|(slot, _)| *slot == index) {
            let _ = write!(
                seq,
                "\x1b]{code};rgb:{:02x}/{:02x}/{:02x}\x07",
                rgb.r, rgb.g, rgb.b
            );
            paint.raw(seq.as_bytes());
        }
    }
}

/// The render as it was before it left the lock, kept as the reference in tests: the banded
/// copy must paint the same bytes as painting straight from the grid did.
#[cfg(test)]
mod single_lock {
    use alacritty_terminal::{
        event::EventListener,
        grid::Grid,
        term::{Term, TermMode, cell::Cell},
    };

    use super::*;

    pub(super) fn render<T: EventListener>(term: &mut Term<T>, title: Option<&str>) -> Vec<u8> {
        let grid = term.grid();
        let mut paint =
            Painter::with_capacity((grid.history_size() + grid.screen_lines()) * grid.columns());
        let alt = term.mode().contains(TermMode::ALT_SCREEN).then(|| {
            let grid = term.grid();
            let rows: Vec<Row<Cell>> = (0..grid.screen_lines())
                .map(|line| grid[line_at(line)].clone())
                .collect();
            (rows, grid.cursor.clone(), grid.saved_cursor.clone())
        });
        if alt.is_some() {
            // Leaving only swaps the grids.
            term.swap_alt();
        }
        primary(&mut paint, term.grid());
        cursor(&mut paint, term.grid());
        if let Some((rows, cursor_then, saved)) = alt {
            term.swap_alt();
            let grid = term.grid_mut();
            for (line, row) in rows.into_iter().enumerate() {
                grid[line_at(line)] = row;
            }
            grid.cursor = cursor_then;
            grid.saved_cursor = saved;
            paint.reset();
            paint.raw(b"\x1b[?1049h");
            alternate(&mut paint, term.grid());
            cursor(&mut paint, term.grid());
        }
        modes(&mut paint, term);
        colors(&mut paint, term);
        if let Some(title) = title {
            paint.raw(b"\x1b]2;");
            let clean: String = title.chars().filter(|c| !c.is_control()).collect();
            paint.raw(clean.as_bytes());
            paint.raw(b"\x07");
        }
        paint.out
    }

    fn primary(paint: &mut Painter, grid: &Grid<Cell>) {
        let mut line = grid.topmost_line();
        let bottom = grid.bottommost_line();
        while line <= bottom {
            let wrapped = paint.row(&grid[line]);
            if !wrapped && line < bottom {
                paint.reset();
                paint.raw(b"\r\n");
            }
            line += 1;
        }
    }

    fn alternate(paint: &mut Painter, grid: &Grid<Cell>) {
        for line in 0..grid.screen_lines() {
            paint.raw(format!("\x1b[{};1H", line + 1).as_bytes());
            paint.row(&grid[line_at(line)]);
        }
    }

    fn cursor(paint: &mut Painter, grid: &Grid<Cell>) {
        let cursor = &grid.cursor;
        let (line, col) = (cursor.point.line.0 + 1, cursor.point.column.0 + 1);
        paint.raw(format!("\x1b[{line};{col}H").as_bytes());
        if cursor.input_needs_wrap {
            // Printing the last cell again leaves the next character to wrap, as it would have.
            paint.cell(&grid[cursor.point.line][cursor.point.column]);
        }
        paint.reset();
        paint.pen(&cursor.template);
    }

    fn modes<T: EventListener>(paint: &mut Painter, term: &Term<T>) {
        let mode = *term.mode();
        let set = |paint: &mut Painter, on: bool, code: &str| {
            paint.raw(format!("\x1b[{code}{}", if on { 'h' } else { 'l' }).as_bytes());
        };
        set(paint, mode.contains(TermMode::APP_CURSOR), "?1");
        set(paint, mode.contains(TermMode::BRACKETED_PASTE), "?2004");
        set(paint, mode.contains(TermMode::FOCUS_IN_OUT), "?1004");
        set(paint, mode.contains(TermMode::ALTERNATE_SCROLL), "?1007");
        set(paint, mode.contains(TermMode::LINE_WRAP), "?7");
        set(paint, mode.contains(TermMode::SHOW_CURSOR), "?25");
        set(paint, mode.contains(TermMode::INSERT), "4");
        set(paint, mode.contains(TermMode::LINE_FEED_NEW_LINE), "20");
        paint.raw(b"\x1b[?1000l");
        for (flag, code) in [
            (TermMode::MOUSE_REPORT_CLICK, "?1000"),
            (TermMode::MOUSE_DRAG, "?1002"),
            (TermMode::MOUSE_MOTION, "?1003"),
        ] {
            if mode.contains(flag) {
                set(paint, true, code);
            }
        }
        set(paint, mode.contains(TermMode::SGR_MOUSE), "?1006");
        set(paint, mode.contains(TermMode::UTF8_MOUSE), "?1005");
        paint.raw(if mode.contains(TermMode::APP_KEYPAD) {
            b"\x1b="
        } else {
            b"\x1b>"
        });
        let style = term.cursor_style();
        let shape = match style.shape {
            CursorShape::Block | CursorShape::HollowBlock | CursorShape::Hidden => 1,
            CursorShape::Underline => 3,
            CursorShape::Beam => 5,
        };
        let code = if style.blinking { shape } else { shape + 1 };
        paint.raw(format!("\x1b[{code} q").as_bytes());
    }

    fn colors<T: EventListener>(paint: &mut Painter, term: &Term<T>) {
        let named = [
            (NamedColor::Foreground as usize, "10"),
            (NamedColor::Background as usize, "11"),
            (NamedColor::Cursor as usize, "12"),
        ];
        for index in 0..COUNT {
            let Some(rgb) = term.colors()[index] else {
                continue;
            };
            let spec = format!("rgb:{:02x}/{:02x}/{:02x}", rgb.r, rgb.g, rgb.b);
            if index < 256 {
                paint.raw(format!("\x1b]4;{index};{spec}\x07").as_bytes());
            } else if let Some((_, code)) = named.iter().find(|(slot, _)| *slot == index) {
                paint.raw(format!("\x1b]{code};{spec}\x07").as_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
    };

    use alacritty_terminal::{event::VoidListener, grid::Grid, index::Column, term::Config};

    use super::*;
    use crate::{session::GridSize, transcript::replay};

    const SIZE: GridSize = GridSize {
        rows: 4,
        cols: 12,
        cell_width: 8,
        cell_height: 16,
    };

    fn term_with(bytes: &[u8]) -> FairMutex<Term<VoidListener>> {
        let config = Config {
            scrolling_history: 100,
            ..Config::default()
        };
        let mut term = Term::new(config, &SIZE, VoidListener);
        replay(&mut term, bytes);
        FairMutex::new(term)
    }

    fn text(grid: &Grid<Cell>) -> Vec<String> {
        let mut line = grid.topmost_line();
        let mut rows = Vec::new();
        while line <= grid.bottommost_line() {
            let row: String = (0..grid.columns())
                .map(|col| grid[line][Column(col)].c)
                .collect();
            rows.push(row.trim_end().to_owned());
            line += 1;
        }
        rows
    }

    /// A copy made from `render`, plus `render` having left the original as it was.
    fn copy_of(original: &FairMutex<Term<VoidListener>>) -> FairMutex<Term<VoidListener>> {
        let before = {
            let term = original.lock();
            (text(term.grid()), term.grid().cursor.point)
        };
        let (bytes, _) = render(original, Some("t"));
        {
            let term = original.lock();
            assert_eq!((text(term.grid()), term.grid().cursor.point), before);
        }
        term_with(&bytes)
    }

    #[test]
    fn render_should_rebuild_scrollback_screen_and_cursor() {
        let original = term_with(b"1\r\n2\r\n3\r\n4\r\n5\r\n$ ab\x1b[1;31m");
        let copy = copy_of(&original);
        let (copy, original) = (copy.lock(), original.lock());
        assert_eq!(text(copy.grid()), text(original.grid()));
        assert_eq!(copy.grid().history_size(), original.grid().history_size());
        assert_eq!(copy.grid().cursor.point, original.grid().cursor.point);
        assert_eq!(
            copy.grid().cursor.template.fg,
            original.grid().cursor.template.fg
        );
    }

    #[test]
    fn render_should_rebuild_the_alternate_screen_and_keep_the_primary() {
        let original = term_with(
            b"shell\r\n$ vim\r\n\x1b[?1049h\x1b[2;3Hvim text\x1b[?1h\x1b[?2004h\x1b[?1002h\x1b[?1006h",
        );
        let copy = copy_of(&original);
        {
            let (copy, original) = (copy.lock(), original.lock());
            assert_eq!(text(copy.grid()), text(original.grid()));
            assert_eq!(copy.grid().cursor.point, original.grid().cursor.point);
            assert_eq!(*copy.mode(), *original.mode());
        }
        // Leaving vim shows the shell again, in both.
        replay(&mut copy.lock(), b"\x1b[?1049l");
        replay(&mut original.lock(), b"\x1b[?1049l");
        {
            let (copy, original) = (copy.lock(), original.lock());
            assert_eq!(text(copy.grid()), text(original.grid()));
            assert_eq!(copy.grid().cursor.point, original.grid().cursor.point);
        }
    }

    #[test]
    fn render_should_keep_a_pending_wrap() {
        let original = term_with(b"123456789012");
        let copy = copy_of(&original);
        replay(&mut copy.lock(), b"x");
        replay(&mut original.lock(), b"x");
        assert_eq!(text(copy.lock().grid()), text(original.lock().grid()));
    }

    #[test]
    fn render_should_keep_steady_cursor_when_program_set_steady() {
        let original = term_with(b"\x1b[2 q");
        let copy = copy_of(&original);
        assert!(!original.lock().cursor_style().blinking);
        assert_eq!(copy.lock().cursor_style(), original.lock().cursor_style());
    }

    #[test]
    fn render_should_keep_blinking_cursor_when_program_set_blinking() {
        let original = term_with(b"\x1b[1 q");
        let copy = copy_of(&original);
        assert!(original.lock().cursor_style().blinking);
        assert_eq!(copy.lock().cursor_style(), original.lock().cursor_style());
    }

    #[test]
    fn render_should_keep_redefined_colors() {
        let original = term_with(b"\x1b]4;1;rgb:12/34/56\x07");
        let copy = copy_of(&original);
        assert_eq!(copy.lock().colors()[1], original.lock().colors()[1]);
    }

    /// A representative screen: scrollback and a wrapped line, named, indexed and true
    /// colors, bold, underline and strikeout, CJK, then an alternate screen with a
    /// positioned cursor, a pending wrap, modes, a program-set cursor shape and redefined
    /// colors.
    const GRID: &[u8] = b"row one\r\n\
        \x1b[1;31mred bold\x1b[0m \xe4\xb8\xad\xe6\x96\x87\r\n\
        \x1b[4;92munder\x1b[0m \x1b[38;5;208midx\x1b[0m\r\n\
        \x1b[38;2;1;2;3mtrue\x1b[0m \x1b[9mstrike\x1b[0m\r\n\
        \x1b[44m0 b g\x1b[0m\r\n\
        row six\r\n\
        row seven\r\n\
        0123456789abcdefgh\r\n\
        \x1b[?1049h\x1b[?1h\x1b[?2004h\x1b[?1004h\x1b[?1002h\x1b[?1006h\x1b[?1007h\
        \x1b[4 q\x1b]4;3;rgb:10/20/30\x07\x1b]10;rgb:aa/bb/cc\x07\x1b]12;rgb:01/02/03\x07\
        \x1b[2;3Halt \x1b[31;4mal\x1b[0m\x1b[1;33m!\x1b[0m\x1b[4;1Habcdefghijkl";

    #[test]
    fn render_should_paint_the_same_bytes_as_under_one_lock() {
        // The banded copy and its out-of-lock encoding, byte for byte against the
        // single-lock render it replaced, on the same grid built the same way.
        let locked = term_with(GRID);
        let expected = single_lock::render(&mut locked.lock(), Some("kil\tt"));
        let banded = term_with(GRID);
        let (bytes, alt_screen) = render(&banded, Some("kil\tt"));
        assert!(alt_screen);
        assert_eq!(bytes, expected);
        assert_eq!(text(banded.lock().grid()), text(locked.lock().grid()));
        assert_eq!(
            banded.lock().grid().cursor.point,
            locked.lock().grid().cursor.point
        );
    }

    #[test]
    fn render_should_not_hold_the_lock_across_a_long_scrollback() {
        // Rows are copied in bands with the lock released between them: a reader must get
        // the terminal while a long render is still copying, not after all of it.
        let mut term = Term::new(
            Config {
                scrolling_history: 10_000,
                ..Config::default()
            },
            &SIZE,
            VoidListener,
        );
        let lines: Vec<u8> = (1..=10_000)
            .flat_map(|n| format!("line {n}\r\n").into_bytes())
            .collect();
        replay(&mut term, &lines);
        let term = Arc::new(FairMutex::new(term));
        let locks = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (term, locks, stop) = (Arc::clone(&term), Arc::clone(&locks), Arc::clone(&stop));
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    drop(term.lock());
                    locks.fetch_add(1, Ordering::AcqRel);
                }
            })
        };
        // The reader is circling the lock before the render starts.
        while locks.load(Ordering::Acquire) == 0 {
            thread::yield_now();
        }
        let before = locks.load(Ordering::Acquire);
        let (bytes, alt_screen) = render(&term, None);
        let during = locks.load(Ordering::Acquire) - before;
        stop.store(true, Ordering::Release);
        reader.join().unwrap();
        assert!(!alt_screen);
        assert!(
            bytes.len() > 10_000,
            "the whole scrollback should be in the stream"
        );
        assert!(
            during > 0,
            "the render held the lock across the whole scrollback"
        );
    }
}
