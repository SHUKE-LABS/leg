use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::attachments::is_image_marker;

#[derive(Debug, Default)]
pub(super) struct ComposerEditor {
    text: String,
    cursor: usize,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    /// The column Up/Down aim for, so a short row does not lose it.
    goal_column: Option<usize>,
}

/// Cursor offsets with their display row and column, in text order.
type Positions = Vec<(usize, (usize, usize))>;

#[derive(Debug)]
struct Edit {
    start: usize,
    removed: String,
    inserted: String,
    cursor_before: usize,
    cursor_after: usize,
}

impl ComposerEditor {
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(super) fn set_text(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
        self.goal_column = None;
        self.undo.clear();
        self.redo.clear();
    }

    pub(super) fn clear(&mut self) {
        self.set_text(String::new());
    }

    /// Inserts typed or pasted text. Image markers are only placed by
    /// [`Self::insert_image_marker`].
    pub(super) fn insert(&mut self, value: &str) -> bool {
        let value = value
            .chars()
            .filter(|character| !is_image_marker(*character))
            .collect::<String>();
        if value.is_empty() {
            return false;
        }
        self.replace(self.cursor..self.cursor, &value);
        true
    }

    /// Replaces the text from `start` to the cursor, as one edit.
    pub(super) fn replace_to_cursor(&mut self, start: usize, value: &str) {
        self.replace(start..self.cursor, value);
    }

    pub(super) fn insert_image_marker(&mut self, marker: char) {
        self.replace(self.cursor..self.cursor, marker.encode_utf8(&mut [0; 4]));
    }

    pub(super) fn remove_image_marker(&mut self, marker: char) -> bool {
        let Some(start) = self.text.find(marker) else {
            return false;
        };
        let cursor = self.cursor;
        self.replace(start..start + marker.len_utf8(), "");
        self.cursor = if cursor > start {
            cursor - marker.len_utf8()
        } else {
            cursor
        };
        true
    }

    pub(super) fn backspace(&mut self) -> bool {
        let Some((start, _)) = self.text[..self.cursor].grapheme_indices(true).next_back() else {
            return false;
        };
        self.replace(start..self.cursor, "");
        true
    }

    pub(super) fn delete(&mut self) -> bool {
        let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() else {
            return false;
        };
        let end = self.cursor + grapheme.len();
        self.replace(self.cursor..end, "");
        true
    }

    pub(super) fn move_left(&mut self) {
        self.goal_column = None;
        if let Some((start, _)) = self.text[..self.cursor].grapheme_indices(true).next_back() {
            self.cursor = start;
        }
    }

    pub(super) fn move_right(&mut self) {
        self.goal_column = None;
        if let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() {
            self.cursor += grapheme.len();
        }
    }

    pub(super) fn move_home(&mut self) {
        self.goal_column = None;
        self.cursor = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
    }

    pub(super) fn move_end(&mut self) {
        self.goal_column = None;
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |newline| self.cursor + newline);
    }

    /// Moves the cursor one displayed row up or down. Returns false when there
    /// is no such row. `width` and `display` are those of [`Self::layout_with`].
    pub(super) fn move_row(
        &mut self,
        down: bool,
        width: usize,
        display: impl Fn(&str) -> Option<String>,
    ) -> bool {
        let (_, positions) = self.place(width, display);
        let (row, column) = position_at(&positions, self.cursor);
        let goal = self.goal_column.unwrap_or(column);
        let target = if down {
            Some(row + 1)
        } else {
            row.checked_sub(1)
        };
        let Some((offset, _)) = positions
            .iter()
            .rfind(|(_, (row, column))| Some(*row) == target && *column <= goal)
        else {
            return false;
        };
        self.cursor = *offset;
        self.goal_column = Some(goal);
        true
    }

    pub(super) fn undo(&mut self) -> bool {
        let Some(edit) = self.undo.pop() else {
            return false;
        };
        self.apply_edit(&edit, false);
        self.redo.push(edit);
        true
    }

    pub(super) fn redo(&mut self) -> bool {
        let Some(edit) = self.redo.pop() else {
            return false;
        };
        self.apply_edit(&edit, true);
        self.undo.push(edit);
        true
    }

    #[cfg(test)]
    pub(super) fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        self.layout_with(width, |_| None)
    }

    /// Wraps the text for display; `display` may substitute a grapheme, such
    /// as an image marker, with visible text.
    pub(super) fn layout_with(
        &self,
        width: usize,
        display: impl Fn(&str) -> Option<String>,
    ) -> (Vec<String>, (usize, usize)) {
        let (lines, positions) = self.place(width, display);
        let cursor_position = position_at(&positions, self.cursor);
        (lines, cursor_position)
    }

    fn place(
        &self,
        width: usize,
        display: impl Fn(&str) -> Option<String>,
    ) -> (Vec<String>, Positions) {
        let width = width.max(1);
        let mut lines = Vec::new();
        let mut line = String::new();
        let mut row = 0;
        let mut column = 0;
        // The end of a grapheme is the start of the next one, which may be on
        // the next row; the later position wins.
        let mut positions: Positions = vec![(0, (0, 0))];
        let mut put = |offset: usize, position: (usize, usize)| match positions.last_mut() {
            Some(last) if last.0 == offset => last.1 = position,
            _ => positions.push((offset, position)),
        };

        for (start, grapheme) in self.text.grapheme_indices(true) {
            let end = start + grapheme.len();
            if grapheme == "\n" {
                put(
                    start,
                    if column == width {
                        (row + 1, 0)
                    } else {
                        (row, column)
                    },
                );
                lines.push(std::mem::take(&mut line));
                row += 1;
                column = 0;
                put(end, (row, column));
                continue;
            }
            let substituted = display(grapheme);
            let shown = substituted.as_deref().unwrap_or(grapheme);
            let grapheme_width = UnicodeWidthStr::width(shown).min(width);
            if column == width || column + grapheme_width > width {
                lines.push(std::mem::take(&mut line));
                row += 1;
                column = 0;
            }
            put(start, (row, column));
            line.push_str(shown);
            column += grapheme_width;
            put(end, (row, column));
        }

        if self.cursor == self.text.len() && column == width {
            lines.push(line);
            put(self.text.len(), (row + 1, 0));
            lines.push(String::new());
        } else {
            lines.push(line);
        }
        (lines, positions)
    }

    fn replace(&mut self, range: Range<usize>, inserted: &str) {
        self.goal_column = None;
        let removed = self.text[range.clone()].to_string();
        if removed.is_empty() && inserted.is_empty() {
            return;
        }
        let cursor_before = self.cursor;
        let start = range.start;
        self.text.replace_range(range, inserted);
        self.cursor = start + inserted.len();
        // Image edits are not replayable: their staged bytes are released
        // when the draft is saved without them, so history restarts here.
        if removed.chars().chain(inserted.chars()).any(is_image_marker) {
            self.undo.clear();
            self.redo.clear();
            return;
        }
        let edit = Edit {
            start,
            removed,
            inserted: inserted.to_string(),
            cursor_before,
            cursor_after: self.cursor,
        };
        self.undo.push(edit);
        self.redo.clear();
    }

    fn apply_edit(&mut self, edit: &Edit, forward: bool) {
        self.goal_column = None;
        if forward {
            let end = edit.start + edit.removed.len();
            self.text
                .replace_range(edit.start..end, edit.inserted.as_str());
            self.cursor = edit.cursor_after;
        } else {
            let end = edit.start + edit.inserted.len();
            self.text
                .replace_range(edit.start..end, edit.removed.as_str());
            self.cursor = edit.cursor_before;
        }
    }
}

fn position_at(positions: &Positions, cursor: usize) -> (usize, usize) {
    let after = positions.partition_point(|(offset, _)| *offset <= cursor);
    positions[after - 1].1
}

pub(super) fn normalize_paste(input: &str) -> String {
    input
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|character| {
            (*character == '\n' || !character.is_control()) && !is_image_marker(*character)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{ComposerEditor, normalize_paste};

    #[test]
    fn movement_and_deletion_keep_grapheme_boundaries() {
        let mut editor = ComposerEditor::default();
        editor.insert("a\u{301}中👩‍👩‍👧‍👦z");

        editor.move_left();
        assert_eq!(editor.text(), "a\u{301}中👩‍👩‍👧‍👦z");
        editor.backspace();
        assert_eq!(editor.text(), "a\u{301}中z");
        editor.move_left();
        editor.delete();
        assert_eq!(editor.text(), "a\u{301}z");
        assert!(editor.text().is_char_boundary(editor.cursor()));
    }

    #[test]
    fn home_and_end_stop_at_current_line_boundaries() {
        let mut editor = ComposerEditor::default();
        editor.insert("first\n第二行🙂\nlast");
        editor.move_home();
        assert_eq!(&editor.text()[editor.cursor()..], "last");
        editor.move_left();
        editor.move_home();
        assert_eq!(&editor.text()[editor.cursor()..], "第二行🙂\nlast");
        editor.move_end();
        assert_eq!(&editor.text()[editor.cursor()..], "\nlast");
    }

    #[test]
    fn undo_and_redo_restore_text_and_edit_cursor() {
        let mut editor = ComposerEditor::default();
        editor.insert("base");
        editor.insert(&normalize_paste(" paste\r\n第二行🙂\u{13}"));
        let pasted_cursor = editor.cursor();
        editor.move_left();

        assert!(editor.undo());
        assert_eq!(editor.text(), "base");
        assert_eq!(editor.cursor(), 4);
        assert!(editor.redo());
        assert_eq!(editor.text(), "base paste\n第二行🙂");
        assert_eq!(editor.cursor(), pasted_cursor);
        assert!(!editor.redo());
    }

    #[test]
    fn rows_keep_the_column_where_they_are_long_enough() {
        let mut editor = ComposerEditor::default();
        editor.insert("first line\n二\nthird line");
        for _ in 0..3 {
            editor.move_left();
        }
        let up = |editor: &mut ComposerEditor| editor.move_row(false, 40, |_| None);
        let down = |editor: &mut ComposerEditor| editor.move_row(true, 40, |_| None);

        assert!(!down(&mut editor));
        assert_eq!(editor.layout(40).1, (2, 7));
        assert!(up(&mut editor));
        assert_eq!(editor.layout(40).1, (1, 2));
        assert!(up(&mut editor));
        assert_eq!(editor.layout(40).1, (0, 7));
        assert!(!up(&mut editor));
        assert!(down(&mut editor) && down(&mut editor));
        assert_eq!(editor.layout(40).1, (2, 7));

        // Another move sets a new column.
        assert!(up(&mut editor));
        editor.move_left();
        assert!(up(&mut editor));
        assert_eq!(editor.layout(40).1, (0, 0));
    }

    #[test]
    fn rows_of_a_wrapped_line_are_rows_and_wide_graphemes_stay_whole() {
        let mut editor = ComposerEditor::default();
        editor.insert("abcdefgh中文中文xyz");
        assert_eq!(editor.layout(8).1, (2, 3));
        assert!(editor.move_row(false, 8, |_| None));
        assert_eq!(&editor.text()[editor.cursor()..], "文中文xyz");
        assert!(editor.move_row(false, 8, |_| None));
        assert_eq!(&editor.text()[editor.cursor()..], "defgh中文中文xyz");
        assert!(!editor.move_row(false, 8, |_| None));
    }

    #[test]
    fn image_markers_are_atomic_rendered_and_reset_history() {
        let marker = '\u{F0000}';
        let mut editor = ComposerEditor::default();
        editor.insert("ab");
        editor.move_left();
        editor.insert_image_marker(marker);
        assert_eq!(editor.text(), "a\u{F0000}b");
        assert!(!editor.undo());
        assert!(!editor.insert("\u{F0001}"));

        let (lines, cursor) = editor.layout_with(20, |grapheme| {
            grapheme
                .starts_with(marker)
                .then(|| "[image 1]".to_string())
        });
        assert_eq!(lines, ["a[image 1]b"]);
        assert_eq!(cursor, (0, 10));

        editor.insert("x");
        assert!(editor.remove_image_marker(marker));
        assert_eq!(editor.text(), "axb");
        assert_eq!(&editor.text()[editor.cursor()..], "b");
        assert!(!editor.undo());
        assert!(!editor.remove_image_marker(marker));
    }

    #[test]
    fn paste_normalizes_newlines_and_discards_controls() {
        assert_eq!(
            normalize_paste("一\r\n二\r三\n四\u{13}\u{1b}\u{7f}\0"),
            "一\n二\n三\n四"
        );
        assert_eq!(normalize_paste("a\u{F0000}b"), "ab");
    }

    #[test]
    fn cursor_position_uses_unicode_display_width() {
        let mut editor = ComposerEditor::default();
        editor.insert("中a");
        assert_eq!(editor.layout(8).1, (0, 3));
        editor.insert("bcd");
        assert_eq!(editor.layout(4).1, (1, 2));
    }

    #[test]
    fn soft_wrapped_layout_keeps_cursor_on_the_next_grapheme() {
        let mut editor = ComposerEditor::default();
        editor.insert("hello wonderful");
        editor.move_left();

        let (lines, (row, column)) = editor.layout(10);
        assert_eq!(lines, ["hello wond", "erful"]);
        assert_eq!((row, column), (1, 4));
        assert_eq!(lines[row].chars().nth(column), Some('l'));
    }
}
