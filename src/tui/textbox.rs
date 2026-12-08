//! A small multi-line text box: word-wrapped, with a real cursor.

#[derive(Default, Clone)]
pub struct TextBox {
    text: Vec<char>,
    pub cursor: usize,
    /// Set by the renderer: wrap width and first visible row.
    pub width: usize,
    pub scroll: usize,
}

impl TextBox {
    pub fn set(&mut self, s: &str) {
        self.text = s.chars().collect();
        self.cursor = self.text.len();
        self.scroll = 0;
    }

    pub fn value(&self) -> String {
        self.text.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.text.iter().all(|c| c.is_whitespace())
    }

    pub fn clear(&mut self) {
        self.set("");
    }

    pub fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, s: &str) {
        for c in s.chars().filter(|c| *c != '\r') {
            self.insert(if c == '\t' { ' ' } else { c });
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.text.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub fn delete_word(&mut self) {
        while self.cursor > 0 && self.text[self.cursor - 1].is_whitespace() {
            self.backspace();
        }
        while self.cursor > 0 && !self.text[self.cursor - 1].is_whitespace() {
            self.backspace();
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.len());
    }

    pub fn word_left(&mut self) {
        while self.cursor > 0 && self.text[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        while self.cursor > 0 && !self.text[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
    }

    pub fn word_right(&mut self) {
        let n = self.text.len();
        while self.cursor < n && !self.text[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
        while self.cursor < n && self.text[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
    }

    /// Visual lines as char ranges [start, end), word-wrapped at `width`.
    fn rows(&self) -> Vec<(usize, usize)> {
        let w = self.width.max(1);
        let n = self.text.len();
        let mut rows = vec![];
        let (mut start, mut i) = (0, 0);
        while i < n {
            if self.text[i] == '\n' {
                rows.push((start, i));
                start = i + 1;
                i += 1;
                continue;
            }
            if i - start >= w {
                match (start..i).rev().find(|&k| self.text[k] == ' ').filter(|&k| k > start) {
                    Some(sp) => {
                        rows.push((start, sp + 1));
                        start = sp + 1;
                    }
                    None => {
                        rows.push((start, i));
                        start = i;
                    }
                }
                continue;
            }
            i += 1;
        }
        rows.push((start, n));
        rows
    }

    /// (lines to draw, cursor row, cursor column)
    pub fn layout(&self) -> (Vec<String>, usize, usize) {
        let rows = self.rows();
        let (r, c) = self.locate(&rows);
        let lines = rows.iter().map(|&(s, e)| self.text[s..e].iter().filter(|c| **c != '\n').collect()).collect();
        (lines, r, c)
    }

    fn locate(&self, rows: &[(usize, usize)]) -> (usize, usize) {
        for (r, &(s, e)) in rows.iter().enumerate() {
            let wrapped_into_next = rows.get(r + 1).map_or(false, |n| n.0 == e);
            if self.cursor >= s && (self.cursor < e || (self.cursor == e && !wrapped_into_next)) {
                return (r, self.cursor - s);
            }
        }
        let last = rows.len() - 1;
        (last, self.cursor - rows[last].0)
    }

    fn goto_row(&mut self, rows: &[(usize, usize)], row: usize, col: usize) {
        let (s, e) = rows[row];
        let wrapped_into_next = rows.get(row + 1).map_or(false, |n| n.0 == e);
        let max = if wrapped_into_next { e.saturating_sub(1).max(s) } else { e };
        self.cursor = (s + col).min(max);
    }

    pub fn up(&mut self) {
        let rows = self.rows();
        let (r, c) = self.locate(&rows);
        if r == 0 {
            self.cursor = 0;
        } else {
            self.goto_row(&rows, r - 1, c);
        }
    }

    pub fn down(&mut self) {
        let rows = self.rows();
        let (r, c) = self.locate(&rows);
        if r + 1 >= rows.len() {
            self.cursor = self.text.len();
        } else {
            self.goto_row(&rows, r + 1, c);
        }
    }

    pub fn home(&mut self) {
        let rows = self.rows();
        let (r, _) = self.locate(&rows);
        self.cursor = rows[r].0;
    }

    pub fn end(&mut self) {
        let rows = self.rows();
        let (r, _) = self.locate(&rows);
        self.goto_row(&rows, r, usize::MAX / 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tb(s: &str, w: usize) -> TextBox {
        let mut t = TextBox { width: w, ..Default::default() };
        t.set(s);
        t
    }

    #[test]
    fn wraps_words_and_tracks_cursor() {
        let t = tb("hello world foo", 8);
        let (lines, r, c) = t.layout();
        assert_eq!(lines, vec!["hello ", "world ", "foo"]);
        assert_eq!((r, c), (2, 3));
    }

    #[test]
    fn newlines_and_vertical_movement() {
        let mut t = tb("abc\ndefgh\nij", 20);
        t.up();
        assert_eq!(t.layout().1, 1);
        assert_eq!(t.layout().2, 2);
        t.up();
        t.end();
        assert_eq!(t.cursor, 3);
        t.down();
        t.down();
        assert_eq!(t.layout().1, 2);
        t.insert('X');
        assert_eq!(t.value(), "abc\ndefgh\nijX");
    }

    #[test]
    fn hard_wraps_long_words() {
        let t = tb("abcdefghij", 4);
        assert_eq!(t.layout().0, vec!["abcd", "efgh", "ij"]);
    }
}
