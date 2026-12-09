//! A terminal's state written as escape sequences: fed to a new terminal of
//! the same emulator (alacritty) and size, they make it the same, so a tab
//! that connects to a kept terminal starts where the keeper's copy is and
//! then takes the raw output after it.
//!
//! Only take one while the parser is between sequences
//! (`Processor::is_ground`): bytes the program writes after it go to the tab
//! as they are, and the tab's parser starts from the ground state.

use alacritty_terminal::grid::{Cursor, Dimensions, Grid};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags, Hyperlink};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{
    CharsetIndex, Color, CursorShape, CursorStyle, NamedColor, StandardCharset,
};
use std::io::Write as _;
use std::ops::Range;
use unicode_width::UnicodeWidthChar as _;

/// The flags SGR sets; the others come from where a cell is.
const STYLE_FLAGS: Flags = Flags::INVERSE
    .union(Flags::BOLD)
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::DIM)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT);

/// Writes the state of `term`, whose parser last printed `preceding`.
pub fn encode<T>(term: &Term<T>, preceding: Option<char>) -> Vec<u8> {
    let mut out = Writer::default();
    // A full reset clears both screens, the scrollback, the cursors, the
    // margins, the tab stops, the modes and the charsets, but not the colors.
    out.raw(b"\x1bc\x1b]104\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07");
    out.colors(term.colors());
    out.tab_stops(term.tab_stops());

    let alternate = term.mode().contains(TermMode::ALT_SCREEN);
    let (main, alternate_grid) = if alternate {
        (term.inactive_grid(), Some(term.grid()))
    } else {
        (term.grid(), None)
    };
    // Entering the alternate screen (1049, the only switch this alacritty
    // takes) sets the primary saved cursor to the primary cursor, so the
    // primary one is only set on the primary screen. The saved cursor goes
    // first: its pending wrap needs a write at its cell, which would clear
    // that cell's wrap flag if the cell were already there.
    if !alternate {
        // The alternate screen keeps its saved cursor for the next program
        // that enters it.
        let unused = term.inactive_grid();
        if unused.saved_cursor != Cursor::default() {
            let pen = out.pen.clone();
            out.raw(b"\x1b[?1049h");
            out.saved_cursor(&unused.saved_cursor, unused.columns());
            out.raw(b"\x1b[?1049l");
            out.pen = pen;
        }
        out.saved_cursor(&main.saved_cursor, main.columns());
    }
    out.screen(main, false);
    if let Some(grid) = alternate_grid {
        out.cursor_point(main, &main.cursor, None);
        out.cursor_look(&main.cursor);
        out.raw(b"\x1b[?1049h");
        out.saved_cursor(&grid.saved_cursor, grid.columns());
        // Entering it filled the screen with the cursor's background, so
        // every cell goes.
        out.screen(grid, true);
    }

    let grid = term.grid();
    let region = term.scroll_region().clone();
    // Moves the cursor home, as does origin mode below.
    let _ = write!(out.bytes, "\x1b[{};{}r", region.start.0 + 1, region.end.0);
    // A cursor where the saved one is, as after `ESC 8`, comes back with
    // `ESC 8`: its pending wrap may be in a cell that already wrapped, whose
    // flag a write would clear, and in origin mode it may be outside the
    // scrolling region, where no position can put it.
    let restores_saved = grid.cursor.point == grid.saved_cursor.point
        && grid.cursor.input_needs_wrap == grid.saved_cursor.input_needs_wrap;
    let rewrites_a_cell = !restores_saved
        && grid.cursor.input_needs_wrap
        && grid.cursor.point.column.0 + 1 == grid.columns();
    if let Some(character) = preceding.filter(|_| !rewrites_a_cell) {
        out.preceding_char(grid, character);
    }
    out.modes(*term.mode());
    if restores_saved {
        out.raw(b"\x1b8");
        out.pen = Pen::of(&grid.saved_cursor.template);
        out.cursor_look(&grid.cursor);
    } else {
        let origin = term.mode().contains(TermMode::ORIGIN).then_some(region);
        out.cursor_point(grid, &grid.cursor, origin);
        out.cursor_look(&grid.cursor);
    }
    out.raw(match term.active_charset() {
        CharsetIndex::G1 => b"\x0e",
        _ => b"\x0f",
    });
    // Last, so that the writes above don't shift cells.
    if term.mode().contains(TermMode::INSERT) {
        out.raw(b"\x1b[4h");
    }
    let _ = write!(out.bytes, "\x1b]2;{}\x07", term.title().unwrap_or_default());
    out.cursor_style(term.program_cursor_style());
    out.bytes
}

/// The screen of `term` as a tab that only watches it shows it: drawn over
/// the alternate screen of a terminal `columns` wide and `lines` tall, cut
/// to that size, with `note` in reverse on its last line, which the
/// sidebar's message box keeps in view right above it. Output that draws the
/// whole screen each time, as it doesn't follow the parser.
pub fn view<T>(term: &Term<T>, columns: usize, lines: usize, note: &str) -> Vec<u8> {
    let mut out = Writer::default();
    out.raw(b"\x1b[0m\x1b]8;;\x1b\\");
    let grid = term.grid();
    let shown_lines = lines.saturating_sub(1);
    let shown_columns = columns.min(grid.columns());
    for line in 0..shown_lines {
        let _ = write!(out.bytes, "\x1b[{};1H", line + 1);
        if line < grid.screen_lines() {
            let row = &grid[Line(line as i32)];
            for column in 0..shown_columns {
                let cell = &row[Column(column)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) && column > 0 {
                    continue;
                }
                // A wide character the cut would halve.
                if cell.flags.contains(Flags::WIDE_CHAR) && column + 1 == shown_columns {
                    out.cell_as(cell, ' ');
                } else {
                    out.cell(cell);
                }
            }
        }
        out.pen(&Pen::default());
        out.raw(b"\x1b[K");
    }
    if lines > 0 {
        // A tab narrower than the note shows its last sentence, which says
        // what to do. Since 2026-11-18 a terminal's note is 68 columns long,
        // 49 before, and a tab of 49 to 67 columns lost the end of "Press
        // Enter to show it here.", the one place that tells how to get the
        // terminal back.
        let note = match note.rsplit_once(". ") {
            Some((_, last)) if note.chars().count() > columns => last,
            _ => note,
        };
        let note: String = note.chars().take(columns).collect();
        let _ = write!(out.bytes, "\x1b[{lines};1H\x1b[7m{note}\x1b[0m\x1b[K");
    }
    out.bytes
}

/// What SGR and OSC 8 set for the cells written next.
#[derive(Clone, PartialEq)]
struct Pen {
    fg: Color,
    bg: Color,
    flags: Flags,
    underline: Option<Color>,
    link: Option<Hyperlink>,
}

impl Default for Pen {
    fn default() -> Self {
        Pen::of(&Cell::default())
    }
}

impl Pen {
    fn of(cell: &Cell) -> Pen {
        Pen {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags & STYLE_FLAGS,
            underline: cell.underline_color(),
            link: cell.hyperlink(),
        }
    }
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    pen: Pen,
}

/// How a row ends, for the next one.
#[derive(Clone, Copy, PartialEq)]
enum RowEnd {
    Line,
    Wrap,
    /// It wraps before a wide character that didn't fit, whose writing
    /// makes the row's last cell and the wrap.
    WrapBeforeWide,
}

impl Writer {
    fn raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn colors(&mut self, colors: &Colors) {
        for index in 0..=NamedColor::Cursor as usize {
            let Some(rgb) = colors[index] else {
                continue;
            };
            let spec = format!("rgb:{:02x}/{:02x}/{:02x}", rgb.r, rgb.g, rgb.b);
            let _ = match index {
                0..=255 => write!(self.bytes, "\x1b]4;{index};{spec}\x07"),
                _ => {
                    let code = 10 + index - NamedColor::Foreground as usize;
                    write!(self.bytes, "\x1b]{code};{spec}\x07")
                }
            };
        }
    }

    fn tab_stops(&mut self, stops: &[bool]) {
        self.raw(b"\x1b[3g");
        for (column, _) in stops.iter().enumerate().filter(|(_, stop)| **stop) {
            let _ = write!(self.bytes, "\x1b[1;{}H\x1bH", column + 1);
        }
    }

    fn pen(&mut self, pen: &Pen) {
        if self.pen.fg != pen.fg
            || self.pen.bg != pen.bg
            || self.pen.flags != pen.flags
            || self.pen.underline != pen.underline
        {
            self.raw(b"\x1b[0");
            let flags = pen.flags;
            for (flag, code) in [
                (Flags::BOLD, ";1"),
                (Flags::DIM, ";2"),
                (Flags::ITALIC, ";3"),
                (Flags::UNDERLINE, ";4"),
                (Flags::DOUBLE_UNDERLINE, ";4:2"),
                (Flags::UNDERCURL, ";4:3"),
                (Flags::DOTTED_UNDERLINE, ";4:4"),
                (Flags::DASHED_UNDERLINE, ";4:5"),
                (Flags::INVERSE, ";7"),
                (Flags::HIDDEN, ";8"),
                (Flags::STRIKEOUT, ";9"),
            ] {
                if flags.contains(flag) {
                    self.raw(code.as_bytes());
                }
            }
            self.color(pen.fg, 30, 90, 38);
            self.color(pen.bg, 40, 100, 48);
            match pen.underline {
                Some(Color::Spec(rgb)) => {
                    let _ = write!(self.bytes, ";58;2;{};{};{}", rgb.r, rgb.g, rgb.b);
                }
                Some(Color::Indexed(index)) => {
                    let _ = write!(self.bytes, ";58;5;{index}");
                }
                Some(Color::Named(named)) if (named as usize) < 16 => {
                    let _ = write!(self.bytes, ";58;5;{}", named as usize);
                }
                _ => {}
            }
            self.raw(b"m");
        }
        if self.pen.link != pen.link {
            let _ = match &pen.link {
                Some(link) => write!(self.bytes, "\x1b]8;id={};{}\x1b\\", link.id(), link.uri()),
                None => write!(self.bytes, "\x1b]8;;\x1b\\"),
            };
        }
        self.pen = pen.clone();
    }

    /// The SGR parameters of `color`, after a reset made it the default.
    fn color(&mut self, color: Color, normal: usize, bright: usize, extended: usize) {
        let _ = match color {
            Color::Named(named) => match named as usize {
                index @ 0..=7 => write!(self.bytes, ";{}", normal + index),
                index @ 8..=15 => write!(self.bytes, ";{}", bright + index - 8),
                _ => Ok(()),
            },
            Color::Indexed(index) => write!(self.bytes, ";{extended};5;{index}"),
            Color::Spec(rgb) => write!(self.bytes, ";{extended};2;{};{};{}", rgb.r, rgb.g, rgb.b),
        };
    }

    /// Writes `cell` where the cursor is, `character` in place of its own.
    fn cell_as(&mut self, cell: &Cell, character: char) {
        self.pen(&Pen::of(cell));
        let mut buffer = [0; 4];
        self.raw(character.encode_utf8(&mut buffer).as_bytes());
        for character in cell.zerowidth().unwrap_or_default() {
            self.raw(character.encode_utf8(&mut buffer).as_bytes());
        }
    }

    fn cell(&mut self, cell: &Cell) {
        // A cell a tab moved over holds a tab, which this writes as the
        // space it shows: the tab stops it went by may be gone.
        let character = if cell.c == '\t' || cell.c.is_control() {
            ' '
        } else {
            cell.c
        };
        self.cell_as(cell, character);
    }

    /// Writes the rows of `grid`, its scrollback first, which scrolls up into
    /// the scrollback as it goes, and leaves the cursor on the last row. With
    /// `every_cell` it writes also the empty cells at the end of rows.
    fn screen(&mut self, grid: &Grid<Cell>, every_cell: bool) {
        let columns = grid.columns();
        let last = Column(columns - 1);
        self.raw(b"\x1b[H");
        let top = grid.topmost_line().0;
        let bottom = grid.screen_lines() as i32;
        let mut previous = RowEnd::Line;
        for line in top..bottom {
            let row = &grid[Line(line)];
            if line > top {
                match previous {
                    RowEnd::Line => {
                        // A new row at the bottom takes the pen's background.
                        self.pen(&Pen::default());
                        self.raw(b"\r\n");
                    }
                    // A space wraps the row before as the program's text did;
                    // the row's own first cell goes over it.
                    RowEnd::Wrap => {
                        self.pen(&Pen::default());
                        self.raw(b" \r");
                    }
                    RowEnd::WrapBeforeWide => {}
                }
            }
            let end_cell = &row[last];
            let next_is_wide = line + 1 < bottom
                && grid[Line(line + 1)][Column(0)].flags.contains(Flags::WIDE_CHAR);
            let end = if !end_cell.flags.contains(Flags::WRAPLINE) || line + 1 == bottom {
                RowEnd::Line
            } else if end_cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) && next_is_wide {
                RowEnd::WrapBeforeWide
            } else {
                RowEnd::Wrap
            };
            // The wide character that wrapped into this row made it with its
            // own background.
            let every_cell = every_cell || previous == RowEnd::WrapBeforeWide;
            let written = match end {
                RowEnd::Wrap => columns,
                RowEnd::WrapBeforeWide => columns - 1,
                RowEnd::Line if every_cell => columns,
                RowEnd::Line => (0..columns)
                    .rev()
                    .find(|&column| !is_blank(&row[Column(column)]))
                    .map_or(0, |column| column + 1),
            };
            for column in 0..written {
                let cell = &row[Column(column)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                    && column > 0
                    && row[Column(column - 1)].flags.contains(Flags::WIDE_CHAR)
                {
                    continue;
                }
                if cell.flags.contains(Flags::WIDE_CHAR) && column + 1 == columns {
                    self.cell_as(cell, ' ');
                } else {
                    self.cell(cell);
                }
            }
            previous = end;
        }
        self.wrap_bottom_row(grid);
    }

    /// Puts the cursor at `cursor`'s place, with its pending wrap when it's
    /// in the last column. A pending wrap comes from writing the last cell,
    /// so this writes that cell again. `origin` is the scrolling region in
    /// origin mode, where positions count from its top.
    fn cursor_point(
        &mut self,
        grid: &Grid<Cell>,
        cursor: &Cursor<Cell>,
        origin: Option<Range<Line>>,
    ) {
        let last = Column(grid.columns() - 1);
        let point = cursor.point;
        let row = &grid[point.line];
        let wide_at_end = point.column == last
            && last.0 > 0
            && row[last].flags.contains(Flags::WIDE_CHAR_SPACER)
            && row[last - 1].flags.contains(Flags::WIDE_CHAR);
        let column = if cursor.input_needs_wrap && wide_at_end {
            last - 1
        } else {
            point.column
        };
        let line = match &origin {
            Some(region) => (point.line.0 - region.start.0).max(0),
            None => point.line.0,
        };
        let _ = write!(self.bytes, "\x1b[{};{}H", line + 1, column.0 + 1);
        if cursor.input_needs_wrap && point.column == last {
            self.rewrite_end(grid, point.line);
        }
    }

    /// Writes the last cell of row `line` again where the cursor is, or the
    /// wide character in the last two cells from one cell before, which
    /// leaves a wrap pending.
    fn rewrite_end(&mut self, grid: &Grid<Cell>, line: Line) {
        let last = Column(grid.columns() - 1);
        let row = &grid[line];
        self.raw(b"\x1b(B\x0f");
        if last.0 > 0
            && row[last].flags.contains(Flags::WIDE_CHAR_SPACER)
            && row[last - 1].flags.contains(Flags::WIDE_CHAR)
        {
            self.cell(&row[last - 1]);
        } else {
            self.cell(&row[last]);
        }
    }

    /// A wrap from the bottom row scrolls, so a bottom row that wrapped (an
    /// inserted line pushed it there) wraps here below a scrolling region
    /// that ends above it, and gets its first cell back.
    fn wrap_bottom_row(&mut self, grid: &Grid<Cell>) {
        let lines = grid.screen_lines();
        let last = Column(grid.columns() - 1);
        let bottom = Line(lines as i32 - 1);
        let row = &grid[bottom];
        if lines < 2 || !row[last].flags.contains(Flags::WRAPLINE) {
            return;
        }
        let wide_at_end = last.0 > 0
            && row[last].flags.contains(Flags::WIDE_CHAR_SPACER)
            && row[last - 1].flags.contains(Flags::WIDE_CHAR);
        let column = if wide_at_end { last.0 } else { last.0 + 1 };
        let _ = write!(self.bytes, "\x1b[1;{}r\x1b[{lines};{column}H", lines - 1);
        self.rewrite_end(grid, bottom);
        self.pen(&Pen::default());
        self.raw(b" ");
        if !is_blank(&row[Column(0)]) {
            let _ = write!(self.bytes, "\x1b[{lines};1H");
            self.cell(&row[Column(0)]);
        }
        self.raw(b"\x1b[r");
    }

    /// Sets the cursor's pen and charsets.
    fn cursor_look(&mut self, cursor: &Cursor<Cell>) {
        self.pen(&Pen::of(&cursor.template));
        for (index, designator) in [
            (CharsetIndex::G0, b'('),
            (CharsetIndex::G1, b')'),
            (CharsetIndex::G2, b'*'),
            (CharsetIndex::G3, b'+'),
        ] {
            let charset = match cursor.charsets[index] {
                StandardCharset::Ascii => b'B',
                StandardCharset::SpecialCharacterAndLineDrawing => b'0',
            };
            self.raw(&[0x1b, designator, charset]);
        }
    }

    /// Sets the saved cursor on an empty screen, before its cells come; the
    /// rows written later scroll under it.
    fn saved_cursor(&mut self, cursor: &Cursor<Cell>, columns: usize) {
        let point = cursor.point;
        let _ = write!(self.bytes, "\x1b[{};{}H", point.line.0 + 1, point.column.0 + 1);
        if cursor.input_needs_wrap && point.column.0 + 1 == columns {
            // Any character in the last column leaves the wrap pending; an
            // empty space is what the cell is until its row is written.
            self.pen(&Pen::default());
            self.raw(b"\x1b(B\x0f ");
        }
        self.cursor_look(cursor);
        self.raw(b"\x1b7\x1b(B\x1b)B\x1b*B\x1b+B\x0f");
    }

    /// Makes `character` the one `CSI b` repeats next: writes again a cell
    /// that holds it, or prints it in empty cells and erases them. The
    /// rewrite of the cursor's cell for a pending wrap prints last instead,
    /// which is mostly the character the program printed last anyway.
    fn preceding_char(&mut self, grid: &Grid<Cell>, character: char) {
        let width = character.width().unwrap_or(0);
        if width == 0 || character.is_control() {
            return;
        }
        let columns = grid.columns();
        let lines = 0..grid.screen_lines() as i32;
        // Not the last column, whose wrap flag a write clears, nor a wide
        // character in the first two, whose write clears the placeholder for
        // it at the end of the row above.
        let holder = lines.clone().rev().find_map(|line| {
            let row = &grid[Line(line)];
            (0..columns.saturating_sub(width))
                .find(|&column| {
                    let cell = &row[Column(column)];
                    cell.c == character
                        && cell.zerowidth().is_none_or(<[char]>::is_empty)
                        && !cell.flags.intersects(
                            Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER,
                        )
                        && !(cell.flags.contains(Flags::WIDE_CHAR) && column <= 1)
                })
                .map(|column| (line, column))
        });
        if let Some((line, column)) = holder {
            let _ = write!(self.bytes, "\x1b[{};{}H\x1b(B\x0f", line + 1, column + 1);
            self.cell(&grid[Line(line)][Column(column)]);
            return;
        }
        let place = lines.rev().find_map(|line| {
            let row = &grid[Line(line)];
            (0..=columns.saturating_sub(width))
                .find(|&column| {
                    (column..column + width).all(|column| is_blank(&row[Column(column)]))
                })
                .map(|column| (line, column))
        });
        let Some((line, column)) = place else {
            return;
        };
        self.pen(&Pen::default());
        let mut buffer = [0; 4];
        let _ = write!(self.bytes, "\x1b[{};{}H\x1b(B\x0f", line + 1, column + 1);
        self.raw(character.encode_utf8(&mut buffer).as_bytes());
        let _ = write!(self.bytes, "\x1b[{};{}H\x1b[{width}X", line + 1, column + 1);
    }

    fn modes(&mut self, mode: TermMode) {
        let private = |on: bool, code: u16| format!("\x1b[?{code}{}", if on { 'h' } else { 'l' });
        let mut sequence = String::new();
        for (flag, code) in [
            (TermMode::SHOW_CURSOR, 25),
            (TermMode::APP_CURSOR, 1),
            (TermMode::BRACKETED_PASTE, 2004),
            (TermMode::LINE_WRAP, 7),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::ALTERNATE_SCROLL, 1007),
            (TermMode::URGENCY_HINTS, 1042),
            (TermMode::UTF8_MOUSE, 1005),
            (TermMode::SGR_MOUSE, 1006),
        ] {
            sequence.push_str(&private(mode.contains(flag), code));
        }
        // One mouse mode at a time; setting one clears the others.
        for (flag, code) in [
            (TermMode::MOUSE_REPORT_CLICK, 1000),
            (TermMode::MOUSE_DRAG, 1002),
            (TermMode::MOUSE_MOTION, 1003),
        ] {
            if mode.contains(flag) {
                sequence.push_str(&private(true, code));
            }
        }
        sequence.push_str(if mode.contains(TermMode::APP_KEYPAD) {
            "\x1b="
        } else {
            "\x1b>"
        });
        if mode.contains(TermMode::LINE_FEED_NEW_LINE) {
            sequence.push_str("\x1b[20h");
        }
        if mode.contains(TermMode::ORIGIN) {
            sequence.push_str("\x1b[?6h");
        }
        self.raw(sequence.as_bytes());
    }

    fn cursor_style(&mut self, style: Option<CursorStyle>) {
        let code = match style {
            None => 0,
            Some(style) => {
                let steady = usize::from(!style.blinking);
                match style.shape {
                    CursorShape::Block => 1 + steady,
                    CursorShape::Underline => 3 + steady,
                    CursorShape::Beam => 5 + steady,
                    CursorShape::HollowBlock | CursorShape::Hidden => 0,
                }
            }
        };
        let _ = write!(self.bytes, "\x1b[{code} q");
    }
}

/// A cell as a new row has it.
fn is_blank(cell: &Cell) -> bool {
    cell.c == ' '
        && cell.fg == Color::Named(NamedColor::Foreground)
        && cell.bg == Color::Named(NamedColor::Background)
        && cell.flags.is_empty()
        && cell.zerowidth().is_none_or(<[char]>::is_empty)
        && cell.underline_color().is_none()
        && cell.hyperlink().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::Processor;

    struct Copy {
        term: Term<VoidListener>,
        parser: Processor,
    }

    impl Copy {
        fn new(columns: usize, lines: usize, history: usize) -> Copy {
            let config = Config { scrolling_history: history, ..Config::default() };
            Copy {
                term: Term::new(config, &TermSize::new(columns, lines), VoidListener),
                parser: Processor::new(),
            }
        }

        fn feed(&mut self, bytes: &[u8]) {
            self.parser.advance(&mut self.term, bytes);
        }

        /// What the keeper does before it takes a snapshot: it ends a
        /// synchronized update, and drops a sequence that doesn't end.
        fn settle(&mut self) {
            self.parser.stop_sync(&mut self.term);
            if !self.parser.is_ground() {
                self.parser.cancel();
            }
        }
    }

    /// Links without an id get one from a counter of the process, which two
    /// terminals in one test share.
    fn link_text(link: &Hyperlink) -> (String, String) {
        let id = if link.id().ends_with("_alacritty") { "numbered" } else { link.id() };
        (id.to_string(), link.uri().to_string())
    }

    /// A wrap flag only means something in the last column; a resize of the
    /// alternate screen, which doesn't reflow, leaves it elsewhere.
    fn cell_text(cell: &Cell, last: bool) -> String {
        let character = if cell.c == '\t' { ' ' } else { cell.c };
        let mut flags = cell.flags;
        if !last {
            flags.remove(Flags::WRAPLINE);
        }
        format!(
            "{character:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            cell.fg,
            cell.bg,
            flags,
            cell.zerowidth().unwrap_or_default(),
            cell.underline_color(),
            cell.hyperlink().map(|link| link_text(&link)),
        )
    }

    fn cursor_text(name: &str, cursor: &Cursor<Cell>) -> String {
        let template = &cursor.template;
        format!(
            "{name}: {:?} wrap {} pen {:?} {:?} {:?} {:?} {:?} charsets {:?}",
            cursor.point,
            cursor.input_needs_wrap,
            template.fg,
            template.bg,
            template.flags & STYLE_FLAGS,
            template.underline_color(),
            template.hyperlink().map(|link| link_text(&link)),
            cursor.charsets,
        )
    }

    fn grid_lines(name: &str, grid: &Grid<Cell>, lines: &mut Vec<String>) {
        lines.push(format!(
            "{name}: {}x{} history {}",
            grid.columns(),
            grid.screen_lines(),
            grid.history_size()
        ));
        for line in grid.topmost_line().0..grid.screen_lines() as i32 {
            let row = &grid[Line(line)];
            for column in 0..grid.columns() {
                lines.push(format!(
                    "{name} {line} {column}: {}",
                    cell_text(&row[Column(column)], column + 1 == grid.columns())
                ));
            }
        }
        lines.push(cursor_text(&format!("{name} cursor"), &grid.cursor));
        lines.push(cursor_text(&format!("{name} saved cursor"), &grid.saved_cursor));
    }

    /// Everything a snapshot carries, a line each.
    fn state(term: &Term<VoidListener>) -> Vec<String> {
        let mut lines = Vec::new();
        grid_lines("active", term.grid(), &mut lines);
        // The alternate screen is cleared and gets the primary cursor each
        // time a program enters it, so only its saved cursor would last, which
        // a snapshot leaves out.
        if term.mode().contains(TermMode::ALT_SCREEN) {
            grid_lines("inactive", term.inactive_grid(), &mut lines);
        }
        lines.push(format!("mode {:?}", term.mode()));
        lines.push(format!("region {:?}", term.scroll_region()));
        lines.push(format!("tabs {:?}", term.tab_stops()));
        lines.push(format!("title {:?}", term.title().unwrap_or_default()));
        lines.push(format!("charset {:?}", term.active_charset()));
        lines.push(format!("cursor style {:?}", term.program_cursor_style()));
        for index in 0..=NamedColor::Cursor as usize {
            lines.push(format!("color {index} {:?}", term.colors()[index]));
        }
        lines
    }

    fn assert_same(original: &Copy, copy: &Copy, context: &str) {
        let original = state(&original.term);
        let copy = state(&copy.term);
        if original != copy {
            let differences = original
                .iter()
                .zip(&copy)
                .filter(|(original, copy)| original != copy)
                .take(6)
                .map(|(original, copy)| format!("  original {original}\n  copy     {copy}"))
                .collect::<Vec<_>>()
                .join("\n");
            panic!(
                "{context}: the copy differs ({} against {} lines)\n{differences}",
                original.len(),
                copy.len()
            );
        }
    }

    /// Output after the snapshot that leans on the state it carries: the
    /// saved cursor, the pending wrap, the charsets, the alternate screen.
    fn after(columns: usize) -> Vec<u8> {
        let mut bytes = b"Q\x1b8R\x1b[?1049lS\x1b8T\r\n\x1b[?1049h\x1b8alt\x1b[?1049l".to_vec();
        bytes.extend("x".repeat(columns * 2 + 3).as_bytes());
        bytes.extend(b"\x1b[3;1Hdone\x0eqq\x0f\ttab|\x1b[4;1H\x1b[1L\x1b[S\x1b[T\x1b[b");
        bytes
    }

    /// Feeds `before` to a terminal, copies it with a snapshot, feeds `rest`
    /// to both and checks that they stay the same.
    fn round_trip(name: &str, columns: usize, lines: usize, history: usize, before: &[u8], rest: &[u8]) {
        let mut original = Copy::new(columns, lines, history);
        original.feed(before);
        original.settle();
        // Origin mode keeps positions inside the scrolling region; only a
        // restore of a saved cursor puts the cursor outside it, and a snapshot
        // can put it back only where the saved cursor still is.
        let grid = original.term.grid();
        if original.term.mode().contains(TermMode::ORIGIN)
            && !original.term.scroll_region().contains(&grid.cursor.point.line)
            && grid.cursor.point != grid.saved_cursor.point
        {
            return;
        }
        let snapshot = encode(&original.term, original.parser.preceding_char());
        let mut copy = Copy::new(columns, lines, history);
        copy.feed(&snapshot);
        assert!(copy.parser.is_ground(), "{name}: the snapshot ends mid-sequence");
        assert_same(&original, &copy, &format!("{name} after the snapshot"));
        original.feed(rest);
        copy.feed(rest);
        assert_same(&original, &copy, &format!("{name} after more output"));
    }

    fn corpus() -> Vec<(&'static str, usize, usize, Vec<u8>)> {
        let mut many_lines = Vec::new();
        for number in 0..300 {
            many_lines.extend(format!("\x1b[3{}mline {number}\x1b[0m\r\n", number % 8).as_bytes());
        }
        let mut styled = Vec::new();
        for code in [
            "1", "2", "3", "4", "4:2", "4:3", "4:4", "4:5", "7", "8", "9", "31", "42", "91", "103",
            "38;5;200", "48;5;17", "38;2;10;20;30", "48;2;1;2;3", "4;58;5;9", "4:3;58;2;9;8;7",
            "1;3;4;7;9;31;44",
        ] {
            styled.extend(format!("\x1b[{code}mX\x1b[0m ").as_bytes());
        }
        vec![
            ("plain", 20, 5, b"hello\r\nworld\r\n$ ".to_vec()),
            ("long wrap", 10, 5, [b"a".repeat(35), b"\r\nnext".to_vec()].concat()),
            ("wrap before an empty row", 4, 5, b"abcde\r\x1b[2K".to_vec()),
            ("wide at the edge", 5, 4, "abcd中文字\r\nx".as_bytes().to_vec()),
            ("wide everywhere", 7, 4, "中文中文中文中文中文 end".as_bytes().to_vec()),
            ("styles", 30, 6, styled),
            ("combining and emoji", 12, 4, "e\u{301}a\u{308} 👍🏽 👨‍👩‍👧 ok".as_bytes().to_vec()),
            (
                "hyperlinks",
                30,
                4,
                b"\x1b]8;;http://a.b/c;d\x1b\\link\x1b]8;;\x1b\\ \x1b]8;id=x;file:///t\x1b\\two\x1b]8;;\x1b\\ \x1b]8;;http://open\x1b\\open"
                    .to_vec(),
            ),
            ("tabs", 30, 4, b"a\tb\tc\r\n\x1b[3g\x1b[5G\x1bH\x1b[13G\x1bH\r\tx\ty\t".to_vec()),
            ("progress", 20, 4, b"10%\r20%\r30% done\r\n50%".to_vec()),
            ("clear", 20, 4, b"old\r\nold\x1b[2J\x1b[Hnew".to_vec()),
            ("erase with a background", 20, 6, b"a\x1b[41m\x1b[K\x1b[0m\r\nb\x1b[44m\n\n\n\x1b[0m\x1b[42m\x1b[2J".to_vec()),
            ("scroll region and origin", 20, 8, b"top\x1b[2;5r\x1b[?6h\x1b[2;3Hx\n\n\n\nlast".to_vec()),
            ("line drawing", 20, 4, b"\x1b(0lqk\x1b(B mid \x1b)0\x0eqqq".to_vec()),
            (
                "alternate screen",
                20,
                6,
                [
                    b"before\r\n\x1b[31msaved\x1b7\x1b[0m line\x1b[?1049h\x1b[H\x1b[2J\x1b[44m".to_vec(),
                    b"~\r\n~\r\n\x1b[0mvim text\x1b[5;3H\x1b7\x1b[2;2H".to_vec(),
                ]
                .concat(),
            ),
            ("alternate screen wrap", 4, 4, b"main\x1b[?1049habcdefgh\x1b[2;1Hxyzw".to_vec()),
            ("modes", 20, 4, b"\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?1h\x1b=\x1b[?25l\x1b[20h\x1b[?1004h\x1b[?7l".to_vec()),
            ("mouse drag", 20, 4, b"\x1b[?1002h\x1b[?1005h".to_vec()),
            ("title and palette", 20, 4, b"\x1b]2;my title\x07\x1b]4;1;rgb:12/34/56\x07\x1b]11;rgb:00/00/00\x07\x1b]12;#ff0000\x07".to_vec()),
            ("pending wrap", 5, 4, b"abcde".to_vec()),
            ("pending wrap after a wide character", 6, 4, "abcd中".as_bytes().to_vec()),
            ("pending wrap saved", 4, 4, b"abcd\x1b7e".to_vec()),
            ("pending wrap restored", 4, 4, b"abcd\x1b7e\x1b8\x1b[31m".to_vec()),
            ("outside the region in origin mode", 20, 6, b"\x1b7\x1b[3;5r\x1b[?6h\x1b8x".to_vec()),
            ("saved cursor of the unused alternate screen", 20, 6, b"\x1b[?1049h\x1b[2;5H\x1b[32m\x1b7\x1b[?1049lmain".to_vec()),
            ("pending wrap with a pen", 5, 4, b"\x1b[31mabcd\x1b[42me\x1b[0;4m".to_vec()),
            ("insert mode", 20, 4, b"abc\x1b[4h\x1b[2Gx".to_vec()),
            ("cursor style", 20, 4, b"\x1b[5 q".to_vec()),
            ("blinking", 20, 4, b"\x1b[?12h".to_vec()),
            ("past the scrollback", 20, 5, many_lines.clone()),
            ("half a sequence", 20, 4, b"text\x1b[3".to_vec()),
            ("half a character", 20, 4, b"text\xe4\xb8".to_vec()),
            ("synchronized update", 20, 4, b"a\x1b[?2026hbc\x1b[2;2Hd".to_vec()),
        ]
    }

    #[test]
    fn a_snapshot_makes_the_same_terminal() {
        for (name, columns, lines, bytes) in corpus() {
            round_trip(name, columns, lines, 100, &bytes, &after(columns));
        }
    }

    /// A snapshot can come between any two bytes of the output.
    #[test]
    fn a_snapshot_anywhere_in_the_output() {
        for (name, columns, lines, bytes) in corpus() {
            let mut all = bytes.clone();
            all.extend(after(columns));
            for split in 0..=all.len() {
                round_trip(
                    &format!("{name} split at {split}"),
                    columns,
                    lines,
                    100,
                    &all[..split],
                    &all[split..],
                );
            }
        }
    }

    #[test]
    fn a_snapshot_after_a_resize() {
        // A snapshot can't carry two things a resize makes: in the alternate
        // screen a primary saved cursor away from the primary cursor, and a
        // pending wrap away from the last column.
        for (name, columns, lines, bytes) in corpus()
            .into_iter()
            .filter(|(name, ..)| {
                !name.starts_with("alternate screen") && !name.starts_with("pending wrap")
            })
        {
            for (new_columns, new_lines) in [(columns + 7, lines + 2), (columns.max(4) - 2, lines.max(3) - 1)] {
                let mut original = Copy::new(columns, lines, 100);
                original.feed(&bytes);
                original.term.resize(TermSize::new(new_columns, new_lines));
                original.feed(b"more \xe4\xb8\xad text");
                original.settle();
                let mut copy = Copy::new(new_columns, new_lines, 100);
                copy.feed(&encode(&original.term, original.parser.preceding_char()));
                let context = format!("{name} resized to {new_columns}x{new_lines}");
                assert_same(&original, &copy, &context);
                original.feed(&after(new_columns));
                copy.feed(&after(new_columns));
                assert_same(&original, &copy, &format!("{context}, after more output"));
            }
        }
    }

    #[test]
    fn a_watching_view_cuts_the_screen_to_its_size() {
        let mut original = Copy::new(10, 4, 100);
        original.feed("\x1b[31mred\x1b[0m line\r\nabcdefgh中\r\nthird".as_bytes());
        let mut watcher = Copy::new(9, 3, 100);
        watcher.feed(b"\x1b[?1049h");
        watcher.feed(&view(&original.term, 9, 3, "watching here"));
        let rows: Vec<String> = (0..3)
            .map(|line| {
                let row = &watcher.term.grid()[Line(line)];
                (0..9).map(|column| row[Column(column)].c).collect::<String>()
            })
            .collect();
        assert_eq!(rows, ["red line ", "abcdefgh ", "watching "]);
        let red = &watcher.term.grid()[Line(0)][Column(0)];
        assert_eq!(red.fg, Color::Named(NamedColor::Red));
        assert!(watcher.term.grid()[Line(2)][Column(0)].flags.contains(Flags::INVERSE));
        assert!(watcher.term.mode().contains(TermMode::ALT_SCREEN));
    }

    #[test]
    fn a_watching_view_too_narrow_for_its_note_says_what_to_do() {
        let note = crate::Kind::Terminal.watching_note();
        let original = Copy::new(80, 4, 100);
        let last_row = |columns: usize| {
            let mut watcher = Copy::new(columns, 3, 100);
            watcher.feed(b"\x1b[?1049h");
            watcher.feed(&view(&original.term, columns, 3, note));
            let row = &watcher.term.grid()[Line(2)];
            (0..columns)
                .map(|column| row[Column(column)].c)
                .collect::<String>()
        };
        assert_eq!(last_row(note.len()), note);
        // As a terminal panel docked at the side.
        assert_eq!(last_row(50).trim_end(), "Press Enter to show it here.");
        assert_eq!(last_row(20), "Press Enter to show ");
    }

    /// Bytes of every kind of sequence, mixed at random.
    #[test]
    fn a_snapshot_of_random_output() {
        let alphabet: &[&[u8]] = &[
            b"\x1b", b"\x18", b"\x1a", b"\x9c", b"\x9b", b"]", b"P", b"_", b"\\", b"\n", b"\r", b"[",
            b"?", b"1", b"0", b"4", b"9", b";", b"m", b"h", b"l", b"H", b"J", b"K", b"7", b"8", b"a",
            b"b", "中".as_bytes(), b"\x07", b"\t", b"\x08", b"\x0e", b"\x0f", b"(", b"0", b"B",
            b"r", b"2", b"6", b" ", b"q", b"\xe4",
        ];
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..400 {
            let length = (next() % 300) as usize;
            let mut bytes = Vec::new();
            for _ in 0..length {
                bytes.extend_from_slice(alphabet[(next() % alphabet.len() as u64) as usize]);
            }
            let split = (next() % (bytes.len() as u64 + 1)) as usize;
            round_trip(&format!("random round {round}: {:?}", String::from_utf8_lossy(&bytes)), 9, 5, 20, &bytes[..split], &bytes[split..]);
        }
    }
}
