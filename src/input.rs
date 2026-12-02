//! A text being typed into a popup, with a cursor that moves through it.

/// The text and where the cursor is in it: a byte offset, always on a
/// character boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextInput {
    text: String,
    cursor: usize,
}

impl TextInput {
    /// `text` with the cursor at its end.
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self { text, cursor }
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

    /// Replace the whole text, with the cursor at its end.
    pub fn set(&mut self, text: String) {
        *self = Self::new(text);
    }

    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    /// The text before and after the cursor.
    fn split(&self) -> (&str, &str) {
        self.text.split_at(self.cursor)
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        if let Some(c) = self.split().0.chars().next_back() {
            self.cursor -= c.len_utf8();
            self.text.remove(self.cursor);
        }
    }

    /// Delete the character under the cursor.
    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    /// Delete the word before the cursor and the blanks after it.
    pub fn delete_word(&mut self) {
        let before = self.split().0;
        let word = before.trim_end();
        let start = word.rfind(char::is_whitespace).map_or(0, |i| {
            i + word[i..].chars().next().map_or(1, char::len_utf8)
        });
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
        if let Some(c) = self.split().0.chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn right(&mut self) {
        if let Some(c) = self.split().1.chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    /// Where the cursor's line starts.
    fn line_start(&self) -> usize {
        self.split().0.rfind('\n').map_or(0, |i| i + 1)
    }

    /// Where the cursor's line ends (before its newline).
    fn line_end(&self) -> usize {
        self.split()
            .1
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    /// Move to the line above (`up`) or below, keeping the column as far
    /// as that line allows. Returns false on the first or last line.
    pub fn vertical(&mut self, up: bool) -> bool {
        let start = self.line_start();
        let column = self.text[start..self.cursor].chars().count();
        let line = if up {
            if start == 0 {
                return false;
            }
            let prev_end = start - 1;
            let prev_start = self.text[..prev_end].rfind('\n').map_or(0, |i| i + 1);
            prev_start..prev_end
        } else {
            let end = self.line_end();
            if end == self.text.len() {
                return false;
            }
            let next_start = end + 1;
            let next_end = self.text[next_start..]
                .find('\n')
                .map_or(self.text.len(), |i| next_start + i);
            next_start..next_end
        };
        self.cursor = self.text[line.clone()]
            .char_indices()
            .nth(column)
            .map_or(line.end, |(i, _)| line.start + i);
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
        t.delete_word();
        assert_eq!(shown(&t), "fix the  | now");
        t.delete_word();
        assert_eq!(shown(&t), "fix | now");
        t.delete_word();
        t.delete_word();
        assert_eq!(shown(&t), "| now");
    }

    #[test]
    fn moves_between_lines_keeping_the_column() {
        let mut t = TextInput::new("first line\nab\nthird line");
        assert!(t.vertical(true));
        assert_eq!(
            shown(&t),
            "first line\nab|\nthird line",
            "column cut to the line"
        );
        assert!(t.vertical(true));
        assert_eq!(shown(&t), "fi|rst line\nab\nthird line");
        assert!(!t.vertical(true), "first line");
        t.home();
        t.right();
        assert!(t.vertical(false));
        assert_eq!(shown(&t), "first line\na|b\nthird line");
        t.end();
        assert_eq!(shown(&t), "first line\nab|\nthird line");
        assert!(t.vertical(false));
        assert!(!t.vertical(false), "last line");
    }
}
