//! The diff pane: header with layout toggle and actions, column labels, and
//! the virtualised list of diff rows.

use std::ops::Range;

use gpui::{
    div, pattern_slash, prelude::*, px, uniform_list, Context, FontStyle, HighlightStyle, Hsla,
    SharedString, StyledText, Window,
};

use super::diff_edit::{inline_side, line_sel, EditSide, LineSel, TextPos, TextSel};
use super::sidebar::{file_badge, status_color};
use super::sidebar::{render_context_menu, MenuItem};
use super::widgets::{icon, icon_button, tooltip};
use super::workspace::{CursorLine, DiffState, Menu, MergeDirection, Workspace};
use crate::conflict::Resolution;
use crate::diff::{Layout, LineKind, Row, Side};
use crate::syntax::{self, Lang};
use crate::theme::{ActiveTheme as _, Theme, ThemeState};

pub const ROW_HEIGHT: f32 = 20.;

impl Workspace {
    pub(super) fn render_diff_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = cx.theme().clone();
        let mut pane = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(t.editor)
            .border_1()
            .border_color(t.border)
            .rounded(px(8.));

        let Some(diff) = self.diff() else {
            let msg = if self.staged.is_empty() && self.unstaged.is_empty() {
                "Nothing to commit. The working tree is clean."
            } else {
                "Select a file to see its changes."
            };
            let msg = match super::shortcuts::label("QuickOpen", cx) {
                Some(keys) if !self.unstaged.is_empty() || !self.staged.is_empty() => {
                    format!("Select a file to see its changes, or press {keys} to find one.")
                }
                _ => msg.to_string(),
            };
            return pane.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(t.muted)
                    .child(msg),
            );
        };

        pane = pane.child(self.render_diff_header(&t, cx));
        pane = pane.child(
            div()
                .h(px(24.))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(14.))
                .text_size(px(12.))
                .text_color(t.muted)
                .border_b_1()
                .border_color(t.border)
                .children(breadcrumbs(&diff.change.path, &t)),
        );
        if self.effective_layout() == Layout::SideBySide {
            pane = pane.child(
                div()
                    .flex_none()
                    .flex()
                    .text_size(px(11.))
                    .text_color(t.muted)
                    .border_b_1()
                    .border_color(t.border)
                    .child(column_head("commit", &diff.left_label, &t))
                    .child(
                        div()
                            .w(px(GUTTER))
                            .flex_none()
                            .h_full()
                            .border_l_1()
                            .border_r_1()
                            .border_color(t.border),
                    )
                    .child(column_head("file", &diff.right_label, &t)),
            );
        }

        if let Some(doc) = diff.conflict.as_ref().filter(|d| d.conflicts.is_empty()) {
            pane = pane.child(self.render_resolved_banner(doc.lines.is_empty(), &t, cx));
        }
        if diff.conflict.is_none() && diff.file.is_empty() {
            let note = if diff.empty {
                "This file is empty."
            } else {
                "No text changes (mode or line-ending changes only)."
            };
            return pane.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(t.muted)
                    .child(note),
            );
        }

        let scroll = self
            .active_tab()
            .map(|t| t.scroll.clone())
            .unwrap_or_default();
        if self.char_width.is_none() {
            let mono = cx.global::<ThemeState>().mono_font.clone();
            let ts = window.text_system();
            let font_id = ts.resolve_font(&gpui::font(mono));
            self.char_width = ts
                .advance(font_id, px(CODE_SIZE), 'm')
                .ok()
                .map(|s| f32::from(s.width));
        }
        // Keep the horizontal scroll in range after a resize or layout change.
        let max = self.max_h_scroll(cx);
        if let Some(tab) = self.active.and_then(|a| self.tabs.get_mut(a)) {
            tab.h_scroll = tab.h_scroll.min(max);
        }
        self.update_wrap(cx);
        let count = self.visual_rows();
        let width = self.diff_width.clone();
        // The diff's text takes focus when clicked: then it can be selected
        // and copied, and the right side typed into.
        let (focus, entity) = (self.diff_focus.clone(), cx.entity());
        let text_area = div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .track_focus(&self.diff_focus)
            .key_context("DiffEditor");
        pane.child(
            self.diff_text_actions(text_area, cx)
                .child(self.render_rows(count, scroll, cx))
                .children(self.render_scroll_indicators(&t, cx))
                .child(
                    gpui::canvas(
                        move |bounds, window, _| {
                            let w = f32::from(bounds.size.width);
                            if width.get() != w {
                                width.set(w);
                                // Wrapped lines depend on the width: lay out again.
                                window.on_next_frame(|window, _| window.refresh());
                            }
                        },
                        move |bounds, _, window, cx| {
                            window.handle_input(
                                &focus,
                                gpui::ElementInputHandler::new(bounds, entity.clone()),
                                cx,
                            );
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                ),
        )
    }

    /// Width available to code text on one side, in pixels.
    pub(super) fn code_width(&self) -> f32 {
        let w = self.diff_width.get();
        if self.diff().is_some_and(|d| d.conflict.is_some()) {
            return w - 44. - 16. - 12.;
        }
        match self.layout {
            Layout::SideBySide => (w - GUTTER) / 2. - 48. - 16. - 12.,
            Layout::Inline => w - 88. - 16. - 12. - 56.,
        }
    }

    /// Characters that fit on one line of code, for word wrap.
    fn wrap_cols(&self) -> Option<usize> {
        let char_width = self.char_width?;
        let w = self.code_width();
        (self.diff_width.get() > 0. && char_width > 0.)
            .then(|| ((w / char_width).floor() as usize).max(8))
    }

    /// Builds (or drops) the active diff's wrapped-row map to match the word
    /// wrap setting and the current width.
    fn update_wrap(&mut self, cx: &gpui::App) {
        let cols = if self.word_wrap(cx) {
            self.wrap_cols()
        } else {
            None
        };
        let Some(d) = self
            .active
            .and_then(|a| self.tabs.get_mut(a))
            .and_then(|t| t.diff.as_mut())
        else {
            return;
        };
        match cols {
            None => d.wrap = None,
            Some(cols) if d.wrap.as_ref().is_some_and(|w| w.cols == cols) => {}
            Some(cols) => d.wrap = Some(WrapMap::new(&d.rows, cols)),
        }
    }

    /// Rows the list shows: diff rows, or wrapped lines while word wrap is on.
    fn visual_rows(&self) -> usize {
        self.diff().map_or(0, |d| match &d.wrap {
            Some(w) => w.count(),
            None => d.rows.len(),
        })
    }

    /// How far the code can scroll sideways: enough to show the end of the longest line.
    pub(super) fn max_h_scroll(&self, cx: &gpui::App) -> f32 {
        if self.word_wrap(cx) {
            return 0.;
        }
        let Some(d) = self.diff() else { return 0. };
        let char_width = self.char_width.unwrap_or(CODE_SIZE * 0.6);
        (d.max_cols() as f32 * char_width + 24. - self.code_width()).max(0.)
    }

    fn render_rows(
        &self,
        count: usize,
        scroll: gpui::UniformListScrollHandle,
        cx: &mut Context<Self>,
    ) -> gpui::UniformList {
        let mut list = uniform_list(
            "diff-rows",
            count,
            cx.processor(|this, range: Range<usize>, window, cx| {
                let text = TextCtx {
                    sel: this.active_tab().and_then(|t| t.sel),
                    caret: this.diff_focus.is_focused(window),
                    caret_bounds: this.caret_bounds.clone(),
                };
                let state = cx.global::<ThemeState>();
                let t = state.theme.clone();
                let mono: SharedString = state.mono_font.clone().into();
                let ui: SharedString = state.ui_font.clone().into();
                let arrows = this.merge_directions();
                let Some(diff) = this.diff() else {
                    return vec![];
                };
                let fonts = (mono, ui);
                let offset = this.active_tab().map_or(0., |t| t.h_scroll);
                range
                    .filter_map(|ix| {
                        let (row, seg) = match &diff.wrap {
                            Some(w) => {
                                let (row, seg) = w.locate(ix)?;
                                (row, Some((seg, w.cols)))
                            }
                            None => (ix, None),
                        };
                        diff.rows.get(row).map(|r| (ix, r, seg))
                    })
                    .map(|(ix, row, seg)| {
                        render_row(ix, row, seg, diff, arrows, offset, &t, &fonts, &text, cx)
                    })
                    .collect()
            }),
        )
        .track_scroll(scroll)
        .flex_1()
        .min_h_0()
        // Sideways scrolling: trackpad swipes, or Shift + mouse wheel.
        .on_scroll_wheel(
            cx.listener(|this, e: &gpui::ScrollWheelEvent, _, cx| this.on_diff_scroll(e, cx)),
        );
        // Without this, gpui turns a purely sideways swipe into vertical scrolling.
        list.style().restrict_scroll_to_axis = Some(true);
        list
    }

    /// Scrolls the code sideways. Each gesture is locked to the axis it starts
    /// in, so a sideways swipe doesn't also scroll the list up or down (and
    /// the reverse).
    fn on_diff_scroll(&mut self, e: &gpui::ScrollWheelEvent, cx: &mut Context<Self>) {
        let d = e.delta.pixel_delta(px(ROW_HEIGHT));
        let (dx, dy) = (f32::from(d.x), f32::from(d.y));
        let now = std::time::Instant::now();
        let Some(tab) = self.active.and_then(|a| self.tabs.get(a)) else {
            return;
        };
        let base = tab.scroll.0.borrow().base_handle.clone();
        // A new gesture: a trackpad touch starts, or the wheel was idle for a moment.
        let idle = self
            .scroll_axis
            .is_none_or(|(_, at)| now.duration_since(at) > SCROLL_GESTURE_GAP);
        if matches!(e.touch_phase, gpui::TouchPhase::Started) || idle {
            self.scroll_axis = None;
        }
        let horizontal = match self.scroll_axis {
            Some((axis, _)) => axis,
            None if dx == 0. && dy == 0. => return,
            None => {
                // gpui scrolls the list only along the larger axis of an event,
                // so a sideways first event has not moved it vertically.
                self.lock_y = f32::from(base.offset().y).clamp(-self.max_v_scroll(), 0.);
                dx.abs() > dy.abs()
            }
        };
        self.scroll_axis = Some((horizontal, now));
        if !horizontal {
            return;
        }
        // Hold the vertical position while scrolling sideways.
        let offset = base.offset();
        if f32::from(offset.y) != self.lock_y {
            base.set_offset(gpui::point(offset.x, px(self.lock_y)));
            cx.notify();
        }
        if dx == 0. {
            return;
        }
        // Trackpads report raw pixels; damp them so the code doesn't race away.
        let dx = match e.delta {
            gpui::ScrollDelta::Pixels(_) => dx * TRACKPAD_SPEED,
            gpui::ScrollDelta::Lines(_) => dx,
        };
        let max = self.max_h_scroll(cx);
        if let Some(tab) = self.active.and_then(|a| self.tabs.get_mut(a)) {
            let next = (tab.h_scroll - dx).clamp(0., max);
            if next != tab.h_scroll {
                tab.h_scroll = next;
                cx.notify();
            }
        }
    }

    /// How far the list can scroll down. (`uniform_list` doesn't report a max offset.)
    fn max_v_scroll(&self) -> f32 {
        let (Some(tab), Some(diff)) = (self.active_tab(), self.diff()) else {
            return 0.;
        };
        let view_h = f32::from(tab.scroll.0.borrow().base_handle.bounds().size.height);
        let rows = diff.wrap.as_ref().map_or(diff.rows.len(), |w| w.count());
        (rows as f32 * ROW_HEIGHT - view_h).max(0.)
    }

    /// Scrollbars over the right and bottom edges of the diff. Drag a thumb to
    /// scroll, or click the track to jump there.
    fn render_scroll_indicators(&self, t: &Theme, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let Some(tab) = self.active_tab() else {
            return vec![];
        };
        let base = tab.scroll.0.borrow().base_handle.clone();
        let (bounds, offset) = (base.bounds(), base.offset());
        let (view_w, view_h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let mut bars = Vec::new();
        let max_y = self.max_v_scroll();
        if max_y > 0. && view_h > 0. {
            let thumb = (view_h * view_h / (view_h + max_y))
                .max(MIN_THUMB)
                .min(view_h);
            let value = (-f32::from(offset.y)).clamp(0., max_y);
            let geometry = Scrollbar {
                vertical: true,
                track_start: f32::from(bounds.origin.y),
                track_len: view_h,
                thumb,
                value,
                max: max_y,
            };
            bars.push(self.render_scrollbar(geometry, t, cx));
        }
        let max_x = self.max_h_scroll(cx);
        if max_x > 0. && view_w > 0. {
            let code = self.code_width().max(1.);
            // Leave the corner to the vertical bar.
            let track_len = if max_y > 0. { view_w - TRACK } else { view_w };
            let thumb = (track_len * code / (code + max_x))
                .max(MIN_THUMB)
                .min(track_len);
            let geometry = Scrollbar {
                vertical: false,
                track_start: f32::from(bounds.origin.x),
                track_len,
                thumb,
                value: tab.h_scroll.clamp(0., max_x),
                max: max_x,
            };
            bars.push(self.render_scrollbar(geometry, t, cx));
        }
        bars
    }

    fn render_scrollbar(
        &self,
        bar: Scrollbar,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let travel = (bar.track_len - bar.thumb).max(1.);
        let thumb_at = travel * (bar.value / bar.max);
        let dragging = self
            .scrollbar_drag
            .is_some_and(|d| d.vertical == bar.vertical);
        let (idle, strong) = (t.muted.opacity(0.45), t.muted.opacity(0.8));
        let group = if bar.vertical {
            "vscrollbar"
        } else {
            "hscrollbar"
        };
        let thumb = div()
            .absolute()
            .rounded(px(SCROLLBAR / 2.))
            .bg(if dragging { strong } else { idle })
            .group_hover(group, move |s| s.bg(strong));
        let thumb = if bar.vertical {
            thumb
                .top(px(thumb_at))
                .right(px(2.))
                .w(px(SCROLLBAR))
                .h(px(bar.thumb))
        } else {
            thumb
                .left(px(thumb_at))
                .bottom(px(2.))
                .h(px(SCROLLBAR))
                .w(px(bar.thumb))
        };
        let track = div()
            .id(group)
            .group(group)
            .absolute()
            .child(thumb)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, e: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let pointer = if bar.vertical {
                        f32::from(e.position.y)
                    } else {
                        f32::from(e.position.x)
                    };
                    let at = pointer - bar.track_start;
                    let mut value = bar.value;
                    if at < thumb_at || at > thumb_at + bar.thumb {
                        // Clicked the track: centre the thumb on the pointer.
                        value = ((at - bar.thumb / 2.) / travel * bar.max).clamp(0., bar.max);
                        this.set_diff_scroll(bar.vertical, value, cx);
                    }
                    this.scrollbar_drag = Some(ScrollbarDrag {
                        vertical: bar.vertical,
                        start_pointer: pointer,
                        start_value: value,
                        per_px: bar.max / travel,
                    });
                    cx.notify();
                }),
            );
        if bar.vertical {
            track.top_0().right_0().w(px(TRACK)).h(px(bar.track_len))
        } else {
            track.bottom_0().left_0().h(px(TRACK)).w(px(bar.track_len))
        }
        .into_any_element()
    }

    /// Follows the pointer while a scrollbar thumb is dragged.
    pub(super) fn drag_scrollbar(&mut self, e: &gpui::MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.scrollbar_drag else {
            return;
        };
        if e.pressed_button != Some(gpui::MouseButton::Left) {
            // The button came up outside the window.
            self.scrollbar_drag = None;
            cx.notify();
            return;
        }
        let pointer = if drag.vertical {
            f32::from(e.position.y)
        } else {
            f32::from(e.position.x)
        };
        let value = drag.start_value + (pointer - drag.start_pointer) * drag.per_px;
        self.set_diff_scroll(drag.vertical, value, cx);
    }

    /// Scrolls the diff to `value` pixels from the top (or from the left).
    fn set_diff_scroll(&mut self, vertical: bool, value: f32, cx: &mut Context<Self>) {
        if vertical {
            let max = self.max_v_scroll();
            let Some(tab) = self.active_tab() else { return };
            let base = tab.scroll.0.borrow().base_handle.clone();
            let y = -value.clamp(0., max);
            base.set_offset(gpui::point(base.offset().x, px(y)));
            self.lock_y = y;
        } else {
            let max = self.max_h_scroll(cx);
            let Some(tab) = self.active.and_then(|a| self.tabs.get_mut(a)) else {
                return;
            };
            tab.h_scroll = value.clamp(0., max);
        }
        cx.notify();
    }

    /// The right-click menu of a tab, while it is open.
    pub(super) fn render_tab_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(Menu::Tab { ix, at }) = self.menu else {
            return None;
        };
        if ix >= self.tabs.len() {
            return None;
        }
        let t = cx.theme().clone();
        let count = self.tabs.len();
        let items = vec![
            MenuItem::new("tab-close", "Close", true, move |this, window, cx| {
                this.request_close_tab(ix, window, cx)
            })
            .keys(super::shortcuts::label("CloseTab", cx)),
            MenuItem::new(
                "tab-close-others",
                "Close Others",
                count > 1,
                move |this, _, cx| this.close_tabs(|i| i != ix, cx),
            ),
            MenuItem::new(
                "tab-close-right",
                "Close to the Right",
                ix + 1 < count,
                move |this, _, cx| this.close_tabs(|i| i > ix, cx),
            ),
            MenuItem::new("tab-close-all", "Close All", true, |this, _, cx| {
                this.close_tabs(|_| true, cx)
            }),
        ];
        Some(render_context_menu(&t, at, items, cx))
    }

    fn render_tabs(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = self.tabs.iter().enumerate().map(|(ix, tab)| {
            let active = self.active == Some(ix);
            let name = tab.path.rsplit('/').next().unwrap_or(&tab.path).to_string();
            let (badge, badge_color) = file_badge(&name);
            let kind = match &tab.commit {
                Some(c) => Some(c.kind),
                None => self
                    .list(tab.staged)
                    .iter()
                    .find(|c| c.path == tab.path)
                    .map(|c| c.kind),
            };
            let where_label: SharedString = match &tab.commit {
                Some(c) => format!("({})", c.short_sha).into(),
                None if tab.staged => "(Index)".into(),
                None => "(Working Tree)".into(),
            };
            let group: SharedString = format!("tab-{ix}").into();
            let hover = t.hover;
            div()
                .id(SharedString::from(format!(
                    "tab-{}-{}-{}",
                    tab.staged,
                    tab.commit
                        .as_ref()
                        .map(|c| c.short_sha.as_str())
                        .unwrap_or(""),
                    tab.path
                )))
                .group(group.clone())
                .h_full()
                .flex()
                // Shrinks by hiding "(Working Tree)", never below the file name.
                .flex_shrink()
                .items_center()
                .gap(px(6.))
                .pl(px(12.))
                .pr(px(6.))
                .border_r_1()
                .border_color(t.border)
                .whitespace_nowrap()
                .cursor_pointer()
                .when(active, |d| {
                    d.bg(t.editor).border_t_2().border_color(t.accent)
                })
                .when(!active, |d| {
                    d.text_color(t.muted).hover(move |s| s.bg(hover))
                })
                .child(
                    div()
                        .text_size(px(8.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(badge_color)
                        .child(badge),
                )
                .child(
                    div()
                        .flex_none()
                        .max_w(px(160.))
                        .overflow_hidden()
                        .text_ellipsis()
                        .when(!tab.pinned, |d| d.italic())
                        .child(name),
                )
                .child(
                    // Gives way first when tabs get narrow.
                    div()
                        .flex_shrink()
                        .min_w_0()
                        .max_w(px(110.))
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(t.muted)
                        .when(!tab.pinned, |d| d.italic())
                        .child(where_label),
                )
                .children(kind.map(|k| {
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_size(px(12.))
                        .text_color(status_color(k, t))
                        .child(k.letter())
                }))
                .child({
                    let close = icon_button(
                        SharedString::from(format!("close-tab-{ix}")),
                        "close",
                        if active { t.fg } else { t.muted },
                        cx,
                        cx.listener(move |this, _, window, cx| {
                            this.request_close_tab(ix, window, cx)
                        }),
                    )
                    .w(px(18.))
                    .h(px(18.))
                    .tooltip(tooltip(format!(
                        "Close{}",
                        super::shortcuts::hint("CloseTab", cx)
                    )));
                    if tab.draft.is_some() {
                        // Unsaved: a dot that turns into the close button on hover.
                        div()
                            .relative()
                            .w(px(18.))
                            .h(px(18.))
                            .flex_none()
                            .child(
                                div()
                                    .absolute()
                                    .size_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .group_hover(group.clone(), |s| s.invisible())
                                    .child(div().size(px(8.)).rounded_full().bg(if active {
                                        t.fg
                                    } else {
                                        t.muted
                                    })),
                            )
                            .child(
                                close
                                    .absolute()
                                    .invisible()
                                    .group_hover(group.clone(), |s| s.visible()),
                            )
                            .into_any_element()
                    } else if active {
                        close.into_any_element()
                    } else {
                        close
                            .invisible()
                            .group_hover(group.clone(), |s| s.visible())
                            .into_any_element()
                    }
                })
                .on_click(cx.listener(move |this, e: &gpui::ClickEvent, _, cx| {
                    this.activate_tab(ix, cx);
                    if e.click_count() >= 2 {
                        this.pin_tab(ix, cx);
                    }
                }))
                .on_mouse_up(
                    gpui::MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| this.request_close_tab(ix, window, cx)),
                )
                .on_mouse_down(
                    gpui::MouseButton::Right,
                    cx.listener(move |this, e: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.menu = Some(Menu::Tab { ix, at: e.position });
                        cx.notify();
                    }),
                )
        });
        // Keep the active tab in view when it changes.
        if self.tab_scrolled.get() != self.active {
            self.tab_scrolled.set(self.active);
            if let Some(a) = self.active {
                // Tabs are measured when drawn, so scroll right after this frame.
                let h = self.tab_scroll.clone();
                cx.spawn(async move |this, cx| {
                    this.update(cx, |_, cx| {
                        if reveal(&h, a) {
                            cx.notify();
                        }
                    })
                    .ok()
                })
                .detach();
            }
        }
        let handle = self.tab_scroll.clone();
        div()
            .id("tabs")
            .h_full()
            .flex_1()
            .min_w_0()
            .flex()
            .overflow_x_scroll()
            .track_scroll(&self.tab_scroll)
            // A mouse wheel scrolls the tab strip sideways.
            .on_scroll_wheel(move |e, window, cx| {
                let d = e.delta.pixel_delta(px(20.));
                if d.x == px(0.) && d.y != px(0.) {
                    let max = handle.max_offset().width;
                    let o = handle.offset();
                    let x = (o.x + d.y).clamp(-max, px(0.));
                    if x != o.x {
                        handle.set_offset(gpui::point(x, o.y));
                        window.refresh();
                    }
                    cx.stop_propagation();
                }
            })
            .children(tabs)
    }

    /// Shown over a conflicted file once no conflict markers are left in it.
    fn render_resolved_banner(
        &self,
        empty: bool,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let path = self
            .diff()
            .map(|d| d.change.path.clone())
            .unwrap_or_default();
        let unsaved = self.active_tab().is_some_and(|t| t.draft.is_some());
        let text = match (unsaved, empty) {
            (_, true) => "This file has no conflict markers (deleted or emptied on one side).",
            (true, false) => "All conflicts resolved. Save and stage the file to mark it resolved.",
            (false, false) => "All conflicts resolved. Stage the file to mark it resolved.",
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(14.))
            .py(px(6.))
            .bg(t.hunk)
            .text_color(t.hunk_fg)
            .text_size(px(12.))
            .border_b_1()
            .border_color(t.border)
            .child(icon("check", t.hunk_fg))
            .child(div().flex_1().child(text))
            .child(
                div()
                    .id("mark-resolved")
                    .h(px(22.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .bg(t.accent)
                    .text_color(t.on_accent)
                    .hover(|s| s.opacity(0.85))
                    .child(if unsaved { "Save & Stage" } else { "Stage" })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.mark_resolved(path.clone(), window, cx)
                    })),
            )
    }

    fn render_diff_header(&self, t: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(diff) = self.diff() else {
            return div();
        };
        let layout = self.layout;
        let path = diff.change.path.clone();
        let staged = diff.change.staged;
        let from_history = self.active_tab().is_some_and(|t| t.commit.is_some());
        let wrap = self.word_wrap(cx);
        let fg = t.fg;
        let conflicted =
            diff.change.kind == crate::git::ChangeKind::Conflicted && !staged && !from_history;
        let conflicts = diff.conflict.as_ref().map(|c| c.conflicts.len());
        let comparing = conflicted && conflicts.is_none();
        let (prev_tip, next_tip) = if conflicts.is_some() {
            ("Previous Conflict", "Next Conflict")
        } else {
            ("Previous Change", "Next Change")
        };

        let seg = |id: &'static str,
                   icon_name: &'static str,
                   label: &'static str,
                   on: bool,
                   target: Layout,
                   cx: &mut Context<Self>| {
            div()
                .id(id)
                .h(px(22.))
                .w(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(on, |d| d.bg(t.sel))
                .when(!on, |d| d.hover(|s| s.bg(t.hover)))
                .child(icon(icon_name, if on { t.sel_fg } else { t.muted }))
                .tooltip(tooltip(format!(
                    "{label}{}",
                    super::shortcuts::hint("ToggleLayout", cx)
                )))
                .on_click(cx.listener(move |this, _, _, cx| this.set_layout(target, cx)))
        };

        let p_open = path.clone();
        let p_stage = path.clone();
        div()
            .h(px(36.))
            .flex_none()
            .flex()
            .items_center()
            .bg(t.panel)
            .border_b_1()
            .border_color(t.border)
            .child(self.render_tabs(t, cx))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.))
                    .px(px(8.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(t.muted)
                            .mr(px(6.))
                            .child(match conflicts {
                                Some(1) => "1 conflict".to_string(),
                                Some(n) => format!("{n} conflicts"),
                                None => format!("+{} −{}", diff.file.added, diff.file.removed),
                            }),
                    )
                    .when(self.active_tab().is_some_and(|t| t.draft.is_some()), |d| {
                        let button = |id: &'static str, label: &'static str, primary: bool| {
                            div()
                                .id(id)
                                .h(px(22.))
                                .px(px(10.))
                                .flex()
                                .items_center()
                                .rounded(px(4.))
                                .text_size(px(12.))
                                .cursor_pointer()
                                .when(primary, |d| d.bg(t.accent).text_color(t.on_accent))
                                .when(!primary, |d| {
                                    d.border_1().border_color(t.border).text_color(t.fg)
                                })
                                .hover(|s| s.opacity(0.85))
                                .child(label)
                        };
                        d.child(
                            button("discard-draft", "Discard", false)
                                .tooltip(tooltip("Drop unsaved edits"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(a) = this.active {
                                        this.discard_draft(a, cx)
                                    }
                                })),
                        )
                        .child(
                            button("save-draft", "Save", true)
                                .mr(px(8.))
                                .tooltip(tooltip(format!(
                                    "Write these edits to disk{}",
                                    super::shortcuts::hint("Save", cx)
                                )))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(a) = this.active {
                                        this.save_tab(a, window, cx)
                                    }
                                })),
                        )
                    })
                    .when(conflicted, |d| {
                        d.child(
                            icon_button(
                                "compare-conflict",
                                "split",
                                if comparing { t.sel_fg } else { fg },
                                cx,
                                cx.listener(|this, _, _, cx| this.toggle_conflict_compare(cx)),
                            )
                            .when(comparing, |d| d.bg(t.sel))
                            .tooltip(tooltip(if comparing {
                                "Show Conflicts"
                            } else {
                                "Compare Changes (Current ↔ Incoming)"
                            })),
                        )
                    })
                    .when(!conflicted, |d| {
                        d.child(
                            div()
                                .flex()
                                .mr(px(4.))
                                .border_1()
                                .border_color(t.border)
                                .rounded(px(5.))
                                .overflow_hidden()
                                .child(seg(
                                    "seg-sbs",
                                    "split",
                                    "Side by side",
                                    layout == Layout::SideBySide,
                                    Layout::SideBySide,
                                    cx,
                                ))
                                .child(seg(
                                    "seg-inl",
                                    "inline",
                                    "Inline",
                                    layout == Layout::Inline,
                                    Layout::Inline,
                                    cx,
                                )),
                        )
                    })
                    .child(
                        icon_button(
                            "toggle-wrap",
                            "wrap",
                            if wrap { t.sel_fg } else { fg },
                            cx,
                            cx.listener(|this, _, _, cx| this.toggle_word_wrap(cx)),
                        )
                        .when(wrap, |d| d.bg(t.sel))
                        .tooltip(tooltip(format!(
                            "{}{}",
                            if wrap {
                                "Word Wrap: On"
                            } else {
                                "Word Wrap: Off"
                            },
                            super::shortcuts::hint("ToggleWordWrap", cx)
                        ))),
                    )
                    .child(
                        icon_button(
                            "prev-change",
                            "arrow-up",
                            fg,
                            cx,
                            cx.listener(|this, _, _, cx| this.jump_change(false, cx)),
                        )
                        .tooltip(tooltip(format!(
                            "{prev_tip}{}",
                            super::shortcuts::hint("PreviousChange", cx)
                        ))),
                    )
                    .child(
                        icon_button(
                            "next-change",
                            "arrow-down",
                            fg,
                            cx,
                            cx.listener(|this, _, _, cx| this.jump_change(true, cx)),
                        )
                        .tooltip(tooltip(format!(
                            "{next_tip}{}",
                            super::shortcuts::hint("NextChange", cx)
                        ))),
                    )
                    .child(
                        icon_button(
                            "open-current",
                            "open",
                            fg,
                            cx,
                            cx.listener(move |this, _, _, cx| this.open_file(&p_open, cx)),
                        )
                        .tooltip(tooltip("Open File")),
                    )
                    .when(conflicted, |d| {
                        let p = p_stage.clone();
                        d.child(
                            icon_button(
                                "resolve-current",
                                "check",
                                fg,
                                cx,
                                cx.listener(move |this, _, window, cx| {
                                    this.mark_resolved(p.clone(), window, cx)
                                }),
                            )
                            .tooltip(tooltip("Mark as Resolved (Stage File)")),
                        )
                    })
                    .when(!from_history && !conflicted, |d| {
                        d.child(if staged {
                            icon_button(
                                "unstage-current",
                                "minus",
                                fg,
                                cx,
                                cx.listener(move |this, _, _, cx| {
                                    this.unstage(vec![p_stage.clone()], cx)
                                }),
                            )
                            .tooltip(tooltip("Unstage File"))
                        } else {
                            icon_button(
                                "stage-current",
                                "plus",
                                fg,
                                cx,
                                cx.listener(move |this, _, _, cx| {
                                    this.stage(vec![p_stage.clone()], cx)
                                }),
                            )
                            .tooltip(tooltip("Stage File"))
                        })
                    })
                    .child({
                        let open = self.panel.open;
                        icon_button(
                            "toggle-panel",
                            "panel",
                            if open { t.sel_fg } else { fg },
                            cx,
                            cx.listener(|this, _, window, cx| this.toggle_panel(window, cx)),
                        )
                        .when(open, |d| d.bg(t.sel))
                        .tooltip(tooltip(format!(
                            "{}{}",
                            if open { "Hide Panel" } else { "Show Panel" },
                            super::shortcuts::hint("TogglePanel", cx)
                        )))
                    }),
            )
    }
}

/// Scrolls the tab strip the least needed to show tab `ix` whole.
fn reveal(h: &gpui::ScrollHandle, ix: usize) -> bool {
    let Some(tab) = h.bounds_for_item(ix) else {
        return false;
    };
    let (view, o) = (h.bounds(), h.offset());
    // Child bounds are where the tab sits when the strip isn't scrolled.
    let x = if tab.left() + o.x < view.left() {
        view.left() - tab.left()
    } else if tab.right() + o.x > view.right() {
        view.right() - tab.right()
    } else {
        return false;
    };
    let x = x.clamp(-h.max_offset().width, px(0.));
    h.set_offset(gpui::point(x, o.y));
    true
}

/// Width of the column between the two sides that holds the merge arrows.
const GUTTER: f32 = 34.;
/// Font size of code lines.
const CODE_SIZE: f32 = 12.5;
/// Thickness of the scroll position bars.
const SCROLLBAR: f32 = 6.;
const MIN_THUMB: f32 = 24.;
/// Thickness of the clickable strip each scrollbar sits in.
const TRACK: f32 = 12.;

/// Where a scrollbar is and what it shows, in pixels along its axis.
#[derive(Clone, Copy)]
struct Scrollbar {
    vertical: bool,
    /// Window position where the track begins.
    track_start: f32,
    track_len: f32,
    thumb: f32,
    /// Current scroll, from 0 to `max`.
    value: f32,
    max: f32,
}

/// A scrollbar thumb being dragged.
#[derive(Clone, Copy)]
pub(super) struct ScrollbarDrag {
    vertical: bool,
    start_pointer: f32,
    start_value: f32,
    /// Content pixels scrolled per pixel of pointer movement.
    per_px: f32,
}
/// Scale applied to trackpad pixel deltas when scrolling sideways.
const TRACKPAD_SPEED: f32 = 0.6;
/// Events further apart than this start a new scroll gesture.
const SCROLL_GESTURE_GAP: std::time::Duration = std::time::Duration::from_millis(180);

/// The merge arrows for the first row of a change block.
fn merge_buttons(
    block: usize,
    arrows: (bool, bool),
    staged: bool,
    t: &Theme,
    cx: &mut Context<Workspace>,
) -> gpui::Div {
    let button = |id: String,
                  name: &'static str,
                  tip: &'static str,
                  dir: MergeDirection,
                  cx: &mut Context<Workspace>| {
        let hover = t.hover;
        div()
            .id(SharedString::from(id))
            .w(px(15.))
            .h(px(18.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .child(super::widgets::icon_sized(name, 13., t.accent))
            .tooltip(tooltip(tip))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.merge_block(block, dir, cx)
            }))
    };
    let (to_right, to_left) = arrows;
    let right_tip = if staged {
        "Unstage this change"
    } else {
        "Revert this change in the working tree"
    };
    div()
        .flex()
        .items_center()
        .justify_center()
        .when(to_right, |d| {
            d.child(button(
                format!("merge-r-{block}"),
                "arrow-right",
                right_tip,
                MergeDirection::ToRight,
                cx,
            ))
        })
        .when(to_left, |d| {
            d.child(button(
                format!("merge-l-{block}"),
                "arrow-left",
                "Stage this change",
                MergeDirection::ToLeft,
                cx,
            ))
        })
}

fn breadcrumbs(path: &str, t: &Theme) -> Vec<gpui::AnyElement> {
    let mut out = Vec::new();
    let parts: Vec<&str> = path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(icon("chevron-right", t.faint).into_any_element());
        }
        let last = i + 1 == parts.len();
        out.push(
            div()
                .when(last, |d| d.text_color(t.fg))
                .child(part.to_string())
                .into_any_element(),
        );
    }
    out
}

fn column_head(icon_name: &str, label: &str, t: &Theme) -> gpui::Div {
    div()
        .flex_1()
        .flex()
        .items_center()
        .gap(px(6.))
        .px(px(14.))
        .py(px(4.))
        .child(icon(icon_name, t.muted))
        .child(label.to_string())
}

/// Rows after word wrap: where each diff row starts in the list of wrapped
/// lines. Four bytes per row, built only while word wrap is on; the break
/// points of a line are found again when it is drawn.
pub struct WrapMap {
    pub cols: usize,
    /// First wrapped line of each row, plus the total at the end.
    starts: Vec<u32>,
}

impl WrapMap {
    fn new(rows: &[Row], cols: usize) -> Self {
        let mut starts = Vec::with_capacity(rows.len() + 1);
        let mut at = 0u32;
        for row in rows {
            starts.push(at);
            at += row_segments(row, cols) as u32;
        }
        starts.push(at);
        Self { cols, starts }
    }

    pub fn count(&self) -> usize {
        self.starts.last().copied().unwrap_or(0) as usize
    }

    /// The wrapped line where row `row` begins.
    pub fn visual_of(&self, row: usize) -> usize {
        self.starts
            .get(row.min(self.starts.len().saturating_sub(1)))
            .copied()
            .unwrap_or(0) as usize
    }

    /// The row and segment shown on wrapped line `ix`.
    fn locate(&self, ix: usize) -> Option<(usize, usize)> {
        if ix >= self.count() {
            return None;
        }
        let row = self.starts.partition_point(|&s| s as usize <= ix) - 1;
        Some((row, ix - self.starts[row] as usize))
    }
}

fn row_segments(row: &Row, cols: usize) -> usize {
    let n = |side: Option<&Side>| side.map_or(1, |s| wrap_points(&s.text, cols).len());
    match row {
        Row::Pair { left, right, .. } => n(left.as_ref()).max(n(right.as_ref())),
        Row::Line { side, .. } => n(Some(side)),
        Row::Hunk { .. } | Row::Fold { .. } | Row::Conflict { .. } => 1,
    }
}

/// Byte offsets where each wrapped segment of `text` starts (always at least
/// `[0]`). Breaks after a space when one is in the segment, else mid-word.
pub fn wrap_points(text: &str, cols: usize) -> Vec<usize> {
    let mut starts = vec![0];
    if cols == 0 {
        return starts;
    }
    let (mut col, mut seg_start) = (0usize, 0usize);
    let mut last_space: Option<usize> = None;
    // Spaces of the indentation are not break points.
    let mut seen_text = false;
    for (i, ch) in text.char_indices() {
        if col == cols {
            let at = match last_space {
                Some(p) if p > seg_start && p <= i => p,
                _ => i,
            };
            starts.push(at);
            seg_start = at;
            col = text[at..i].chars().count();
            last_space = None;
        }
        col += 1;
        if ch == ' ' {
            if seen_text {
                last_space = Some(i + ch.len_utf8());
            }
        } else {
            seen_text = true;
        }
    }
    starts
}

/// What part of a line one wrapped segment shows.
#[derive(Clone)]
struct Part {
    /// Byte range of the line's text, or `None` for the whole line.
    range: Option<Range<usize>>,
    /// The first segment: shows the line number and sign.
    first: bool,
    /// The last segment: where the blame ghost goes.
    last: bool,
    /// Past the end of this side's text (the other side wraps further).
    blank: bool,
}

impl Part {
    const WHOLE: Part = Part {
        range: None,
        first: true,
        last: true,
        blank: false,
    };

    fn of(side: Option<&Side>, seg: Option<(usize, usize)>) -> Part {
        let (Some(side), Some((seg, cols))) = (side, seg) else {
            return Part::WHOLE;
        };
        let pts = wrap_points(&side.text, cols);
        let Some(&start) = pts.get(seg) else {
            return Part {
                range: Some(0..0),
                first: false,
                last: false,
                blank: true,
            };
        };
        let end = pts.get(seg + 1).copied().unwrap_or(side.text.len());
        Part {
            range: Some(start..end),
            first: seg == 0,
            last: seg + 1 == pts.len(),
            blank: false,
        }
    }
}

/// The text selection, for drawing rows.
struct TextCtx {
    sel: Option<TextSel>,
    /// The diff has focus: show the caret.
    caret: bool,
    caret_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
}

/// Which line a piece of code is, and what it has of the selection.
struct TextAt {
    side: EditSide,
    /// 0-based line on `side`.
    line: usize,
    sel: LineSel,
    caret_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
}

impl TextCtx {
    fn at(&self, side: EditSide, s: Option<&Side>) -> Option<TextAt> {
        let s = s?;
        let line = s.line.checked_sub(1)?;
        Some(TextAt {
            side,
            line,
            sel: line_sel(self.sel.as_ref(), side, line, s.text.len(), self.caret),
            caret_bounds: self.caret_bounds.clone(),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn render_row(
    ix: usize,
    row: &Row,
    seg: Option<(usize, usize)>,
    diff: &DiffState,
    arrows: (bool, bool),
    offset: f32,
    t: &Theme,
    fonts: &(SharedString, SharedString),
    text: &TextCtx,
    cx: &mut Context<Workspace>,
) -> gpui::AnyElement {
    let (mono, ui) = fonts;
    let first_seg = seg.is_none_or(|(s, _)| s == 0);
    let base = div()
        .id(ix)
        .h(px(ROW_HEIGHT))
        .w_full()
        .flex()
        .flex_none()
        .font_family(mono.clone())
        .text_size(px(CODE_SIZE));
    match row {
        Row::Hunk { header } => base
            .items_center()
            .pl(px(14.))
            .bg(t.hunk)
            .text_color(t.hunk_fg)
            .text_size(px(12.))
            .child(header.clone())
            .into_any_element(),
        Row::Conflict { index } => conflict_actions(*index, base, ui, t, cx).into_any_element(),
        Row::Fold { id, hidden } => {
            let id = *id;
            let border = t.border;
            base.items_center()
                .font_family(ui.clone())
                .justify_center()
                .gap(px(6.))
                .text_color(t.muted)
                .text_size(px(12.))
                .border_t_1()
                .border_b_1()
                .border_color(border)
                .cursor_pointer()
                .hover(|s| s.text_color(t.fg))
                .child(icon("chevron-down", t.muted))
                .child(format!(
                    "{hidden} unchanged line{} hidden",
                    if *hidden == 1 { "" } else { "s" }
                ))
                .on_click(cx.listener(move |this, _, _, cx| this.expand_fold(id, cx)))
                .into_any_element()
        }
        Row::Pair { left, right, block } => {
            let cursor_new = matches!(diff.cursor, Some(CursorLine::New(n)) if right.as_ref().is_some_and(|s| s.line == n));
            let cursor_old = right.is_none()
                && matches!(diff.cursor, Some(CursorLine::Old(o)) if left.as_ref().is_some_and(|s| s.line == o));
            let click_target = right
                .as_ref()
                .map(|s| CursorLine::New(s.line))
                .or(left.as_ref().map(|s| CursorLine::Old(s.line)));
            let gutter = div()
                .w(px(GUTTER))
                .flex_none()
                .h_full()
                .border_l_1()
                .border_r_1()
                .border_color(t.border)
                .when_some(block.filter(|_| first_seg), |d, b| {
                    d.child(merge_buttons(b, arrows, diff.change.staged, t, cx))
                });
            let left_part = Part::of(left.as_ref(), seg);
            let right_part = Part::of(right.as_ref(), seg);
            let ghost = if right_part.last {
                blame_ghost(diff, cursor_new, right.as_ref())
            } else {
                None
            };
            let left_at = text.at(EditSide::Old, left.as_ref());
            let right_at = text.at(EditSide::New, right.as_ref());
            base.child(half(
                left.as_ref(),
                &left_part,
                cursor_old,
                None,
                diff.lang,
                offset,
                t,
                left_at,
                cx,
            ))
            .child(gutter)
            .child(half(
                right.as_ref(),
                &right_part,
                cursor_new,
                ghost,
                diff.lang,
                offset,
                t,
                right_at,
                cx,
            ))
            .when_some(click_target, |d, target| {
                d.on_click(cx.listener(move |this, _, _, cx| this.set_cursor(target, cx)))
            })
            .into_any_element()
        }
        Row::Line {
            old,
            new,
            side,
            block,
        } => {
            let is_cursor = match diff.cursor {
                Some(CursorLine::New(n)) => *new == Some(n),
                Some(CursorLine::Old(o)) => new.is_none() && *old == Some(o),
                None => false,
            };
            let part = Part::of(Some(side), seg);
            let target = new.map(CursorLine::New).or(old.map(CursorLine::Old));
            let ghost = if !part.last {
                None
            } else if let Some(note) = marker_note(side.kind) {
                Some(note.to_string())
            } else if new.is_some() {
                blame_ghost(diff, is_cursor, Some(side))
            } else {
                None
            };
            let conflict_view = diff.conflict.is_some();
            let (line_bg, sign) = kind_style(side.kind, t);
            let first = part.first;
            let num = |n: Option<usize>| {
                div()
                    .w(px(44.))
                    .flex_none()
                    .text_right()
                    .pr(px(8.))
                    .text_color(if is_cursor { t.fg } else { t.faint })
                    .child(if first {
                        n.map(|n| n.to_string()).unwrap_or_default()
                    } else {
                        String::new()
                    })
            };
            base.when_some(line_bg, |d, bg| d.bg(bg))
                .when(is_cursor && side.kind == LineKind::Context, |d| {
                    d.bg(t.cursor_line)
                })
                .when(!conflict_view, |d| d.child(num(*old)))
                .child(num(*new))
                .child(
                    div()
                        .w(px(16.))
                        .flex_none()
                        .text_center()
                        .text_color(t.faint)
                        .child(if first { sign } else { "" }),
                )
                .child(code(
                    side,
                    &part,
                    diff.lang,
                    t,
                    ghost,
                    t.ghost,
                    offset,
                    text.at(
                        if conflict_view {
                            EditSide::New
                        } else {
                            inline_side(side.kind)
                        },
                        Some(&Side {
                            line: if conflict_view || side.kind != LineKind::Removed {
                                new.unwrap_or(0)
                            } else {
                                old.unwrap_or(0)
                            },
                            text: side.text.clone(),
                            kind: side.kind,
                            changes: Vec::new(),
                        }),
                    ),
                    cx,
                ))
                .when_some(block.filter(|_| first_seg), |d, b| {
                    d.child(
                        merge_buttons(b, arrows, diff.change.staged, t, cx)
                            .flex_none()
                            .px(px(6.)),
                    )
                })
                .when_some(target, |d, target| {
                    d.on_click(cx.listener(move |this, _, _, cx| this.set_cursor(target, cx)))
                })
                .into_any_element()
        }
    }
}

/// The note after a conflict marker, as VS Code shows it.
fn marker_note(kind: LineKind) -> Option<&'static str> {
    match kind {
        LineKind::CurrentMarker => Some("(Current Change)"),
        LineKind::IncomingMarker => Some("(Incoming Change)"),
        _ => None,
    }
}

/// The row of actions above a merge conflict, like VS Code's CodeLens:
/// Accept Current Change | Accept Incoming Change | Accept Both Changes | Compare Changes.
fn conflict_actions(
    index: usize,
    base: gpui::Stateful<gpui::Div>,
    ui: &SharedString,
    t: &Theme,
    cx: &mut Context<Workspace>,
) -> gpui::Stateful<gpui::Div> {
    let link = |id: &'static str,
                label: &'static str,
                how: Option<Resolution>,
                cx: &mut Context<Workspace>| {
        let (muted, hover) = (t.muted, t.accent);
        div()
            .id(SharedString::from(format!("{id}-{index}")))
            .cursor_pointer()
            .text_color(muted)
            .hover(move |s| s.text_color(hover).underline())
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                match how {
                    Some(how) => this.resolve_conflict(Some(index), how, cx),
                    None => this.toggle_conflict_compare(cx),
                }
            }))
    };
    let bar = || div().text_color(t.faint).child("|");
    base.items_end()
        .pb(px(2.))
        .pl(px(60.))
        .gap(px(6.))
        .font_family(ui.clone())
        .text_size(px(11.))
        .child(link(
            "accept-current",
            "Accept Current Change",
            Some(Resolution::Current),
            cx,
        ))
        .child(bar())
        .child(link(
            "accept-incoming",
            "Accept Incoming Change",
            Some(Resolution::Incoming),
            cx,
        ))
        .child(bar())
        .child(link(
            "accept-both",
            "Accept Both Changes",
            Some(Resolution::Both),
            cx,
        ))
        .child(bar())
        .child(link("compare-changes", "Compare Changes", None, cx))
}

fn blame_ghost(diff: &DiffState, is_cursor: bool, side: Option<&Side>) -> Option<String> {
    if !is_cursor {
        return None;
    }
    let side = side?;
    let blame = diff.blame.as_ref()?.line(side.line)?;
    Some(format!(
        "{}, {} · {}",
        blame.author,
        blame.relative_time(),
        blame.summary
    ))
}

fn kind_style(kind: LineKind, t: &Theme) -> (Option<Hsla>, &'static str) {
    match kind {
        LineKind::Context => (None, ""),
        LineKind::Removed => (Some(t.del_line), "−"),
        LineKind::Added => (Some(t.add_line), "+"),
        LineKind::CurrentMarker => (Some(t.cur_head), ""),
        LineKind::Current => (Some(t.cur_line), ""),
        LineKind::Base => (Some(t.base_line), ""),
        LineKind::Separator => (None, ""),
        LineKind::Incoming => (Some(t.inc_line), ""),
        LineKind::IncomingMarker => (Some(t.inc_head), ""),
    }
}

/// One side of a side-by-side row: line number, sign and code.
#[allow(clippy::too_many_arguments)]
fn half(
    side: Option<&Side>,
    part: &Part,
    is_cursor: bool,
    ghost: Option<String>,
    lang: Lang,
    offset: f32,
    t: &Theme,
    text_at: Option<TextAt>,
    cx: &mut Context<Workspace>,
) -> gpui::Div {
    let Some(side) = side else {
        return div()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(pattern_slash(t.filler, 4.0, 4.0));
    };
    let (bg, sign) = kind_style(side.kind, t);
    div()
        .flex_1()
        .min_w_0()
        .h_full()
        .flex()
        .overflow_hidden()
        .when_some(bg, |d, bg| d.bg(bg))
        .when(is_cursor && side.kind == LineKind::Context, |d| {
            d.bg(t.cursor_line)
        })
        .child(
            div()
                .w(px(48.))
                .flex_none()
                .text_right()
                .pr(px(8.))
                .text_color(if is_cursor { t.fg } else { t.faint })
                .child(if part.first {
                    side.line.to_string()
                } else {
                    String::new()
                }),
        )
        .child(
            div()
                .w(px(16.))
                .flex_none()
                .text_center()
                .text_color(t.faint)
                .child(if part.first { sign } else { "" }),
        )
        .child(code(
            side, part, lang, t, ghost, t.ghost, offset, text_at, cx,
        ))
}

#[allow(clippy::too_many_arguments)]
fn code(
    side: &Side,
    part: &Part,
    lang: Lang,
    t: &Theme,
    ghost: Option<String>,
    ghost_color: Hsla,
    offset: f32,
    text_at: Option<TextAt>,
    cx: &mut Context<Workspace>,
) -> gpui::Div {
    let chg_bg = match side.kind {
        LineKind::Added => Some(t.add_chg),
        LineKind::Removed => Some(t.del_chg),
        _ => None,
    };
    let text = if part.blank {
        SharedString::default()
    } else {
        side.text.clone().into()
    };
    let selected = text_at.as_ref().and_then(|a| a.sel.range.clone());
    let highlights = if part.blank {
        Vec::new()
    } else {
        merge_highlights(
            &side.text,
            &syntax::highlight(&side.text, lang),
            &side.changes,
            chg_bg,
            selected.as_ref().map(|r| (r.clone(), t.sel)),
            t,
        )
    };
    // A wrapped segment: its slice of the text, with highlights moved to match.
    let (text, highlights) = match &part.range {
        Some(r) if !part.blank => {
            let slice: SharedString = side.text[r.clone()].to_string().into();
            let moved = highlights
                .into_iter()
                .filter_map(|(h, style)| {
                    let (a, b) = (h.start.max(r.start), h.end.min(r.end));
                    (a < b).then(|| (a - r.start..b - r.start, style))
                })
                .collect();
            (slice, moved)
        }
        _ => (text, highlights),
    };
    let offset = if part.range.is_some() { 0. } else { offset };
    let styled = StyledText::new(text).with_highlights(highlights);
    let layout = styled.layout().clone();
    // Where this piece starts in its line (a wrapped line comes in pieces).
    let seg_start = part.range.as_ref().map_or(0, |r| r.start);
    let seg_end = part.range.as_ref().map_or(side.text.len(), |r| r.end);
    let mut el = div()
        .flex_1()
        .min_w_0()
        .flex()
        .relative()
        .overflow_hidden()
        .whitespace_nowrap()
        .pr(px(12.))
        .child(
            div()
                .flex_none()
                .when(offset > 0., |d| d.ml(px(-offset)))
                .child(styled),
        );
    if let Some(at) = text_at.filter(|_| !part.blank) {
        let (tside, line) = (at.side, at.line);
        // The selection runs on past the line's end.
        if at.sel.eol && part.last {
            el = el.child(div().flex_none().w(px(7.)).h_full().bg(t.sel));
        }
        let caret = at
            .sel
            .caret
            .filter(|&c| c >= seg_start && (c < seg_end || (c == seg_end && part.last)));
        if let Some(c) = caret {
            let (layout, color, cell) = (layout.clone(), t.fg, at.caret_bounds.clone());
            el = el.child(
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let x = layout
                            .position_for_index(c - seg_start)
                            .map_or(layout.bounds().left(), |p| p.x);
                        if x < bounds.left() || x > bounds.right() {
                            return;
                        }
                        let caret = gpui::Bounds::new(
                            gpui::point(x, bounds.top() + px(2.)),
                            gpui::size(px(1.5), bounds.size.height - px(4.)),
                        );
                        window.paint_quad(gpui::fill(caret, color));
                        cell.set(Some(caret));
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            );
        }
        let hit = move |layout: &gpui::TextLayout, at: gpui::Point<gpui::Pixels>| {
            let b = layout.bounds();
            let p = gpui::point(at.x.max(b.left()), b.top() + b.size.height / 2.);
            let ix = match layout.index_for_position(p) {
                Ok(i) | Err(i) => i,
            };
            TextPos {
                line,
                col: seg_start + ix.min(layout.len()),
            }
        };
        let down_layout = layout.clone();
        el = el
            .cursor_text()
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, e: &gpui::MouseDownEvent, window, cx| {
                    let pos = hit(&down_layout, e.position);
                    this.text_mouse_down(tside, pos, e.click_count, e.modifiers.shift, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(move |this, e: &gpui::MouseMoveEvent, _, cx| {
                if this.text_drag {
                    let pressed = e.pressed_button == Some(gpui::MouseButton::Left);
                    this.text_mouse_drag(tside, hit(&layout, e.position), pressed, cx);
                }
            }));
    }
    el.when_some(ghost, |d, g| {
        d.child(
            div()
                .flex_none()
                .pl(px(28.))
                .italic()
                .text_size(px(12.))
                .text_color(ghost_color)
                .child(g),
        )
    })
}

/// Combines syntax colors with intra-line change backgrounds into sorted,
/// non-overlapping highlight ranges.
fn merge_highlights(
    text: &str,
    tokens: &[(Range<usize>, syntax::Token)],
    changes: &[Range<usize>],
    chg_bg: Option<Hsla>,
    selected: Option<(Range<usize>, Hsla)>,
    t: &Theme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut cuts: Vec<usize> = vec![0, text.len()];
    for (r, _) in tokens {
        cuts.extend([r.start, r.end]);
    }
    if let Some((r, _)) = &selected {
        cuts.extend([r.start.min(text.len()), r.end.min(text.len())]);
    }
    for r in changes {
        cuts.extend([r.start.min(text.len()), r.end.min(text.len())]);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a >= b || !text.is_char_boundary(a) || !text.is_char_boundary(b) {
            continue;
        }
        let token = tokens
            .iter()
            .find(|(r, _)| r.start <= a && b <= r.end)
            .map(|(_, k)| *k);
        let changed = changes.iter().any(|r| r.start <= a && b <= r.end);
        let sel_bg = selected
            .as_ref()
            .filter(|(r, _)| r.start <= a && b <= r.end)
            .map(|(_, c)| *c);
        if token.is_none() && !changed && sel_bg.is_none() {
            continue;
        }
        let style = HighlightStyle {
            color: token.map(|k| t.token(k)),
            font_style: (token == Some(syntax::Token::Comment)).then_some(FontStyle::Italic),
            background_color: sel_bg.or(if changed { chg_bg } else { None }),
            ..Default::default()
        };
        out.push((a..b, style));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::wrap_points;

    #[test]
    fn wraps_at_spaces_when_it_can() {
        assert_eq!(wrap_points("short", 10), vec![0]);
        assert_eq!(wrap_points("exactly10!", 10), vec![0]);
        // "hello " fits, "world" moves to the next line.
        assert_eq!(wrap_points("hello world", 8), vec![0, 6]);
        // No space: break mid-word.
        assert_eq!(wrap_points("abcdefghij", 4), vec![0, 4, 8]);
        // Indentation is not a break point.
        assert_eq!(wrap_points("      abcdefgh", 8), vec![0, 8]);
        // Multibyte characters break on char boundaries.
        let text = "ééééé";
        let pts = wrap_points(text, 2);
        assert!(pts.iter().all(|&p| text.is_char_boundary(p)));
        assert_eq!(pts.len(), 3);
    }
}
