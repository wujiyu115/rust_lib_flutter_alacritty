//! Scroll-viewport anchor across real reflow resizes.
//!
//! Alacritty rescales its grid around the cursor when the width changes, so a
//! user who scrolled up to read history can land on completely different rows
//! after a pane resize. This module captures which logical line (and how far
//! into its wrapped rows) sat at the top of the viewport, then re-finds the
//! same logical line in the reflowed grid and puts the viewport back on it.
//!
//! Cost model:
//! * Nothing runs while output is parsed (`advance`). Callers capture only on
//!   resize, and [`ScrollAnchor::capture`] returns `None` in O(1) when the
//!   viewport sits at the bottom (`display_offset == 0`), which keeps the
//!   follow-output case free of any grid scan.
//! * Capture walks at most the wrapped rows of one logical line plus its two
//!   neighbours for context hashes.
//! * Restore scans logical line starts with a single-character reject before
//!   assembling any text, so only repeated first characters pay for a full
//!   comparison.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Grid, Row, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Term, TermMode};

/// Viewport anchor describing the logical line at the top of the scroll view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollAnchor {
    /// Normalized text of the whole logical line (wrapped rows joined, wide
    /// character spacers skipped, trailing spaces trimmed).
    text: String,
    /// Grid line index (`Line.0`) of the logical line's first row at capture.
    line: i32,
    /// Number of continuation rows between the logical start and the viewport top.
    continuation_rows: usize,
    /// Logical cells (columns) before the viewport top inside the logical line.
    cell_offset: usize,
    /// Viewport height in rows at capture (used for position heuristics).
    screen_lines: usize,
    /// Context hashes for distinguishing repeated text.
    prev_hash: Option<u64>,
    next_hash: Option<u64>,
}

impl ScrollAnchor {
    /// Capture the top visible logical line.
    ///
    /// Returns `None` when the viewport is pinned to the bottom
    /// (`display_offset == 0`), the alternate screen is active, or there is no
    /// scrollback to anchor into. Never call this from the output path.
    pub fn capture<T: EventListener>(term: &Term<T>) -> Option<ScrollAnchor> {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let grid = term.grid();
        let history = grid.history_size();
        if history == 0 {
            return None;
        }
        let offset = grid.display_offset();
        if offset == 0 {
            return None;
        }
        let offset = offset.min(history);
        let topmost = grid.topmost_line();
        let bottom = grid.bottommost_line();
        let viewport_top = Line(-(offset as i32));
        if viewport_top < topmost || viewport_top > bottom {
            return None;
        }

        let mut start = viewport_top;
        while start > topmost && row_wraps(grid, Line(start.0 - 1)) {
            start = Line(start.0 - 1);
        }

        let mut text = String::new();
        let end = logical_line_text(grid, start, &mut text);

        let columns = grid.columns().max(1);
        let mut cell_offset = 0usize;
        let mut line = start;
        while line < viewport_top {
            cell_offset = cell_offset.saturating_add(wrapped_row_cells(&grid[line], columns));
            line = Line(line.0 + 1);
        }

        let prev_hash = previous_logical_start(grid, start).map(|prev| hash_logical_line(grid, prev));
        let next_hash = if end < bottom {
            Some(hash_logical_line(grid, Line(end.0 + 1)))
        } else {
            None
        };

        Some(ScrollAnchor {
            text,
            line: start.0,
            continuation_rows: (viewport_top.0 - start.0).max(0) as usize,
            cell_offset,
            screen_lines: grid.screen_lines(),
            prev_hash,
            next_hash,
        })
    }

    /// Restore the viewport after a resize (or any reflow).
    ///
    /// Returns `true` when the anchored logical line was found and the viewport
    /// was positioned on it. Returns `false` (leaving the viewport untouched)
    /// when the anchor is gone (history truncated, alternate screen active) or
    /// there is nothing to scroll.
    pub fn apply<T: EventListener>(&self, term: &mut Term<T>) -> bool {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return false;
        }
        let desired = {
            let grid = term.grid();
            if grid.history_size() == 0 {
                return false;
            }
            let start = match self.find_match(grid) {
                Some(line) => line,
                None => return false,
            };
            let top = resolve_top_row(grid, start, self.cell_offset);
            let history = grid.history_size();
            (-top.0).clamp(0, history as i32) as usize
        };
        let current = term.grid().display_offset() as i32;
        let delta = desired as i32 - current;
        if delta != 0 {
            term.scroll_display(Scroll::Delta(delta));
        }
        true
    }

    /// Expected viewport-top line after resize if the bottom stayed anchored.
    fn expected_top_line(&self, grid: &Grid<Cell>) -> i32 {
        let old_top = self.line + self.continuation_rows as i32;
        let distance_from_bottom = (self.screen_lines as i32 - 1) - old_top;
        let new_screen = grid.screen_lines() as i32;
        (new_screen - 1 - distance_from_bottom)
            .clamp(grid.topmost_line().0, grid.bottommost_line().0)
    }

    /// Find the post-resize logical line that best matches the anchor.
    ///
    /// Candidates must have identical logical text; ties are broken by matching
    /// neighbour context first and then by proximity to the expected position,
    /// which keeps repeated text (prompts, separators, blank lines) on the
    /// occurrence the user was reading.
    fn find_match(&self, grid: &Grid<Cell>) -> Option<Line> {
        let topmost = grid.topmost_line();
        let bottom = grid.bottommost_line();
        let columns = grid.columns();
        if columns == 0 {
            return None;
        }
        let expected = self.expected_top_line(grid);
        let first_char = self.text.chars().next();
        let mut buf = String::new();
        let mut best: Option<(Line, u32, i32)> = None;

        for raw in topmost.0..=bottom.0 {
            let line = Line(raw);
            if line > topmost && row_wraps(grid, Line(raw - 1)) {
                continue;
            }
            if let Some(first) = first_char {
                if first_content_char(&grid[line], columns) != Some(first) {
                    continue;
                }
            }
            let end = logical_line_text(grid, line, &mut buf);
            if buf != self.text {
                continue;
            }

            let mut score = 0u32;
            match (self.prev_hash, previous_logical_start(grid, line)) {
                (Some(expected_hash), Some(prev)) => {
                    if hash_logical_line(grid, prev) == expected_hash {
                        score += 2;
                    }
                }
                (None, None) => score += 1,
                _ => {}
            }
            let next_start = if end < bottom {
                Some(Line(end.0 + 1))
            } else {
                None
            };
            match (self.next_hash, next_start) {
                (Some(expected_hash), Some(next)) => {
                    if hash_logical_line(grid, next) == expected_hash {
                        score += 2;
                    }
                }
                (None, None) => score += 1,
                _ => {}
            }

            let top = resolve_top_row(grid, line, self.cell_offset);
            let distance = (top.0 - expected).abs();
            let better = match best {
                None => true,
                Some((_, best_score, best_distance)) => {
                    score > best_score || (score == best_score && distance < best_distance)
                }
            };
            if better {
                best = Some((line, score, distance));
            }
        }
        best.map(|(line, _, _)| line)
    }
}

/// Restore an optional anchor, tolerating the bottom-pinned case.
pub fn restore_viewport<T: EventListener>(anchor: Option<ScrollAnchor>, term: &mut Term<T>) -> bool {
    match anchor {
        Some(anchor) => anchor.apply(term),
        None => false,
    }
}

/// Viewport row on which `cell_offset` of the logical line starting at `start` falls.
fn resolve_top_row(grid: &Grid<Cell>, start: Line, cell_offset: usize) -> Line {
    let bottom = grid.bottommost_line();
    let columns = grid.columns().max(1);
    let mut top = start;
    let mut remaining = cell_offset;
    while top < bottom && row_wraps(grid, top) {
        let width = wrapped_row_cells(&grid[top], columns).max(1);
        if remaining < width {
            break;
        }
        remaining -= width;
        top = Line(top.0 + 1);
    }
    top
}

fn row_len(row: &Row<Cell>, columns: usize) -> usize {
    row.len().min(columns)
}

fn is_spacer(cell: &Cell) -> bool {
    cell.flags
        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
}

/// Whether `line` continues onto the next row (its last cell carries WRAPLINE).
fn row_wraps(grid: &Grid<Cell>, line: Line) -> bool {
    let columns = grid.columns();
    let row = &grid[line];
    let len = row_len(row, columns);
    len > 0 && row[Column(len - 1)].flags.contains(Flags::WRAPLINE)
}

/// Columns contributed by a fully wrapped row. A trailing leading-wide-char
/// spacer is a placeholder for a glyph moved to the next row, not a cell.
fn wrapped_row_cells(row: &Row<Cell>, columns: usize) -> usize {
    let len = row_len(row, columns);
    if len > 0 && row[Column(len - 1)].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        columns.saturating_sub(1)
    } else {
        columns
    }
}

fn push_row_text(row: &Row<Cell>, columns: usize, out: &mut String) {
    let len = row_len(row, columns);
    for i in 0..len {
        let cell = &row[Column(i)];
        if is_spacer(cell) {
            continue;
        }
        out.push(cell.c);
    }
}

fn trim_trailing_spaces(text: &mut String) {
    while text.ends_with(' ') {
        text.pop();
    }
}

fn first_content_char(row: &Row<Cell>, columns: usize) -> Option<char> {
    let len = row_len(row, columns);
    for i in 0..len {
        let cell = &row[Column(i)];
        if !is_spacer(cell) {
            return Some(cell.c);
        }
    }
    None
}

/// Last row index of the logical line that starts at `start`.
fn logical_line_end(grid: &Grid<Cell>, start: Line) -> Line {
    let bottom = grid.bottommost_line();
    let mut end = start;
    while end < bottom && row_wraps(grid, end) {
        end = Line(end.0 + 1);
    }
    end
}

/// Build the normalized text of a logical line, returning its last row.
fn logical_line_text(grid: &Grid<Cell>, start: Line, out: &mut String) -> Line {
    out.clear();
    let columns = grid.columns();
    let end = logical_line_end(grid, start);
    let mut line = start;
    loop {
        push_row_text(&grid[line], columns, out);
        if line >= end {
            break;
        }
        line = Line(line.0 + 1);
    }
    trim_trailing_spaces(out);
    end
}

fn previous_logical_start(grid: &Grid<Cell>, start: Line) -> Option<Line> {
    let topmost = grid.topmost_line();
    if start <= topmost {
        return None;
    }
    let mut line = Line(start.0 - 1);
    while line > topmost && row_wraps(grid, Line(line.0 - 1)) {
        line = Line(line.0 - 1);
    }
    Some(line)
}

fn hash_text(text: &str) -> u64 {
    // FNV-1a over the text length followed by its bytes.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let bytes = text.as_bytes();
    for byte in (bytes.len() as u64).to_le_bytes().into_iter().chain(bytes.iter().copied()) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn hash_logical_line(grid: &Grid<Cell>, start: Line) -> u64 {
    let mut buf = String::new();
    logical_line_text(grid, start, &mut buf);
    hash_text(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    struct TestSize {
        columns: usize,
        screen_lines: usize,
    }

    impl Dimensions for TestSize {
        fn total_lines(&self) -> usize {
            self.screen_lines
        }

        fn screen_lines(&self) -> usize {
            self.screen_lines
        }

        fn columns(&self) -> usize {
            self.columns
        }
    }

    fn size(columns: usize, screen_lines: usize) -> TestSize {
        TestSize { columns, screen_lines }
    }

    fn term_with(columns: usize, rows: usize, scrollback: usize) -> Term<VoidListener> {
        let config = Config { scrolling_history: scrollback, ..Config::default() };
        Term::new(config, &size(columns, rows), VoidListener)
    }

    fn feed(term: &mut Term<VoidListener>, data: &str) {
        let mut parser: Processor = Processor::new();
        parser.advance(term, data.as_bytes());
    }

    fn resize(term: &mut Term<VoidListener>, columns: usize, rows: usize) {
        term.resize(size(columns, rows));
    }

    fn row_text(grid: &Grid<Cell>, line: Line) -> String {
        let columns = grid.columns();
        let mut buf = String::new();
        push_row_text(&grid[line], columns, &mut buf);
        trim_trailing_spaces(&mut buf);
        buf
    }

    fn top_line(term: &Term<VoidListener>) -> Line {
        Line(-(term.grid().display_offset() as i32))
    }

    fn top_text(term: &Term<VoidListener>) -> String {
        let grid = term.grid();
        row_text(grid, top_line(term))
    }

    #[test]
    fn height_change_keeps_logical_line_at_top() {
        let mut term = term_with(10, 5, 100);
        feed(&mut term, "L0\r\nL1\r\nL2\r\nL3\r\nL4\r\nL5\r\nL6\r\nL7");
        // 8 lines, screen 5 -> history 3; offset 2 puts L1 at the viewport top.
        term.scroll_display(Scroll::Delta(2));
        assert_eq!(top_text(&term), "L1");
        let anchor = ScrollAnchor::capture(&term).expect("anchor");
        resize(&mut term, 10, 3);
        assert!(anchor.apply(&mut term));
        assert_eq!(top_text(&term), "L1");
        assert_eq!(term.grid().display_offset(), 4);
    }

    #[test]
    fn narrow_reflow_restores_wrapped_continuation_row() {
        let mut term = term_with(10, 4, 100);
        feed(&mut term, "abcdefghijklmnopqrstuvwxy\r\nr1\r\nr2\r\nr3");
        // Logical line = 3 rows (10 + 10 + 5) plus r1/r2/r3; screen 4 -> history 2.
        term.scroll_display(Scroll::Delta(1));
        assert_eq!(top_text(&term), "klmnopqrst");
        let anchor = ScrollAnchor::capture(&term).expect("anchor");
        assert_eq!(anchor.text, "abcdefghijklmnopqrstuvwxy");
        assert_eq!(anchor.continuation_rows, 1);
        assert_eq!(anchor.cell_offset, 10);

        resize(&mut term, 6, 4);
        assert!(anchor.apply(&mut term));
        // 25 chars at 6 columns: abcdef / ghijkl / mnopqr / stuvwx / y.
        // Logical cell 10 falls on the second row.
        assert_eq!(top_text(&term), "ghijkl");
        assert_eq!(term.grid().display_offset(), 3);
    }

    #[test]
    fn wide_reflow_restores_logical_cell_offset() {
        let mut term = term_with(6, 4, 100);
        feed(&mut term, "abcdefghijklmnopqrstuvwxy\r\nr1\r\nr2\r\nr3");
        // 25 chars at 6 columns: abcdef / ghijkl / mnopqr / stuvwx / y, then r1-r3.
        term.scroll_display(Scroll::Delta(2));
        assert_eq!(top_text(&term), "mnopqr");
        let anchor = ScrollAnchor::capture(&term).expect("anchor");
        assert_eq!(anchor.continuation_rows, 2);
        assert_eq!(anchor.cell_offset, 12);

        resize(&mut term, 12, 4);
        assert!(anchor.apply(&mut term));
        // Reflowed: abcdefghijkl / mnopqrstuvwx / y; logical cell 12 starts the second row.
        assert_eq!(top_text(&term), "mnopqrstuvwx");
        assert_eq!(term.grid().display_offset(), 1);
    }

    #[test]
    fn wide_characters_survive_reflow() {
        let mut term = term_with(4, 3, 100);
        feed(&mut term, "你好世界\r\nr1\r\nr2");
        // Rows: 你好 / 世界 / r1 / r2; screen 3 -> history 1.
        assert!(ScrollAnchor::capture(&term).is_none());
        term.scroll_display(Scroll::Delta(1));
        assert_eq!(top_text(&term), "你好");
        let anchor = ScrollAnchor::capture(&term).expect("anchor");
        assert_eq!(anchor.text, "你好世界");
        assert_eq!(anchor.continuation_rows, 0);
        assert_eq!(anchor.cell_offset, 0);

        resize(&mut term, 2, 3);
        assert!(anchor.apply(&mut term));
        // Each wide glyph now takes one whole 2-column row.
        assert_eq!(top_text(&term), "你");
        assert_eq!(term.grid().display_offset(), 3);
    }

    #[test]
    fn repeated_text_matches_by_context_and_nearest_position() {
        let mut term = term_with(8, 3, 100);
        let mut output = String::new();
        for marker in 0..12 {
            output.push_str(&format!("m{marker:02}\r\ndup\r\n"));
        }
        output.push_str("end");
        feed(&mut term, &output);

        // 25 logical lines, screen 3 -> history 22. Offset 15 lands on a "dup"
        // whose neighbours are unique markers.
        term.scroll_display(Scroll::Delta(15));
        assert_eq!(top_text(&term), "dup");
        let anchor = ScrollAnchor::capture(&term).expect("anchor");
        assert_eq!(anchor.text, "dup");
        let captured_line = top_line(&term);
        let prev_text = row_text(term.grid(), Line(captured_line.0 - 1));
        let next_text = row_text(term.grid(), Line(captured_line.0 + 1));
        assert!(prev_text.starts_with('m'));
        assert!(next_text.starts_with('m'));
        assert_ne!(prev_text, next_text);

        resize(&mut term, 8, 2);
        assert!(anchor.apply(&mut term));
        let restored = top_line(&term);
        assert_eq!(row_text(term.grid(), restored), "dup");
        assert_eq!(row_text(term.grid(), Line(restored.0 - 1)), prev_text);
        assert_eq!(row_text(term.grid(), Line(restored.0 + 1)), next_text);
    }

    #[test]
    fn bottom_viewport_is_never_anchored_or_moved() {
        let mut term = term_with(10, 3, 100);
        feed(&mut term, "one\r\ntwo\r\nthree\r\nfour\r\nfive");
        assert_eq!(term.grid().history_size(), 2);
        assert!(ScrollAnchor::capture(&term).is_none());

        let anchor = ScrollAnchor::capture(&term);
        resize(&mut term, 6, 4);
        assert!(!restore_viewport(anchor, &mut term));
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn alternate_screen_has_no_scroll_anchor() {
        let mut term = term_with(10, 3, 100);
        feed(&mut term, "one\r\ntwo\r\nthree\r\nfour\r\nfive");
        term.scroll_display(Scroll::Delta(1));
        let anchor = ScrollAnchor::capture(&term).expect("anchor");

        feed(&mut term, "\x1b[?1049h");
        assert_eq!(anchor.text, "two");
        assert!(ScrollAnchor::capture(&term).is_none());
        resize(&mut term, 8, 4);
        assert!(!anchor.apply(&mut term));
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn truncated_history_anchor_is_not_applied() {
        let mut term = term_with(10, 3, 100);
        feed(&mut term, "anchor\r\na\r\nb\r\nc");
        // 4 lines, screen 3 -> history 1, and the anchor lives only in history.
        term.scroll_display(Scroll::Delta(1));
        assert_eq!(top_text(&term), "anchor");
        let anchor = ScrollAnchor::capture(&term).expect("anchor");

        // Simulate scrollback truncation dropping the anchored line.
        term.grid_mut().update_history(0);
        assert_eq!(term.grid().display_offset(), 0);
        resize(&mut term, 8, 3);
        assert!(!anchor.apply(&mut term));
        assert_eq!(term.grid().display_offset(), 0);
    }
}
