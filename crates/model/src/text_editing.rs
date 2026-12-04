use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    Left,
    Right,
    Start,
    End,
}

#[derive(Default)]
pub struct Editing {
    text: String,
    anchor: usize,
    caret: usize,
    marked: Option<Range<usize>>,
}

impl Editing {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn reversed(&self) -> bool {
        self.caret < self.anchor
    }

    pub fn marked(&self) -> Option<&Range<usize>> {
        self.marked.as_ref()
    }

    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    pub fn place_caret(&mut self, offset: usize, extend: bool) {
        self.caret = offset;
        if !extend {
            self.anchor = offset;
        }
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.text.len();
    }

    pub fn previous_grapheme(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .rev()
            .find(|&(index, _)| index < offset)
            .map_or(0, |(index, _)| index)
    }

    pub fn next_grapheme(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .find(|&(index, _)| index > offset)
            .map_or(self.text.len(), |(index, _)| index)
    }

    pub fn is_grapheme_boundary(&self, offset: usize) -> bool {
        offset == 0 || self.next_grapheme(self.previous_grapheme(offset)) == offset
    }

    pub fn move_caret(&mut self, position: Position, extend: bool) {
        let range = self.selection();
        let offset = match position {
            Position::Left if !extend && !range.is_empty() => range.start,
            Position::Right if !extend && !range.is_empty() => range.end,
            Position::Left => self.previous_grapheme(self.caret),
            Position::Right => self.next_grapheme(self.caret),
            Position::Start => 0,
            Position::End => self.text.len(),
        };
        self.place_caret(offset, extend);
    }

    pub fn delete(&mut self, backward: bool) -> bool {
        let mut range = self.selection();
        if range.is_empty() {
            let prev = self.previous_grapheme(self.caret);
            let next = self.next_grapheme(self.caret);
            let within_grapheme = !self.is_grapheme_boundary(self.caret);
            if backward || within_grapheme {
                range.start = prev;
            }
            if !backward || within_grapheme {
                range.end = next;
            }
        }
        self.replace(range, "")
    }

    fn replace(&mut self, range: Range<usize>, text: &str) -> bool {
        let changed = self.text[range.clone()] != *text;
        let caret = range.start + text.len();
        self.text.replace_range(range, text);
        self.place_caret(caret, false);
        self.unmark();
        changed
    }

    pub fn replace_all(&mut self, text: &str) -> bool {
        self.replace(0..self.text.len(), &single_line(text))
    }

    pub fn replace_input(&mut self, range_utf16: Option<Range<usize>>, text: &str) -> bool {
        let range = self.input_range(range_utf16);
        self.replace(range, &single_line(text))
    }

    pub fn mark_input(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        selected_utf16: Option<Range<usize>>,
    ) -> bool {
        let range = self.input_range(range_utf16);
        let start = range.start;
        let inserted = single_line(text);
        let changed = self.replace(range, &inserted);
        self.marked = (!inserted.is_empty()).then_some(start..self.caret);
        if let Some(selected) = selected_utf16 {
            let offset = |utf16| start + single_line(&text[..utf16_to_byte(text, utf16)]).len();
            self.anchor = offset(selected.start);
            self.caret = offset(selected.end);
        }
        changed
    }

    pub fn unmark(&mut self) {
        self.marked = None;
    }

    fn input_range(&self, range: Option<Range<usize>>) -> Range<usize> {
        match (range, &self.marked) {
            (Some(range), _) => self.byte_range(range),
            (None, Some(marked)) => marked.clone(),
            (None, None) => self.selection(),
        }
    }

    pub fn byte_range(&self, range: Range<usize>) -> Range<usize> {
        utf16_to_byte(&self.text, range.start)..utf16_to_byte(&self.text, range.end)
    }

    pub fn to_utf16(&self, range: Range<usize>) -> Range<usize> {
        self.utf16_offset(range.start)..self.utf16_offset(range.end)
    }

    pub fn utf16_offset(&self, offset: usize) -> usize {
        self.text[..offset].encode_utf16().count()
    }

    pub fn paste(&mut self, text: &str) -> bool {
        self.replace(
            self.selection(),
            &single_line(text.trim_end_matches(LINE_BREAKS)),
        )
    }
}

pub fn utf16_to_byte(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units >= utf16 {
            return index;
        }
        units += ch.len_utf16();
    }
    text.len()
}

const LINE_BREAKS: [char; 5] = ['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'];

fn single_line(text: &str) -> String {
    text.replace("\r\n", "\n").replace(LINE_BREAKS, " ")
}

pub fn replace_utf16(text: &str, range: Option<Range<usize>>, insert: &str) -> String {
    let length = text.encode_utf16().count();
    let range = range.unwrap_or(0..length);
    let start = utf16_to_byte(text, range.start.min(length));
    let end = utf16_to_byte(text, range.end.min(length)).max(start);
    format!("{}{}{}", &text[..start], insert, &text[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_replace_text_using_utf16_ranges() {
        let mut editing = Editing::default();
        assert!(editing.replace_input(None, "한🙂a"));
        assert_eq!(editing.selection(), 8..8);
        let emoji = editing.byte_range(1..3);
        assert_eq!(emoji, 3..7);
        assert_eq!(editing.to_utf16(emoji), 1..3);
        assert!(editing.replace_input(Some(1..3), "글"));
        assert_eq!(editing.text, "한글a");
        assert_eq!(editing.selection(), 6..6);
        assert!(!editing.replace_input(Some(1..2), "글"));
    }

    #[test]
    fn composition_replaces_the_mark_and_offsets_the_native_selection() {
        let mut editing = Editing::default();
        editing.replace_all("🙂끝");
        editing.place_caret(4, false);
        assert!(editing.mark_input(None, "ㅎ", Some(1..1)));
        assert_eq!(editing.text, "🙂ㅎ끝");
        assert_eq!(editing.marked, Some(4..7));
        assert_eq!(editing.to_utf16(editing.selection()), 3..3);
        assert!(editing.mark_input(None, "한🙂", Some(1..3)));
        assert_eq!(editing.text, "🙂한🙂끝");
        assert_eq!(editing.marked, Some(4..11));
        assert_eq!(editing.to_utf16(editing.selection()), 3..5);
        assert!(editing.replace_input(None, "한글"));
        assert_eq!(editing.text, "🙂한글끝");
        assert_eq!(editing.marked, None);
        assert!(editing.mark_input(None, "ㅁ", None));
        editing.unmark();
        assert_eq!(editing.marked, None);
        assert_eq!(editing.text, "🙂한글ㅁ끝");
    }

    #[test]
    fn movement_and_deletion_follow_grapheme_clusters() {
        let mut editing = Editing::default();
        editing.replace_all("한👩🏽‍💻글");
        editing.move_caret(Position::Start, false);
        editing.move_caret(Position::Right, false);
        assert_eq!(editing.selection(), 3..3);
        editing.move_caret(Position::Right, false);
        assert_eq!(editing.selection(), 18..18);
        assert!(editing.delete(true));
        assert_eq!(editing.text, "한글");
        editing.move_caret(Position::Left, false);
        assert_eq!(editing.selection(), 0..0);
        assert!(editing.delete(false));
        assert_eq!(editing.text, "글");
        assert!(!editing.delete(true));
    }

    #[test]
    fn selection_extends_across_its_anchor_in_either_direction() {
        let mut editing = Editing::default();
        editing.replace_all("한글a");
        editing.place_caret(3, false);
        editing.move_caret(Position::Left, true);
        assert_eq!((editing.selection(), editing.caret), (0..3, 0));
        editing.move_caret(Position::Right, true);
        editing.move_caret(Position::Right, true);
        assert_eq!((editing.selection(), editing.caret), (3..6, 6));
        editing.move_caret(Position::End, true);
        assert_eq!((editing.selection(), editing.caret), (3..7, 7));
        editing.move_caret(Position::Start, true);
        assert_eq!((editing.selection(), editing.caret), (0..3, 0));
        editing.move_caret(Position::Right, false);
        assert_eq!(editing.selection(), 3..3);
    }

    #[test]
    fn paste_replaces_selection_and_flattens_line_breaks() {
        let mut editing = Editing::default();
        editing.replace_all("selected");
        editing.select_all();
        assert!(editing.paste("한\r\n글\n🙂\r끝\u{2028}a"));
        assert_eq!(editing.text, "한 글 🙂 끝 a");
    }

    #[test]
    fn paste_trims_trailing_line_breaks() {
        for (input, expected) in [("line\r\n", "line"), ("a\nb\n\n", "a b")] {
            let mut editing = Editing::default();
            assert!(editing.paste(input));
            assert_eq!(editing.text, expected);
        }
    }
    #[test]
    fn utf16_replacement_handles_multibyte_text() {
        assert_eq!(replace_utf16("한글", Some(1..2), "국"), "한국");
        assert_eq!(replace_utf16("ab", None, "x"), "x");
        assert_eq!(replace_utf16("a😀b", Some(1..3), "-"), "a-b");
    }
}
