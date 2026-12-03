//! Buffer de edição de texto UTF-8 completo para a barra de busca
//! (cursor, seleção, Ctrl+Backspace, Ctrl+Setas, Ctrl+A/C/X/V e mapeamento UTF-16 para DirectWrite).

/// Estado do campo de texto da barra de busca.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextInput {
    text: String,
    /// Posição do cursor em bytes UTF-8 (sempre em fronteira de caractere).
    cursor: usize,
    /// Âncora da seleção em bytes UTF-8, se houver seleção ativa.
    anchor: Option<usize>,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor_byte(&self) -> usize {
        self.cursor
    }

    /// Intervalo selecionado `(início, fim)` em bytes, se não vazio.
    pub fn selection_bytes(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        if anchor == self.cursor {
            None
        } else if anchor < self.cursor {
            Some((anchor, self.cursor))
        } else {
            Some((self.cursor, anchor))
        }
    }

    /// Texto selecionado atualmente, se houver.
    pub fn selected_text(&self) -> Option<&str> {
        let (a, b) = self.selection_bytes()?;
        Some(&self.text[a..b])
    }

    /// Posição do cursor em unidades de código UTF-16 (compatível com DirectWrite `HitTestTextPosition`).
    pub fn cursor_utf16(&self) -> u32 {
        self.text[..self.cursor].encode_utf16().count() as u32
    }

    /// Intervalo selecionado em unidades UTF-16 `(início, fim)`.
    pub fn selection_utf16(&self) -> Option<(u32, u32)> {
        let (a, b) = self.selection_bytes()?;
        let start = self.text[..a].encode_utf16().count() as u32;
        let end = start + self.text[a..b].encode_utf16().count() as u32;
        Some((start, end))
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
    }

    /// Substitui todo o conteúdo e posiciona o cursor ao final.
    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = value.into();
        self.cursor = self.text.len();
        self.anchor = None;
    }

    pub fn select_all(&mut self) {
        if self.text.is_empty() {
            self.anchor = None;
            self.cursor = 0;
        } else {
            self.anchor = Some(0);
            self.cursor = self.text.len();
        }
    }

    /// Insere um caractere (ignorando caracteres de controle). Retorna `true` se o texto mudou.
    pub fn insert_char(&mut self, c: char) -> bool {
        if c.is_control() {
            return false;
        }
        self.delete_selection();
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        true
    }

    /// Insere um trecho de texto (ex.: colar), substituindo quebras de linha (`\r\n`, `\r`, `\n`, `\t`)
    /// por um único espaço.
    pub fn insert_str(&mut self, raw: &str) -> bool {
        let mut cleaned = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                cleaned.push(' ');
            } else if matches!(c, '\n' | '\t') {
                cleaned.push(' ');
            } else if !c.is_control() {
                cleaned.push(c);
            }
        }
        if cleaned.is_empty() {
            return false;
        }
        self.delete_selection();
        self.text.insert_str(self.cursor, &cleaned);
        self.cursor += cleaned.len();
        true
    }

    /// Recorta o texto selecionado, retornando o trecho removido.
    pub fn cut(&mut self) -> Option<String> {
        let (a, b) = self.selection_bytes()?;
        let removed = self.text[a..b].to_string();
        self.text.replace_range(a..b, "");
        self.cursor = a;
        self.anchor = None;
        Some(removed)
    }

    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let prev = self.prev_char_boundary(self.cursor);
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor >= self.text.len() {
            return false;
        }
        let next = self.next_char_boundary(self.cursor);
        self.text.replace_range(self.cursor..next, "");
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let start = self.prev_word_boundary(self.cursor);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }

    pub fn delete_word_forward(&mut self) -> bool {
        if self.delete_selection() {
            return true;
        }
        if self.cursor >= self.text.len() {
            return false;
        }
        let end = self.next_word_boundary(self.cursor);
        self.text.replace_range(self.cursor..end, "");
        true
    }

    pub fn move_left(&mut self, extend_selection: bool) {
        if !extend_selection && let Some((a, _)) = self.selection_bytes() {
            self.cursor = a;
            self.anchor = None;
            return;
        }
        self.prepare_move(extend_selection);
        self.cursor = self.prev_char_boundary(self.cursor);
        self.cleanup_empty_selection();
    }

    pub fn move_right(&mut self, extend_selection: bool) {
        if !extend_selection && let Some((_, b)) = self.selection_bytes() {
            self.cursor = b;
            self.anchor = None;
            return;
        }
        self.prepare_move(extend_selection);
        self.cursor = self.next_char_boundary(self.cursor);
        self.cleanup_empty_selection();
    }

    pub fn move_word_left(&mut self, extend_selection: bool) {
        self.prepare_move(extend_selection);
        self.cursor = self.prev_word_boundary(self.cursor);
        self.cleanup_empty_selection();
    }

    pub fn move_word_right(&mut self, extend_selection: bool) {
        self.prepare_move(extend_selection);
        self.cursor = self.next_word_boundary(self.cursor);
        self.cleanup_empty_selection();
    }

    pub fn move_home(&mut self, extend_selection: bool) {
        self.prepare_move(extend_selection);
        self.cursor = 0;
        self.cleanup_empty_selection();
    }

    pub fn move_end(&mut self, extend_selection: bool) {
        self.prepare_move(extend_selection);
        self.cursor = self.text.len();
        self.cleanup_empty_selection();
    }

    /// Posiciona o cursor em um deslocamento UTF-16 (ex.: clique do mouse no campo de busca).
    pub fn set_cursor_utf16(&mut self, utf16_pos: u32, extend_selection: bool) {
        self.prepare_move(extend_selection);
        let mut units = 0u32;
        let mut byte_idx = self.text.len();
        for (idx, c) in self.text.char_indices() {
            if units >= utf16_pos {
                byte_idx = idx;
                break;
            }
            units += c.len_utf16() as u32;
        }
        self.cursor = byte_idx;
        self.cleanup_empty_selection();
    }

    fn delete_selection(&mut self) -> bool {
        let Some((a, b)) = self.selection_bytes() else {
            return false;
        };
        self.text.replace_range(a..b, "");
        self.cursor = a;
        self.anchor = None;
        true
    }

    fn prepare_move(&mut self, extend_selection: bool) {
        if extend_selection {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
    }

    fn cleanup_empty_selection(&mut self) {
        if self.anchor == Some(self.cursor) {
            self.anchor = None;
        }
    }

    fn prev_char_boundary(&self, idx: usize) -> usize {
        if idx == 0 {
            return 0;
        }
        self.text[..idx]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_char_boundary(&self, idx: usize) -> usize {
        if idx >= self.text.len() {
            return self.text.len();
        }
        let c = self.text[idx..].chars().next().map_or(0, char::len_utf8);
        idx + c
    }

    fn prev_word_boundary(&self, idx: usize) -> usize {
        let chars: Vec<(usize, char)> = self.text[..idx].char_indices().collect();
        let mut i = chars.len();
        while i > 0 && is_word_sep(chars[i - 1].1) {
            i -= 1;
        }
        while i > 0 && !is_word_sep(chars[i - 1].1) {
            i -= 1;
        }
        if i == chars.len() { 0 } else { chars[i].0 }
    }

    fn next_word_boundary(&self, idx: usize) -> usize {
        let chars: Vec<(usize, char)> = self.text[idx..]
            .char_indices()
            .map(|(o, c)| (idx + o, c))
            .collect();
        let mut i = 0;
        while i < chars.len() && !is_word_sep(chars[i].1) {
            i += 1;
        }
        while i < chars.len() && is_word_sep(chars[i].1) {
            i += 1;
        }
        if i >= chars.len() {
            self.text.len()
        } else {
            chars[i].0
        }
    }
}

fn is_word_sep(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\\' | '/' | '.' | '-' | '_' | ':' | ';')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_unicode_selection_and_ctrl_backspace() {
        let mut inp = TextInput::new();
        assert!(inp.insert_str("ação rápida"));
        assert_eq!(inp.text(), "ação rápida");
        assert!(inp.delete_word_back());
        assert_eq!(inp.text(), "ação ");
        inp.select_all();
        assert_eq!(inp.selected_text(), Some("ação "));
        assert!(inp.insert_char('x'));
        assert_eq!(inp.text(), "x");
    }

    #[test]
    fn paste_strips_newlines_and_utf16_matches() {
        let mut inp = TextInput::new();
        inp.insert_str("olá\r\nmundo");
        assert_eq!(inp.text(), "olá mundo");
        assert_eq!(inp.cursor_utf16(), 9);
        inp.move_word_left(true);
        assert_eq!(inp.selected_text(), Some("mundo"));
        let cut = inp.cut();
        assert_eq!(cut.as_deref(), Some("mundo"));
        assert_eq!(inp.text(), "olá ");
    }
}
