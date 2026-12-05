//! Selecting, copying and editing text in the diff. Text on either side can
//! be selected (drag, double-click for a word, triple-click for a line, Shift
//! with the arrows) and copied. Only the right side, the working tree (or the
//! index, for a staged file), can be edited: edits go into the tab's unsaved
//! draft, as the merge arrows do, and Save writes them.
//!
//! Positions are in the text as shown, where tabs are expanded to spaces;
//! edits and copies map them back to the real text, so tabs survive.

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    actions, Bounds, ClipboardItem, Context, EntityInputHandler, KeyBinding, Pixels, Point,
    UTF16Selection, Window,
};
use unicode_segmentation::UnicodeSegmentation as _;

use super::text_input as ti;
use super::workspace::{CursorLine, DiffState, Workspace};
use crate::diff::{LineKind, Row};
use crate::git::ChangeKind;

actions!(diff_editor, [Undo, Redo, InsertTab]);

/// Undo steps kept per tab, and the most text they may hold in all.
const UNDO_STEPS: usize = 100;
const UNDO_BYTES: usize = 4 * 1024 * 1024;
/// Typing within this long of the last keystroke undoes together.
const TYPING_GROUP: Duration = Duration::from_millis(1200);

pub fn key_bindings() -> Vec<KeyBinding> {
    let ctx = Some("DiffEditor");
    let mut v = vec![
        KeyBinding::new("secondary-z", Undo, ctx),
        KeyBinding::new("secondary-shift-z", Redo, ctx),
        KeyBinding::new("tab", InsertTab, ctx),
    ];
    if cfg!(not(target_os = "macos")) {
        v.push(KeyBinding::new("ctrl-y", Redo, ctx));
    }
    v
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditSide {
    /// The left column (or removed lines, inline). Read-only.
    Old,
    /// The right column (or added and unchanged lines, inline).
    New,
}

/// A place in the text as shown: 0-based line, byte offset in that line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPos {
    pub line: usize,
    pub col: usize,
}

/// The selection (or just the caret, when `anchor == head`) on one side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSel {
    pub side: EditSide,
    pub anchor: TextPos,
    pub head: TextPos,
}

impl TextSel {
    fn caret(side: EditSide, pos: TextPos) -> Self {
        Self {
            side,
            anchor: pos,
            head: pos,
        }
    }

    fn range(&self) -> (TextPos, TextPos) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// What one shown line has of the selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineSel {
    /// Selected bytes of the line.
    pub range: Option<Range<usize>>,
    /// The selection goes on past the end of the line.
    pub eol: bool,
    /// Where the caret is in the line.
    pub caret: Option<usize>,
}

/// Undo and redo for edits typed into a tab.
#[derive(Default)]
pub struct EditHistory {
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// The last edit, to group typing into one undo step.
    last: Option<(bool, Instant)>,
}

struct Snapshot {
    /// The right side's text (kept whole, so undo still works after a save).
    right: String,
    sel: Option<TextSel>,
}

impl EditHistory {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn push(stack: &mut Vec<Snapshot>, snap: Snapshot) {
        stack.push(snap);
        let size = |s: &[Snapshot]| s.iter().map(|s| s.right.len()).sum::<usize>();
        while stack.len() > UNDO_STEPS || (stack.len() > 1 && size(stack) > UNDO_BYTES) {
            stack.remove(0);
        }
    }
}

impl DiffState {
    /// The lines shown on one side. A conflict is shown as one text, the right side.
    pub fn side_lines(&self, side: EditSide) -> &[Arc<str>] {
        match (&self.conflict, side) {
            (Some(doc), EditSide::New) => &doc.lines,
            (Some(_), EditSide::Old) => &[],
            (None, EditSide::Old) => self.file.old_lines(),
            (None, EditSide::New) => self.file.new_lines(),
        }
    }
}

/// The 0-based line of `side` that a row shows, if any.
pub fn row_line(row: &Row, side: EditSide) -> Option<usize> {
    let n = match (row, side) {
        (Row::Pair { left, .. }, EditSide::Old) => left.as_ref().map(|s| s.line),
        (Row::Pair { right, .. }, EditSide::New) => right.as_ref().map(|s| s.line),
        (Row::Line { old, .. }, EditSide::Old) => *old,
        (Row::Line { new, .. }, EditSide::New) => *new,
        _ => None,
    };
    n.and_then(|n| n.checked_sub(1))
}

/// The side a single-column row's line belongs to.
pub fn inline_side(kind: LineKind) -> EditSide {
    if kind == LineKind::Removed {
        EditSide::Old
    } else {
        EditSide::New
    }
}

/// What line `line` of `side` shows of `sel`.
pub fn line_sel(
    sel: Option<&TextSel>,
    side: EditSide,
    line: usize,
    len: usize,
    caret: bool,
) -> LineSel {
    let Some(sel) = sel.filter(|s| s.side == side) else {
        return LineSel::default();
    };
    let (a, b) = sel.range();
    let mut out = LineSel::default();
    if caret && sel.head.line == line {
        out.caret = Some(sel.head.col.min(len));
    }
    if !sel.is_empty() && a.line <= line && line <= b.line {
        let start = if line == a.line { a.col.min(len) } else { 0 };
        let end = if line == b.line { b.col.min(len) } else { len };
        out.range = (start < end).then_some(start..end);
        out.eol = line < b.line;
    }
    out
}

// ---- mapping between shown and real text ----

/// The shown column (tabs expanded to the next multiple of 4) of byte `rcol`
/// of a real line.
fn to_shown(real: &str, rcol: usize) -> usize {
    let (mut shown, mut cols) = (0, 0);
    for (i, ch) in real.char_indices() {
        if i >= rcol || ch == '\r' {
            break;
        }
        if ch == '\t' {
            let n = 4 - cols % 4;
            shown += n;
            cols += n;
        } else {
            shown += ch.len_utf8();
            cols += 1;
        }
    }
    shown
}

/// The byte of a real line at shown column `col` (inside a tab: its nearer edge).
fn to_real(real: &str, col: usize) -> usize {
    let (mut shown, mut cols) = (0, 0);
    for (i, ch) in real.char_indices() {
        if shown >= col || ch == '\r' {
            return i;
        }
        if ch == '\t' {
            let n = 4 - cols % 4;
            if col < shown + n {
                return if col - shown <= n / 2 { i } else { i + 1 };
            }
            shown += n;
            cols += n;
        } else {
            shown += ch.len_utf8();
            cols += 1;
        }
    }
    real.strip_suffix('\r').unwrap_or(real).len()
}

/// Byte where line `line` of `text` starts (the end of the text past the last line).
fn line_start(text: &str, line: usize) -> usize {
    if line == 0 {
        return 0;
    }
    text.match_indices('\n')
        .nth(line - 1)
        .map_or(text.len(), |(i, _)| i + 1)
}

/// Line `line` of `text`, without its line break.
fn real_line(text: &str, line: usize) -> &str {
    let start = line_start(text, line);
    let rest = &text[start..];
    &rest[..rest.find('\n').unwrap_or(rest.len())]
}

fn offset_of(text: &str, pos: TextPos) -> usize {
    let start = line_start(text, pos.line);
    start + to_real(real_line(text, pos.line), pos.col)
}

fn pos_of(text: &str, offset: usize) -> TextPos {
    let offset = offset.min(text.len());
    let line = text[..offset].matches('\n').count();
    let start = line_start(text, line);
    TextPos {
        line,
        col: to_shown(real_line(text, line), offset - start),
    }
}

/// `text` with the shown range `a..b` replaced by `insert`, and the caret after it.
fn replace(text: &str, a: TextPos, b: TextPos, insert: &str) -> (String, TextPos) {
    let (oa, ob) = (offset_of(text, a), offset_of(text, b));
    let (oa, ob) = (oa.min(ob), oa.max(ob));
    let mut out = String::with_capacity(text.len() + insert.len());
    out.push_str(&text[..oa]);
    out.push_str(insert);
    out.push_str(&text[ob..]);
    let caret = pos_of(&out, oa + insert.len());
    (out, caret)
}

// ---- moving within shown lines ----

fn line_of(lines: &[Arc<str>], line: usize) -> &str {
    lines.get(line).map_or("", |l| l)
}

fn clamp(lines: &[Arc<str>], pos: TextPos) -> TextPos {
    if lines.is_empty() {
        return TextPos::default();
    }
    let line = pos.line.min(lines.len() - 1);
    let text = line_of(lines, line);
    let mut col = pos.col.min(text.len());
    while !text.is_char_boundary(col) {
        col -= 1;
    }
    TextPos { line, col }
}

fn prev_boundary(s: &str, col: usize) -> usize {
    s[..col.min(s.len())]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(i, _)| i)
}

fn next_boundary(s: &str, col: usize) -> usize {
    let col = col.min(s.len());
    s[col..]
        .graphemes(true)
        .next()
        .map_or(s.len(), |g| col + g.len())
}

#[derive(PartialEq, Clone, Copy)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class(c: char) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

fn word_left(s: &str, col: usize) -> usize {
    let mut it = s[..col.min(s.len())].char_indices().rev().peekable();
    while it.peek().is_some_and(|&(_, c)| class(c) == Class::Space) {
        it.next();
    }
    let Some(&(mut at, c)) = it.peek() else {
        return 0;
    };
    let k = class(c);
    while let Some(&(i, c)) = it.peek() {
        if class(c) != k {
            break;
        }
        at = i;
        it.next();
    }
    at
}

fn word_right(s: &str, col: usize) -> usize {
    let col = col.min(s.len());
    let mut it = s[col..]
        .char_indices()
        .map(|(i, c)| (col + i, c))
        .peekable();
    while it.peek().is_some_and(|&(_, c)| class(c) == Class::Space) {
        it.next();
    }
    let Some(&(_, c)) = it.peek() else {
        return s.len();
    };
    let k = class(c);
    while let Some(&(i, c)) = it.peek() {
        if class(c) != k {
            return i;
        }
        it.next();
    }
    s.len()
}

/// The word (or run of spaces or punctuation) around `col`.
fn word_at(s: &str, col: usize) -> Range<usize> {
    let col = col.min(s.len());
    let Some(c) = s[col..]
        .chars()
        .next()
        .or_else(|| s[..col].chars().next_back())
    else {
        return col..col;
    };
    let k = class(c);
    let start = s[..col]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| class(c) == k)
        .last()
        .map_or(col, |(i, _)| i);
    let end = s[col..]
        .char_indices()
        .find(|&(_, c)| class(c) != k)
        .map_or(s.len(), |(i, _)| col + i);
    start..end
}

#[derive(Clone, Copy)]
enum Move {
    Left,
    Right,
    Up,
    Down,
    WordLeft,
    WordRight,
    Home,
    End,
    DocStart,
    DocEnd,
}

/// The diff's cursor line (status bar, blame) for the caret.
fn cursor_line(sel: TextSel) -> CursorLine {
    match sel.side {
        EditSide::Old => CursorLine::Old(sel.head.line + 1),
        EditSide::New => CursorLine::New(sel.head.line + 1),
    }
}

impl Workspace {
    /// Whether the right side of the active diff can be edited: a working
    /// tree or index file with text, not one from the history, a deleted
    /// file, a binary file or a merge conflict (resolved with its own actions).
    pub(super) fn right_editable(&self) -> bool {
        if self.active_tab().is_none_or(|t| t.commit.is_some()) {
            return false;
        }
        self.diff().is_some_and(|d| {
            !d.binary
                && d.conflict.is_none()
                && !matches!(d.change.kind, ChangeKind::Deleted | ChangeKind::Conflicted)
        })
    }

    fn sel(&self) -> Option<TextSel> {
        self.active_tab().and_then(|t| t.sel)
    }

    fn set_sel(&mut self, sel: TextSel, cx: &mut Context<Self>) {
        if let Some(tab) = self.active.and_then(|a| self.tabs.get_mut(a)) {
            tab.sel = Some(sel);
            tab.history.last = None;
            // The status bar's line number and the blame follow the caret.
            if let Some(d) = tab.diff.as_mut() {
                d.cursor = Some(cursor_line(sel));
            }
        }
        self.ime_marked = None;
        self.reveal_caret(cx);
        cx.notify();
    }

    /// A press on a line's text: places the caret, or with Shift extends the
    /// selection; a double press selects a word and a triple press the line.
    pub(super) fn text_mouse_down(
        &mut self,
        side: EditSide,
        pos: TextPos,
        clicks: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.diff_focus);
        let Some(d) = self.diff() else { return };
        let lines = d.side_lines(side);
        let pos = clamp(lines, pos);
        let text = line_of(lines, pos.line);
        let last_line = lines.len().saturating_sub(1);
        let current = self.sel();
        let sel = match current {
            Some(s) if shift && s.side == side => TextSel { head: pos, ..s },
            _ if clicks == 2 => {
                let w = word_at(text, pos.col);
                TextSel {
                    side,
                    anchor: TextPos {
                        line: pos.line,
                        col: w.start,
                    },
                    head: TextPos {
                        line: pos.line,
                        col: w.end,
                    },
                }
            }
            _ if clicks >= 3 => TextSel {
                side,
                anchor: TextPos {
                    line: pos.line,
                    col: 0,
                },
                head: if pos.line < last_line {
                    TextPos {
                        line: pos.line + 1,
                        col: 0,
                    }
                } else {
                    TextPos {
                        line: pos.line,
                        col: text.len(),
                    }
                },
            },
            _ => TextSel::caret(side, pos),
        };
        self.text_drag = true;
        if let Some(tab) = self.active.and_then(|a| self.tabs.get_mut(a)) {
            tab.sel = Some(sel);
            tab.history.last = None;
        }
        self.ime_marked = None;
        cx.notify();
    }

    /// The pointer moved over a line while a selection is being dragged.
    pub(super) fn text_mouse_drag(
        &mut self,
        side: EditSide,
        pos: TextPos,
        pressed: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.text_drag {
            return;
        }
        if !pressed {
            self.text_drag = false;
            return;
        }
        let Some(lines) = self.diff().map(|d| d.side_lines(side)) else {
            return;
        };
        let pos = clamp(lines, pos);
        if let Some(tab) = self.active.and_then(|a| self.tabs.get_mut(a)) {
            if let Some(sel) = tab.sel.as_mut().filter(|s| s.side == side && s.head != pos) {
                sel.head = pos;
                cx.notify();
            }
        }
    }

    /// Where `m` takes the caret.
    fn moved(&self, sel: TextSel, m: Move) -> Option<TextPos> {
        let d = self.diff()?;
        let lines = d.side_lines(sel.side);
        if lines.is_empty() {
            return None;
        }
        let p = clamp(lines, sel.head);
        let text = line_of(lines, p.line);
        let at = |line: usize, col: usize| TextPos { line, col };
        Some(match m {
            Move::Left if p.col > 0 => at(p.line, prev_boundary(text, p.col)),
            Move::Left if p.line > 0 => at(p.line - 1, line_of(lines, p.line - 1).len()),
            Move::Left => p,
            Move::Right if p.col < text.len() => at(p.line, next_boundary(text, p.col)),
            Move::Right if p.line + 1 < lines.len() => at(p.line + 1, 0),
            Move::Right => p,
            Move::WordLeft if p.col > 0 => at(p.line, word_left(text, p.col)),
            Move::WordRight if p.col < text.len() => at(p.line, word_right(text, p.col)),
            Move::WordLeft | Move::WordRight => {
                return self.moved(
                    sel,
                    if matches!(m, Move::WordLeft) {
                        Move::Left
                    } else {
                        Move::Right
                    },
                )
            }
            Move::Up | Move::Down => {
                // The next line up or down that is shown (folds are skipped).
                let rows = &d.rows;
                let here = rows
                    .iter()
                    .position(|r| row_line(r, sel.side) == Some(p.line));
                let next = match (here, m) {
                    (Some(i), Move::Up) => {
                        rows[..i].iter().rev().find_map(|r| row_line(r, sel.side))
                    }
                    (Some(i), _) => rows[i + 1..].iter().find_map(|r| row_line(r, sel.side)),
                    (None, Move::Up) => p.line.checked_sub(1),
                    (None, _) => (p.line + 1 < lines.len()).then_some(p.line + 1),
                };
                let Some(line) = next else {
                    return Some(if matches!(m, Move::Up) {
                        at(p.line, 0)
                    } else {
                        at(p.line, text.len())
                    });
                };
                let chars = text[..p.col].chars().count();
                let target = line_of(lines, line);
                let col = target
                    .char_indices()
                    .nth(chars)
                    .map_or(target.len(), |(i, _)| i);
                at(line, col)
            }
            Move::Home => {
                let indent = text.len() - text.trim_start().len();
                at(p.line, if p.col == indent { 0 } else { indent })
            }
            Move::End => at(p.line, text.len()),
            Move::DocStart => at(0, 0),
            Move::DocEnd => at(lines.len() - 1, line_of(lines, lines.len() - 1).len()),
        })
    }

    fn move_caret(&mut self, m: Move, select: bool, cx: &mut Context<Self>) {
        let Some(sel) = self.sel() else { return };
        // Left/Right without Shift first collapse a selection to its edge.
        if !select && !sel.is_empty() && matches!(m, Move::Left | Move::Right) {
            let (a, b) = sel.range();
            let to = if matches!(m, Move::Left) { a } else { b };
            self.set_sel(TextSel::caret(sel.side, to), cx);
            return;
        }
        let Some(head) = self.moved(sel, m) else {
            return;
        };
        let next = if select {
            TextSel { head, ..sel }
        } else {
            TextSel::caret(sel.side, head)
        };
        self.set_sel(next, cx);
    }

    /// Unfolds the caret's line if it is folded, and scrolls it into view.
    fn reveal_caret(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.sel() else { return };
        let layout = self.layout;
        let Some(ix) = self.active else { return };
        let Some(d) = self.tabs[ix].diff.as_mut() else {
            return;
        };
        let line = sel.head.line;
        let find = |rows: &[Row]| {
            rows.iter()
                .position(|r| row_line(r, sel.side) == Some(line))
        };
        if find(&d.rows).is_none() && d.conflict.is_none() {
            let mut last: Option<usize> = None;
            let mut fold = None;
            for r in &d.rows {
                if let Some(l) = row_line(r, sel.side) {
                    last = Some(l);
                } else if let Row::Fold { id, hidden } = r {
                    let first = last.map_or(0, |l| l + 1);
                    if first <= line && line < first + hidden {
                        fold = Some(*id);
                        break;
                    }
                }
            }
            if let Some(id) = fold {
                d.expanded.insert(id);
                d.rows = d.file.rows(layout, &d.expanded);
                d.wrap = None;
            }
        }
        let Some(row) = find(&d.rows) else { return };
        let visual = d.wrap.as_ref().map_or(row, |w| w.visual_of(row));
        let text = d.side_lines(sel.side).get(line).cloned();
        let wrapped = d.wrap.is_some();
        let tab = &mut self.tabs[ix];
        let base = tab.scroll.0.borrow().base_handle.clone();
        let view = f32::from(base.bounds().size.height);
        if view > 0. {
            let row_h = super::diff_pane::ROW_HEIGHT;
            let first = (-f32::from(base.offset().y) / row_h).ceil() as usize;
            let shown = ((view / row_h).floor() as usize).max(1);
            if visual < first {
                tab.scroll.scroll_to_item(visual, gpui::ScrollStrategy::Top);
            } else if visual >= first + shown {
                tab.scroll
                    .scroll_to_item(visual, gpui::ScrollStrategy::Bottom);
            }
        }
        // Sideways, when lines don't wrap.
        if let (false, Some(text), Some(cw)) = (wrapped, text, self.char_width) {
            let x = text[..sel.head.col.min(text.len())].chars().count() as f32 * cw;
            let width = self.code_width();
            let max = self.max_h_scroll(cx);
            let tab = &mut self.tabs[ix];
            if x < tab.h_scroll {
                tab.h_scroll = (x - 4. * cw).max(0.);
            } else if width > 0. && x > tab.h_scroll + width - 2. * cw {
                tab.h_scroll = (x - width + 4. * cw).clamp(0., max);
            }
        }
    }

    /// Replaces the right side's text through `f`, which gets the real text
    /// and the selection and returns the new text and caret. The change goes
    /// into the tab's draft and can be undone.
    fn edit(
        &mut self,
        typing: bool,
        cx: &mut Context<Self>,
        f: impl FnOnce(&str, TextSel) -> Option<(String, TextPos)>,
    ) {
        let Some(sel) = self.sel() else { return };
        if sel.side == EditSide::Old || !self.right_editable() {
            if self.diff().is_some() {
                self.flash(
                    if self.right_editable() {
                        "Only the right side can be edited"
                    } else {
                        "This file can't be edited here"
                    },
                    cx,
                );
            }
            return;
        }
        let Some(ix) = self.active else { return };
        let Some(source) = self.tab_source(ix) else {
            return;
        };
        let current = self.tabs[ix]
            .draft
            .as_ref()
            .and_then(|d| d.right.clone())
            .unwrap_or_else(|| source.new.clone());
        let Some((text, caret)) = f(&current, sel) else {
            return;
        };
        if text == current {
            self.set_sel(TextSel::caret(EditSide::New, caret), cx);
            return;
        }
        let tab = &mut self.tabs[ix];
        let now = Instant::now();
        let grouped = typing
            && matches!(tab.history.last, Some((true, at)) if now.duration_since(at) < TYPING_GROUP);
        if !grouped {
            EditHistory::push(
                &mut tab.history.undo,
                Snapshot {
                    right: current,
                    sel: Some(sel),
                },
            );
        }
        tab.history.redo.clear();
        tab.history.last = Some((typing, now));
        tab.sel = Some(TextSel::caret(EditSide::New, caret));
        self.set_right_text(ix, &source, Some(text));
        self.show_tab(ix, false, source, false);
        self.reveal_caret(cx);
        cx.notify();
    }

    fn insert(&mut self, insert: &str, typing: bool, cx: &mut Context<Self>) {
        let insert = insert.replace("\r\n", "\n").replace('\r', "\n");
        self.edit(typing, cx, |text, sel| {
            let (a, b) = sel.range();
            Some(replace(text, a, b, &insert))
        });
    }

    /// Deletes the selection, or else from the caret to where `m` goes.
    fn delete(&mut self, m: Move, cx: &mut Context<Self>) {
        let Some(sel) = self.sel() else { return };
        let target = if sel.is_empty() {
            self.moved(sel, m)
        } else {
            None
        };
        self.edit(false, cx, |text, sel| {
            if !sel.is_empty() {
                let (a, b) = sel.range();
                return Some(replace(text, a, b, ""));
            }
            let at = offset_of(text, sel.head);
            // Characters (not shown columns) go one at a time, so a tab or
            // a line break is deleted whole.
            let (a, b) = match m {
                Move::Left => {
                    let start = line_start(text, sel.head.line);
                    if at == start {
                        let a = at.saturating_sub(1);
                        let a = if a > 0 && text[..a].ends_with('\r') {
                            a - 1
                        } else {
                            a
                        };
                        (a, at)
                    } else {
                        (start + prev_boundary(&text[start..], at - start), at)
                    }
                }
                Move::Right => {
                    let line = real_line(text, sel.head.line);
                    let start = line_start(text, sel.head.line);
                    let end = start + line.strip_suffix('\r').unwrap_or(line).len();
                    if at >= end {
                        (at, (start + line.len() + 1).min(text.len()))
                    } else {
                        (at, start + next_boundary(line, at - start))
                    }
                }
                _ => {
                    let t = offset_of(text, target?);
                    (at.min(t), at.max(t))
                }
            };
            let mut out = String::with_capacity(text.len());
            out.push_str(&text[..a]);
            out.push_str(&text[b..]);
            let caret = pos_of(&out, a);
            Some((out, caret))
        });
    }

    /// The selected text as it really is (tabs included), or the caret's
    /// whole line when nothing is selected.
    fn selected_text(&self) -> Option<String> {
        let sel = self.sel()?;
        let ix = self.active?;
        let source = self.tab_source(ix)?;
        let shown = self.shown_texts(ix, source);
        let text = match sel.side {
            EditSide::Old => shown.old,
            EditSide::New => shown.new,
        };
        let (a, b) = sel.range();
        if sel.is_empty() {
            let line = real_line(&text, a.line);
            return Some(format!("{}\n", line.strip_suffix('\r').unwrap_or(line)));
        }
        let (oa, ob) = (offset_of(&text, a), offset_of(&text, b));
        Some(text[oa.min(ob)..ob.max(oa)].to_string())
    }

    fn undo_redo(&mut self, redo: bool, cx: &mut Context<Self>) {
        let Some(ix) = self.active else { return };
        if !self.right_editable() {
            return;
        }
        let tab = &mut self.tabs[ix];
        let snap = if redo {
            tab.history.redo.pop()
        } else {
            tab.history.undo.pop()
        };
        let Some(snap) = snap else { return };
        let Some(source) = self.tab_source(ix) else {
            return;
        };
        let tab = &mut self.tabs[ix];
        let now = Snapshot {
            right: tab
                .draft
                .as_ref()
                .and_then(|d| d.right.clone())
                .unwrap_or_else(|| source.new.clone()),
            sel: tab.sel,
        };
        let other = if redo {
            &mut tab.history.undo
        } else {
            &mut tab.history.redo
        };
        EditHistory::push(other, now);
        tab.history.last = None;
        tab.sel = snap.sel;
        self.set_right_text(ix, &source, Some(snap.right));
        self.show_tab(ix, false, source, false);
        self.reveal_caret(cx);
        cx.notify();
    }

    /// Key handling for the diff's text, added to the element that has its focus.
    pub(super) fn diff_text_actions(&self, el: gpui::Div, cx: &mut Context<Self>) -> gpui::Div {
        use Move::*;
        el.on_action(cx.listener(|this, _: &ti::Left, _, cx| this.move_caret(Left, false, cx)))
            .on_action(cx.listener(|this, _: &ti::Right, _, cx| this.move_caret(Right, false, cx)))
            .on_action(cx.listener(|this, _: &ti::Up, _, cx| this.move_caret(Up, false, cx)))
            .on_action(cx.listener(|this, _: &ti::Down, _, cx| this.move_caret(Down, false, cx)))
            .on_action(
                cx.listener(|this, _: &ti::SelectLeft, _, cx| this.move_caret(Left, true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ti::SelectRight, _, cx| this.move_caret(Right, true, cx)),
            )
            .on_action(cx.listener(|this, _: &ti::SelectUp, _, cx| this.move_caret(Up, true, cx)))
            .on_action(
                cx.listener(|this, _: &ti::SelectDown, _, cx| this.move_caret(Down, true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ti::WordLeft, _, cx| this.move_caret(WordLeft, false, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ti::WordRight, _, cx| this.move_caret(WordRight, false, cx)),
            )
            .on_action(cx.listener(|this, _: &ti::SelectWordLeft, _, cx| {
                this.move_caret(WordLeft, true, cx)
            }))
            .on_action(cx.listener(|this, _: &ti::SelectWordRight, _, cx| {
                this.move_caret(WordRight, true, cx)
            }))
            .on_action(cx.listener(|this, _: &ti::Home, _, cx| this.move_caret(Home, false, cx)))
            .on_action(cx.listener(|this, _: &ti::End, _, cx| this.move_caret(End, false, cx)))
            .on_action(
                cx.listener(|this, _: &ti::SelectToLineStart, _, cx| {
                    this.move_caret(Home, true, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ti::SelectToLineEnd, _, cx| this.move_caret(End, true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ti::DocStart, _, cx| this.move_caret(DocStart, false, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ti::DocEnd, _, cx| this.move_caret(DocEnd, false, cx)),
            )
            .on_action(cx.listener(|this, _: &ti::SelectToDocStart, _, cx| {
                this.move_caret(DocStart, true, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ti::SelectToDocEnd, _, cx| {
                    this.move_caret(DocEnd, true, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ti::SelectAll, _, cx| {
                let side = this.sel().map_or(EditSide::New, |s| s.side);
                let Some(lines) = this.diff().map(|d| d.side_lines(side)) else {
                    return;
                };
                let end = lines.len().saturating_sub(1);
                let head = TextPos {
                    line: end,
                    col: line_of(lines, end).len(),
                };
                if let Some(tab) = this.active.and_then(|a| this.tabs.get_mut(a)) {
                    tab.sel = Some(TextSel {
                        side,
                        anchor: TextPos::default(),
                        head,
                    });
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ti::Cancel, _, cx| {
                if let Some(sel) = this.sel().filter(|s| !s.is_empty()) {
                    this.set_sel(TextSel::caret(sel.side, sel.head), cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ti::Copy, _, cx| {
                if let Some(text) = this.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }))
            .on_action(cx.listener(|this, _: &ti::Cut, _, cx| {
                let Some(sel) = this.sel() else { return };
                if let Some(text) = this.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                if sel.side == EditSide::New && this.right_editable() {
                    if sel.is_empty() {
                        // Like an editor: Cut with nothing selected takes the line.
                        let next = TextPos {
                            line: sel.head.line + 1,
                            col: 0,
                        };
                        let start = TextPos {
                            line: sel.head.line,
                            col: 0,
                        };
                        this.edit(false, cx, |text, _| {
                            let end = if sel.head.line + 1 < text.split('\n').count() {
                                next
                            } else {
                                TextPos {
                                    line: sel.head.line,
                                    col: usize::MAX,
                                }
                            };
                            Some(replace(text, start, end, ""))
                        });
                    } else {
                        this.delete(Move::Left, cx);
                    }
                } else {
                    this.edit(false, cx, |_, _| None);
                }
            }))
            .on_action(cx.listener(|this, _: &ti::Paste, _, cx| {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    this.insert(&text, false, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ti::Backspace, _, cx| this.delete(Left, cx)))
            .on_action(cx.listener(|this, _: &ti::Delete, _, cx| this.delete(Right, cx)))
            .on_action(cx.listener(|this, _: &ti::DeleteWordLeft, _, cx| this.delete(WordLeft, cx)))
            .on_action(
                cx.listener(|this, _: &ti::DeleteWordRight, _, cx| this.delete(WordRight, cx)),
            )
            .on_action(cx.listener(|this, _: &ti::DeleteToLineStart, _, cx| this.delete(Home, cx)))
            .on_action(cx.listener(|this, _: &ti::Newline, _, cx| {
                // Keep the indentation of the line the break is made in.
                this.edit(false, cx, |text, sel| {
                    let (a, b) = sel.range();
                    let line = real_line(text, a.line);
                    let indent: String = line[..to_real(line, a.col)]
                        .chars()
                        .take_while(|c| *c == ' ' || *c == '\t')
                        .collect();
                    Some(replace(text, a, b, &format!("\n{indent}")))
                })
            }))
            .on_action(cx.listener(|this, _: &InsertTab, _, cx| {
                // A tab in a file indented with tabs, else spaces to the next stop.
                this.edit(false, cx, |text, sel| {
                    let (a, b) = sel.range();
                    let tabs = text.starts_with('\t') || text.contains("\n\t");
                    let insert = if tabs {
                        "\t".to_string()
                    } else {
                        let line = real_line(text, a.line);
                        let col = line[..to_real(line, a.col)].chars().count();
                        " ".repeat(4 - col % 4)
                    };
                    Some(replace(text, a, b, &insert))
                })
            }))
            .on_action(cx.listener(|this, _: &Undo, _, cx| this.undo_redo(false, cx)))
            .on_action(cx.listener(|this, _: &Redo, _, cx| this.undo_redo(true, cx)))
            .on_action(cx.listener(|_, _: &ti::ShowCharacterPalette, window, _| {
                window.show_character_palette()
            }))
    }

    /// The caret's line as shown, for the platform's text input (IME).
    fn ime_line(&self) -> Option<(TextSel, Arc<str>)> {
        let sel = self.sel()?;
        let lines = self.diff()?.side_lines(sel.side);
        Some((
            sel,
            lines
                .get(sel.head.line)
                .cloned()
                .unwrap_or_else(|| Arc::from("")),
        ))
    }
}

fn to_utf16(s: &str, byte: usize) -> usize {
    s[..byte.min(s.len())].encode_utf16().count()
}

fn from_utf16(s: &str, units: usize) -> usize {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        if n >= units {
            return i;
        }
        n += c.len_utf16();
    }
    s.len()
}

/// Typing (and IME composition) in the diff. The platform sees the caret's
/// line as the whole document.
impl EntityInputHandler for Workspace {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let (_, line) = self.ime_line()?;
        let (a, b) = (from_utf16(&line, range.start), from_utf16(&line, range.end));
        adjusted.replace(to_utf16(&line, a)..to_utf16(&line, b));
        Some(line[a..b.max(a)].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (sel, line) = self.ime_line()?;
        let (a, b) = sel.range();
        let range = if a.line == b.line {
            to_utf16(&line, a.col)..to_utf16(&line, b.col)
        } else {
            let c = to_utf16(&line, sel.head.col);
            c..c
        };
        Some(UTF16Selection {
            range,
            reversed: sel.head < sel.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let (_, line) = self.ime_line()?;
        let m = self.ime_marked.clone()?;
        Some(to_utf16(&line, m.start)..to_utf16(&line, m.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.ime_marked = None;
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_in_line(range, text, false, cx);
        self.ime_marked = None;
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = self.replace_in_line(range, text, true, cx);
        self.ime_marked = start
            .filter(|_| !text.is_empty())
            .map(|s| s..s + text.len());
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.caret_bounds.get()
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Workspace {
    /// Replaces `range` (UTF-16, in the caret's line), the marked text, or
    /// else the selection with `text`. Returns where the text starts in the line.
    fn replace_in_line(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        composing: bool,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        let (sel, line) = self.ime_line()?;
        let in_line = range
            .map(|r| from_utf16(&line, r.start)..from_utf16(&line, r.end))
            .or(self.ime_marked.clone());
        let (a, b) = match in_line {
            Some(r) => (
                TextPos {
                    line: sel.head.line,
                    col: r.start,
                },
                TextPos {
                    line: sel.head.line,
                    col: r.end.max(r.start),
                },
            ),
            None => sel.range(),
        };
        if let Some(tab) = self.active.and_then(|i| self.tabs.get_mut(i)) {
            tab.sel = Some(TextSel {
                side: sel.side,
                anchor: a,
                head: b,
            });
        }
        // Plain typing groups into one undo step; a composition never splits one.
        let typing = composing || text.graphemes(true).count() == 1;
        self.insert(text, typing, cx);
        let after = self.sel();
        if after.is_none_or(|s| s.side != EditSide::New) || !self.right_editable() {
            // Read-only: nothing changed; put the selection back.
            if let Some(tab) = self.active.and_then(|i| self.tabs.get_mut(i)) {
                tab.sel = Some(sel);
            }
            return None;
        }
        Some(a.col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_map_between_shown_and_real() {
        let real = "\tab\tc";
        // Shown: "    ab  c"
        assert_eq!(to_shown(real, 0), 0);
        assert_eq!(to_shown(real, 1), 4);
        assert_eq!(to_shown(real, 3), 6);
        assert_eq!(to_shown(real, 4), 8);
        assert_eq!(to_real(real, 0), 0);
        assert_eq!(to_real(real, 1), 0);
        assert_eq!(to_real(real, 3), 1);
        assert_eq!(to_real(real, 4), 1);
        assert_eq!(to_real(real, 5), 2);
        assert_eq!(to_real(real, 8), 4);
        assert_eq!(to_real(real, 99), 5);
        // A carriage return is never part of the shown line.
        assert_eq!(to_real("ab\r", 2), 2);
        assert_eq!(to_real("ab\r", 9), 2);
    }

    #[test]
    fn replaces_across_lines() {
        let text = "one\n\ttwo\nthree\n";
        let a = TextPos { line: 0, col: 1 };
        let b = TextPos { line: 1, col: 5 }; // after "\tt" (shown "    t")
        let (out, caret) = replace(text, a, b, "X");
        assert_eq!(out, "oXwo\nthree\n");
        assert_eq!(caret, TextPos { line: 0, col: 2 });
        let (out, caret) = replace(
            text,
            TextPos { line: 2, col: 5 },
            TextPos { line: 2, col: 5 },
            "\n",
        );
        assert_eq!(out, "one\n\ttwo\nthree\n\n");
        assert_eq!(caret, TextPos { line: 3, col: 0 });
    }

    #[test]
    fn words() {
        assert_eq!(word_left("foo.bar baz", 11), 8);
        assert_eq!(word_left("foo.bar baz", 8), 4);
        assert_eq!(word_right("foo.bar baz", 0), 3);
        assert_eq!(word_right("foo.bar baz", 3), 4);
        assert_eq!(word_at("let value = 1", 6), 4..9);
    }

    #[test]
    fn selection_per_line() {
        let sel = TextSel {
            side: EditSide::New,
            anchor: TextPos { line: 2, col: 3 },
            head: TextPos { line: 0, col: 1 },
        };
        assert_eq!(
            line_sel(Some(&sel), EditSide::New, 0, 5, true),
            LineSel {
                range: Some(1..5),
                eol: true,
                caret: Some(1)
            }
        );
        assert_eq!(
            line_sel(Some(&sel), EditSide::New, 1, 0, true),
            LineSel {
                range: None,
                eol: true,
                caret: None
            }
        );
        assert_eq!(
            line_sel(Some(&sel), EditSide::New, 2, 9, true),
            LineSel {
                range: Some(0..3),
                eol: false,
                caret: None
            }
        );
        assert_eq!(
            line_sel(Some(&sel), EditSide::Old, 0, 5, true),
            LineSel::default()
        );
    }
}
