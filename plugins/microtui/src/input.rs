#[derive(Clone, Debug, Default)]
pub struct LineInput {
    pub chars: Vec<char>,
    pub cursor: usize,
}

impl LineInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn set_text(&mut self, text: &str) {
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
    }

    pub fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    pub fn insert_char(&mut self, ch: char) {
        self.cursor = self.cursor.min(self.chars.len());
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, text: &str) {
        self.cursor = self.cursor.min(self.chars.len());
        let inserted: Vec<char> = text.chars().collect();
        let count = inserted.len();
        self.chars.splice(self.cursor..self.cursor, inserted);
        self.cursor += count;
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 && self.cursor <= self.chars.len() {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.chars.len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.chars.len();
    }

    pub fn delete_word_before(&mut self) {
        let mut cursor = self.cursor.min(self.chars.len());
        while cursor > 0 && self.chars[cursor - 1].is_whitespace() {
            cursor -= 1;
        }
        while cursor > 0 && !self.chars[cursor - 1].is_whitespace() {
            cursor -= 1;
        }
        self.chars.drain(cursor..self.cursor.min(self.chars.len()));
        self.cursor = cursor;
    }

    pub fn clear_before(&mut self) {
        let cursor = self.cursor.min(self.chars.len());
        self.chars.drain(..cursor);
        self.cursor = 0;
    }

    pub fn clear_after(&mut self) {
        let cursor = self.cursor.min(self.chars.len());
        self.chars.truncate(cursor);
    }
}
