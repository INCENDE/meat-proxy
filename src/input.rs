//! A text being typed into a popup, with a cursor that moves through it
//! a grapheme at a time, so it never stops inside one.
//!
//! The input wraps its own text into rows (see `rows`), so the box draws
//! exactly those rows and ↑/↓ move between them as they appear on screen.

use std::cell::Cell;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The text and where the cursor is in it: a byte offset, always on a
/// character boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    text: String,
    cursor: usize,
    /// How it was last drawn: the columns it wrapped to (0 until drawn)
    /// and the first row shown.
    view: Cell<View>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct View {
    cols: usize,
    scroll: usize,
    /// The column ↑/↓ aim for, and the cursor position it holds at: kept
    /// while only ↑/↓ move the cursor, so passing a short row doesn't
    /// lose it.
    goal: Option<(usize, usize)>,
}

/// One row on screen: the bytes of the text it shows, and whether its line
/// ends there (rather than wrapping on to the next row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub range: Range<usize>,
    pub last: bool,
}

/// Columns a grapheme (a character as it's seen, such as ⚠️, an emoji
/// with its variation selector) takes on screen.
fn width(g: &str) -> usize {
    g.width()
}

impl TextInput {
    /// `text` with the cursor at its end.
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self {
            text,
            cursor,
            view: Cell::default(),
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn into_text(self) -> String {
        self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The text before and after the cursor.
    pub fn split(&self) -> (&str, &str) {
        self.text.split_at(self.cursor)
    }

    /// Replace what's before the cursor with `before`, keeping what's
    /// after it; the cursor ends up between the two.
    pub fn replace_before(&mut self, before: &str) {
        self.text.replace_range(..self.cursor, before);
        self.cursor = before.len();
    }

    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    /// Delete the grapheme before the cursor.
    pub fn backspace(&mut self) {
        let end = self.cursor;
        self.left();
        self.text.replace_range(self.cursor..end, "");
    }

    /// Delete the grapheme under the cursor.
    pub fn delete(&mut self) {
        if let Some(g) = self.split().1.graphemes(true).next() {
            let end = self.cursor + g.len();
            self.text.replace_range(self.cursor..end, "");
        }
    }

    /// Delete the word before the cursor and the blanks after it. In a
    /// `path`, a `/` ends a word too, so this backs up one folder.
    pub fn delete_word(&mut self, path: bool) {
        let ends = |c: char| c.is_whitespace() || (path && c == '/');
        let word = self.split().0.trim_end_matches(ends);
        let start = word
            .char_indices()
            .rfind(|&(_, c)| ends(c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether the character before the cursor is `c`.
    pub fn after(&self, c: char) -> bool {
        self.split().0.ends_with(c)
    }

    pub fn left(&mut self) {
        if let Some(g) = self.split().0.graphemes(true).next_back() {
            self.cursor -= g.len();
        }
    }

    pub fn right(&mut self) {
        if let Some(g) = self.split().1.graphemes(true).next() {
            self.cursor += g.len();
        }
    }

    /// To the start of the cursor's line.
    pub fn home(&mut self) {
        self.cursor = self.split().0.rfind('\n').map_or(0, |i| i + 1);
    }

    /// To the end of the cursor's line (before its newline).
    pub fn end(&mut self) {
        self.cursor = self
            .split()
            .1
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i);
    }

    /// The text wrapped into rows `cols` wide, at spaces where it can. A
    /// space a row breaks at stays on that row and may take one column
    /// more: drawing in `cols + 1` columns leaves room for it, and for the
    /// cursor after a line's end.
    pub fn rows(&self, cols: usize) -> Vec<Row> {
        let cols = cols.max(1);
        let mut rows = vec![];
        let mut line_start = 0;
        for line in self.text.split('\n') {
            let line_end = line_start + line.len();
            let mut start = line_start;
            loop {
                let mut used = 0;
                // Just after the last space, where the row can break.
                let mut space = None;
                let mut end = line_end;
                for (i, g) in self.text[start..line_end].grapheme_indices(true) {
                    let i = start + i;
                    let w = width(g);
                    if used + w > cols && i > start {
                        end = if g == " " { i + 1 } else { space.unwrap_or(i) };
                        break;
                    }
                    used += w;
                    if g == " " {
                        space = Some(i + 1);
                    }
                }
                if end == line_end {
                    rows.push(Row {
                        range: start..line_end,
                        last: true,
                    });
                    break;
                }
                rows.push(Row {
                    range: start..end,
                    last: false,
                });
                start = end;
            }
            line_start = line_end + 1;
        }
        rows
    }

    /// The cursor's row in `rows`, and its column in that row.
    pub fn locate(&self, rows: &[Row]) -> (usize, usize) {
        let p = self.cursor;
        let r = rows
            .iter()
            .position(|row| p < row.range.end || (p == row.range.end && row.last))
            .unwrap_or(rows.len().saturating_sub(1));
        let start = rows.get(r).map_or(0, |row| row.range.start);
        let col = self.text[start..p].graphemes(true).map(width).sum();
        (r, col)
    }

    /// The first of `rows` to show in a box `height` rows tall: it moves
    /// only as far as it must to keep the cursor in view. Remembers it,
    /// and `cols`, for the next frame and for ↑/↓.
    pub fn scroll(&self, rows: &[Row], cols: usize, height: usize) -> usize {
        let (row, _) = self.locate(rows);
        let mut scroll = self.view.get().scroll;
        if row < scroll {
            scroll = row;
        } else if row >= scroll + height {
            scroll = row + 1 - height;
        }
        scroll = scroll.min(rows.len().saturating_sub(height));
        self.view.set(View {
            cols,
            scroll,
            ..self.view.get()
        });
        scroll
    }

    /// Move to the row above (`up`) or below as last drawn, keeping the
    /// column as far as that row allows. Returns false on the first or
    /// last row.
    pub fn vertical(&mut self, up: bool) -> bool {
        let cols = match self.view.get().cols {
            0 => usize::MAX,
            cols => cols,
        };
        let rows = self.rows(cols);
        let (r, col) = self.locate(&rows);
        let col = match self.view.get().goal {
            Some((at, goal)) if at == self.cursor => goal,
            _ => col,
        };
        let target = if up { r.checked_sub(1) } else { Some(r + 1) };
        let Some(row) = target.and_then(|t| rows.get(t)) else {
            return false;
        };
        let mut pos = row.range.start;
        let mut used = 0;
        for (i, g) in self.text[row.range.clone()].grapheme_indices(true) {
            if used + width(g) > col {
                break;
            }
            used += width(g);
            pos = row.range.start + i + g.len();
        }
        // A wrapped row's end is the next row's start: stay on its last
        // grapheme instead.
        if !row.last && pos == row.range.end {
            pos -= self.text[..pos]
                .graphemes(true)
                .next_back()
                .map_or(0, str::len);
        }
        self.cursor = pos;
        self.view.set(View {
            goal: Some((pos, col)),
            ..self.view.get()
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text with a `|` at the cursor.
    fn shown(input: &TextInput) -> String {
        let (a, b) = input.split();
        format!("{a}|{b}")
    }

    fn row_texts(t: &TextInput, cols: usize) -> Vec<&str> {
        t.rows(cols).into_iter().map(|r| &t.text[r.range]).collect()
    }

    #[test]
    fn edits_happen_at_the_cursor() {
        let mut t = TextInput::new("helo");
        t.left();
        t.insert("l");
        assert_eq!(shown(&t), "hell|o");
        t.backspace();
        t.backspace();
        assert_eq!(shown(&t), "he|o");
        t.delete();
        assert_eq!(shown(&t), "he|");
        t.delete();
        t.right();
        assert_eq!(shown(&t), "he|");
        t.home();
        t.backspace();
        t.left();
        assert_eq!(shown(&t), "|he");
    }

    #[test]
    fn moves_by_characters_not_bytes() {
        let mut t = TextInput::new("née");
        t.left();
        t.left();
        assert_eq!(shown(&t), "n|ée");
        t.right();
        assert_eq!(shown(&t), "né|e");
        t.backspace();
        assert_eq!(shown(&t), "n|e");
    }

    #[test]
    fn deletes_the_word_before_the_cursor() {
        let mut t = TextInput::new("fix the  bug now");
        for _ in 0..4 {
            t.left();
        }
        t.delete_word(false);
        assert_eq!(shown(&t), "fix the  | now");
        t.delete_word(false);
        assert_eq!(shown(&t), "fix | now");
        t.delete_word(false);
        t.delete_word(false);
        assert_eq!(shown(&t), "| now");

        let mut t = TextInput::new("~/code/app/");
        t.delete_word(true);
        assert_eq!(shown(&t), "~/code/|");
        t.delete_word(true);
        assert_eq!(shown(&t), "~/|");
        let mut t = TextInput::new("see ~/code/app/");
        t.delete_word(false);
        assert_eq!(shown(&t), "see |", "in a prompt only blanks end words");
    }

    #[test]
    fn wraps_at_spaces_keeping_them_on_the_row() {
        let t = TextInput::new("alpha beta gamma\n\nlongwordlongword");
        assert_eq!(
            row_texts(&t, 10),
            ["alpha beta ", "gamma", "", "longwordlo", "ngword"]
        );
        // A space just past the edge stays on its row.
        let t = TextInput::new("alpha beta gamma");
        assert_eq!(row_texts(&t, 5), ["alpha ", "beta ", "gamma"]);
        // Wide characters count two columns.
        let t = TextInput::new("日本語です");
        assert_eq!(row_texts(&t, 4), ["日本", "語で", "す"]);
        assert_eq!(row_texts(&TextInput::default(), 4), [""]);
    }

    #[test]
    fn cursor_on_a_wrapping_space_stays_on_its_row() {
        let mut t = TextInput::new("alpha beta");
        let rows = t.rows(5);
        t.cursor = 5;
        assert_eq!(t.locate(&rows), (0, 5), "on the space");
        t.cursor = 6;
        assert_eq!(t.locate(&rows), (1, 0));
        t.cursor = 10;
        assert_eq!(t.locate(&rows), (1, 4), "after the end");
    }

    #[test]
    fn moves_between_rows_on_screen() {
        let mut t = TextInput::new("alpha beta gamma\nab");
        t.scroll(&t.rows(6), 6, 3);
        assert_eq!(row_texts(&t, 6), ["alpha ", "beta ", "gamma", "ab"]);
        assert!(t.vertical(true));
        assert_eq!(shown(&t), "alpha beta ga|mma\nab");
        assert!(t.vertical(true));
        assert_eq!(shown(&t), "alpha be|ta gamma\nab");
        assert!(t.vertical(true));
        assert_eq!(shown(&t), "al|pha beta gamma\nab");
        assert!(!t.vertical(true), "first row");
        // From a long row to a shorter wrapped one: its last character.
        let mut t = TextInput::new("alpha beta gamma");
        t.scroll(&t.rows(6), 6, 3);
        t.home();
        for _ in 0..5 {
            t.right();
        }
        assert_eq!(shown(&t), "alpha| beta gamma");
        assert!(t.vertical(false));
        assert_eq!(shown(&t), "alpha beta| gamma", "on beta's space");
        assert!(t.vertical(false));
        assert_eq!(shown(&t), "alpha beta gamma|", "column 5 kept");
        assert!(!t.vertical(false), "last row");
    }

    #[test]
    fn moves_over_an_emoji_with_its_selector_in_one_step() {
        let mut t = TextInput::new("a ⚠️ b");
        t.left();
        t.left();
        assert_eq!(shown(&t), "a ⚠️| b");
        t.left();
        assert_eq!(shown(&t), "a |⚠️ b");
        t.delete();
        assert_eq!(shown(&t), "a | b");
        // It takes two columns, as the terminal draws it.
        let t = TextInput::new("⚠️⚠️⚠️");
        assert_eq!(row_texts(&t, 4), ["⚠️⚠️", "⚠️"]);
        assert_eq!(t.locate(&t.rows(4)), (1, 2));
    }

    #[test]
    fn vertical_moves_keep_their_column_past_a_short_row() {
        let mut t = TextInput::new("long line\nab\nanother line");
        t.home();
        for _ in 0..7 {
            t.right();
        }
        t.vertical(true);
        assert_eq!(shown(&t), "long line\nab|\nanother line");
        t.vertical(true);
        assert_eq!(shown(&t), "long li|ne\nab\nanother line", "column 7 again");
        // Any other move sets a new column.
        t.vertical(false);
        t.left();
        t.vertical(false);
        assert_eq!(shown(&t), "long line\nab\na|nother line");
    }

    #[test]
    fn scroll_moves_only_to_keep_the_cursor_in_view() {
        let mut t = TextInput::new("1\n2\n3\n4\n5\n6");
        let rows = t.rows(10);
        assert_eq!(t.scroll(&rows, 10, 3), 3, "the end in view");
        t.vertical(true);
        assert_eq!(t.scroll(&rows, 10, 3), 3, "still in view: no move");
        for _ in 0..3 {
            t.vertical(true);
        }
        assert_eq!(t.scroll(&rows, 10, 3), 1);
    }
}
